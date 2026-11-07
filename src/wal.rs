//! The write-ahead log: the reason a crash does not lose committed data.
//!
//! Every mutation is appended here and `fsync`ed **before** it is applied to
//! in-memory state. After a crash the log is replayed to rebuild that state.
//!
//! Record layout (all integers little-endian):
//!
//! ```text
//! ┌──────────┬──────────┬─────────────────┐
//! │ len: u32 │ crc: u32 │ payload: len B  │
//! └──────────┴──────────┴─────────────────┘
//! ```
//!
//! The CRC covers the payload. Replay stops at the first record that is
//! incomplete or fails its checksum — that is a *torn write* from a crash
//! mid-append, and everything after it is untrustworthy by definition.
//! An I/O error makes this handle fail closed: partial writes and failed syncs
//! have indeterminate outcomes, so recovery must run before another mutation.

use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};

use crate::crc::crc32;

const HEADER_LEN: usize = 8; // len (4) + crc (4)

/// An append-only, checksummed log file.
pub struct Wal {
    file: File,
    path: PathBuf,
    failed: bool,
    #[cfg(test)]
    fail_append_after: Option<usize>,
    #[cfg(test)]
    fail_sync: bool,
}

impl Wal {
    /// Open (or create) the log at `path` for appending.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .append(true)
            .open(&path)?;
        // A durable inode is not enough if a crash can lose its directory
        // entry. Sync the file and every ancestor because create_dir_all may
        // have created more than one directory. Reopening also makes any
        // complete records from a previously failed flush durable.
        file.sync_all()?;
        sync_ancestors(&path)?;
        Ok(Self {
            file,
            path,
            failed: false,
            #[cfg(test)]
            fail_append_after: None,
            #[cfg(test)]
            fail_sync: false,
        })
    }

    /// Append one record and flush it to the operating system.
    ///
    /// Note this does not `fsync` — call [`Wal::sync`] when the caller needs
    /// the durability guarantee. Separating the two lets a batch of writes
    /// share a single (expensive) flush.
    pub fn append(&mut self, payload: &[u8]) -> io::Result<()> {
        self.ensure_healthy()?;
        let len = u32::try_from(payload.len()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "wal: record exceeds 4 GiB")
        })?;

        // One buffer, one write call: a single write is far less likely to be
        // torn than three, though the checksum is what actually makes recovery
        // correct if it happens anyway.
        let mut record = Vec::with_capacity(HEADER_LEN + payload.len());
        record.extend_from_slice(&len.to_le_bytes());
        record.extend_from_slice(&crc32(payload).to_le_bytes());
        record.extend_from_slice(payload);

        #[cfg(test)]
        if let Some(after) = self.fail_append_after.take() {
            let result = self
                .file
                .write_all(&record[..after.min(record.len())])
                .and_then(|_| {
                    Err(io::Error::new(
                        io::ErrorKind::Other,
                        "wal: injected append failure",
                    ))
                });
            return self.observe(result);
        }
        let result = self.file.write_all(&record);
        self.observe(result)
    }

    /// Force everything written so far to durable storage.
    pub fn sync(&mut self) -> io::Result<()> {
        self.ensure_healthy()?;
        #[cfg(test)]
        if std::mem::take(&mut self.fail_sync) {
            return self.observe(Err(io::Error::new(
                io::ErrorKind::Other,
                "wal: injected sync failure",
            )));
        }
        let result = self.file.sync_all();
        self.observe(result)
    }

    /// Remove every byte from the log after a durable checkpoint.
    pub fn reset(&mut self) -> io::Result<()> {
        self.ensure_healthy()?;
        // Windows grants append handles FILE_APPEND_DATA rather than the
        // FILE_WRITE_DATA right required by SetEndOfFile, so truncate through
        // a short-lived ordinary write handle.
        let result = (|| {
            let file = OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(&self.path)?;
            file.sync_all()
        })();
        self.observe(result)
    }

    pub(crate) fn ensure_healthy(&self) -> io::Result<()> {
        if self.failed {
            Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "wal: previous I/O failed; close and recover before continuing",
            ))
        } else {
            Ok(())
        }
    }

    fn observe<T>(&mut self, result: io::Result<T>) -> io::Result<T> {
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    #[cfg(test)]
    pub(crate) fn inject_append_failure(&mut self, after_bytes: usize) {
        self.fail_append_after = Some(after_bytes);
    }

    #[cfg(test)]
    pub(crate) fn inject_sync_failure(&mut self) {
        self.fail_sync = true;
    }

    /// Discard a torn or corrupt tail before accepting new records.
    ///
    /// Without this repair, appending after a bad record would place valid
    /// data behind a prefix replay must always stop at.
    pub fn truncate_path(path: impl AsRef<Path>, valid_bytes: u64) -> io::Result<()> {
        let file = OpenOptions::new().write(true).open(path)?;
        file.set_len(valid_bytes)?;
        file.sync_all()
    }

    /// Bytes currently in the log file.
    pub fn size(&self) -> io::Result<u64> {
        Ok(self.file.metadata()?.len())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Replay every intact record, in order.
    ///
    /// Returns the payloads up to (not including) the first torn or corrupt
    /// record. A missing file replays as an empty log — a fresh database.
    pub fn replay(path: impl AsRef<Path>) -> io::Result<ReplayResult> {
        let file = match File::open(path.as_ref()) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(ReplayResult::default())
            }
            Err(error) => return Err(error),
        };

        let file_len = file.metadata()?.len();
        let mut reader = BufReader::new(file);
        let mut records = Vec::new();
        let mut truncated = false;
        let mut valid_bytes: u64 = 0;

        loop {
            let mut header = [0u8; HEADER_LEN];
            match read_exact_or_eof(&mut reader, &mut header)? {
                ReadOutcome::Eof => break,
                // A partial header is itself a torn write.
                ReadOutcome::Partial => {
                    truncated = true;
                    break;
                }
                ReadOutcome::Full => {}
            }

            let len = u32::from_le_bytes(header[0..4].try_into().unwrap()) as usize;
            let expected_crc = u32::from_le_bytes(header[4..8].try_into().unwrap());

            let remaining = file_len.saturating_sub(valid_bytes + HEADER_LEN as u64);
            if len as u64 > remaining {
                truncated = true;
                break;
            }
            let mut payload = vec![0u8; len];
            match read_exact_or_eof(&mut reader, &mut payload)? {
                ReadOutcome::Full => {}
                // The length field promised more bytes than the file holds.
                _ => {
                    truncated = true;
                    break;
                }
            }

            if crc32(&payload) != expected_crc {
                truncated = true;
                break;
            }

            valid_bytes += (HEADER_LEN + len) as u64;
            records.push(payload);
        }

        Ok(ReplayResult {
            records,
            truncated,
            valid_bytes,
        })
    }
}

