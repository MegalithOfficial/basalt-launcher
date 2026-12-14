//! Mojang metadata validation. No network, database or window dependencies.

mod assets;
pub mod installer;
mod libraries;
pub mod loaders;
pub use assets::{AssetIndex, AssetObject, AssetPlan};
pub use libraries::{LibraryFile, LibraryPlan, LibraryTarget};

use basalt_core::Endpoints;
use serde::Deserialize;
use sha1::{Digest, Sha1};
use std::collections::HashSet;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Invalid loader metadata or version")]
    Loader,
    #[error("Malformed Minecraft metadata: {0}")]
    Json(#[from] serde_json::Error),
    #[error("The version list has missing, duplicate or invalid entries")]
    Manifest,
    #[error("Unknown Minecraft version: {0}")]
    Unknown(String),
    #[error("Minecraft metadata does not match its SHA-1 checksum")]
    Checksum,
    #[error("Invalid metadata for the selected Minecraft version")]
    Version,
    #[error("Missing or invalid Minecraft asset index reference")]
    AssetReference,
    #[error("Invalid Minecraft asset index")]
    Assets,
    #[error("Invalid or incomplete Minecraft library metadata for {0}")]
    Library(String),
}

#[derive(Debug, Deserialize)]
pub struct Latest {
    pub release: String,
    pub snapshot: String,
}

#[derive(Debug, Deserialize)]
pub struct Manifest {
    pub latest: Latest,
    versions: Vec<Entry>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub time: String,
    pub release_time: String,
    url: String,
    sha1: String,
}

