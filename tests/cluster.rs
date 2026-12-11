//! Real TCP cluster, failover, partition, restart, and history checks.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command as ProcessCommand, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use nutdb::linearizability::{is_linearizable, HistoryEntry, Operation, Outcome};
use nutdb::raft::transport::read_frame;
use nutdb::server::{request_peer, Server};
use nutdb::{ClusterClient, Store};

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("nutdb-cluster-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct RunningNode {
    running: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl RunningNode {
    fn stop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
    }
}

impl Drop for RunningNode {
    fn drop(&mut self) {
        self.stop();
    }
}

// Tests retain stopped nodes' addresses for restart. Serialize network
// fixtures so another test cannot claim one during that intentional gap.
static NETWORK_FIXTURE: Mutex<()> = Mutex::new(());

struct TestCluster {
    addresses: BTreeMap<u64, SocketAddr>,
    nodes: BTreeMap<u64, RunningNode>,
    _dir: TempDir,
    _network_guard: MutexGuard<'static, ()>,
}

impl TestCluster {
    fn start(name: &str) -> Self {
        Self::start_sized(name, 3)
    }

    fn start_sized(name: &str, size: u64) -> Self {
        let guard = NETWORK_FIXTURE
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let dir = TempDir::new(name);
        // Keep the initial ports reserved until all have been selected. Asking
        // for a free port and dropping each listener can return a duplicate.
        let listeners: Vec<TcpListener> = (1..=size)
            .map(|_| TcpListener::bind("127.0.0.1:0").unwrap())
            .collect();
        let addresses = (1..=size)
            .zip(
                listeners
                    .iter()
                    .map(|listener| listener.local_addr().unwrap()),
            )
            .collect();
        let mut cluster = Self {
            _dir: dir,
            addresses,
            nodes: BTreeMap::new(),
            _network_guard: guard,
        };
        for (id, listener) in (1..=size).zip(listeners) {
            drop(listener);
            cluster.start_node(id);
        }
        cluster
    }

    fn start_node(&mut self, id: u64) {
        let peers = self
            .addresses
            .iter()
            .filter(|(peer, _)| **peer != id)
            .map(|(peer, address)| (*peer, *address))
            .collect();
        let server = Server::bind(
            id,
            self.addresses[&id],
            peers,
            self._dir.0.join(format!("node-{id}")),
        )
        .unwrap();
        let running = Arc::new(AtomicBool::new(true));
        let flag = running.clone();
        let thread = thread::spawn(move || server.run(flag).unwrap());
        self.nodes.insert(
            id,
            RunningNode {
                running,
                thread: Some(thread),
            },
        );
        wait_ready(self.addresses[&id]);
    }

    fn stop_node(&mut self, id: u64) {
        self.nodes.get_mut(&id).unwrap().stop();
    }

    fn restart_node(&mut self, id: u64) {
        self.start_node(id);
    }

    fn client(&self) -> ClusterClient {
        ClusterClient::new(self.addresses.clone())
    }

    fn raw(&self, node: u64, request: &str) -> String {
        request_peer(self.addresses[&node], request).unwrap()
    }

    fn wal_path(&self, node: u64) -> PathBuf {
        self._dir.0.join(format!("node-{node}/cluster.wal"))
    }
}

#[test]
fn loopback_request_can_arrive_in_two_writes() {
    let cluster = TestCluster::start_sized("split-frame", 1);
    let mut client = TcpStream::connect(cluster.addresses[&1]).unwrap();
    client.set_nodelay(true).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    client.write_all(&4u32.to_be_bytes()).unwrap();
    thread::sleep(Duration::from_millis(80));
    client.write_all(b"PING").unwrap();
    assert_eq!(read_frame(&mut client).unwrap().as_slice(), b"PONG 1");
}