#[cfg(unix)]
fn sync_ancestors(path: &Path) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut directory = parent.canonicalize()?;
    loop {
        File::open(&directory)?.sync_all()?;
        if !directory.pop() {
            break;
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn sync_ancestors(_path: &Path) -> io::Result<()> {
    // std does not expose portable directory fsync on these platforms.
    Ok(())
}

/// What a replay found.
#[derive(Default, Debug)]
pub struct ReplayResult {
    /// Payloads of every intact record, in write order.
    pub records: Vec<Vec<u8>>,
    /// True when replay stopped early because of a torn or corrupt record.
    pub truncated: bool,
    /// Byte length of the valid prefix — where a repair would truncate to.
    pub valid_bytes: u64,
}

enum ReadOutcome {
    Full,
    Partial,
    Eof,
}

/// Read exactly `buf.len()` bytes, distinguishing a clean EOF from a short read.
fn read_exact_or_eof(reader: &mut impl Read, buf: &mut [u8]) -> io::Result<ReadOutcome> {
    if buf.is_empty() {
        return Ok(ReadOutcome::Full);
    }
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(match filled {
        0 => ReadOutcome::Eof,
        n if n == buf.len() => ReadOutcome::Full,
        _ => ReadOutcome::Partial,
    })
}

#[cfg(test)]
mod tests {
    use super::Wal;
    use std::fs;
    use std::io;

    #[test]
    fn partial_append_stops_writes_until_recovery_repairs_the_tail() {
        let path = std::env::temp_dir().join(format!("nutdb-wal-partial-{}", std::process::id()));
        let _ = fs::remove_file(&path);
        let mut wal = Wal::open(&path).unwrap();
        wal.append(b"acknowledged").unwrap();
        wal.sync().unwrap();
        wal.inject_append_failure(3);
        assert!(wal.append(b"uncertain").is_err());
        let failed_bytes = fs::read(&path).unwrap();
        assert_eq!(
            wal.append(b"must-not-ack").unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
        assert!(wal.sync().is_err());
        assert!(wal.reset().is_err());
        assert_eq!(fs::read(&path).unwrap(), failed_bytes);
        drop(wal);

        let replay = Wal::replay(&path).unwrap();
        assert!(replay.truncated);
        assert_eq!(replay.records, [b"acknowledged".to_vec()]);
        Wal::truncate_path(&path, replay.valid_bytes).unwrap();
        let mut wal = Wal::open(&path).unwrap();
        wal.append(b"after-recovery").unwrap();
        wal.sync().unwrap();
        drop(wal);
        assert_eq!(
            Wal::replay(&path).unwrap().records,
            [b"acknowledged".to_vec(), b"after-recovery".to_vec()]
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn failed_sync_has_indeterminate_outcome_and_cannot_be_retried_in_place() {
        let path = std::env::temp_dir().join(format!("nutdb-wal-sync-{}", std::process::id()));
        let _ = fs::remove_file(&path);
        let mut wal = Wal::open(&path).unwrap();
        wal.append(b"possibly-durable").unwrap();
        wal.inject_sync_failure();
        assert!(wal.sync().is_err());
        let bytes = fs::read(&path).unwrap();
        assert!(wal.sync().is_err());
        assert!(wal.append(b"later").is_err());
        assert!(wal.reset().is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
        drop(wal);
        // The failed flush is not evidence that the bytes disappeared.
        assert_eq!(
            Wal::replay(&path).unwrap().records,
            [b"possibly-durable".to_vec()]
        );
        fs::remove_file(path).unwrap();
    }
}
