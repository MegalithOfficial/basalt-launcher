use super::{Endpoints, Error, Version, valid_sha1};
use serde::Deserialize;
use sha1::{Digest, Sha1};
use std::collections::BTreeMap;

#[derive(Debug, Deserialize)]
pub struct AssetIndex {
    id: String,
    sha1: String,
    size: u64,
    url: String,
}

#[derive(Debug, Deserialize)]
struct IndexContents {
    #[serde(deserialize_with = "unique_names")]
    objects: BTreeMap<String, Entry>,
    #[serde(default, rename = "virtual")]
    virtual_assets: bool,
    #[serde(default)]
    map_to_resources: bool,
}

#[derive(Debug, Deserialize)]
struct Entry {
    hash: String,
    size: u64,
}

// The default map deserializer silently overwrites duplicate logical names.
fn unique_names<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<BTreeMap<String, Entry>, D::Error> {
    struct Names;
    impl<'de> serde::de::Visitor<'de> for Names {
        type Value = BTreeMap<String, Entry>;

        fn expecting(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            fmt.write_str("a mapping of unique asset names to objects")
        }

        fn visit_map<M: serde::de::MapAccess<'de>>(
            self,
            mut map: M,
        ) -> Result<Self::Value, M::Error> {
            let mut entries = BTreeMap::new();
            while let Some((name, object)) = map.next_entry()? {
                if entries.insert(name, object).is_some() {
                    return Err(serde::de::Error::custom("duplicate asset name"));
                }
            }
            Ok(entries)
        }
    }
    input.deserialize_map(Names)
}

#[derive(Debug)]
pub struct AssetPlan {
    pub id: String,
    pub virtual_assets: bool,
    pub map_to_resources: bool,
    pub objects: Vec<AssetObject>,
    pub total_bytes: u64,
}

#[derive(Debug)]
pub struct AssetObject {
    sha1: String,
    pub size: u64,
    pub names: Vec<String>,
}

impl AssetObject {
    pub fn sha1(&self) -> &str {
        &self.sha1
    }

    pub fn url(&self, endpoints: &Endpoints) -> String {
        endpoints.asset_url(&self.sha1[..2], &self.sha1)
    }
}

impl Version {
    pub fn asset_index(&self) -> Result<&AssetIndex, Error> {
        self.asset_index.as_ref().ok_or(Error::AssetReference)
    }
}

impl AssetIndex {
    pub(super) fn validate(&mut self, endpoints: &Endpoints) -> Result<(), Error> {
        if self.id.split('.').any(str::is_empty)
            || !self
                .id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            || !valid_sha1(&self.sha1)
            || self.size == 0
        {
            return Err(Error::AssetReference);
        }
        self.url = endpoints
            .metadata_url(&self.url)
            .ok_or(Error::AssetReference)?;
        self.sha1.make_ascii_lowercase();
        Ok(())
    }

    pub fn sha1(&self) -> &str {
        &self.sha1
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn verify(&self, bytes: &[u8]) -> Result<AssetPlan, Error> {
        if bytes.len() as u64 != self.size {
            return Err(Error::Assets);
        }
        if format!("{:x}", Sha1::digest(bytes)) != self.sha1 {
            return Err(Error::Checksum);
        }
        let index: IndexContents = serde_json::from_slice(bytes)?;
        if index.objects.is_empty() {
            return Err(Error::Assets);
        }
        let mut objects = BTreeMap::new();
        let mut total_bytes = 0u64;
        for (name, mut entry) in index.objects {
            if !valid_sha1(&entry.hash)
                || entry.size == 0
                || name.contains(['\\', ':'])
                || name.contains(char::is_control)
                || name.split('/').any(|part| matches!(part, "" | "." | ".."))
            {
                return Err(Error::Assets);
            }
            entry.hash.make_ascii_lowercase();
            let object = objects
                .entry(entry.hash)
                .or_insert_with_key(|sha1| AssetObject {
                    sha1: sha1.clone(),
                    size: entry.size,
                    names: Vec::new(),
                });
            if object.size != entry.size {
                return Err(Error::Assets);
            }
            if object.names.is_empty() {
                total_bytes = total_bytes.checked_add(entry.size).ok_or(Error::Assets)?;
            }
            object.names.push(name);
        }
        Ok(AssetPlan {
            id: self.id.clone(),
            virtual_assets: index.virtual_assets,
            map_to_resources: index.map_to_resources,
            objects: objects.into_values().collect(),
            total_bytes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn reference(bytes: &[u8]) -> AssetIndex {
        AssetIndex {
            id: "pre-1.6".into(),
            sha1: format!("{:x}", Sha1::digest(bytes)),
            size: bytes.len() as u64,
            url: "https://piston-meta.mojang.com/index.json".into(),
        }
    }

    #[test]
    fn preserves_aliases_and_sorts_unique_downloads() {
        let data = json!({"virtual":true, "map_to_resources":true,"objects":{
            "a":{"hash":"F".repeat(40),"size":4},
            "b":{"hash":"a".repeat(40),"size":2},
            "d/c":{"hash":"f".repeat(40),"size":4}
        }})
        .to_string();
        let bytes = data.as_bytes();
        let mut index = reference(bytes);
        let plan = index.verify(bytes).unwrap();
        assert!(plan.virtual_assets && plan.map_to_resources);
        assert_eq!(plan.objects.len(), 2);
        assert_eq!(plan.total_bytes, 6);
        assert_eq!(plan.objects[1].names, ["a", "d/c"]);
        assert_eq!(
            plan.objects[0].url(&Endpoints::default()),
            format!(
                "https://resources.download.minecraft.net/aa/{}",
                "a".repeat(40)
            )
        );
        index.size += 1;
        assert!(matches!(index.verify(bytes), Err(Error::Assets)));
    }

    #[test]
    fn rejects_ambiguous_or_malformed_objects_even_with_correct_digest() {
        let a = "a".repeat(40);
        let b = "b".repeat(40);
        for (name, hash, size) in [
            ("alias", a.as_str(), 2),
            ("alias", "x", 1),
            ("alias", "é", 1),
            ("../alias", &b, 1),
            ("a", &b, 1),
            ("alias", &b, u64::MAX),
        ] {
            let data = format!(
                r#"{{"objects":{{"a":{{"hash":"{a}","size":1}},"{name}":{{"hash":"{hash}","size":{size}}}}}}}"#
            );
            assert!(reference(data.as_bytes()).verify(data.as_bytes()).is_err());
        }
    }
}
