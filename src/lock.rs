//! Locks between processes.

use crate::fsx;
use anyhow::{Context, Result};
use std::fs::{File, TryLockError};
use std::path::Path;

/// An exclusive lock on a file. The system releases it if this process dies.
#[derive(Debug)]
pub struct Lock(File);

impl Lock {
    fn open(path: &Path) -> Result<File> {
        let opened = fsx::open(path, File::options().create(true).truncate(false).write(true));
        opened.with_context(|| format!("cannot open {}", path.display()))
    }

    /// Waits until nobody else has the lock.
    pub fn take(path: &Path) -> Result<Self> {
        let file = Self::open(path)?;
        file.lock().with_context(|| format!("cannot lock {}", path.display()))?;
        Ok(Self(file))
    }

    /// Returns `None` if somebody else has the lock.
    pub fn try_take(path: &Path) -> Result<Option<Self>> {
        let file = Self::open(path)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self(file))),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => Err(error).with_context(|| format!("cannot lock {}", path.display())),
        }
    }

    /// Makes programs that we start from now on hold the lock as well. If we are killed, an installer that
    /// goes on writing into the checkout keeps others away from it.
    pub fn share_with_children(self) -> Self {
        #[cfg(unix)]
        {
            // SAFETY: the descriptor is open, and the call only changes one of its flags.
            unsafe { libc::fcntl(std::os::fd::AsRawFd::as_raw_fd(&self.0), libc::F_SETFD, 0) };
        }
        self
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        // Closing the file is not enough as long as a program that we have started has it open, too.
        let _ = self.0.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lock_is_free_again_after_it_was_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        let held = Lock::take(&path).unwrap();
        assert!(Lock::try_take(&path).unwrap().is_none());
        drop(held);
        assert!(Lock::try_take(&path).unwrap().is_some());
    }

    /// The lock of a checkout is deleted together with it, and somebody may want it at that moment.
    #[cfg(windows)]
    #[test]
    fn a_lock_can_be_taken_while_somebody_deletes_its_file() {
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            DELETE, FILE_DISPOSITION_INFO, FileDispositionInfo, SetFileInformationByHandle,
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        drop(Lock::take(&path).unwrap());
        let file = File::options().access_mode(DELETE).open(&path).unwrap();
        let info = FILE_DISPOSITION_INFO { DeleteFile: true };
        let size = size_of_val(&info) as u32;
        // SAFETY: the handle is open, and `info` is what belongs to this class.
        let ok = unsafe {
            SetFileInformationByHandle(file.as_raw_handle(), FileDispositionInfo, (&raw const info).cast(), size)
        };
        assert_ne!(ok, 0);
        assert_eq!(File::open(&path).unwrap_err().kind(), std::io::ErrorKind::PermissionDenied);
        let deletion = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(50));
            drop(file);
        });
        assert!(Lock::try_take(&path).unwrap().is_some());
        deletion.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_shared_lock_stays_until_the_children_have_ended() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        let lock = Lock::take(&path).unwrap().share_with_children();
        let mut child = std::process::Command::new("/bin/sleep").arg("60").spawn().unwrap();
        // What happens to the file if this process is killed: it is closed, but not unlocked.
        let file = std::mem::ManuallyDrop::new(lock);
        // SAFETY: `file` is never used or dropped again, so that nobody closes the descriptor twice.
        unsafe { libc::close(std::os::fd::AsRawFd::as_raw_fd(&file.0)) };
        assert!(Lock::try_take(&path).unwrap().is_none());
        child.kill().unwrap();
        child.wait().unwrap();
        // Other tests may have started programs in the meantime, which have the file open as well.
        Lock::take(&path).unwrap();
    }
}
