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

#[derive(Debug, Serialize, Deserialize)]
pub struct Instance {
    pub id: String,
    pub name: String,
    pub created_at: u64,
    pub versions: BTreeMap<String, String>,
    pub launch_version: Option<String>,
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
    let directory = library(root)?.join(id);
    check_local_path(&directory)?;
    if !directory.try_exists()? {
        return Ok(None);
    }
    read_instance(&directory, id).map(Some)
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
        if Uuid::parse_str(&name).is_err() {
            continue;
        }
        match read_instance(&entry.path(), &name) {
            Ok(instance) => result.push(instance),
            Err(error) => tracing::warn!(id=%name, %error, "Skipping unreadable instance"),
        }
    }
    result.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
    Ok(result)
}

fn read_instance(directory: &Path, id: &str) -> io::Result<Instance> {
    check_local_path(directory)?;
    let path = directory.join("instance.json");
    check_local_path(&path)?;
    let instance: Instance = serde_json::from_reader(fs::File::open(path)?)?;
    if instance.id != id || instance.name.contains(char::is_control) {
        return Err(io::Error::other("Invalid instance identity"));
    }
    Ok(instance)
}

fn write_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = fs::File::create_new(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

impl Import {
    pub fn plan(root: &Path, name: &str, versions: BTreeMap<String, String>) -> io::Result<Self> {
        let directory = library(root)?;
        let base = name.trim();
        if base.is_empty() || base.contains(char::is_control) {
            return Err(io::Error::other("Invalid instance name"));
        }
        let existing = list(root)?;
        let mut name = base.to_owned();
        let mut suffix = 2;
        while existing
            .iter()
            .any(|item| item.name.eq_ignore_ascii_case(&name))
        {
            name = format!("{base} ({suffix})");
            suffix += 1;
        }
        let id = Uuid::new_v4().to_string();
        let created_at = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_secs();
        Ok(Self {
            staging: directory.join(format!(".import-{id}")),
            destination: directory.join(&id),
            instance: Instance {
                id,
                name,
                versions,
                created_at,
                launch_version: None,
            },
        })
    }

    pub fn create(&self) -> io::Result<()> {
        let parent = self.staging.parent().unwrap();
        check_local_path(parent)?;
        fs::create_dir_all(parent)?;
        fs::create_dir(&self.staging)
    }

    pub fn prepare(&self, pack_metadata: &[u8]) -> io::Result<PathBuf> {
        let game = self.staging.join("game");
        fs::create_dir(&game)?;
        write_new(
            &self.staging.join("instance.json"),
            &serde_json::to_vec_pretty(&self.instance)?,
        )?;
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
