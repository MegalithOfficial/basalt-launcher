//! Process identity and local data for the native development builds.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

pub const APP_ID: &str = "com.megalithofficial.basalt-launcher.dev";
pub const APP_NAME: &str = "Basalt Dev";

/// Resolving a path must never create a profile or run recovery.
pub fn data_dir() -> io::Result<PathBuf> {
    let base = dirs::data_dir()
        .filter(|path| path.is_absolute())
        .ok_or_else(|| io::Error::other("Cannot locate the application data directory"))?;
    Ok(base.join(APP_ID))
}

/// Keep the lock alive until the desktop process closes.
pub struct Profile {
    root: PathBuf,
    _lock: File,
}

impl Profile {
    pub fn open() -> io::Result<Self> {
        Self::open_at(data_dir()?)
    }

    #[cfg(feature = "test-support")]
    pub fn for_test(base: &Path) -> io::Result<Self> {
        Self::open_at(base.join(APP_ID))
    }

    fn open_at(root: PathBuf) -> io::Result<Self> {
        fs::create_dir_all(&root)?;
        if root.symlink_metadata()?.file_type().is_symlink() {
            return Err(io::Error::other(
                "The Basalt Dev directory must not be a symlink",
            ));
        }
        let lock = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(root.join("desktop.lock"))?;
        match lock.try_lock() {
            Ok(()) => Ok(Self { root, _lock: lock }),
            Err(fs::TryLockError::WouldBlock) => Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "Basalt Dev is already running",
            )),
            Err(fs::TryLockError::Error(err)) => Err(err),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_builds_use_the_development_identity() {
        assert_eq!(APP_ID, "com.megalithofficial.basalt-launcher.dev");
    }

    #[test]
    fn only_one_desktop_can_own_a_profile() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join(APP_ID);
        let first = Profile::open_at(root.clone()).unwrap();
        assert_eq!(first.root(), root);
        assert!(
            matches!(Profile::open_at(root.clone()), Err(e) if e.kind() == io::ErrorKind::WouldBlock)
        );
        drop(first);
        Profile::open_at(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn redirected_dev_directory_does_not_open_production() {
        let temp = tempfile::tempdir().unwrap();
        let production = temp.path().join("com.megalithofficial.basalt-launcher");
        fs::create_dir(&production).unwrap();
        let root = temp.path().join(APP_ID);
        std::os::unix::fs::symlink(&production, &root).unwrap();
        assert!(Profile::open_at(root).is_err());
        assert_eq!(production.read_dir().unwrap().count(), 0);
    }
}
