//! Snapshot-isolated transactions with durable commit records.
//!
//! Write transaction ids identify attempts and are persisted at `begin`, so a
//! crash cannot cause reuse. Read snapshots only register an in-memory id.
//! Commit timestamps define visibility and are assigned
//! only while holding the store lock. Keeping these two counters separate is
//! essential: transaction 1 may commit after transaction 2, and snapshots must
//! follow commit order rather than allocation order.
//!
//! WAL records are checksummed by [`crate::wal::Wal`]. Their payload layout is:
//!
//! ```text
//! Begin:  [0x10][txn:u64][snapshot:u64]
//! Set:    [0x11][txn:u64][klen:u32][key][vlen:u32][value]
//! Delete: [0x12][txn:u64][klen:u32][key]
//! Commit: [0x13][txn:u64][commit_ts:u64]
//! Abort:  [0x14][txn:u64]
//! Forget: [0x15][txn:u64][klen:u32][key]
//! ```
//!
//! Writes precede the commit record. Recovery buffers them and applies the
//! batch only if it later sees an intact commit record.
//! Savepoint rollback appends compensating Set/Delete records for previous
//! private versions and Forget records for keys absent from the earlier
//! overlay. Forget removes a pending write without producing a tombstone.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::io;
use std::ops::Bound::{Included, Unbounded};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::gc::GcReport;
use crate::version::Version;
use crate::wal::{ReplayResult, Wal};

const TAG_BEGIN: u8 = 0x10;
const TAG_SET: u8 = 0x11;
const TAG_DELETE: u8 = 0x12;
const TAG_COMMIT: u8 = 0x13;
const TAG_ABORT: u8 = 0x14;
const TAG_FORGET: u8 = 0x15;

#[derive(Clone)]
pub struct MvccStore {
    inner: Arc<Mutex<Inner>>,
}

struct Inner {
    wal: Wal,
    versions: BTreeMap<String, Vec<Version>>,
    active: BTreeMap<u64, u64>,
    next_txn: u64,
    commit_ts: u64,
}

pub struct Transaction {
    store: MvccStore,
    id: u64,
    snapshot: u64,
    writes: BTreeMap<String, Option<String>>,
    savepoints: Vec<Savepoint>,
    undo: Vec<UndoWrite>,
    finished: bool,
}

pub(crate) struct SnapshotLookup<'a> {
    versions: &'a BTreeMap<String, Vec<Version>>,
    writes: &'a BTreeMap<String, Option<String>>,
    snapshot: u64,
}

impl SnapshotLookup<'_> {
    pub(crate) fn get(&self, key: &str) -> Option<&str> {
        match self.writes.get(key) {
            Some(value) => value.as_deref(),
            None => visible_value(self.versions, key, self.snapshot),
        }
    }
}

struct Savepoint {
    name: String,
    undo_start: usize,
}

struct UndoWrite {
    key: String,
    // None means the key was absent from the private overlay. Some(None)
    // means the overlay contained a tombstone.
    previous: Option<Option<String>>,
}

#[derive(Debug)]
pub enum TxnError {
    Io(io::Error),
    Conflict { key: String },
    Finished,
}

impl fmt::Display for TxnError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "{error}"),
            Self::Conflict { key } => write!(formatter, "write conflict on key '{key}'"),
            Self::Finished => write!(formatter, "transaction is already finished"),
        }
    }
}

impl std::error::Error for TxnError {}

impl From<io::Error> for TxnError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl MvccStore {
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref();
        let ReplayResult {
            records,
            truncated,
            valid_bytes,
        } = Wal::replay(path)?;

        let mut versions = BTreeMap::new();
        let mut pending: HashMap<u64, BTreeMap<String, Option<String>>> = HashMap::new();
        let mut begun = HashMap::new();
        let mut max_txn = 0;
        let mut commit_ts = 0;

