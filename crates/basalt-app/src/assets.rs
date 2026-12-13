use crate::natives::LibraryInputs;
use crate::{Error, Metadata, Session, transfer::Transfer};
use basalt_minecraft::LibraryTarget;
use basalt_network::{Artifact, MAX_CONCURRENT_REQUESTS, Network};
use basalt_platform::check_local_path;
use futures_util::{StreamExt, stream::FuturesUnordered};
use std::path::{Path, PathBuf};
use tokio::{fs::File, io::AsyncWriteExt, sync::OnceCell};

struct Object<'a> {
    sha1: &'a str,
    size: u64,
    url: String,
}

enum Cache {
    Assets,
    Libraries,
}

impl Cache {
    fn key(&self) -> &'static str {
        match self {
            Self::Assets => "minecraft-assets",
            Self::Libraries => "minecraft-libraries",
        }
    }

    fn directory(&self, root: &Path) -> Result<PathBuf, Error> {
        let mut path = root.to_owned();
        let parts: &[&str] = match self {
            Self::Assets => &["assets", "objects"],
            Self::Libraries => &["libraries"],
        };
        for part in parts {
            path.push(part);
            check_local_path(&path).map_err(Error::CacheFile)?;
            std::fs::create_dir_all(&path).map_err(Error::CacheFile)?;
        }
        Ok(path)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CacheProgress {
    pub verified: usize,
    pub reused: usize,
    pub total: usize,
    pub verified_bytes: u64,
    pub total_bytes: u64,
}

impl Session {
    /// Populate the shared object store. Each verified object remains usable
    /// even if the rest of the batch is cancelled or the process exits.
    pub async fn fetch_assets(
        &mut self,
        id: &str,
        cancel: impl Future<Output = ()>,
        report: impl FnMut(CacheProgress),
    ) -> Result<Metadata<CacheProgress>, Error> {
        tokio::pin!(cancel);
        let metadata = tokio::select! {
            biased;
            _ = &mut cancel => return Err(Error::Cancelled),
            result = self.assets(id, false) => result?,
        };
        let plan = metadata.value;
        let endpoints = self.endpoints.clone();
        let objects = plan.objects.iter().map(|object| Object {
            sha1: object.sha1(),
            size: object.size,
            url: object.url(&endpoints),
        });
        let value = self
            .fetch_objects(Cache::Assets, objects, plan.total_bytes, cancel, report)
            .await?;
        Ok(Metadata {
            value,
            warnings: metadata.warnings,
        })
    }

    pub async fn fetch_libraries(
        &mut self,
        id: &str,
        cancel: impl Future<Output = ()>,
        report: impl FnMut(CacheProgress),
    ) -> Result<Metadata<CacheProgress>, Error> {
        let metadata = self.cache_libraries(id, cancel, report).await?;
        Ok(Metadata {
            value: metadata.value.0,
            warnings: metadata.warnings,
        })
    }

    pub(super) async fn cache_libraries(
        &mut self,
        id: &str,
        cancel: impl Future<Output = ()>,
        report: impl FnMut(CacheProgress),
    ) -> Result<Metadata<(CacheProgress, LibraryInputs)>, Error> {
        tokio::pin!(cancel);
        let metadata = tokio::select! {
            biased;
            _ = &mut cancel => return Err(Error::Cancelled),
            result = self.version(id, false) => result?,
        };
        let version = basalt_platform::os_version();
        let plan = metadata.value.libraries(LibraryTarget {
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
            version: version.as_deref(),
        })?;
        let objects = plan.files.values().map(|file| Object {
            sha1: &file.sha1,
            size: file.size,
            url: file.url.clone(),
        });
        let value = self
            .fetch_objects(Cache::Libraries, objects, plan.total_bytes, cancel, report)
            .await?;
        Ok(Metadata {
            value: (value, LibraryInputs::new(self.root(), &plan)),
            warnings: metadata.warnings,
        })
    }

    async fn fetch_objects<'a>(
        &mut self,
        cache: Cache,
        mut queue: impl ExactSizeIterator<Item = Object<'a>>,
        total_bytes: u64,
        cancel: impl Future<Output = ()>,
        mut report: impl FnMut(CacheProgress),
    ) -> Result<CacheProgress, Error> {
        tokio::pin!(cancel);
        let root = cache.directory(self.root())?;
        let key = cache.key();
        let mut progress = CacheProgress {
            total: queue.len(),
            total_bytes,
            ..Default::default()
        };
        let previous = self
            .tasks
            .interrupted()
            .iter()
            .find(|op| op.kind == key && op.resource == key)
            .map(|op| op.id);
        let task = match previous {
            Some(id) => self.tasks.resume(id, total_bytes)?,
            None => self.tasks.start(key, key, total_bytes)?,
        };
        let id = task.id();
        let stop = task.cancellation();
        let guard = Transfer {
            tasks: &mut self.tasks,
            id,
        };
        let mut workers = FuturesUnordered::new();
        let mut outcome = loop {
            while workers.len() < MAX_CONCURRENT_REQUESTS {
                let Some(object) = queue.next() else { break };
                workers.push(fetch_object(
                    &cache,
                    &self.network,
                    &root,
                    object,
                    stop.cancelled(),
                ));
            }
            let next = tokio::select! {
                biased;
                _ = &mut cancel => break Err(Error::Cancelled),
                _ = stop.cancelled() => break Err(Error::Cancelled),
                result = workers.next() => result,
            };
            match next {
                Some(Ok((size, reused))) => {
                    progress.verified += 1;
                    progress.reused += usize::from(reused);
                    progress.verified_bytes += size;
                    if let Err(error) = guard.tasks.progress(id, progress.verified_bytes) {
                        break Err(error.into());
                    }
                    report(progress);
                }
                Some(Err(error)) => break Err(error),
                None => break guard.tasks.begin_commit(id).map_err(Error::from),
            }
        };
        stop.cancel();
        while let Some(result) = workers.next().await {
            if matches!(outcome, Err(Error::Cancelled))
                && matches!(result, Err(Error::CacheFile(_)))
            {
                outcome = result.map(|_| ());
            }
        }
        guard.finish(outcome)?;
        Ok(progress)
    }
}

