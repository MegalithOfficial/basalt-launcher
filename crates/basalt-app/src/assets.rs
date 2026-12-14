use crate::natives::LibraryInputs;
use crate::{Error, Metadata, Session, transfer::Transfer};
use basalt_minecraft::LibraryTarget;
use basalt_network::{Artifact, MAX_CONCURRENT_REQUESTS, Network};
use basalt_platform::check_local_path;
use futures_util::{StreamExt, stream::FuturesUnordered};
use std::path::{Path, PathBuf};
use tokio::{fs::File, io::AsyncWriteExt, sync::OnceCell};

pub(super) struct Object<'a> {
    pub cache: Cache,
    pub checksums: Vec<&'a basalt_minecraft::loaders::MavenLibrary>,
    pub sha1: &'a str,
    pub size: u64,
    pub url: String,
}

#[derive(Clone, Copy)]
pub(super) enum Cache {
    Assets,
    Libraries,
    Client,
    Logging,
    Mappings,
}

impl Object<'_> {
    pub fn verify_extra(&self, path: &Path) -> Result<(), Error> {
        for lib in &self.checksums {
            crate::InstallPlan::verify_sha2(lib, path)?;
        }
        Ok(())
    }

    pub fn path(&self, root: &Path) -> PathBuf {
        let hash = self.sha1;
        match self.cache {
            Cache::Assets => root.join("assets/objects").join(&hash[..2]).join(hash),
            Cache::Libraries => library_path(&root.join("libraries"), hash),
            Cache::Client => root.join("clients").join(format!("{hash}.jar")),
            Cache::Mappings => root.join("mappings").join(format!("{hash}.txt")),
            Cache::Logging => root.join("log_configs").join(format!("{hash}.xml")),
        }
    }

    pub fn partial(&self, destination: &Path) -> PathBuf {
        destination.with_extension(if matches!(self.cache, Cache::Client) {
            "jar.part"
        } else {
            "part"
        })
    }

    pub fn artifact(&self) -> Artifact<'_> {
        Artifact {
            url: &self.url,
            size: self.size,
            sha1: self.sha1,
        }
    }
}

pub(super) struct Batch<'a> {
    pub resource: &'a str,
    pub kind: &'a str,
    pub total_bytes: u64,
    pub offline: bool,
}

