// Copyright 2018 Parity Technologies (UK) Ltd.
//
// Permission is hereby granted, free of charge, to any person obtaining a
// copy of this software and associated documentation files (the "Software"),
// to deal in the Software without restriction, including without limitation
// the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the
// Software is furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in
// all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS
// OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING
// FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
// DEALINGS IN THE SOFTWARE.

// This file is a modified version of the `kbucket` module of the discv5 crate by Sigma Prime,
// licensed under Apache-2.0: https://github.com/sigp/discv5
// The basis of that module has been taken from the rust-libp2p codebase, whose copyright and
// permission notice is kept above: https://github.com/libp2p/rust-libp2p

//! The routing table: [`KEY_BITS`] buckets indexed by log2 distance from the local key.

use crate::{
    key::KEY_BITS, AppliedPending, BucketInsertResult, ConnectionDirection, ConnectionState, Entry,
    FailureReason, KBucket, Key, Node, NodeStatus, UpdateResult, MAX_NODES_PER_BUCKET,
};
use reth_concurrency::sync::time::Instant;
use std::time::Duration;

/// A Kademlia routing table.
///
/// Bucket `i` holds the nodes at log2 distance `i + 1` from the local key. A full bucket may hold
/// one pending node waiting to replace a disconnected member. The table reads no clock and never
/// applies pending nodes on its own: reads and other mutations leave a due pending node pending
/// until the owner calls [`Self::apply_pending`].
#[derive(Clone, Debug)]
pub struct KBucketsTable<TNodeId, TVal> {
    local_key: Key<TNodeId>,
    buckets: Vec<KBucket<TNodeId, TVal>>,
}

impl<TNodeId, TVal> KBucketsTable<TNodeId, TVal> {
    /// Creates an empty table for `local_key`.
    ///
    /// A connected node offered to a full bucket that has a disconnected member waits
    /// `pending_timeout` before it replaces that member. Each bucket holds at most
    /// `max_incoming_per_bucket` connected incoming nodes, so [`MAX_NODES_PER_BUCKET`] disables
    /// the limit.
    pub fn new(
        local_key: Key<TNodeId>,
        pending_timeout: Duration,
        max_incoming_per_bucket: usize,
    ) -> Self {
        Self {
            local_key,
            buckets: (0..KEY_BITS)
                .map(|_| KBucket::new(pending_timeout, max_incoming_per_bucket))
                .collect(),
        }
    }

    /// Updates the connection state and, if given, the direction of a node or pending node.
    ///
    /// Returns [`UpdateResult::NotModified`] for the local key and
    /// [`FailureReason::KeyNonExistent`] for a key that is not in the table.
    pub fn update_node_status(
        &mut self,
        key: &Key<TNodeId>,
        state: ConnectionState,
        direction: Option<ConnectionDirection>,
    ) -> UpdateResult {
        let Some(bucket) = self.bucket_mut(key) else { return UpdateResult::NotModified };
        bucket.update_status(key, state, direction)
    }

    /// Replaces the value of a node or pending node and, if given, its connection state.
    ///
    /// Returns [`UpdateResult::NotModified`] for the local key and
    /// [`FailureReason::KeyNonExistent`] for a key that is not in the table.
    pub fn update_node(
        &mut self,
        key: &Key<TNodeId>,
        value: TVal,
        state: Option<ConnectionState>,
    ) -> UpdateResult
    where
        TVal: PartialEq,
    {
        let Some(bucket) = self.bucket_mut(key) else { return UpdateResult::NotModified };
        let value_result = bucket.update_value(key, value);
        if let UpdateResult::Failed(_) = value_result {
            return value_result
        }
        let status_result =
            state.map_or(UpdateResult::NotModified, |state| bucket.update_status(key, state, None));
        match (value_result, status_result) {
            (_, failed @ UpdateResult::Failed(_)) => failed,
            (_, UpdateResult::UpdatedAndPromoted) => UpdateResult::UpdatedAndPromoted,
            (UpdateResult::UpdatedPending, _) | (_, UpdateResult::UpdatedPending) => {
                UpdateResult::UpdatedPending
            }
            (UpdateResult::NotModified, UpdateResult::NotModified) => UpdateResult::NotModified,
            _ => UpdateResult::Updated,
        }
    }

    /// Inserts a node or updates the status and value of an existing node.
    ///
    /// Updating an existing node with an identical value and status reports
    /// `Updated { promoted_to_connected: false }`. `now` only matters if the node becomes
    /// pending: it may replace a member from `now + pending_timeout` on.
    ///
    /// The pending node of a bucket is not a member, so its key is inserted like a new one: this
    /// fails with [`FailureReason::BucketFull`] and leaves the pending node untouched while the
    /// bucket is full, and inserts it right away once a slot is free.
    pub fn insert_or_update(
        &mut self,
        key: &Key<TNodeId>,
        value: TVal,
        status: NodeStatus,
        now: Instant,
    ) -> InsertResult<TNodeId>
    where
        TNodeId: Clone,
        TVal: PartialEq,
    {
        let Some(bucket) = self.bucket_mut(key) else {
            return InsertResult::Failed(FailureReason::InvalidSelfUpdate)
        };
        let Some(pos) = bucket.position(key) else {
            return match bucket.insert(Node { key: key.clone(), value, status }, now) {
                BucketInsertResult::Inserted => InsertResult::Inserted,
                BucketInsertResult::Pending { disconnected } => {
                    InsertResult::Pending { disconnected }
                }
                // `NodeExists` cannot happen since the key is not a member.
                BucketInsertResult::Full | BucketInsertResult::NodeExists => {
                    InsertResult::Failed(FailureReason::BucketFull)
                }
                BucketInsertResult::TooManyIncoming => {
                    InsertResult::Failed(FailureReason::TooManyIncoming)
                }
            }
        };
        let (pos, status_result) =
            match bucket.update_status_at(pos, status.state, Some(status.direction)) {
                Ok(updated) => updated,
                Err(reason) => return InsertResult::Failed(reason),
            };
        let node = bucket.node_mut(pos);
        let value_updated = node.value != value;
        node.value = value;
        let promoted_to_connected = status_result == UpdateResult::UpdatedAndPromoted;
        match (value_updated, status_result) {
            (true, UpdateResult::NotModified) => InsertResult::ValueUpdated,
            (false, UpdateResult::Updated | UpdateResult::UpdatedAndPromoted) => {
                InsertResult::StatusUpdated { promoted_to_connected }
            }
            _ => InsertResult::Updated { promoted_to_connected },
        }
    }

