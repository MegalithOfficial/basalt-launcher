//! Mojang metadata validation. No network, database or window dependencies.

use serde::Deserialize;
use sha1::{Digest, Sha1};
use std::collections::HashSet;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use url::Url;

pub const MANIFEST_URL: &str = "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Malformed Minecraft metadata: {0}")]
    Json(#[from] serde_json::Error),
    #[error("The version list has missing, duplicate or invalid entries")]
    Manifest,
    #[error("Unknown Minecraft version: {0}")]
    Unknown(String),
    #[error("Version metadata does not match its SHA-1 checksum")]
    Checksum,
    #[error("Invalid metadata for the selected Minecraft version")]
    Version,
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

impl Manifest {
    pub fn parse(bytes: &[u8]) -> Result<Self, Error> {
        let manifest: Self = serde_json::from_slice(bytes)?;
        let mut ids = HashSet::new();
        for v in &manifest.versions {
            if v.id.trim().is_empty()
                || v.id.contains(char::is_control)
                || !matches!(
                    v.kind.as_str(),
                    "release" | "snapshot" | "old_alpha" | "old_beta"
                )
                || OffsetDateTime::parse(&v.time, &Rfc3339).is_err()
                || OffsetDateTime::parse(&v.release_time, &Rfc3339).is_err()
                || !ids.insert(&v.id)
                || v.sha1.len() != 40
                || !v.sha1.bytes().all(|b| b.is_ascii_hexdigit())
                || !Url::parse(&v.url).is_ok_and(|url| {
                    url.scheme() == "https"
                        && matches!(
                            url.host_str(),
                            Some("piston-meta.mojang.com" | "launchermeta.mojang.com")
                        )
                        && url.path() != "/"
                        && url.username().is_empty()
                        && url.password().is_none()
                        && url.port().is_none()
                })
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
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Java {
    major_version: u32,
}

#[derive(Debug, Deserialize)]
struct Downloads {
    client: Option<ClientJar>,
}

#[derive(Debug, Deserialize)]
pub struct ClientJar {
    pub sha1: String,
    pub size: u64,
    pub url: String,
}

impl Version {
    pub fn client(&self) -> Result<&ClientJar, Error> {
        let client = self
            .downloads
            .as_ref()
            .and_then(|d| d.client.as_ref())
            .ok_or(Error::Version)?;
        if client.size == 0
            || client.sha1.len() != 40
            || !client.sha1.bytes().all(|b| b.is_ascii_hexdigit())
            || !Url::parse(&client.url).is_ok_and(|url| {
                url.scheme() == "https"
                    && matches!(
                        url.host_str(),
                        Some("piston-data.mojang.com" | "launcher.mojang.com")
                    )
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.port().is_none()
                    && url.path() != "/"
            })
        {
            return Err(Error::Version);
        }
        Ok(client)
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

    pub fn verify(&self, bytes: &[u8]) -> Result<Version, Error> {
        if !format!("{:x}", Sha1::digest(bytes)).eq_ignore_ascii_case(&self.sha1) {
            return Err(Error::Checksum);
        }
        let mut version: Version = serde_json::from_slice(bytes)?;
        if let Some(client) = version.downloads.as_mut().and_then(|d| d.client.as_mut()) {
            client.sha1.make_ascii_lowercase();
            version.client()?;
        }
        if version.id != self.id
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
        let list = Manifest::parse(fixture().to_string().as_bytes()).unwrap();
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
            assert!(Manifest::parse(data.to_string().as_bytes()).is_err());
        }
    }

    #[test]
    fn checks_identity_even_with_a_valid_digest() {
        let list = Manifest::parse(fixture().to_string().as_bytes()).unwrap();
        let mut entry = list.versions.into_iter().next().unwrap();
        let data = br#"{"id":"v2","mainClass":"Main"}"#;
        assert!(matches!(entry.verify(data), Err(Error::Checksum)));
        entry.sha1 = format!("{:X}", Sha1::digest(data));
        assert_eq!(entry.verify(data).unwrap().java_major(), 8);
        entry.id = "other".into();
        assert!(matches!(entry.verify(data), Err(Error::Version)));
    }
}