#[test]
fn leader_kill_re_elects_and_preserves_every_acknowledged_write() {
    let mut cluster = TestCluster::start("failover");
    let client = cluster.client();
    client.put("before", "leader-one").unwrap();
    assert_eq!(client.get("before").unwrap().as_deref(), Some("leader-one"));

    cluster.stop_node(1);
    client.put("after", "leader-two").unwrap();
    assert_eq!(client.get("before").unwrap().as_deref(), Some("leader-one"));
    assert_eq!(client.get("after").unwrap().as_deref(), Some("leader-two"));

    cluster.restart_node(1);
    assert_eq!(client.get("after").unwrap().as_deref(), Some("leader-two"));
}

#[test]
fn minority_refuses_writes_while_majority_keeps_serving_then_converges() {
    let mut cluster = TestCluster::start("partition");
    let client = cluster.client();
    client.put("base", "safe").unwrap();
    for (node, peer) in [(1, 2), (1, 3), (2, 1), (3, 1)] {
        client.block(node, peer).unwrap();
    }

    let minority = request_peer(cluster.addresses[&1], "PUT 6d696e6f72697479 6e6f").unwrap();
    assert!(minority.starts_with("RETRY "));
    client.put("majority", "yes").unwrap();
    assert_eq!(client.get("majority").unwrap().as_deref(), Some("yes"));

    for node in 1..=3 {
        client.heal(node).unwrap();
    }
    assert_eq!(client.get("majority").unwrap().as_deref(), Some("yes"));

    // Avoid an unused-mut warning while keeping Drop-based cleanup explicit.
    cluster.stop_node(3);
}

#[test]
fn restarted_node_catches_up_before_it_serves_as_leader() {
    let mut cluster = TestCluster::start("restart");
    let client = cluster.client();
    cluster.stop_node(1);
    client.put("while-down", "committed").unwrap();
    cluster.restart_node(1);
    assert_eq!(
        client.get("while-down").unwrap().as_deref(),
        Some("committed")
    );
}

#[test]
fn recorded_tcp_history_is_linearizable() {
    let cluster = TestCluster::start("history");
    let client = cluster.client();
    let mut clock = 0;
    let mut history = Vec::new();
    for (id, operation) in [
        (1, Operation::Write("a".into())),
        (2, Operation::Read),
        (3, Operation::Write("b".into())),
        (4, Operation::Read),
    ] {
        clock += 1;
        let invoke = clock;
        let outcome = match &operation {
            Operation::Write(value) => {
                client.put("register", value).unwrap();
                Outcome::Ok(None)
            }
            Operation::Read => Outcome::Ok(client.get("register").unwrap()),
        };
        clock += 1;
        history.push(HistoryEntry {
            id,
            invoke,
            complete: clock,
            operation,
            outcome,
        });
    }
    assert!(is_linearizable(&history));
}

#[test]
fn checker_rejects_a_deliberately_broken_history() {
    let history = vec![
        HistoryEntry {
            id: 1,
            invoke: 1,
            complete: 2,
            operation: Operation::Write("new".into()),
            outcome: Outcome::Ok(None),
        },
        HistoryEntry {
            id: 2,
            invoke: 3,
            complete: 4,
            operation: Operation::Read,
            outcome: Outcome::Ok(Some("old".into())),
        },
    ];
    assert!(!is_linearizable(&history));
}

#[test]
fn timeout_write_is_indeterminate_not_assumed_failed() {
    let history = vec![
        HistoryEntry {
            id: 1,
            invoke: 1,
            complete: 2,
            operation: Operation::Write("maybe".into()),
            outcome: Outcome::Info,
        },
        HistoryEntry {
            id: 2,
            invoke: 3,
            complete: 4,
            operation: Operation::Read,
            outcome: Outcome::Ok(Some("maybe".into())),
        },
    ];
    assert!(is_linearizable(&history));
}