    /// Removes a member of the table and returns whether it was present.
    ///
    /// A pending node is not a member, so this returns `false` for it and keeps it pending; use
    /// [`PendingEntry::remove`](crate::PendingEntry::remove) to drop it. Removing a member frees a
    /// slot that the bucket's pending node takes at the next [`Self::apply_pending`] after its
    /// timeout.
    pub fn remove(&mut self, key: &Key<TNodeId>) -> bool {
        if let Some(bucket) = self.bucket_mut(key) &&
            let Some(pos) = bucket.position(key)
        {
            bucket.remove_at(pos);
            return true
        }
        false
    }

    /// Keeps only the members and pending nodes for which `keep` returns `true`.
    ///
    /// Removing a member frees a slot that the bucket's pending node, if kept, takes at the next
    /// [`Self::apply_pending`] after its timeout.
    pub fn retain(&mut self, mut keep: impl FnMut(&Node<TNodeId, TVal>) -> bool) {
        for bucket in &mut self.buckets {
            bucket.retain(&mut keep);
        }
    }

    /// Returns the entry for `key`, [`Entry::SelfEntry`] for the local key.
    pub fn entry<'a>(&'a mut self, key: &'a Key<TNodeId>) -> Entry<'a, TNodeId, TVal> {
        let Some(bucket) = self.bucket_mut(key) else { return Entry::SelfEntry };
        Entry::new(bucket, key)
    }

    /// Returns the bucket index of `key`, `None` for the local key.
    pub fn get_index(&self, key: &Key<TNodeId>) -> Option<usize> {
        self.local_key.log2_distance(key).map(|log2| log2 as usize - 1)
    }

    /// Returns the bucket of `key`, `None` for the local key.
    pub fn get_bucket(&self, key: &Key<TNodeId>) -> Option<&KBucket<TNodeId, TVal>> {
        self.get_index(key).map(|index| &self.buckets[index])
    }

    /// Returns an iterator over all buckets, ordered by increasing log2 distance from the local
    /// key.
    pub fn buckets_iter(&self) -> impl Iterator<Item = &KBucket<TNodeId, TVal>> {
        self.buckets.iter()
    }

    /// Returns an iterator over all members of the table, bucket by bucket in bucket order.
    pub fn iter_ref(&self) -> impl Iterator<Item = EntryRefView<'_, TNodeId, TVal>> {
        self.buckets.iter().flat_map(|bucket| bucket.iter().map(EntryRefView::new))
    }

    /// Returns the keys and values of all members ordered by increasing distance to `target`.
    pub fn closest_values<'a, T>(
        &'a self,
        target: &'a Key<T>,
    ) -> impl Iterator<Item = ClosestValue<TNodeId, TVal>> + 'a
    where
        TNodeId: Clone,
        TVal: Clone,
    {
        self.closest_nodes(target)
            .map(|node| ClosestValue { key: node.key.clone(), value: node.value.clone() })
    }

    /// Returns up to `max_nodes` connected members at the given log2 distances from the local key,
    /// used to answer a `FINDNODE` request.
    ///
    /// Distances are visited in the given order, skipping repeated ones and those outside
    /// `1..=256`. Nodes of one distance are returned in bucket order.
    pub fn nodes_by_distances(
        &self,
        log2_distances: &[u64],
        max_nodes: usize,
    ) -> Vec<EntryRefView<'_, TNodeId, TVal>> {
        let mut seen = [false; KEY_BITS];
        let mut indices = [0; KEY_BITS];
        let mut num_indices = 0;
        for &log2 in log2_distances {
            if let Some(index) = log2.checked_sub(1).and_then(|index| usize::try_from(index).ok()) &&
                index < KEY_BITS &&
                !seen[index]
            {
                seen[index] = true;
                indices[num_indices] = index;
                num_indices += 1;
            }
        }
        indices[..num_indices]
            .iter()
            .flat_map(|&index| self.buckets[index].iter())
            .filter(|node| node.status.is_connected())
            .take(max_nodes)
            .map(EntryRefView::new)
            .collect()
    }

    /// Applies every pending node whose timeout has elapsed at `now` and returns the applied
    /// nodes, buckets in index order. Returns an empty `Vec`, without allocating, if none was due.
    ///
    /// The owner calls this once the earliest timeout of a node that became pending, see
    /// [`InsertResult::Pending`], has elapsed. A due pending node fills a free slot of its bucket,
    /// or replaces the least-recently connected member if that member is still disconnected. It is
    /// dropped, and not returned, if every member is connected or it would exceed the bucket's
    /// incoming limit.
    pub fn apply_pending(&mut self, now: Instant) -> Vec<AppliedPending<TNodeId, TVal>>
    where
        TNodeId: Clone,
    {
        self.buckets.iter_mut().filter_map(|bucket| bucket.apply_pending(now)).collect()
    }

    /// Returns the bucket of `key`, `None` for the local key.
    fn bucket_mut(&mut self, key: &Key<TNodeId>) -> Option<&mut KBucket<TNodeId, TVal>> {
        let index = self.get_index(key)?;
        Some(&mut self.buckets[index])
    }

    /// Returns all members ordered by increasing distance to `target`.
    ///
    /// Buckets are visited so that every node of a bucket is closer to `target` than every node of
    /// the buckets after it, so only one bucket at a time has to be sorted. With `d` the distance
    /// between the local key and `target` and `j` its highest set bit, the closest nodes are in
    /// bucket `j`, followed by the buckets of the lower set bits of `d` in descending order (their
    /// nodes clear a bit of `d`), followed by the buckets of the unset bits of `d` in ascending
    /// order (their nodes set a bit of `d`).
    fn closest_nodes<'a, T>(
        &'a self,
        target: &'a Key<T>,
    ) -> impl Iterator<Item = &'a Node<TNodeId, TVal>> + 'a {
        let distance = self.local_key.distance(target);
        let highest = distance.log2().map(|log2| log2 as usize - 1);
        let lower_set = (0..highest.unwrap_or(0)).rev().filter(move |&i| distance.bit(i));
        let unset = (0..KEY_BITS).filter(move |&i| !distance.bit(i));
        highest
            .into_iter()
            .chain(lower_set)
            .chain(unset)
            .flat_map(move |index| SortedBucket::new(self.buckets[index].nodes(), target))
    }
}

