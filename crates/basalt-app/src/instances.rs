use crate::{Error, Instance, Metadata, Session, transfer::Transfer};
use basalt_instances::Import;
pub use basalt_instances::{Installation, PackwizState};
use std::{collections::BTreeMap, path::Path};

pub(super) const IMPORT: &str = "packwiz-import";
const CREATE: &str = "instance-create";

pub(super) fn recover(root: &Path, tasks: &mut basalt_tasks::Tasks) {
    // Installation publishes only verified cache files and an atomic descriptor.
    // Any incomplete transfer is safe to recheck on the next install.
    let installs: Vec<_> = tasks
        .interrupted()
        .iter()
        .filter(|op| op.kind == "minecraft-install")
        .map(|op| op.id)
        .collect();
    for id in installs {
        if let Err(error) = tasks.recover(id, |_| Ok(())) {
            tracing::warn!(id, %error, "Instance install recovery still pending");
        }
    }
    let pending: Vec<_> = tasks
        .interrupted()
        .iter()
        .filter(|op| matches!(op.kind.as_str(), CREATE | IMPORT))
        .map(|op| op.id)
        .collect();
    for id in pending {
        if let Err(error) = tasks.recover(id, |op| Import::recover(root, &op.resource)) {
            tracing::warn!(id, %error, "Instance staging cleanup still pending");
        }
    }
}

impl Session {
    pub fn instances(&self) -> Result<Vec<Instance>, Error> {
        basalt_instances::list(self.root()).map_err(Error::Instance)
    }

    pub fn instance(&self, id: &str) -> Result<crate::Instance, Error> {
        basalt_instances::get(self.root(), id)
            .map_err(Error::Instance)?
            .ok_or_else(|| Error::UnknownInstance(id.to_owned()))
    }

    async fn check_version(&self, version: &str, offline: bool) -> Result<Vec<String>, Error> {
        if version.trim().is_empty() || version.contains(char::is_control) {
            return Err(basalt_minecraft::Error::Unknown(version.into()).into());
        }
        let catalog = self.catalog(offline).await?;
        catalog.value.find(version)?;
        Ok(catalog.warnings)
    }

    pub async fn create_instance(
        &mut self,
        name: &str,
        version: &str,
        loader: Loader,
        offline: bool,
    ) -> Result<Metadata<Instance>, Error> {
        let mut versions = BTreeMap::from([("minecraft".into(), version.into())]);
        loader.apply(&mut versions)?;
        let root = self.root().to_owned();
        let import = Import::plan(&root, name, versions).map_err(Error::Instance)?;
        let mut warnings = self.check_version(version, offline).await?;
        if import.instance.versions.len() > 1 {
            warnings.push(LOADER_WARNING.into());
        }
        let id = self.tasks.start(&import.instance.id, CREATE, 0)?.id();
        let guard = Transfer {
            tasks: &mut self.tasks,
            id,
        };
        if let Err(error) = import.create() {
            guard.tasks.failed(id, error.to_string(), || Ok(()))?;
            return Err(Error::Instance(error));
        }
        if let Err(error) = import.prepare_game() {
            guard.tasks.failed(id, error.to_string(), || {
                Import::recover(&root, &import.instance.id)
            })?;
            return Err(Error::Instance(error));
        }
        guard.tasks.begin_commit(id)?;
        guard.finish(import.publish().map_err(Error::Instance))?;
        Ok(Metadata {
            value: import.instance,
            warnings,
        })
    }

    pub fn instance_status(&self, id: &str) -> Result<InstanceStatus, Error> {
        let instance = self.instance(id)?;
        let layout = basalt_instances::layout(self.root(), &instance).map_err(Error::Instance)?;
        let installation = instance.installation();
        let memory = self
            .game
            .resolve(instance.min_memory_mb, instance.max_memory_mb)?;
        Ok(InstanceStatus {
            instance,
            installation,
            memory,
            game_present: layout.game_present,
            packwiz: layout.packwiz,
            active_task: self
                .tasks
                .active()
                .find(|task| task.resource() == id)
                .map(|task| task.id()),
            interrupted_task: self
                .tasks
                .interrupted()
                .iter()
                .find(|op| op.resource == id)
                .map(|op| op.id),
            // Process ownership is established by the launch service in A4.
            running: None,
        })
    }

