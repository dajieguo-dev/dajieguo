//! 进程在账本里的身份：一个随机名字，加一把整个进程生命期内持有的咨询锁文件。
//! 别的进程拿得到这把锁，就说明持有者已经退出（崩溃、被杀、断电都一样）。

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

pub struct Owner {
    nonce: String,
    dir: Option<PathBuf>,
    lock: Option<File>,
}

impl Owner {
    pub fn acquire(dir: &Path) -> Self {
        let nonce = uuid::Uuid::new_v4().simple().to_string();
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        if builder.create(dir).is_err() {
            return Self { nonce, dir: None, lock: None };
        }
        // 目录级锁串行化 sweep_stale 与新锁创建，避免并发进程把尚未 try_lock 的新锁文件误删。
        let dir_lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(dir.join(".owners.lock"))
            .ok()
            .filter(|file| crate::atomic::lock_with_grace(file, std::time::Duration::from_millis(500)).is_ok());
        // 仅在确实拿到目录级锁时才清扫陈旧锁文件，避免超时无锁清扫误删并发进程刚创建的新锁。
        if dir_lock.is_some() {
            sweep_stale(dir);
        }
        let lock = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(dir.join(format!("{nonce}.lock")))
            .ok()
            .filter(|file| file.try_lock().is_ok());
        Self { nonce, dir: Some(dir.to_path_buf()), lock }
    }

    /// 没有锁文件的身份，只给单元测试用。
    pub fn detached() -> Self {
        Self { nonce: uuid::Uuid::new_v4().simple().to_string(), dir: None, lock: None }
    }

    pub fn nonce(&self) -> &str {
        &self.nonce
    }

    /// 名字为 `nonce` 的进程是否还活着。无法判断时按「活着」处理，宁可不动别人的请求。
    pub fn is_alive(&self, nonce: &str) -> bool {
        if nonce == self.nonce {
            return true;
        }
        let Some(dir) = &self.dir else { return true };
        let path = dir.join(format!("{nonce}.lock"));
        // Windows 上排他锁要求句柄具备写权限，不能用只读的 File::open。
        match OpenOptions::new().read(true).write(true).open(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(_) => true,
            Ok(file) => match file.try_lock() {
                Ok(()) => {
                    drop(file);
                    let _ = std::fs::remove_file(path);
                    false
                }
                Err(_) => true,
            },
        }
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        if let (Some(dir), Some(_)) = (&self.dir, &self.lock) {
            self.lock = None;
            let _ = std::fs::remove_file(dir.join(format!("{}.lock", self.nonce)));
        }
    }
}

/// 清掉已经没人持有的锁文件。
fn sweep_stale(dir: &Path) {
    let Ok(listing) = std::fs::read_dir(dir) else { return };
    for entry in listing.flatten() {
        let path = entry.path();
        if path.file_name().is_some_and(|name| name == ".owners.lock") {
            continue;
        }
        if path.extension().is_some_and(|ext| ext == "lock")
            && let Ok(file) = OpenOptions::new().read(true).write(true).open(&path)
            && file.try_lock().is_ok()
        {
            drop(file);
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 持有者活着时拿不到锁退出后可以() {
        let dir = std::env::temp_dir().join(format!("djg-owner-{}", uuid::Uuid::new_v4()));
        let a = Owner::acquire(&dir);
        let b = Owner::acquire(&dir);
        assert!(b.is_alive(a.nonce()), "a is still alive");
        let name = a.nonce().to_owned();
        drop(a);
        assert!(!b.is_alive(&name), "a should be considered gone after it exits");
        std::fs::remove_dir_all(dir).ok();
    }
}
