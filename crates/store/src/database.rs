//! The SQLite database of a store, with the schema of Nix.

use std::collections::BTreeSet;
use std::path::Path;
use std::time::{Duration, SystemTime};

use rusqlite::{
    Connection, FileControl, OpenFlags, OptionalExtension as _, TransactionBehavior, named_params,
};

use crate::{ContentAddress, Encoding, Error, PathInfo, Result, Signature, StorePath};

/// How valid paths relate to a given one; see [`Manage::related`](crate::Manage::related).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Relation {
    /// The path refers to them.
    Reference,
    /// They refer to the path.
    Referrer,
    /// The path is recorded as built from the derivation, which has it as an output.
    Deriver,
    /// They are valid outputs of the path, a derivation.
    Output,
    /// They are the outputs of which the path is the [`Deriver`](Self::Deriver).
    Built,
    /// They are the valid derivations of which the path is an [`Output`](Self::Output).
    Derivation,
}

impl Relation {
    /// The relation that the given path has to the related ones.
    #[must_use]
    pub const fn inverse(self) -> Self {
        match self {
            Self::Reference => Self::Referrer,
            Self::Referrer => Self::Reference,
            Self::Deriver => Self::Built,
            Self::Built => Self::Deriver,
            Self::Output => Self::Derivation,
            Self::Derivation => Self::Output,
        }
    }

    const fn query(self) -> &'static str {
        match self {
            Self::Reference => {
                "SELECT b.path FROM ValidPaths a
                 JOIN Refs ON referrer = a.id JOIN ValidPaths b ON reference = b.id
                 WHERE a.path = ?1"
            }
            Self::Referrer => {
                "SELECT b.path FROM ValidPaths a
                 JOIN Refs ON reference = a.id JOIN ValidPaths b ON referrer = b.id
                 WHERE a.path = ?1"
            }
            Self::Deriver => {
                "SELECT b.path FROM ValidPaths a
                 JOIN ValidPaths b ON b.path = a.deriver
                 JOIN DerivationOutputs o ON o.drv = b.id AND o.path = a.path
                 WHERE a.path = ?1"
            }
            Self::Output => {
                "SELECT b.path FROM ValidPaths a
                 JOIN DerivationOutputs o ON o.drv = a.id
                 JOIN ValidPaths b ON b.path = o.path
                 WHERE a.path = ?1"
            }
            Self::Built => {
                "SELECT b.path FROM ValidPaths a
                 JOIN DerivationOutputs o ON o.drv = a.id
                 JOIN ValidPaths b ON b.path = o.path AND b.deriver = a.path
                 WHERE a.path = ?1"
            }
            Self::Derivation => {
                "SELECT b.path FROM DerivationOutputs o
                 JOIN ValidPaths b ON b.id = o.drv
                 WHERE o.path = ?1"
            }
        }
    }
}

#[derive(Debug)]
pub(crate) struct Database {
    connection: Connection,
}

impl Database {
    /// Creates a database without paths at `path`, unless it exists. Nothing else has it open.
    pub(crate) fn create(path: &Path) -> Result<()> {
        let mut connection = Connection::open(path)?;
        connection.pragma_update(None, "journal_mode", "wal")?;
        let transaction = connection.transaction()?;
        if !transaction.table_exists(None, "ValidPaths")? {
            transaction.execute_batch(include_str!("schema.sql"))?;
        }
        Ok(transaction.commit()?)
    }