    pub async fn edit_instance(
        &mut self,
        id: &str,
        edit: InstanceEdit,
        offline: bool,
    ) -> Result<Metadata<Instance>, Error> {
        let original = self.instance(id)?;
        let mut item = original.clone();
        if self.tasks.active().any(|task| task.resource() == id)
            || self.tasks.interrupted().iter().any(|op| op.resource == id)
        {
            return Err(basalt_tasks::Error::Busy.into());
        }
        if let Some(name) = edit.name {
            item.name = basalt_instances::available_name(self.root(), &name, Some(id))
                .map_err(Error::Instance)?;
        }
        if let Some(notes) = edit.notes {
            item.notes = (!notes.trim().is_empty()).then(|| notes.trim().to_owned());
        }
        if edit.reset_memory {
            item.min_memory_mb = None;
            item.max_memory_mb = None;
        }
        item.min_memory_mb = edit.min_mb.or(item.min_memory_mb);
        item.max_memory_mb = edit.max_mb.or(item.max_memory_mb);
        self.game.resolve(item.min_memory_mb, item.max_memory_mb)?;
        let mut versions = item.versions.clone();
        if let Some(version) = edit.version {
            versions.insert("minecraft".into(), version);
        }
        if let Some(loader) = edit.loader {
            loader.apply(&mut versions)?;
        }
        let mut warnings = Vec::new();
        if item.versions != versions {
            let version = versions
                .get("minecraft")
                .ok_or_else(|| Error::MissingMinecraft(id.into()))?;
            warnings = self.check_version(version, offline).await?;
            if versions.len() > 1 {
                warnings.push(LOADER_WARNING.into());
            }
            if basalt_instances::layout(self.root(), &item)
                .map_err(Error::Instance)?
                .packwiz
                != PackwizState::Absent
            {
                warnings.push("Packwiz files were preserved. Check compatibility with the requested versions.".into());
            }
            item.versions = versions;
        }
        basalt_instances::save(self.root(), &original, &item).map_err(Error::Instance)?;
        Ok(Metadata {
            value: item,
            warnings,
        })
    }
}

const LOADER_WARNING: &str =
    "Loader requested. Availability and compatibility have not been verified.";

#[derive(Default)]
pub struct InstanceEdit {
    pub name: Option<String>,
    pub notes: Option<String>,
    pub version: Option<String>,
    pub loader: Option<Loader>,
    pub reset_memory: bool,
    pub min_mb: Option<u32>,
    pub max_mb: Option<u32>,
}

pub enum Loader {
    Vanilla,
    Modded { kind: String, version: String },
}

impl Loader {
    fn apply(self, versions: &mut BTreeMap<String, String>) -> Result<(), Error> {
        versions.retain(|key, _| key == "minecraft");
        if let Self::Modded { kind, version } = self {
            if !matches!(kind.as_str(), "fabric" | "forge" | "neoforge" | "quilt")
                || version.trim().is_empty()
                || version.contains(char::is_control)
                || version.contains(['/', '\\'])
            {
                return Err(Error::InvalidLoader);
            }
            versions.insert(kind, version.trim().into());
        }
        Ok(())
    }
}

pub struct InstanceStatus {
    pub instance: Instance,
    pub installation: Installation,
    pub game_present: bool,
    pub packwiz: PackwizState,
    pub memory: crate::Memory,
    pub active_task: Option<i64>,
    pub interrupted_task: Option<i64>,
    pub running: Option<bool>,
}