/// The result of [`KBucketsTable::insert_or_update`].
#[must_use]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InsertResult<TNodeId> {
    /// The node was inserted.
    Inserted,
    /// The bucket is full and the node is now its pending node. It enters the bucket only through
    /// [`KBucketsTable::apply_pending`] once its timeout has elapsed.
    Pending {
        /// The least-recently connected disconnected member the pending node will replace.
        ///
        /// Updating it to connected before the pending node is applied keeps it and drops the
        /// pending node, even if the timeout has elapsed by then.
        disconnected: Key<TNodeId>,
    },
    /// The node existed and only its status changed.
    StatusUpdated {
        /// Whether the node went from disconnected to connected.
        promoted_to_connected: bool,
    },
    /// The node existed and only its value changed.
    ValueUpdated,
    /// The node existed and its status and value changed, or neither did.
    Updated {
        /// Whether the node went from disconnected to connected.
        promoted_to_connected: bool,
    },
    /// The node was not inserted. On [`FailureReason::TooManyIncoming`] for an existing node, the
    /// node was removed.
    Failed(FailureReason),
}

/// A member of the table returned by [`KBucketsTable::closest_values`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClosestValue<TNodeId, TVal> {
    /// The key of the node.
    pub key: Key<TNodeId>,
    /// The value of the node.
    pub value: TVal,
}

/// A borrowed member of the table together with its status.
#[derive(Debug)]
pub struct EntryRefView<'a, TNodeId, TVal> {
    /// The key and value of the node.
    pub node: NodeRefView<'a, TNodeId, TVal>,
    /// The connection status of the node.
    pub status: NodeStatus,
}

impl<'a, TNodeId, TVal> EntryRefView<'a, TNodeId, TVal> {
    const fn new(node: &'a Node<TNodeId, TVal>) -> Self {
        Self { node: NodeRefView { key: &node.key, value: &node.value }, status: node.status }
    }
}

/// The borrowed key and value of a member of the table.
#[derive(Debug)]
pub struct NodeRefView<'a, TNodeId, TVal> {
    /// The key of the node.
    pub key: &'a Key<TNodeId>,
    /// The value of the node.
    pub value: &'a TVal,
}

/// Iterates the nodes of one bucket by increasing distance to a target, without allocating.
struct SortedBucket<'a, TNodeId, TVal> {
    nodes: &'a [Node<TNodeId, TVal>],
    /// Indices into `nodes`, sorted by distance in `order[..nodes.len()]`.
    order: [usize; MAX_NODES_PER_BUCKET],
    next: usize,
}

impl<'a, TNodeId, TVal> SortedBucket<'a, TNodeId, TVal> {
    fn new<T>(nodes: &'a [Node<TNodeId, TVal>], target: &Key<T>) -> Self {
        let mut order = std::array::from_fn(|i| i);
        order[..nodes.len()].sort_unstable_by_key(|&i| target.distance(&nodes[i].key));
        Self { nodes, order, next: 0 }
    }
}

