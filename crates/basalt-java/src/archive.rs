use super::{Download, Error, Target};
use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Read, Seek},
    path::{Path, PathBuf},
};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

pub struct Staging {
    temp: TempDir,
    root: PathBuf,
    binary: PathBuf,
}

impl Staging {
    pub async fn prepare(
        target: Target,
        runtimes: &Path,
        download: Download,
        mut file: File,
        cancel: impl Future<Output = ()>,
    ) -> Result<Option<Self>, Error> {
        let temp = tempfile::Builder::new()
            .prefix(&format!(".install-{}-", target.key()))
            .tempdir_in(runtimes)?;
        let stop = CancellationToken::new();
        let guard = stop.clone().drop_guard();
        let mut worker = tokio::task::spawn_blocking(move || {
            file.rewind()?;
            let mut hash = Sha256::new();
            let mut buffer = vec![0; 128 * 1024];
            loop {
                if stop.is_cancelled() {
                    return Err(std::io::Error::from(std::io::ErrorKind::Interrupted).into());
                }
                let n = file.read(&mut buffer)?;
                if n == 0 {
                    break;
                }
                hash.update(&buffer[..n]);
            }
            if file.metadata()?.len() != download.size
                || !hex::encode(hash.finalize()).eq_ignore_ascii_case(&download.checksum)
            {
                return Err(Error::Integrity);
            }
            file.rewind()?;
            let payload = temp.path().join("payload");
            fs::create_dir(&payload)?;
            let mut tree = Tree {
                base: &payload,
                remaining: 2 * 1024 * 1024 * 1024,
                stop,
            };
            if download.zip {
                tree.zip(file)?;
            } else {
                tree.tar(file)?;
            }
            let mut roots = fs::read_dir(&payload)?;
            let first = roots.next().ok_or(Error::Archive)??.path();
            let wrapped = roots.next().transpose()?.is_none()
                && !["bin", "jre", "Contents"]
                    .iter()
                    .any(|name| first.ends_with(name));
            Ok((temp, if wrapped { first } else { payload }))
        });
        tokio::pin!(cancel);
        let (temp, root) = tokio::select! {
            biased;
            _ = &mut cancel => { drop(guard); let _ = worker.await; return Ok(None); },
            result = &mut worker => result??,
        };
        let path = tokio::select! {
            biased;
            _ = &mut cancel => return Ok(None),
            result = target.probe(&root) => result?,
        };
        let binary = path
            .strip_prefix(&root)
            .map_err(|_| Error::Archive)?
            .to_owned();
        Ok(Some(Self { temp, root, binary }))
    }

    pub fn publish(self, destination: &Path) -> Result<PathBuf, Error> {
        let backup = destination.with_extension("previous");
        if backup.try_exists()? {
            return Err(std::io::Error::other("Unresolved previous Java installation").into());
        }
        let replace = destination.try_exists()?;
        if replace {
            fs::rename(destination, &backup)?;
        }
        if let Err(error) = fs::rename(&self.root, destination) {
            if replace && let Err(restore) = fs::rename(&backup, destination) {
                let saved = backup;
                return Err(std::io::Error::other(format!(
                    "Cannot restore previous runtime at {}: {restore}",
                    saved.display()
                ))
                .into());
            }
            return Err(error.into());
        }
        if replace {
            fs::remove_dir_all(backup)?;
        }
        drop(self.temp);
        Ok(destination.join(self.binary))
    }
}

struct Tree<'a> {
    base: &'a Path,
    remaining: u64,
    stop: CancellationToken,
}

