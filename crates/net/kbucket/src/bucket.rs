// Copyright 2019 Parity Technologies (UK) Ltd.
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

//! A single k-bucket of the routing table.

use crate::Key;
use reth_concurrency::sync::time::Instant;
use std::time::Duration;

/// Maximum number of nodes in a bucket, the Kademlia `k` parameter.
pub const MAX_NODES_PER_BUCKET: usize = 16;

/// A bucket holding up to [`MAX_NODES_PER_BUCKET`] nodes at the same log2 distance from the local
/// key, plus at most one node waiting to replace a disconnected member.
///
/// Nodes are ordered with all disconnected nodes first, then connected nodes from least- to
/// most-recently connected. Changing a node's state moves it to the most recent end of its new
/// region.
#[derive(Clone, Debug)]
pub struct KBucket<TNodeId, TVal> {
    /// The members of the bucket, `nodes[..first_connected]` are disconnected.
    nodes: Vec<Node<TNodeId, TVal>>,
    /// Index of the first connected node, equal to `nodes.len()` if none is connected.
    first_connected: usize,
    /// A connected node waiting to replace the least-recently connected disconnected member.
    pub(crate) pending: Option<PendingNode<TNodeId, TVal>>,
    /// How long a pending node waits before it may replace a member.
    pending_timeout: Duration,
    /// Maximum number of connected incoming nodes in the bucket.
    max_incoming: usize,
}

impl<TNodeId, TVal> KBucket<TNodeId, TVal> {
    pub(crate) const fn new(pending_timeout: Duration, max_incoming: usize) -> Self {
        Self { nodes: Vec::new(), first_connected: 0, pending: None, pending_timeout, max_incoming }
    }

    /// Returns the number of nodes in the bucket, excluding the pending node.
    pub const fn num_entries(&self) -> usize {
        self.nodes.len()
    }

    /// Returns the number of connected nodes in the bucket.
    pub const fn num_connected(&self) -> usize {
        self.nodes.len() - self.first_connected
    }

    /// Returns the node with the given key, if it is a member of the bucket.
    ///
    /// The pending node is not a member.
    pub fn get(&self, key: &Key<TNodeId>) -> Option<&Node<TNodeId, TVal>> {
        self.nodes.iter().find(|node| &node.key == key)
    }

    /// Returns an iterator over the members of the bucket in bucket order: disconnected nodes
    /// first, then connected nodes from least- to most-recently connected.
    pub fn iter(&self) -> impl Iterator<Item = &Node<TNodeId, TVal>> {
        self.nodes.iter()
    }

    pub(crate) fn nodes(&self) -> &[Node<TNodeId, TVal>] {
        &self.nodes
    }

    pub(crate) fn node_mut(&mut self, pos: usize) -> &mut Node<TNodeId, TVal> {
        &mut self.nodes[pos]
    }

    pub(crate) fn position(&self, key: &Key<TNodeId>) -> Option<usize> {
        self.nodes.iter().position(|node| &node.key == key)
    }

    /// Returns the pending node if it has the given key.
    pub(crate) fn pending_mut(&mut self, key: &Key<TNodeId>) -> Option<&mut Node<TNodeId, TVal>> {
        self.pending.as_mut().map(|pending| &mut pending.node).filter(|node| &node.key == key)
    }

    /// Inserts a node that is not a member of the bucket.
    ///
    /// A connected node that finds the bucket full becomes the pending node if the bucket has a
    /// disconnected member and no pending node yet, and may replace that member once
    /// `pending_timeout` has elapsed after `now`.
    pub(crate) fn insert(
        &mut self,
        node: Node<TNodeId, TVal>,
        now: Instant,
    ) -> BucketInsertResult<TNodeId>
    where
        TNodeId: Clone,
    {
        if self.position(&node.key).is_some() {
            return BucketInsertResult::NodeExists
        }
        if node.status.is_connected() && node.status.is_incoming() && self.is_max_incoming() {
            return BucketInsertResult::TooManyIncoming
        }
        if self.nodes.len() < MAX_NODES_PER_BUCKET {
            self.place(node);
            return BucketInsertResult::Inserted
        }
        if !node.status.is_connected() || self.first_connected == 0 || self.pending.is_some() {
            return BucketInsertResult::Full
        }
        let disconnected = self.nodes[0].key.clone();
        self.pending = Some(PendingNode { node, replace_at: now + self.pending_timeout });
        BucketInsertResult::Pending { disconnected }
    }