fn valid_sha1(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

impl Manifest {
    pub fn parse(bytes: &[u8], endpoints: &Endpoints) -> Result<Self, Error> {
        let mut manifest: Self = serde_json::from_slice(bytes)?;
        let mut ids = HashSet::new();
        for v in &mut manifest.versions {
            v.url = endpoints.metadata_url(&v.url).ok_or(Error::Manifest)?;
            if v.id.trim().is_empty()
                || v.id.contains(char::is_control)
                || !matches!(
                    v.kind.as_str(),
                    "release" | "snapshot" | "old_alpha" | "old_beta"
                )
                || OffsetDateTime::parse(&v.time, &Rfc3339).is_err()
                || OffsetDateTime::parse(&v.release_time, &Rfc3339).is_err()
                || !ids.insert(&v.id)
                || !valid_sha1(&v.sha1)
            {
                return Err(Error::Manifest);
            }
        }
        if !ids.contains(&manifest.latest.snapshot)
            || !manifest
                .versions
                .iter()
                .any(|v| v.id == manifest.latest.release && v.kind == "release")
        {
            return Err(Error::Manifest);
        }
        Ok(manifest)
    }

    pub fn list(&self, include_snapshots: bool) -> impl Iterator<Item = &Entry> {
        self.versions
            .iter()
            .filter(move |v| include_snapshots || v.kind == "release")
    }

    pub fn find(&self, id: &str) -> Result<&Entry, Error> {
        self.versions
            .iter()
            .find(|v| v.id == id)
            .ok_or_else(|| Error::Unknown(id.into()))
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Version {
    pub id: String,
    pub main_class: String,
    java_version: Option<Java>,
    downloads: Option<Downloads>,
    logging: Option<Logging>,
    #[serde(skip)]
    source: Vec<u8>,
    asset_index: Option<AssetIndex>,
    libraries: Option<Vec<libraries::Library>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Java {
    major_version: u32,
}

#[derive(Debug, Deserialize)]
struct Downloads {
    client: Option<ClientJar>,
    client_mappings: Option<ClientJar>,
}

#[derive(Debug, Deserialize)]
struct Logging {
    client: Option<ClientLogging>,
}

#[derive(Debug, Deserialize)]
pub struct ClientLogging {
    pub argument: String,
    pub file: ClientJar,
}

#[derive(Debug, Deserialize)]
pub struct ClientJar {
    pub sha1: String,
    pub size: u64,
    pub url: String,
}

impl Version {
    pub fn source(&self) -> &[u8] {
        &self.source
    }

    pub fn logging(&self) -> Option<&ClientLogging> {
        self.logging.as_ref()?.client.as_ref()
    }

    pub fn client(&self) -> Result<&ClientJar, Error> {
        let client = self
            .downloads
            .as_ref()
            .and_then(|d| d.client.as_ref())
            .ok_or(Error::Version)?;
        Ok(client)
    }

    pub fn client_mappings(&self) -> Result<&ClientJar, Error> {
        self.downloads
            .as_ref()
            .and_then(|d| d.client_mappings.as_ref())
            .ok_or(Error::Version)
    }

    pub fn java_major(&self) -> u32 {
        self.java_version
            .as_ref()
            .map_or(8, |java| java.major_version)
    }
}

impl Entry {
    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn verify(&self, bytes: &[u8], endpoints: &Endpoints) -> Result<Version, Error> {
        Version::verify_snapshot(&self.id, &self.sha1, bytes, endpoints)
    }
}

impl Version {
    pub fn verify_snapshot(
        id: &str,
        digest: &str,
        bytes: &[u8],
        endpoints: &Endpoints,
    ) -> Result<Self, Error> {
        if !format!("{:x}", Sha1::digest(bytes)).eq_ignore_ascii_case(digest) {
            return Err(Error::Checksum);
        }
        let mut version: Version = serde_json::from_slice(bytes)?;
        version.source = bytes.to_vec();
        let logging = version
            .logging
            .as_mut()
            .and_then(|logging| logging.client.as_mut());
        if logging
            .as_ref()
            .is_some_and(|log| log.argument != "-Dlog4j.configurationFile=${path}")
        {
            return Err(Error::Version);
        }
        for client in version
            .downloads
            .as_mut()
            .into_iter()
            .flat_map(|d| d.client.iter_mut().chain(d.client_mappings.iter_mut()))
            .chain(logging.map(|log| &mut log.file))
        {
            client.sha1.make_ascii_lowercase();
            if client.size == 0 || !valid_sha1(&client.sha1) {
                return Err(Error::Version);
            }
            client.url = endpoints.client_url(&client.url).ok_or(Error::Version)?;
        }
        for library in version.libraries.iter_mut().flatten() {
            library.validate(endpoints)?;
        }
        if let Some(index) = &mut version.asset_index {
            index.validate(endpoints)?;
        }
        if version.id != id
            || version.main_class.trim().is_empty()
            || version.main_class.contains(char::is_control)
            || version.java_major() == 0
        {
            return Err(Error::Version);
        }
        Ok(version)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fixture() -> serde_json::Value {
        let entry = |id: &str, kind: &str| {
            json!({"id":id,"type":kind,"time":"2026-01-02T00:00:00Z","releaseTime":"2026-01-02T00:00:00Z",
            "url":"https://piston-meta.mojang.com/example","sha1":"a".repeat(40)})
        };
        json!({"latest":{"release":"v1","snapshot":"v2"},"versions":[entry("v2","snapshot"),entry("v1","release"),entry("v0","old_beta")]})
    }

    #[test]
    fn preserves_order_and_filters_releases() {
        let list =
            Manifest::parse(fixture().to_string().as_bytes(), &Endpoints::default()).unwrap();
        assert_eq!(
            list.list(true).map(|v| v.id.as_str()).collect::<Vec<_>>(),
            ["v2", "v1", "v0"]
        );
        assert_eq!(list.list(false).count(), 1);
        assert!(matches!(list.find("absent"), Err(Error::Unknown(_))));
    }

    #[test]
    fn rejects_inconsistent_or_untrusted_catalogs() {
        for (key, value) in [
            ("id", "v1"),
            ("sha1", "abc"),
            ("releaseTime", "garbage"),
            ("time", "2026-02-30T00:00:00Z"),
            ("id", "abc\tdef"),
            ("type", "other"),
            ("url", "https://piston-meta.mojang.com/"),
            ("url", "https://piston-meta.mojang.com.example.org/metadata"),
        ] {
            let mut data = fixture();
            data["versions"][0][key] = json!(value);
            assert!(Manifest::parse(data.to_string().as_bytes(), &Endpoints::default()).is_err());
        }
    }

    #[test]
    fn checks_identity_even_with_a_valid_digest() {
        let list =
            Manifest::parse(fixture().to_string().as_bytes(), &Endpoints::default()).unwrap();
        let mut entry = list.versions.into_iter().next().unwrap();
        let data = br#"{"id":"v2","mainClass":"Main"}"#;
        assert!(matches!(
            entry.verify(data, &Endpoints::default()),
            Err(Error::Checksum)
        ));
        entry.sha1 = format!("{:X}", Sha1::digest(data));
        assert_eq!(
            entry
                .verify(data, &Endpoints::default())
                .unwrap()
                .java_major(),
            8
        );
        entry.id = "other".into();
        assert!(matches!(
            entry.verify(data, &Endpoints::default()),
            Err(Error::Version)
        ));
    }
}
