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

//! Entry API for inspecting and modifying a single key of the routing table.

use crate::{
    bucket::PendingNode, BucketInsertResult, ConnectionDirection, ConnectionState, FailureReason,
    KBucket, Key, Node, NodeStatus,
};
use reth_concurrency::sync::time::Instant;

/// The state of a key in the routing table, returned by
/// [`KBucketsTable::entry`](crate::KBucketsTable::entry).
#[derive(Debug)]
pub enum Entry<'a, TNodeId, TVal> {
    /// The key is a member of its bucket.
    Present(PresentEntry<'a, TNodeId, TVal>, NodeStatus),
    /// The key is the pending node of its full bucket.
    Pending(PendingEntry<'a, TNodeId, TVal>, NodeStatus),
    /// The key is not in the table.
    Absent(AbsentEntry<'a, TNodeId, TVal>),
    /// The key is the local key.
    SelfEntry,
}

impl<'a, TNodeId, TVal> Entry<'a, TNodeId, TVal> {
    pub(crate) fn new(bucket: &'a mut KBucket<TNodeId, TVal>, key: &'a Key<TNodeId>) -> Self {
        if let Some(pos) = bucket.position(key) {
            let status = bucket.nodes()[pos].status;
            return Self::Present(PresentEntry { bucket, pos }, status)
        }
        if let Some(pending) = &bucket.pending &&
            &pending.node.key == key
        {
            let status = pending.node.status;
            return Self::Pending(PendingEntry { slot: &mut bucket.pending }, status)
        }
        Self::Absent(AbsentEntry { bucket, key })
    }
}

/// A key that is a member of its bucket.
#[derive(Debug)]
pub struct PresentEntry<'a, TNodeId, TVal> {
    bucket: &'a mut KBucket<TNodeId, TVal>,
    /// Position of the node in the bucket, valid while the bucket is borrowed.
    pos: usize,
}

impl<TNodeId, TVal> PresentEntry<'_, TNodeId, TVal> {
    /// Returns the value of the node.
    pub fn value(&self) -> &TVal {
        &self.bucket.nodes()[self.pos].value
    }

    /// Returns the value of the node mutably.
    pub fn value_mut(&mut self) -> &mut TVal {
        &mut self.bucket.node_mut(self.pos).value
    }

    /// Updates the connection state and, if given, the direction of the node, moving it to the
    /// most recent end of its new region.
    ///
    /// Fails with [`FailureReason::TooManyIncoming`] and removes the node if the update would
    /// exceed the bucket's incoming limit.
    pub fn update(
        self,
        state: ConnectionState,
        direction: Option<ConnectionDirection>,
    ) -> Result<Self, FailureReason> {
        let (pos, _) = self.bucket.update_status_at(self.pos, state, direction)?;
        Ok(Self { bucket: self.bucket, pos })
    }
}

/// A key that is the pending node of its bucket.
#[derive(Debug)]
pub struct PendingEntry<'a, TNodeId, TVal> {
    /// The bucket's pending slot, `Some` for the whole lifetime of the entry.
    slot: &'a mut Option<PendingNode<TNodeId, TVal>>,
}

impl<TNodeId, TVal> PendingEntry<'_, TNodeId, TVal> {
    /// Returns the value of the pending node.
    pub fn value(&self) -> &TVal {
        match &*self.slot {
            Some(pending) => &pending.node.value,
            None => unreachable!("pending entry outlived its pending node"),
        }
    }

    /// Returns the value of the pending node mutably.
    pub fn value_mut(&mut self) -> &mut TVal {
        match self.slot {
            Some(pending) => &mut pending.node.value,
            None => unreachable!("pending entry outlived its pending node"),
        }
    }

    /// Replaces the status of the pending node.
    pub const fn update(self, status: NodeStatus) -> Self {
        if let Some(pending) = self.slot.as_mut() {
            pending.node.status = status;
        }
        self
    }

    /// Removes the pending node, so it never enters the bucket.
    pub fn remove(self) {
        *self.slot = None;
    }
}

/// A key that is not in the table and is not the local key.
#[derive(Debug)]
pub struct AbsentEntry<'a, TNodeId, TVal> {
    bucket: &'a mut KBucket<TNodeId, TVal>,
    key: &'a Key<TNodeId>,
}

impl<TNodeId: Clone, TVal> AbsentEntry<'_, TNodeId, TVal> {
    /// Inserts the node into its bucket at `now`, see [`BucketInsertResult`] for the outcomes.
    ///
    /// `now` only matters if the node becomes pending: it may replace a member from
    /// `now + pending_timeout` on.
    pub fn insert(
        self,
        value: TVal,
        status: NodeStatus,
        now: Instant,
    ) -> BucketInsertResult<TNodeId> {
        self.bucket.insert(Node { key: self.key.clone(), value, status }, now)
    }
}
