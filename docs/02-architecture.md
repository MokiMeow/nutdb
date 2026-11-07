# 02: Architecture

The components share the WAL primitive but currently use separate data paths:

```
local SQL → parser/planner/executor → MVCC version chains → transaction WAL
KV / TCP  → Store → handwritten B-tree → page snapshot + command WAL
RaftNode  → persistent term/vote/log state → Raft state WAL
```

**The log is the spine.** All paths reuse checksummed framing and durable flushes,
but their payload formats and files are distinct. MVCC currently keeps version
chains in `std::collections::BTreeMap`, not in the paged KV B-tree. Raft persists
its own term, vote, and log snapshots. The TCP demonstration uses the KV Store
and does not send Raft RPCs. These are integration boundaries, not one complete
distributed SQL execution path.

## Current components

| File | Role |
|------|------|
| `src/crc.rs` | CRC-32 (IEEE), the torn-write detector |
| `src/wal.rs` | append-only checksummed log; `append` / `sync` / `replay` |
| `src/command.rs` | `Set`/`Delete` on-disk encoding, bounds-checked |
| `src/store.rs` | the store: log → fsync → apply; `Recovery` reporting |
| `src/page.rs` | checksummed 4 KiB slotted-page format |
| `src/pager.rs` | fixed-page I/O and dirty LRU eviction |
| `src/btree.rs` | handwritten B-tree, range scans, page snapshots |
| `src/txn.rs` | durable transaction log, snapshots, commits, conflicts |
| `src/version.rs` | version visibility and modification timestamps |
| `src/gc.rs` | watermark/reclamation reporting |
| `src/catalog.rs` | persisted schemas and typed row encoding |
| `src/sql/` | lexer, AST/parser, physical planner, pull executor |
| `src/raft/` | persistent Raft state, RPCs, transports, simulation cluster |
| `src/server.rs` | durable TCP node, majority fencing, replication, catch-up |
| `src/client.rs` | redirect-following bounded-retry cluster client |
| `src/linearizability.rs` | real-time register-history verifier |
| `src/main.rs` | demos, standalone CLI, server, and cluster client |
| `tests/crash_recovery.rs` | tests that manufacture crashes and corruption |

## Invariants

1. **Write ordering**: `append → fsync → mutate memory → acknowledge`. Never
   reordered, never skipped for speed.
2. **Replay stops at the first bad record**: after a torn write, later bytes
   cannot be assumed to be record boundaries.
3. **Recovery is reported, not silent**: `Recovery { records_replayed,
   truncated, valid_bytes }` so callers (and tests) can assert on what happened.
4. **Formats are explicit**: every on-disk layout is a documented byte diagram
   in the module that owns it.
5. **Checkpoint publication is ordered**: sync the replacement page file,
   publish it, sync the directory entry on Unix, then and only then truncate
   the WAL it supersedes.

## Error handling

Library code returns `io::Result`; format problems are
`ErrorKind::InvalidData` with a message naming what was expected. No panics
outside tests and `main`, because a database that aborts on malformed input is a
database that loses availability to a single bad byte.

## Concurrency (today and later)

The KV Store is single-threaded and synchronous. MVCC clones share a mutex:
snapshots preserve read visibility, but operations still serialize on that
mutex, including WAL flushes. Readers are not lock-free and can wait for writers.
The Raft harness explicitly drives election, replication, and application;
the TCP server handles one connection at a time. Use one owning Store/node per
data directory; independent processes opening the same files are unsupported.

Selective KV ranges descend only into intersecting B-tree subtrees and clone
only matching rows. MVCC prefix scans seek to the prefix using the ordered
map's range iterator and stop at the first nonmatching key. Neither path scans
unrelated keys merely to discard them. SQL still materializes row collections;
its iterator interface is not a fully streaming query engine.

See the [roadmap](04-roadmap.md) and the [milestones](milestones/).

## Cluster integration boundary

The milestone 4 Raft implementation owns consensus invariants and is exercised
through deterministic transports. The milestone 5 TCP service is a separate
integration layer: the lowest reachable node leads a component, minorities
refuse writes, mutations are durably staged, and success is returned only
after majority commit. Catch-up requires successful committed-state responses
from a strict majority, including in even-sized clusters.

This split makes both pieces testable, but it is also a deliberate limitation:
the live TCP service does not yet exchange Raft RPCs. It therefore demonstrates
the specified crash-stop and partition behavior without claiming to be the
production networking frontend for the Raft state machine.

The TCP service is restricted to loopback bind and peer addresses. It has no
authentication or TLS; do not expose it through a public proxy or port forward,
and do not use it for sensitive data or production workloads. Local processes
can issue replication and administrative commands. The current fixes do not
establish safety for arbitrary concurrent leaders or asymmetric partitions.

### TCP committed/pending records and upgrades

A stored TCP value uses the envelope
`v2|<committed record or empty>|<pending record or empty>`. Each inner record
keeps `version:tombstone:committed:hex(value)`. A single WAL mutation preserves
both slots, so staging a replacement cannot hide the prior committed value.
COMMIT promotes only its exact pending version; an already committed matching
version is an idempotent success. Missing, stale, or conflicting requests do not
count toward quorum. DUMP exports only committed slots, and VERSION reports
the highest local committed/pending version to avoid reusing abandoned versions.

Legacy unwrapped records remain readable and migrate on their next mutation.
Back up data directories and upgrade all nodes together: older binaries cannot
read v2 envelopes, and mixed-version operation or downgrade is unsupported.
An old uncommitted record cannot recover a predecessor that an older binary
already overwrote. The underlying WAL framing and KV page layouts are unchanged.

```text
client ──► TCP majority leader ──► leader WAL ──► storage engine
                         │
                         ├──► follower WAL ──► storage engine
                         └──► follower WAL ──► storage engine

Raft Figure 2 state machine ── deterministic safety tests
```