        for payload in records {
            match TxnRecord::decode(&payload)? {
                TxnRecord::Begin { txn, snapshot } => {
                    max_txn = max_txn.max(txn);
                    begun.insert(txn, snapshot);
                    pending.entry(txn).or_default();
                }
                TxnRecord::Set { txn, key, value } => {
                    ensure_begun(&begun, txn)?;
                    pending.entry(txn).or_default().insert(key, Some(value));
                }
                TxnRecord::Delete { txn, key } => {
                    ensure_begun(&begun, txn)?;
                    pending.entry(txn).or_default().insert(key, None);
                }
                TxnRecord::Forget { txn, key } => {
                    ensure_begun(&begun, txn)?;
                    if pending
                        .get_mut(&txn)
                        .and_then(|writes| writes.remove(&key))
                        .is_none()
                    {
                        return Err(invalid("mvcc: forget requires a pending write"));
                    }
                }
                TxnRecord::Commit {
                    txn,
                    commit_ts: timestamp,
                } => {
                    ensure_begun(&begun, txn)?;
                    if timestamp <= commit_ts {
                        return Err(invalid("mvcc: commit timestamps are not increasing"));
                    }
                    let writes = pending.remove(&txn).unwrap_or_default();
                    apply_versions(&mut versions, writes, timestamp);
                    commit_ts = timestamp;
                    begun.remove(&txn);
                }
                TxnRecord::Abort { txn } => {
                    pending.remove(&txn);
                    begun.remove(&txn);
                }
            }
        }

        if truncated {
            Wal::truncate_path(path, valid_bytes)?;
        }
        Ok(Self {
            inner: Arc::new(Mutex::new(Inner {
                wal: Wal::open(path)?,
                versions,
                active: BTreeMap::new(),
                next_txn: max_txn
                    .checked_add(1)
                    .ok_or_else(|| invalid("mvcc: transaction id exhausted"))?,
                commit_ts,
            })),
        })
    }

    pub fn begin(&self) -> Result<Transaction, TxnError> {
        self.begin_transaction(true)
    }

    /// Hold a snapshot for a read-only operation without touching the WAL.
    pub(crate) fn with_snapshot<R>(
        &self,
        read: impl FnOnce(&Transaction) -> R,
    ) -> Result<R, TxnError> {
        let txn = self.begin_transaction(false)?;
        Ok(read(&txn))
    }

    fn begin_transaction(&self, durable: bool) -> Result<Transaction, TxnError> {
        let mut inner = self.lock()?;
        let id = inner.next_txn;
        inner.next_txn = inner
            .next_txn
            .checked_add(1)
            .ok_or_else(|| invalid("mvcc: transaction id exhausted"))?;
        let snapshot = inner.commit_ts;
        if durable {
            inner
                .wal
                .append(&TxnRecord::Begin { txn: id, snapshot }.encode()?)?;
            inner.wal.sync()?;
        }
        inner.active.insert(id, snapshot);
        drop(inner);
        Ok(Transaction {
            store: self.clone(),
            id,
            snapshot,
            writes: BTreeMap::new(),
            savepoints: Vec::new(),
            undo: Vec::new(),
            finished: false,
        })
    }

    pub fn get_at(&self, key: &str, snapshot: u64) -> io::Result<Option<String>> {
        let inner = self.lock().map_err(txn_to_io)?;
        Ok(visible_value(&inner.versions, key, snapshot).map(str::to_owned))
    }

    pub fn current_timestamp(&self) -> io::Result<u64> {
        Ok(self.lock().map_err(txn_to_io)?.commit_ts)
    }

    pub fn version_count(&self, key: &str) -> io::Result<usize> {
        Ok(self
            .lock()
            .map_err(txn_to_io)?
            .versions
            .get(key)
            .map(Vec::len)
            .unwrap_or(0))
    }

    pub fn gc(&self) -> io::Result<GcReport> {
        let mut inner = self.lock().map_err(txn_to_io)?;
        let watermark = inner
            .active
            .values()
            .copied()
            .min()
            .unwrap_or(inner.commit_ts.saturating_add(1));
        let mut reclaimed = 0;
        inner.versions.retain(|_, chain| {
            let before = chain.len();
            chain.retain(|version| {
                !version
                    .deleted_at
                    .map(|deleted| deleted < watermark)
                    .unwrap_or(false)
            });
            reclaimed += before - chain.len();
            !chain.is_empty()
        });
        Ok(GcReport {
            watermark,
            versions_reclaimed: reclaimed,
        })
    }

    fn lock(&self) -> Result<MutexGuard<'_, Inner>, TxnError> {
        let inner = self.inner.lock().map_err(|_| {
            TxnError::Io(io::Error::new(io::ErrorKind::Other, "mvcc: lock poisoned"))
        })?;
        inner.wal.ensure_healthy()?;
        Ok(inner)
    }
}

