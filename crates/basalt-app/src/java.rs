use crate::{Error, Metadata, Session, transfer::Transfer};
pub use basalt_java::Runtime;
use basalt_java::{Download, Staging, Target};
use basalt_network::Network;
use std::path::PathBuf;

const INSTALL: &str = "java-install";

pub struct JavaStatus {
    pub required: u32,
    pub selected: Option<Runtime>,
}

impl JavaStatus {
    pub fn compatible(&self) -> bool {
        self.selected
            .as_ref()
            .is_some_and(|runtime| runtime.major >= self.required)
    }
}

impl Session {
    pub async fn list_java(&self) -> Result<Vec<Runtime>, Error> {
        Ok(basalt_java::discover(self.root(), None).await?)
    }

    pub async fn java_status(
        &self,
        version: &str,
        instance: Option<&str>,
        offline: bool,
    ) -> Result<Metadata<JavaStatus>, Error> {
        let pinned = instance
            .map(|id| self.instance_java(id))
            .transpose()?
            .flatten();
        let mut version = self.version(version, offline).await?;
        let required = version.value.java_major();
        let found = basalt_java::discover(self.root(), pinned.clone()).await?;
        let selected = basalt_java::select(&found, required, pinned.as_deref()).cloned();
        if let Some(path) = pinned
            && !selected
                .as_ref()
                .is_some_and(|java| Some(&java.path) == path.canonicalize().ok().as_ref())
        {
            version.warnings.push(format!(
                "Pinned Java could not be run at {}. Using automatic detection.",
                path.display()
            ));
        }
        if let Some(java) = &selected
            && java.major > required
        {
            version.warnings.push(format!("Selected Java {} is newer than Java {required}. Older modpacks may require the exact major.",java.major));
        }
        Ok(Metadata {
            value: JavaStatus { required, selected },
            warnings: version.warnings,
        })
    }

    async fn java_download(&self, target: Target) -> Result<Download, Error> {
        for image in ["jre", "jdk"] {
            let url = target.query(&self.endpoints, image);
            let bytes = match self.fetch(url.as_str(), 45).await {
                Err(Error::Network(basalt_network::Error::Status(status)))
                    if status.as_u16() == 404 =>
                {
                    continue;
                }
                result => result?,
            };
            if let Some(download) = target.resolve(&self.endpoints, image, &bytes)? {
                return Ok(download);
            }
        }
        Err(basalt_java::Error::Unavailable(target.major).into())
    }

    pub fn instance_java(&self, id: &str) -> Result<Option<PathBuf>, Error> {
        if !self.instances()?.iter().any(|item| item.id == id) {
            return Err(Error::UnknownInstance(id.to_owned()));
        }
        self.storage
            .preference(&format!("instance-java/{id}"))?
            .map(|raw| serde_json::from_str(&raw).map_err(|e| Error::Settings("instance-java", e)))
            .transpose()
    }

    pub async fn install_java(
        &mut self,
        major: u32,
        instance: Option<&str>,
        cancel: impl Future<Output = ()>,
    ) -> Result<PathBuf, Error> {
        let target = Target::current(major)?;
        if let Some(id) = instance
            && !self.instances()?.iter().any(|item| item.id == id)
        {
            return Err(Error::UnknownInstance(id.to_owned()));
        }
        let root = Target::runtimes(self.root())?;
        let key = target.key();
        let previous = self
            .tasks
            .interrupted()
            .iter()
            .find(|op| op.kind == INSTALL && op.resource == key)
            .map(|op| op.id);
        if previous.is_some() {
            target.clean_interrupted(&root)?;
        }
        tokio::pin!(cancel);
        let existing = tokio::select! {
            biased;
            _ = &mut cancel => return Err(Error::Cancelled),
            result = target.installed(&root) => result?,
        };
        let pin = |path: PathBuf| -> Result<PathBuf, Error> {
            if let Some(id) = instance {
                let json = serde_json::to_string(&path)
                    .map_err(|e| Error::Settings("instance-java", e))?;
                self.storage
                    .save_preference(&format!("instance-java/{id}"), &json)?;
            }
            Ok(path)
        };
        if let Some(path) = existing {
            if let Some(id) = previous {
                self.tasks.recover(id, |_| Ok(()))?;
            }
            pin(path)
        } else {
            let download = tokio::select! {
                biased;
                _ = &mut cancel => return Err(Error::Cancelled),
                result = self.java_download(target) => result?,
            };
            let net = self
                .network
                .get_or_try_init(|| async { Network::new() })
                .await?;
            let mut file = tokio::fs::File::from_std(
                tempfile::tempfile_in(&root).map_err(basalt_java::Error::Io)?,
            );
            let task = match previous {
                Some(id) => self.tasks.resume(id, download.size)?,
                None => self.tasks.start(&key, INSTALL, download.size)?,
            };
            let id = task.id();
            let stop = task.cancellation();
            let guard = Transfer {
                tasks: &mut self.tasks,
                id,
            };
            let mut high = 0;
            let cancelled = async {
                tokio::select! { _ = &mut cancel => (), _ = stop.cancelled() => () }
            };
            tokio::pin!(cancelled);
            let transfer = net.download_java(
                download.url.as_str(),
                &mut file,
                download.size,
                &self.endpoints,
                |bytes| {
                    if bytes > high {
                        high = bytes;
                        let _ = guard.tasks.progress(id, bytes);
                    }
                },
            );
            let result = tokio::select! {
                biased;
                _ = &mut cancelled => Err(Error::Cancelled),
                result = transfer => result.map_err(Error::Network),
            };
            let result = match result {
                Ok(()) => {
                    Staging::prepare(target, &root, download, file.into_std().await, cancelled)
                        .await
                        .map_err(Error::Java)
                        .and_then(|stage| stage.ok_or(Error::Cancelled))
                }
                Err(error) => Err(error),
            };
            let result = result.and_then(|stage| {
                guard.tasks.begin_commit(id)?;
                pin(stage.publish(&root.join(key))?)
            });
            guard.finish(result)
        }
    }
}
