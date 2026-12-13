use crate::{Endpoints, Error, Instance, Session, transfer::Transfer};
use basalt_core::Url;
use basalt_instances::Import;
use basalt_modpacks::{ClientPlan, Origin, Payload};
use basalt_modpacks::{Error as PackError, File, Metafile, Pack};
use basalt_network::MAX_METADATA_BYTES;
use basalt_network::Network;
use futures_util::{StreamExt, TryStreamExt, stream};
use serde_json::json;
use std::path::Path;
use std::path::PathBuf;
use tokio::io::AsyncWriteExt;
use tokio::{fs, io::AsyncReadExt};

pub struct PackPreview {
    pub pack: Pack,
    pub files: Vec<File>,
    /// Each metafile retains its original position in the index.
    pub metadata: Vec<(usize, Metafile)>,
}

enum Source {
    Local(PathBuf),
    Remote(Url),
}

impl Source {
    async fn open(raw: &str) -> Result<Self, Error> {
        if raw.contains("://") {
            Ok(Self::Remote(Endpoints::packwiz_source(raw)?))
        } else {
            Ok(Self::Local(
                fs::canonicalize(raw).await.map_err(Error::PackFile)?,
            ))
        }
    }

    // Child paths have already passed packwiz component validation.
    fn child(&self, name: &str) -> Result<Self, Error> {
        match self {
            Self::Local(path) => Ok(Self::Local(
                path.parent().ok_or(PackError::Path)?.join(name),
            )),
            Self::Remote(url) => {
                let mut child = url.clone();
                child
                    .path_segments_mut()
                    .map_err(|_| PackError::Path)?
                    .pop()
                    .extend(name.split('/'));
                Ok(Self::Remote(child))
            }
        }
    }

    async fn read(&self, session: &Session) -> Result<Vec<u8>, Error> {
        match self {
            Self::Remote(url) => session.fetch(url.as_str(), 105).await,
            Self::Local(path) => {
                let file = local_file(path).await?;
                let mut bytes = Vec::new();
                file.take(MAX_METADATA_BYTES as u64 + 1)
                    .read_to_end(&mut bytes)
                    .await
                    .map_err(Error::PackFile)?;
                if bytes.len() > MAX_METADATA_BYTES {
                    return Err(basalt_network::Error::TooLarge.into());
                }
                Ok(bytes)
            }
        }
    }
}

impl Session {
    pub async fn inspect_packwiz(&self, raw: &str) -> Result<PackPreview, Error> {
        let source = Source::open(raw).await?;
        self.preview(&source).await
    }

    async fn preview(&self, source: &Source) -> Result<PackPreview, Error> {
        let pack = Pack::parse(&source.read(self).await?)?;
        let index = source.child(&pack.index.file)?;
        let files = pack.files(&index.read(self).await?)?;
        let metadata = stream::iter(files.iter().enumerate().filter(|(_, entry)| entry.metafile))
            .map(|(position, file)| async move {
                let bytes = source.child(&file.file)?.read(self).await?;
                Ok::<_, Error>((position, file.metadata(&bytes)?))
            })
            .buffered(basalt_network::MAX_CONCURRENT_REQUESTS)
            .try_collect()
            .await?;
        Ok(PackPreview {
            pack,
            files,
            metadata,
        })
    }
}

const IMPORT: &str = "packwiz-import";
const MAX_FILE_BYTES: u64 = u32::MAX as u64;

async fn local_file(path: &Path) -> Result<fs::File, Error> {
    if fs::canonicalize(path).await.map_err(Error::PackFile)? != path
        || !fs::metadata(path).await.map_err(Error::PackFile)?.is_file()
    {
        return Err(PackError::Path.into());
    }
    fs::File::open(path).await.map_err(Error::PackFile)
}

pub(super) fn recover(root: &Path, tasks: &mut basalt_tasks::Tasks) {
    let pending: Vec<_> = tasks
        .interrupted()
        .iter()
        .filter(|op| op.kind == IMPORT)
        .map(|op| op.id)
        .collect();
    for id in pending {
        if let Err(error) = tasks.recover(id, |op| Import::recover(root, &op.resource)) {
            tracing::warn!(id, %error, "Pack import cleanup still pending");
        }
    }
}

