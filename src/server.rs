//! Real TCP key/value nodes used by the cluster fault harness.
//!
//! Consensus safety is implemented and tested in [`crate::raft`]. This server
//! is the integration layer: it discovers reachable peers, deterministically
//! redirects to one leader in each connected component, refuses minority
//! reads and writes, synchronously replicates before acknowledging, and merges
//! durable committed records when a node restarts. It does not run the Raft
//! state machine and does not promise linearizability under arbitrary failures.
//!
//! Each `cluster.wal` Store value holds both states in one atomic WAL record:
//!
//! ```text
//! v2|<committed record or empty>|<pending record or empty>
//! record = version:tombstone:committed:hex(value)
//! ```
//!
//! Staging never replaces the committed slot. COMMIT promotes an exact pending
//! version, or acknowledges an already committed version idempotently. The WAL
//! append and fsync precede either mutation becoming visible. Old unwrapped
//! records remain readable and are wrapped on their next mutation. An old
//! uncommitted record has no recoverable committed predecessor in that record;
//! upgrading cannot reconstruct data already overwritten by older servers.
//! Older binaries cannot read the new envelope: upgrade all nodes together.
//!
//! The space-delimited wire format preserves empty hex fields, including a
//! trailing empty value. DUMP exports committed records only; VERSION returns
//! the highest committed or pending version so new writes avoid reusing an
//! abandoned version.
//!
//! This is a trusted-local demonstration: bind and peer addresses must be
//! loopback. Replication and administration are unauthenticated and must not
//! be exposed to untrusted processes through proxies or port forwarding.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io;
use std::net::{SocketAddr, TcpListener};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crate::raft::transport::{read_frame, write_frame};
use crate::Store;

#[derive(Clone, Debug, PartialEq, Eq)]
struct ReplicaValue {
    version: u64,
    tombstone: bool,
    committed: bool,
    value: String,
}

#[derive(Default)]
struct ReplicaState {
    committed: Option<ReplicaValue>,
    pending: Option<ReplicaValue>,
}

impl ReplicaState {
    fn latest_version(&self) -> u64 {
        self.pending
            .as_ref()
            .or(self.committed.as_ref())
            .map_or(0, |record| record.version)
    }
}

pub struct Server {
    id: u64,
    listener: TcpListener,
    peers: BTreeMap<u64, SocketAddr>,
    blocked: HashSet<u64>,
    store: Store,
}

