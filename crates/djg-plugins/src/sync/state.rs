//! 同步本地状态：`<数据目录>/sync/state.json`（不进 `Config`，游标与基准快照本身永不参与同步）。

use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::merge::WireItem;
use super::scope::SyncCategories;
use crate::paths::AppPaths;

pub const SYNC_STATE_VERSION: u32 = 1;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ShadowEntry {
    pub rev: u64,
    pub value: Option<Value>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SecretShadow {
    pub rev: u64,
    /// 上次同步时明文的 SHA-256（None 表示删除墓碑）；绝不把明文密钥存进 state.json。
    pub plain_hash: Option<String>,
}

/// 同步运行状态（不包含 refresh token 或 DEK，它们只在 `credentials.json`）。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct SyncState {
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_url: Option<String>,
    pub account_id: Option<String>,
    pub account_label: String,
    pub device_id: String,
    pub cursor: u64,
    /// 服务端云端代际：云端清空数据后 epoch 递增，本机据此停下自动重传并重新进入待配对。
    pub cloud_epoch: u64,
    /// 拉取成功但本地暂未成功应用/解密的远端项（含密文或普通配置），游标推进后仍靠它重试不丢失。
    pub deferred: BTreeMap<String, WireItem>,
    /// 首次配对选择已完成（未配对前后台自动同步不会擅自合并或覆盖）。
    pub paired: bool,
    pub categories: SyncCategories,
    pub shadow: BTreeMap<String, ShadowEntry>,
    pub secret_shadow: BTreeMap<String, SecretShadow>,
    pub last_sync_ms: i64,
    pub last_error: Option<String>,
    pub last_note: Option<String>,
    pub conflicts: Vec<String>,
}

impl Default for SyncState {
    fn default() -> Self {
        Self {
            version: SYNC_STATE_VERSION,
            server_url: None,
            account_id: None,
            account_label: String::new(),
            device_id: uuid::Uuid::new_v4().to_string(),
            cursor: 0,
            cloud_epoch: 0,
            deferred: BTreeMap::new(),
            paired: false,
            categories: SyncCategories::default(),
            shadow: BTreeMap::new(),
            secret_shadow: BTreeMap::new(),
            last_sync_ms: 0,
            last_error: None,
            last_note: None,
            conflicts: Vec::new(),
        }
    }
}

pub fn sync_dir(paths: &AppPaths) -> PathBuf {
    paths.home.join("sync")
}

pub fn state_path(paths: &AppPaths) -> PathBuf {
    sync_dir(paths).join("state.json")
}

pub fn load_state(paths: &AppPaths) -> SyncState {
    let path = state_path(paths);
    match std::fs::read(&path) {
        Ok(bytes) => match serde_json::from_slice::<SyncState>(&bytes) {
            Ok(mut s) => {
                s.version = SYNC_STATE_VERSION;
                if s.device_id.trim().is_empty() {
                    s.device_id = uuid::Uuid::new_v4().to_string();
                }
                s
            }
            Err(e) => {
                log::warn!("同步状态文件损坏（{e}），备份原文件后重置同步基准");
                let _ = crate::atomic::write_private_atomic(&sync_dir(paths).join("state.json.corrupt.bak"), &bytes);
                SyncState::default()
            }
        },
        Err(e) => {
            if e.kind() != io::ErrorKind::NotFound {
                log::warn!("读取同步状态文件失败：{e}");
            }
            SyncState::default()
        }
    }
}

pub fn save_state(paths: &AppPaths, state: &SyncState) -> io::Result<()> {
    let dir = sync_dir(paths);
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&dir)?;
    let bytes = serde_json::to_vec_pretty(state).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    crate::atomic::write_private_atomic(&state_path(paths), &bytes)
}

