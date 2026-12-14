//! Process identity and local data for the native development builds.

pub mod installer;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

pub const APP_ID: &str = "com.megalithofficial.basalt-launcher.dev";
pub const APP_NAME: &str = "Basalt Dev";

pub fn os_version() -> Option<String> {
    if cfg!(target_os = "linux") {
        sysinfo::System::kernel_version()
    } else {
        let version = sysinfo::System::os_version()?;
        if cfg!(windows) {
            return windows_java_version(&version).map(str::to_owned);
        }
        Some(version)
    }
}

// sysinfo reports the marketing version and build, Java uses NT major.minor.
fn windows_java_version(version: &str) -> Option<&'static str> {
    match version.split_whitespace().next()? {
        "10" | "11" => Some("10.0"),
        _ => None,
    }
}

pub fn downloads_dir() -> io::Result<PathBuf> {
    dirs::download_dir()
        .filter(|path| path.is_absolute())
        .ok_or_else(|| io::Error::other("Cannot locate the OS Downloads directory"))?
        .canonicalize()
}

pub fn open_browser(page: &str) -> io::Result<()> {
    open::that_detached(page)
}

/// Resolving a path must never create a profile or run recovery.
pub fn data_dir() -> io::Result<PathBuf> {
    let base = dirs::data_dir()
        .filter(|path| path.is_absolute())
        .ok_or_else(|| io::Error::other("Cannot locate the application data directory"))?;
    Ok(base.join(APP_ID))
}

/// Reject existing redirected entries before passing profile paths to file-backed libraries.
pub fn check_local_path(path: &Path) -> io::Result<()> {
    let meta = match path.symlink_metadata() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        other => other?,
    };
    #[cfg(windows)]
    let redirected = {
        use std::os::windows::fs::MetadataExt;
        const REPARSE_POINT: u32 = 0x400;
        meta.file_attributes() & REPARSE_POINT != 0
    };
    #[cfg(not(windows))]
    let redirected = meta.is_symlink();
    if redirected || !(meta.is_dir() || meta.is_file()) {
        return Err(io::Error::other(format!(
            "Unexpected development profile entry: {}",
            path.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.is_file() && meta.nlink() > 1 {
            return Err(io::Error::other("Refusing a hard-linked profile file"));
        }
    }
    Ok(())
}

/// Keep the lock alive until the desktop process closes.
pub struct Profile {
    root: PathBuf,
    lock: File,
}

impl Drop for Profile {
    fn drop(&mut self) {
        // A concurrent fork may hold a duplicate until exec. Release ownership
        // when this session ends even if another descriptor is still open.
        let _ = self.lock.unlock();
    }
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
        check_local_path(&root)?;
        fs::create_dir_all(&root)?;
        let root = root.canonicalize()?;
        let path = root.join("desktop.lock");
        check_local_path(&path)?;
        let lock = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        match lock.try_lock() {
            Ok(()) => Ok(Self { root, lock }),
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
    fn windows_versions_match_java_rule_inputs() {
        for version in ["10 (19045)", "11 (22631)"] {
            assert_eq!(windows_java_version(version), Some("10.0"));
        }
        assert_eq!(windows_java_version("0 ()"), None);
    }

    #[test]
    fn native_builds_use_the_development_identity() {
        assert_eq!(APP_ID, "com.megalithofficial.basalt-launcher.dev");
    }

    #[cfg(unix)]
    #[test]
    fn an_inherited_descriptor_does_not_extend_a_closed_sessions_lock() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join(APP_ID);
        let first = Profile::open_at(root.clone()).unwrap();
        let inherited = first.lock.try_clone().unwrap();
        drop(first);
        let second = Profile::open_at(root.clone()).unwrap();
        drop(inherited);
        assert!(matches!(Profile::open_at(root), Err(e) if e.kind()==io::ErrorKind::WouldBlock));
        drop(second);
    }

    #[test]
    fn only_one_desktop_can_own_a_profile() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join(APP_ID);
        let first = Profile::open_at(root.clone()).unwrap();
        assert_eq!(first.root(), root.canonicalize().unwrap());
        assert!(
            matches!(Profile::open_at(root.clone()), Err(e) if e.kind() == io::ErrorKind::WouldBlock)
        );
        drop(first);
        Profile::open_at(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn allows_a_linked_data_parent_but_never_follows_a_lock_link() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().join("data");
        fs::create_dir(&base).unwrap();
        let parent = temp.path().join("alias");
        std::os::unix::fs::symlink(&base, &parent).unwrap();
        let profile = Profile::open_at(parent.join(APP_ID)).unwrap();
        assert_eq!(profile.root(), base.canonicalize().unwrap().join(APP_ID));
        drop(profile);
        let second = temp.path().join("second");
        fs::create_dir(&second).unwrap();
        let target = temp.path().join("unexpected");
        std::os::unix::fs::symlink(&target, second.join("desktop.lock")).unwrap();
        assert!(Profile::open_at(second).is_err());
        assert!(!target.exists());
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
