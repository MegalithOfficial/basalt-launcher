//! Declarative version-1 Forge installer format. Never invoke the installer JAR.
use crate::loaders::Arguments;
use crate::{
    Error,
    loaders::{LoaderKind, valid_token},
};
use basalt_core::{Endpoints, Url};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Client,
    Server,
}

#[derive(Deserialize)]
struct Profile {
    spec: u32,
    version: String,
    minecraft: String,
    json: String,
    data: BTreeMap<String, Values>,
    processors: Vec<Processor>,
    libraries: Vec<Library>,
}

#[derive(Deserialize)]
struct Values {
    client: Option<String>,
    server: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Launch {
    id: String,
    inherits_from: String,
    libraries: Vec<Library>,
    main_class: String,
    #[serde(default)]
    arguments: Arguments,
}

#[derive(Debug, Deserialize)]
pub struct Processor {
    pub jar: String,
    pub classpath: Vec<String>,
    pub args: Vec<String>,
    sides: Option<Vec<Side>>,
    #[serde(default)]
    pub outputs: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct Library {
    name: String,
    downloads: Downloads,
}
#[derive(Deserialize)]
struct Downloads {
    artifact: Dependency,
}

#[derive(Debug, Deserialize, PartialEq)]
pub struct Dependency {
    pub path: String,
    pub sha1: String,
    pub size: u64,
    pub url: String,
}

#[derive(Debug)]
pub struct Installer {
    pub id: String,
    pub main_class: String,
    pub arguments: Arguments,
    pub runtime_libraries: Vec<String>,
    pub processors: Vec<Processor>,
    pub dependencies: BTreeMap<String, Dependency>,
    pub data: BTreeMap<String, String>,
    pub patched: Option<String>,
    pub patched_sha1: Option<String>,
}

impl LoaderKind {
    pub fn installer_url(
        self,
        endpoints: &Endpoints,
        game: &str,
        version: &str,
    ) -> Result<Url, Error> {
        if !valid_token(game) || !valid_token(version) {
            return Err(Error::Loader);
        }
        let (mut url, path) = match self {
            Self::Forge => (
                endpoints.forge_maven.clone(),
                format!(
                    "net/minecraftforge/forge/{game}-{version}/forge-{game}-{version}-installer.jar"
                ),
            ),
            Self::Neoforge => (
                endpoints.neoforge_maven.clone(),
                format!("net/neoforged/neoforge/{version}/neoforge-{version}-installer.jar"),
            ),
            _ => return Err(Error::Loader),
        };
        url.path_segments_mut()
            .map_err(|_| Error::Loader)?
            .pop_if_empty()
            .extend(path.split('/'));
        Ok(url)
    }
}

pub fn maven_path(raw: &str) -> Result<String, Error> {
    let (name, ext) = raw.split_once('@').unwrap_or((raw, "jar"));
    crate::loaders::maven_path(name, ext)
}

impl Installer {
    pub fn parse(
        kind: LoaderKind,
        game: &str,
        version: &str,
        side: Side,
        endpoints: &Endpoints,
        profile: &[u8],
        launch: &[u8],
    ) -> Result<Self, Error> {
        let expected = match kind {
            LoaderKind::Forge => format!("{game}-forge-{version}"),
            LoaderKind::Neoforge => format!("neoforge-{version}"),
            _ => return Err(Error::Loader),
        };
        let profile: Profile = serde_json::from_slice(profile)?;
        let launch: Launch = serde_json::from_slice(launch)?;
        if !valid_token(game)
            || !valid_token(version)
            || profile.spec != 1
            || profile.minecraft != game
            || profile.version != expected
            || launch.id != expected
            || launch.inherits_from != game
            || launch.main_class.trim().is_empty()
            || !matches!(profile.json.as_str(), "/version.json" | "version.json")
        {
            return Err(Error::Loader);
        }
        let runtime_libraries = launch.libraries.iter().map(|l| l.name.clone()).collect();
        let mut dependencies = BTreeMap::new();
        for entry in profile.libraries.into_iter().chain(launch.libraries) {
            let mut file = entry.downloads.artifact;
            if file.path != maven_path(&entry.name)?
                || file.size == 0
                || !crate::valid_sha1(&file.sha1)
            {
                return Err(Error::Library(entry.name));
            }
            file.sha1.make_ascii_lowercase();
            file.url = endpoints
                .installer_dependency(&file.url)
                .ok_or_else(|| Error::Library(entry.name.clone()))?;
            if !file.url.ends_with(&format!("/{}", file.path)) {
                return Err(Error::Library(entry.name));
            }
            if let Some(prev) = dependencies.get(&entry.name) {
                if prev != &file {
                    return Err(Error::Library(entry.name));
                }
            } else {
                dependencies.insert(entry.name, file);
            }
        }
        let processors: Vec<_> = profile
            .processors
            .into_iter()
            .filter(|p| p.sides.as_ref().is_none_or(|s| s.contains(&side)))
            .collect();
        for p in &processors {
            for name in std::iter::once(&p.jar).chain(&p.classpath) {
                if !dependencies.contains_key(name) {
                    return Err(Error::Library(name.clone()));
                }
            }
            for arg in &p.args {
                if arg.contains(char::is_control) {
                    return Err(Error::Loader);
                }
                if let Some(name) = arg.strip_prefix('[').and_then(|x| x.strip_suffix(']'))
                    && !dependencies.contains_key(name)
                {
                    return Err(Error::Library(name.into()));
                }
            }
        }
        let mut data: BTreeMap<_, _> = profile
            .data
            .into_iter()
            .filter_map(|(k, pair)| {
                let value = match side {
                    Side::Client => pair.client,
                    Side::Server => pair.server,
                };
                value.map(|v| (k, v))
            })
            .collect();
        if side == Side::Client {
            validate_client(&processors, &mut data, game)?;
        }
        let patched = data
            .get("PATCHED")
            .map(|v| {
                maven_path(
                    v.strip_prefix('[')
                        .and_then(|s| s.strip_suffix(']'))
                        .ok_or(Error::Loader)?,
                )
            })
            .transpose()?;
        let patched_sha1 = data
            .get("PATCHED_SHA")
            .map(|s| s.trim_matches('\'').to_ascii_lowercase());
        if processors.is_empty() || patched_sha1.as_ref().is_some_and(|s| !crate::valid_sha1(s)) {
            return Err(Error::Loader);
        }
        Ok(Self {
            id: expected,
            main_class: launch.main_class,
            arguments: launch.arguments,
            runtime_libraries,
            processors,
            dependencies,
            data,
            patched,
            patched_sha1,
        })
    }
}

pub const CLIENT_OUTPUTS: [&str; 6] = [
    "MAPPINGS",
    "MERGED_MAPPINGS",
    "MC_SLIM",
    "MC_EXTRA",
    "MC_SRG",
    "PATCHED",
];

fn placeholder(arg: &str) -> Option<&str> {
    arg.strip_prefix('{')?.strip_suffix('}')
}

impl Processor {
    pub fn is_mapping_download(&self) -> bool {
        matches!(self.args.as_slice(),[task,action,..] if task=="--task" && action=="DOWNLOAD_MOJMAPS")
    }