    /// Moves the pending node into the bucket if its timeout has elapsed at `now`.
    ///
    /// A pending node fills a free slot. In a full bucket it evicts the least-recently connected
    /// member, which must be disconnected; if every member is connected the pending node is
    /// dropped instead. A pending node that would exceed the incoming limit is dropped as well.
    pub(crate) fn apply_pending(&mut self, now: Instant) -> Option<AppliedPending<TNodeId, TVal>>
    where
        TNodeId: Clone,
    {
        if self.pending.as_ref()?.replace_at > now {
            return None
        }
        let node = self.pending.take()?.node;
        if node.status.is_connected() && node.status.is_incoming() && self.is_max_incoming() {
            return None
        }
        let evicted = if self.nodes.len() < MAX_NODES_PER_BUCKET {
            None
        } else if self.first_connected == 0 {
            return None
        } else {
            Some(self.remove_at(0))
        };
        let inserted = node.key.clone();
        self.place(node);
        Some(AppliedPending { inserted, evicted })
    }

    /// Updates the status of the member at `pos` and moves it to the most recent end of its new
    /// region, returning its new position.
    ///
    /// If the update would exceed the incoming limit the node is removed from the bucket.
    pub(crate) fn update_status_at(
        &mut self,
        pos: usize,
        state: ConnectionState,
        direction: Option<ConnectionDirection>,
    ) -> Result<(usize, UpdateResult), FailureReason> {
        let mut node = self.remove_at(pos);
        let old = node.status;
        node.status.state = state;
        if let Some(direction) = direction {
            node.status.direction = direction;
        }
        // The member the pending node would replace proved it is alive. The bucket reads no
        // clock, so a pending node that is due but not applied yet is dropped as well.
        if pos == 0 && node.status.is_connected() {
            self.pending = None;
        }
        if node.status.is_connected() && node.status.is_incoming() && self.is_max_incoming() {
            return Err(FailureReason::TooManyIncoming)
        }
        let result = if old == node.status {
            UpdateResult::NotModified
        } else if !old.is_connected() && node.status.is_connected() {
            UpdateResult::UpdatedAndPromoted
        } else {
            UpdateResult::Updated
        };
        Ok((self.place(node), result))
    }

    /// Updates the status of the member or pending node with the given key.
    pub(crate) fn update_status(
        &mut self,
        key: &Key<TNodeId>,
        state: ConnectionState,
        direction: Option<ConnectionDirection>,
    ) -> UpdateResult {
        if let Some(pos) = self.position(key) {
            return match self.update_status_at(pos, state, direction) {
                Ok((_, result)) => result,
                Err(reason) => UpdateResult::Failed(reason),
            }
        }
        let Some(pending) = self.pending_mut(key) else {
            return UpdateResult::Failed(FailureReason::KeyNonExistent)
        };
        pending.status.state = state;
        if let Some(direction) = direction {
            pending.status.direction = direction;
        }
        UpdateResult::UpdatedPending
    }

    /// Replaces the value of the member or pending node with the given key without moving it.
    pub(crate) fn update_value(&mut self, key: &Key<TNodeId>, value: TVal) -> UpdateResult
    where
        TVal: PartialEq,
    {
        if let Some(pos) = self.position(key) {
            let node = &mut self.nodes[pos];
            if node.value == value {
                return UpdateResult::NotModified
            }
            node.value = value;
            return UpdateResult::Updated
        }
        let Some(pending) = self.pending_mut(key) else {
            return UpdateResult::Failed(FailureReason::KeyNonExistent)
        };
        pending.value = value;
        UpdateResult::UpdatedPending
    }

    pub(crate) fn remove_at(&mut self, pos: usize) -> Node<TNodeId, TVal> {
        if pos < self.first_connected {
            self.first_connected -= 1;
        }
        self.nodes.remove(pos)
    }

    /// Keeps only the members and the pending node for which `keep` returns `true`.
    pub(crate) fn retain(&mut self, mut keep: impl FnMut(&Node<TNodeId, TVal>) -> bool) {
        for pos in (0..self.nodes.len()).rev() {
            if !keep(&self.nodes[pos]) {
                self.remove_at(pos);
            }
        }
        if self.pending.as_ref().is_some_and(|pending| !keep(&pending.node)) {
            self.pending = None;
        }
    }

