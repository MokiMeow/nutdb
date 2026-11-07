# 07: Raft

The implementation follows the state and receiver rules in Figure 2 of the Raft
paper.

## Persistent state

Every node persists its term, vote, and log through the checksummed WAL. A vote
grant or successful append response is not returned until the new state has
been synchronized. A restart replays the last complete state record and repairs
any torn tail.

A failed append or sync makes the node fail closed until reopen: it cannot
grant votes, accept replication, become leader, advance commit, or apply entries.
Reopen synchronizes recovered state before any RPC response. This matters when
a failed flush left a complete record in the OS cache: merely reading it back
does not establish the durability needed to acknowledge an identical retry.

## Elections

Election timeouts are randomized in the 150–300 ms interval from a reproducible
seed. A candidate increments and persists its term, votes for itself, then asks
peers. A follower grants at most one vote per term and only when the candidate's
last `(term, index)` is at least as new as its own.

## Replication

AppendEntries checks `prev_log_index` and `prev_log_term`. A mismatch rejects
the request. A conflicting **uncommitted** entry deletes that entry and its
suffix before the leader's suffix is appended. An empty heartbeat or a shorter
matching request preserves the existing suffix: delayed messages do not prove
that those later entries conflict. A request that would overwrite a committed
entry is rejected before changing the log.

Commit propagation uses `min(leader_commit, prev_log_index + entries.len())`
and never lowers the existing commit index. The request only proves agreement
through that index, even if the follower retains a longer uncommitted suffix.
Entries with zero, decreasing, or future terms are rejected as a whole batch.

Leaders advance commit only when a majority match an index whose entry belongs
to the leader's current term. This subtle rule is what preserves leader
completeness across term changes.

## Apply

`commit_index` and `last_applied` are distinct. The apply loop walks each newly
committed entry in index order and advances `last_applied`; repeated heartbeats
therefore cannot apply the same command twice.

## Testing

The deterministic in-memory network can isolate nodes and drop/reorder queued
messages. Safety tests cover election safety, stale candidates, minority
leaders, suffix repair, current-term commit, persistence boundaries, and
exactly-once apply. Regression tests reorder heartbeats and shorter batches,
retain a longer follower suffix, reject committed conflicts, and ensure a
malformed batch cannot partly modify the log. TCP transport uses a big-endian
32-bit length prefix with a 16 MiB limit.

Reference: Ongaro and Ousterhout, [*In Search of an Understandable Consensus
Algorithm*](https://raft.github.io/raft.pdf), especially Figure 2 (AppendEntries
receiver rules 3–5) and section 5.4.