#[test]
fn empty_and_unicode_keys_values_and_deletes_survive_failover() {
    let mut cluster = TestCluster::start("empty-unicode");
    let client = cluster.client();
    let cases = [
        ("", ""),
        ("empty-value", ""),
        ("空 白\t\n", "значение 🥜\0"),
    ];
    for (key, value) in cases {
        client.put(key, value).unwrap();
        assert_eq!(client.get(key).unwrap().as_deref(), Some(value));
    }
    cluster.stop_node(1);
    for (key, value) in cases {
        assert_eq!(client.get(key).unwrap().as_deref(), Some(value));
        client.delete(key).unwrap();
    }
    cluster.restart_node(1);
    cluster.stop_node(2);
    for (key, _) in cases {
        assert_eq!(client.get(key).unwrap(), None);
    }
    client.put("", "restored").unwrap();
    assert_eq!(client.get("").unwrap().as_deref(), Some("restored"));
}

#[test]
fn pending_replication_cannot_hide_an_acknowledged_value_after_leader_loss() {
    let mut cluster = TestCluster::start("pending-leader-loss");
    let client = cluster.client();
    client.put("k", "old").unwrap();
    // Manufacture the protocol failure: both followers accept a replacement,
    // then the leader disappears without sending either COMMIT.
    for node in [2, 3] {
        assert_eq!(cluster.raw(node, "REPL 6b 2 0 6e6577"), "OK");
        assert_eq!(cluster.raw(node, "DUMP"), "DUMP 6b,1,0,1,6f6c64");
    }
    cluster.stop_node(1);
    for node in [2, 3] {
        cluster.stop_node(node);
        cluster.restart_node(node);
    }
    assert_eq!(client.get("k").unwrap().as_deref(), Some("old"));
    client.put("k", "after-failure").unwrap();
    assert_eq!(client.get("k").unwrap().as_deref(), Some("after-failure"));
    assert_eq!(cluster.raw(2, "VERSION 6b"), "VERSION 3");
}

#[test]
fn writes_advance_past_a_remote_abandoned_version() {
    let cluster = TestCluster::start("remote-pending-version");
    let client = cluster.client();
    client.put("k", "old").unwrap();
    assert_eq!(cluster.raw(3, "REPL 6b 100 0 6f727068616e"), "OK");
    assert_eq!(client.get("k").unwrap().as_deref(), Some("old"));
    assert_eq!(cluster.raw(1, "PUT 6b 6e6577"), "OK 101");
    for node in 1..=3 {
        assert_eq!(cluster.raw(node, "DUMP"), "DUMP 6b,101,0,1,6e6577");
    }
}

#[test]
fn exactly_half_of_an_even_cluster_cannot_read_or_write() {
    for size in [2, 4] {
        let mut cluster = TestCluster::start_sized(&format!("strict-majority-{size}"), size);
        cluster.client().put("k", "old").unwrap();
        for node in size / 2 + 1..=size {
            cluster.stop_node(node);
        }
        assert_eq!(cluster.raw(1, "GET 6b"), "RETRY no-quorum");
        assert_eq!(cluster.raw(1, "PUT 6b 6e6577"), "RETRY no-quorum");
        assert_eq!(cluster.raw(1, "DELETE 6b"), "RETRY no-quorum");
        cluster.restart_node(size / 2 + 1);
        assert_eq!(cluster.raw(1, "GET 6b"), "VALUE 6f6c64");
        cluster.client().put("k", "new").unwrap();
        assert_eq!(cluster.client().get("k").unwrap().as_deref(), Some("new"));
    }
}

#[test]
fn ping_responses_alone_do_not_form_a_read_or_write_quorum() {
    let mut cluster = TestCluster::start_sized("dump-quorum", 2);
    cluster.client().put("k", "old").unwrap();
    cluster.stop_node(2);
    {
        let mut store = Store::open(cluster.wal_path(2)).unwrap();
        // A reachable node whose durable state cannot be decoded must not
        // count as a successful state-transfer response.
        store.set("broken", "not-a-replica-record").unwrap();
    }
    cluster.restart_node(2);
    assert_eq!(cluster.raw(2, "PING"), "PONG 2");
    assert!(cluster.raw(2, "DUMP").starts_with("ERROR "));
    assert_eq!(cluster.raw(1, "GET 6b"), "RETRY no-quorum");
    assert_eq!(cluster.raw(1, "PUT 6b 6e6577"), "RETRY no-quorum");
}

