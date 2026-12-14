//! Shared application operations for the native desktop and CLI.

mod assets;
mod browser;
mod bulk;
mod catalog;
mod client;
mod install;
mod installer;
pub use basalt_minecraft::installer::{Installer, Side as InstallerSide};
mod instances;
#[cfg(test)]
mod integration;
mod java;
mod loaders;
pub use loaders::MavenPolicy;
mod logging;
pub use basalt_minecraft::loaders::{
    Catalog as LoaderCatalog, Channel as LoaderChannel, LoaderKind, Release as LoaderRelease,
};
mod natives;
mod packwiz;
mod transfer;

pub use assets::CacheProgress;
pub use basalt_core::Endpoints;
pub use basalt_instances::Instance;
pub use browser::{BrowserDownload, DownloadWatch};
pub use catalog::Metadata;
pub use install::{InstallPlan, InstallPreview};
pub use instances::{Installation, InstanceEdit, InstanceStatus, Loader, PackwizState};
pub use java::{JavaStatus, Runtime};
pub use logging::Record;
pub use natives::PreparedLibraries;
pub use packwiz::PackPreview;
pub use tracing::Level;

use basalt_platform::Profile;
use basalt_storage::Storage;
use basalt_tasks::Tasks;
use serde::{Deserialize, Serialize};
use std::{path::Path, rc::Rc};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Invalid installer archive or installer checksum")]
    InstallerArchive,
    #[error("Installer sandbox unavailable: {0}")]
    Sandbox(String),
    #[error("Installer processor failed: {0}")]
    Processor(String),
    #[error(transparent)]
    Java(#[from] basalt_java::Error),
    #[error("Unknown instance: {0}")]
    UnknownInstance(String),
    #[error("This loader installation is not supported yet")]
    UnsupportedLoader,
    #[error(
        "No Maven checksum for {0}. Use --allow-missing-maven-checksum for this installation only if you trust the source."
    )]
    MissingChecksum(String),
    #[error("Invalid Maven checksum or file size for {0}")]
    InvalidChecksum(String),
    #[error("Instance changed or its game directory is missing. Rebuild the installation plan.")]
    InvalidInstallPlan,
    #[error("Invalid loader or missing loader version")]
    InvalidLoader,
    #[error("Instance {0} has no Minecraft version")]
    MissingMinecraft(String),
    #[error("Instance uses Minecraft {actual}, not {requested}")]
    VersionMismatch { actual: String, requested: String },
    #[error("No Minecraft version or instance selected")]
    MissingVersion,
    #[error("Select a working Java executable from list-java")]
    UnknownJava,
    #[error("Cannot open CurseForge or watch Downloads: {0}")]
    Browser(std::io::Error),
    #[error("CurseForge requires a browser download for {0}")]
    BrowserRequired(String),
    #[error(transparent)]
    Pack(#[from] basalt_modpacks::Error),
    #[error("Instance storage error: {0}")]
    Instance(std::io::Error),
    #[error("Cannot read local packwiz file: {0}")]
    PackFile(std::io::Error),
    #[error("Set BASALT_CURSEFORGE_API_KEY for the official CurseForge service")]
    MissingKey,
    #[error(transparent)]
    Endpoint(#[from] basalt_core::InvalidEndpoint),
    #[error(transparent)]
    Content(#[from] basalt_content::Error),
    #[error("Operation cancelled.")]
    Cancelled,
    #[error("Cannot prepare Minecraft natives: {0}")]
    Natives(#[from] natives::NativeError),
    #[error("Cannot access Minecraft cache files: {0}")]
    CacheFile(std::io::Error),
    #[error("Cannot access Minecraft client files: {0}")]
    ClientFile(std::io::Error),
    #[error("Metadata request timed out")]
    MetadataTimeout,
    #[error(transparent)]
    Network(#[from] basalt_network::Error),
    #[error(transparent)]
    Minecraft(#[from] basalt_minecraft::Error),
    #[error("No verified local metadata for {0}. Connect to the internet to fetch it.")]
    NotCached(String),
    #[error("Cannot refresh Minecraft versions ({refresh}). Local copy unavailable ({local}).")]
    NoCatalog { refresh: String, local: String },
    #[error("Cannot open the development profile: {0}")]
    Profile(#[from] std::io::Error),
    #[error(transparent)]
    Storage(#[from] basalt_storage::Error),
    #[error(transparent)]
    Tasks(#[from] basalt_tasks::Error),
    #[error("Expected 0 < minimum <= maximum in MiB, got {0} and {1}")]
    Memory(u32, u32),
    #[error("Invalid {0} settings: {1}")]
    Settings(&'static str, serde_json::Error),
    #[error("Unknown log level. Choose error, warn, info, debug or trace.")]
    Level,
    #[error("Cannot initialize logging: {0}")]
    Logging(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Game,
    Server,
}

impl Target {
    fn section(self) -> &'static str {
        match self {
            Self::Game => "game_memory",
            Self::Server => "server_memory",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Memory {
    pub min_mb: u32,
    pub max_mb: u32,
}

impl Memory {
    pub fn validate(self) -> Result<Self, Error> {
        if self.min_mb == 0 || self.min_mb > self.max_mb {
            return Err(Error::Memory(self.min_mb, self.max_mb));
        }
        Ok(self)
    }

    pub fn resolve(self, min: Option<u32>, max: Option<u32>) -> Result<Self, Error> {
        Self {
            min_mb: min.unwrap_or(self.min_mb),
            max_mb: max.unwrap_or(self.max_mb),
        }
        .validate()
    }
}

impl Default for Memory {
    fn default() -> Self {
        Self {
            min_mb: 1024,
            max_mb: 4096,
        }
    }
}

pub fn parse_level(input: &str) -> Result<Level, Error> {
    let s = input.trim();
    if s.eq_ignore_ascii_case("warning") {
        return Ok(Level::WARN);
    }
    s.parse().map_err(|_| Error::Level)
}

pub struct Session {
    endpoints: Endpoints,
    network: Rc<tokio::sync::OnceCell<basalt_network::Network>>,
    logging: logging::Logs,
    tasks: Tasks,
    storage: Rc<Storage>,
    game: Memory,
    server: Memory,
    level: Level,
    invalid: Vec<&'static str>,
}

fn read<T>(
    storage: &Storage,
    invalid: &mut Vec<&'static str>,
    key: &'static str,
    default: T,
    decode: impl FnOnce(&str) -> Option<T>,
) -> Result<T, Error> {
    let Some(value) = storage.preference(key)? else {
        return Ok(default);
    };
    Ok(decode(&value).unwrap_or_else(|| {
        invalid.push(key);
        default
    }))
}

impl Session {
    pub fn open() -> Result<Self, Error> {
        Self::from_profile(Profile::open()?)
    }

    fn from_profile(profile: Profile) -> Result<Self, Error> {
        let storage = Rc::new(Storage::open(profile)?);
        let mut invalid = Vec::new();
        let mut load_memory = |target: Target| {
            read(
                &storage,
                &mut invalid,
                target.section(),
                Memory::default(),
                |value| serde_json::from_str::<Memory>(value).ok()?.validate().ok(),
            )
        };
        let game = load_memory(Target::Game)?;
        let server = load_memory(Target::Server)?;
        let level = read(&storage, &mut invalid, "log_level", Level::INFO, |value| {
            parse_level(&serde_json::from_str::<String>(value).ok()?).ok()
        })?;
        let endpoints = read(
            &storage,
            &mut invalid,
            "endpoints",
            Endpoints::default(),
            |value| {
                let urls = serde_json::from_str::<Endpoints>(value).ok()?;
                urls.validate().ok()?;
                Some(urls)
            },
        )?;
        let mut tasks = Tasks::load(storage.clone())?;
        let logging = logging::Logs::start(storage.root(), level)?;
        instances::recover(storage.root(), &mut tasks);
        for section in &invalid {
            tracing::warn!(
                section,
                "Invalid settings. Using defaults until this section is saved"
            );
        }
        tracing::info!(
            interrupted = tasks.interrupted().len(),
            "Opened development profile"
        );
        Ok(Self {
            endpoints,
            network: Rc::default(),
            logging,
            tasks,
            storage,
            game,
            server,
            level,
            invalid,
        })
    }

    pub fn invalid_sections(&self) -> &[&'static str] {
        &self.invalid
    }

    pub fn root(&self) -> &Path {
        self.storage.root()
    }
    pub fn tasks(&self) -> &Tasks {
        &self.tasks
    }
    pub fn recent_logs(&self, limit: usize) -> Vec<Record> {
        self.logging.records(limit)
    }

    pub fn clear_recent_logs(&self) {
        self.logging.clear();
    }

    pub fn log_level(&self) -> Level {
        self.level
    }
    pub fn log_overridden(&self) -> bool {
        self.logging.overridden
    }
    pub fn memory(&self, target: Target) -> Memory {
        match target {
            Target::Game => self.game,
            Target::Server => self.server,
        }
    }

    fn persist(&mut self, key: &'static str, value: impl Serialize) -> Result<(), Error> {
        let json = serde_json::to_string(&value).map_err(|e| Error::Settings(key, e))?;
        self.storage.save_preference(key, &json)?;
        self.invalid.retain(|name| *name != key);
        Ok(())
    }

    pub fn endpoints(&self) -> &Endpoints {
        &self.endpoints
    }

    pub fn save_endpoints(&mut self, urls: Endpoints) -> Result<(), Error> {
        urls.validate()?;
        self.persist("endpoints", &urls)?;
        self.endpoints = urls;
        Ok(())
    }

    pub fn save_memory(&mut self, target: Target, memory: Memory) -> Result<(), Error> {
        let memory = memory.validate()?;
        if target == Target::Game {
            for item in self.instances()? {
                memory.resolve(item.min_memory_mb, item.max_memory_mb)?;
            }
        }
        self.persist(target.section(), memory)?;
        match target {
            Target::Game => self.game = memory,
            Target::Server => self.server = memory,
        }
        tracing::info!(section = target.section(), "Saved memory settings");
        Ok(())
    }

    pub fn save_log_level(&mut self, level: Level) -> Result<(), Error> {
        self.persist("log_level", level.as_str().to_ascii_lowercase())?;
        self.logging.set_level(level);
        self.level = level;
        tracing::info!(%level,"Saved log level");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overrides_inherit_each_limit_before_validation() {
        let limits = Memory::default();
        assert_eq!(
            limits.resolve(Some(512), None).unwrap(),
            Memory {
                min_mb: 512,
                max_mb: 4096
            }
        );
        assert_eq!(limits.resolve(None, Some(8192)).unwrap().min_mb, 1024);
        assert!(limits.resolve(None, Some(512)).is_err());
        assert!(limits.resolve(Some(0), None).is_err());
        assert!(limits.resolve(Some(2048), Some(2048)).is_ok());
    }

    #[test]
    fn a_damaged_section_is_reported_without_replacing_other_values() {
        let dir = tempfile::tempdir().unwrap();
        let profile = || Profile::for_test(dir.path()).unwrap();
        let db = Storage::open(profile()).unwrap();
        db.save_preference("game_memory", r#"{"unexpected":1}"#)
            .unwrap();
        db.save_preference("log_level", r#""debug""#).unwrap();
        drop(db);
        let mut app = Session::from_profile(profile()).unwrap();
        assert_eq!(app.invalid_sections(), ["game_memory"]);
        assert_eq!(app.memory(Target::Game), Memory::default());
        assert_eq!(app.log_level(), Level::DEBUG);
        app.save_memory(Target::Server, Memory::default()).unwrap();
        drop(app);
        let db = Storage::open(profile()).unwrap();
        assert_eq!(
            db.preference("log_level").unwrap().as_deref(),
            Some(r#""debug""#)
        );
        assert_eq!(
            db.preference("game_memory").unwrap().as_deref(),
            Some(r#"{"unexpected":1}"#)
        );
        drop(db);
        let mut app = Session::from_profile(profile()).unwrap();
        assert_eq!(app.invalid_sections(), ["game_memory"]);
        app.save_memory(Target::Game, Memory::default()).unwrap();
        assert!(app.invalid_sections().is_empty());
    }

    #[test]
    fn failed_writes_preserve_the_live_and_saved_sections() {
        let dir = tempfile::tempdir().unwrap();
        let open = || Session::from_profile(Profile::for_test(dir.path()).unwrap()).unwrap();
        let mut app = open();
        let game = Memory {
            min_mb: 256,
            max_mb: 2048,
        };
        app.save_memory(Target::Game, game).unwrap();
        app.save_log_level(Level::DEBUG).unwrap();
        let db = rusqlite::Connection::open(app.root().join("native.sqlite3")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER reject_update BEFORE UPDATE ON preferences
                         BEGIN SELECT RAISE(ABORT, 'simulated write failure'); END;",
        )
        .unwrap();
        assert!(app.save_memory(Target::Game, Memory::default()).is_err());
        assert!(app.save_log_level(Level::WARN).is_err());
        assert_eq!(app.memory(Target::Game), game);
        assert_eq!(app.log_level(), Level::DEBUG);
        app.save_memory(Target::Server, game).unwrap();
        drop(db);
        drop(app);
        let reopened = open();
        assert_eq!(reopened.memory(Target::Server), game);
        assert_eq!(reopened.memory(Target::Game), game);
        assert_eq!(reopened.log_level(), Level::DEBUG);
    }

    #[test]
    fn live_log_filter_changes_without_resetting_sequence_numbers() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = Session::from_profile(Profile::for_test(dir.path()).unwrap()).unwrap();
        if app.log_overridden() {
            return;
        }
        app.save_log_level(Level::ERROR).unwrap();
        app.clear_recent_logs();
        tracing::warn!("filtered out");
        tracing::error!(job = 17, "visible");
        let records = app.recent_logs(8);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].fields["job"], "17");
        app.clear_recent_logs();
        assert!(app.recent_logs(1).is_empty());
        app.save_log_level(Level::DEBUG).unwrap();
        tracing::debug!("new message");
        let latest = app.recent_logs(1);
        assert_eq!(latest[0].message, "new message");
        assert!(latest[0].seq > records[0].seq);
    }

    #[test]
    fn levels_are_case_insensitive_and_reject_typos() {
        assert_eq!(parse_level(" Warning ").unwrap(), Level::WARN);
        assert_eq!(parse_level("tRaCe").unwrap(), Level::TRACE);
        assert!(parse_level("verbose").is_err());
    }
}