impl Tree<'_> {
    fn path(&self, raw: &str) -> Result<PathBuf, Error> {
        let raw = raw.trim_end_matches('/');
        if raw.contains(['\\', ':'])
            || raw.contains(char::is_control)
            || raw
                .split('/')
                .any(|s| matches!(s, "" | "." | "..") || s.ends_with([' ', '.']))
        {
            return Err(Error::Archive);
        }
        Ok(self.base.join(raw))
    }

    fn write(
        &mut self,
        path: &Path,
        size: u64,
        executable: bool,
        input: impl Read,
    ) -> Result<(), Error> {
        if self.stop.is_cancelled() {
            return Err(std::io::Error::from(std::io::ErrorKind::Interrupted).into());
        }
        self.remaining = self.remaining.checked_sub(size).ok_or(Error::Archive)?;
        fs::create_dir_all(path.parent().ok_or(Error::Archive)?)?;
        let mut out = File::create_new(path)?;
        if std::io::copy(&mut input.take(size + 1), &mut out)? != size {
            return Err(Error::Archive);
        }
        if executable {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                out.set_permissions(fs::Permissions::from_mode(0o755))?;
            }
        }
        Ok(())
    }

    fn zip(&mut self, file: File) -> Result<(), Error> {
        let mut zip = zip::ZipArchive::new(file)?;
        if zip.len() > 50000 {
            return Err(Error::Archive);
        }
        zip.validate_header_consistency()?;
        for index in 0..zip.len() {
            let entry = zip.by_index(index)?;
            let path = self.path(&entry.name()?)?;
            if entry.is_symlink() {
                return Err(Error::Archive);
            }
            if entry.is_dir() {
                fs::create_dir_all(path)?;
            } else {
                self.write(&path, entry.size(), false, entry)?;
            }
        }
        Ok(())
    }

    fn tar(&mut self, file: File) -> Result<(), Error> {
        let mut tar = tar::Archive::new(GzDecoder::new(file));
        let mut links = Vec::new();
        for (index, entry) in tar.entries()?.enumerate() {
            if index >= 50000 {
                return Err(Error::Archive);
            }
            let entry = entry?;
            let path =
                self.path(std::str::from_utf8(&entry.path_bytes()).map_err(|_| Error::Archive)?)?;
            let kind = entry.header().entry_type();
            if kind.is_dir() {
                fs::create_dir_all(path)?;
            } else if kind.is_file() {
                self.write(
                    &path,
                    entry.size(),
                    entry.header().mode()? & 0o111 != 0,
                    entry,
                )?;
            } else if kind.is_symlink() {
                let link = entry.link_name()?.ok_or(Error::Archive)?.into_owned();
                if link.has_root() {
                    return Err(Error::Archive);
                }
                links.push((path, link));
            } else {
                return Err(Error::Archive);
            }
        }
        // Temurin shares license files via relative links. Materialize files only
        // after all regular entries exist, without creating filesystem links.
        for (path, link) in links {
            let target = path
                .parent()
                .ok_or(Error::Archive)?
                .join(link)
                .canonicalize()?;
            if !target.starts_with(self.base) || !target.is_file() {
                return Err(Error::Archive);
            }
            let file = File::open(target)?;
            self.write(&path, file.metadata()?.len(), false, file)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::{ZipWriter, write::SimpleFileOptions};

    #[test]
    fn windows_zip_preserves_layout_and_rejects_traversal() {
        for (entry, ok) in [
            ("jdk/bin/java.exe", true),
            ("jdk/../escape.exe", false),
            ("jdk/bin/java.exe:other", false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut zip = ZipWriter::new(tempfile::tempfile().unwrap());
            zip.start_file(entry, SimpleFileOptions::default()).unwrap();
            zip.write_all(b"exe").unwrap();
            let mut tree = Tree {
                base: dir.path(),
                remaining: 100,
                stop: CancellationToken::new(),
            };
            assert_eq!(tree.zip(zip.finish().unwrap()).is_ok(), ok);
            if ok {
                assert_eq!(fs::read(dir.path().join(entry)).unwrap(), b"exe");
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn wrong_java_major_never_replaces_the_prior_runtime() {
        use flate2::{Compression, write::GzEncoder};
        use std::future::pending;
        let dir = tempfile::tempdir().unwrap();
        let target = Target::current(17).unwrap();
        let root = dir.path().join(target.key());
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("marker"), b"old").unwrap();
        for major in [21, 17] {
            let script = format!("#!/bin/sh\necho 'openjdk version \"{major}.0.1\"' >&2\n");
            let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
            let mut header = tar::Header::new_gnu();
            header.set_size(script.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            tar.append_data(&mut header, "jdk/bin/java", script.as_bytes())
                .unwrap();
            let bytes = tar.into_inner().unwrap().finish().unwrap();
            let mut file = tempfile::tempfile().unwrap();
            file.write_all(&bytes).unwrap();
            let download = Download {
                url: basalt_core::Endpoints::default().temurin,
                size: bytes.len() as u64,
                checksum: hex::encode(Sha256::digest(&bytes)),
                zip: false,
            };
            let result = Staging::prepare(target, dir.path(), download, file, pending()).await;
            assert_eq!(fs::read(root.join("marker")).unwrap(), b"old");
            if major == 21 {
                assert!(matches!(result, Err(Error::Probe(17))));
            } else {
                let path = result.unwrap().unwrap().publish(&root).unwrap();
                assert_eq!(path, root.join("bin/java"));
                assert!(!root.join("marker").exists());
            }
        }
    }
}