impl Transaction {
    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn snapshot(&self) -> u64 {
        self.snapshot
    }

    pub fn get(&self, key: &str) -> Result<Option<String>, TxnError> {
        self.ensure_open()?;
        if let Some(value) = self.writes.get(key) {
            return Ok(value.clone());
        }
        self.store.get_at(key, self.snapshot).map_err(TxnError::Io)
    }

    pub fn scan_prefix(&self, prefix: &str) -> Result<Vec<(String, String)>, TxnError> {
        let mut rows = Vec::new();
        self.visit_prefix(prefix, |key, value| {
            rows.push((key.to_owned(), value.to_owned()));
            Ok(())
        })?;
        Ok(rows)
    }

    /// Visit visible rows in key order. The visitor runs under the store lock
    /// and must not call back into the store.
    pub(crate) fn visit_prefix(
        &self,
        prefix: &str,
        mut visit: impl FnMut(&str, &str) -> io::Result<()>,
    ) -> Result<(), TxnError> {
        self.visit_prefix_with_lookup(prefix, |key, value, _| visit(key, value))
    }

    /// Visit rows with a lookup into the same locked snapshot and overlay.
    pub(crate) fn visit_prefix_with_lookup(
        &self,
        prefix: &str,
        visit: impl FnMut(&str, &str, &SnapshotLookup<'_>) -> io::Result<()>,
    ) -> Result<(), TxnError> {
        self.visit_prefix_page(prefix, 0, usize::MAX, visit)
    }

    /// Window the merged visible stream, never the underlying version chains.
    /// The visitor runs under the same lock as a full prefix scan.
    pub(crate) fn visit_prefix_page(
        &self,
        prefix: &str,
        mut skip: usize,
        mut remaining: usize,
        mut visit: impl FnMut(&str, &str, &SnapshotLookup<'_>) -> io::Result<()>,
    ) -> Result<(), TxnError> {
        self.ensure_open()?;
        if remaining == 0 {
            return Ok(());
        }
        let inner = self.store.lock()?;
        let lookup = SnapshotLookup {
            versions: &inner.versions,
            writes: &self.writes,
            snapshot: self.snapshot,
        };
        let bounds = (Included(prefix), Unbounded);
        let committed = inner
            .versions
            .range::<str, _>(bounds)
            .take_while(|(key, _)| key.starts_with(prefix));
        let mut writes = self
            .writes
            .range::<str, _>(bounds)
            .take_while(|(key, _)| key.starts_with(prefix))
            .peekable();

        let mut page_complete = |key: &str, value: &str| -> io::Result<bool> {
            if skip > 0 {
                skip -= 1;
                return Ok(false);
            }
            visit(key, value, &lookup)?;
            remaining -= 1;
            Ok(remaining == 0)
        };

        // A private write, including a tombstone, replaces the snapshot value.
        for (key, chain) in committed {
            while let Some((write_key, value)) = writes.next_if(|(write_key, _)| *write_key < key) {
                if let Some(value) = value {
                    if page_complete(write_key, value)? {
                        return Ok(());
                    }
                }
            }
            let value = match writes.next_if(|(write_key, _)| *write_key == key) {
                Some((_, value)) => value.as_ref(),
                None => chain
                    .iter()
                    .rev()
                    .find(|version| version.visible_at(self.snapshot))
                    .map(|version| &version.value),
            };
            if let Some(value) = value {
                if page_complete(key, value)? {
                    return Ok(());
                }
            }
        }
        for (key, value) in writes {
            if let Some(value) = value {
                if page_complete(key, value)? {
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    pub fn set(
        &mut self,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Result<(), TxnError> {
        self.ensure_open()?;
        let key = key.into();
        let value = value.into();
        let mut inner = self.store.lock()?;
        inner.wal.append(
            &TxnRecord::Set {
                txn: self.id,
                key: key.clone(),
                value: value.clone(),
            }
            .encode()?,
        )?;
        drop(inner);
        self.record_write(key, Some(value));
        Ok(())
    }

    pub fn delete(&mut self, key: impl Into<String>) -> Result<(), TxnError> {
        self.ensure_open()?;
        let key = key.into();
        let mut inner = self.store.lock()?;
        inner.wal.append(
            &TxnRecord::Delete {
                txn: self.id,
                key: key.clone(),
            }
            .encode()?,
        )?;
        drop(inner);
        self.record_write(key, None);
        Ok(())
    }

    /// Mark the current private write overlay for a partial rollback.
    pub fn savepoint(&mut self, name: impl Into<String>) -> Result<(), TxnError> {
        self.ensure_open()?;
        let name = name.into();
        if name.is_empty() {
            return Err(
                io::Error::new(io::ErrorKind::InvalidInput, "mvcc: empty savepoint name").into(),
            );
        }
        self.savepoints.push(Savepoint {
            name,
            undo_start: self.undo.len(),
        });
        Ok(())
    }

    /// Restore a savepoint and discard its younger markers. Keep the target.
    pub fn rollback_to(&mut self, name: &str) -> Result<(), TxnError> {
        let index = self.savepoint_index(name)?;
        let undo_start = self.savepoints[index].undo_start;
        let mut restored = BTreeMap::new();
        for entry in &self.undo[undo_start..] {
            // The first write after the marker captured the value to restore.
            restored
                .entry(entry.key.as_str())
                .or_insert(&entry.previous);
        }
        restored.retain(|key, previous| self.writes.get(*key) != previous.as_ref());

        let mut inner = self.store.lock()?;
        for (&key, &previous) in &restored {
            let record = match previous {
                Some(Some(value)) => TxnRecord::Set {
                    txn: self.id,
                    key: key.to_owned(),
                    value: value.clone(),
                },
                Some(None) => TxnRecord::Delete {
                    txn: self.id,
                    key: key.to_owned(),
                },
                None => TxnRecord::Forget {
                    txn: self.id,
                    key: key.to_owned(),
                },
            };
            inner.wal.append(&record.encode()?)?;
        }
        // A later COMMIT syncs these records together with the other writes.
        // On append failure the WAL is poisoned and commit cannot acknowledge.
        drop(inner);
        for (key, previous) in restored {
            match previous {
                Some(value) => {
                    self.writes.insert(key.to_owned(), value.clone());
                }
                None => {
                    self.writes.remove(key);
                }
            }
        }
        self.undo.truncate(undo_start);
        self.savepoints.truncate(index + 1);
        Ok(())
    }

    /// Remove a savepoint and its younger markers while retaining their writes.
    pub fn release_savepoint(&mut self, name: &str) -> Result<(), TxnError> {
        let index = self.savepoint_index(name)?;
        self.savepoints.truncate(index);
        if self.savepoints.is_empty() {
            self.undo.clear();
        }
        Ok(())
    }

    fn savepoint_index(&self, name: &str) -> Result<usize, TxnError> {
        self.ensure_open()?;
        self.savepoints
            .iter()
            .rposition(|point| point.name == name)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("mvcc: unknown savepoint '{name}'"),
                )
                .into()
            })
    }

    fn record_write(&mut self, key: String, value: Option<String>) {
        if self.savepoints.is_empty() {
            self.writes.insert(key, value);
        } else {
            let previous = self.writes.insert(key.clone(), value);
            self.undo.push(UndoWrite { key, previous });
        }
    }

    pub fn commit(mut self) -> Result<u64, TxnError> {
        self.ensure_open()?;
        let mut inner = self.store.lock()?;
        for key in self.writes.keys() {
            if latest_change(&inner.versions, key) > self.snapshot {
                inner
                    .wal
                    .append(&TxnRecord::Abort { txn: self.id }.encode()?)?;
                inner.wal.sync()?;
                inner.active.remove(&self.id);
                self.finished = true;
                return Err(TxnError::Conflict { key: key.clone() });
            }
        }

        let timestamp = inner
            .commit_ts
            .checked_add(1)
            .ok_or_else(|| invalid("mvcc: commit timestamp exhausted"))?;
        inner.wal.append(
            &TxnRecord::Commit {
                txn: self.id,
                commit_ts: timestamp,
            }
            .encode()?,
        )?;
        inner.wal.sync()?;
        apply_versions(
            &mut inner.versions,
            std::mem::take(&mut self.writes),
            timestamp,
        );
        inner.commit_ts = timestamp;
        inner.active.remove(&self.id);
        self.finished = true;
        Ok(timestamp)
    }

    pub fn abort(mut self) -> Result<(), TxnError> {
        self.ensure_open()?;
        let mut inner = self.store.lock()?;
        inner
            .wal
            .append(&TxnRecord::Abort { txn: self.id }.encode()?)?;
        inner.wal.sync()?;
        inner.active.remove(&self.id);
        self.finished = true;
        Ok(())
    }

    fn ensure_open(&self) -> Result<(), TxnError> {
        if self.finished {
            Err(TxnError::Finished)
        } else {
            Ok(())
        }
    }
}

impl Drop for Transaction {
    fn drop(&mut self) {
        if !self.finished {
            if let Ok(mut inner) = self.store.inner.lock() {
                inner.active.remove(&self.id);
            }
        }
    }
}

fn visible_value<'a>(
    versions: &'a BTreeMap<String, Vec<Version>>,
    key: &str,
    snapshot: u64,
) -> Option<&'a str> {
    versions
        .get(key)?
        .iter()
        .rev()
        .find(|version| version.visible_at(snapshot))
        .map(|version| version.value.as_str())
}

fn latest_change(versions: &BTreeMap<String, Vec<Version>>, key: &str) -> u64 {
    versions
        .get(key)
        .and_then(|chain| chain.last())
        .map(Version::last_modified)
        .unwrap_or(0)
}

fn apply_versions(
    versions: &mut BTreeMap<String, Vec<Version>>,
    writes: BTreeMap<String, Option<String>>,
    timestamp: u64,
) {
    for (key, value) in writes {
        let chain = versions.entry(key).or_default();
        if let Some(current) = chain.last_mut() {
            if current.deleted_at.is_none() {
                current.deleted_at = Some(timestamp);
            }
        }
        if let Some(value) = value {
            chain.push(Version {
                value,
                created_at: timestamp,
                deleted_at: None,
            });
        }
    }
}

fn ensure_begun(begun: &HashMap<u64, u64>, txn: u64) -> io::Result<()> {
    if begun.contains_key(&txn) {
        Ok(())
    } else {
        Err(invalid("mvcc: record references unknown transaction"))
    }
}

#[derive(Debug)]
enum TxnRecord {
    Begin {
        txn: u64,
        snapshot: u64,
    },
    Set {
        txn: u64,
        key: String,
        value: String,
    },
    Delete {
        txn: u64,
        key: String,
    },
    Forget {
        txn: u64,
        key: String,
    },
    Commit {
        txn: u64,
        commit_ts: u64,
    },
    Abort {
        txn: u64,
    },
}

impl TxnRecord {
    fn encode(&self) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        match self {
            Self::Begin { txn, snapshot } => {
                out.push(TAG_BEGIN);
                put_u64(&mut out, *txn);
                put_u64(&mut out, *snapshot);
            }
            Self::Set { txn, key, value } => {
                out.push(TAG_SET);
                put_u64(&mut out, *txn);
                put_string(&mut out, key)?;
                put_string(&mut out, value)?;
            }
            Self::Delete { txn, key } => {
                out.push(TAG_DELETE);
                put_u64(&mut out, *txn);
                put_string(&mut out, key)?;
            }
            Self::Forget { txn, key } => {
                out.push(TAG_FORGET);
                put_u64(&mut out, *txn);
                put_string(&mut out, key)?;
            }
            Self::Commit { txn, commit_ts } => {
                out.push(TAG_COMMIT);
                put_u64(&mut out, *txn);
                put_u64(&mut out, *commit_ts);
            }
            Self::Abort { txn } => {
                out.push(TAG_ABORT);
                put_u64(&mut out, *txn);
            }
        }
        Ok(out)
    }

    fn decode(bytes: &[u8]) -> io::Result<Self> {
        let mut cursor = Cursor { bytes, offset: 0 };
        let tag = cursor.u8()?;
        let txn = cursor.u64()?;
        let record = match tag {
            TAG_BEGIN => Self::Begin {
                txn,
                snapshot: cursor.u64()?,
            },
            TAG_SET => Self::Set {
                txn,
                key: cursor.string()?,
                value: cursor.string()?,
            },
            TAG_DELETE => Self::Delete {
                txn,
                key: cursor.string()?,
            },
            TAG_FORGET => Self::Forget {
                txn,
                key: cursor.string()?,
            },
            TAG_COMMIT => Self::Commit {
                txn,
                commit_ts: cursor.u64()?,
            },
            TAG_ABORT => Self::Abort { txn },
            _ => return Err(invalid("mvcc: unknown record tag")),
        };
        if cursor.offset != bytes.len() {
            return Err(invalid("mvcc: trailing record bytes"));
        }
        Ok(record)
    }
}

struct Cursor<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl Cursor<'_> {
    fn u8(&mut self) -> io::Result<u8> {
        let value = *self
            .bytes
            .get(self.offset)
            .ok_or_else(|| invalid("mvcc: short record"))?;
        self.offset += 1;
        Ok(value)
    }

