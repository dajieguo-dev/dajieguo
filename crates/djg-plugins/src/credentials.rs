use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use parking_lot::RwLock;

/// 密钥文件当前的状态。设置页据此区分「还没保存过」和「文件有问题」：
/// 后者不能当成空文件重建，否则会把用户已有的密钥覆盖掉。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CredentialStatus {
    /// 正常（含文件还不存在）。
    Ready,
    /// 文件存在但读不了（权限、被占用、不是普通文件……）。
    Unreadable(String),
    /// 文件内容不是合法的密钥表。原件原样保留。
    Corrupt,
}

struct State {
    /// `None`：当前读不到，需要看 `status`。
    keys: Option<BTreeMap<String, String>>,
    status: CredentialStatus,
    /// 读取时文件的修改时间、长度与 inode（Unix），用来发现别的进程（命令行、另一个窗口）的改动。
    stamp: Option<(SystemTime, u64, u64)>,
    checked: Instant,
}

/// API Key 存储：`credentials.json`（权限 0600），按 Provider id 索引。
///
/// 写入在跨进程的文件锁里「重读 → 合并 → 原子替换」：不同服务商的条目不会互相覆盖，
/// 同一条目在本窗口不知情时被别处改过则报错，不静默覆盖。
pub struct Credentials {
    path: PathBuf,
    state: RwLock<State>,
    write_lock: parking_lot::Mutex<()>,
}

/// 等文件锁的最长时间。锁只在读写几百字节的时候持有，正常几毫秒就拿到。
const LOCK_WAIT: Duration = Duration::from_secs(3);
/// 查文件有没有被别处改动的间隔。
const RECHECK: Duration = Duration::from_secs(1);

impl Credentials {
    pub fn open(path: PathBuf) -> Self {
        let (keys, status) = load(&path);
        let stamp = stamp(&path);
        Self {
            path,
            state: RwLock::new(State { keys, status, stamp, checked: Instant::now() }),
            write_lock: parking_lot::Mutex::new(()),
        }
    }

    pub fn status(&self) -> CredentialStatus {
        self.refresh();
        self.state.read().status.clone()
    }

    pub fn get(&self, provider_id: &str) -> Option<String> {
        self.refresh();
        self.state.read().keys.as_ref()?.get(provider_id).cloned().filter(|k| !k.trim().is_empty())
    }

