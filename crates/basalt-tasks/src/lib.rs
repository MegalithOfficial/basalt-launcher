//! The application owns the registry. Workers receive cancellation tokens and
//! report progress to that owner, keeping storage access off worker threads.

use basalt_storage::{Pending, Storage};
use std::{
    collections::{BTreeMap, VecDeque},
    rc::Rc,
};
use tokio_util::sync::CancellationToken;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Storage(#[from] basalt_storage::Error),
    #[error("Another operation owns this resource or needs recovery")]
    Busy,
    #[error("Invalid task transition")]
    InvalidState,
    #[error("Task progress must increase and stay within the total")]
    Progress,
    #[error("Recovery failed: {0}")]
    Recovery(#[from] std::io::Error),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Phase {
    Running,
    Cancelling,
    Committing,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Succeeded,
    Cancelled,
    Failed(String),
}

pub struct Finished {
    pub id: i64,
    pub resource: String,
    pub kind: String,
    pub outcome: Outcome,
}

pub struct Task {
    resource: String,
    kind: String,
    id: i64,
    phase: Phase,
    completed: u64,
    total: u64,
    cancellation: CancellationToken,
}

impl Task {
    pub fn resource(&self) -> &str {
        &self.resource
    }

    pub fn kind(&self) -> &str {
        &self.kind
    }

    pub fn id(&self) -> i64 {
        self.id
    }
    pub fn phase(&self) -> Phase {
        self.phase
    }
    pub fn progress(&self) -> (u64, u64) {
        (self.completed, self.total)
    }
    pub fn cancellation(&self) -> CancellationToken {
        self.cancellation.child_token()
    }
}

pub struct Tasks {
    storage: Rc<Storage>,
    interrupted: Vec<Pending>,
    active: BTreeMap<i64, Task>,
    finished: VecDeque<Finished>,
}

impl Tasks {
    pub fn load(storage: Rc<Storage>) -> Result<Self, Error> {
        Ok(Self {
            interrupted: storage.pending()?,
            storage,
            active: BTreeMap::new(),
            finished: VecDeque::new(),
        })
    }

    pub fn finished(&self) -> impl Iterator<Item = &Finished> {
        self.finished.iter()
    }

    pub fn clear_finished(&mut self) {
        self.finished.clear();
    }

    pub fn interrupted(&self) -> &[Pending] {
        &self.interrupted
    }

    /// Cleanup must be idempotent. A crash after cleanup can replay it.
    pub fn recover(
        &mut self,
        id: i64,
        repair: impl FnOnce(&Pending) -> std::io::Result<()>,
    ) -> Result<(), Error> {
        let index = self
            .interrupted
            .iter()
            .position(|op| op.id == id)
            .ok_or(Error::InvalidState)?;
        repair(&self.interrupted[index])?;
        self.storage.complete(id)?;
        self.interrupted.remove(index);
        Ok(())
    }

    pub fn start(&mut self, resource: &str, kind: &str, total: u64) -> Result<&Task, Error> {
        let id = self.storage.reserve(resource, kind)?.ok_or(Error::Busy)?;
        Ok(self.activate(id, resource, kind, total))
    }

    /// Resume only after the caller has reconciled any previous commit.
    pub fn resume(&mut self, id: i64, total: u64) -> Result<&Task, Error> {
        let index = self
            .interrupted
            .iter()
            .position(|op| op.id == id)
            .ok_or(Error::InvalidState)?;
        self.storage.resume_operation(id)?;
        let pending = self.interrupted.remove(index);
        Ok(self.activate(id, &pending.resource, &pending.kind, total))
    }

    fn activate(&mut self, id: i64, resource: &str, kind: &str, total: u64) -> &Task {
        self.active.entry(id).or_insert_with(|| Task {
            id,
            resource: resource.into(),
            kind: kind.into(),
            phase: Phase::Running,
            completed: 0,
            total,
            cancellation: CancellationToken::new(),
        })
    }

    /// Dropping a worker future leaves the durable reservation for reconciliation.
    pub fn interrupt(&mut self, id: i64) -> Result<(), Error> {
        self.defer(id, Outcome::Failed("Interrupted".into()))
    }

    pub fn active(&self) -> impl Iterator<Item = &Task> {
        self.active.values()
    }

    fn running(&mut self, id: i64) -> Result<&mut Task, Error> {
        self.active
            .get_mut(&id)
            .filter(|t| t.phase == Phase::Running)
            .ok_or(Error::InvalidState)
    }

    pub fn progress(&mut self, id: i64, completed: u64) -> Result<(), Error> {
        let task = self.running(id)?;
        if completed < task.completed || (task.total > 0 && completed > task.total) {
            return Err(Error::Progress);
        }
        task.completed = completed;
        Ok(())
    }

    pub fn cancel(&mut self, id: i64) -> Result<(), Error> {
        let task = self.running(id)?;
        task.phase = Phase::Cancelling;
        task.cancellation.cancel();
        Ok(())
    }

    pub fn begin_commit(&mut self, id: i64) -> Result<(), Error> {
        let storage = self.storage.clone();
        let task = self.running(id)?;
        if task.total != 0 && task.completed != task.total {
            return Err(Error::Progress);
        }
        storage.mark_committing(id)?;
        task.phase = Phase::Committing;
        Ok(())
    }

    pub fn committed(&mut self, id: i64) -> Result<(), Error> {
        if !self
            .active
            .get(&id)
            .is_some_and(|t| t.phase == Phase::Committing)
        {
            return Err(Error::InvalidState);
        }
        self.release(id, Outcome::Succeeded)
    }

    /// Keep the reservation until the worker has stopped and cleanup succeeds.
    pub fn rollback(
        &mut self,
        id: i64,
        cleanup: impl FnOnce() -> std::io::Result<()>,
    ) -> Result<(), Error> {
        if !self
            .active
            .get(&id)
            .is_some_and(|t| t.phase == Phase::Cancelling)
        {
            return Err(Error::InvalidState);
        }
        cleanup()?;
        self.release(id, Outcome::Cancelled)
    }

    /// Call after the worker exits. Failed cleanup or a partial commit needs
    /// explicit repair before this resource can be used again.
    pub fn failed(
        &mut self,
        id: i64,
        message: String,
        cleanup: impl FnOnce() -> std::io::Result<()>,
    ) -> Result<(), Error> {
        let task = self.active.get(&id).ok_or(Error::InvalidState)?;
        let committing = task.phase == Phase::Committing;
        let outcome = Outcome::Failed(message);
        if committing {
            self.defer(id, outcome)?;
            return Ok(());
        }
        if let Err(error) = cleanup() {
            self.defer(id, outcome)?;
            return Err(error.into());
        }
        self.release(id, outcome)
    }

    fn defer(&mut self, id: i64, outcome: Outcome) -> Result<(), Error> {
        let task = self.active.remove(&id).ok_or(Error::InvalidState)?;
        self.interrupted.push(Pending {
            id,
            resource: task.resource.clone(),
            kind: task.kind.clone(),
            committing: task.phase == Phase::Committing,
        });
        self.remember(task, outcome);
        Ok(())
    }

    fn release(&mut self, id: i64, outcome: Outcome) -> Result<(), Error> {
        if let Err(error) = self.storage.complete(id) {
            self.defer(id, Outcome::Failed(error.to_string()))?;
            return Err(error.into());
        }
        let task = self.active.remove(&id).ok_or(Error::InvalidState)?;
        self.remember(task, outcome);
        Ok(())
    }

    fn remember(&mut self, task: Task, outcome: Outcome) {
        self.finished.push_back(Finished {
            id: task.id,
            resource: task.resource,
            kind: task.kind,
            outcome,
        });
        if self.finished.len() > 50 {
            self.finished.pop_front();
        }
    }
}

impl Drop for Tasks {
    fn drop(&mut self) {
        for task in self.active.values() {
            if task.phase == Phase::Running {
                task.cancellation.cancel();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use basalt_platform::Profile;

    fn open(dir: &tempfile::TempDir) -> Tasks {
        let db = Storage::open(Profile::for_test(dir.path()).unwrap()).unwrap();
        Tasks::load(Rc::new(db)).unwrap()
    }

    #[test]
    fn cancellation_holds_the_resource_until_cleanup_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let mut tasks = open(&dir);
        let task = tasks.start("instance:a", "import", 2).unwrap();
        let id = task.id();
        let token = task.cancellation();
        tasks.progress(id, 1).unwrap();
        assert!(tasks.progress(id, 0).is_err());
        assert!(tasks.progress(id, 3).is_err());
        assert!(tasks.begin_commit(id).is_err());
        tasks.cancel(id).unwrap();
        assert!(token.is_cancelled());
        assert!(tasks.begin_commit(id).is_err());
        assert!(
            tasks
                .rollback(id, || Err(std::io::Error::other("busy")))
                .is_err()
        );
        assert!(matches!(
            tasks.start("instance:a", "launch", 0),
            Err(Error::Busy)
        ));
        tasks.start("instance:b", "launch", 0).unwrap();
        tasks.rollback(id, || Ok(())).unwrap();
        let next = tasks.start("instance:a", "repair", 1).unwrap().id();
        tasks.progress(next, 1).unwrap();
        tasks.begin_commit(next).unwrap();
        assert!(tasks.cancel(next).is_err());
        tasks.committed(next).unwrap();
        assert!(tasks.committed(next).is_err());
    }

    #[test]
    fn partial_commit_is_never_cleaned_up_as_a_failed_download() {
        let dir = tempfile::tempdir().unwrap();
        let mut tasks = open(&dir);
        let id = tasks.start("a", "install", 0).unwrap().id();
        tasks.begin_commit(id).unwrap();
        tasks
            .failed(id, "rename failed".into(), || {
                panic!("must reconcile committed files")
            })
            .unwrap();
        assert!(tasks.interrupted()[0].committing);
        assert!(matches!(tasks.start("a", "install", 0), Err(Error::Busy)));
        assert_eq!(
            tasks.finished().next().unwrap().outcome,
            Outcome::Failed("rename failed".into())
        );
        tasks.clear_finished();
        assert_eq!(tasks.interrupted().len(), 1);
        tasks.recover(id, |_| Ok(())).unwrap();
        assert!(tasks.start("a", "install", 0).is_ok());
    }

    #[test]
    fn shutdown_signals_workers_without_erasing_their_journal() {
        let dir = tempfile::tempdir().unwrap();
        let mut tasks = open(&dir);
        let token = tasks.start("a", "import", 0).unwrap().cancellation();
        drop(tasks);
        assert!(token.is_cancelled());
        assert_eq!(open(&dir).interrupted().len(), 1);
    }

    #[test]
    fn task_history_is_bounded_and_independent_of_active_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let mut tasks = open(&dir);
        tasks.start("b", "install", 0).unwrap();
        for _ in 0..52 {
            let id = tasks.start("a", "install", 0).unwrap().id();
            tasks.failed(id, "no space".into(), || Ok(())).unwrap();
        }
        assert_eq!(tasks.finished().count(), 50);
        tasks.clear_finished();
        assert_eq!(tasks.active().count(), 1);
    }

    #[test]
    fn abrupt_exit_keeps_commit_intent_and_releases_the_profile_lock() {
        const BASE: &str = "BASALT_TEST_CRASH_PROFILE";
        if let Some(base) = std::env::var_os(BASE) {
            let profile = Profile::for_test(std::path::Path::new(&base)).unwrap();
            let mut tasks = Tasks::load(Rc::new(Storage::open(profile).unwrap())).unwrap();
            let task = tasks.start("instance:example", "upgrade", 0).unwrap().id();
            tasks.begin_commit(task).unwrap();
            // Simulate process termination without running destructors.
            std::process::exit(86);
        }

        let dir = tempfile::tempdir().unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::abrupt_exit_keeps_commit_intent_and_releases_the_profile_lock",
            ])
            .env(BASE, dir.path())
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(86));
        let mut tasks = open(&dir);
        let [pending] = tasks.interrupted() else {
            panic!("expected one incomplete upgrade")
        };
        assert!(pending.committing);
        let id = pending.id;
        assert!(matches!(
            tasks.start("instance:example", "launch", 0),
            Err(Error::Busy)
        ));
        tasks
            .recover(id, |op| {
                assert_eq!(op.kind, "upgrade");
                Ok(())
            })
            .unwrap();
        drop(tasks);
        assert!(open(&dir).interrupted().is_empty());
    }

    #[test]
    fn interrupted_operations_are_recovered_individually() {
        let dir = tempfile::tempdir().unwrap();
        let mut tasks = open(&dir);
        let a = tasks.start("a", "install", 0).unwrap().id();
        let b = tasks.start("b", "install", 0).unwrap().id();
        tasks.begin_commit(b).unwrap();
        drop(tasks);
        let mut tasks = open(&dir);
        assert!(tasks.interrupted()[1].committing);
        assert!(
            tasks
                .recover(b, |_| Err(std::io::Error::other("unavailable")))
                .is_err()
        );
        tasks.recover(a, |_| Ok(())).unwrap();
        drop(tasks);
        let mut tasks = open(&dir);
        assert_eq!(tasks.interrupted().len(), 1);
        assert!(matches!(tasks.start("b", "repair", 0), Err(Error::Busy)));
        tasks
            .recover(b, |op| {
                assert_eq!(op.resource, "b");
                Ok(())
            })
            .unwrap();
        assert!(tasks.interrupted().is_empty());
    }
}
