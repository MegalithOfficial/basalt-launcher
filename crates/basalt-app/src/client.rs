use crate::{Error, Metadata, Session};
use basalt_network::{Artifact, Network};
use basalt_platform::check_local_path;
use std::path::PathBuf;
use tokio::{fs::File, io::AsyncWriteExt};

const DOWNLOAD: &str = "minecraft-client";

struct Transfer<'a> {
    tasks: &'a mut basalt_tasks::Tasks,
    id: i64,
}

impl Drop for Transfer<'_> {
    fn drop(&mut self) {
        if self.tasks.active().any(|task| task.id() == self.id) {
            let _ = self.tasks.interrupt(self.id);
        }
    }
}

impl Session {
    /// A completed file is identified by its digest. A partial file is never
    /// exposed as an installed client, even after a process interruption.
    pub async fn fetch_client(
        &mut self,
        id: &str,
        cancel: impl Future<Output = ()>,
    ) -> Result<Metadata<PathBuf>, Error> {
        tokio::pin!(cancel);
        let version = tokio::select! {
            biased;
            _ = &mut cancel => return Err(Error::Cancelled),
            result = self.version(id, false) => result?,
        };
        let client = version.value.client()?;
        let spec = Artifact {
            url: &client.url,
            sha1: &client.sha1,
            size: client.size,
        };
        let folder = self.root().join("clients");
        check_local_path(&folder).map_err(Error::ClientFile)?;
        std::fs::create_dir_all(&folder).map_err(Error::ClientFile)?;
        let destination = folder.join(format!("{}.jar", client.sha1));
        let partial = destination.with_extension("jar.part");
        check_local_path(&destination).map_err(Error::ClientFile)?;
        check_local_path(&partial).map_err(Error::ClientFile)?;

        let resource = format!("client:{}", client.sha1);
        let previous = self
            .tasks
            .interrupted()
            .iter()
            .find(|op| op.resource == resource && op.kind == DOWNLOAD)
            .map(|op| op.id);
        let valid = match File::open(&destination).await {
            Ok(mut file) => tokio::select! {
                biased;
                _ = &mut cancel => return Err(Error::Cancelled),
                verified = spec.matches(&mut file) => verified?,
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => return Err(Error::ClientFile(e)),
        };
        let result = Metadata {
            value: destination,
            warnings: version.warnings,
        };
        if valid {
            if let Some(previous) = previous {
                self.tasks.recover(previous, |_| Ok(()))?;
            }
            return Ok(result);
        }

        let net = self
            .network
            .get_or_try_init(|| async { Network::new() })
            .await?;
        let mut file = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&partial)
            .await
            .map_err(Error::ClientFile)?;
        let task = match previous {
            Some(id) => self.tasks.resume(id, client.size)?,
            None => self.tasks.start(&resource, DOWNLOAD, client.size)?,
        };
        let task_id = task.id();
        let token = task.cancellation();
        let guard = Transfer {
            tasks: &mut self.tasks,
            id: task_id,
        };
        let mut completed = 0;
        let transfer = tokio::select! {
            biased;
            _ = &mut cancel => Err(Error::Cancelled),
            _ = token.cancelled() => Err(Error::Cancelled),
            status = net.download(&spec, &mut file, |bytes| {
                // Retried transfers can report smaller offsets.
                if bytes > completed {
                    completed = bytes;
                    let _ = guard.tasks.progress(task_id, bytes);
                }
            }) => status.map_err(Error::Network),
        };
        // Successful transfers are already synced. On cancellation, wait for
        // outstanding writes before releasing the reservation.
        if transfer.is_err() {
            file.flush().await.map_err(Error::ClientFile)?;
        }
        drop(file);
        let outcome = transfer.and_then(|()| {
            guard.tasks.begin_commit(task_id)?;
            std::fs::rename(&partial, &result.value).map_err(Error::ClientFile)
        });
        match outcome {
            Ok(()) => guard.tasks.committed(task_id)?,
            Err(Error::Cancelled) => {
                guard.tasks.cancel(task_id)?;
                guard.tasks.rollback(task_id, || Ok(()))?;
                return Err(Error::Cancelled);
            }
            Err(error) => {
                guard.tasks.failed(task_id, error.to_string(), || Ok(()))?;
                return Err(error);
            }
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use basalt_platform::Profile;
    use serde_json::json;
    use sha1::{Digest, Sha1};
    use std::{fs, future::pending};

    const HASH: &str = "1f8ac10f23c5b5bc1167bda84b833e5c057a77d2";

    fn fixture(dir: &tempfile::TempDir) -> Session {
        let session = Session::from_profile(Profile::for_test(dir.path()).unwrap()).unwrap();
        let version = json!({"id":"test","mainClass":"Main","downloads":{"client":{
            "sha1":HASH.to_uppercase(),"size":6,"url":"https://piston-data.mojang.com/test.jar"
        }}})
        .to_string();
        let time = "2026-01-02T00:00:00Z";
        let manifest = json!({"latest":{"release":"test","snapshot":"test"},"versions":[{
            "id":"test","type":"release","time":time,"releaseTime":time,
            "url":"https://piston-meta.mojang.com/test.json",
            "sha1":format!("{:x}",Sha1::digest(version.as_bytes()))
        }]})
        .to_string();
        session
            .storage
            .cache_metadata("mojang/manifest-v2", manifest.as_bytes())
            .unwrap();
        session
            .storage
            .cache_metadata("mojang/version/test", version.as_bytes())
            .unwrap();
        session
    }

    #[tokio::test]
    async fn recovery_waits_for_staging_and_publishes_verified_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = fixture(&dir);
        let dest = session.root().join("clients").join(format!("{HASH}.jar"));
        let part = dest.with_extension("jar.part");
        fs::create_dir_all(&part).unwrap();
        fs::write(&dest, b"old").unwrap();
        let id = session
            .tasks
            .start(&format!("client:{HASH}"), DOWNLOAD, 0)
            .unwrap()
            .id();
        session.tasks.begin_commit(id).unwrap();
        drop(session);
        let mut session = fixture(&dir);
        assert!(matches!(
            session.fetch_client("test", pending()).await,
            Err(Error::ClientFile(_))
        ));
        assert_eq!(fs::read(&dest).unwrap(), b"old");
        assert!(session.tasks.interrupted()[0].committing);
        fs::remove_dir(&part).unwrap();
        fs::write(&part, b"abcdef").unwrap();
        let result = session.fetch_client("test", pending()).await.unwrap();
        assert_eq!(result.value, dest);
        assert_eq!(fs::read(&dest).unwrap(), b"abcdef");
        assert!(!part.exists());
        assert!(session.storage.pending().unwrap().is_empty());
        assert_eq!(session.tasks.finished().next().unwrap().id, id);
    }

    #[tokio::test]
    async fn cancellation_and_dropped_transfer_leave_the_profile_reusable() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = fixture(&dir);
        assert!(matches!(
            session.fetch_client("test", std::future::ready(())).await,
            Err(Error::Cancelled)
        ));
        assert!(session.storage.pending().unwrap().is_empty());
        let id = session
            .tasks
            .start("client:test", DOWNLOAD, 6)
            .unwrap()
            .id();
        drop(Transfer {
            tasks: &mut session.tasks,
            id,
        });
        assert_eq!(session.tasks.active().count(), 0);
        assert_eq!(session.tasks.interrupted()[0].id, id);
        assert_eq!(session.tasks.resume(id, 6).unwrap().id(), id);
    }
}
