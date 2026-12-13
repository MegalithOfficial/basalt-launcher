//! Read-only packwiz inspection. Validate bytes before parsing child documents.
use serde::{Deserialize, de::DeserializeOwned};
use std::collections::{BTreeMap, HashSet};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Invalid packwiz document: {0}")]
    Toml(#[from] toml::de::Error),
    #[error("Unsupported packwiz format or missing Minecraft version")]
    Format,
    #[error("Invalid or duplicate packwiz path")]
    Path,
    #[error("Packwiz checksum mismatch for {0}")]
    Checksum(String),
    #[error("Unsupported packwiz checksum algorithm: {0}")]
    Algorithm(String),
    #[error("Invalid packwiz metafile")]
    Meta,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct Pack {
    pub name: String,
    pub versions: BTreeMap<String, String>,
    pub index: File,
    pack_format: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct File {
    pub file: String,
    pub hash: String,
    hash_format: Option<String>,
    #[serde(default)]
    pub metafile: bool,
    #[serde(default)]
    pub preserve: bool,
    pub alias: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Index {
    hash_format: String,
    #[serde(default)]
    files: Vec<File>,
}

#[derive(Debug, Deserialize)]
pub struct Metafile {
    pub name: String,
    pub filename: String,
    pub side: Option<String>,
    pub option: Option<Optional>,
    pub download: Download,
    #[serde(default)]
    pub update: Update,
}

#[derive(Debug, Deserialize)]
pub struct Optional {
    pub optional: bool,
    #[serde(default)]
    pub default: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct Download {
    pub url: Option<String>,
    pub mode: Option<String>,
    pub hash_format: String,
    pub hash: String,
}

#[derive(Debug, Deserialize, Default)]
pub struct Update {
    pub curseforge: Option<CurseForge>,
    pub modrinth: Option<Modrinth>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct CurseForge {
    pub project_id: u64,
    pub file_id: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct Modrinth {
    pub mod_id: String,
    pub version: String,
}

fn parse<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, Error> {
    Ok(toml::from_str(
        std::str::from_utf8(bytes).map_err(|_| Error::Format)?,
    )?)
}

fn path(value: &str) -> Result<(), Error> {
    if value.contains(['\\', ':'])
        || value.contains(char::is_control)
        || value
            .split('/')
            .any(|part| matches!(part, "" | "." | "..") || part.ends_with([' ', '.']))
    {
        return Err(Error::Path);
    }
    Ok(())
}

// Resolve references relative to the index, with a leading slash anchored at the pack root.
fn resolve(base: &str, raw: &str) -> Result<String, Error> {
    let mut parts: Vec<_> = base.split('/').collect();
    parts.pop();
    let relative = if let Some(name) = raw.strip_prefix('/') {
        parts.clear();
        name
    } else {
        raw
    };
    let normalized = relative.replace("%2e", ".").replace("%2E", ".");
    for part in normalized.split('/') {
        match part {
            "." => continue,
            ".." => {
                parts.pop().ok_or(Error::Path)?;
            }
            name => {
                path(name)?;
                parts.push(name);
            }
        }
    }
    let result = parts.join("/");
    path(&result)?;
    Ok(result)
}

fn fingerprint(bytes: &[u8]) -> u32 {
    // CurseForge fingerprints use MurmurHash2 with seed 1 after whitespace removal.
    const M: u32 = 0x5bd1_e995;
    let data: Vec<_> = bytes
        .iter()
        .copied()
        .filter(|b| !matches!(b, 9 | 10 | 13 | 32))
        .collect();
    let mut hash = 1 ^ data.len() as u32;
    let (words, tail) = data.as_chunks::<4>();
    for word in words {
        let k = u32::from_le_bytes(*word).wrapping_mul(M);
        hash = hash.wrapping_mul(M) ^ (k ^ (k >> 24)).wrapping_mul(M);
    }
    if !tail.is_empty() {
        for (i, byte) in tail.iter().enumerate() {
            hash ^= u32::from(*byte) << (8 * i);
        }
        hash = hash.wrapping_mul(M);
    }
    hash = (hash ^ (hash >> 13)).wrapping_mul(M);
    hash ^ (hash >> 15)
}

impl Pack {
    pub fn parse(bytes: &[u8]) -> Result<Self, Error> {
        let mut pack: Self = parse(bytes)?;
        if !pack
            .pack_format
            .as_deref()
            .unwrap_or("packwiz:1.0.0")
            .strip_prefix("packwiz:")
            .and_then(|version| semver::Version::parse(version).ok())
            .is_some_and(|version| version.major <= 1)
            || pack.name.trim().is_empty()
            || pack.name.contains(char::is_control)
            || pack
                .versions
                .get("minecraft")
                .is_none_or(|v| v.trim().is_empty() || v.contains(char::is_control))
        {
            return Err(Error::Format);
        }
        if pack.versions.len() > 2
            || pack.versions.iter().any(|(key, value)| {
                !matches!(
                    key.as_str(),
                    "minecraft" | "fabric" | "forge" | "neoforge" | "quilt"
                ) || value.trim().is_empty()
            })
        {
            return Err(Error::Format);
        }
        pack.index.file = resolve("pack.toml", &pack.index.file)?;
        Ok(pack)
    }

    pub fn files(&self, bytes: &[u8]) -> Result<Vec<File>, Error> {
        self.index.verify(bytes)?;
        let mut index: Index = parse(bytes)?;
        let mut paths = HashSet::new();
        for file in &mut index.files {
            file.file = resolve(&self.index.file, &file.file)?;
            if let Some(alias) = &mut file.alias {
                *alias = resolve(&self.index.file, alias)?;
            }
            if !paths.insert(file.alias.as_ref().unwrap_or(&file.file).to_lowercase()) {
                return Err(Error::Path);
            }
            file.hash_format
                .get_or_insert_with(|| index.hash_format.clone());
        }
        Ok(index.files)
    }
}

impl File {
    fn verify(&self, bytes: &[u8]) -> Result<(), Error> {
        use sha1::Digest as _;
        use sha2::Digest as _;
        let hash = match self
            .hash_format
            .as_deref()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "md5" => hex::encode(md5::Md5::digest(bytes)),
            "murmur2" => fingerprint(bytes).to_string(),
            "sha1" => hex::encode(sha1::Sha1::digest(bytes)),
            "sha256" => hex::encode(sha2::Sha256::digest(bytes)),
            "sha512" => hex::encode(sha2::Sha512::digest(bytes)),
            other => return Err(Error::Algorithm(other.into())),
        };
        if !hash.eq_ignore_ascii_case(&self.hash) {
            return Err(Error::Checksum(self.file.clone()));
        }
        Ok(())
    }

    pub fn metadata(&self, bytes: &[u8]) -> Result<Metafile, Error> {
        self.verify(bytes)?;
        let meta: Metafile = parse(bytes)?;
        path(&meta.filename)?;
        if meta.filename.contains('/')
            || !matches!(
                meta.side.as_deref(),
                None | Some("client" | "server" | "both")
            )
            || (meta.download.url.is_none()
                && !(meta.download.mode.as_deref() == Some("metadata:curseforge")
                    && meta.update.curseforge.is_some()))
        {
            return Err(Error::Meta);
        }
        Ok(meta)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_within_root_and_rejects_escapes() {
        assert_eq!(
            resolve("sub/index.toml", "../mods/a.jar").unwrap(),
            "mods/a.jar"
        );
        for raw in [
            "../../other",
            "/%2E%2e/secret",
            "//host/share",
            "C:/test",
            "https://outside",
            "..\\other",
        ] {
            assert!(resolve("sub/index.toml", raw).is_err(), "{raw}");
        }
    }

    #[test]
    fn legacy_checksums_match_known_vectors_and_reject_changed_bytes() {
        for (algorithm, hash) in [
            ("md5", "900150983cd24fb0d6963f7d28e17f72"),
            ("murmur2", "1621425345"),
            (
                "sha256",
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            ),
            (
                "sha512",
                "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f",
            ),
        ] {
            let file = File {
                file: "a".into(),
                hash_format: Some(algorithm.into()),
                hash: hash.into(),
                alias: None,
                preserve: false,
                metafile: false,
            };
            file.verify(b"abc").unwrap();
            assert!(matches!(file.verify(b"abd"), Err(Error::Checksum(_))));
        }
    }
}