impl PackPreview {
    pub fn client_plan(&self) -> Result<ClientPlan<'_>, Error> {
        Ok(ClientPlan::new(&self.files, &self.metadata)?)
    }

    fn record(&self, source: &Source, plan: &ClientPlan<'_>) -> Vec<u8> {
        let files = plan.files.iter().map(|payload| {
            let provider = payload.metadata.and_then(|meta| {
                if let Some(mr) = &meta.update.modrinth {
                    Some(json!({
                        "provider": "modrinth", "project": mr.mod_id, "version": mr.version
                    }))
                } else {
                    meta.update.curseforge.as_ref().map(|cf| {
                        json!({
                            "provider": "curseforge", "project": cf.project_id, "version": cf.file_id
                        })
                    })
                }
            });
            json!({
                "path": payload.destination, "hash": payload.hash, "algorithm": payload.algorithm,
                "preserve": payload.preserve, "provider": provider
            })
        }).collect::<Vec<_>>();
        let identity = match source {
            Source::Local(path) => path.to_string_lossy(),
            Source::Remote(url) => url.as_str().into(),
        };
        json!({"source":identity,"revision":self.pack.index.hash,"name":self.pack.name,
            "version":self.pack.version,"author":self.pack.author,"files":files})
        .to_string()
        .into_bytes()
    }
}

impl Session {
    pub fn instances(&self) -> Result<Vec<Instance>, Error> {
        basalt_instances::list(self.root()).map_err(Error::Instance)
    }