pub(super) fn library_path(root: &Path, sha1: &str) -> PathBuf {
    root.join(&sha1[..2]).join(format!("{sha1}.jar"))
}

async fn fetch_object(
    cache: &Cache,
    network: &OnceCell<Network>,
    root: &Path,
    object: Object<'_>,
    cancel: impl Future<Output = ()>,
) -> Result<(u64, bool), Error> {
    tokio::pin!(cancel);
    let sha1 = object.sha1;
    let directory = root.join(&sha1[..2]);
    let destination = match cache {
        Cache::Assets => directory.join(sha1),
        Cache::Libraries => library_path(root, sha1),
    };
    let partial = destination.with_extension("part");
    let spec = Artifact {
        url: &object.url,
        size: object.size,
        sha1,
    };
    let prepare = async {
        check_local_path(&directory).map_err(Error::CacheFile)?;
        std::fs::create_dir_all(&directory).map_err(Error::CacheFile)?;
        check_local_path(&destination).map_err(Error::CacheFile)?;
        match File::open(&destination).await {
            Ok(mut file) => {
                if spec.matches(&mut file).await? {
                    return Ok(None);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(Error::CacheFile(e)),
        }
        check_local_path(&partial).map_err(Error::CacheFile)?;
        let file = crate::transfer::open_partial(&partial)
            .await
            .map_err(Error::CacheFile)?;
        let net = network.get_or_try_init(|| async { Network::new() }).await?;
        Ok::<_, Error>(Some((file, net)))
    };
    let prepared = tokio::select! {
        biased;
        _ = &mut cancel => return Err(Error::Cancelled),
        result = prepare => result?,
    };
    let Some((mut file, net)) = prepared else {
        return Ok((spec.size, true));
    };
    let result = tokio::select! {
        biased;
        _ = &mut cancel => Err(Error::Cancelled),
        status = net.download(&spec, &mut file, |_| {}) => status.map_err(Error::Network),
    };
    if let Err(error) = result {
        file.flush().await.map_err(Error::CacheFile)?;
        return Err(error);
    }
    drop(file);
    std::fs::rename(partial, destination).map_err(Error::CacheFile)?;
    Ok((spec.size, false))
}
