//! Per-user singleton coordinator lock (H03) using an OS `flock` on a private
//! lock file. The kernel releases the lock automatically if the process exits
//! or crashes, so a stale lock file never blocks startup.
//!
//! The lock file is intentionally not unlinked on drop: unlinking a held
//! `flock` file lets a second process create and lock a new inode while the
//! first still runs. The file content only carries a diagnostic pid.

use std::fmt;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub enum LockError {
    AlreadyRunning { pid: Option<u32>, path: PathBuf },
    Io(std::io::Error),
}

impl fmt::Display for LockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LockError::AlreadyRunning { pid, path } => match pid {
                Some(pid) => write!(
                    f,
                    "singleton lock {} is held by pid {pid}",
                    path.display()
                ),
                None => write!(f, "singleton lock {} is already held", path.display()),
            },
            LockError::Io(e) => write!(f, "lock error: {e}"),
        }
    }
}

impl std::error::Error for LockError {}

impl From<std::io::Error> for LockError {
    fn from(e: std::io::Error) -> Self {
        LockError::Io(e)
    }
}

pub struct SingletonLock {
    file: File,
    path: PathBuf,
    pid: u32,
}

impl SingletonLock {
    /// Tries to acquire the singleton lock without blocking. Returns
    /// `AlreadyRunning { pid }` when another live process holds it.
    pub fn try_acquire(path: &Path) -> Result<SingletonLock, LockError> {
        if let Some(parent) = path.parent() {
            hope_state::fsutil::ensure_private_dir(parent)?;
        }
        let mut file = hope_state::fsutil::open_private_file_rw(path)?;
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            let would_block = err.raw_os_error() == Some(libc::EWOULDBLOCK)
                || err.raw_os_error() == Some(libc::EAGAIN)
                || err.kind() == std::io::ErrorKind::WouldBlock;
            if would_block {
                return Err(LockError::AlreadyRunning {
                    pid: read_pid(&mut file),
                    path: path.to_path_buf(),
                });
            }
            return Err(LockError::Io(err));
        }
        let pid = std::process::id();
        let content = format!("{pid}\n");
        file.set_len(0)?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(content.as_bytes())?;
        file.flush()?;
        Ok(SingletonLock {
            file,
            path: path.to_path_buf(),
            pid,
        })
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn file(&self) -> &File {
        &self.file
    }
}

fn read_pid(file: &mut File) -> Option<u32> {
    let mut text = String::new();
    file.seek(SeekFrom::Start(0)).ok()?;
    file.read_to_string(&mut text).ok()?;
    text.trim().parse::<u32>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_acquire_reports_holder_and_unlock_releases() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("coordinator.lock");
        let first = SingletonLock::try_acquire(&path).unwrap();
        assert_eq!(first.pid(), std::process::id());

        match SingletonLock::try_acquire(&path) {
            Err(LockError::AlreadyRunning { pid, path: reported }) => {
                assert_eq!(pid, Some(std::process::id()));
                assert_eq!(reported, path);
            }
            Err(other) => panic!("unexpected error: {other}"),
            Ok(_) => panic!("second lock must fail while first is held"),
        }

        drop(first);
        let again = SingletonLock::try_acquire(&path).unwrap();
        assert_eq!(again.pid(), std::process::id());
        // Lock file is private.
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}