    /// Import into a fresh instance. No game or loader is executed.
    pub async fn import_packwiz(
        &mut self,
        raw: &str,
        name: Option<&str>,
        key: Option<&str>,
        cancel: impl Future<Output = ()>,
    ) -> Result<Instance, Error> {
        let root = self.root().to_owned();
        recover(&root, &mut self.tasks);
        tokio::pin!(cancel);
        let (source, preview) = tokio::select! {
            biased;
            _ = &mut cancel => return Err(Error::Cancelled),
            result = async {
                let source = Source::open(raw).await?;
                let preview = self.preview(&source).await?;
                Ok::<_, Error>((source, preview))
            } => result?,
        };
        let plan = preview.client_plan()?;
        let allow_local = matches!(&source, Source::Remote(url) if basalt_core::local_http(url));
        let required: Vec<_> = plan
            .curseforge
            .iter()
            .map(|(&id, &project)| (id, project))
            .collect();
        let urls = tokio::select! {
            biased;
            _ = &mut cancel => return Err(Error::Cancelled),
            result = self.curseforge_files(&required, key) => result?,
        };
        let inputs = plan
            .files
            .iter()
            .map(|file| {
                Ok::<_, Error>(match file.origin {
                    Origin::Bundled(path) => source.child(path)?,
                    Origin::Url(raw) => {
                        Source::Remote(self.endpoints.packwiz_download(raw, allow_local)?)
                    }
                    Origin::CurseForge(id) => Source::Remote(self.endpoints.packwiz_download(
                        &urls[&id],
                        basalt_core::local_http(&self.endpoints.curseforge),
                    )?),
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let import = Import::plan(
            &root,
            name.filter(|s| !s.trim().is_empty())
                .unwrap_or(&preview.pack.name),
            preview.pack.versions.clone(),
        )
        .map_err(Error::Instance)?;
        let task = self
            .tasks
            .start(&import.instance.id, IMPORT, inputs.len() as u64)?;
        let id = task.id();
        let token = task.cancellation();
        let guard = Transfer {
            tasks: &mut self.tasks,
            id,
        };
        if let Err(error) = import.create() {
            guard.tasks.failed(id, error.to_string(), || Ok(()))?;
            return Err(Error::Instance(error));
        }
        let network = &self.network;
        let result = async {
            let game = import
                .prepare(&preview.record(&source, &plan))
                .map_err(Error::Instance)?;
            let mut queue = inputs.into_iter().zip(&plan.files);
            let mut workers = futures_util::stream::FuturesUnordered::new();
            let mut count = 0;
            let outcome = loop {
                while workers.len() < basalt_network::MAX_CONCURRENT_REQUESTS {
                    let Some((input, file)) = queue.next() else {
                        break;
                    };
                    workers.push(stage(
                        network,
                        &self.endpoints,
                        &game,
                        input,
                        file,
                        token.cancelled(),
                    ));
                }
                let next = tokio::select! {
                    biased;
                    _ = &mut cancel => break Err(Error::Cancelled),
                    _ = token.cancelled() => break Err(Error::Cancelled),
                    result = workers.next() => result,
                };
                match next {
                    Some(Ok(())) => {
                        count += 1;
                        if let Err(error) = guard.tasks.progress(id, count) {
                            break Err(error.into());
                        }
                    }
                    Some(Err(error)) => break Err(error),
                    None => break Ok(()),
                }
            };
            token.cancel();
            while workers.next().await.is_some() {}
            outcome
        }
        .await;
        if let Err(error) = result {
            let cleanup = || Import::recover(&root, &import.instance.id);
            if matches!(error, Error::Cancelled) {
                guard.tasks.cancel(id)?;
                guard.tasks.rollback(id, cleanup)?;
            } else {
                guard.tasks.failed(id, error.to_string(), cleanup)?;
            }
            return Err(error);
        }
        guard.tasks.begin_commit(id)?;
        guard.finish(import.publish().map_err(Error::Instance))?;
        Ok(import.instance)
    }
}

async fn stage(
    network: &tokio::sync::OnceCell<Network>,
    endpoints: &Endpoints,
    game: &Path,
    source: Source,
    payload: &Payload<'_>,
    cancel: impl Future<Output = ()>,
) -> Result<(), Error> {
    let path = game.join(&payload.destination);
    let parent = path.parent().ok_or(PackError::Path)?;
    std::fs::create_dir_all(parent).map_err(Error::Instance)?;
    let mut file = fs::File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .await
        .map_err(Error::Instance)?;
    let result = tokio::select! {
        biased;
        _ = cancel => Err(Error::Cancelled),
        result = copy_payload(network, endpoints, source, &mut file) => result,
    };
    file.flush().await.map_err(Error::Instance)?;
    result?;
    let mut file = file.into_std().await;
    let name = payload.destination.clone();
    let algorithm = payload.algorithm.to_owned();
    let hash = payload.hash.to_owned();
    tokio::task::spawn_blocking(move || {
        use std::io::Seek;
        file.rewind().map_err(Error::Instance)?;
        basalt_modpacks::verify(&name, &algorithm, &hash, &mut file)?;
        file.sync_all().map_err(Error::Instance)
    })
    .await
    .map_err(|e| Error::Instance(std::io::Error::other(e)))?
}

async fn copy_payload(
    network: &tokio::sync::OnceCell<Network>,
    endpoints: &Endpoints,
    source: Source,
    file: &mut fs::File,
) -> Result<(), Error> {
    match source {
        Source::Local(path) => {
            let mut input = local_file(&path).await?.take(MAX_FILE_BYTES + 1);
            let size = tokio::io::copy(&mut input, file)
                .await
                .map_err(Error::PackFile)?;
            if size > MAX_FILE_BYTES {
                return Err(basalt_network::Error::FileTooLarge(MAX_FILE_BYTES).into());
            }
        }
        Source::Remote(url) => {
            let net = network.get_or_try_init(|| async { Network::new() }).await?;
            match net.download_fresh(url.as_str(), file, MAX_FILE_BYTES).await {
                Err(basalt_network::Error::Status(status)) if status.as_u16() == 404 => {
                    let fallback = endpoints
                        .curseforge_fallback(&url)
                        .ok_or(basalt_network::Error::Status(status))?;
                    net.download_fresh(fallback.as_str(), file, MAX_FILE_BYTES)
                        .await?;
                }
                result => result?,
            }
        }
    }
    Ok(())
}