    /// Opens the database at `path`.
    pub(crate) fn open(path: &Path, is_read_only: bool) -> Result<Self> {
        let access = if is_read_only {
            OpenFlags::SQLITE_OPEN_READ_ONLY
        } else {
            OpenFlags::SQLITE_OPEN_READ_WRITE
        };
        let connection =
            Connection::open_with_flags(path, access | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        connection.busy_timeout(Duration::from_hours(1))?;
        connection.set_prepared_statement_cache_capacity(32);
        connection.pragma_update(None, "synchronous", "normal")?;
        connection.pragma_update(None, "foreign_keys", true)?;
        if !is_read_only {
            // The files of the log stay when the last connection is closed, as in Nix. One who cannot create them can only
            // read the database with them. The limit has the log emptied then.
            connection.file_control(None::<&str>, FileControl::PersistWal(&mut 1))?;
            connection.pragma_update(None, "journal_size_limit", 1_i64 << 40)?;
        }
        Ok(Self { connection })
    }

    pub(crate) fn is_valid(&self, path: &StorePath) -> Result<bool> {
        let mut query =
            self.connection.prepare_cached("SELECT 1 FROM ValidPaths WHERE path = ?1")?;
        Ok(query.exists([path.to_string()])?)
    }

    pub(crate) fn info(&self, path: &StorePath) -> Result<Option<PathInfo>> {
        let mut query = self.connection.prepare_cached(
            "SELECT hash, narSize, deriver, sigs, ca, ultimate FROM ValidPaths WHERE path = ?1",
        )?;
        let row = query
            .query_row([path.to_string()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<u64>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<bool>>(5)?,
                ))
            })
            .optional()?;
        let Some((hash, size, deriver, signatures, address, is_built_here)) = row else {
            return Ok(None);
        };
        Ok(Some(PathInfo {
            path: path.clone(),
            nar_hash: hash.parse()?,
            nar_size: size.unwrap_or_default(),
            references: self.related(path, Relation::Reference)?.into_iter().collect(),
            deriver: non_empty(deriver).map(|deriver| deriver.parse()).transpose()?,
            // Nix stores others too, with a key whose name has a space for example. They prove nothing.
            signatures: signatures
                .unwrap_or_default()
                .split_ascii_whitespace()
                .filter_map(|signature| signature.parse().ok())
                .collect(),
            content_address: non_empty(address)
                .map(|address| address.parse::<ContentAddress>())
                .transpose()?,
            is_built_here: is_built_here.unwrap_or_default(),
        }))
    }

    /// The time at which `path` became valid, in seconds since 1970.
    pub(crate) fn time(&self, path: &StorePath) -> Result<Option<i64>> {
        let mut query = self
            .connection
            .prepare_cached("SELECT registrationTime FROM ValidPaths WHERE path = ?1")?;
        Ok(query.query_row([path.to_string()], |row| row.get(0)).optional()?)
    }

    pub(crate) fn related(&self, path: &StorePath, relation: Relation) -> Result<Vec<StorePath>> {
        let mut query = self.connection.prepare_cached(relation.query())?;
        let mut rows = query.query([path.to_string()])?;
        paths(&mut rows)
    }

    /// The valid path with the given hash part.
    pub(crate) fn find(&self, hash_part: &str) -> Result<Option<StorePath>> {
        let mut query = self
            .connection
            .prepare_cached("SELECT path FROM ValidPaths WHERE path >= ?1 ORDER BY path LIMIT 1")?;
        let mut rows = query.query([format!("{}/{hash_part}", crate::STORE_DIR)])?;
        let path = paths(&mut rows)?.pop();
        Ok(path.filter(|path| path.hash_part() == hash_part))
    }

    pub(crate) fn valid_paths(&self) -> Result<BTreeSet<StorePath>> {
        let mut query = self.connection.prepare_cached("SELECT path FROM ValidPaths")?;
        let mut rows = query.query([])?;
        Ok(paths(&mut rows)?.into_iter().collect())
    }

    /// Makes a path valid, unless it is, and records the paths of its outputs.
    pub(crate) fn register(
        &mut self,
        info: &PathInfo,
        outputs: &[(String, StorePath)],
    ) -> Result<()> {
        let transaction =
            self.connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let signatures: Vec<_> = info.signatures.iter().map(ToString::to_string).collect();
        let hash = &info.nar_hash;
        let time = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default();
        let inserted = transaction.execute(
            "INSERT INTO ValidPaths
             (path, hash, registrationTime, deriver, narSize, ultimate, sigs, ca)
             VALUES (:path, :hash, :time, :deriver, :size, :ultimate, :signatures, :address)
             ON CONFLICT (path) DO NOTHING",
            named_params! {
                ":path": info.path.to_string(),
                ":hash": format!("{}:{}", hash.algorithm(), hash.encode(Encoding::Base16)),
                ":time": time.as_secs(),
                ":deriver": info.deriver.as_ref().map(ToString::to_string),
                ":size": info.nar_size,
                ":ultimate": info.is_built_here.then_some(1),
                ":signatures": (!signatures.is_empty()).then(|| signatures.join(" ")),
                ":address": info.content_address.map(|address| address.to_string()),
            },
        )?;
        if inserted == 0 {
            return Ok(());
        }
        let id = transaction.last_insert_rowid();
        for reference in &info.references {
            let inserted = transaction
                .prepare_cached("INSERT INTO Refs SELECT ?1, id FROM ValidPaths WHERE path = ?2")?
                .execute((id, reference.to_string()))?;
            if inserted == 0 {
                return Err(Error::NotValid(reference.clone()));
            }
        }
        for (output, path) in outputs {
            transaction
                .prepare_cached("INSERT INTO DerivationOutputs VALUES (?1, ?2, ?3)")?
                .execute((id, output, path.to_string()))?;
        }
        transaction.commit()?;
        Ok(())
    }

    /// Adds `signatures` to those of a valid path.
    pub(crate) fn sign(&mut self, path: &StorePath, signatures: &[Signature]) -> Result<()> {
        let transaction =
            self.connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let known: Option<Option<String>> = transaction
            .query_row("SELECT sigs FROM ValidPaths WHERE path = ?1", [path.to_string()], |row| {
                row.get(0)
            })
            .optional()?;
        let known = known.ok_or_else(|| Error::NotValid(path.clone()))?.unwrap_or_default();
        let mut all: BTreeSet<_> = known.split_ascii_whitespace().map(str::to_owned).collect();
        all.extend(signatures.iter().map(ToString::to_string));
        let all = all.into_iter().collect::<Vec<_>>().join(" ");
        transaction
            .execute("UPDATE ValidPaths SET sigs = ?2 WHERE path = ?1", [path.to_string(), all])?;
        Ok(transaction.commit()?)
    }

    /// Makes a path invalid, unless another valid path refers to it. Returns whether it is invalid now.
    pub(crate) fn invalidate(&self, path: &StorePath) -> Result<bool> {
        let mut statement = self.connection.prepare_cached(
            "DELETE FROM ValidPaths WHERE path = ?1 AND NOT EXISTS
             (SELECT 1 FROM Refs WHERE reference = ValidPaths.id AND referrer != ValidPaths.id)",
        )?;
        Ok(statement.execute([path.to_string()])? > 0)
    }
}

fn non_empty(text: Option<String>) -> Option<String> {
    text.filter(|text| !text.is_empty())
}

fn paths(rows: &mut rusqlite::Rows<'_>) -> Result<Vec<StorePath>> {
    let mut paths = Vec::new();
    while let Some(row) = rows.next()? {
        paths.push(row.get_ref(0)?.as_str().map_err(rusqlite::Error::from)?.parse()?);
    }
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use crate::{LocalStore, Store as _};

    #[test]
    fn signatures_that_are_none_are_left_out() {
        let directory = tempfile::tempdir().unwrap();
        let store = LocalStore::open(directory.path()).unwrap();
        let path = store.add_text("a", b"", [].into()).unwrap();
        let valid = format!("key:{}==", "A".repeat(86));
        let signatures = format!("a b:{} short:AAAA {valid}", "A".repeat(86));
        let database = store.database();
        database.connection.execute("UPDATE ValidPaths SET sigs = ?1", [signatures]).unwrap();
        drop(database);
        let info = store.info(&path).unwrap().unwrap();
        assert_eq!(info.signatures.iter().map(ToString::to_string).collect::<Vec<_>>(), [valid]);
    }
}
