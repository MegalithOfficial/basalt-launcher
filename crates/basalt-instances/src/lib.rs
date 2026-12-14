//! A staged instance is never returned by the library. Only the application
//! holding the exclusive development profile lock may publish an instance.
use basalt_platform::check_local_path;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    time::SystemTime,
};
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Instance {
    pub id: String,
    pub name: String,
    pub created_at: u64,
    pub versions: BTreeMap<String, String>,
    pub launch_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed_metadata_sha1: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed_loader_sha1: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed_versions: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_memory_mb: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_memory_mb: Option<u32>,
    #[serde(skip)]
    directory: PathBuf,
    #[serde(flatten)]
    other: BTreeMap<String, serde_json::Value>,
}

pub struct Import {
    pub instance: Instance,
    staging: PathBuf,
    destination: PathBuf,
}

fn library(root: &Path) -> io::Result<PathBuf> {
    let path = root.join("instances");
    check_local_path(&path)?;
    Ok(path)
}

pub fn get(root: &Path, id: &str) -> io::Result<Option<Instance>> {
    if Uuid::parse_str(id).is_err() {
        return Ok(None);
    }
    let mut matches = list(root)?.into_iter().filter(|item| item.id == id);
    let first = matches.next();
    if matches.next().is_some() {
        return Err(io::Error::other(format!(
            "Multiple instance folders claim ID {id}"
        )));
    }
    Ok(first)
}

pub fn list(root: &Path) -> io::Result<Vec<Instance>> {
    let directory = library(root)?;
    if !directory.try_exists()? {
        return Ok(Vec::new());
    }
    let mut result = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || !entry.file_type()?.is_dir() {
            continue;
        }
        match read_instance(&entry.path()) {
            Ok(instance) => result.push(instance),
            Err(error) => tracing::warn!(id=%name, %error, "Skipping unreadable instance"),
        }
    }
    result.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
    Ok(result)
}

fn read_instance(directory: &Path) -> io::Result<Instance> {
    check_local_path(directory)?;
    let path = directory.join("instance.json");
    check_local_path(&path)?;
    let mut instance: Instance = serde_json::from_reader(fs::File::open(path)?)?;
    if Uuid::parse_str(&instance.id).is_err()
        || instance.name.trim().is_empty()
        || instance.name.contains(char::is_control)
        || instance
            .launch_version
            .as_deref()
            .is_some_and(|v| v.contains(char::is_control))
        || instance
            .versions
            .iter()
            .chain(instance.installed_versions.iter().flatten())
            .any(|(k, v)| k.contains(char::is_control) || v.contains(char::is_control))
    {
        return Err(io::Error::other("Invalid instance identity"));
    }
    instance.directory = directory.to_owned();
    Ok(instance)
}

