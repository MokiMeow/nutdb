# Changelog

All notable changes to nutdb are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project aims
to follow [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- Rank small unfiltered ordered pages by one column and fetch only the selected
  rows from the pinned snapshot. `EXPLAIN` shows `RankScan`.
- Count visible keys for whole-table COUNT(*) queries without decoding row contents.
- Stop plain SQL scans after the requested page and show `PageScan` in EXPLAIN.
- Page SQL results with OFFSET, including joins and grouped queries.

- Optional `RETURNING` projections for insert, upsert, update, and delete.

- Primary-key upserts with `ON CONFLICT DO NOTHING` and `DO UPDATE`,
  including values from `excluded`.

- Primary-key lookup for UPDATE and DELETE and non-executing EXPLAIN plans
  for both statements.

- Local SQL REPL with savepoint recovery across failed inputs and scalar NULL
  predicates for filtering, joins, updates and deletes.

- Named savepoints in explicit transactions, with rollback of partial SQL
  statements and WAL recovery of the restored write set.

- Two-table inner and left hash joins with qualified names, aliases, self-joins,
  grouped results, and bounded ordered limits.

- Streaming COUNT, SUM, MIN, and MAX with GROUP BY, alias ordering, and an
  Aggregate stage in EXPLAIN.

- Bounded TopN sorting for `ORDER BY ... LIMIT`, visible in `EXPLAIN` and
  fed directly by the ordered MVCC scan.

### Fixed

- Set accepted cluster connections to blocking mode so reads wait for the
  complete request frame on Windows as well as Linux.

- Validate UPDATE and DELETE before writing row records, and resolve WHERE
  columns and UPDATE assignments even on empty tables.

- Preserve Raft log suffixes on delayed heartbeats and short matching batches;
  advance commit only through the request's matched prefix, reject committed
  conflicts, and avoid indexing a leader log with a longer follower's length.
- Validate checksummed snapshot graphs before recursive traversal, rejecting
  cycles, shared or unreachable pages, invalid key bounds and occupancy,
  unbalanced leaves, overflowing metadata, and empty snapshot files.
- Fail closed after WAL append/sync/reset errors; prevent checkpoints, MVCC
  operations, and Raft acknowledgements from using uncertain state until recovery.
  Sync recovered WAL contents and Unix directory ancestry before use, including
  the current directory for relative checkpoint paths.
- Preserve committed TCP values while replacements are staged, validate exact
  commit versions, reject conflicting replication, and require strict majorities
  with successful state retrieval. Empty keys/values, Unicode, and tombstones
  now survive replication and failover.
- Make explicit SQL transactions rollback-only after parsing or execution
  errors so later COMMIT cannot persist partially executed statements.
- Reject checksummed slotted pages with overlapping cells or free-space offsets.

### Added
- Adversarial Raft ordering/conflict regressions and snapshot fixtures with
  valid checksums but malformed structure.
- Partial-write and sync-failure injection, transactional error/reopen tests,
  staged-replication crash/torn-record tests, and two/four-node quorum regressions.
- A dependency-free selective-range benchmark comparing pruned B-tree traversal
  with the previous full-scan implementation.

### Security
- Restrict the unauthenticated TCP demonstration to loopback bind/peer addresses
  and reject peer configurations that count the local node twice.

### Changed
- Prune unrelated B-tree subtrees during range queries and seek directly to MVCC
  prefixes instead of scanning the complete keyspace.
- Store TCP committed/pending slots in a versioned envelope. Legacy records load
  and migrate on write; upgrade all nodes together, as downgrade and mixed-version
  operation are unsupported. WAL framing and page layouts remain unchanged.
- Run debug and optimized tests in CI with read-only permissions and a time limit;
  clarify actual storage paths, mutex behavior, upgrade requirements, and limits.
- Expanded the README with exact host requirements and complete documentation
  navigation, and standardized first-party Markdown punctuation.

## [1.0.0]: 2026-07-25

### Added
- Milestone 6: a fixed-seed 200-step Raft fault simulation, reproducible
  end-to-end benchmarks, CI coverage for the full suite and process failover
  demo, an architecture diagram, and a recorded failover artifact.
- Milestone 5: three real TCP node processes with independent durable stores,
  redirecting clients, majority-before-ack replication, leader failover,
  partition fencing, restart catch-up, and tombstone propagation.
- A Knossos-style register-history checker that respects real-time ordering,
  models timeout results as indeterminate, accepts recorded TCP histories, and
  rejects a deliberately impossible stale-read history.
- A process-level demo that pauses a follower, kills the leader, continues on
  the remaining majority, and verifies every acknowledged write.
- Milestone 4: persisted Raft terms/votes/logs, randomized elections,
  RequestVote freshness, AppendEntries log matching and suffix repair,
  current-term majority commit, ordered exactly-once apply, an in-memory fault
  transport, checked TCP framing, and a deterministic cluster harness.
- Ten Raft tests covering seeded election safety, re-election, stale
  candidates, minority leaders, leader completeness, partition convergence,
  persist-before-response, current-term commit, apply idempotence, and
  transport behavior.
- Milestone 3: a positioned SQL lexer, recursive-descent parser, persisted
  catalog and typed rows, rule planner, pull executor, primary-key index
  lookup, three-valued `NULL` logic, SQL transactions, and CLI execution.
- End-to-end SQL tests for persistence, projection/filter/order/limit,
  update/delete, commit/rollback, plan choice, positional errors, type checks,
  uniqueness, and explicit `NULL` truth tables.
- Milestone 2: snapshot-isolated transactions, persisted transaction IDs,
  commit-order timestamps, versioned values/deletes, first-committer-wins
  conflicts, commit/abort recovery, active-snapshot watermarks, and MVCC GC.
- MVCC tests for concurrent conflicts, stable snapshots/no phantoms,
  logged-but-uncommitted crash recovery, commit-order visibility, deletes,
  aborts, and GC safety with a live old reader.
- Milestone 1: checksummed 4 KiB slotted pages, an LRU pager, a handwritten
  multi-level B-tree, ordered range scans, durable page snapshots,
  checkpoint/WAL truncation, and batched group commit.
- Storage failure tests covering 100,000-key reopen, dirty eviction, page
  corruption, interrupted checkpoints, partial checkpoint records, bounded WAL
  growth, and recovery followed by new durable appends.
- Milestone 0: durability: a write-ahead log of `[len][crc32][payload]`
  records, CRC-32 (IEEE) checksums verified against standard vectors, a
  hand-written `Set`/`Delete` on-disk encoding with bounds and UTF-8 checking,
  and a key-value store that appends and `fsync`s **before** mutating memory.
- Crash recovery that replays the log, stops at the first torn or corrupt
  record, and reports `Recovery { records_replayed, truncated, valid_bytes }`.
- 10 crash-recovery tests that manufacture failures rather than assume they
  cannot happen: torn writes, single-bit payload corruption, truncated headers,
  missing and empty logs, repeated reopens, and large payloads.
- A demo (`cargo run -- demo`) that writes, simulates a crash, reopens from the
  log alone, and verifies every committed write survived.
- A small CLI (`set` / `get` / `list`).
- Documentation set under `docs/` (durability, MVCC, Raft, architecture,
  glossary), 3 ADRs, 7 milestone specs, and the `AGENTS.md` operating manual.

### Fixed

- Physically truncate a torn or corrupt WAL tail during recovery. Previously a
  later append could be acknowledged after the bad bytes but remain
  unreachable because every replay stopped at the same damaged record.

## [0.1.0]: milestone 0
- First working version: a crash-safe, checksummed durable key-value store.
