//! Persistence for the native development profile. Only the profile owner may open it.

use basalt_platform::Profile;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use std::path::Path;

const APPLICATION_ID: i64 = 0x4241534c;
const VERSION: i64 = 1;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Cannot access the development database: {0}")]
    Sql(#[from] rusqlite::Error),
    #[error("Unrecognized database. Expected a native Basalt development database.")]
    Foreign,
    #[error("Unsupported database schema {0}. Expected version {VERSION}.")]
    Schema(i64),
}

pub struct Storage {
    db: Connection,
    profile: Profile,
}

fn connect(path: &Path) -> Result<Connection, Error> {
    let mut db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    let tx = db.transaction()?;
    let id: i64 = tx.query_row("PRAGMA application_id", [], |r| r.get(0))?;
    let version: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    match (id, version) {
        (APPLICATION_ID, VERSION) => {}
        (APPLICATION_ID, other) => return Err(Error::Schema(other)),
        (0, 0)
            if !tx.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema)", [], |r| {
                r.get::<_, bool>(0)
            })? =>
        {
            tx.execute_batch(include_str!("schema.sql"))?;
            tx.pragma_update(None, "application_id", APPLICATION_ID)?;
            tx.pragma_update(None, "user_version", VERSION)?;
        }
        _ => return Err(Error::Foreign),
    }
    tx.commit()?;
    Ok(db)
}

#[derive(Debug)]
pub struct Pending {
    pub id: i64,
    pub resource: String,
    pub kind: String,
    pub committing: bool,
}

impl Storage {
    pub fn open(profile: Profile) -> Result<Self, Error> {
        Ok(Self {
            db: connect(&profile.root().join("native.sqlite3"))?,
            profile,
        })
    }

    pub fn root(&self) -> &Path {
        self.profile.root()
    }

    pub fn preference(&self, section: &str) -> Result<Option<String>, Error> {
        Ok(self
            .db
            .query_row(
                "SELECT value FROM preferences WHERE section=?1",
                [section],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// Each section is one atomic replacement, independent of other drafts.
    pub fn save_preference(&self, section: &str, value: &str) -> Result<(), Error> {
        self.db.execute(
            "INSERT INTO preferences(section,value) VALUES(?1,?2)
            ON CONFLICT(section) DO UPDATE SET value=excluded.value",
            [section, value],
        )?;
        Ok(())
    }

    /// Reserving and journaling a resource must succeed together.
    pub fn reserve(&self, resource: &str, kind: &str) -> Result<Option<i64>, Error> {
        Ok(self
            .db
            .query_row(
                "INSERT INTO operations(resource,kind) VALUES(?1,?2)
            ON CONFLICT(resource) DO NOTHING RETURNING id",
                [resource, kind],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn pending(&self) -> Result<Vec<Pending>, Error> {
        let mut stmt = self
            .db
            .prepare("SELECT id,resource,kind,committing FROM operations ORDER BY id")?;
        let rows = stmt.query_map([], |r| {
            Ok(Pending {
                id: r.get(0)?,
                resource: r.get(1)?,
                kind: r.get(2)?,
                committing: r.get(3)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn mark_committing(&self, id: i64) -> Result<(), Error> {
        self.db
            .execute(
                "UPDATE operations SET committing=1 WHERE id=?1 AND committing=0",
                [id],
            )
            .and_then(expect_one)?;
        Ok(())
    }

    pub fn complete(&self, id: i64) -> Result<(), Error> {
        self.db
            .execute("DELETE FROM operations WHERE id=?1", params![id])
            .and_then(expect_one)?;
        Ok(())
    }
}

fn expect_one(rows: usize) -> rusqlite::Result<()> {
    if rows == 1 {
        Ok(())
    } else {
        Err(rusqlite::Error::QueryReturnedNoRows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_foreign_and_future_schemas_without_replacing_them() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("existing");
        Connection::open(&file)
            .unwrap()
            .execute_batch("CREATE TABLE original(value TEXT)")
            .unwrap();
        assert!(matches!(connect(&file), Err(Error::Foreign)));
        let file = dir.path().join("newer");
        connect(&file)
            .unwrap()
            .pragma_update(None, "user_version", 99)
            .unwrap();
        assert!(matches!(connect(&file), Err(Error::Schema(99))));
        assert!(matches!(connect(&file), Err(Error::Schema(99))));
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_redirected_database() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("other");
        std::fs::write(&file, []).unwrap();
        let link = dir.path().join("native.sqlite3");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(connect(&link).is_err());
        assert_eq!(file.metadata().unwrap().len(), 0);
    }
}