    /// Places a node with room in the bucket at the most recent end of its status region and
    /// returns its position.
    fn place(&mut self, node: Node<TNodeId, TVal>) -> usize {
        // A key can only be a member or pending, never both.
        if self.pending.as_ref().is_some_and(|pending| pending.node.key == node.key) {
            self.pending = None;
        }
        if node.status.is_connected() {
            self.nodes.push(node);
            self.nodes.len() - 1
        } else {
            let pos = self.first_connected;
            self.nodes.insert(pos, node);
            self.first_connected += 1;
            pos
        }
    }

    fn is_max_incoming(&self) -> bool {
        self.nodes[self.first_connected..].iter().filter(|node| node.status.is_incoming()).count() >=
            self.max_incoming
    }
}

/// A node in the routing table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Node<TNodeId, TVal> {
    /// The key of the node.
    pub key: Key<TNodeId>,
    /// The value associated with the node.
    pub value: TVal,
    /// The connection status of the node.
    pub status: NodeStatus,
}

/// A node waiting to be inserted into a full bucket.
#[derive(Clone, Debug)]
pub(crate) struct PendingNode<TNodeId, TVal> {
    pub(crate) node: Node<TNodeId, TVal>,
    /// The instant from which the node may replace a disconnected member.
    replace_at: Instant,
}

/// The connection status of a node, which determines its position in a bucket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NodeStatus {
    /// The direction of the last connection, also kept while disconnected.
    pub direction: ConnectionDirection,
    /// Whether the node is connected.
    pub state: ConnectionState,
}

impl NodeStatus {
    /// Returns `true` if the node is connected.
    pub const fn is_connected(&self) -> bool {
        matches!(self.state, ConnectionState::Connected)
    }

    /// Returns `true` if the node's last connection was incoming.
    pub const fn is_incoming(&self) -> bool {
        matches!(self.direction, ConnectionDirection::Incoming)
    }
}

/// Whether a node is connected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionState {
    /// The node is connected.
    Connected,
    /// The node is disconnected.
    Disconnected,
}

/// The direction of a connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionDirection {
    /// The remote node contacted us.
    Incoming,
    /// We contacted the remote node.
    Outgoing,
}

/// A pending node that was moved into its bucket, returned by
/// [`KBucketsTable::apply_pending`](crate::KBucketsTable::apply_pending).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppliedPending<TNodeId, TVal> {
    /// The key of the inserted node.
    pub inserted: Key<TNodeId>,
    /// The member that was evicted to make room, `None` if the bucket had room.
    pub evicted: Option<Node<TNodeId, TVal>>,
}

/// The result of inserting a node into a bucket.
#[must_use]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BucketInsertResult<TNodeId> {
    /// The node was inserted.
    Inserted,
    /// The bucket is full and the node is now its pending node. It enters the bucket only through
    /// [`KBucketsTable::apply_pending`](crate::KBucketsTable::apply_pending) once its timeout has
    /// elapsed.
    Pending {
        /// The least-recently connected disconnected member the pending node will replace.
        ///
        /// Updating it to connected before the pending node is applied keeps it and drops the
        /// pending node, even if the timeout has elapsed by then.
        disconnected: Key<TNodeId>,
    },
    /// The bucket is full and the node cannot become pending: it is disconnected, every member is
    /// connected, or another node is already pending.
    Full,
    /// The bucket already holds the maximum number of connected incoming nodes.
    TooManyIncoming,
    /// The node is already a member of the bucket.
    NodeExists,
}

/// The result of updating a node.
#[must_use]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateResult {
    /// The node was updated.
    Updated,
    /// The node was updated and went from disconnected to connected.
    UpdatedAndPromoted,
    /// The pending node was updated.
    UpdatedPending,
    /// The update changed nothing.
    NotModified,
    /// The update failed. On [`FailureReason::TooManyIncoming`] the node was removed.
    Failed(FailureReason),
}

/// Why an insert or update failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureReason {
    /// The bucket already holds the maximum number of connected incoming nodes.
    TooManyIncoming,
    /// The key is neither a member nor the pending node of its bucket.
    KeyNonExistent,
    /// The bucket is full.
    BucketFull,
    /// The key is the local key.
    InvalidSelfUpdate,
}
