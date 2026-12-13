use crate::{Error, Level};
use std::{
    collections::{BTreeMap, VecDeque},
    fmt::Debug,
    path::Path,
    sync::{Arc, RwLock},
    time::SystemTime,
};
use tracing::{
    Event, Subscriber,
    field::{Field, Visit},
};
use tracing_appender::{
    non_blocking::WorkerGuard,
    rolling::{RollingFileAppender, Rotation},
};
use tracing_subscriber::{EnvFilter, filter::dynamic_filter_fn, prelude::*};
use tracing_subscriber::{Layer, layer::Context};

#[derive(Clone, Debug)]
pub struct Record {
    pub seq: u64,
    pub timestamp: SystemTime,
    pub level: Level,
    pub target: String,
    pub message: String,
    pub fields: BTreeMap<String, String>,
}

impl Visit for Record {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        self.record_str(field, &format!("{value:?}"));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = value.to_owned();
        } else {
            self.fields.insert(field.name().into(), value.into());
        }
    }
}

#[derive(Default)]
struct History {
    last: u64,
    records: VecDeque<Record>,
}

#[derive(Clone, Default)]
struct Recent(Arc<RwLock<History>>);

impl<S: Subscriber> Layer<S> for Recent {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let meta = event.metadata();
        let mut record = Record {
            seq: 0,
            timestamp: SystemTime::now(),
            level: *meta.level(),
            target: meta.target().into(),
            message: String::new(),
            fields: BTreeMap::new(),
        };
        event.record(&mut record);
        let mut history = self.0.write().unwrap_or_else(|e| e.into_inner());
        history.last += 1;
        record.seq = history.last;
        history.records.push_back(record);
        if history.records.len() > 5000 {
            history.records.pop_front();
        }
    }
}

pub struct Logs {
    recent: Recent,
    pub overridden: bool,
    level: Arc<RwLock<Level>>,
    _subscriber: tracing::subscriber::DefaultGuard,
    _writer: WorkerGuard,
}

impl Logs {
    pub fn start(root: &Path, level: Level) -> Result<Self, Error> {
        let directory = root.join("logs");
        basalt_platform::check_local_path(&directory)?;
        std::fs::create_dir_all(&directory)?;
        for entry in std::fs::read_dir(&directory)? {
            let entry = entry?;
            if entry.file_name().to_string_lossy().starts_with("basalt.") {
                basalt_platform::check_local_path(&entry.path())?;
            }
        }
        let file = RollingFileAppender::builder()
            .rotation(Rotation::DAILY)
            .filename_prefix("basalt")
            .filename_suffix("log")
            .max_log_files(7)
            .build(directory)
            .map_err(|e| Error::Logging(e.to_string()))?;
        let (writer, guard) = tracing_appender::non_blocking(file);
        let level = Arc::new(RwLock::new(level));
        let current = level.clone();
        let env = EnvFilter::try_from_env("BASALT_LOG").ok();
        let overridden = env.is_some();
        let filter = dynamic_filter_fn(move |meta, _| {
            if overridden {
                return true;
            }
            let limit = *current.read().unwrap_or_else(|e| e.into_inner());
            let cap = if meta.target().starts_with("basalt") {
                limit
            } else {
                limit.min(Level::WARN)
            };
            *meta.level() <= cap
        });
        let recent = Recent::default();
        let subscriber = tracing_subscriber::registry()
            .with(
                tracing_subscriber::fmt::layer()
                    .with_ansi(false)
                    .with_writer(writer)
                    .and_then(recent.clone())
                    .with_filter(filter),
            )
            .with(env);
        let subscriber = tracing::subscriber::set_default(subscriber);
        Ok(Self {
            recent,
            overridden,
            level,
            _subscriber: subscriber,
            _writer: guard,
        })
    }

    pub fn records(&self, limit: usize) -> Vec<Record> {
        let history = self.recent.0.read().unwrap_or_else(|e| e.into_inner());
        let start = history.records.len().saturating_sub(limit);
        history.records.range(start..).cloned().collect()
    }

    pub fn clear(&self) {
        self.recent
            .0
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .records
            .clear();
    }

    pub fn set_level(&self, level: Level) {
        *self.level.write().unwrap_or_else(|e| e.into_inner()) = level;
    }
}

#[cfg(all(test, unix))]
#[test]
fn redirected_daily_log_is_rejected_before_any_append() {
    let temp = tempfile::tempdir().unwrap();
    let logs = temp.path().join("logs");
    std::fs::create_dir(&logs).unwrap();
    let target = temp.path().join("external");
    std::os::unix::fs::symlink(&target, logs.join("basalt.2026-01-01.log")).unwrap();
    assert!(Logs::start(temp.path(), Level::INFO).is_err());
    assert!(!target.exists());
}