#[test]
fn catch_up_updates_committed_data_without_discarding_a_newer_pending_version() {
    let cluster = TestCluster::start("catch-up-preserves-pending");
    cluster.client().put("k", "old").unwrap();
    assert_eq!(cluster.raw(1, "REPL 6b 3 0 6e6577"), "OK");
    assert_eq!(cluster.raw(2, "REPL 6b 2 0 6d6964"), "OK");
    assert_eq!(cluster.raw(2, "COMMIT 6b 2"), "OK");
    assert_eq!(cluster.client().get("k").unwrap().as_deref(), Some("mid"));
    assert_eq!(cluster.raw(1, "DUMP"), "DUMP 6b,2,0,1,6d6964");
    assert_eq!(cluster.raw(1, "VERSION 6b"), "VERSION 3");
    assert_eq!(cluster.raw(1, "COMMIT 6b 3"), "OK");
    assert_eq!(cluster.client().get("k").unwrap().as_deref(), Some("new"));
}

#[test]
fn replication_and_commit_acknowledge_only_matching_versions() {
    let mut cluster = TestCluster::start_sized("commit-validation", 1);
    assert_eq!(
        cluster.raw(1, "COMMIT 6b 1"),
        "ERROR cluster: no matching staged version"
    );
    assert_eq!(cluster.raw(1, "REPL 6b 1 0 6f6c64"), "OK");
    assert_eq!(cluster.raw(1, "REPL 6b 1 0 6f6c64"), "OK");
    for conflicting in ["REPL 6b 1 0 6e6577", "REPL 6b 1 1 "] {
        assert_eq!(
            cluster.raw(1, conflicting),
            "ERROR cluster: conflicting replication version"
        );
    }
    assert_eq!(
        cluster.raw(1, "COMMIT 6b 2"),
        "ERROR cluster: no matching staged version"
    );
    assert_eq!(cluster.raw(1, "GET 6b"), "NIL");
    assert_eq!(cluster.raw(1, "COMMIT 6b 1"), "OK");
    assert_eq!(cluster.raw(1, "COMMIT 6b 1"), "OK");
    assert_eq!(
        cluster.raw(1, "REPL 6b 1 0 6e6577"),
        "ERROR cluster: conflicting replication version"
    );
    assert_eq!(cluster.raw(1, "REPL 6b 3 1 "), "OK");
    assert_eq!(
        cluster.raw(1, "REPL 6b 2 0 6e6577"),
        "ERROR cluster: stale replication version"
    );
    assert_eq!(cluster.raw(1, "COMMIT 6b 1"), "OK");
    cluster.stop_node(1);
    cluster.restart_node(1);
    assert_eq!(cluster.raw(1, "GET 6b"), "VALUE 6f6c64");
    assert_eq!(cluster.raw(1, "COMMIT 6b 3"), "OK");
    assert_eq!(
        cluster.raw(1, "COMMIT 6b 1"),
        "ERROR cluster: no matching staged version"
    );
    assert_eq!(cluster.raw(1, "GET 6b"), "NIL");
}

#[test]
fn committed_conflicts_surface_as_client_errors_not_success_or_timeouts() {
    let cluster = TestCluster::start("committed-conflict");
    for (node, value) in [(1, "6f6c64"), (2, "6e6577")] {
        assert_eq!(cluster.raw(node, &format!("REPL 6b 1 0 {value}")), "OK");
        assert_eq!(cluster.raw(node, "COMMIT 6b 1"), "OK");
    }
    let error = cluster.client().get("k").unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    assert_eq!(
        error.to_string(),
        "cluster: conflicting replication version"
    );
    assert_eq!(cluster.raw(1, "DUMP"), "DUMP 6b,1,0,1,6f6c64");
}

