# 05: Durability

*Milestone 0.* The property everything else depends on: **an acknowledged write
survives a crash, and no crash leaves the database in a state it cannot
recover from.**

## Write-ahead logging

The rule is an ordering rule:

```
1. append the mutation to the log
2. fsync            ← the write is now durable
3. apply it to memory
4. tell the caller it succeeded
```

Crash after step 2 → replay finds the record, the write is there.
Crash before step 2 → the caller was never told it succeeded, so losing it is
correct.
Crash *during* step 1 → a torn record, detected and discarded (below).

Getting this order backwards: updating memory first, logging later: is the
classic bug that makes a database silently lose acknowledged writes.

## Record format

```
┌──────────┬──────────┬─────────────────┐
│ len: u32 │ crc: u32 │ payload: len B  │   all integers little-endian
└──────────┴──────────┴─────────────────┘
```

The CRC covers the payload. It is the difference between *"the file ended"* and
*"the file lied"*: without it, a half-written record whose length field happens
to look plausible would be replayed as real data.

For a concrete compatibility check, a SET of key `π` to value `東京`
has a 17-byte payload. The key takes two UTF-8 bytes and the value takes six.
The IEEE CRC-32 is `b2c2fe68`, stored on disk as `68 fe c2 b2`.
The storage test opens those independently encoded bytes, deletes the key,
reopens the file and writes the value again. It checks the complete file
against fixed records after each write.

```sh
cargo test --test storage persisted_unicode_records_match_the_documented_disk_format
```

### SQL compatibility across releases and architectures

The SQL test suite includes a 1,130-byte synthetic ledger. The first 572 bytes
were written by the Windows x86-64 CLI at revision `36a564c`. A newer Windows
CLI and Linux AArch64 CLI independently reopened that prefix and applied the
same update, upsert, deletion and Unicode insertion. All six SQL results matched
SQLite. Both writers produced the same file, which the older Windows CLI could
also read. The test checks the old rows, reproduces the complete file and
checks that reading the final rows leaves it intact.

```sh
cargo test --locked --offline --test sql legacy_sql_wal_accepts_portable_writes_and_reopens
```

## Torn writes

A crash mid-append leaves a partial record. Replay handles three cases, all
tested:

| on disk | what replay does |
|---|---|
| fewer than 8 bytes of header | stop; mark truncated |
| header promises more payload than exists | stop; mark truncated |
| payload present but CRC mismatches | stop; mark truncated |

In every case **the valid prefix is kept** and everything from the bad record on
is discarded. `Recovery::valid_bytes` reports exactly where the good data ends,
and `Store::open` truncates the damaged tail there before accepting another
write. Otherwise a later record could be acknowledged behind bytes replay must
always stop at.

Stopping at the *first* bad record (rather than skipping it and continuing) is
deliberate: after a torn write, later bytes cannot be trusted to be record
boundaries at all.

## Why it is tested by breaking it

Crash-safety code that has only ever been run through clean shutdowns is
untested crash-safety code. The suite therefore *manufactures* the failures:

- appends a header promising 999 bytes that were never written,
- flips a single bit inside a committed record's payload,
- appends three stray bytes (a partial header),
- reopens the store 25 times in a row.

Each asserts that earlier committed data is intact **and** that the damaged
record did not become visible.

## fsync, honestly

`Wal::sync` calls `sync_all` (i.e. `fsync`). Two caveats worth knowing:

- **Consumer drives can lie** about having flushed their write cache. Real
  databases document this; so does this one.
- **`fsync` is slow** (~ms). Milestone 1 adds group commit: batching several
  transactions into one flush, which is how real systems get throughput
  without weakening the guarantee.

Opening a WAL syncs the file before exposing recovered records. On Unix it
also syncs the parent directory and its ancestors, including directories newly
created for the database. A file flush alone does not persist a new filename.
Checkpoint publication also syncs the current directory when given a bare
relative filename. Directory fsync is not available portably through `std` on
non-Unix systems; power-loss durability of newly created directory entries is
not claimed there.

### I/O failures are indeterminate

An append can write a prefix before failing, and a failed flush does not prove
that its bytes disappeared. After an append, sync, or reset I/O error, the WAL
handle rejects further mutations. A store cannot checkpoint that uncertain
state, MVCC rejects operations through every shared clone, and Raft stops
voting, replication, and application until reopened.

Close the affected store/node and recover it before resuming. A failed write or
commit may appear after recovery if its complete record survived; it must not
be described as definitely rolled back. Tests inject partial bytes and flush
failures, then verify that retries cannot acknowledge new writes, checkpoints
cannot replace snapshots, and recovery preserves the valid prefix. These are
software fault tests, not evidence that a particular disk honors power-loss
flush guarantees.

## Checkpoints

Milestone 1 writes a complete checksummed page snapshot to a temporary file,
syncs it, and publishes it before appending a checkpoint record and truncating
the WAL. Thus a crash during snapshot creation leaves the previous snapshot and
full WAL intact; a crash after publication can replay the still-present log
idempotently; and a completed checkpoint starts replay from an empty WAL.

### Snapshot validation

Page CRCs establish byte integrity, not that the pages form a valid B-tree.
Before exposing a snapshot, recovery walks its page graph iteratively and
checks unique ownership, reachability, node occupancy, strictly ordered keys,
child key bounds, equal leaf depths, and the declared entry count. Cycles,
shared children, orphan pages, invalid counts, and misplaced keys return
`InvalidData`, rather than entering recursive lookup code or allocating from
an unchecked declared entry count. An existing zero-byte snapshot is invalid;
only an absent snapshot means a new store. A valid empty store still has its
metadata and empty root pages.

The record and page formats are unchanged. Existing snapshots produced by
NutDB remain readable; checksummed but structurally invalid files no longer
load. Tests create malformed graphs with valid CRCs so that checksum rejection
cannot accidentally stand in for structural validation. The invariants align
with the B-tree ownership, ordering, and balanced-depth properties described in
[SQLite's file-format documentation, section 1.6](https://www.sqlite.org/fileformat.html#b_tree_pages),
adapted to NutDB's classic B-tree rather than SQLite's table/index layouts.
Slotted pages also reject overlapping cells and offsets into the free-space
region, even when their CRC is valid.

## Where this goes next

- **M1 (complete)**: the log is now the bounded crash-recovery journal in front
  of a paged B-tree.
- **M2**: log records carry transaction ids so recovery can roll back
  uncommitted work.
- **M4**: the same log becomes the **Raft** replication log, which is why
  getting its format and ordering right first matters so much.

## References

- Gray & Reuter, *Transaction Processing*, ch. on logging and recovery
- ARIES (Mohan et al.): the canonical WAL recovery algorithm
- [docs/06: MVCC](06-mvcc.md), [docs/07: Raft](07-raft.md)
