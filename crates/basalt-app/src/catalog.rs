use crate::{Error, Session};
use basalt_minecraft::{MANIFEST_URL, Manifest, Version};
use basalt_network::Network;
use std::time::Duration;

const INDEX: &str = "mojang/manifest-v2";

pub struct Metadata<T> {
    pub value: T,
    pub warnings: Vec<String>,
}

impl<T> Metadata<T> {
    fn new(value: T) -> Self {
        Self {
            value,
            warnings: Vec::new(),
        }
    }

    fn warn(&mut self, message: String) {
        tracing::warn!("{message}");
        self.warnings.push(message);
    }

    fn cache(&mut self, session: &Session, key: &str, bytes: &[u8]) {
        if let Err(e) = session.storage.cache_metadata(key, bytes) {
            self.warn(format!("Could not save metadata for offline use ({e})."));
        }
    }
}

impl Session {
    async fn fetch(&self, url: &str, seconds: u64) -> Result<Vec<u8>, Error> {
        let net = self
            .network
            .get_or_try_init(|| async { Network::new() })
            .await?;
        tokio::time::timeout(Duration::from_secs(seconds), net.get(url))
            .await
            .map_err(|_| Error::MetadataTimeout)?
            .map_err(Into::into)
    }

    fn cached_manifest(&self) -> Result<Manifest, Error> {
        let bytes = self
            .storage
            .metadata(INDEX)?
            .ok_or_else(|| Error::NotCached("Minecraft versions".into()))?;
        Ok(Manifest::parse(&bytes)?)
    }

    pub async fn catalog(&self, offline: bool) -> Result<Metadata<Manifest>, Error> {
        let cached = self.cached_manifest();
        if offline {
            return cached.map(Metadata::new);
        }
        self.refresh_manifest(cached).await
    }

    async fn refresh_manifest(
        &self,
        cached: Result<Manifest, Error>,
    ) -> Result<Metadata<Manifest>, Error> {
        // A usable local copy should not wait through the full network retry budget.
        let timeout = if cached.is_ok() { 5 } else { 45 };
        let response = self.fetch(MANIFEST_URL, timeout).await;
        self.refresh(cached, response)
    }

    fn refresh(
        &self,
        cached: Result<Manifest, Error>,
        response: Result<Vec<u8>, Error>,
    ) -> Result<Metadata<Manifest>, Error> {
        let parsed = response.and_then(|bytes| Ok((Manifest::parse(&bytes)?, bytes)));
        match parsed {
            Ok((manifest, bytes)) => {
                let mut result = Metadata::new(manifest);
                result.cache(self, INDEX, &bytes);
                Ok(result)
            }
            Err(refresh) => {
                let manifest = cached.map_err(|local| Error::NoCatalog {
                    refresh: refresh.to_string(),
                    local: local.to_string(),
                })?;
                let mut result = Metadata::new(manifest);
                result.warn(format!("Could not refresh Minecraft versions ({refresh}). Using the last verified list."));
                Ok(result)
            }
        }
    }

    pub async fn version(&self, id: &str, offline: bool) -> Result<Metadata<Version>, Error> {
        let key = format!("mojang/version/{id}");
        let cached = self.storage.metadata(&key)?;
        let verify = |manifest: &Manifest| -> Result<Version, Error> {
            let entry = manifest.find(id)?;
            let bytes = cached
                .as_deref()
                .ok_or_else(|| Error::NotCached(id.into()))?;
            Ok(entry.verify(bytes)?)
        };
        let local = self.cached_manifest();
        if offline {
            return verify(&local?).map(Metadata::new);
        }
        if let Ok(manifest) = &local
            && let Ok(version) = verify(manifest)
        {
            return Ok(Metadata::new(version));
        }

        let catalog = self.refresh_manifest(local).await?;
        let entry = catalog.value.find(id)?;
        let mut warnings = catalog.warnings;
        if let Some(bytes) = cached {
            match entry.verify(&bytes) {
                Ok(value) => return Ok(Metadata { value, warnings }),
                Err(_) => warnings.push("Replacing invalid local version metadata.".into()),
            }
        }
        let bytes = self.fetch(entry.url(), 45).await?;
        let mut result = Metadata {
            value: entry.verify(&bytes)?,
            warnings,
        };
        result.cache(self, &key, &bytes);
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use basalt_platform::Profile;

    const VALID: &str = r#"{"latest":{"release":"demo","snapshot":"demo"},"versions":[{
        "id":"demo","type":"release","url":"https://piston-meta.mojang.com/demo.json",
        "time":"2026-01-02T01:00:00Z","releaseTime":"2026-01-02T00:00:00Z",
        "sha1":"8439eb0b14e3f1b038f8f62c5097ed84dd099f3e"}]}"#;

    fn open(dir: &tempfile::TempDir) -> Session {
        Session::from_profile(Profile::for_test(dir.path()).unwrap()).unwrap()
    }

    #[test]
    fn invalid_refresh_keeps_the_last_verified_list_and_warns() {
        let dir = tempfile::tempdir().unwrap();
        let session = open(&dir);
        session
            .refresh(session.cached_manifest(), Ok(VALID.as_bytes().to_vec()))
            .unwrap();
        let malformed = VALID.replace("2026-01-02T00:00:00Z", "bad date");
        for response in [Ok(malformed.into_bytes()), Err(Error::MetadataTimeout)] {
            let result = session
                .refresh(session.cached_manifest(), response)
                .unwrap();
            assert_eq!(result.value.latest.release, "demo");
            assert_eq!(result.warnings.len(), 1);
            assert_eq!(
                session.storage.metadata(INDEX).unwrap().unwrap(),
                VALID.as_bytes()
            );
        }
        session.storage.cache_metadata(INDEX, b"broken").unwrap();
        assert!(matches!(
            session.refresh(session.cached_manifest(), Ok(vec![])),
            Err(Error::NoCatalog { .. })
        ));
    }

    #[test]
    fn cache_write_error_does_not_hide_valid_network_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let session = open(&dir);
        let db = rusqlite::Connection::open(session.root().join("native.sqlite3")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER reject_cache BEFORE INSERT ON metadata_cache
            BEGIN SELECT RAISE(ABORT, 'simulated write failure'); END;",
        )
        .unwrap();
        let result = session
            .refresh(session.cached_manifest(), Ok(VALID.as_bytes().to_vec()))
            .unwrap();
        assert_eq!(result.value.latest.release, "demo");
        assert_eq!(result.warnings.len(), 1);
        assert!(session.storage.metadata(INDEX).unwrap().is_none());
    }

    #[tokio::test]
    async fn checks_cached_versions_without_initializing_http() {
        let dir = tempfile::tempdir().unwrap();
        let session = open(&dir);
        session
            .storage
            .cache_metadata(INDEX, VALID.as_bytes())
            .unwrap();
        let key = "mojang/version/demo";
        session
            .storage
            .cache_metadata(
                key,
                br#"{"id":"demo","mainClass":"Main","javaVersion":{"majorVersion":17}}"#,
            )
            .unwrap();
        assert_eq!(
            session
                .version("demo", false)
                .await
                .unwrap()
                .value
                .java_major(),
            17
        );
        session.storage.cache_metadata(key, b"changed").unwrap();
        assert!(matches!(
            session.version("demo", true).await,
            Err(Error::Minecraft(basalt_minecraft::Error::Checksum))
        ));
        assert!(session.network.get().is_none());
    }
}
