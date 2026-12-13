use crate::{CacheProgress, Error, Metadata, Session, assets::library_path};
use basalt_minecraft::LibraryPlan;
use basalt_platform::check_local_path;
use sha1::{Digest, Sha1};
use std::{
    collections::HashSet,
    fs::File,
    io::{self, Cursor, Read, Write},
    path::{Path, PathBuf},
};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use zip::ZipArchive;

const MAX_JAR: u64 = 32 * 1024 * 1024;
const MAX_EXPANDED: u64 = 256 * 1024 * 1024;
const MAX_ENTRIES: usize = 4096;

#[derive(Debug, thiserror::Error)]
pub enum NativeError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Zip(#[from] zip::result::ZipError),
    #[error(transparent)]
    Worker(#[from] tokio::task::JoinError),
    #[error("Native archive changed after verification: {0}")]
    Integrity(PathBuf),
    #[error("Invalid or colliding native entry: {0}")]
    Entry(String),
    #[error("Native archive exceeds extraction limits")]
    Limit,
}

/// Keep alive until the JVM exits. The classpath excludes the game client.
#[derive(Debug)]
pub struct PreparedLibraries {
    pub classpath: Vec<PathBuf>,
    directory: TempDir,
    pub native_files: usize,
}

impl PreparedLibraries {
    pub fn natives_dir(&self) -> &Path {
        self.directory.path()
    }
}

struct Archive {
    path: PathBuf,
    sha1: String,
    size: u64,
    exclude: Vec<String>,
}

pub(super) struct LibraryInputs {
    root: PathBuf,
    classpath: Vec<PathBuf>,
    archives: Vec<Archive>,
}

impl LibraryInputs {
    pub(super) fn new(root: &Path, plan: &LibraryPlan<'_>) -> Self {
        let libraries = root.join("libraries");
        let mut on_classpath = HashSet::new();
        let classpath = plan
            .classpath
            .iter()
            .copied()
            .chain(plan.natives.iter().map(|(file, _)| *file))
            .filter(|file| on_classpath.insert(&file.sha1))
            .map(|file| library_path(&libraries, &file.sha1))
            .collect();
        let mut seen = HashSet::new();
        let archives = plan
            .natives
            .iter()
            .filter(|(file, exclude)| seen.insert((&file.sha1, *exclude)))
            .map(|(file, exclude)| Archive {
                path: library_path(&libraries, &file.sha1),
                sha1: file.sha1.clone(),
                size: file.size,
                exclude: exclude.to_vec(),
            })
            .collect();
        Self {
            root: root.to_owned(),
            classpath,
            archives,
        }
    }

    fn extract(self, stop: &CancellationToken) -> Result<PreparedLibraries, NativeError> {
        let directory = tempfile::Builder::new()
            .prefix("natives-")
            .tempdir_in(&self.root)?;
        check_local_path(&self.root.join("libraries"))?;
        let mut names = HashSet::new();
        let mut bytes = MAX_EXPANDED;
        let mut entries = MAX_ENTRIES;
        let mut buffer = vec![0; 64 * 1024];
        for archive in self.archives {
            stop_check(stop)?;
            let mut zip = archive.open()?;
            entries = entries.checked_sub(zip.len()).ok_or(NativeError::Limit)?;
            zip.validate_header_consistency()?;
            for index in 0..zip.len() {
                stop_check(stop)?;
                let mut entry = zip.by_index(index)?;
                let name = entry.name()?;
                if entry.is_dir()
                    || name.starts_with("META-INF/")
                    || archive
                        .exclude
                        .iter()
                        .any(|prefix| name.starts_with(prefix))
                {
                    continue;
                }
                let leaf = name.rsplit('/').next().unwrap_or_default();
                if !entry.is_file()
                    || !valid_name(&name, leaf)
                    || !names.insert(leaf.to_ascii_lowercase())
                {
                    return Err(NativeError::Entry(name.into_owned()));
                }
                let size = entry.size();
                bytes = bytes.checked_sub(size).ok_or(NativeError::Limit)?;
                let mut out = File::create_new(directory.path().join(leaf))?;
                // Read through EOF for the CRC, but never publish excess bytes.
                let mut remaining = size;
                loop {
                    stop_check(stop)?;
                    let read = entry.read(&mut buffer)?;
                    if read == 0 {
                        break;
                    }
                    remaining = remaining
                        .checked_sub(read as u64)
                        .ok_or(NativeError::Limit)?;
                    out.write_all(&buffer[..read])?;
                }
                if remaining != 0 {
                    return Err(NativeError::Integrity(archive.path));
                }
            }
        }
        Ok(PreparedLibraries {
            classpath: self.classpath,
            directory,
            native_files: names.len(),
        })
    }
}

fn stop_check(stop: &CancellationToken) -> io::Result<()> {
    if stop.is_cancelled() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    Ok(())
}

impl Archive {
    fn open(&self) -> Result<ZipArchive<Cursor<Vec<u8>>>, NativeError> {
        if self.size > MAX_JAR {
            return Err(NativeError::Limit);
        }
        if let Some(parent) = self.path.parent() {
            check_local_path(parent)?;
        }
        check_local_path(&self.path)?;
        // Parse the same bounded snapshot we hash, even if the cache changes during extraction.
        let mut data = Vec::new();
        File::open(&self.path)?
            .take(self.size + 1)
            .read_to_end(&mut data)?;
        if data.len() as u64 != self.size || format!("{:x}", Sha1::digest(&data)) != self.sha1 {
            return Err(NativeError::Integrity(self.path.clone()));
        }
        Ok(ZipArchive::new(Cursor::new(data))?)
    }
}

fn valid_name(name: &str, leaf: &str) -> bool {
    if name.split('/').any(|part| matches!(part, "" | "." | ".."))
        || name.contains(['\\', ':'])
        || name.contains(char::is_control)
        || !leaf
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-+".contains(&b))
        || leaf.ends_with('.')
    {
        return false;
    }
    let stem = leaf
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        && !matches!(
            stem.as_bytes(),
            [b'C', b'O', b'M', b'0'..=b'9'] | [b'L', b'P', b'T', b'0'..=b'9']
        )
}

impl Session {
    pub async fn prepare_libraries(
        &mut self,
        id: &str,
        cancel: impl Future<Output = ()>,
        report: impl FnMut(CacheProgress),
    ) -> Result<Metadata<PreparedLibraries>, Error> {
        tokio::pin!(cancel);
        let metadata = self.cache_libraries(id, &mut cancel, report).await?;
        let (_, inputs) = metadata.value;
        let stop = CancellationToken::new();
        let guard = stop.clone().drop_guard();
        let mut worker = tokio::task::spawn_blocking(move || inputs.extract(&stop));
        let value = tokio::select! {
            biased;
            _ = &mut cancel => {
                drop(guard);
                let _ = worker.await;
                return Err(Error::Cancelled);
            }
            result = &mut worker => result.map_err(NativeError::Worker)??,
        };
        Ok(Metadata {
            value,
            warnings: metadata.warnings,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use basalt_minecraft::LibraryFile;
    use std::fs;
    use zip::{ZipWriter, write::SimpleFileOptions};

    fn jar(root: &Path, names: &[&str]) -> LibraryFile {
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        for name in names {
            if *name == "link" {
                zip.add_symlink("link", "../outside", SimpleFileOptions::default())
                    .unwrap();
            } else {
                zip.start_file(*name, SimpleFileOptions::default()).unwrap();
                zip.write_all(name.as_bytes()).unwrap();
            }
        }
        let data = zip.finish().unwrap().into_inner();
        let sha1 = format!("{:x}", Sha1::digest(&data));
        let path = library_path(&root.join("libraries"), &sha1);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, &data).unwrap();
        LibraryFile {
            sha1,
            size: data.len() as u64,
            url: String::new(),
        }
    }

    #[test]
    fn independent_launches_flatten_only_legacy_natives_and_remove_their_own_files() {
        let root = tempfile::tempdir().unwrap();
        let modern = jar(root.path(), &["modern.so"]);
        let native = jar(
            root.path(),
            &["META-INF/MANIFEST.MF", "skip/hidden.so", "x64/game.so"],
        );
        let exclusions = ["skip/".to_owned()];
        let plan = LibraryPlan {
            classpath: vec![&modern],
            natives: vec![(&native, &exclusions), (&native, &exclusions)],
            ..Default::default()
        };
        let launch = || {
            LibraryInputs::new(root.path(), &plan)
                .extract(&CancellationToken::new())
                .unwrap()
        };
        let first = launch();
        let second = launch();
        assert_eq!(first.classpath.len(), 2);
        assert!(first.classpath[0].ends_with(format!("{}.jar", modern.sha1)));
        let path = first.natives_dir().to_owned();
        assert_ne!(path, second.natives_dir());
        assert_eq!(path.read_dir().unwrap().count(), 1);
        assert_eq!(fs::read(path.join("game.so")).unwrap(), b"x64/game.so");
        drop(first);
        assert!(!path.exists());
        assert!(second.natives_dir().join("game.so").exists());
    }

    #[test]
    fn invalid_entries_roll_back_files_already_extracted_from_another_jar() {
        let root = tempfile::tempdir().unwrap();
        let good = jar(root.path(), &["first/game.dll"]);
        for name in [
            "second/GAME.dll",
            "../escape.dll",
            "NUL.dll",
            "game.dll:ads",
            "link",
        ] {
            let bad = jar(root.path(), &[name]);
            let plan = LibraryPlan {
                natives: vec![(&good, &[]), (&bad, &[])],
                ..Default::default()
            };
            let result = LibraryInputs::new(root.path(), &plan).extract(&CancellationToken::new());
            assert!(
                matches!(result, Err(NativeError::Entry(_))),
                "{name}: {result:?}"
            );
            assert_eq!(root.path().read_dir().unwrap().count(), 1);
        }
    }

    #[test]
    fn mismatched_local_and_central_names_fail_even_with_a_valid_download_hash() {
        let root = tempfile::tempdir().unwrap();
        let mut file = jar(root.path(), &["foo.so"]);
        let mut data = fs::read(library_path(&root.path().join("libraries"), &file.sha1)).unwrap();
        let offset = data.windows(6).position(|w| w == b"foo.so").unwrap();
        data[offset] = b'x';
        file.sha1 = format!("{:x}", Sha1::digest(&data));
        let plan = LibraryPlan {
            natives: vec![(&file, &[])],
            ..Default::default()
        };
        let input = LibraryInputs::new(root.path(), &plan);
        let path = &input.archives[0].path;
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
        assert!(matches!(
            input.extract(&CancellationToken::new()),
            Err(NativeError::Zip(_))
        ));
        assert_eq!(root.path().read_dir().unwrap().count(), 1);
    }

    #[test]
    fn cached_jar_replaced_after_download_is_rejected_before_parsing() {
        let root = tempfile::tempdir().unwrap();
        let file = jar(root.path(), &["example.so"]);
        let plan = LibraryPlan {
            natives: vec![(&file, &[])],
            ..Default::default()
        };
        let input = LibraryInputs::new(root.path(), &plan);
        fs::write(&input.archives[0].path, vec![0; file.size as usize]).unwrap();
        assert!(matches!(
            input.extract(&CancellationToken::new()),
            Err(NativeError::Integrity(_))
        ));
        assert_eq!(root.path().read_dir().unwrap().count(), 1);
    }
}