impl Server {
    pub fn bind(
        id: u64,
        address: SocketAddr,
        peers: BTreeMap<u64, SocketAddr>,
        data_dir: impl AsRef<Path>,
    ) -> io::Result<Self> {
        if !address.ip().is_loopback() || peers.values().any(|peer| !peer.ip().is_loopback()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cluster: unauthenticated demo requires loopback bind and peer addresses",
            ));
        }
        if peers.contains_key(&id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cluster: peer list must not include this node's id",
            ));
        }
        fs::create_dir_all(data_dir.as_ref())?;
        let listener = TcpListener::bind(address)?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            id,
            listener,
            peers,
            blocked: HashSet::new(),
            store: Store::open(data_dir.as_ref().join("cluster.wal"))?,
        })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    pub fn run(mut self, running: Arc<AtomicBool>) -> io::Result<()> {
        while running.load(Ordering::SeqCst) {
            match self.listener.accept() {
                Ok((mut stream, _)) => {
                    // WinSock can inherit the listener's nonblocking mode.
                    // A framed request may arrive in more than one read.
                    stream.set_nonblocking(false)?;
                    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
                    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
                    let response =
                        match read_frame(&mut stream).and_then(|request| self.handle(&request)) {
                            Ok(response) => response,
                            Err(error) => format!("ERROR {error}"),
                        };
                    let _ = write_frame(&mut stream, response.as_bytes());
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    fn handle(&mut self, request: &[u8]) -> io::Result<String> {
        let request =
            std::str::from_utf8(request).map_err(|_| invalid("cluster: request is not UTF-8"))?;
        // Hex fields cannot contain spaces. Splitting literal separators keeps
        // empty keys and values, unlike split_whitespace.
        let parts: Vec<&str> = request.split(' ').collect();
        match parts.as_slice() {
            ["PING"] => Ok(format!("PONG {}", self.id)),
            ["DUMP"] => Ok(format!("DUMP {}", self.dump()?)),
            ["REPL", key, version, tombstone, value] => {
                let key = unhex_string(key)?;
                let value = unhex_string(value)?;
                let version = parse_u64(version)?;
                let tombstone = parse_bool(tombstone)?;
                self.merge(
                    key,
                    ReplicaValue {
                        version,
                        tombstone,
                        committed: false,
                        value,
                    },
                )?;
                Ok("OK".to_owned())
            }
            ["COMMIT", key, version] => {
                let key = unhex_string(key)?;
                let version = parse_u64(version)?;
                self.commit(&key, version)?;
                Ok("OK".to_owned())
            }
            ["VERSION", key] => {
                let key = unhex_string(key)?;
                Ok(format!(
                    "VERSION {}",
                    self.read_state(&key)?.latest_version()
                ))
            }
            ["PUT", key, value] => {
                let key = unhex_string(key)?;
                let value = unhex_string(value)?;
                self.client_write(key, value, false)
            }
            ["DELETE", key] => {
                let key = unhex_string(key)?;
                self.client_write(key, String::new(), true)
            }
            ["GET", key] => {
                let key = unhex_string(key)?;
                self.client_read(&key)
            }
            ["ADMIN_BLOCK", peer] => {
                self.blocked.insert(parse_u64(peer)?);
                Ok("OK".to_owned())
            }
            ["ADMIN_HEAL"] => {
                self.blocked.clear();
                Ok("OK".to_owned())
            }
            _ => Err(invalid("cluster: unknown request")),
        }
    }

    fn client_write(&mut self, key: String, value: String, tombstone: bool) -> io::Result<String> {
        let alive = self.alive_peers();
        let leader = alive
            .iter()
            .copied()
            .chain(std::iter::once(self.id))
            .min()
            .expect("self present");
        if leader != self.id {
            return Ok(format!("REDIRECT {leader}"));
        }
        if !self.has_quorum(alive.len() + 1) {
            return Ok("RETRY no-quorum".to_owned());
        }

        if !self.catch_up(&alive)? {
            return Ok("RETRY no-quorum".to_owned());
        }
        let mut latest = self.read_state(&key)?.latest_version();
        for peer in &alive {
            let request = format!("VERSION {}", hex(key.as_bytes()));
            if let Ok(response) = request_peer_fast(self.peers[peer], &request) {
                if let Some(version) = response.strip_prefix("VERSION ") {
                    latest = latest.max(parse_u64(version)?);
                }
            }
        }
        let version = latest
            .checked_add(1)
            .ok_or_else(|| invalid("cluster: version exhausted"))?;
        let record = ReplicaValue {
            version,
            tombstone,
            committed: false,
            value,
        };
        // Persist our pending slot first. A failed attempt retains both the
        // previous committed value and the version we must not reuse.
        self.merge(key.clone(), record.clone())?;
        let mut staged = Vec::new();
        for peer in &alive {
            let request = format!(
                "REPL {} {} {} {}",
                hex(key.as_bytes()),
                record.version,
                u8::from(record.tombstone),
                hex(record.value.as_bytes())
            );
            if request_peer_fast(self.peers[peer], &request)
                .map(|response| response == "OK")
                .unwrap_or(false)
            {
                staged.push(*peer);
            }
        }
        if !self.has_quorum(staged.len() + 1) {
            return Ok("RETRY indeterminate".to_owned());
        }
        self.commit(&key, version)?;
        let mut acknowledgements = 1;
        for peer in staged {
            let request = format!("COMMIT {} {}", hex(key.as_bytes()), version);
            if request_peer_fast(self.peers[&peer], &request)
                .map(|response| response == "OK")
                .unwrap_or(false)
            {
                acknowledgements += 1;
            }
        }
        if self.has_quorum(acknowledgements) {
            Ok(format!("OK {version}"))
        } else {
            Ok("RETRY indeterminate".to_owned())
        }
    }

    fn client_read(&mut self, key: &str) -> io::Result<String> {
        let alive = self.alive_peers();
        let leader = alive
            .iter()
            .copied()
            .chain(std::iter::once(self.id))
            .min()
            .expect("self present");
        if leader != self.id {
            return Ok(format!("REDIRECT {leader}"));
        }
        if !self.has_quorum(alive.len() + 1) {
            return Ok("RETRY no-quorum".to_owned());
        }
        if !self.catch_up(&alive)? {
            return Ok("RETRY no-quorum".to_owned());
        }
        match self.read_state(key)?.committed {
            Some(record) if !record.tombstone => {
                Ok(format!("VALUE {}", hex(record.value.as_bytes())))
            }
            _ => Ok("NIL".to_owned()),
        }
    }

    fn alive_peers(&self) -> Vec<u64> {
        self.peers
            .iter()
            .filter(|(id, _)| !self.blocked.contains(id))
            .filter_map(|(id, address)| {
                request_peer_fast(*address, "PING")
                    .ok()
                    .filter(|response| response == &format!("PONG {id}"))
                    .map(|_| *id)
            })
            .collect()
    }

    fn has_quorum(&self, votes: usize) -> bool {
        votes > (self.peers.len() + 1) / 2
    }

    fn catch_up(&mut self, peers: &[u64]) -> io::Result<bool> {
        let mut responses = 1;
        for peer in peers {
            let Ok(response) = request_peer_fast(self.peers[peer], "DUMP") else {
                continue;
            };
            let Some(dump) = response.strip_prefix("DUMP ") else {
                continue;
            };
            for (key, record) in decode_dump(dump)? {
                self.merge(key, record)?;
            }
            responses += 1;
        }
        Ok(self.has_quorum(responses))
    }

    fn dump(&self) -> io::Result<String> {
        let mut rows = Vec::new();
        for key in self.store.keys_sorted() {
            let Some(record) = self.read_state(key)?.committed else {
                continue;
            };
            rows.push(format!(
                "{},{},{},{},{}",
                hex(key.as_bytes()),
                record.version,
                u8::from(record.tombstone),
                u8::from(record.committed),
                hex(record.value.as_bytes())
            ));
        }
        Ok(rows.join(";"))
    }

    fn merge(&mut self, key: String, incoming: ReplicaValue) -> io::Result<()> {
        validate_record(&incoming)?;
        let mut state = self.read_state(&key)?;
        for current in state.committed.iter().chain(state.pending.iter()) {
            if current.version == incoming.version
                && (current.tombstone != incoming.tombstone || current.value != incoming.value)
            {
                return Err(invalid("cluster: conflicting replication version"));
            }
        }

        if incoming.committed {
            if state
                .committed
                .as_ref()
                .is_some_and(|current| current.version >= incoming.version)
            {
                return Ok(());
            }
            if state
                .pending
                .as_ref()
                .is_some_and(|pending| pending.version <= incoming.version)
            {
                state.pending = None;
            }
            state.committed = Some(incoming);
        } else {
            let latest = state.latest_version();
            if incoming.version < latest {
                return Err(invalid("cluster: stale replication version"));
            }
            if incoming.version == latest {
                return Ok(());
            }
            state.pending = Some(incoming);
        }
        self.store.set(key, encode_state(&state))
    }

    fn commit(&mut self, key: &str, version: u64) -> io::Result<()> {
        let mut state = self.read_state(key)?;
        if state
            .committed
            .as_ref()
            .is_some_and(|current| current.version == version)
        {
            return Ok(());
        }
        let Some(mut pending) = state
            .pending
            .take()
            .filter(|record| record.version == version)
        else {
            return Err(invalid("cluster: no matching staged version"));
        };
        pending.committed = true;
        state.committed = Some(pending);
        self.store.set(key, encode_state(&state))
    }

    fn read_state(&self, key: &str) -> io::Result<ReplicaState> {
        self.store
            .get(key)
            .map(decode_state)
            .transpose()
            .map(Option::unwrap_or_default)
    }
}

pub fn request_peer(address: SocketAddr, request: &str) -> io::Result<String> {
    request_peer_with_timeout(address, request, Duration::from_secs(2))
}

fn request_peer_fast(address: SocketAddr, request: &str) -> io::Result<String> {
    request_peer_with_timeout(address, request, Duration::from_millis(100))
}

fn request_peer_with_timeout(
    address: SocketAddr,
    request: &str,
    timeout: Duration,
) -> io::Result<String> {
    let mut stream = std::net::TcpStream::connect_timeout(&address, timeout)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    write_frame(&mut stream, request.as_bytes())?;
    let response = read_frame(&mut stream)?;
    String::from_utf8(response).map_err(|_| invalid("cluster: response is not UTF-8"))
}

fn encode_state(state: &ReplicaState) -> String {
    format!(
        "v2|{}|{}",
        state
            .committed
            .as_ref()
            .map(encode_record)
            .unwrap_or_default(),
        state
            .pending
            .as_ref()
            .map(encode_record)
            .unwrap_or_default()
    )
}

fn decode_state(encoded: &str) -> io::Result<ReplicaState> {
    let Some(envelope) = encoded.strip_prefix("v2|") else {
        let record = decode_record(encoded)?;
        return Ok(if record.committed {
            ReplicaState {
                committed: Some(record),
                pending: None,
            }
        } else {
            ReplicaState {
                committed: None,
                pending: Some(record),
            }
        });
    };
    let (committed, pending) = envelope
        .split_once('|')
        .ok_or_else(|| invalid("cluster: expected committed and pending slots"))?;
    let decode_slot = |slot: &str| {
        if slot.is_empty() {
            Ok(None)
        } else {
            decode_record(slot).map(Some)
        }
    };
    let state = ReplicaState {
        committed: decode_slot(committed)?,
        pending: decode_slot(pending)?,
    };
    if state.committed.is_none() && state.pending.is_none()
        || state
            .committed
            .as_ref()
            .is_some_and(|record| !record.committed)
        || state
            .pending
            .as_ref()
            .is_some_and(|record| record.committed)
        || matches!((&state.committed, &state.pending), (Some(committed), Some(pending))
            if pending.version <= committed.version)
    {
        return Err(invalid("cluster: invalid committed/pending state"));
    }
    Ok(state)
}

fn validate_record(record: &ReplicaValue) -> io::Result<()> {
    if record.version == 0 {
        return Err(invalid("cluster: replication version must be positive"));
    }
    if record.tombstone && !record.value.is_empty() {
        return Err(invalid("cluster: tombstone value must be empty"));
    }
    Ok(())
}

fn encode_record(record: &ReplicaValue) -> String {
    format!(
        "{}:{}:{}:{}",
        record.version,
        u8::from(record.tombstone),
        u8::from(record.committed),
        hex(record.value.as_bytes())
    )
}

fn decode_record(encoded: &str) -> io::Result<ReplicaValue> {
    let mut parts = encoded.splitn(4, ':');
    let version = parse_u64(parts.next().ok_or_else(|| invalid("cluster: bad record"))?)?;
    let tombstone = parse_bool(parts.next().ok_or_else(|| invalid("cluster: bad record"))?)?;
    let committed = parse_bool(parts.next().ok_or_else(|| invalid("cluster: bad record"))?)?;
    let value = unhex_string(parts.next().ok_or_else(|| invalid("cluster: bad record"))?)?;
    let record = ReplicaValue {
        version,
        tombstone,
        committed,
        value,
    };
    validate_record(&record)?;
    Ok(record)
}

fn decode_dump(dump: &str) -> io::Result<Vec<(String, ReplicaValue)>> {
    if dump.is_empty() {
        return Ok(Vec::new());
    }
    dump.split(';')
        .map(|row| {
            let fields: Vec<&str> = row.split(',').collect();
            if fields.len() != 5 {
                return Err(invalid("cluster: malformed dump"));
            }
            let record = ReplicaValue {
                version: parse_u64(fields[1])?,
                tombstone: parse_bool(fields[2])?,
                committed: parse_bool(fields[3])?,
                value: unhex_string(fields[4])?,
            };
            validate_record(&record)?;
            if !record.committed {
                return Err(invalid("cluster: dump contains an uncommitted record"));
            }
            Ok((unhex_string(fields[0])?, record))
        })
        .collect()
}

fn parse_u64(value: &str) -> io::Result<u64> {
    value
        .parse()
        .map_err(|_| invalid("cluster: expected unsigned integer"))
}

fn parse_bool(value: &str) -> io::Result<bool> {
    match value {
        "0" => Ok(false),
        "1" => Ok(true),
        _ => Err(invalid("cluster: expected 0 or 1")),
    }
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 15) as usize] as char);
    }
    out
}