    pub fn output_at(&self, index: usize) -> bool {
        index > 0
            && matches!(
                self.args[index - 1].as_str(),
                "--output" | "--slim" | "--extra"
            )
    }
}

fn validate_client(
    processors: &[Processor],
    data: &mut BTreeMap<String, String>,
    game: &str,
) -> Result<(), Error> {
    if data.get("BINPATCH").map(String::as_str) != Some("/data/client.lzma") {
        return Err(Error::Loader);
    }
    let mut generated = BTreeSet::new();
    let mut names = BTreeSet::new();
    for step in processors {
        if step.is_mapping_download() {
            if step.args
                != [
                    "--task",
                    "DOWNLOAD_MOJMAPS",
                    "--version",
                    game,
                    "--side",
                    "{SIDE}",
                    "--output",
                    "{MOJMAPS}",
                ]
                || !step.outputs.is_empty()
            {
                return Err(Error::Loader);
            }
            continue;
        }
        let mut produced = BTreeSet::new();
        for (index, arg) in step.args.iter().enumerate() {
            if step.output_at(index) {
                let key = placeholder(arg)
                    .filter(|key| CLIENT_OUTPUTS.contains(key))
                    .ok_or(Error::Loader)?;
                let raw = data
                    .get(key)
                    .and_then(|v| v.strip_prefix('['))
                    .and_then(|v| v.strip_suffix(']'))
                    .ok_or(Error::Loader)?;
                let path = maven_path(raw)?;
                let filename = path.rsplit('/').next().ok_or(Error::Loader)?;
                let suffix = if matches!(key, "MAPPINGS" | "MERGED_MAPPINGS") {
                    ".txt"
                } else {
                    ".jar"
                };
                if !filename.ends_with(suffix)
                    || !names.insert(filename.to_ascii_lowercase())
                    || !produced.insert(key)
                    || generated.contains(key)
                {
                    return Err(Error::Loader);
                }
            } else if let Some(key) = placeholder(arg) {
                if !matches!(key, "MINECRAFT_JAR" | "BINPATCH" | "MOJMAPS")
                    && !generated.contains(key)
                {
                    return Err(Error::Loader);
                }
            } else if arg.contains(['{', '}']) {
                return Err(Error::Loader);
            }
        }
        if produced.is_empty() {
            return Err(Error::Loader);
        }
        for (target, reference) in &step.outputs {
            let key = placeholder(target)
                .filter(|s| produced.contains(s))
                .ok_or(Error::Loader)?;
            let hash = match placeholder(reference) {
                Some(name) => data.get(name).ok_or(Error::Loader)?,
                None => reference,
            }
            .trim_matches('\'')
            .to_ascii_lowercase();
            let field = format!("{key}_SHA");
            if !crate::valid_sha1(&hash)
                || data.get(&field).is_some_and(|previous| {
                    !previous.trim_matches('\'').eq_ignore_ascii_case(&hash)
                })
            {
                return Err(Error::Loader);
            }
            data.insert(field, hash);
        }
        generated.extend(produced);
    }
    for key in CLIENT_OUTPUTS {
        if !generated.contains(key)
            || data
                .get(&format!("{key}_SHA"))
                .is_some_and(|v| !crate::valid_sha1(v.trim_matches('\'')))
        {
            return Err(Error::Loader);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn profile() -> (serde_json::Value, serde_json::Value) {
        let lib = |name: &str| {
            let path = maven_path(name).unwrap();
            json!({"name":name,"downloads":{"artifact":{"path":path,"url":format!("https://maven.minecraftforge.net/{path}"),"sha1":"a".repeat(40),"size":4}}})
        };
        let mut profile = json!({"spec":1,"minecraft":"1.20.1","version":"1.20.1-forge-47","json":"/version.json",
            "libraries":[lib("a:worker:1")],"processors":[{"jar":"a:worker:1","classpath":[],"args":["server"],"sides":["server"]}],
            "data":{"BINPATCH":{"client":"/data/client.lzma","server":"/data/server.lzma"}}});
        for (index, key) in CLIENT_OUTPUTS.iter().enumerate() {
            let extension = if index < 2 { "txt" } else { "jar" };
            profile["data"][key] = json!({"client":format!("[a:result:1:{key}@{extension}]")});
            profile["processors"].as_array_mut().unwrap().push(json!({"jar":"a:worker:1","classpath":[],"args":["--output",format!("{{{key}}}")],"sides":["client"]}));
        }
        let launch = json!({"id":"1.20.1-forge-47","inheritsFrom":"1.20.1","mainClass":"launch.Main","libraries":[lib("z:game:1"),lib("a:second:2")]});
        (profile, launch)
    }

    fn parse(
        profile: &serde_json::Value,
        launch: &serde_json::Value,
        side: Side,
    ) -> Result<Installer, Error> {
        Installer::parse(
            LoaderKind::Forge,
            "1.20.1",
            "47",
            side,
            &Endpoints::default(),
            profile.to_string().as_bytes(),
            launch.to_string().as_bytes(),
        )
    }

    #[test]
    fn processor_dependencies_do_not_change_launch_order_or_side() {
        let (mut p, launch) = profile();
        p["processors"][6]["outputs"] = json!({"{PATCHED}":"b".repeat(40)});
        let client = parse(&p, &launch, Side::Client).unwrap();
        assert_eq!(client.runtime_libraries, ["z:game:1", "a:second:2"]);
        assert_eq!(client.processors.len(), 6);
        assert_eq!(client.patched_sha1, Some("b".repeat(40)));
        let server = parse(&p, &launch, Side::Server).unwrap();
        assert_eq!(server.processors.len(), 1);
        assert_eq!(server.data["BINPATCH"], "/data/server.lzma");
        p["data"]["PATCHED_SHA"] = json!({"client":"a".repeat(40)});
        assert!(parse(&p, &launch, Side::Client).is_err());
    }

    #[test]
    fn bad_inputs_never_reach_the_download_or_execution_stage() {
        let (mut p, launch) = profile();
        for (pointer, bad) in [
            ("/version", json!("unrelated")),
            (
                "/libraries/0/downloads/artifact/path",
                json!("../escape.jar"),
            ),
            (
                "/libraries/0/downloads/artifact/url",
                json!("https://untrusted.invalid/a/worker/1/worker-1.jar"),
            ),
            ("/processors/1/classpath", json!(["missing:dep:1"])),
            (
                "/processors/1/args",
                json!(["--input", "{MC_SRG}", "--output", "{MAPPINGS}"]),
            ),
            ("/processors/6/args", json!(["--output", "{MC_SLIM}"])),
            ("/data/PATCHED/client", json!("[a:result:1@txt]")),
            ("/data/BINPATCH/client", json!("/data/server.lzma")),
        ] {
            let original = p.pointer_mut(pointer).unwrap().take();
            *p.pointer_mut(pointer).unwrap() = bad;
            assert!(parse(&p, &launch, Side::Client).is_err(), "{pointer}");
            *p.pointer_mut(pointer).unwrap() = original;
        }
    }
}
