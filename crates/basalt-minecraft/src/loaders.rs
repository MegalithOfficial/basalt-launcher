use crate::Error;
use basalt_core::{Endpoints, Url};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::str::FromStr;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum LoaderKind {
    Fabric,
    Quilt,
    Forge,
    Neoforge,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Channel {
    Stable,
    Unstable,
    Latest,
    Recommended,
    Unknown,
}

#[derive(Debug)]
pub struct Release {
    pub version: String,
    pub channel: Channel,
}

#[derive(Debug)]
pub struct Catalog {
    pub kind: LoaderKind,
    pub minecraft: String,
    pub source: Url,
    pub versions: Vec<Release>,
}

#[derive(Deserialize)]
struct Row {
    loader: Loader,
    intermediary: Option<Intermediary>,
}
#[derive(Deserialize)]
struct Loader {
    version: String,
    stable: Option<bool>,
}
#[derive(Deserialize)]
struct Intermediary {
    version: String,
}
#[derive(Deserialize)]
struct Promotions {
    promos: HashMap<String, String>,
}
#[derive(Deserialize)]
struct Versions {
    versions: Vec<String>,
}

pub fn valid_token(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with('.')
        && !value.contains("..")
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b".-_+".contains(&c))
}

impl FromStr for LoaderKind {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self, Error> {
        Self::ALL
            .into_iter()
            .find(|k| k.name() == s)
            .ok_or(Error::Loader)
    }
}

impl LoaderKind {
    pub const ALL: [Self; 4] = [Self::Fabric, Self::Quilt, Self::Forge, Self::Neoforge];

    pub fn name(self) -> &'static str {
        match self {
            Self::Fabric => "fabric",
            Self::Quilt => "quilt",
            Self::Forge => "forge",
            Self::Neoforge => "neoforge",
        }
    }

    pub fn catalog_url(self, endpoints: &Endpoints, game: &str) -> Result<Url, Error> {
        if !valid_token(game) {
            return Err(Error::Loader);
        }
        let mut base = match self {
            Self::Fabric => endpoints.fabric_meta.clone(),
            Self::Quilt => endpoints.quilt_meta.clone(),
            Self::Forge => return Ok(endpoints.forge_promotions.clone()),
            Self::Neoforge => return Ok(endpoints.neoforge_versions.clone()),
        };
        base.path_segments_mut()
            .map_err(|_| Error::Loader)?
            .pop_if_empty()
            .push(game);
        Ok(base)
    }

    pub fn profile_url(
        self,
        endpoints: &Endpoints,
        game: &str,
        version: &str,
    ) -> Result<Url, Error> {
        if !valid_token(version) || !matches!(self, Self::Fabric | Self::Quilt) {
            return Err(Error::Loader);
        }
        let mut url = self.catalog_url(endpoints, game)?;
        url.path_segments_mut()
            .map_err(|_| Error::Loader)?
            .extend([version, "profile", "json"]);
        Ok(url)
    }

    pub fn catalog(
        self,
        endpoints: &Endpoints,
        game: &str,
        bytes: &[u8],
    ) -> Result<Catalog, Error> {
        let source = self.catalog_url(endpoints, game)?;
        let mut versions = Vec::new();
        let mut seen = HashSet::new();
        let mut add = |version: String, channel| {
            if !valid_token(&version) {
                return Err(Error::Loader);
            }
            if seen.insert(version.clone()) {
                versions.push(Release { version, channel });
            }
            Ok(())
        };
        match self {
            Self::Fabric | Self::Quilt => {
                for row in serde_json::from_slice::<Vec<Row>>(bytes)? {
                    if row.intermediary.is_some_and(|v| v.version != game) {
                        return Err(Error::Loader);
                    }
                    add(
                        row.loader.version,
                        match row.loader.stable {
                            Some(true) => Channel::Stable,
                            Some(false) => Channel::Unstable,
                            None => Channel::Unknown,
                        },
                    )?;
                }
            }
            Self::Forge => {
                let promotions: Promotions = serde_json::from_slice(bytes)?;
                for (label, channel) in [
                    ("recommended", Channel::Recommended),
                    ("latest", Channel::Latest),
                ] {
                    if let Some(version) = promotions.promos.get(&format!("{game}-{label}")) {
                        add(version.clone(), channel)?;
                    }
                }
            }
            Self::Neoforge => {
                let all: Versions = serde_json::from_slice(bytes)?;
                let prefix = match game.strip_prefix("1.") {
                    Some(rest) if rest.contains('.') => format!("{rest}."),
                    Some(rest) => format!("{rest}.0."),
                    None => format!("{game}."),
                };
                for v in all
                    .versions
                    .into_iter()
                    .rev()
                    .filter(|v| v.starts_with(&prefix))
                {
                    let channel = if v.contains("-beta") {
                        Channel::Unstable
                    } else {
                        Channel::Unknown
                    };
                    add(v, channel)?;
                }
            }
        }
        Ok(Catalog {
            kind: self,
            minecraft: game.into(),
            source,
            versions,
        })
    }
}