    fn u64(&mut self) -> io::Result<u64> {
        let end = self
            .offset
            .checked_add(8)
            .filter(|end| *end <= self.bytes.len())
            .ok_or_else(|| invalid("mvcc: short u64"))?;
        let value = u64::from_le_bytes(
            self.bytes[self.offset..end]
                .try_into()
                .expect("fixed slice"),
        );
        self.offset = end;
        Ok(value)
    }

    fn string(&mut self) -> io::Result<String> {
        let end = self
            .offset
            .checked_add(4)
            .filter(|end| *end <= self.bytes.len())
            .ok_or_else(|| invalid("mvcc: short string length"))?;
        let len = u32::from_le_bytes(
            self.bytes[self.offset..end]
                .try_into()
                .expect("fixed slice"),
        ) as usize;
        self.offset = end;
        let end = self
            .offset
            .checked_add(len)
            .filter(|end| *end <= self.bytes.len())
            .ok_or_else(|| invalid("mvcc: string exceeds record"))?;
        let value = std::str::from_utf8(&self.bytes[self.offset..end])
            .map_err(|_| invalid("mvcc: string is not UTF-8"))?
            .to_owned();
        self.offset = end;
        Ok(value)
    }
}

fn put_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_string(out: &mut Vec<u8>, value: &str) -> io::Result<()> {
    let len = u32::try_from(value.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "mvcc: string too large"))?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(value.as_bytes());
    Ok(())
}

