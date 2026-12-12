# 08: SQL

## Pipeline

```
source → positioned tokens → AST → rule planner → pull executor → MVCC
```

The lexer uppercases identifiers and keywords while preserving text literals.
The recursive-descent parser applies comparison and NULL predicates before
`NOT`, then `AND`, then `OR`. Every
frontend error carries a byte offset.

Catalog entries and rows are ordinary MVCC keys. Schemas record column names,
types, and one primary key. Rows use explicitly tagged, hex-encoded values; the
primary value also forms the row key.

The planner recognizes primary-key equality with a literal and emits
`IndexLookup`; other predicates use `Scan`. Filter precedes projection.
The scan feeds matching rows directly to the selection operator. A full sort
materializes its input. For `ORDER BY ... LIMIT`, `EXPLAIN` reports `TopN` or [`RankScan`](#rank-before-fetching).
The executor feeds rows directly from the MVCC snapshot into a max-heap that
keeps at most the page size plus the offset. Ties retain scan order, and NULLs
sort first in ascending order and last in descending order. Filtered scans still
visit every candidate so a filter error cannot disappear behind a limit.
This follows the bounded-heap approach in
[PostgreSQL's tuplesort](https://doxygen.postgresql.org/tuplesort_8c_source.html).

The same primary-key lookup applies to `UPDATE` and `DELETE`, including
reversed equality such as `42 = id`. The lookup sees pending writes and
deletes in the transaction. Use `EXPLAIN` to inspect a mutation plan
without changing rows.

```sql
EXPLAIN UPDATE orders SET amount = 20 WHERE id = 42;
```

```text
IndexLookup(table=ORDERS, primary_key=42) -> Filter -> Update
```

[PostgreSQL mutation plans](https://www.postgresql.org/docs/current/using-explain.html)

Comparisons involving `NULL` return unknown. SQL `AND`/`OR` truth tables are
implemented, and `WHERE` retains only true. `NOT NULL` evaluates to unknown.
`IS NULL` and `IS NOT NULL` return a Boolean for any scalar value. Use a
NULL predicate on the right primary key of a left join to select unmatched
rows. [PostgreSQL scalar NULL predicates](https://www.postgresql.org/docs/current/functions-comparison.html).

## Join two tables

```sql
SELECT owners.name, COUNT(orders.id) AS purchases, SUM(orders.amount) AS total
FROM owners LEFT JOIN orders ON owners.id = orders.owner
GROUP BY owners.name ORDER BY purchases DESC;
```

`JOIN` and `INNER JOIN` return one row for each equal-key pair.
`LEFT JOIN` also returns each unmatched left row with NULLs in the right
columns. NULLs never match. The join condition contains a single equality
between columns of matching types, one from each input. Qualify ambiguous
columns with their table names or use `AS` aliases, including for self-joins.
Joined output uses qualified column names. `WHERE` filters the joined row
after matching, and grouping, ordering and LIMIT operate on the result.

`EXPLAIN` shows `IndexJoin` when the right join column is its table's primary
key. The executor streams the left input and looks up each non-NULL join key
in the same transaction snapshot and private writes. This uses one lookup per
uncached key and avoids allocating a hash table for the right input. A
statement can reuse hits and misses for up to 64 keys, with a 64 KiB budget
for retained value arrays and text. After either limit, new keys use the
ordinary lookup path. [PostgreSQL nested-loop memoization](https://www.postgresql.org/docs/current/runtime-config-query.html#GUC-ENABLE-MEMOIZE)
Other equality joins use `HashJoin`, which builds a hash table over the right
input and preserves duplicate right matches. An ordered LIMIT retains only the
best result rows. One join per query is supported.
[PostgreSQL join semantics](https://www.postgresql.org/docs/current/queries-table-expressions.html#QUERIES-JOIN)
and [hash join plans](https://www.postgresql.org/docs/current/using-explain.html)
describe the SQL and physical operators.

### Inspect a primary-key join

After the [SQL recovery walkthrough](../README.md#sql-recovery-after-an-error),
run this in the same shell. This time the right input is `customers`, and the
join looks up its primary key.

```bash
(cd "$demo" && "$nutdb" sql 'EXPLAIN SELECT orders.id, customers.name
  FROM orders LEFT JOIN customers ON orders.customer_id = customers.id;')
```

```text
IndexJoin(kind=LEFT, left=ORDERS, right=CUSTOMERS, on=ORDERS.CUSTOMER_ID=CUSTOMERS.ID) -> Project
```

## Grouped queries

```sql
SELECT region, COUNT(*), COUNT(amount), SUM(amount) AS total,
       MIN(amount), MAX(amount)
FROM orders WHERE id > 0
GROUP BY region ORDER BY total DESC LIMIT 3;
```

`EXPLAIN` shows an `Aggregate` stage after filtering. The executor reads
visible values directly from the transaction snapshot and retains one
accumulator per group. NULL grouping keys belong to the same group.
Every projected ordinary column must appear in `GROUP BY`. Aggregate
results can be named with `AS` for `ORDER BY`.

`COUNT(*)` counts rows, and `COUNT(column)` counts non-NULL values.
`SUM` accepts integer columns and reports an error if the result exceeds
the signed 64-bit range. `SUM`, `MIN`, and `MAX` ignore NULL values and
return NULL when none remain. Without `GROUP BY`, an aggregate query
returns one row even for empty input. A grouped empty input returns no rows.
These semantics follow [PostgreSQL aggregate functions](https://www.postgresql.org/docs/current/functions-aggregate.html)
and the [GROUP BY pipeline](https://www.postgresql.org/docs/current/queries-table-expressions.html).

### Counting a whole table

```sql
EXPLAIN SELECT COUNT(*) AS total FROM orders;
```

`CountScan(table=ORDERS)` walks the visible keys once. It reuses the same
snapshot and private writes as an ordinary scan, so updates count once,
deletes disappear and a rollback restores the previous count. The result
includes one row even for an empty table. LIMIT and OFFSET apply to that
single result. Multiple COUNT(*) aliases share the same counter.

The planner uses this path only for unfiltered counts on one table without
grouping or other aggregates. It skips row decoding, so a count cannot
establish that every stored value decodes correctly. Use a full SELECT to
read the payloads. The cost still grows with the number of keys.

Run `cargo run --release --example sql_count` for a local comparison.
On an AMD EPYC 9V45 Linux VM with rustc 1.100.1, a single client counted
16,384 rows with a 128-byte text column. Across two warm runs of 51 queries
each, the median per run was 7.80–8.09 ms on `94d7cc9` and 131–134 µs
with CountScan. The control query with `WHERE id IS NOT NULL` took
8.13–8.52 ms with CountScan available and still decoded every row. Each
measurement checked the returned count. Setup and writes were outside
the timed regions.

## Insert or update by primary key

```sql
INSERT INTO orders (id, amount) VALUES (42, 20)
ON CONFLICT (id) DO UPDATE SET amount = excluded.amount;

INSERT INTO orders (id, amount) VALUES (42, 20)
ON CONFLICT DO NOTHING;
```

An insert without a conflict affects one row. On a matching primary key,
`DO NOTHING` affects zero rows, and `DO UPDATE` changes the named columns of
the existing row. `excluded.column` reads from the proposed insert,
including NULL for an omitted column. Assignments accept a literal or an
`excluded.column` reference. A named conflict target must be the primary
key. `DO UPDATE` requires that target.

Upserts read the transaction's snapshot and its pending writes. The
ordinary commit conflict checks continue to apply. A rejected upsert
follows the transaction and savepoint rules below.
[SQLite UPSERT syntax and behavior](https://www.sqlite.org/lang_upsert.html)

## Return changed rows

```sql
UPDATE orders SET amount = 25 WHERE id = 42 RETURNING id, amount;
DELETE FROM orders WHERE id = 42 RETURNING *;
```

Use `RETURNING *` or a list of target columns on INSERT, UPDATE, and DELETE.
Inserts, upserts, and updates return the resulting row. Deletes return the
row that was removed. A no-op upsert or an empty match returns the selected
columns with zero rows. The engine validates the projection before writing
and buffers the result until the statement completes. Inside an explicit
transaction the returned rows reflect pending changes.
[SQLite RETURNING semantics](https://www.sqlite.org/lang_returning.html)

## Transactions and errors

Without `BEGIN`, each statement is one transaction. An explicit transaction
persists across calls to `SqlEngine::execute` until `COMMIT` or `ROLLBACK`,
including DDL. Successful statements inside it remain uncommitted until
`COMMIT` succeeds.

Lexer/parser errors and failed data statements inside an explicit transaction
put it into an **aborted, rollback-only state**. This includes read errors,
duplicate primary keys, and wrong types. The same rule applies to a repeated
`BEGIN`. The original error is returned to the caller. Subsequent statements,
including reads, `BEGIN`, `RELEASE`, and `COMMIT`, fail with
`sql: transaction is aborted; ROLLBACK required`.

Use `ROLLBACK` to close that transaction, or `ROLLBACK TO` to recover an
existing savepoint. A full `ROLLBACK` discards **all** changes since `BEGIN`,
including earlier successful statements and newly created tables. `UPDATE` and
`DELETE` check column names, assignments, predicates, and primary-key conflicts
before appending row changes. If storage fails during append, reopening
ignores uncommitted writes during WAL replay.

For a table `t` with at least two rows, execute each line in a separate call:

```sql
BEGIN;
INSERT INTO t (id, value) VALUES (3, 'uncommitted');
UPDATE t SET id = 9;
COMMIT;
ROLLBACK;
BEGIN;
```

The `UPDATE` fails before appending any row records because multiple rows
cannot acquire the same primary key. The `COMMIT` is rejected. `ROLLBACK`
discards the earlier `INSERT`, and the next `BEGIN` starts a new transaction.
[SQLite statement conflict handling](https://www.sqlite.org/lang_conflict.html)

`COMMIT` and `ROLLBACK` with no active transaction
return an error but do not prevent the next `BEGIN`. Storage errors from closing
a transaction are propagated to the caller; the transaction handle is consumed
even on failure, so a failed `COMMIT` cannot be retried on that handle.

### Savepoints

```sql
BEGIN;
UPDATE t SET value = 'keep' WHERE id = 1;
SAVEPOINT provisional;
UPDATE t SET value = 'discard' WHERE id = 2;
ROLLBACK TO provisional;
RELEASE SAVEPOINT provisional;
COMMIT;
```

`SAVEPOINT` names the current private writes, including schema changes.
`ROLLBACK TO` restores that view and clears the transaction's failed state.
The target marker remains available for another rollback. `RELEASE` drops
the named marker while keeping its writes. Both commands remove younger
markers. Repeated names select the most recent marker.

The statements require an explicit transaction. A failed SQL batch
stops at its first error. Send recovery as a new call on the same
`SqlEngine` when recovering from a failed batch. The final `COMMIT`
persists only the restored write set.
[PostgreSQL rollback to savepoint](https://www.postgresql.org/docs/current/sql-rollback-to.html).

### Local SQL session

Run `cargo run --release -- sql --repl` for a session backed by
`data/nutdb.sql.wal`. Enter one statement or batch per line. The same
transaction stays open across lines. A failing batch prints its original
error and returns control to the session, so the next line can recover with
`ROLLBACK TO` or `ROLLBACK`. Closing the session drops any uncommitted work.
The same interface accepts piped input without prompts.
[psql interactive error handling](https://www.postgresql.org/docs/current/app-psql.html).

### Multiple statements in one call

`execute` lexes and parses the entire source before executing any statement.
A syntax error anywhere prevents the entire batch from running. If a transaction
was already open, it becomes aborted even if the malformed batch started with
`COMMIT` or `ROLLBACK`: neither command ran.

After successful parsing, execution stops at the first error. Later statements
are not attempted, even a trailing `ROLLBACK`. Thus
`BEGIN; <failing statement>; ROLLBACK;` leaves an aborted transaction that needs
a new call containing `ROLLBACK` or a valid `ROLLBACK TO`. Likewise, `COMMIT; ROLLBACK;` cannot recover an
already aborted transaction because the rejected `COMMIT` stops the batch.
A valid batch beginning with `ROLLBACK` can then start and complete a new
transaction.

Outside an explicit transaction, a failing statement is rolled back on its own;
previously committed statements stay committed, and the next call can run
normally. Multiple autocommit statements in one call are **not** one atomic
transaction. A successful explicit `COMMIT` earlier in a batch is also unaffected
by a later execution error. Use `BEGIN` and `COMMIT` around all statements that
must succeed or fail together.

Standalone `SELECT` and `EXPLAIN` take a read snapshot without appending WAL
records. An explicit transaction uses its existing snapshot and sees its own
pending writes. [SQLite WAL read snapshots](https://www.sqlite.org/wal.html)

The rollback-only rule follows the transaction-error model described in
[PostgreSQL's transaction tutorial](https://www.postgresql.org/docs/current/tutorial-transactions.html).
Whole-batch parsing and stopping at the first execution error are also described
in its [query-message documentation](https://www.postgresql.org/docs/current/protocol-flow.html#PROTOCOL-FLOW-MULTI-STATEMENT).
nutdb requires explicit rollback after failure and preserves per-statement
autocommit for multi-statement inputs. Use savepoints for nested scopes.

### Page a result

`SELECT * FROM orders ORDER BY id LIMIT 25 OFFSET 50;` returns up to
25 rows after skipping 50. OFFSET also works without LIMIT. Both counts
must be nonnegative integers. Filtering, joining, grouping and ordering
happen before pagination. Use a unique sort key and a single snapshot
for consistent pages across concurrent writes.

For a single table without a filter, ordering or grouping, EXPLAIN shows
`PageScan`. It skips visible keys before decoding row contents and stops at
the end of the page. A transaction's private inserts and replacements count
once, and deletions do not count. Skipped rows are not inspected for decode
errors. Use a full scan to read every row. Large offsets still walk the keys.

With ORDER BY and LIMIT, the heap holds at most the offset plus the page size (zero for an
empty page). Deep pages cost more. For sequential traversal on a unique
key, prefer `WHERE id > 50 ORDER BY id LIMIT 25` using the last ID seen.


### Rank before fetching

```sql
EXPLAIN SELECT id, note FROM items ORDER BY score DESC LIMIT 20 OFFSET 40;
-- RankScan(table=ITEMS, order=SCORE DESC, limit=60) -> Offset(40) -> Fetch -> Project
```

For a single table with no filter, grouping or aggregation and a limit of
at most 256, the executor decodes only the ordering field for each visible
row. A bounded heap keeps the best sort values, scan positions and storage
keys. It discards the offset before fetching the selected rows from the
same snapshot, including the transaction's private edits. A zero limit
still checks column names. Null ordering and ties follow the full sort.

The scan still reads all sort values for a nonempty page. It does not
validate unrelated fields in discarded rows. Use a full scan to inspect
every row. The offset increases heap size. Above the 256-row cutoff,
`TopN` keeps complete rows to avoid many extra point reads. This is a
conservative planning rule, not a measured optimum for every row width.

Run `cargo run --release --example sql_rank` to check each result against
a stable full sort. The example uses 16,384 rows with 512-byte text values
and 997 distinct integer scores. Each query has one warm-up followed by
21 timed executions on one thread. The table shows the median of three
process medians on an AMD EPYC 9V45 VM with Rust 1.100.1. The baseline used
the same example against `8f39fa1`. Timings include parsing and projection
and exclude setup and result checks.

| Requested rows | Offset | Before | After |
|---:|---:|---:|---:|
| 20 | 0 | 22.95 ms | 1.34 ms |
| 20 | 8,192 | 26.21 ms | 3.04 ms |
| 16,384 | 0 | 29.28 ms | 29.10 ms |

The full result stayed on the original path and its timings overlapped.
Smaller payloads and more expensive sort fields can reduce the benefit.
