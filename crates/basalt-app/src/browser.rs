//! Resolve restricted files through the user's browser, one page at a time.
use crate::{Error, Session};
use basalt_content::{CurseDownload, ManualFile};
use basalt_core::Url;
use basalt_modpacks::{ClientPlan, Origin};
use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

pub struct BrowserDownload {
    pub file: ManualFile,
    page: Url,
}

impl BrowserDownload {
    pub fn page(&self) -> &str {
        self.page.as_str()
    }

    /// Called by the frontend after the user agrees to start the browser queue.
    pub async fn open(&self) -> Result<DownloadWatch, Error> {
        let name = self.file.filename.clone();
        let watch = tokio::task::spawn_blocking(move || {
            DownloadWatch::start(basalt_platform::downloads_dir()?, &name)
        })
        .await
        .map_err(|e| Error::Browser(io::Error::other(e)))?
        .map_err(Error::Browser)?;
        basalt_platform::open_browser(self.page()).map_err(Error::Browser)?;
        Ok(watch)
    }
}

pub struct DownloadWatch {
    directory: PathBuf,
    seen: HashMap<PathBuf, (u64, SystemTime)>,
}

fn matches_name(expected: &str, name: &str) -> bool {
    if expected == name {
        return true;
    }
    let expected = Path::new(expected);
    let actual = Path::new(name);
    if expected.extension() != actual.extension() {
        return false;
    }
    let Some(stem) = expected.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    actual
        .file_stem()
        .and_then(|s| s.to_str())
        .and_then(|s| s.strip_prefix(stem))
        .and_then(|s| s.strip_prefix(" (").or_else(|| s.strip_prefix('(')))
        .and_then(|s| s.strip_suffix(')'))
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

fn snapshot(directory: &Path, expected: &str) -> io::Result<HashMap<PathBuf, (u64, SystemTime)>> {
    let mut files = HashMap::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if !entry
            .file_name()
            .to_str()
            .is_some_and(|name| matches_name(expected, name))
        {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() || basalt_platform::check_local_path(&entry.path()).is_err() {
            continue;
        }
        if let Ok(time) = meta.modified() {
            files.insert(entry.path(), (meta.len(), time));
        }
    }
    Ok(files)
}

impl DownloadWatch {
    pub(crate) fn start(directory: PathBuf, name: &str) -> io::Result<Self> {
        let seen = snapshot(&directory, name)?;
        Ok(Self { directory, seen })
    }

    fn scan(
        &mut self,
        file: &ManualFile,
        algorithm: &str,
        hash: &str,
    ) -> Result<Option<PathBuf>, Error> {
        let current = snapshot(&self.directory, &file.filename).map_err(Error::Browser)?;
        let mut checked = HashMap::new();
        for (path, stamp) in current {
            if self.seen.get(&path) == Some(&stamp) || file.size.is_some_and(|size| size != stamp.0)
            {
                checked.insert(path, stamp);
                continue;
            }
            let Ok(mut input) = fs::File::open(&path) else {
                continue;
            };
            if path.canonicalize().ok().as_ref() != Some(&path) {
                continue;
            }
            if verify(file, &mut input).is_ok() {
                match basalt_modpacks::verify(&file.filename, algorithm, hash, input) {
                    Ok(()) => return Ok(Some(path)),
                    // A provider-verified file with a different pack checksum
                    // cannot be fixed by waiting for another browser download.
                    Err(error) if file.sha1.is_some() => return Err(error.into()),
                    Err(_) => {}
                }
            }
            checked.insert(path, stamp);
        }
        self.seen = checked;
        Ok(None)
    }

    async fn wait(
        mut self,
        file: ManualFile,
        algorithm: String,
        hash: String,
    ) -> Result<PathBuf, Error> {
        let mut requirements = (file, algorithm, hash);
        loop {
            let result;
            (self, requirements, result) = tokio::task::spawn_blocking(move || {
                let found = self.scan(&requirements.0, &requirements.1, &requirements.2);
                (self, requirements, found)
            })
            .await
            .map_err(|e| Error::Browser(io::Error::other(e)))?;
            if let Some(path) = result? {
                return Ok(path);
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
}

pub(super) fn verify(file: &ManualFile, input: &mut fs::File) -> Result<(), Error> {
    use io::Seek;
    let size = input.metadata().map_err(Error::Browser)?.len();
    if file.size.is_some_and(|expected| expected != size) {
        return Err(basalt_content::Error::File(file.file_id).into());
    }
    if let Some(hash) = &file.sha1 {
        basalt_modpacks::verify(&file.filename, "sha1", hash, &mut *input)?;
        input.rewind().map_err(Error::Browser)?;
    }
    Ok(())
}

impl Session {
    pub(super) async fn collect_browser_files(
        &self,
        plan: &ClientPlan<'_>,
        downloads: &HashMap<u64, CurseDownload>,
        key: Option<&str>,
        mut open: impl AsyncFnMut(&BrowserDownload) -> Result<DownloadWatch, Error>,
    ) -> Result<HashMap<u64, PathBuf>, Error> {
        let mut unique = HashSet::new();
        let mut required = Vec::new();
        for payload in &plan.files {
            let Origin::CurseForge(id) = payload.origin else {
                continue;
            };
            let Some(CurseDownload::Browser(file)) = downloads.get(&id) else {
                continue;
            };
            if payload.algorithm.eq_ignore_ascii_case("sha1")
                && file
                    .sha1
                    .as_ref()
                    .is_some_and(|sha| !sha.eq_ignore_ascii_case(payload.hash))
            {
                return Err(basalt_content::Error::File(id).into());
            }
            if unique.insert(id) {
                required.push((file, payload));
            }
        }
        if required.is_empty() {
            return Ok(HashMap::new());
        }
        let ids: Vec<_> = required.iter().map(|(file, _)| file.project_id).collect();
        let projects = self.curseforge_projects(&ids, key).await?;
        let mut queue = Vec::new();
        for ((file, payload), project) in required.into_iter().zip(projects) {
            let website = project
                .and_then(|p| p.website)
                .ok_or(basalt_content::Error::MissingPage(file.project_id))?;
            let page = self.endpoints.curseforge_page(&website, file.file_id)?;
            queue.push((
                BrowserDownload {
                    page,
                    file: file.clone(),
                },
                payload,
            ));
        }
        let mut found = HashMap::new();
        for (request, payload) in queue {
            let watch = open(&request).await?;
            let id = request.file.file_id;
            let path = watch
                .wait(request.file, payload.algorithm.into(), payload.hash.into())
                .await?;
            found.insert(id, path);
        }
        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_new_complete_top_level_files_matching_both_digests_are_accepted() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().canonicalize().unwrap();
        let sha = "a9993e364706816aba3e25717850c26c9cd0d89d";
        let expected = ManualFile {
            project_id: 123,
            file_id: 456,
            filename: "Test.jar".into(),
            size: Some(3),
            sha1: Some(sha.into()),
        };
        fs::write(dir.join("Test.jar"), "abc").unwrap();
        let mut watch = DownloadWatch::start(dir.clone(), &expected.filename).unwrap();
        fs::create_dir(dir.join("child")).unwrap();
        for path in [
            "Test.crdownload",
            "child/Test.jar",
            "Test (x).jar",
            "Test (2).jar.part",
            "Test.jar.exe",
        ] {
            fs::write(dir.join(path), "abc").unwrap();
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.join("child/Test.jar"), dir.join("Test (7).jar")).unwrap();
        fs::write(dir.join("Test (1).jar"), "bad").unwrap();
        fs::write(dir.join("Test(2).jar"), "ab").unwrap();
        assert!(watch.scan(&expected, "sha1", sha).unwrap().is_none());
        fs::write(dir.join("Test(2).jar"), "abc").unwrap();
        assert_eq!(
            watch.scan(&expected, "sha1", sha).unwrap(),
            Some(dir.join("Test(2).jar"))
        );
        let mut watch = DownloadWatch::start(dir.clone(), &expected.filename).unwrap();
        fs::write(dir.join("Test (8).jar"), "abc").unwrap();
        assert!(matches!(
            watch.scan(&expected, "sha256", &"0".repeat(64)),
            Err(Error::Pack(basalt_modpacks::Error::Checksum(_)))
        ));
    }
}
