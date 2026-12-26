//! Filesystem helpers enforcing private per-user storage permissions.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

pub fn euid() -> u32 {
    unsafe { libc::geteuid() as u32 }
}

/// Ensures `path` exists as a real directory (not a symlink), owned by the
/// current user, with mode 0700. Existing permissions are tightened to 0700.
pub fn ensure_private_dir(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "{} exists but is not a real directory (refusing symlink/file)",
                        path.display()
                    ),
                ));
            }
            if meta.uid() != euid() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("{} is not owned by the current user", path.display()),
                ));
            }
            if meta.mode() & 0o777 != 0o700 {
                fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
            }
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(path)?;
            // Re-check after creation (a racing symlink would be detected here).
            let meta = fs::symlink_metadata(path)?;
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{} was not created as a real directory", path.display()),
                ));
            }
            if meta.uid() != euid() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("{} is not owned by the current user", path.display()),
                ));
            }
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
            Ok(())
        }
        Err(e) => Err(e),
    }
}

/// Opens (creating if needed) a regular file owned by the current user with
/// mode 0600. Refuses symlinks (O_NOFOLLOW) and non-regular files.
pub fn open_private_file_rw(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        ));
    }
    if meta.uid() != euid() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} is not owned by the current user", path.display()),
        ));
    }
    if meta.mode() & 0o777 != 0o600 {
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

/// Creates/validates a private regular file and drops the handle.
pub fn ensure_private_file(path: &Path) -> io::Result<()> {
    drop(open_private_file_rw(path)?);
    Ok(())
}

/// Best-effort local filesystem validation for WAL eligibility. Network,
/// FUSE-like and unknown filesystems return false so the journal falls back to
/// the rollback journal (as required by `docs/DATABASE-DESIGN.md`).
#[cfg(target_os = "macos")]
pub fn is_local_filesystem(path: &Path) -> bool {
    use std::ffi::{CStr, CString};
    use std::mem;
    use std::os::unix::ffi::OsStrExt;
    let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut st: libc::statfs = unsafe { mem::zeroed() };
    let r = unsafe { libc::statfs(cpath.as_ptr(), &mut st) };
    if r != 0 {
        return false;
    }
    let name = unsafe { CStr::from_ptr(st.f_fstypename.as_ptr()) }
        .to_string_lossy()
        .to_lowercase();
    matches!(
        name.as_str(),
        "apfs" | "hfs" | "htfs" | "ufs" | "ext2" | "ext3" | "ext4" | "xfs" | "btrfs" | "tmpfs"
            | "zfs" | "overlay"
    )
}

#[cfg(target_os = "linux")]
pub fn is_local_filesystem(path: &Path) -> bool {
    use std::ffi::CString;
    use std::mem;
    use std::os::unix::ffi::OsStrExt;
    let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut st: libc::statfs = unsafe { mem::zeroed() };
    let r = unsafe { libc::statfs(cpath.as_ptr(), &mut st) };
    if r != 0 {
        return false;
    }
    let magic = st.f_type as i64;
    matches!(
        magic,
        0xEF53                  // ext2/3/4
            | 0x58465342        // xfs
            | 0x9123683E        // btrfs
            | 0x01021994        // tmpfs
            | 0x794c7630        // overlayfs
            | 0x2FC12FC1        // zfs
            | 0x1A              // some APFS/Linuxes
    )
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn is_local_filesystem(_path: &Path) -> bool {
    false
}