    /// 当前凭据表里全部非空条目的快照（供用户明确开启的端到端密钥同步枚举使用）。
    pub fn all(&self) -> BTreeMap<String, String> {
        self.refresh();
        self.state
            .read()
            .keys
            .as_ref()
            .map(|m| m.iter().filter(|(_, v)| !v.trim().is_empty()).map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default()
    }

    pub fn set(&self, provider_id: &str, key: &str) -> io::Result<()> {
        let key = key.trim();
        self.update(provider_id, (!key.is_empty()).then_some(key), false)
    }

    /// 显式登录/令牌轮换写入会话凭据：即使另一个进程刚改过同一键也以后写者为准（跨进程刷新另有 auth.lock 串行化）。
    pub fn set_force(&self, provider_id: &str, key: &str) -> io::Result<()> {
        let key = key.trim();
        self.update(provider_id, (!key.is_empty()).then_some(key), true)
    }

    pub fn remove(&self, provider_id: &str) -> io::Result<()> {
        self.update(provider_id, None, false)
    }

    pub fn remove_force(&self, provider_id: &str) -> io::Result<()> {
        self.update(provider_id, None, true)
    }

    /// 立即按磁盘重读凭据（跨进程刷新/同步锁内必须拿到最新值，不等 1 秒节流窗口）。
    pub fn refresh_now(&self) {
        self.refresh_with(true);
    }

    fn refresh(&self) {
        self.refresh_with(false);
    }

    fn refresh_with(&self, force: bool) {
        {
            let state = self.state.read();
            if !force && state.checked.elapsed() < RECHECK {
                return;
            }
        }
        let mut state = self.state.write();
        state.checked = Instant::now();
        let current = stamp(&self.path);
        if force || current != state.stamp {
            let (keys, status) = load(&self.path);
            state.keys = keys;
            state.status = status;
            state.stamp = current;
        }
    }

    fn update(&self, provider_id: &str, new_key: Option<&str>, force: bool) -> io::Result<()> {
        // 先拿独立写锁与跨进程文件锁，避免等锁 3s 或 Windows 下执行 icacls 期间阻塞所有 creds.get() 读线程。
        let _writing = self.write_lock.lock();
        let parent = self.path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        fs::create_dir_all(parent)?;
        let lock = private_options().read(true).create(true).open(parent.join("credentials.lock"))?;
        lock_exclusive(&lock)?;

        // 锁内重读，保留其他进程添加的条目。文件无法读取时不尝试重建。
        let mut keys = read_keys(&self.path)?;
        let conflict = if force {
            None
        } else {
            let state = self.state.read();
            if state.keys.as_ref().is_none_or(|previous| previous.get(provider_id) != keys.get(provider_id)) {
                Some(state.keys.is_none())
            } else {
                None
            }
        };
        if let Some(never_loaded) = conflict {
            let mut state = self.state.write();
            state.keys = Some(keys);
            state.status = CredentialStatus::Ready;
            state.stamp = stamp(&self.path);
            state.checked = Instant::now();
            return Err(io::Error::other(if never_loaded {
                ::djg_l10n::t!("之前没能读取密钥文件，现已重新载入，请查看最新设置后重试。")
            } else {
                ::djg_l10n::t!("密钥记录已变化，请查看最新设置后重试。")
            }));
        }
        if let Some(key) = new_key {
            keys.insert(provider_id.to_owned(), key.to_owned());
        } else if keys.remove(provider_id).is_none() {
            self.state.write().keys = Some(keys);
            return Ok(());
        }
        let staging = parent.join("credential-staging");
        fs::create_dir_all(&staging)?;
        if !fs::symlink_metadata(&staging)?.is_dir() {
            return Err(io::Error::from(io::ErrorKind::InvalidData));
        }
        // 上次异常退出可能留下写到一半的临时文件（里面是明文密钥），持有锁时没有别人在用，直接清掉。
        for entry in fs::read_dir(&staging)?.flatten() {
            let _ = fs::remove_file(entry.path());
        }
        let tmp = staging.join(djg_core::new_id());
        let mut file = private_options().create_new(true).open(&tmp)?;
        let result = (|| {
            serde_json::to_writer_pretty(&mut file, &keys).map_err(io::Error::other)?;
            file.flush()?;
            file.sync_all()?;
            drop(file);
            // 先收紧临时文件的权限再改名，避免明文密钥在改名后到收紧前这段时间对外可读
            crate::atomic::restrict_windows_acl(&tmp);
            fs::rename(&tmp, &self.path)?;
            Ok::<_, io::Error>(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result?;
        let mut state = self.state.write();
        state.keys = Some(keys);
        state.status = CredentialStatus::Ready;
        state.stamp = stamp(&self.path);
        state.checked = Instant::now();
        Ok(())
    }
}

/// 在期限内等到排他锁；等不到说明另一个进程卡在写入里，报错而不是无限等待。
fn lock_exclusive(lock: &File) -> io::Result<()> {
    let start = Instant::now();
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(()),
            Err(fs::TryLockError::WouldBlock) if start.elapsed() < LOCK_WAIT => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(fs::TryLockError::WouldBlock) => {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    ::djg_l10n::t!("密钥文件正被其他窗口或进程使用，请稍后重试。"),
                ));
            }
            Err(fs::TryLockError::Error(e)) => return Err(e),
        }
    }
}