#[test]
fn legacy_records_are_read_and_upgraded_without_promoting_pending_data() {
    let mut cluster = TestCluster::start_sized("legacy-records", 1);
    cluster.stop_node(1);
    {
        let mut store = Store::open(cluster.wal_path(1)).unwrap();
        store.set("k", "7:0:1:6f6c64").unwrap();
        store.set("uncommitted", "8:0:0:6e6577").unwrap();
        store.set("deleted", "9:1:1:").unwrap();
        store.checkpoint().unwrap();
    }
    cluster.restart_node(1);
    let client = cluster.client();
    assert_eq!(client.get("k").unwrap().as_deref(), Some("old"));
    assert_eq!(client.get("uncommitted").unwrap(), None);
    assert_eq!(client.get("deleted").unwrap(), None);
    assert_eq!(cluster.raw(1, "REPL 6b 8 0 6e6577"), "OK");
    cluster.stop_node(1);
    {
        let store = Store::open(cluster.wal_path(1)).unwrap();
        assert_eq!(store.get("k"), Some("v2|7:0:1:6f6c64|8:0:0:6e6577"));
    }
    cluster.restart_node(1);
    assert_eq!(client.get("k").unwrap().as_deref(), Some("old"));
    assert_eq!(cluster.raw(1, "COMMIT 6b 8"), "OK");
    assert_eq!(client.get("k").unwrap().as_deref(), Some("new"));
    client.put("uncommitted", "replacement").unwrap();
    assert_eq!(
        cluster.raw(1, "VERSION 756e636f6d6d6974746564"),
        "VERSION 9"
    );
}

#[test]
fn torn_pending_and_commit_records_keep_the_prior_committed_value() {
    // Roll each unacknowledged phase back to every possible incomplete prefix,
    // including partial headers and partial payloads, rather than merely
    // reopening an intact file and calling that a crash test.
    for phase in ["pending", "commit"] {
        let mut cluster = TestCluster::start_sized(&format!("torn-{phase}"), 1);
        cluster.client().put("k", "old").unwrap();
        let wal = cluster.wal_path(1);
        if phase == "commit" {
            assert_eq!(cluster.raw(1, "REPL 6b 2 0 6e6577"), "OK");
        }
        let before = fs::metadata(&wal).unwrap().len() as usize;
        assert_eq!(
            cluster.raw(
                1,
                if phase == "pending" {
                    "REPL 6b 2 0 6e6577"
                } else {
                    "COMMIT 6b 2"
                }
            ),
            "OK"
        );
        cluster.stop_node(1);
        let complete = fs::read(&wal).unwrap();
        for end in before..complete.len() {
            fs::write(&wal, &complete[..end]).unwrap();
            cluster.restart_node(1);
            assert_eq!(
                cluster.raw(1, "GET 6b"),
                "VALUE 6f6c64",
                "{phase} cut at {end}"
            );
            assert_eq!(fs::metadata(&wal).unwrap().len(), before as u64);
            assert_eq!(
                cluster.raw(1, "COMMIT 6b 2"),
                if phase == "pending" {
                    "ERROR cluster: no matching staged version"
                } else {
                    "OK"
                }
            );
            cluster.stop_node(1);
        }
        // Also corrupt the final payload without changing the complete record
        // length; CRC rejection must preserve the same older value.
        let mut corrupt = complete.clone();
        *corrupt.last_mut().unwrap() ^= 1;
        fs::write(&wal, corrupt).unwrap();
        cluster.restart_node(1);
        assert_eq!(cluster.raw(1, "GET 6b"), "VALUE 6f6c64");
        cluster.client().put("k", "recovered").unwrap();
        cluster.stop_node(1);
        cluster.restart_node(1);
        assert_eq!(
            cluster.client().get("k").unwrap().as_deref(),
            Some("recovered")
        );
    }
}

