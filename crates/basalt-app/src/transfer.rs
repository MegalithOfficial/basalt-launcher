use crate::Error;

pub(super) struct Transfer<'a> {
    pub tasks: &'a mut basalt_tasks::Tasks,
    pub id: i64,
}

impl Drop for Transfer<'_> {
    fn drop(&mut self) {
        if self.tasks.active().any(|task| task.id() == self.id) {
            let _ = self.tasks.interrupt(self.id);
        }
    }
}

impl Transfer<'_> {
    pub fn finish<T>(self, outcome: Result<T, Error>) -> Result<T, Error> {
        let task_id = self.id;
        match outcome {
            Ok(value) => {
                self.tasks.committed(task_id)?;
                Ok(value)
            }
            Err(Error::Cancelled) => {
                self.tasks.cancel(task_id)?;
                self.tasks.rollback(task_id, || Ok(()))?;
                Err(Error::Cancelled)
            }
            Err(error) => {
                self.tasks.failed(task_id, error.to_string(), || Ok(()))?;
                Err(error)
            }
        }
    }
}

/// Background writes can outlive a dropped future. Keep the exclusive lock on
/// the same file handle until the blocking pool releases its last reference.
pub(super) async fn open_partial(path: &std::path::Path) -> std::io::Result<tokio::fs::File> {
    let file = tokio::fs::File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .await?
        .into_std()
        .await;
    file.try_lock()?;
    Ok(tokio::fs::File::from_std(file))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn pending_writer_excludes_an_immediate_retry_without_truncating() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending.part");
        std::fs::write(&path, b"prefix").unwrap();
        let writer = open_partial(&path).await.unwrap();
        assert_eq!(
            open_partial(&path).await.unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        drop(writer);
        let retry = open_partial(&path).await.unwrap();
        assert_eq!(retry.metadata().await.unwrap().len(), 6);
    }
}
