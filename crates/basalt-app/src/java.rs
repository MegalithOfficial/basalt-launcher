use crate::{Error, Metadata, Session, transfer::Transfer};
pub use basalt_java::Runtime;
use basalt_java::{Download, Staging, Target};
use basalt_network::Network;
use std::path::{Path, PathBuf};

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

fn java_key(instance: Option<&str>) -> String {
    instance.map_or_else(|| "java-path".into(), |id| format!("instance-java/{id}"))
}

fn save_pin(
    storage: &crate::Storage,
    instance: Option<&str>,
    path: Option<&Path>,
) -> Result<(), Error> {
    let json = serde_json::to_string(&path).map_err(|e| Error::Settings("java-path", e))?;
    storage.save_preference(&java_key(instance), &json)?;
    Ok(())
}

impl Session {
    pub async fn list_java(&self) -> Result<Vec<Runtime>, Error> {
        Ok(basalt_java::discover(self.root()).await?)
    }

    fn java_pin(&self, instance: Option<&str>) -> Result<Option<PathBuf>, Error> {
        let Some(raw) = self.storage.preference(&java_key(instance))? else {
            return Ok(None);
        };
        serde_json::from_str(&raw).map_err(|e| Error::Settings("java-path", e))
    }

    pub async fn select_java(
        &mut self,
        instance: Option<&str>,
        path: Option<&Path>,
    ) -> Result<(), Error> {
        if let Some(id) = instance {
            self.instance(id)?;
        }
        // Only probe known installation locations. An arbitrary selection is
        // never passed as an executable to discovery.
        let selected = if let Some(path) = path {
            let canonical = path.canonicalize().map_err(|_| Error::UnknownJava)?;
            if !self.list_java().await?.iter().any(|r| r.path == canonical) {
                return Err(Error::UnknownJava);
            }
            Some(canonical)
        } else {
            None
        };
        save_pin(&self.storage, instance, selected.as_deref())
    }

    async fn java_requirement(
        &self,
        requested: Option<&str>,
        instance: Option<&str>,
        offline: bool,
    ) -> Result<Metadata<u32>, Error> {
        let version = if let Some(id) = instance {
            let item = self.instance(id)?;
            let actual = item
                .versions
                .get("minecraft")
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| Error::MissingMinecraft(id.into()))?;
            if let Some(requested) = requested
                && requested != actual
            {
                return Err(Error::VersionMismatch {
                    actual: actual.clone(),
                    requested: requested.into(),
                });
            }
            actual.clone()
        } else {
            requested.ok_or(Error::MissingVersion)?.to_owned()
        };
        let metadata = self.version(&version, offline).await?;
        Ok(Metadata {
            value: metadata.value.java_major(),
            warnings: metadata.warnings,
        })
    }

    pub async fn java_status(
        &self,
        version: Option<&str>,
        instance: Option<&str>,
        offline: bool,
    ) -> Result<Metadata<JavaStatus>, Error> {
        let Metadata {
            value: required,
            mut warnings,
        } = self.java_requirement(version, instance, offline).await?;
        let mut result = self.java_for_major(instance, required, self.list_java().await?)?;
        warnings.append(&mut result.warnings);
        result.warnings = warnings;
        Ok(result)
    }

    pub(super) fn java_for_major(
        &self,
        instance: Option<&str>,
        required: u32,
        found: Vec<Runtime>,
    ) -> Result<Metadata<JavaStatus>, Error> {
        let mut warnings = Vec::new();
        let mut selected = None;
        for scope in instance.map(Some).into_iter().chain([None]) {
            let path = match self.java_pin(scope) {
                Ok(Some(path)) => path,
                Ok(None) => continue,
                Err(Error::Settings(_, _)) => {
                    let source = if scope.is_some() {
                        "instance"
                    } else {
                        "global"
                    };
                    warnings.push(format!(
                        "Invalid {source} Java preference. Trying the next preference."
                    ));
                    continue;
                }
                Err(error) => return Err(error),
            };
            if let Some(runtime) = found.iter().find(|r| r.path == path) {
                selected = Some(runtime);
                break;
            }
            warnings.push(format!(
                "Saved Java unavailable at {}. Trying the next preference.",
                path.display()
            ));
        }
        let selected = selected
            .or_else(|| basalt_java::select(&found, required))
            .cloned();
        if let Some(java) = &selected
            && java.major > required
        {
            warnings.push(format!("Selected Java {} is newer than Java {required}. Older modpacks may require the exact major.", java.major));
        }
        Ok(Metadata {
            value: JavaStatus { required, selected },
            warnings,
        })
    }

    pub async fn install_instance_java(
        &mut self,
        id: &str,
        cancel: impl Future<Output = ()>,
    ) -> Result<Metadata<Runtime>, Error> {
        tokio::pin!(cancel);
        let metadata = tokio::select! {
            biased;
            _ = &mut cancel => return Err(Error::Cancelled),
            result = self.java_requirement(None, Some(id), false) => result?,
        };
        let major = metadata.value;
        let path = self.install_java(major, Some(id), cancel).await?;
        Ok(Metadata {
            value: Runtime { major, path },
            warnings: metadata.warnings,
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
        self.instance(id)?;
        self.java_pin(Some(id))
    }

    pub async fn install_java(
        &mut self,
        major: u32,
        instance: Option<&str>,
        cancel: impl Future<Output = ()>,
    ) -> Result<PathBuf, Error> {
        let target = Target::current(major)?;
        if let Some(id) = instance {
            self.instance(id)?;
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
                save_pin(&self.storage, Some(id), Some(&path))?;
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
