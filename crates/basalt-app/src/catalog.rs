use crate::{Error, Session};
use basalt_minecraft::{AssetPlan, Entry, Manifest, Version};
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
    pub(super) async fn fetch(&self, url: &str, seconds: u64) -> Result<Vec<u8>, Error> {
        let net = self
            .network
            .get_or_try_init(|| async { Network::new() })
            .await?;
        tokio::time::timeout(Duration::from_secs(seconds), net.get(url))
            .await
            .map_err(|_| Error::MetadataTimeout)?
            .map_err(Into::into)
    }

    fn scoped_key(&self, key: &str) -> String {
        if self.endpoints.default_manifest() {
            key.to_owned()
        } else {
            format!("source/{}/{key}", self.endpoints.manifest)
        }
    }

    fn cached_manifest(&self) -> Result<Manifest, Error> {
        let bytes = self
            .storage
            .metadata(&self.scoped_key(INDEX))?
            .ok_or_else(|| Error::NotCached("Minecraft versions".into()))?;
        Ok(Manifest::parse(&bytes, &self.endpoints)?)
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
        let response = self.fetch(self.endpoints.manifest.as_str(), timeout).await;
        self.refresh(cached, response)
    }

    fn refresh(
        &self,
        cached: Result<Manifest, Error>,
        response: Result<Vec<u8>, Error>,
    ) -> Result<Metadata<Manifest>, Error> {
        let parsed =
            response.and_then(|bytes| Ok((Manifest::parse(&bytes, &self.endpoints)?, bytes)));
        match parsed {
            Ok((manifest, bytes)) => {
                let mut result = Metadata::new(manifest);
                result.cache(self, &self.scoped_key(INDEX), &bytes);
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

    pub async fn assets(&self, id: &str, offline: bool) -> Result<Metadata<AssetPlan>, Error> {
        let version = self.version(id, offline).await?;
        let result = self.asset_snapshot(&version.value, offline).await?;
        let mut warnings = version.warnings;
        warnings.extend(result.warnings);
        Ok(Metadata {
            value: result.value.0,
            warnings,
        })
    }

    pub(super) async fn asset_snapshot(
        &self,
        version: &Version,
        offline: bool,
    ) -> Result<Metadata<(AssetPlan, Vec<u8>)>, Error> {
        let index = version.asset_index()?;
        let key = format!("mojang/assets/{}", index.sha1());
        let mut warnings = Vec::new();
        if let Some(bytes) = self.storage.metadata(&key)? {
            match index.verify(&bytes) {
                Ok(value) => {
                    return Ok(Metadata {
                        value: (value, bytes),
                        warnings,
                    });
                }
                Err(error) if offline => return Err(error.into()),
                Err(_) => warnings.push("Replacing invalid local asset index.".into()),
            }
        } else if offline {
            return Err(Error::NotCached(format!(
                "Minecraft {} asset index",
                version.id
            )));
        }
        let bytes = self.fetch(index.url(), 45).await?;
        let mut result = Metadata {
            value: (index.verify(&bytes)?, bytes),
            warnings,
        };
        if let Err(e) = self.storage.cache_metadata(&key, &result.value.1) {
            result.warn(format!("Could not save asset index for offline use ({e})."));
        }
        Ok(result)
    }

    pub async fn version(&self, id: &str, offline: bool) -> Result<Metadata<Version>, Error> {
        let batch = self.version_details(&[id], offline).await?;
        let value = batch
            .value
            .into_iter()
            .next()
            .expect("one requested version");
        Ok(Metadata {
            value,
            warnings: batch.warnings,
        })
    }

    fn cached_version(&self, entry: &Entry) -> Result<Version, Error> {
        let key = self.scoped_key(&format!("mojang/version/{}", entry.id));
        let bytes = self
            .storage
            .metadata(&key)?
            .ok_or_else(|| Error::NotCached(entry.id.clone()))?;
        Ok(entry.verify(&bytes, &self.endpoints)?)
    }

    pub async fn version_details(
        &self,
        ids: &[&str],
        offline: bool,
    ) -> Result<Metadata<Vec<Version>>, Error> {
        use futures_util::{StreamExt, TryStreamExt, stream};
        use std::collections::HashSet;
        let mut seen = HashSet::new();
        let ids: Vec<_> = ids.iter().copied().filter(|id| seen.insert(*id)).collect();
        if ids.is_empty() {
            return Ok(Metadata::new(Vec::new()));
        }
        let local = self.cached_manifest();
        let local = match local {
            Ok(manifest) => {
                let cached: Result<Vec<_>, Error> = ids
                    .iter()
                    .map(|id| self.cached_version(manifest.find(id)?))
                    .collect();
                match cached {
                    Ok(versions) => return Ok(Metadata::new(versions)),
                    Err(error) if offline => return Err(error),
                    Err(_) => Ok(manifest),
                }
            }
            Err(error) if offline => return Err(error),
            Err(error) => Err(error),
        };
        let catalog = self.refresh_manifest(local).await?;
        let entries = ids
            .iter()
            .map(|id| catalog.value.find(id))
            .collect::<Result<Vec<_>, _>>()?;
        let results: Vec<_> = stream::iter(entries)
            .map(|entry| self.resolve_version(entry))
            .buffered(basalt_network::MAX_CONCURRENT_REQUESTS)
            .try_collect()
            .await?;
        let mut warnings = catalog.warnings;
        let value = results
            .into_iter()
            .map(|item| {
                warnings.extend(item.warnings);
                item.value
            })
            .collect();
        Ok(Metadata { value, warnings })
    }

    async fn resolve_version(&self, entry: &Entry) -> Result<Metadata<Version>, Error> {
        let mut warnings = Vec::new();
        match self.cached_version(entry) {
            Ok(version) => return Ok(Metadata::new(version)),
            Err(Error::NotCached(_)) => {}
            Err(Error::Minecraft(_)) => warnings.push(format!(
                "Replacing invalid local version metadata for {}.",
                entry.id
            )),
            Err(error) => return Err(error),
        }
        let bytes = self.fetch(entry.url(), 45).await?;
        let mut result = Metadata {
            value: entry.verify(&bytes, &self.endpoints)?,
            warnings,
        };
        result.cache(
            self,
            &self.scoped_key(&format!("mojang/version/{}", entry.id)),
            &bytes,
        );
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

    #[tokio::test]
    async fn verifies_legacy_asset_indexes_offline_and_rejects_cache_damage() {
        use sha1::{Digest, Sha1};
        let dir = tempfile::tempdir().unwrap();
        let session = open(&dir);
        let data =
            serde_json::json!({"objects":{"sound/a":{"hash":"a".repeat(40),"size":7}}}).to_string();
        let digest = format!("{:x}", Sha1::digest(&data));
        let version = serde_json::json!({"id":"demo","mainClass":"Main","assetIndex":{
            "id":"pre-1.6","url":"https://piston-meta.mojang.com/example","size":data.len(),"sha1":digest.to_ascii_uppercase()
        }}).to_string();
        let mut manifest: serde_json::Value = serde_json::from_str(VALID).unwrap();
        manifest["versions"][0]["sha1"] = format!("{:x}", Sha1::digest(&version)).into();
        session
            .storage
            .cache_metadata(INDEX, manifest.to_string().as_bytes())
            .unwrap();
        session
            .storage
            .cache_metadata("mojang/version/demo", version.as_bytes())
            .unwrap();
        assert!(matches!(
            session.assets("demo", true).await,
            Err(Error::NotCached(_))
        ));
        let key = format!("mojang/assets/{digest}");
        session
            .storage
            .cache_metadata(&key, data.as_bytes())
            .unwrap();
        for offline in [true, false] {
            let plan = session.assets("demo", offline).await.unwrap().value;
            assert_eq!(plan.id, "pre-1.6");
            assert_eq!(plan.total_bytes, 7);
        }
        session
            .storage
            .cache_metadata(&key, data.replace('7', "8").as_bytes())
            .unwrap();
        assert!(matches!(
            session.assets("demo", true).await,
            Err(Error::Minecraft(basalt_minecraft::Error::Checksum))
        ));
        assert!(session.network.get().is_none());
    }
}