#[test]
fn a_torn_unrelated_tail_cannot_hide_durable_pending_or_committed_slots() {
    let mut cluster = TestCluster::start_sized("torn-tail-after-stage", 1);
    cluster.client().put("k", "old").unwrap();
    assert_eq!(cluster.raw(1, "REPL 6b 2 0 6e6577"), "OK");
    cluster.stop_node(1);
    let wal = cluster.wal_path(1);
    let good_size = fs::metadata(&wal).unwrap().len();
    {
        let mut file = OpenOptions::new().append(true).open(&wal).unwrap();
        file.write_all(&[0x01, 0x02, 0x03]).unwrap();
        file.sync_all().unwrap();
    }
    cluster.restart_node(1);
    assert_eq!(cluster.raw(1, "GET 6b"), "VALUE 6f6c64");
    assert_eq!(fs::metadata(&wal).unwrap().len(), good_size);
    assert_eq!(cluster.raw(1, "COMMIT 6b 2"), "OK");
    assert_eq!(cluster.raw(1, "GET 6b"), "VALUE 6e6577");
}

struct ProcessNode(Child);

impl ProcessNode {
    fn start(address: SocketAddr, data_dir: &Path) -> Self {
        let node = Self(
            ProcessCommand::new(env!("CARGO_BIN_EXE_nutdb"))
                .args([
                    "serve",
                    "--id",
                    "1",
                    "--listen",
                    &address.to_string(),
                    "--peers",
                    "",
                    "--data",
                ])
                .arg(data_dir)
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
        wait_ready(address);
        node
    }
}

impl Drop for ProcessNode {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn killing_the_process_after_stage_does_not_erase_the_last_commit() {
    let _guard = NETWORK_FIXTURE
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let dir = TempDir::new("killed-after-stage");
    let address = free_address();
    let mut node = ProcessNode::start(address, &dir.0);
    assert_eq!(request_peer(address, "PUT 6b 6f6c64").unwrap(), "OK 1");
    assert_eq!(request_peer(address, "REPL 6b 2 0 6e6577").unwrap(), "OK");
    node.0.kill().unwrap();
    assert!(!node.0.wait().unwrap().success());
    drop(node);
    let _restarted = ProcessNode::start(address, &dir.0);
    assert_eq!(request_peer(address, "GET 6b").unwrap(), "VALUE 6f6c64");
    assert_eq!(
        request_peer(address, "DUMP").unwrap(),
        "DUMP 6b,1,0,1,6f6c64"
    );
    assert_eq!(request_peer(address, "COMMIT 6b 2").unwrap(), "OK");
    assert_eq!(request_peer(address, "GET 6b").unwrap(), "VALUE 6e6577");
}

#[test]
fn unauthenticated_servers_reject_non_loopback_bind_and_peer_addresses() {
    let dir = TempDir::new("loopback-boundary");
    for bind in ["0.0.0.0:0", "[::]:0", "192.0.2.1:0"] {
        let result = Server::bind(1, bind.parse().unwrap(), BTreeMap::new(), &dir.0);
        assert!(matches!(result, Err(error) if error.kind() == std::io::ErrorKind::InvalidInput));
    }
    for peer in ["0.0.0.0:12345", "[::]:12345", "192.0.2.1:12345"] {
        let peers = BTreeMap::from([(2, peer.parse().unwrap())]);
        let result = Server::bind(1, "127.0.0.1:0".parse().unwrap(), peers, &dir.0);
        assert!(matches!(result, Err(error) if error.kind() == std::io::ErrorKind::InvalidInput));
    }
    assert!(!dir.0.join("cluster.wal").exists());
}

#[test]
fn a_peer_list_cannot_count_the_local_node_twice() {
    let dir = TempDir::new("duplicate-local-id");
    let peers = BTreeMap::from([(1, "127.0.0.1:12345".parse().unwrap())]);
    let result = Server::bind(1, "127.0.0.1:0".parse().unwrap(), peers, &dir.0);
    assert!(matches!(result, Err(error) if error.kind() == std::io::ErrorKind::InvalidInput));
}

fn free_address() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap()
}

fn wait_ready(address: SocketAddr) {
    for _ in 0..100 {
        if request_peer(address, "PING").is_ok() {
            return;
        }
        thread::sleep(Duration::from_millis(5));
    }
    panic!("server at {address} did not start");
}