#[derive(Debug, Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Profile {
    pub id: String,
    pub inherits_from: String,
    pub main_class: String,
    #[serde(default)]
    pub arguments: Arguments,
    pub libraries: Vec<MavenLibrary>,
}

#[derive(Default, Debug, Deserialize, serde::Serialize)]
pub struct Arguments {
    #[serde(default)]
    pub game: Vec<serde_json::Value>,
    #[serde(default)]
    pub jvm: Vec<serde_json::Value>,
}

#[derive(Debug, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct MavenLibrary {
    pub name: String,
    pub url: String,
    pub sha1: Option<String>,
    pub sha256: Option<String>,
    pub sha512: Option<String>,
    pub md5: Option<String>,
    pub size: Option<u64>,
}

fn coordinate(name: &str) -> Result<(&str, &str, &str, Option<&str>), Error> {
    let mut split = name.split(':');
    let mut next = || {
        split
            .next()
            .filter(|s| valid_token(s))
            .ok_or_else(|| Error::Library(name.into()))
    };
    let (group, artifact, version) = (next()?, next()?, next()?);
    let classifier = split.next();
    if group.ends_with('.') || classifier.is_some_and(|s| !valid_token(s)) || split.next().is_some()
    {
        return Err(Error::Library(name.into()));
    }
    Ok((group, artifact, version, classifier))
}

pub(super) fn maven_path(name: &str, ext: &str) -> Result<String, Error> {
    let (group, artifact, version, classifier) = coordinate(name)?;
    if !valid_token(ext) {
        return Err(Error::Loader);
    }
    let suffix = classifier.map(|s| format!("-{s}")).unwrap_or_default();
    Ok(format!(
        "{}/{artifact}/{version}/{artifact}-{version}{suffix}.{ext}",
        group.replace('.', "/")
    ))
}

pub(super) fn identity(name: &str) -> Result<(&str, &str, Option<&str>), Error> {
    let (group, artifact, _, classifier) = coordinate(name)?;
    Ok((group, artifact, classifier))
}

impl MavenLibrary {
    pub fn has_sha2(&self) -> bool {
        self.sha256.is_some() || self.sha512.is_some()
    }

    pub fn artifact_url(&self, endpoints: &Endpoints) -> Result<Url, Error> {
        let path = maven_path(&self.name, "jar")?;
        let mut url = endpoints
            .loader_repository(&self.url)
            .ok_or_else(|| Error::Library(self.name.clone()))?
            .clone();
        url.path_segments_mut()
            .map_err(|_| Error::Loader)?
            .pop_if_empty()
            .extend(path.split('/'));
        Ok(url)
    }
}

