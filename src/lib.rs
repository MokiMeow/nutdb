//! nutdb — a distributed SQL database built from the durability layer up.
//!
//! The storage foundation is a checksummed write-ahead log plus a paged B-tree
//! with durable checkpoints. Later milestones add MVCC transactions, SQL, and Raft
//! replication — but none of those mean anything if a crash can lose or corrupt
//! committed data, so durability comes first.
//!
//! ```no_run
//! use nutdb::Store;
//!
//! let mut store = Store::open("data/nutdb.wal")?;
//! store.set("user:1", "ada")?;
//! assert_eq!(store.get("user:1"), Some("ada"));
//! # Ok::<(), std::io::Error>(())
//! ```

pub mod bench;
pub mod btree;
pub mod catalog;
pub mod client;
pub mod command;
pub mod crc;
pub mod gc;
pub mod linearizability;
pub mod page;
pub mod pager;
pub mod raft;
pub mod server;
pub mod sql;
pub mod store;
pub mod txn;
pub mod version;
pub mod wal;

pub use btree::BTreeIndex;
pub use client::ClusterClient;
pub use command::Command;
pub use sql::{SqlEngine, SqlResult, Value};
pub use store::{Recovery, Store};
pub use txn::{MvccStore, Transaction, TxnError};
pub use wal::{ReplayResult, Wal};