fn unhex_string(value: &str) -> io::Result<String> {
    if value.len() % 2 != 0 {
        return Err(invalid("cluster: odd hex length"));
    }
    let bytes: io::Result<Vec<u8>> = value
        .as_bytes()
        .chunks_exact(2)
        .map(|pair| Ok((digit(pair[0])? << 4) | digit(pair[1])?))
        .collect();
    String::from_utf8(bytes?).map_err(|_| invalid("cluster: value is not UTF-8"))
}

fn digit(byte: u8) -> io::Result<u8> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        _ => Err(invalid("cluster: invalid hex")),
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::{decode_dump, decode_state, encode_state};
    use std::io;

    #[test]
    fn state_envelopes_round_trip_empty_values_and_tombstones() {
        for encoded in [
            "v2|1:0:1:|",
            "v2||1:0:0:",
            "v2|1:0:1:6f6c64|2:1:0:",
            "v2|2:1:1:|3:0:0:6e6577",
        ] {
            let state = decode_state(encoded).unwrap();
            assert_eq!(encode_state(&state), encoded);
        }
    }

    #[test]
    fn malformed_envelopes_and_replica_records_fail_closed() {
        for encoded in [
            "v2||",
            "v2|1:0:1:6f6c64",
            "v2|1:0:1:6f6c64||",
            "v2|1:0:0:6f6c64|",
            "v2||1:0:1:6e6577",
            "v2|2:0:1:6f6c64|1:0:0:6e6577",
            "v2|2:0:1:6f6c64|2:0:0:6e6577",
            "v3|1:0:1:6f6c64|",
            "0:0:1:6f6c64",
            "1:1:1:6f6c64",
            "1:0:1:ff",
            "1:0:1:6",
        ] {
            assert!(
                matches!(decode_state(encoded), Err(error) if error.kind() == io::ErrorKind::InvalidData),
                "accepted {encoded}"
            );
        }
    }

    #[test]
    fn dumps_cannot_publish_pending_or_invalid_records() {
        assert!(decode_dump("").unwrap().is_empty());
        assert_eq!(decode_dump(",1,0,1,").unwrap()[0].0, "");
        for dump in ["6b,1,0,0,6e6577", "6b,0,0,1,", "6b,1,1,1,6e6577"] {
            assert!(decode_dump(dump).is_err(), "accepted {dump}");
        }
    }
}
