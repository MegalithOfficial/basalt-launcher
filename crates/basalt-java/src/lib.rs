//! Managed Temurin runtimes. Network requests and profile ownership stay in basalt-app.
mod archive;
mod discovery;
pub use archive::Staging;
use basalt_core::{Endpoints, Url};
use basalt_platform::check_local_path;
pub use discovery::{Runtime, discover, discover_installer, select};
use serde::Deserialize;
use std::{
    fs, io,
    path::{Path, PathBuf},
};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Expected a Java major between 8 and 99")]
    Major,
    #[error("Unsupported Java platform")]
    Platform,
    #[error("No Temurin runtime for Java {0} on this platform")]
    Unavailable(u32),
    #[error("Invalid Temurin release metadata")]
    Metadata,
    #[error("Invalid Temurin response: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Java archive size or SHA-256 mismatch")]
    Integrity,
    #[error("Unsafe or unsupported Java archive entry")]
    Archive,
    #[error("Java installation error: {0}")]
    Io(#[from] io::Error),
    #[error("Java ZIP error: {0}")]
    Zip(#[from] zip::result::ZipError),
    #[error("Expected a working Java {0} runtime")]
    Probe(u32),
    #[error("Java extraction worker failed: {0}")]
    Worker(#[from] tokio::task::JoinError),
}

#[derive(Clone, Copy, Debug)]
pub struct Target {
    pub major: u32,
    os: &'static str,
    arch: &'static str,
}

#[derive(Deserialize)]
struct Release {
    binaries: Vec<Binary>,
    version_data: Version,
}
#[derive(Deserialize)]
struct Version {
    major: u32,
}
#[derive(Deserialize)]
struct Binary {
    architecture: String,
    os: String,
    image_type: String,
    jvm_impl: String,
    package: Package,
}
#[derive(Deserialize)]
struct Package {
    name: String,
    link: String,
    size: u64,
    checksum: String,
}

#[derive(Debug)]
pub struct Download {
    pub url: Url,
    pub size: u64,
    checksum: String,
    zip: bool,
}

impl Target {
    pub fn current(major: u32) -> Result<Self, Error> {
        if !(8..=99).contains(&major) {
            return Err(Error::Major);
        }
        let os = match std::env::consts::OS {
            "macos" => "mac",
            os @ ("linux" | "windows") => os,
            _ => return Err(Error::Platform),
        };
        let arch = match std::env::consts::ARCH {
            "x86_64" => "x64",
            "x86" => "x32",
            arch @ ("aarch64" | "arm" | "s390x" | "riscv64") => arch,
            "powerpc64" if cfg!(target_endian = "little") => "ppc64le",
            _ => return Err(Error::Platform),
        };
        Ok(Self { major, os, arch })
    }

    pub fn key(self) -> String {
        format!("temurin-{}-{}-{}", self.major, self.os, self.arch)
    }

    pub fn query(self, endpoints: &Endpoints, image: &str) -> Url {
        endpoints.java_releases(self.major, self.os, self.arch, image)
    }

    pub fn resolve(
        self,
        endpoints: &Endpoints,
        image: &str,
        data: &[u8],
    ) -> Result<Option<Download>, Error> {
        let releases: Vec<Release> = serde_json::from_slice(data)?;
        let Some(release) = releases.into_iter().next() else {
            return Ok(None);
        };
        if release.version_data.major != self.major {
            return Err(Error::Metadata);
        }
        if release.binaries.is_empty() {
            return Ok(None);
        }
        let package = release
            .binaries
            .into_iter()
            .find(|b| {
                b.os == self.os
                    && b.architecture == self.arch
                    && b.image_type == image
                    && b.jvm_impl == "hotspot"
            })
            .ok_or(Error::Metadata)?
            .package;
        let zip = self.os == "windows";
        let ext = if zip { ".zip" } else { ".tar.gz" };
        if !package.name.ends_with(ext)
            || package.checksum.len() != 64
            || !package.checksum.bytes().all(|c| c.is_ascii_hexdigit())
            || !(1..=512 * 1024 * 1024).contains(&package.size)
        {
            return Err(Error::Metadata);
        }
        let url = endpoints
            .java_archive(&package.link, self.major, &package.name)
            .ok_or(Error::Metadata)?;
        Ok(Some(Download {
            url,
            size: package.size,
            checksum: package.checksum,
            zip,
        }))
    }

    pub fn clean_interrupted(self, runtimes: &Path) -> Result<(), Error> {
        let prefix = format!(".install-{}-", self.key());
        for entry in fs::read_dir(runtimes)? {
            let entry = entry?;
            if entry.file_name().to_string_lossy().starts_with(&prefix)
                && entry.file_type()?.is_dir()
            {
                check_local_path(&entry.path())?;
                fs::remove_dir_all(entry.path())?;
            }
        }
        Ok(())
    }

    pub async fn installed(self, runtimes: &Path) -> Result<Option<PathBuf>, Error> {
        let root = runtimes.join(self.key());
        check_local_path(&root)?;
        let backup = root.with_extension("previous");
        check_local_path(&backup)?;
        if !root.try_exists()? {
            if !backup.try_exists()? {
                return Ok(None);
            }
            fs::rename(&backup, &root)?;
        }
        match self.probe(&root).await {
            Ok(path) => {
                if backup.is_dir() {
                    fs::remove_dir_all(backup)?;
                }
                Ok(Some(path))
            }
            Err(Error::Probe(_)) if backup.is_dir() => {
                let old = self.probe(&backup).await?;
                let relative = old.strip_prefix(&backup).map_err(|_| Error::Archive)?;
                let invalid = tempfile::tempdir_in(runtimes)?;
                fs::rename(&root, invalid.path().join("invalid"))?;
                fs::rename(&backup, &root)?;
                Ok(Some(root.join(relative)))
            }
            Err(Error::Probe(_)) => Ok(None),
            Err(error) => Err(error),
        }
    }

    async fn probe(self, root: &Path) -> Result<PathBuf, Error> {
        let name = if cfg!(windows) { "java.exe" } else { "java" };
        for parts in [&["bin"][..], &["Contents", "Home", "bin"], &["jre", "bin"]] {
            let mut path = root.to_owned();
            for part in parts {
                path.push(part);
                check_local_path(&path)?;
            }
            path.push(name);
            check_local_path(&path)?;
            if !path.is_file() {
                continue;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if path.metadata()?.permissions().mode() & 0o111 == 0 {
                    continue;
                }
            }
            if discovery::probe(&path).await? == Some(self.major) {
                return Ok(path);
            }
        }
        Err(Error::Probe(self.major))
    }

    pub fn runtimes(profile: &Path) -> Result<PathBuf, Error> {
        let root = profile.join("runtimes");
        check_local_path(&root)?;
        fs::create_dir_all(&root)?;
        Ok(root)
    }
}

fn parse_major(output: &str) -> Option<u32> {
    let (_, text) = output.split_once("version \"")?;
    let (version, _) = text.split_once('"')?;
    let version = version.strip_prefix("1.").unwrap_or(version);
    version
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_java_versions_and_nearest_suitable_runtime() {
        assert_eq!(parse_major("java version \"1.8.0_422\""), Some(8));
        assert_eq!(parse_major("openjdk version \"21-ea\""), Some(21));
        let runtimes = [25, 8, 21, 17].map(|major| Runtime {
            major,
            path: format!("java-{major}").into(),
        });
        assert_eq!(select(&runtimes, 17).unwrap().major, 17);
        assert_eq!(select(&runtimes, 18).unwrap().major, 21);
        assert_eq!(select(&runtimes, 26).unwrap().major, 25);
    }

    #[test]
    fn absent_jre_allows_fallback_but_wrong_platform_does_not() {
        let target = Target::current(17).unwrap();
        let endpoints = Endpoints::default();
        let mut data = serde_json::json!([{"version_data":{"major":17},"binaries":[]}]);
        assert!(
            target
                .resolve(&endpoints, "jre", &serde_json::to_vec(&data).unwrap())
                .unwrap()
                .is_none()
        );
        data[0]["binaries"] = serde_json::json!([{"os":"other","architecture":target.arch,"image_type":"jre","jvm_impl":"hotspot","package":{"size":1,"name":"a.tar.gz","link":"https://github.com/adoptium/temurin17-binaries/releases/download/tag/a.tar.gz","checksum":"a".repeat(64)}}]);
        assert!(matches!(
            target.resolve(&endpoints, "jre", &serde_json::to_vec(&data).unwrap()),
            Err(Error::Metadata)
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn restores_a_working_backup_if_current_java_is_unusable() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let target = Target::current(17).unwrap();
        let root = dir.path().join(target.key());
        let backup = root.with_extension("previous");
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::write(root.join("bin/java"), "not executable").unwrap();
        fs::create_dir_all(backup.join("bin")).unwrap();
        let java = backup.join("bin/java");
        fs::write(&java, "#!/bin/sh\necho 'openjdk version \"17.0.1\"'\n").unwrap();
        fs::set_permissions(&java, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            target.installed(dir.path()).await.unwrap(),
            Some(root.join("bin/java"))
        );
        assert!(!backup.exists());
        assert_eq!(
            target.installed(dir.path()).await.unwrap(),
            Some(root.join("bin/java"))
        );
    }
}
