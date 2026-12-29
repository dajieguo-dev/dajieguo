//! 同步线协议与三方合并判定：纯函数，不碰磁盘或网络。

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const MAX_SYNC_VALUE_BYTES: usize = 256 * 1024;

/// 与服务端 `KEY_PATTERN` 完全一致的条目键规则，提取、密钥与推送前都先本地把关，避免单条坏键毒化整批推送。
pub fn valid_item_key(key: &str) -> bool {
    let bytes = key.as_bytes();
    if !(1..=200).contains(&bytes.len()) || !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    bytes[1..].iter().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'#' | b'@' | b'-'))
}

pub fn value_fits(value: &Value) -> bool {
    serde_json::to_vec(value).map(|b| b.len() <= MAX_SYNC_VALUE_BYTES).unwrap_or(false)
}

/// 服务端同步条目线格式。`rev` 是全局单调序列号；`deleted = true` 表示删除墓碑（`value` 为 `None`）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WireItem {
    pub key: String,
    #[serde(default)]
    pub rev: u64,
    #[serde(default)]
    pub deleted: bool,
    #[serde(default)]
    pub value: Option<Value>,
}

impl WireItem {
    pub fn present(key: impl Into<String>, rev: u64, value: Value) -> Self {
        Self { key: key.into(), rev, deleted: false, value: Some(value) }
    }

    pub fn tombstone(key: impl Into<String>, rev: u64) -> Self {
        Self { key: key.into(), rev, deleted: true, value: None }
    }

    /// 参与三方比较的远端当前值（删除墓碑视为 `None`）。
    pub fn value_opt(&self) -> Option<Value> {
        if self.deleted { None } else { self.value.clone() }
    }

    pub fn base_rev_for_local(shadow_rev: Option<u64>) -> u64 {
        shadow_rev.unwrap_or(0)
    }
}

/// 三方比较后的动作。
#[derive(Clone, Debug, PartialEq)]
pub enum MergeAction {
    /// 三方一致（或本地与基准一致、远端也未变），无需动作。
    Noop,
    /// 采用远端值写入本地（含远端删除）。
    TakeRemote(Option<Value>),
    /// 把本地值推送到服务端（含本地删除墓碑）。
    PushLocal(Option<Value>),
}

/// 标准三路比较：比较 `base`（上次同步影子值）、`local`（当前本地值）、`remote`（远端当前值）。
/// 若三方各自不同（双方都改过且结果不同），按 `local_wins_on_conflict` 决定本次采用哪边；选定后基准会推进，
/// 下一次另一方拉取时由于「本地 == 基准」会自然采用新值，因此收敛且不会来回覆盖。
pub fn decide(
    base: Option<&Value>,
    local: Option<&Value>,
    remote: Option<&Value>,
    local_wins_on_conflict: bool,
) -> MergeAction {
    let local_eq_base = local == base;
    let remote_eq_base = remote == base;
    match (local_eq_base, remote_eq_base) {
        (true, true) => MergeAction::Noop,
        (true, false) => MergeAction::TakeRemote(remote.cloned()),
        (false, true) => MergeAction::PushLocal(local.cloned()),
        (false, false) => {
            if local == remote {
                MergeAction::Noop
            } else if local_wins_on_conflict {
                MergeAction::PushLocal(local.cloned())
            } else {
                MergeAction::TakeRemote(remote.cloned())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn 三路合并四种组合与收敛不循环() {
        let b = json!("base");
        let l = json!("local");
        let r = json!("remote");
        assert_eq!(decide(Some(&b), Some(&b), Some(&b), true), MergeAction::Noop);
        assert_eq!(decide(Some(&b), Some(&b), Some(&r), true), MergeAction::TakeRemote(Some(r.clone())));
        assert_eq!(decide(Some(&b), Some(&l), Some(&b), true), MergeAction::PushLocal(Some(l.clone())));
        // 双方都改：策略选本地推，下一次对方本地==旧基准时自动拉取新值
        assert_eq!(decide(Some(&b), Some(&l), Some(&r), true), MergeAction::PushLocal(Some(l.clone())));
        // 对方本地仍是旧值 l？模拟 A 先推成功为 l，B 也推 l 后 B 的基准变 l；A 收到回声 l 时本地==基准==远端 → Noop
        assert_eq!(decide(Some(&l), Some(&l), Some(&l), true), MergeAction::Noop);
        // 删除墓碑不复活：本地删了（None != base b），远端没改（b == base b）→ 推删除
        assert_eq!(decide(Some(&b), None, Some(&b), true), MergeAction::PushLocal(None));
        assert_eq!(decide(Some(&b), Some(&b), None, true), MergeAction::TakeRemote(None));
    }

    #[test]
    fn 条目键与值体积限制匹配服务端() {
        assert!(valid_item_key("secret:cred:p@header:x-key"));
        assert!(valid_item_key("secret:cred:p#key1"));
        assert!(!valid_item_key("中文键"));
        assert!(!valid_item_key("_badstart"));
        assert!(!valid_item_key(&"a".repeat(201)));
        assert!(value_fits(&serde_json::json!("汉".repeat(80_000))));
        assert!(!value_fits(&serde_json::json!("汉".repeat(100_000))));
    }
}