impl Profile {
    pub fn parse(
        bytes: &[u8],
        kind: LoaderKind,
        game: &str,
        version: &str,
        endpoints: &Endpoints,
    ) -> Result<Self, Error> {
        let mut profile: Self = serde_json::from_slice(bytes)?;
        let required = match kind {
            LoaderKind::Fabric => format!("net.fabricmc:fabric-loader:{version}"),
            LoaderKind::Quilt => format!("org.quiltmc:quilt-loader:{version}"),
            _ => return Err(Error::Loader),
        };
        if profile.inherits_from != game
            || profile.id == game
            || !valid_token(game)
            || !valid_token(version)
            || profile.id != format!("{}-loader-{version}-{game}", kind.name())
            || !profile.main_class.split('.').all(|s| {
                !s.is_empty()
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'$')
            })
            || !profile.libraries.iter().any(|lib| lib.name == required)
        {
            return Err(Error::Loader);
        }
        let mut keys = HashSet::new();
        for lib in &mut profile.libraries {
            lib.artifact_url(endpoints)?;
            if !keys.insert(identity(&lib.name)?) || lib.size == Some(0) {
                return Err(Error::Library(lib.name.clone()));
            }
            for (value, len) in [(&lib.sha256, 64), (&lib.sha512, 128), (&lib.md5, 32)] {
                if value
                    .as_ref()
                    .is_some_and(|s| s.len() != len || !s.bytes().all(|b| b.is_ascii_hexdigit()))
                {
                    return Err(Error::Library(lib.name.clone()));
                }
            }
            if let Some(hash) = &mut lib.sha1 {
                if !crate::valid_sha1(hash) {
                    return Err(Error::Library(lib.name.clone()));
                }
                hash.make_ascii_lowercase();
            }
        }
        Ok(profile)
    }

    pub fn merged_arguments(&self, parent: &crate::Version) -> Result<Arguments, Error> {
        #[derive(Deserialize)]
        struct Parent {
            #[serde(default)]
            arguments: Arguments,
        }
        if parent.id != self.inherits_from {
            return Err(Error::Loader);
        }
        let mut args = serde_json::from_slice::<Parent>(parent.source())?.arguments;
        args.game.extend_from_slice(&self.arguments.game);
        args.jvm.extend_from_slice(&self.arguments.jvm);
        Ok(args)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use sha1::{Digest, Sha1};

    #[test]
    fn versions_match_exact_game_boundaries_and_deduplicate_promotions() {
        let endpoints = Endpoints::default();
        let data = br#"{"versions":["21.0.1","21.1.2","26.1.2.9","26.1.20.1","26.2.0.59"]}"#;
        for (game, expected) in [
            ("1.21", "21.0.1"),
            ("1.21.1", "21.1.2"),
            ("26.1.2", "26.1.2.9"),
            ("26.2", "26.2.0.59"),
        ] {
            let list = LoaderKind::Neoforge
                .catalog(&endpoints, game, data)
                .unwrap();
            assert_eq!(list.versions.len(), 1);
            assert_eq!(list.versions[0].version, expected);
        }
        let list = LoaderKind::Forge
            .catalog(
                &endpoints,
                "1.20.1",
                br#"{"promos":{"1.20.1-latest":"47","1.20.1-recommended":"47"}}"#,
            )
            .unwrap();
        assert_eq!(list.versions.len(), 1);
        assert_eq!(list.versions[0].channel, Channel::Recommended);
    }

    #[test]
    fn quilt_profile_preserves_classifier_and_parent_argument_order() {
        let endpoints = Endpoints::default();
        let lib = |name: &str, hash: &str| json!({"name":name,"downloads":{"artifact":{"url":"https://libraries.minecraft.net/example.jar","sha1":hash.repeat(40),"size":1}}});
        let bytes = json!({"id":"1.20.1","mainClass":"Vanilla","arguments":{"jvm":["base"],"game":["first"]},"libraries":[lib("org.asm:asm:1","a"),lib("org.asm:asm:1:natives-linux","b")]}).to_string();
        let parent = crate::Version::verify_snapshot(
            "1.20.1",
            &format!("{:x}", Sha1::digest(&bytes)),
            bytes.as_bytes(),
            &endpoints,
        )
        .unwrap();
        let mut child = json!({"id":"quilt-loader-1-1.20.1","inheritsFrom":"1.20.1","mainClass":"quilt.Main","arguments":{"jvm":["child"],"game":["second"]},
            "libraries":[{"name":"org.quiltmc:quilt-loader:1","url":"https://maven.quiltmc.org/repository/release/"},{"name":"org.asm:asm:2","url":"https://maven.fabricmc.net/"}]});
        let parse = |v: &serde_json::Value| {
            Profile::parse(
                v.to_string().as_bytes(),
                LoaderKind::Quilt,
                "1.20.1",
                "1",
                &endpoints,
            )
        };
        let profile = parse(&child).unwrap();
        assert_eq!(profile.main_class, "quilt.Main");
        let args = profile.merged_arguments(&parent).unwrap();
        assert_eq!(args.jvm, ["base", "child"]);
        assert_eq!(args.game, ["first", "second"]);
        let plan = parent
            .parent_libraries(
                crate::LibraryTarget {
                    os: "linux",
                    arch: "x86_64",
                    version: None,
                },
                Some(&profile),
            )
            .unwrap();
        assert_eq!(plan.classpath.len(), 1);
        assert_eq!(plan.classpath[0].sha1, "b".repeat(40));
        for value in ["org.asm:asm:2:../bin", "org.asm:asm:2%2f"] {
            child["libraries"][1]["name"] = json!(value);
            assert!(parse(&child).is_err());
        }
        child["libraries"][1]["name"] = json!("org.asm:asm:2");
        child["inheritsFrom"] = child["id"].clone();
        assert!(parse(&child).is_err());
        child.as_object_mut().unwrap().remove("inheritsFrom");
        assert!(parse(&child).is_err());
    }
}