fn write_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = fs::File::create_new(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

pub fn available_name(root: &Path, name: &str, except: Option<&str>) -> io::Result<String> {
    let base = name.trim();
    if base.is_empty() || base.contains(char::is_control) {
        return Err(io::Error::other("Invalid instance name"));
    }
    let existing = list(root)?;
    let mut name = base.to_owned();
    let mut suffix = 2;
    while existing
        .iter()
        .any(|item| Some(item.id.as_str()) != except && item.name.eq_ignore_ascii_case(&name))
    {
        name = format!("{base} ({suffix})");
        suffix += 1;
    }
    Ok(name)
}

#[derive(Debug, PartialEq, Eq)]
pub enum PackwizState {
    Absent,
    Present,
    Invalid,
}

#[derive(Deserialize)]
struct PackRecord {
    source: String,
    revision: String,
    #[serde(rename = "files")]
    _files: Vec<serde::de::IgnoredAny>,
}

pub struct Layout {
    pub game_present: bool,
    pub packwiz: PackwizState,
}

pub fn layout(root: &Path, item: &Instance) -> io::Result<Layout> {
    let directory = &item.directory;
    if directory.parent() != Some(library(root)?.as_path()) {
        return Err(io::Error::other("Unexpected instance directory"));
    }
    check_local_path(directory)?;
    let game = directory.join("game");
    let pack = directory.join("packwiz.json");
    check_local_path(&game)?;
    check_local_path(&pack)?;
    Ok(Layout {
        game_present: game.is_dir(),
        packwiz: if !pack.try_exists()? {
            PackwizState::Absent
        } else if pack.is_file()
            && serde_json::from_reader::<_, PackRecord>(fs::File::open(pack)?)
                .is_ok_and(|record| !record.source.is_empty() && !record.revision.is_empty())
        {
            PackwizState::Present
        } else {
            PackwizState::Invalid
        },
    })
}

/// Replace only the descriptor, never the game directory or pack manifest.
pub fn save(root: &Path, original: &Instance, instance: &Instance) -> io::Result<()> {
    let directory = &instance.directory;
    if directory.parent() != Some(library(root)?.as_path())
        || instance.id != original.id
        || read_instance(directory)? != *original
    {
        return Err(io::Error::other(
            "Instance changed during editing. Reload it before saving",
        ));
    }
    let mut temp = tempfile::NamedTempFile::new_in(directory)?;
    serde_json::to_writer_pretty(&mut temp, instance)?;
    temp.as_file().sync_all()?;
    temp.persist(directory.join("instance.json"))
        .map_err(|e| e.error)?;
    Ok(())
}

impl Import {
    pub fn plan(root: &Path, name: &str, versions: BTreeMap<String, String>) -> io::Result<Self> {
        let directory = library(root)?;
        let name = available_name(root, name, None)?;
        let id = Uuid::new_v4().to_string();
        let created_at = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_secs();
        Ok(Self {
            staging: directory.join(format!(".import-{id}")),
            destination: directory.join(&id),
            instance: Instance {
                directory: directory.join(&id),
                id,
                name,
                versions,
                created_at,
                launch_version: None,
                installed_metadata_sha1: None,
                installed_loader_sha1: None,
                installed_versions: None,
                notes: None,
                min_memory_mb: None,
                max_memory_mb: None,
                other: BTreeMap::new(),
            },
        })
    }

    pub fn create(&self) -> io::Result<()> {
        let parent = self.staging.parent().unwrap();
        check_local_path(parent)?;
        fs::create_dir_all(parent)?;
        fs::create_dir(&self.staging)
    }

    pub fn prepare_game(&self) -> io::Result<PathBuf> {
        let game = self.staging.join("game");
        fs::create_dir(&game)?;
        write_new(
            &self.staging.join("instance.json"),
            &serde_json::to_vec_pretty(&self.instance)?,
        )?;
        Ok(game)
    }

    pub fn prepare(&self, pack_metadata: &[u8]) -> io::Result<PathBuf> {
        let game = self.prepare_game()?;
        write_new(&self.staging.join("packwiz.json"), pack_metadata)?;
        Ok(game)
    }

    pub fn publish(&self) -> io::Result<()> {
        check_local_path(&self.destination)?;
        if self.destination.try_exists()? {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        fs::rename(&self.staging, &self.destination)
    }

    /// On either side of the rename, only the unpublished staging directory
    /// is disposable. Never roll back a published instance.
    pub fn recover(root: &Path, id: &str) -> io::Result<()> {
        let uuid = Uuid::parse_str(id).map_err(io::Error::other)?;
        if uuid.to_string() != id {
            return Err(io::Error::other("Unexpected import ID"));
        }
        let path = library(root)?.join(format!(".import-{uuid}"));
        check_local_path(&path)?;
        match fs::remove_dir_all(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Installation {
    MissingVersion,
    Pending,
    VersionChanged,
    Unverified,
}

impl Instance {
    pub fn game_directory(&self) -> PathBuf {
        self.directory.join("game")
    }

    pub fn installation(&self) -> Installation {
        if self
            .versions
            .get("minecraft")
            .is_none_or(|s| s.trim().is_empty())
        {
            Installation::MissingVersion
        } else if self
            .installed_versions
            .as_ref()
            .is_some_and(|installed| installed != &self.versions)
        {
            Installation::VersionChanged
        } else if self.launch_version.is_some() || self.installed_versions.is_some() {
            Installation::Unverified
        } else {
            Installation::Pending
        }
    }
}
