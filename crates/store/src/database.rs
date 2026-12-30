//! The SQLite database of a store, with the schema of Nix.

use std::collections::BTreeSet;
use std::path::Path;
use std::time::{Duration, SystemTime};

use rusqlite::{Connection, OpenFlags, OptionalExtension as _, TransactionBehavior, named_params};

use crate::{ContentAddress, Encoding, Error, PathInfo, Result, StorePath};

/// How the paths that [`Database::related`] returns relate to the given one.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Relation {
    /// The path refers to them.
    Reference,
    /// They refer to the path.
    Referrer,
    /// The path is recorded as built from the derivation, which has it as an output.
    Deriver,
    /// They are valid outputs of the path, a derivation.
    Output,
}

impl Relation {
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
        }
    }
}

#[derive(Debug)]
pub(crate) struct Database {
    connection: Connection,
}

impl Database {
    /// Opens the database at `path`, which is created if it is written and does not exist.
    pub(crate) fn open(path: &Path, is_read_only: bool) -> Result<Self> {
        let flags = if is_read_only {
            OpenFlags::SQLITE_OPEN_READ_ONLY
        } else {
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE
        };
        let mut connection =
            Connection::open_with_flags(path, flags | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        connection.busy_timeout(Duration::from_hours(1))?;
        connection.set_prepared_statement_cache_capacity(32);
        if !is_read_only {
            connection.pragma_update(None, "journal_mode", "wal")?;
            connection.pragma_update(None, "synchronous", "normal")?;
            connection.pragma_update(None, "foreign_keys", true)?;
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if !transaction.table_exists(None, "ValidPaths")? {
                transaction.execute_batch(include_str!("schema.sql"))?;
            }
            transaction.commit()?;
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
            signatures: signatures
                .unwrap_or_default()
                .split_ascii_whitespace()
                .map(str::parse)
                .collect::<Result<_>>()?,
            content_address: non_empty(address)
                .map(|address| address.parse::<ContentAddress>())
                .transpose()?,
            is_built_here: is_built_here.unwrap_or_default(),
        }))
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

    /// Makes a path that no other valid path refers to invalid.
    pub(crate) fn invalidate(&self, path: &StorePath) -> Result<()> {
        self.connection
            .prepare_cached("DELETE FROM ValidPaths WHERE path = ?1")?
            .execute([path.to_string()])?;
        Ok(())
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
