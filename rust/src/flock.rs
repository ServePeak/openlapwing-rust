//! Process-lifetime advisory lock: `$DATA/lapwing.lock` via
//! `libc::flock(LOCK_EX|LOCK_NB)` on Unix and `LockFileEx`
//! (`LOCKFILE_EXCLUSIVE_LOCK|LOCKFILE_FAIL_IMMEDIATELY`) on Windows. Held for
//! the whole process lifetime by keeping [`FileLock`] alive in `main`; dropped
//! (and thus released) only when the process exits.

use std::fs::{File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(unix)]
use std::os::unix::io::AsRawFd;

#[cfg(windows)]
use std::os::windows::io::AsRawHandle;

pub struct FileLock {
    file: File,
    path: PathBuf,
}

impl FileLock {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        #[cfg(unix)]
        unsafe {
            // Closing the fd on drop releases the lock; explicit unlock first
            // is belt-and-braces and harmless if it races process exit.
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
        #[cfg(windows)]
        unsafe {
            use windows_sys::Win32::Storage::FileSystem::UnlockFileEx;
            use windows_sys::Win32::System::IO::OVERLAPPED;
            let mut overlapped: OVERLAPPED = std::mem::zeroed();
            UnlockFileEx(self.file.as_raw_handle(), 0, 1, 0, &mut overlapped);
        }
    }
}

/// Try to acquire the exclusive lock non-blocking. Fails with
/// `AlreadyExists` when another lapwingd instance holds it.
pub fn try_acquire(path: &Path) -> io::Result<FileLock> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let mut file = opts.open(path)?;

    #[cfg(unix)]
    {
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EWOULDBLOCK) || err.raw_os_error() == Some(libc::EACCES) {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!(
                        "lapwing.lock is already held ({}): another lapwingd instance is running for this data directory — exiting",
                        path.display()
                    ),
                ));
            }
            return Err(err);
        }
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::ERROR_LOCK_VIOLATION;
        use windows_sys::Win32::Storage::FileSystem::{
            LockFileEx, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY,
        };
        use windows_sys::Win32::System::IO::OVERLAPPED;
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        let ok = unsafe {
            LockFileEx(
                file.as_raw_handle(),
                LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                0,
                1,
                0,
                &mut overlapped,
            )
        };
        if ok == 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32) {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!(
                        "lapwing.lock is already held ({}): another lapwingd instance is running for this data directory — exiting",
                        path.display()
                    ),
                ));
            }
            return Err(err);
        }
    }

    // Record our pid for humans debugging a stale lock file.
    let _ = file.set_len(0);
    let _ = file.seek(SeekFrom::Start(0));
    let _ = writeln!(file, "{}", std::process::id());
    let _ = file.flush();
    let _ = crate::paths::chmod_0600(path);
    Ok(FileLock {
        file,
        path: path.to_path_buf(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_acquire_fails_while_first_held() {
        let dir = std::env::temp_dir().join(format!("lapwingd-flock-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("lapwing.lock");
        let first = try_acquire(&path).expect("first lock");
        let second = try_acquire(&path);
        assert!(second.is_err(), "second flock must fail while first is held");
        let err = second.err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert!(err.to_string().contains("already held"), "error: {err}");
        drop(first);
        // After release a fresh acquire succeeds (same process, new fd).
        let third = try_acquire(&path).expect("lock after release");
        drop(third);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
