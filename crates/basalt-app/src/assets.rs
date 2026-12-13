use crate::{Error, Metadata, Session, transfer::Transfer};
use basalt_minecraft::AssetObject;
use basalt_network::{Artifact, MAX_CONCURRENT_REQUESTS, Network};
use basalt_platform::check_local_path;
use futures_util::{StreamExt, stream::FuturesUnordered};
use std::path::Path;
use tokio::{fs::File, io::AsyncWriteExt, sync::OnceCell};

const CACHE: &str = "minecraft-assets";

#[derive(Clone, Copy, Debug, Default)]
pub struct AssetProgress {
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
        mut report: impl FnMut(AssetProgress),
    ) -> Result<Metadata<AssetProgress>, Error> {
        tokio::pin!(cancel);
        let metadata = tokio::select! {
            biased;
            _ = &mut cancel => return Err(Error::Cancelled),
            result = self.assets(id, false) => result?,
        };
        let plan = metadata.value;
        let assets = self.root().join("assets");
        let root = assets.join("objects");
        for directory in [&assets, &root] {
            check_local_path(directory).map_err(Error::AssetFile)?;
            std::fs::create_dir_all(directory).map_err(Error::AssetFile)?;
        }
        let mut progress = AssetProgress {
            total: plan.objects.len(),
            total_bytes: plan.total_bytes,
            ..Default::default()
        };
        let previous = self
            .tasks
            .interrupted()
            .iter()
            .find(|op| op.kind == CACHE && op.resource == CACHE)
            .map(|op| op.id);
        let task = match previous {
            Some(id) => self.tasks.resume(id, plan.total_bytes)?,
            None => self.tasks.start(CACHE, CACHE, plan.total_bytes)?,
        };
        let id = task.id();
        let stop = task.cancellation();
        let guard = Transfer {
            tasks: &mut self.tasks,
            id,
        };
        let mut queue = plan.objects.iter();
        let mut workers = FuturesUnordered::new();
        let mut outcome = loop {
            while workers.len() < MAX_CONCURRENT_REQUESTS {
                let Some(object) = queue.next() else { break };
                workers.push(fetch_object(
                    &self.endpoints,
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
                && matches!(result, Err(Error::AssetFile(_)))
            {
                outcome = result.map(|_| ());
            }
        }
        guard.finish(outcome)?;
        Ok(Metadata {
            value: progress,
            warnings: metadata.warnings,
        })
    }
}

async fn fetch_object(
    endpoints: &crate::Endpoints,
    network: &OnceCell<Network>,
    root: &Path,
    object: &AssetObject,
    cancel: impl Future<Output = ()>,
) -> Result<(u64, bool), Error> {
    tokio::pin!(cancel);
    let sha1 = object.sha1();
    let directory = root.join(&sha1[..2]);
    let destination = directory.join(sha1);
    let partial = destination.with_extension("part");
    let url = object.url(endpoints);
    let spec = Artifact {
        url: &url,
        size: object.size,
        sha1,
    };
    let prepare = async {
        check_local_path(&directory).map_err(Error::AssetFile)?;
        std::fs::create_dir_all(&directory).map_err(Error::AssetFile)?;
        check_local_path(&destination).map_err(Error::AssetFile)?;
        match File::open(&destination).await {
            Ok(mut file) => {
                if spec.matches(&mut file).await? {
                    return Ok(None);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(Error::AssetFile(e)),
        }
        check_local_path(&partial).map_err(Error::AssetFile)?;
        let file = crate::transfer::open_partial(&partial)
            .await
            .map_err(Error::AssetFile)?;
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
        file.flush().await.map_err(Error::AssetFile)?;
        return Err(error);
    }
    drop(file);
    std::fs::rename(partial, destination).map_err(Error::AssetFile)?;
    Ok((spec.size, false))
}
