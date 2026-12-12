# 09: Cluster testing

NutDB tests distributed behavior at three levels:

1. `src/raft/` uses a deterministic in-memory transport to exercise
   election, log matching, current-term commit, persistence, partitions, and
   ordered exactly-once application.
2. `tests/cluster.rs` starts real TCP servers with separate durable data
   directories and tests leader death, minority refusal, healing, restart
   catch-up, and recorded histories.
3. `scripts/cluster-demo.sh` runs three operating-system processes, pauses and
   resumes one follower, kills the leader, and checks that all acknowledged
   writes remain readable after failover.

Run the complete suite:

```bash
cargo test
cargo test --release --offline
bash scripts/cluster-demo.sh
```

The demo prints:

```text
[node1] leader
[node2] follower
[node3] follower
ok
pausing node3
ok
killing node1
[node2] leader
ok
verified: every acknowledged write is readable after leader failover
```

## Linearizability histories

Each operation is recorded as an invocation and one of:

- `ok`: the result is known and constrains the sequential history;
- `fail`: the operation did not take effect;
- `info`: the client timed out, so a write may or may not have committed.

The checker searches for a legal sequential register history while respecting
real-time order. Tests feed it both a real TCP history and a deliberately
impossible stale-read history. An `info` write branches into committed and
not-committed possibilities, avoiding the classic false violation caused by
treating a timeout as a definite failure.

## Fault model and limits

The integration tests cover crash-stop failure, process pause, restart, and
explicit peer blocking. They do not simulate Byzantine nodes, disk firmware
lying about `fsync`, or arbitrary packet reordering. TCP replication uses
majority fencing and durable staging; the standalone Raft state machine is not
yet used as the live TCP server protocol.

## Adversarial regressions

- Snapshot fixtures have valid CRCs but cycles, duplicate links, misplaced
  keys, unbalanced leaves, bad counts, or overlapping slotted cells.
- WAL tests inject partial writes and sync errors; all later mutations fail
  until recovery rather than acknowledging data behind a torn record.
- Raft tests reorder short batches/heartbeats, reject committed conflicts,
  preserve longer follower suffixes, and stop participation after I/O failures.
- SQL tests fail after an UPDATE/DELETE has modified an earlier row, then try
  COMMIT, rollback, new transactions, and reopen.
- TCP tests kill the leader after staging, truncate pending/commit records,
  corrupt checksums, migrate legacy snapshots, exercise empty values/deletes,
  require strict majorities in two/four-node clusters, and reject public binds.

These regressions are evidence for the specific tested failures, not an
exhaustive distributed-systems proof. No test simulates a real disk losing power.

## Selective range benchmark

`cargo run --release --offline --example range_scan` compares the new pruned
range traversal with the old full-tree-clone reference in the same process.
Conditions: 100,000 keys, 64-byte values, 10 matching rows, 100 queries per
sample, median of five samples, release build. In a Linux cloud run with Rust
1.99.1, the pruned query measured 1.157 microseconds versus 24,529.946 microseconds
for the reference. This is an in-memory selective-query microbenchmark, not an
overall database throughput claim; results depend on workload and host. No
fsync or durability guarantee is removed to obtain the improvement.

## Plain SQL page latency

Run `cargo run --release --example sql_page` on each revision with the same
example file. The example builds 16,384 two-column rows, warms each query
once, then reports the median of 51 single-threaded `SELECT *` queries
with LIMIT 20. Each timed iteration includes SQL parsing and execution.
Setup and checks against the warmup result are outside the timer.

Measured on an AMD EPYC 9V45 Linux VM, Rust 1.100.1, release defaults.
Values are medians of three alternating process runs, in microseconds.

| Offset | aa22ae8 | PageScan |
| ---: | ---: | ---: |
| 0 | 2,610 | 4.28 |
| 8,192 | 2,580 | 66.93 |
| 16,364 | 2,608 | 129.50 |

These warm in-process timings cover unfiltered, unordered reads only.
Sorted or filtered queries use different plans.