impl<'a, TNodeId, TVal> Iterator for SortedBucket<'a, TNodeId, TVal> {
    type Item = &'a Node<TNodeId, TVal>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.next == self.nodes.len() {
            return None
        }
        let node = &self.nodes[self.order[self.next]];
        self.next += 1;
        Some(node)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::{
        collection::vec,
        prelude::*,
        test_runner::{Config, TestRunner},
    };
    use reth_concurrency::sync::time::Instant;
    use std::collections::{HashMap, HashSet};

    const TIMEOUT: Duration = Duration::from_secs(10);

    type Table = KBucketsTable<[u8; 32], u32>;

    /// Returns a key at log2 distance `log2` from the all-zero local key, made unique by `n`.
    fn key(log2: usize, n: u8) -> Key<[u8; 32]> {
        assert!(log2 > 8, "the low byte is reserved for `n`");
        let mut hash = [0; 32];
        let bit = log2 - 1;
        hash[31 - bit / 8] |= 1 << (bit % 8);
        hash[31] = n;
        Key::new_raw(hash, hash)
    }

    fn table(max_incoming: usize) -> Table {
        KBucketsTable::new(Key::new_raw([0; 32], [0; 32]), TIMEOUT, max_incoming)
    }

    const fn status(state: ConnectionState, direction: ConnectionDirection) -> NodeStatus {
        NodeStatus { state, direction }
    }

    const CONNECTED: NodeStatus = status(ConnectionState::Connected, ConnectionDirection::Outgoing);
    const DISCONNECTED: NodeStatus =
        status(ConnectionState::Disconnected, ConnectionDirection::Outgoing);
    const INCOMING: NodeStatus = status(ConnectionState::Connected, ConnectionDirection::Incoming);

    fn bucket_keys(table: &Table, key: &Key<[u8; 32]>) -> Vec<u8> {
        table.get_bucket(key).unwrap().iter().map(|node| node.key.preimage()[31]).collect()
    }

    /// Fills the bucket at log2 distance 256 with one disconnected node `0` and connected nodes
    /// `1..16`.
    fn full_bucket(table: &mut Table, now: Instant) {
        assert_eq!(
            table.insert_or_update(&key(256, 0), 0, DISCONNECTED, now),
            InsertResult::Inserted
        );
        for n in 1..MAX_NODES_PER_BUCKET as u8 {
            assert_eq!(
                table.insert_or_update(&key(256, n), 0, CONNECTED, now),
                InsertResult::Inserted
            );
        }
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn local_key_is_never_inserted() {
        let now = Instant::now();
        let mut table = table(MAX_NODES_PER_BUCKET);
        let local = Key::new_raw([0; 32], [0; 32]);
        assert!(matches!(table.entry(&local), Entry::SelfEntry));
        assert_eq!(
            table.insert_or_update(&local, 0, CONNECTED, now),
            InsertResult::Failed(FailureReason::InvalidSelfUpdate)
        );
        assert_eq!(
            table.update_node_status(&local, ConnectionState::Connected, None),
            UpdateResult::NotModified
        );
        assert_eq!(table.get_index(&local), None);
        assert!(table.get_bucket(&local).is_none());
        assert!(!table.remove(&local));
        assert_eq!(table.iter_ref().count(), 0);
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn bucket_index_is_log2_distance_minus_one() {
        let table = table(MAX_NODES_PER_BUCKET);
        assert_eq!(table.get_index(&key(9, 0)), Some(8));
        assert_eq!(table.get_index(&key(256, 0)), Some(255));
        let mut hash = [0; 32];
        hash[31] = 1;
        assert_eq!(table.get_index(&Key::new_raw(hash, hash)), Some(0));
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn bucket_order_follows_connection_status() {
        let now = Instant::now();
        let mut table = table(MAX_NODES_PER_BUCKET);
        for (n, status) in [(1, CONNECTED), (2, DISCONNECTED), (3, CONNECTED), (4, DISCONNECTED)] {
            assert_eq!(
                table.insert_or_update(&key(256, n), 0, status, now),
                InsertResult::Inserted
            );
        }
        assert_eq!(bucket_keys(&table, &key(256, 0)), [2, 4, 1, 3]);

        // Connecting moves the node to the most-recently connected end.
        assert_eq!(
            table.update_node_status(&key(256, 2), ConnectionState::Connected, None),
            UpdateResult::UpdatedAndPromoted
        );
        assert_eq!(bucket_keys(&table, &key(256, 0)), [4, 1, 3, 2]);
        assert_eq!(
            table.update_node_status(&key(256, 1), ConnectionState::Connected, None),
            UpdateResult::NotModified
        );
        assert_eq!(bucket_keys(&table, &key(256, 0)), [4, 3, 2, 1]);

        // Disconnecting moves the node to the end of the disconnected region.
        assert_eq!(
            table.update_node_status(&key(256, 3), ConnectionState::Disconnected, None),
            UpdateResult::Updated
        );
        assert_eq!(bucket_keys(&table, &key(256, 0)), [4, 3, 2, 1]);
        let key_256_2 = key(256, 2);
        let Entry::Present(entry, _) = table.entry(&key_256_2) else { panic!("present") };
        entry.update(ConnectionState::Disconnected, None).unwrap();
        assert_eq!(bucket_keys(&table, &key(256, 0)), [4, 3, 2, 1]);
        let bucket = table.get_bucket(&key(256, 0)).unwrap();
        assert_eq!((bucket.num_entries(), bucket.num_connected()), (4, 1));

        assert_eq!(
            table.update_node_status(&key(256, 9), ConnectionState::Connected, None),
            UpdateResult::Failed(FailureReason::KeyNonExistent)
        );
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn insert_or_update_results() {
        let now = Instant::now();
        let mut table = table(MAX_NODES_PER_BUCKET);
        let key = key(256, 1);
        assert_eq!(table.insert_or_update(&key, 0, DISCONNECTED, now), InsertResult::Inserted);
        assert_eq!(
            table.insert_or_update(&key, 0, DISCONNECTED, now),
            InsertResult::Updated { promoted_to_connected: false }
        );
        assert_eq!(table.insert_or_update(&key, 1, DISCONNECTED, now), InsertResult::ValueUpdated);
        assert_eq!(
            table.insert_or_update(&key, 1, CONNECTED, now),
            InsertResult::StatusUpdated { promoted_to_connected: true }
        );
        assert_eq!(
            table.insert_or_update(&key, 2, INCOMING, now),
            InsertResult::Updated { promoted_to_connected: false }
        );
        assert_eq!(table.update_node(&key, 2, None), UpdateResult::NotModified);
        assert_eq!(
            table.update_node(&key, 3, Some(ConnectionState::Disconnected)),
            UpdateResult::Updated
        );
        assert_eq!(
            table.update_node(&key, 3, Some(ConnectionState::Connected)),
            UpdateResult::UpdatedAndPromoted
        );
        let Entry::Present(entry, status) = table.entry(&key) else { panic!("present") };
        assert_eq!((*entry.value(), status), (3, INCOMING));
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn full_bucket_rejects_without_disconnected_member() {
        let now = Instant::now();
        let mut table = table(MAX_NODES_PER_BUCKET);
        for n in 0..MAX_NODES_PER_BUCKET as u8 {
            assert_eq!(
                table.insert_or_update(&key(256, n), 0, CONNECTED, now),
                InsertResult::Inserted
            );
        }
        assert_eq!(
            table.insert_or_update(&key(256, 100), 0, CONNECTED, now),
            InsertResult::Failed(FailureReason::BucketFull)
        );
        let key_256_101 = key(256, 101);
        let Entry::Absent(entry) = table.entry(&key_256_101) else { panic!("absent") };
        assert_eq!(entry.insert(0, CONNECTED, now), BucketInsertResult::Full);
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn pending_node_replaces_disconnected_member_after_timeout() {
        let now = Instant::now();
        let mut table = table(MAX_NODES_PER_BUCKET);
        full_bucket(&mut table, now);

        // A disconnected candidate never becomes pending.
        assert_eq!(
            table.insert_or_update(&key(256, 99), 0, DISCONNECTED, now),
            InsertResult::Failed(FailureReason::BucketFull)
        );
        assert_eq!(
            table.insert_or_update(&key(256, 100), 7, CONNECTED, now),
            InsertResult::Pending { disconnected: key(256, 0) }
        );
        // Only one node can be pending.
        let key_256_101 = key(256, 101);
        let Entry::Absent(entry) = table.entry(&key_256_101) else { panic!("absent") };
        assert_eq!(entry.insert(0, CONNECTED, now), BucketInsertResult::Full);
        // Offering the pending node again does not touch it.
        assert_eq!(
            table.insert_or_update(&key(256, 100), 8, CONNECTED, now),
            InsertResult::Failed(FailureReason::BucketFull)
        );
        assert!(!table.remove(&key(256, 100)));

        assert!(table.apply_pending(now + TIMEOUT - Duration::from_secs(1)).is_empty());
        let key_256_100 = key(256, 100);
        let Entry::Pending(entry, status) = table.entry(&key_256_100) else { panic!("pending") };
        assert_eq!((*entry.value(), status), (7, CONNECTED));

        assert_eq!(
            table.apply_pending(now + TIMEOUT),
            [AppliedPending {
                inserted: key(256, 100),
                evicted: Some(Node { key: key(256, 0), value: 0, status: DISCONNECTED }),
            }]
        );
        assert!(matches!(table.entry(&key(256, 100)), Entry::Present(_, CONNECTED)));
        assert!(table.apply_pending(now + TIMEOUT).is_empty());
        assert_eq!(bucket_keys(&table, &key(256, 0)).last(), Some(&100));
        assert_eq!(table.get_bucket(&key(256, 0)).unwrap().num_connected(), MAX_NODES_PER_BUCKET);
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn only_apply_pending_applies_a_due_pending_node() {
        let now = Instant::now();
        let mut table = table(MAX_NODES_PER_BUCKET);
        full_bucket(&mut table, now);
        assert!(matches!(
            table.insert_or_update(&key(256, 100), 0, CONNECTED, now),
            InsertResult::Pending { .. }
        ));
        let key_100 = key(256, 100);
        let still_pending = |table: &mut Table| {
            assert!(matches!(table.entry(&key_100), Entry::Pending(..)));
            assert_eq!(bucket_keys(table, &key_100).first(), Some(&0));
        };

        // Reads cannot apply the node, and a mutation at a time it is due does not either.
        assert_eq!(table.closest_values(&key_100).count(), MAX_NODES_PER_BUCKET);
        still_pending(&mut table);
        assert_eq!(table.nodes_by_distances(&[256], MAX_NODES_PER_BUCKET).len(), 15);
        still_pending(&mut table);
        assert_eq!(
            table.insert_or_update(&key(256, 1), 1, CONNECTED, now + TIMEOUT),
            InsertResult::ValueUpdated
        );
        still_pending(&mut table);

        assert_eq!(table.apply_pending(now + TIMEOUT).len(), 1);
        assert!(matches!(table.entry(&key_100), Entry::Present(..)));
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn pending_node_dropped_when_member_reconnects() {
        let now = Instant::now();
        let mut table = table(MAX_NODES_PER_BUCKET);
        full_bucket(&mut table, now);
        // A second disconnected member that the pending node could still replace.
        assert_eq!(
            table.update_node_status(&key(256, 1), ConnectionState::Disconnected, None),
            UpdateResult::Updated
        );
        assert!(matches!(
            table.insert_or_update(&key(256, 100), 0, CONNECTED, now),
            InsertResult::Pending { .. }
        ));
        assert_eq!(
            table.update_node_status(&key(256, 0), ConnectionState::Connected, None),
            UpdateResult::UpdatedAndPromoted
        );
        assert!(table.apply_pending(now + TIMEOUT).is_empty());
        assert!(matches!(table.entry(&key(256, 100)), Entry::Absent(_)));
        let bucket = table.get_bucket(&key(256, 0)).unwrap();
        assert_eq!(bucket.num_entries() - bucket.num_connected(), 1);
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn pending_node_dropped_when_all_members_connected() {
        let now = Instant::now();
        let mut table = table(MAX_NODES_PER_BUCKET);
        full_bucket(&mut table, now);
        assert!(matches!(
            table.insert_or_update(&key(256, 100), 0, CONNECTED, now),
            InsertResult::Pending { .. }
        ));
        // The only disconnected member leaves and a connected node takes its slot.
        assert!(table.remove(&key(256, 0)));
        assert_eq!(
            table.insert_or_update(&key(256, 50), 0, CONNECTED, now),
            InsertResult::Inserted
        );
        assert!(table.apply_pending(now + TIMEOUT).is_empty());
        assert!(matches!(table.entry(&key(256, 100)), Entry::Absent(_)));
        assert_eq!(table.get_bucket(&key(256, 0)).unwrap().num_connected(), MAX_NODES_PER_BUCKET);
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn pending_node_fills_free_slot_after_timeout() {
        let now = Instant::now();
        let mut table = table(MAX_NODES_PER_BUCKET);
        full_bucket(&mut table, now);
        assert!(matches!(
            table.insert_or_update(&key(256, 100), 0, CONNECTED, now),
            InsertResult::Pending { .. }
        ));
        assert!(table.remove(&key(256, 5)));
        let key_100 = key(256, 100);
        assert!(matches!(table.entry(&key_100), Entry::Pending(..)));
        assert_eq!(
            table.apply_pending(now + TIMEOUT),
            [AppliedPending { inserted: key_100.clone(), evicted: None }]
        );
        assert!(matches!(table.entry(&key_100), Entry::Present(..)));
        assert_eq!(table.get_bucket(&key(256, 0)).unwrap().num_entries(), MAX_NODES_PER_BUCKET);
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn pending_node_inserted_into_free_slot_when_offered_again() {
        let now = Instant::now();
        let mut table = table(MAX_NODES_PER_BUCKET);
        full_bucket(&mut table, now);
        assert!(matches!(
            table.insert_or_update(&key(256, 100), 0, CONNECTED, now),
            InsertResult::Pending { .. }
        ));
        assert!(table.remove(&key(256, 5)));
        assert_eq!(
            table.insert_or_update(&key(256, 100), 1, DISCONNECTED, now),
            InsertResult::Inserted
        );
        let key_100 = key(256, 100);
        let Entry::Present(entry, status) = table.entry(&key_100) else { panic!("present") };
        assert_eq!((*entry.value(), status), (1, DISCONNECTED));

        // The pending slot was cleared, so nothing is applied later.
        assert!(table.apply_pending(now + TIMEOUT).is_empty());
        assert!(matches!(table.entry(&key_100), Entry::Present(..)));
        assert_eq!(table.get_bucket(&key_100).unwrap().num_entries(), MAX_NODES_PER_BUCKET);
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn pending_entry_remove_and_update() {
        let now = Instant::now();
        let mut table = table(MAX_NODES_PER_BUCKET);
        full_bucket(&mut table, now);
        let key_256_100 = key(256, 100);
        let Entry::Absent(entry) = table.entry(&key_256_100) else { panic!("absent") };
        assert!(matches!(entry.insert(0, CONNECTED, now), BucketInsertResult::Pending { .. }));

        let key_256_100 = key(256, 100);
        let Entry::Pending(entry, _) = table.entry(&key_256_100) else { panic!("pending") };
        let mut entry = entry.update(INCOMING);
        *entry.value_mut() = 5;
        let key_256_100 = key(256, 100);
        let Entry::Pending(entry, status) = table.entry(&key_256_100) else { panic!("pending") };
        assert_eq!((*entry.value(), status), (5, INCOMING));
        entry.remove();

        assert!(table.apply_pending(now + TIMEOUT).is_empty());
        assert!(matches!(table.entry(&key(256, 100)), Entry::Absent(_)));
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn retain_drops_members_and_pending_nodes() {
        // Disconnected members `0` and `1`, connected members `2..16` and the pending node `100`.
        let full_bucket_with_pending = |now| {
            let mut table = table(MAX_NODES_PER_BUCKET);
            for n in 0..2 {
                assert_eq!(
                    table.insert_or_update(&key(256, n), 0, DISCONNECTED, now),
                    InsertResult::Inserted
                );
            }
            for n in 2..MAX_NODES_PER_BUCKET as u8 {
                assert_eq!(
                    table.insert_or_update(&key(256, n), 0, CONNECTED, now),
                    InsertResult::Inserted
                );
            }
            assert_eq!(
                table.insert_or_update(&key(256, 100), 0, CONNECTED, now),
                InsertResult::Pending { disconnected: key(256, 0) }
            );
            table
        };
        let now = Instant::now();
        let key_100 = key(256, 100);

        // Dropping a disconnected member, a connected member and the pending node leaves the
        // other members in order, and nothing is left to apply.
        let mut table = full_bucket_with_pending(now);
        table.retain(|node| !matches!(node.key.preimage()[31], 0 | 5 | 100));
        assert_eq!(bucket_keys(&table, &key_100), [1, 2, 3, 4, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]);
        assert_eq!(table.get_bucket(&key_100).unwrap().num_connected(), 13);
        assert!(matches!(table.entry(&key_100), Entry::Absent(_)));
        assert!(table.apply_pending(now + TIMEOUT).is_empty());
        assert_eq!(bucket_keys(&table, &key_100), [1, 2, 3, 4, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]);

        // Keeping the pending node while a member goes frees the slot it takes.
        let mut table = full_bucket_with_pending(now);
        table.retain(|node| node.key.preimage()[31] != 0);
        assert_eq!(table.get_bucket(&key_100).unwrap().num_entries(), MAX_NODES_PER_BUCKET - 1);
        assert!(matches!(table.entry(&key_100), Entry::Pending(..)));
        assert_eq!(
            table.apply_pending(now + TIMEOUT),
            [AppliedPending { inserted: key(256, 100), evicted: None }]
        );
        assert_eq!(
            bucket_keys(&table, &key_100),
            [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 100]
        );
        assert_eq!(table.get_bucket(&key_100).unwrap().num_connected(), 15);
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn incoming_limit() {
        let now = Instant::now();
        let mut table = table(2);
        for n in 0..2 {
            assert_eq!(
                table.insert_or_update(&key(256, n), 0, INCOMING, now),
                InsertResult::Inserted
            );
        }
        assert_eq!(
            table.insert_or_update(&key(256, 2), 0, INCOMING, now),
            InsertResult::Failed(FailureReason::TooManyIncoming)
        );
        // Outgoing and disconnected incoming nodes do not count.
        assert_eq!(table.insert_or_update(&key(256, 3), 0, CONNECTED, now), InsertResult::Inserted);
        let disconnected_incoming =
            status(ConnectionState::Disconnected, ConnectionDirection::Incoming);
        assert_eq!(
            table.insert_or_update(&key(256, 4), 0, disconnected_incoming, now),
            InsertResult::Inserted
        );
        // Connecting an incoming node beyond the limit removes it.
        assert_eq!(
            table.update_node_status(&key(256, 4), ConnectionState::Connected, None),
            UpdateResult::Failed(FailureReason::TooManyIncoming)
        );
        assert!(matches!(table.entry(&key(256, 4)), Entry::Absent(_)));
        let key_256_3 = key(256, 3);
        let Entry::Present(entry, _) = table.entry(&key_256_3) else { panic!("present") };
        assert_eq!(
            entry
                .update(ConnectionState::Connected, Some(ConnectionDirection::Incoming))
                .unwrap_err(),
            FailureReason::TooManyIncoming
        );
        assert_eq!(bucket_keys(&table, &key(256, 0)), [0, 1]);
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn closest_matches_full_scan() {
        let now = Instant::now();
        let mut table = table(MAX_NODES_PER_BUCKET);
        for log2 in [9, 10, 200, 255, 256] {
            for n in 0..20 {
                let _ = table.insert_or_update(&key(log2, n * 7), u32::from(n), CONNECTED, now);
            }
        }
        let mut hash = [0; 32];
        hash[31] = 1;
        let bucket_zero = Key::new_raw(hash, hash);
        assert_eq!(table.insert_or_update(&bucket_zero, 0, CONNECTED, now), InsertResult::Inserted);

        let mut all = table.iter_ref().map(|entry| entry.node.key.clone()).collect::<Vec<_>>();
        for target in
            [key(10, 3), key(256, 255), key(200, 1), bucket_zero.clone(), table.local_key.clone()]
        {
            all.sort_by_key(|key| key.distance(&target));
            let values = table.closest_values(&target).map(|value| value.key).collect::<Vec<_>>();
            assert_eq!(values, all);
        }
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn nodes_by_distances_returns_connected_nodes() {
        let now = Instant::now();
        let mut table = table(MAX_NODES_PER_BUCKET);
        for n in 0..4 {
            let _ = table.insert_or_update(&key(256, n), 0, CONNECTED, now);
            let _ = table.insert_or_update(&key(255, n), 0, CONNECTED, now);
            let _ = table.insert_or_update(&key(254, n), 0, DISCONNECTED, now);
        }
        let ids = |table: &Table, distances: &[u64], max| {
            table
                .nodes_by_distances(distances, max)
                .iter()
                .map(|entry| {
                    (
                        entry.node.key.log2_distance(&Key::new_raw((), [0; 32])),
                        entry.node.key.preimage()[31],
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            ids(&table, &[255, 0, 257, 254, 256, 255], 16),
            [255, 255, 255, 255, 256, 256, 256, 256]
                .into_iter()
                .zip([0, 1, 2, 3, 0, 1, 2, 3])
                .map(|(d, n)| (Some(d), n))
                .collect::<Vec<_>>()
        );
        assert_eq!(ids(&table, &[256, 255], 3).len(), 3);
        assert!(ids(&table, &[254, u64::MAX], 16).is_empty());
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn table_and_iterators_are_send_sync() {
        const fn assert_send_sync<T: Send + Sync>(_: &T) {}
        let table = KBucketsTable::<[u8; 32], u32>::new(
            Key::new_raw([0; 32], [0; 32]),
            TIMEOUT,
            MAX_NODES_PER_BUCKET,
        );
        assert_send_sync(&table);
        let target = key(256, 0);
        assert_send_sync(&table.iter_ref());
        assert_send_sync(&table.closest_values(&target));
    }

    /// An operation of the property test.
    #[derive(Clone, Debug)]
    enum Op {
        Insert { key: (usize, u8), value: u32, connected: bool, incoming: bool },
        EntryInsert { key: (usize, u8), connected: bool, incoming: bool },
        UpdateStatus { key: (usize, u8), connected: bool, incoming: Option<bool> },
        UpdateValue { key: (usize, u8), value: u32 },
        Remove { key: (usize, u8) },
        Advance { secs: u64 },
        Closest { target: [u8; 32] },
        ByDistances { distances: Vec<u64>, max: usize },
    }

    fn op() -> impl Strategy<Value = Op> {
        // Two buckets with a few more ids than fit, so buckets fill up and keys repeat.
        let key = (255usize..=256, 0u8..24);
        prop_oneof![
            8 => (key.clone(), 0u32..3, any::<bool>(), any::<bool>()).prop_map(
                |(key, value, connected, incoming)| Op::Insert { key, value, connected, incoming }
            ),
            4 => (key.clone(), any::<bool>(), any::<bool>()).prop_map(|(key, connected, incoming)| {
                Op::EntryInsert { key, connected, incoming }
            }),
            4 => (key.clone(), any::<bool>(), any::<Option<bool>>()).prop_map(
                |(key, connected, incoming)| Op::UpdateStatus { key, connected, incoming }
            ),
            1 => (key.clone(), 0u32..3).prop_map(|(key, value)| Op::UpdateValue { key, value }),
            1 => key.prop_map(|key| Op::Remove { key }),
            2 => (0u64..=12).prop_map(|secs| Op::Advance { secs }),
            1 => any::<[u8; 32]>().prop_map(|target| Op::Closest { target }),
            1 => (vec(250u64..=258, 0..6), 0usize..40)
                .prop_map(|(distances, max)| Op::ByDistances { distances, max }),
        ]
    }

    fn node_status(connected: bool, incoming: bool) -> NodeStatus {
        NodeStatus {
            state: if connected {
                ConnectionState::Connected
            } else {
                ConnectionState::Disconnected
            },
            direction: if incoming {
                ConnectionDirection::Incoming
            } else {
                ConnectionDirection::Outgoing
            },
        }
    }

    fn check_invariants(table: &Table, max_incoming: usize) -> Result<(), TestCaseError> {
        let mut seen = HashSet::new();
        for (index, bucket) in table.buckets_iter().enumerate() {
            prop_assert!(bucket.num_entries() <= MAX_NODES_PER_BUCKET);
            let statuses = bucket.iter().map(|node| node.status).collect::<Vec<_>>();
            prop_assert!(
                statuses.is_sorted_by_key(|status| status.is_connected()),
                "connected node before a disconnected one: {statuses:?}"
            );
            prop_assert_eq!(
                bucket.num_connected(),
                statuses.iter().filter(|status| status.is_connected()).count()
            );
            prop_assert!(
                statuses
                    .iter()
                    .filter(|status| status.is_connected() && status.is_incoming())
                    .count() <=
                    max_incoming
            );
            for node in bucket.iter() {
                prop_assert_eq!(table.get_index(&node.key), Some(index));
                prop_assert!(seen.insert(node.key.clone()), "duplicate node");
                prop_assert!(bucket.get(&node.key).is_some());
            }
            if let Some(pending) = &bucket.pending {
                prop_assert_eq!(table.get_index(&pending.node.key), Some(index));
                prop_assert!(bucket.get(&pending.node.key).is_none(), "pending node is a member");
            }
        }
        Ok(())
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn random_operations_keep_invariants() {
        const MAX_INCOMING: usize = 4;
        let start = Instant::now();
        let mut runner = TestRunner::new(Config { cases: 256, ..Config::default() });
        runner
            .run(&vec(op(), 1..400), |ops| {
                let mut table = table(MAX_INCOMING);
                let mut elapsed = Duration::ZERO;
                // When each key was last reported pending.
                let mut pending_since = HashMap::new();
                for op in ops {
                    let now = start + elapsed;
                    match op {
                        Op::Insert { key: (log2, n), value, connected, incoming } => {
                            let key = key(log2, n);
                            let result = table.insert_or_update(
                                &key,
                                value,
                                node_status(connected, incoming),
                                now,
                            );
                            if let InsertResult::Pending { disconnected } = &result {
                                prop_assert!(connected);
                                prop_assert!(!table
                                    .get_bucket(disconnected)
                                    .unwrap()
                                    .get(disconnected)
                                    .unwrap()
                                    .status
                                    .is_connected());
                                pending_since.insert(key, now);
                            }
                        }
                        Op::EntryInsert { key: (log2, n), connected, incoming } => {
                            let key = key(log2, n);
                            if let Entry::Absent(entry) = table.entry(&key) &&
                                let BucketInsertResult::Pending { .. } =
                                    entry.insert(0, node_status(connected, incoming), now)
                            {
                                pending_since.insert(key, now);
                            }
                        }
                        Op::UpdateStatus { key: (log2, n), connected, incoming } => {
                            let status = node_status(connected, incoming.unwrap_or_default());
                            let _ = table.update_node_status(
                                &key(log2, n),
                                status.state,
                                incoming.map(|_| status.direction),
                            );
                        }
                        Op::UpdateValue { key: (log2, n), value } => {
                            let _ = table.update_node(&key(log2, n), value, None);
                        }
                        Op::Remove { key: (log2, n) } => {
                            let _ = table.remove(&key(log2, n));
                        }
                        Op::Advance { secs } => {
                            elapsed += Duration::from_secs(secs);
                            let now = start + elapsed;
                            for applied in table.apply_pending(now) {
                                let since = pending_since.get(&applied.inserted).copied();
                                prop_assert!(
                                    since.is_some_and(|since| since + TIMEOUT <= now),
                                    "pending node applied before its timeout"
                                );
                                if let Some(evicted) = &applied.evicted {
                                    prop_assert!(!evicted.status.is_connected());
                                }
                            }
                        }
                        Op::Closest { target } => {
                            let target = Key::new_raw(target, target);
                            let distances = table
                                .closest_values(&target)
                                .map(|closest| closest.key.distance(&target))
                                .collect::<Vec<_>>();
                            prop_assert!(
                                distances.is_sorted_by(|a, b| a < b),
                                "not strictly sorted"
                            );
                            prop_assert_eq!(distances.len(), table.iter_ref().count());
                        }
                        Op::ByDistances { distances, max } => {
                            let local = table.local_key.clone();
                            let nodes = table.nodes_by_distances(&distances, max);
                            prop_assert!(nodes.len() <= max);
                            for node in nodes {
                                prop_assert!(node.status.is_connected());
                                let log2 = node.node.key.log2_distance(&local).unwrap();
                                prop_assert!(distances.contains(&log2));
                            }
                        }
                    }
                    check_invariants(&table, MAX_INCOMING)?;
                }
                Ok(())
            })
            .unwrap();
    }
}