impl<'a> Batch<'a> {
    fn cache(key: &'a str, total_bytes: u64) -> Self {
        Self {
            resource: key,
            kind: key,
            total_bytes,
            offline: false,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CacheProgress {
    pub verified: usize,
    pub reused: usize,
    pub total: usize,
    pub reused_bytes: u64,
    pub unverified_bytes: u64,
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
            checksums: vec![],
            cache: Cache::Assets,
            sha1: object.sha1(),
            size: object.size,
            url: object.url(&endpoints),
        });
        let value = self
            .fetch_objects(
                Batch::cache("minecraft-assets", plan.total_bytes),
                objects,
                cancel,
                report,
                async { Ok(|| Ok(())) },
            )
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
            checksums: vec![],
            cache: Cache::Libraries,
            sha1: &file.sha1,
            size: file.size,
            url: file.url.clone(),
        });
        let value = self
            .fetch_objects(
                Batch::cache("minecraft-libraries", plan.total_bytes),
                objects,
                cancel,
                report,
                async { Ok(|| Ok(())) },
            )
            .await?;
        Ok(Metadata {
            value: (value, LibraryInputs::new(self.root(), &plan)),
            warnings: metadata.warnings,
        })
    }

    pub(super) async fn fetch_objects<'a, F: FnOnce() -> Result<(), Error>>(
        &mut self,
        batch: Batch<'_>,
        mut queue: impl ExactSizeIterator<Item = Object<'a>>,
        cancel: impl Future<Output = ()>,
        mut report: impl FnMut(CacheProgress),
        prepare: impl Future<Output = Result<F, Error>>,
    ) -> Result<CacheProgress, Error> {
        tokio::pin!(cancel);
        let root = self.root().to_owned();
        let Batch {
            resource,
            kind,
            total_bytes,
            offline,
        } = batch;
        let mut progress = CacheProgress {
            total: queue.len(),
            total_bytes,
            ..Default::default()
        };
        let previous = self
            .tasks
            .interrupted()
            .iter()
            .find(|op| op.kind == kind && op.resource == resource)
            .map(|op| op.id);
        let task = match previous {
            Some(id) => self.tasks.resume(id, total_bytes)?,
            None => self.tasks.start(resource, kind, total_bytes)?,
        };
        let id = task.id();
        let stop = task.cancellation();
        let guard = Transfer {
            tasks: &mut self.tasks,
            id,
        };
        let mut workers = FuturesUnordered::new();
        let outcome = loop {
            while workers.len() < MAX_CONCURRENT_REQUESTS {
                let Some(object) = queue.next() else { break };
                workers.push(fetch_object(
                    (!offline).then_some(self.network.as_ref()),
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
                    progress.reused += usize::from(reused == size);
                    progress.reused_bytes += reused;
                    progress.verified_bytes += size;
                    if let Err(error) = guard.tasks.progress(id, progress.verified_bytes) {
                        break Err(error.into());
                    }
                    report(progress);
                }
                Some(Err(error)) => break Err(error),
                None => break Ok(()),
            }
        };
        let result = match outcome {
            Ok(()) => tokio::select! {
                biased;
                _ = &mut cancel => Err(Error::Cancelled),
                _ = stop.cancelled() => Err(Error::Cancelled),
                result = prepare => result,
            },
            Err(error) => Err(error),
        };
        let mut outcome = result.and_then(|commit| {
            guard.tasks.begin_commit(id)?;
            commit()
        });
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
    network: Option<&OnceCell<Network>>,
    root: &Path,
    object: Object<'_>,
    cancel: impl Future<Output = ()>,
) -> Result<(u64, u64), Error> {
    tokio::pin!(cancel);
    let destination = object.path(root);
    let partial = object.partial(&destination);
    let spec = object.artifact();
    let prepare = async {
        crate::install::check_path(root, &destination).map_err(Error::CacheFile)?;
        match File::open(&destination).await {
            Ok(mut file) => {
                if spec.matches(&mut file).await? {
                    object.verify_extra(&destination)?;
                    return Ok(None);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(Error::CacheFile(e)),
        }
        check_local_path(&partial).map_err(Error::CacheFile)?;
        if network.is_none() && !partial.is_file() {
            return Err(Error::NotCached(object.sha1.into()));
        }
        std::fs::create_dir_all(destination.parent().unwrap()).map_err(Error::CacheFile)?;
        let mut file = crate::transfer::open_partial(&partial)
            .await
            .map_err(Error::CacheFile)?;
        if spec.matches(&mut file).await? {
            object.verify_extra(&partial)?;
            file.sync_all().await.map_err(Error::CacheFile)?;
            drop(file);
            std::fs::rename(&partial, &destination).map_err(Error::CacheFile)?;
            return Ok(None);
        }
        let network = network.ok_or_else(|| Error::NotCached(object.sha1.into()))?;
        let net = network.get_or_try_init(|| async { Network::new() }).await?;
        Ok::<_, Error>(Some((file, net)))
    };
    let prepared = tokio::select! {
        biased;
        _ = &mut cancel => return Err(Error::Cancelled),
        result = prepare => result?,
    };
    let Some((mut file, net)) = prepared else {
        return Ok((spec.size, spec.size));
    };
    let mut reused = spec.size;
    let result = tokio::select! {
        biased;
        _ = &mut cancel => Err(Error::Cancelled),
        status = net.download(&spec, &mut file, |offset| reused = reused.min(offset)) => status.map_err(Error::Network),
    };
    if let Err(error) = result {
        file.flush().await.map_err(Error::CacheFile)?;
        return Err(error);
    }
    drop(file);
    object.verify_extra(&partial)?;
    std::fs::rename(partial, destination).map_err(Error::CacheFile)?;
    Ok((spec.size, reused))
}