/// 账号变化时清空游标与基准，避免把上一个账号的影子快照/待推送队列带到新账号。
pub fn bind_account(state: &mut SyncState, account_id: &str, account_label: &str) {
    let id = account_id.trim();
    if state.account_id.as_deref() != Some(id) {
        state.cursor = 0;
        state.cloud_epoch = 0;
        state.deferred.clear();
        state.shadow.clear();
        state.secret_shadow.clear();
        state.paired = false;
        state.conflicts.clear();
        state.last_error = None;
        state.last_note = None;
    }
    state.account_id = Some(id.to_string());
    state.account_label = account_label.to_string();
}

pub fn unbind_account(state: &mut SyncState) {
    state.account_id = None;
    state.account_label.clear();
    state.cursor = 0;
    state.cloud_epoch = 0;
    state.deferred.clear();
    state.shadow.clear();
    state.secret_shadow.clear();
    state.paired = false;
    state.conflicts.clear();
    state.last_error = None;
    state.last_note = None;
}

/// 检测到服务端云端被重置：游标对齐新代际的 reset_seq，清空旧影子与延迟队列，停密钥同步并等待用户重新配对，绝不自动重传或删本地。
pub fn reset_for_new_epoch(state: &mut SyncState, epoch: u64, reset_seq: u64, reason: &str) {
    state.cloud_epoch = epoch;
    state.cursor = reset_seq;
    state.shadow.clear();
    state.secret_shadow.clear();
    state.deferred.clear();
    state.paired = false;
    state.categories.secrets = false;
    state.conflicts.clear();
    state.last_error = None;
    state.last_note = Some(reason.to_string());
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn 状态原子读写与切账号重置隔离() {
        let dir = std::env::temp_dir().join(format!("djg-sync-state-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let paths = AppPaths::at(dir.clone());
        let mut s = SyncState { cursor: 42, ..Default::default() };
        s.shadow.insert("defaults.model".into(), ShadowEntry { rev: 42, value: Some(json!("m")) });
        s.paired = true;
        bind_account(&mut s, "user-a", "a@example.com");
        assert_eq!(s.cursor, 0, "首次绑定新账号时未配对的旧游标不应沿用");
        assert!(!s.paired);

        // 切到同账号不重置（只更新显示名）
        s.cursor = 7;
        bind_account(&mut s, "user-a", "a2@example.com");
        assert_eq!(s.cursor, 7);
        assert_eq!(s.account_label, "a2@example.com");
        s.cursor = 99;
        s.paired = true;
        save_state(&paths, &s).unwrap();
        let loaded = load_state(&paths);
        assert_eq!(loaded.cursor, 99);
        assert_eq!(loaded.device_id, s.device_id);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(state_path(&paths)).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "state.json 必须私有权限");
        }

        // 切到另一个账号必须重置游标、基准与配对状态
        bind_account(&mut s, "user-b", "b@example.com");
        assert_eq!(s.cursor, 0);
        assert!(s.shadow.is_empty());
        assert!(!s.paired);
        unbind_account(&mut s);
        assert_eq!(s.account_id, None);
        assert_eq!(s.cursor, 0);

        // 损坏状态文件保留备份并回到默认
        std::fs::write(state_path(&paths), b"{broken").unwrap();
        let recovered = load_state(&paths);
        assert_eq!(recovered.cursor, 0);
        assert!(sync_dir(&paths).join("state.json.corrupt.bak").is_file());

        let mut reset_s = SyncState {
            cursor: 500,
            cloud_epoch: 1,
            paired: true,
            last_error: Some("old".into()),
            ..Default::default()
        };
        reset_s.shadow.insert("defaults.model".into(), ShadowEntry { rev: 1, value: Some(json!("x")) });
        reset_for_new_epoch(&mut reset_s, 2, 1234, "云端已重置");
        assert_eq!(reset_s.cloud_epoch, 2);
        assert_eq!(reset_s.cursor, 1234, "新代际游标从 reset_seq 起而非 0");
        assert!(!reset_s.paired && !reset_s.categories.secrets && reset_s.shadow.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