fn stamp(path: &Path) -> Option<(SystemTime, u64, u64)> {
    let meta = fs::metadata(path).ok()?;
    #[cfg(unix)]
    let ino = {
        use std::os::unix::fs::MetadataExt;
        meta.ino()
    };
    #[cfg(not(unix))]
    let ino = 0;
    Some((meta.modified().ok()?, meta.len(), ino))
}

fn load(path: &Path) -> (Option<BTreeMap<String, String>>, CredentialStatus) {
    match read_keys(path) {
        Ok(keys) => (Some(keys), CredentialStatus::Ready),
        Err(e) if e.kind() == io::ErrorKind::InvalidData => (None, CredentialStatus::Corrupt),
        Err(e) => (None, CredentialStatus::Unreadable(e.to_string())),
    }
}

fn read_keys(path: &Path) -> io::Result<BTreeMap<String, String>> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(e),
        Ok(meta) if !meta.is_file() => Err(io::Error::from(io::ErrorKind::InvalidData)),
        Ok(_) => serde_json::from_reader(io::BufReader::new(fs::File::open(path)?))
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, ::djg_l10n::t!("无法解析密钥文件，原件已保留。"))),
    }
}

fn private_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    options
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(djg_core::new_id());
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn 损坏文件保留原件并报告状态() {
        let dir = TestDir::new();
        let path = dir.0.join("credentials.json");
        fs::write(&path, b"{").unwrap();
        let creds = Credentials::open(path.clone());
        assert_eq!(creds.status(), CredentialStatus::Corrupt);
        assert_eq!(creds.set("a", "new").unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read(&path).unwrap(), b"{");
        assert!(creds.get("a").is_none());
    }

    #[test]
    fn 文件不存在算正常而目录占位算读不了() {
        let dir = TestDir::new();
        let missing = Credentials::open(dir.0.join("credentials.json"));
        assert_eq!(missing.status(), CredentialStatus::Ready);
        missing.set("a", " key ").unwrap();
        assert_eq!(missing.get("a").as_deref(), Some("key"));

        let blocked = dir.0.join("blocked.json");
        fs::create_dir(&blocked).unwrap();
        assert_eq!(Credentials::open(blocked).status(), CredentialStatus::Corrupt);
    }

    #[test]
    fn 合并不同条目且报告同一条目的冲突() {
        let dir = TestDir::new();
        let path = dir.0.join("credentials.json");
        let a = Credentials::open(path.clone());
        let b = Credentials::open(path.clone());
        a.set("a", "first").unwrap();
        b.set("b", "second").unwrap();
        assert!(a.set("b", "new").is_err());
        assert_eq!(a.get("b").as_deref(), Some("second"));
        fs::write(dir.0.join("bad-staging"), b"x").unwrap();
        fs::remove_dir(dir.0.join("credential-staging")).unwrap();
        fs::rename(dir.0.join("bad-staging"), dir.0.join("credential-staging")).unwrap();
        assert!(a.set("a", "new").is_err());
        assert_eq!(a.get("a").as_deref(), Some("first"));
        assert_eq!(Credentials::open(path).get("b").as_deref(), Some("second"));
    }

    #[test]
    fn 写入前清掉上次遗留的临时文件() {
        let dir = TestDir::new();
        let path = dir.0.join("credentials.json");
        let staging = dir.0.join("credential-staging");
        fs::create_dir(&staging).unwrap();
        fs::write(staging.join("left-over"), b"secret").unwrap();
        Credentials::open(path).set("a", "key").unwrap();
        assert_eq!(fs::read_dir(&staging).unwrap().count(), 0);
    }

    #[test]
    fn 等得到另一个进程释放的锁() {
        let dir = TestDir::new();
        let path = dir.0.join("credentials.json");
        let creds = Credentials::open(path);
        let holder = private_options().read(true).create(true).open(dir.0.join("credentials.lock")).unwrap();
        holder.lock().unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(holder);
        });
        creds.set("a", "key").unwrap();
        release.join().unwrap();
        assert_eq!(creds.get("a").as_deref(), Some("key"));
    }
}
