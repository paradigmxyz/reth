//! Kademlia routing table used by node discovery.
//!
//! The table partitions nodes into buckets by the log2 XOR distance between their [`Key`] and the
//! local key. Each bucket keeps up to [`MAX_NODES_PER_BUCKET`] nodes ordered by connection
//! status, and a full bucket may hold one pending node that replaces a disconnected member after
//! a timeout.

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/paradigmxyz/reth/main/assets/reth-docs.png",
    html_favicon_url = "https://avatars0.githubusercontent.com/u/97369466?s=256",
    issue_tracker_base_url = "https://github.com/paradigmxyz/reth/issues/"
)]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]
#![cfg_attr(docsrs, feature(doc_cfg))]

mod bucket;
pub use bucket::{
    AppliedPending, BucketInsertResult, ConnectionDirection, ConnectionState, FailureReason,
    KBucket, Node, NodeStatus, UpdateResult, MAX_NODES_PER_BUCKET,
};

mod entry;
pub use entry::{AbsentEntry, Entry, PendingEntry, PresentEntry};

mod key;
pub use key::{Distance, Key};

mod table;
pub use table::{ClosestValue, EntryRefView, InsertResult, KBucketsTable, NodeRefView};