fn txn_to_io(error: TxnError) -> io::Error {
    match error {
        TxnError::Io(error) => error,
        other => io::Error::new(io::ErrorKind::Other, other.to_string()),
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::MvccStore;
    use std::fs;

    #[test]
    fn read_snapshot_pins_old_versions_without_journaling() {
        let path =
            std::env::temp_dir().join(format!("nutdb-mvcc-read-snapshot-{}", std::process::id()));
        let _ = fs::remove_file(&path);
        let store = MvccStore::open(&path).unwrap();
        let mut writer = store.begin().unwrap();
        writer.set("key", "old").unwrap();
        writer.commit().unwrap();
        let original = fs::read(&path).unwrap();
        store
            .with_snapshot(|reader| {
                assert_eq!(fs::read(&path).unwrap(), original);
                let mut writer = store.begin().unwrap();
                writer.set("key", "new").unwrap();
                writer.commit().unwrap();
                assert_eq!(store.gc().unwrap().versions_reclaimed, 0);
                assert_eq!(reader.get("key").unwrap().as_deref(), Some("old"));
            })
            .unwrap();
        assert_eq!(store.gc().unwrap().versions_reclaimed, 1);
        assert_eq!(
            store.get_at("key", u64::MAX).unwrap().as_deref(),
            Some("new")
        );
        drop(store);
        let reopened = MvccStore::open(&path).unwrap();
        assert_eq!(
            reopened.get_at("key", u64::MAX).unwrap().as_deref(),
            Some("new")
        );
        drop(reopened);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn failed_rollback_to_poisoned_journal_cannot_commit() {
        let path = std::env::temp_dir().join(format!(
            "nutdb-mvcc-savepoint-failed-append-{}",
            std::process::id()
        ));
        let _ = fs::remove_file(&path);
        let store = MvccStore::open(&path).unwrap();
        let mut txn = store.begin().unwrap();
        txn.set("before", "uncommitted").unwrap();
        txn.savepoint("scope").unwrap();
        txn.set("after", "uncommitted").unwrap();
        store.inner.lock().unwrap().wal.inject_append_failure(5);
        assert!(txn.rollback_to("scope").is_err());
        assert!(txn.commit().is_err());
        drop(store);
        let reopened = MvccStore::open(&path).unwrap();
        assert_eq!(reopened.get_at("before", u64::MAX).unwrap(), None);
        assert_eq!(reopened.get_at("after", u64::MAX).unwrap(), None);
        drop(reopened);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn uncertain_commit_blocks_all_clones_until_recovery() {
        let path =
            std::env::temp_dir().join(format!("nutdb-mvcc-failed-sync-{}", std::process::id()));
        let _ = fs::remove_file(&path);
        let store = MvccStore::open(&path).unwrap();
        let clone = store.clone();
        let mut writer = store.begin().unwrap();
        writer.set("uncertain", "may-survive").unwrap();
        store.inner.lock().unwrap().wal.inject_sync_failure();
        assert!(writer.commit().is_err());
        let bytes = fs::read(&path).unwrap();
        assert!(clone.begin().is_err());
        assert!(clone.with_snapshot(|_| ()).is_err());
        assert!(clone.get_at("uncertain", u64::MAX).is_err());
        assert!(clone.gc().is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
        drop(clone);
        drop(store);

        // Failed sync is indeterminate: this injected failure leaves a complete
        // commit record, which recovery must apply rather than report rollback.
        let reopened = MvccStore::open(&path).unwrap();
        let reader = reopened.begin().unwrap();
        assert_eq!(
            reader.get("uncertain").unwrap().as_deref(),
            Some("may-survive")
        );
        drop(reader);
        drop(reopened);
        fs::remove_file(path).unwrap();
    }
}
