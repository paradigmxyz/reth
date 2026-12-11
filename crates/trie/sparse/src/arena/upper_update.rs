//! The upper trie's leaf-update loop: each sorted update is forwarded to the revealed subtrie under
//! its path, applied in the upper arena, or handed back to the caller with a proof request.
//!
//! Verus proves the routing (`routed`): every update is handled exactly once, a run forwarded to
//! a subtrie is exactly the consecutive updates under the subtrie's path, taken subtries hold
//! disjoint runs, and only a deferred update's value is touched. What happens inside the arenas
//! (seeking, upserting and removing leaves, wrapping and unwrapping subtries) sits behind the
//! helpers below, which promise Verus nothing, so the proof rests on the loop's own bookkeeping.
//! The leaf changes those helpers make go through `upsert_leaf_at` and `remove_leaf_at`, which are
//! proved on the upper arena in their own right (see the `verus` module).
//! The loop's termination is not proved: a run is nonempty only because
//! [`ArenaCursor::seek`] leaves the cursor on the update's path, which Verus proves on any arena
//! keeping the leaf-update invariant, but the loop does not carry that invariant across the
//! opaque helpers.

use super::{
    blinded_proof_parent,
    cursor::{ArenaCursor, SeekResult},
    split_needs_proof, ArenaParallelSparseTrie, ArenaRequiredProof, ArenaSparseNode,
    ArenaSparseSubtrie, Index, RemoveLeafResult, UpsertLeafResult, TRACE_TARGET,
};
#[cfg(all(feature = "fuzz", reth_sparse_trie_coverage))]
use super::observe_proof_target;
use super::has_blinded_branch;
use crate::LeafUpdate;
use alloc::{boxed::Box, vec::Vec};
use alloy_primitives::{map::B256Map, B256};
use core::{mem, ops::Range};
use reth_trie_common::{Nibbles, ProofV2TargetParent};
#[cfg(not(verus_keep_ghost))]
use tracing::trace;
#[cfg(verus_keep_ghost)]
use {
    crate::verus::{lemma_cpl, trace},
    alloy_trie::verus::rlp::nibbles,
    super::update_proofs::update_path_ok,
    vstd::prelude::*,
};

/// A sorted leaf update: its key, the key's nibble path and the update.
pub(super) type SortedUpdate = (B256, Nibbles, LeafUpdate);

/// A subtrie taken out of the upper arena for parallel processing: its upper arena slot, the
/// subtrie, and the range of sorted updates it gets.
pub(super) type TakenSubtrie = (Index, Box<ArenaSparseSubtrie>, Range<usize>);

/// What seeking one sorted update in the upper arena found.
#[cfg_attr(verus_keep_ghost, verus_verify)]
pub(super) enum UpperSeek {
    /// The path reaches a blinded node, or a split would need a blinded branch revealed: request
    /// a proof with this key and parent, and defer the update.
    NeedsProof(B256, ProofV2TargetParent),
    /// The path reaches the revealed subtrie at `index`, whose path is `path`.
    Subtrie { index: Index, path: Nibbles },
    /// Apply the update in the upper arena, given this seek result.
    Upper(SeekResult),
}

#[cfg(verus_keep_ghost)]
verus! {

broadcast use alloy_trie::verus::rlp::axiom_nibbles;

/// How the upper update loop handled one sorted update.
pub(super) enum Route {
    /// It requested a proof and put the update back into the caller's map.
    Deferred,
    /// It applied the update in the upper arena, or found nothing to do there.
    Upper,
    /// It forwarded the run `start..end`, which holds the update, to the subtrie at `slot`
    /// whose path is `path`: inline, or, when `taken`, by taking the subtrie out for
    /// parallel processing.
    Forwarded { start: int, end: int, path: Seq<u8>, slot: nat, taken: bool },
}

/// `p` starts with `q`.
pub(super) open spec fn has_prefix_spec(p: Seq<u8>, q: Seq<u8>) -> bool {
    q.len() <= p.len() && p.take(q.len() as int) == q
}

/// The updates `start..end` of `s` are the consecutive updates from `start` whose
/// paths start with `path`: all of them do, and the next one does not.
pub(super) open spec fn prefix_run(s: Seq<SortedUpdate>, start: int, end: int, path: Seq<u8>) -> bool {
    &&& 0 <= start <= end <= s.len()
    &&& forall|j: int| start <= j < end ==> has_prefix_spec(nibbles(#[trigger] s[j].1), path)
    &&& end < s.len() ==> !has_prefix_spec(nibbles(s[end].1), path)
}

/// `t` holds the subtrie at `slot`, taken with the updates `start..end`.
pub(super) open spec fn taken_run(t: Seq<TakenSubtrie>, slot: nat, start: int, end: int) -> bool {
    exists|k: int| 0 <= k < t.len() && (#[trigger] t[k]).0.slot() == slot
        && t[k].2.start == start && t[k].2.end == end
}

/// What the route `r[i]` of update `i` says, for the sorted updates `s0` before the loop
/// and `s` after it, and the taken subtries `t`.
pub(super) open spec fn route_ok(
    s0: Seq<SortedUpdate>,
    s: Seq<SortedUpdate>,
    t: Seq<TakenSubtrie>,
    r: Seq<Route>,
    i: int,
) -> bool {
    match r[i] {
        Route::Deferred => true,
        Route::Upper => s[i] == s0[i],
        Route::Forwarded { start, end, path, slot, taken } => {
            &&& 0 <= start <= i < end <= r.len()
            &&& prefix_run(s, start, end, path)
            &&& forall|j: int| start <= j < end ==> #[trigger] r[j] == r[i]
            &&& s[i] == s0[i]
            &&& taken ==> taken_run(t, slot, start, end)
        },
    }
}

/// Taken subtrie `k` holds a run forwarded to it, or no updates.
pub(super) open spec fn taken_ok(t: Seq<TakenSubtrie>, r: Seq<Route>, k: int) -> bool {
    let range = t[k].2;
    &&& range.start <= range.end <= r.len()
    &&& range.start < range.end ==> (r[range.start as int] matches Route::Forwarded { start, end, slot, taken, .. }
        && start == range.start && end == range.end && slot == t[k].0.slot() && taken)
}

/// The upper update loop routed the first `u` sorted updates, each exactly once (`r[i]` for
/// update `i`), and left the rest alone. Keys and paths never change; taken subtries hold
/// disjoint runs, in order.
pub(super) open spec fn routed_upto(
    s0: Seq<SortedUpdate>,
    s: Seq<SortedUpdate>,
    t: Seq<TakenSubtrie>,
    r: Seq<Route>,
    u: int,
) -> bool {
    &&& s.len() == s0.len()
    &&& 0 <= u <= s.len()
    &&& r.len() == u
    &&& forall|i: int| 0 <= i < s.len() ==> (#[trigger] s[i]).0 == s0[i].0 && s[i].1 == s0[i].1
    &&& forall|i: int| u <= i < s.len() ==> #[trigger] s[i] == s0[i]
    &&& forall|i: int| 0 <= i < u ==> #[trigger] route_ok(s0, s, t, r, i)
    &&& forall|k: int| #![trigger taken_ok(t, r, k)] #![trigger t[k]]
        0 <= k < t.len() ==> taken_ok(t, r, k)
    &&& forall|k1: int, k2: int| 0 <= k1 < k2 < t.len() ==> (#[trigger] t[k1]).2.end <= (#[trigger] t[k2]).2.start
}

/// The upper update loop routed every sorted update exactly once.
pub(super) open spec fn routed(s0: Seq<SortedUpdate>, s: Seq<SortedUpdate>, t: Seq<TakenSubtrie>, r: Seq<Route>) -> bool {
    routed_upto(s0, s, t, r, s0.len() as int)
}

/// Routing the update at `u` to `x` (deferred, or applied upstairs leaving it as it was)
/// routes the first `u + 1`.
proof fn lemma_route_one(
    s0: Seq<SortedUpdate>,
    s: Seq<SortedUpdate>,
    s2: Seq<SortedUpdate>,
    t: Seq<TakenSubtrie>,
    r: Seq<Route>,
    u: int,
    x: Route,
)
    requires
        routed_upto(s0, s, t, r, u),
        u < s.len(),
        x is Deferred || x is Upper,
        s2.len() == s.len(),
        s2[u].0 == s[u].0 && s2[u].1 == s[u].1,
        x is Upper ==> s2[u] == s[u],
        forall|i: int| 0 <= i < s.len() && i != u ==> s2[i] == s[i],
    ensures
        routed_upto(s0, s2, t, r.push(x), u + 1),
{
    let r2 = r.push(x);
    assert forall|i: int| 0 <= i < s2.len() implies (#[trigger] s2[i]).0 == s0[i].0 && s2[i].1 == s0[i].1 by {
        assert(s[i].0 == s0[i].0);
    }
    assert forall|i: int| u + 1 <= i < s2.len() implies #[trigger] s2[i] == s0[i] by {
        assert(s[i] == s0[i]);
    }
    assert forall|i: int| 0 <= i < u + 1 implies #[trigger] route_ok(s0, s2, t, r2, i) by {
        if i == u {
            assert(s[u] == s0[u]);
        } else {
            assert(route_ok(s0, s, t, r, i));
            assert(r2[i] == r[i]);
            if let Route::Forwarded { start, end, path, slot, taken } = r[i] {
                assert forall|j: int| start <= j < end implies #[trigger] r2[j] == r2[i] by {
                    assert(r[j] == r[i]);
                }
                assert(prefix_run(s2, start, end, path)) by {
                    assert forall|j: int| start <= j < end implies has_prefix_spec(nibbles(#[trigger] s2[j].1), path) by {
                        assert(has_prefix_spec(nibbles(s[j].1), path));
                    }
                    if end < s.len() {
                        assert(s2[end].1 == s[end].1);
                    }
                }
            }
        }
    }
    assert forall|k: int| 0 <= k < t.len() implies #[trigger] taken_ok(t, r2, k) by {
        assert(taken_ok(t, r, k));
        if t[k].2.start < t[k].2.end {
            assert(r2[t[k].2.start as int] == r[t[k].2.start as int]);
        }
    }
}

/// The routes `r` followed by `n` copies of `x`.
pub(super) open spec fn extend_routes(r: Seq<Route>, n: int, x: Route) -> Seq<Route> {
    r + Seq::new(n as nat, |_j: int| x)
}

/// Forwarding the run `u..e` to the subtrie at `slot` with path `path`, inline or by
/// pushing it onto the taken subtries, routes the first `e`.
proof fn lemma_route_run(
    s0: Seq<SortedUpdate>,
    s: Seq<SortedUpdate>,
    t: Seq<TakenSubtrie>,
    t2: Seq<TakenSubtrie>,
    r: Seq<Route>,
    u: int,
    e: int,
    path: Seq<u8>,
    slot: nat,
    taken: bool,
)
    requires
        routed_upto(s0, s, t, r, u),
        prefix_run(s, u, e, path),
        taken ==> t2.len() == t.len() + 1 && t2.drop_last() == t && t2.last().0.slot() == slot
            && t2.last().2.start == u && t2.last().2.end == e,
        !taken ==> t2 == t,
    ensures
        routed_upto(s0, s, t2, extend_routes(r, e - u, Route::Forwarded { start: u, end: e, path, slot, taken }), e),
{
    let x = Route::Forwarded { start: u, end: e, path, slot, taken };
    let r2 = extend_routes(r, e - u, x);
    assert(r2.len() == e);
    assert forall|i: int| 0 <= i < r.len() implies #[trigger] r2[i] == r[i] by {}
    assert forall|i: int| u <= i < e implies #[trigger] r2[i] == x by {}
    assert forall|i: int| e <= i < s.len() implies #[trigger] s[i] == s0[i] by {}
    assert forall|i: int| 0 <= i < e implies #[trigger] route_ok(s0, s, t2, r2, i) by {
        if u <= i {
            assert(r2[i] == x);
            assert(s[i] == s0[i]);
            assert forall|j: int| u <= j < e implies #[trigger] r2[j] == r2[i] by {}
            if taken {
                assert(t2[t.len() as int] == t2.last());
                assert(taken_run(t2, slot, u, e));
            }
        } else {
            assert(route_ok(s0, s, t, r, i));
            assert(r2[i] == r[i]);
            if let Route::Forwarded { start, end, path: p, slot: sl, taken: tk } = r[i] {
                assert forall|j: int| start <= j < end implies #[trigger] r2[j] == r2[i] by {
                    assert(r[j] == r[i]);
                    assert(r2[j] == r[j]);
                }
                if tk {
                    assert(taken_run(t, sl, start, end));
                    let k = choose|k: int| 0 <= k < t.len() && (#[trigger] t[k]).0.slot() == sl
                        && t[k].2.start == start && t[k].2.end == end;
                    if taken {
                        assert(t2[k] == t2.drop_last()[k]);
                    }
                    assert(taken_run(t2, sl, start, end));
                }
            }
        }
    }
    assert forall|k: int| 0 <= k < t2.len() implies #[trigger] taken_ok(t2, r2, k) by {
        if k < t.len() {
            if taken {
                assert(t2[k] == t2.drop_last()[k]);
            }
            assert(taken_ok(t, r, k));
            if t[k].2.start < t[k].2.end {
                assert(r2[t[k].2.start as int] == r[t[k].2.start as int]);
            }
        } else {
            assert(t2[k] == t2.last());
            if u < e {
                assert(r2[u] == x);
            }
        }
    }
    assert forall|k1: int, k2: int| 0 <= k1 < k2 < t2.len() implies (#[trigger] t2[k1]).2.end <= (#[trigger] t2[k2]).2.start by {
        if taken {
            assert(t2[k1] == t2.drop_last()[k1]);
            assert(taken_ok(t, r, k1));
            if k2 < t.len() {
                assert(t2[k2] == t2.drop_last()[k2]);
            } else {
                assert(t2[k2] == t2.last());
            }
        }
    }
}

/// Deferring the run `u..e` routes the first `e`.
proof fn lemma_route_deferred(
    s0: Seq<SortedUpdate>,
    s: Seq<SortedUpdate>,
    t: Seq<TakenSubtrie>,
    r: Seq<Route>,
    u: int,
    e: int,
)
    requires
        routed_upto(s0, s, t, r, u),
        u <= e <= s.len(),
    ensures
        routed_upto(s0, s, t, extend_routes(r, e - u, Route::Deferred), e),
{
    let r2 = extend_routes(r, e - u, Route::Deferred);
    assert(r2.len() == e);
    assert forall|i: int| 0 <= i < r.len() implies #[trigger] r2[i] == r[i] by {}
    assert forall|i: int| u <= i < e implies #[trigger] r2[i] == Route::Deferred by {}
    assert forall|i: int| e <= i < s.len() implies #[trigger] s[i] == s0[i] by {}
    assert forall|i: int| 0 <= i < e implies #[trigger] route_ok(s0, s, t, r2, i) by {
        if i < u {
            assert(route_ok(s0, s, t, r, i));
            assert(r2[i] == r[i]);
            if let Route::Forwarded { start, end, .. } = r[i] {
                assert forall|j: int| start <= j < end implies #[trigger] r2[j] == r2[i] by {
                    assert(r[j] == r[i]);
                    assert(r2[j] == r[j]);
                }
            }
        } else {
            assert(r2[i] == Route::Deferred);
        }
    }
    assert forall|k: int| 0 <= k < t.len() implies #[trigger] taken_ok(t, r2, k) by {
        assert(taken_ok(t, r, k));
        if t[k].2.start < t[k].2.end {
            assert(r2[t[k].2.start as int] == r[t[k].2.start as int]);
        }
    }
}


/// `a` comes no later than `b` in lexicographic nibble order, where a path sorts before
/// every longer path it starts. This is the order of `Nibbles`.
pub(super) open spec fn lex_le(a: Seq<u8>, b: Seq<u8>) -> bool
    decreases a.len(),
{
    if a.len() == 0 {
        true
    } else if b.len() == 0 {
        false
    } else if a[0] != b[0] {
        a[0] < b[0]
    } else {
        lex_le(a.skip(1), b.skip(1))
    }
}

/// The sorted updates' paths are in lexicographic order.
pub(super) open spec fn paths_sorted(s: Seq<SortedUpdate>) -> bool {
    forall|i: int, j: int| 0 <= i < j < s.len()
        ==> lex_le(nibbles(#[trigger] s[i].1), nibbles(#[trigger] s[j].1))
}

/// No update after a forwarded run has the run's subtrie path, so the run holds every update from
/// its start on under that path: a subtrie taken out for parallel processing is never reached by
/// a later update.
pub(super) open spec fn runs_complete(s: Seq<SortedUpdate>, r: Seq<Route>) -> bool {
    forall|i: int, j: int| #![trigger r[i], s[j]]
        0 <= i < r.len() && r[i] is Forwarded && r[i]->Forwarded_end <= j < s.len()
        ==> !has_prefix_spec(nibbles(s[j].1), r[i]->Forwarded_path)
}

/// A path that sorts between two paths starting with `p` starts with `p` too.
proof fn lemma_lex_between(a: Seq<u8>, b: Seq<u8>, c: Seq<u8>, p: Seq<u8>)
    requires
        lex_le(a, b),
        lex_le(b, c),
        has_prefix_spec(a, p),
        has_prefix_spec(c, p),
    ensures
        has_prefix_spec(b, p),
    decreases p.len(),
{
    if p.len() > 0 {
        let n = p.len() as int;
        assert(a[0] == p[0]) by { assert(a.take(n)[0] == a[0]); }
        assert(c[0] == p[0]) by { assert(c.take(n)[0] == c[0]); }
        assert(b.len() > 0);
        assert(b[0] == p[0]);
        assert(a.skip(1).take(n - 1) =~= a.take(n).skip(1));
        assert(c.skip(1).take(n - 1) =~= c.take(n).skip(1));
        assert(p.skip(1) =~= p.skip(1));
        lemma_lex_between(a.skip(1), b.skip(1), c.skip(1), p.skip(1));
        assert(b.skip(1).take(n - 1) == p.skip(1));
        assert forall|k: int| 0 <= k < n implies #[trigger] b.take(n)[k] == p[k] by {
            if k > 0 {
                assert(b.skip(1).take(n - 1)[k - 1] == p.skip(1)[k - 1]);
            }
        }
        assert(b.take(n) =~= p);
    } else {
        assert(b.take(0) =~= p);
    }
}

/// With the paths sorted, every forwarded run of a routing is complete (`runs_complete`).
proof fn lemma_runs_complete(s0: Seq<SortedUpdate>, s: Seq<SortedUpdate>, t: Seq<TakenSubtrie>, r: Seq<Route>)
    requires
        routed(s0, s, t, r),
        paths_sorted(s0),
    ensures
        runs_complete(s, r),
{
    assert forall|i: int, j: int| #![trigger r[i], s[j]]
        0 <= i < r.len() && r[i] is Forwarded && r[i]->Forwarded_end <= j < s.len()
        implies !has_prefix_spec(nibbles(s[j].1), r[i]->Forwarded_path) by {
        assert(route_ok(s0, s, t, r, i));
        let start = r[i]->Forwarded_start;
        let end = r[i]->Forwarded_end;
        let path = r[i]->Forwarded_path;
        assert(prefix_run(s, start, end, path));
        assert(!has_prefix_spec(nibbles(s[end].1), path));
        if j > end && has_prefix_spec(nibbles(s[j].1), path) {
            assert(has_prefix_spec(nibbles(s[start].1), path));
            assert(s[start].1 == s0[start].1 && s[end].1 == s0[end].1 && s[j].1 == s0[j].1);
            assert(lex_le(nibbles(s0[start].1), nibbles(s0[end].1)));
            assert(lex_le(nibbles(s0[end].1), nibbles(s0[j].1)));
            lemma_lex_between(nibbles(s[start].1), nibbles(s[end].1), nibbles(s[j].1), path);
        }
    }
}

/// Every update in a forwarded run meets the subtrie update loop's precondition on its path
/// (`update_path_ok`, which `apply_leaf_updates` requires) for the subtrie's path `p`, given that
/// every sorted path is 64 nibbles long.
pub(super) proof fn lemma_forwarded_path_ok(
    s0: Seq<SortedUpdate>,
    s: Seq<SortedUpdate>,
    t: Seq<TakenSubtrie>,
    r: Seq<Route>,
    i: int,
    j: int,
    p: Nibbles,
)
    requires
        routed(s0, s, t, r),
        forall|k: int| 0 <= k < s0.len() ==> nibbles(#[trigger] s0[k].1).len() == 64,
        0 <= i < r.len(),
        r[i] is Forwarded,
        r[i]->Forwarded_path == nibbles(p),
        r[i]->Forwarded_start <= j < r[i]->Forwarded_end,
    ensures
        update_path_ok(s[j].1, p),
{
    assert(route_ok(s0, s, t, r, i));
    assert(prefix_run(s, r[i]->Forwarded_start, r[i]->Forwarded_end, nibbles(p)));
    assert(has_prefix_spec(nibbles(s[j].1), nibbles(p)));
    assert(s[j].1 == s0[j].1);
    assert(nibbles(s0[j].1).len() == 64);
}

} // verus!

/// Whether `path` starts with `prefix`.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    ensures
        r == has_prefix_spec(nibbles(*path), nibbles(*prefix)),
))]
fn has_prefix(path: &Nibbles, prefix: &Nibbles) -> bool {
    #[cfg(verus_keep_ghost)]
    proof! {
        let p = nibbles(*path);
        let q = nibbles(*prefix);
        lemma_cpl(p, q);
        let c = crate::verus::cpl(p, q) as int;
        if q.len() <= p.len() && p.take(q.len() as int) == q && c < q.len() {
            assert(p.take(q.len() as int)[c] == p[c]);
            assert(false);
        }
        if c == q.len() {
            assert(q.take(c) =~= q);
        }
    }
    path.common_prefix_length(prefix) == prefix.len()
}

/// Seeks the update `entry` in the upper arena and says what to do with it.
// Opaque to Verus: it promises nothing about its result.
#[cfg_attr(verus_keep_ghost, verus_verify(external_body))]
fn seek_upper(
    trie: &mut ArenaParallelSparseTrie,
    cursor: &mut ArenaCursor,
    entry: &SortedUpdate,
    taken: &[TakenSubtrie],
) -> UpperSeek {
    let (key, ref full_path, ref update) = *entry;
    let find_result = cursor.seek(&mut trie.upper_arena, full_path);
    let needs_split_proof = split_needs_proof(&trie.upper_arena, cursor, &find_result, update);
    let find_result = if needs_split_proof { SeekResult::Blinded } else { find_result };

    match find_result {
        // Blinded — request a proof regardless of update type.
        SeekResult::Blinded => {
            #[cfg(all(feature = "fuzz", reth_sparse_trie_coverage))]
            let logical_len = cursor.head_logical_branch_path_len(&trie.upper_arena);
            let parent = blinded_proof_parent(&trie.upper_arena, cursor);
            let proof_key = if needs_split_proof {
                ArenaParallelSparseTrie::nibbles_to_padded_b256(
                    &cursor.head_logical_branch_path(&trie.upper_arena),
                )
            } else {
                key
            };
            trace!(target: TRACE_TARGET, ?key, ?parent, "Update hit blinded node, requesting proof");
            #[cfg(all(feature = "fuzz", reth_sparse_trie_coverage))]
            observe_proof_target(
                &trie.upper_arena,
                cursor.head().map(|entry| (entry.index, logical_len)),
                full_path,
                taken,
            );
            #[cfg(not(all(feature = "fuzz", reth_sparse_trie_coverage)))]
            let _ = taken;
            UpperSeek::NeedsProof(proof_key, parent)
        }
        SeekResult::RevealedSubtrie => UpperSeek::Subtrie {
            index: cursor.head().expect("cursor is non-empty").index,
            path: cursor.head_path(),
        },
        find_result => UpperSeek::Upper(find_result),
    }
}

/// Requests a proof from the caller.
// Opaque to Verus: it only calls the caller's closure.
#[cfg_attr(verus_keep_ghost, verus_verify(external_body))]
fn request_proof<F: FnMut(B256, ProofV2TargetParent)>(
    proof_required_fn: &mut F,
    key: B256,
    parent: ProofV2TargetParent,
) {
    proof_required_fn(key, parent);
}

/// Requests the proof a subtrie's collapse needs from the caller.
// Opaque to Verus: it only calls the caller's closure.
#[cfg_attr(verus_keep_ghost, verus_verify(external_body))]
fn request_required_proof<F: FnMut(B256, ProofV2TargetParent)>(
    proof_required_fn: &mut F,
    proof: ArenaRequiredProof,
) {
    proof_required_fn(proof.key, proof.parent);
}

/// Puts a copy of the update `entry` back into the caller's map, to retry once its proof is
/// revealed.
// Opaque to Verus: it only inserts into the caller's map.
#[cfg_attr(verus_keep_ghost, verus_verify(external_body))]
fn defer_update(updates: &mut B256Map<LeafUpdate>, entry: &SortedUpdate) {
    updates.insert(entry.0, entry.2.clone());
}

/// Puts `update` back into the caller's map under `key`.
// Opaque to Verus: it only inserts into the caller's map.
#[cfg_attr(verus_keep_ghost, verus_verify(external_body))]
fn defer_owned_update(updates: &mut B256Map<LeafUpdate>, key: B256, update: LeafUpdate) {
    updates.insert(key, update);
}

/// A touched leaf update, left in place of an update moved back to the caller.
#[cfg_attr(verus_keep_ghost, verus_verify(external_body))]
const fn touched_update() -> LeafUpdate {
    LeafUpdate::Touched
}

/// The proof of a blinded sibling that the parent of the subtrie at the cursor head would collapse
/// onto if the updates `start..end`, all removals, emptied the subtrie; see
/// [`ArenaParallelSparseTrie::check_subtrie_collapse_needs_proof`].
// Opaque to Verus: it promises nothing about its result.
#[cfg_attr(verus_keep_ghost, verus_verify(external_body))]
fn subtrie_collapse_proof(
    trie: &ArenaParallelSparseTrie,
    cursor: &ArenaCursor,
    sorted: &[SortedUpdate],
    start: usize,
    end: usize,
) -> Option<ArenaRequiredProof> {
    let proof = ArenaParallelSparseTrie::check_subtrie_collapse_needs_proof(
        &trie.upper_arena,
        cursor,
        &sorted[start..end],
    );
    if let Some(proof) = &proof {
        trace!(target: TRACE_TARGET, proof_key = ?proof.key, proof_parent = ?proof.parent, "Subtrie collapse would need blinded sibling, requesting proof");
    }
    proof
}

/// Whether to take the subtrie at `child_idx` out of the upper arena and apply its updates
/// `start..end` in parallel, rather than inline.
// Opaque to Verus: it promises nothing about its result.
#[cfg_attr(verus_keep_ghost, verus_verify(external_body))]
fn take_for_parallel(
    trie: &ArenaParallelSparseTrie,
    child_idx: Index,
    sorted: &[SortedUpdate],
    start: usize,
    end: usize,
    threshold: usize,
    parallelize_distributed_updates: bool,
) -> bool {
    let subtrie_updates = &sorted[start..end];
    let num_subtrie_updates = end - start;

    // If all updates are removals and could empty the subtrie,
    // force inline processing so the upper-arena collapse logic
    // can detect blinded siblings and request proofs.
    let all_removals = subtrie_updates
        .iter()
        // Filter out Touched, as they don't affect the structure of the trie. So an
        // update set with 2 removals and one Touched could still result in an empty
        // sub trie.
        .filter(|(_, _, u)| u.is_changed())
        .all(|(_, _, u)| matches!(u, LeafUpdate::Changed(v) if v.is_empty()));
    let subtrie_num_leaves = match &trie.upper_arena[child_idx] {
        ArenaSparseNode::Subtrie(s) => s.num_leaves,
        _ => 0,
    };
    let might_empty_subtrie = all_removals && num_subtrie_updates as u64 >= subtrie_num_leaves;

    // Keep opaque extension roots visible to sibling collapse proof checks.
    (num_subtrie_updates >= threshold || parallelize_distributed_updates) &&
        !might_empty_subtrie &&
        !has_blinded_branch(&trie.upper_arena, child_idx)
}

/// Takes the subtrie at `child_idx` out of the upper arena for parallel processing, leaving a
/// [`ArenaSparseNode::TakenSubtrie`] placeholder.
// Opaque to Verus: it promises nothing about the arena or the subtrie.
#[cfg_attr(verus_keep_ghost, verus_verify(external_body))]
fn take_subtrie(
    trie: &mut ArenaParallelSparseTrie,
    child_idx: Index,
    subtrie_root_path: &Nibbles,
    num_subtrie_updates: usize,
) -> Box<ArenaSparseSubtrie> {
    trace!(target: TRACE_TARGET, ?subtrie_root_path, num_subtrie_updates, "Taking subtrie for parallel update");
    let ArenaSparseNode::Subtrie(subtrie) =
        mem::replace(&mut trie.upper_arena[child_idx], ArenaSparseNode::TakenSubtrie)
    else {
        unreachable!()
    };
    subtrie
}

/// Applies the updates `start..end` to the subtrie at `child_idx` in place, defers the
/// updates it needs proofs for, and unwraps the subtrie if it became empty.
// Opaque to Verus: it promises nothing about the arena, the cursor or the caller's map.
#[cfg_attr(verus_keep_ghost, verus_verify(external_body))]
#[allow(clippy::too_many_arguments)]
fn update_subtrie_inline<F: FnMut(B256, ProofV2TargetParent)>(
    trie: &mut ArenaParallelSparseTrie,
    cursor: &mut ArenaCursor,
    child_idx: Index,
    sorted: &[SortedUpdate],
    start: usize,
    end: usize,
    updates: &mut B256Map<LeafUpdate>,
    proof_required_fn: &mut F,
    subtrie_root_path: &Nibbles,
) {
    let subtrie_updates = &sorted[start..end];
    let num_subtrie_updates = end - start;
    trace!(target: TRACE_TARGET, ?subtrie_root_path, num_subtrie_updates, "Updating subtrie inline");
    let ArenaSparseNode::Subtrie(subtrie) = &mut trie.upper_arena[child_idx] else {
        unreachable!()
    };

    subtrie.update_leaves(subtrie_updates);

    for (target_idx, proof) in subtrie.required_proofs.drain(..) {
        proof_required_fn(proof.key, proof.parent);
        let (key, _, ref update) = subtrie_updates[target_idx];
        updates.insert(key, update.clone());
    }

    // Check if the subtrie's root became empty after updates.
    trie.maybe_unwrap_subtrie(cursor);
}

/// Applies the update `entry` in the upper arena, given the seek result `find_result`:
/// upserts or removes the leaf, then wraps, collapses or unwraps what the change left at the
/// subtrie depth. Returns the key, proof key and parent of the proof a removal needs first, if
/// any; nothing changed then.
// Opaque to Verus: it promises nothing about the arena or the cursor.
#[cfg_attr(verus_keep_ghost, verus_verify(external_body))]
fn apply_upper(
    trie: &mut ArenaParallelSparseTrie,
    cursor: &mut ArenaCursor,
    entry: &SortedUpdate,
    find_result: SeekResult,
) -> Option<(B256, B256, ProofV2TargetParent)> {
    let (key, ref full_path, ref update) = *entry;
    // EmptyRoot, leaf, diverged branch, or empty child slot — upsert directly.
    match update {
        LeafUpdate::Changed(v) if !v.is_empty() => {
            let (result, _deltas) = ArenaParallelSparseTrie::upsert_leaf(
                &mut trie.upper_arena,
                cursor,
                &mut trie.root,
                full_path,
                v,
                find_result,
            );
            match result {
                UpsertLeafResult::NewChild => {
                    if ArenaParallelSparseTrie::should_be_subtrie(cursor.head_path_len()) {
                        // The new child itself sits at the subtrie
                        // boundary — wrap it directly.
                        let head_idx = cursor.head().expect("cursor is non-empty").index;
                        trie.maybe_wrap_in_subtrie(head_idx, &cursor.head_path());
                    } else {
                        // The new child is above the boundary (e.g. a
                        // split at depth 1 creates children at depth 2).
                        // Wrap any of its children that land there.
                        trie.maybe_wrap_branch_children(cursor);
                    }
                }
                UpsertLeafResult::NewLeaf => {
                    // A root-level split may create children at the
                    // subtrie boundary depth. Wrap them.
                    trie.maybe_wrap_branch_children(cursor);
                }
                UpsertLeafResult::Updated => {}
            }
            None
        }
        LeafUpdate::Changed(_) => {
            let (result, _deltas) = ArenaParallelSparseTrie::remove_leaf(
                &mut trie.upper_arena,
                cursor,
                &mut trie.root,
                key,
                full_path,
                find_result,
                &mut trie.buffers.updates,
            );
            match result {
                RemoveLeafResult::NeedsProof { key, proof_key, parent } => {
                    Some((key, proof_key, parent))
                }
                RemoveLeafResult::Removed => {
                    // remove_leaf may have called collapse_branch, which
                    // can leave structural invariants violated:
                    // 1. A branch with 0-1 children that needs further collapse or
                    //    removal.
                    // 2. A Subtrie at a depth shallower than UPPER_TRIE_MAX_DEPTH that
                    //    needs unwrapping.
                    // 3. A non-Subtrie node at UPPER_TRIE_MAX_DEPTH that needs
                    //    wrapping.
                    trie.maybe_collapse_or_remove_branch(cursor);
                    let head_idx =
                        cursor.head().expect("cursor always has root after collapse").index;
                    trie.maybe_wrap_in_subtrie(head_idx, &cursor.head_path());
                    None
                }
                RemoveLeafResult::NotFound => None,
            }
        }
        LeafUpdate::Touched => None,
    }
}

/// Routes the sorted updates through the upper trie, in order. An update whose path reaches a
/// blinded node is deferred: the caller gets a proof request and the update back in `updates`.
/// An update that reaches a revealed subtrie is forwarded with every consecutive update under the
/// subtrie's path: applied inline, or the subtrie is taken out into `taken` with the run's
/// range for parallel processing (or, when the run's removals would collapse the parent onto a
/// blinded sibling, all of them are deferred). Any other update is applied in the upper arena,
/// or deferred if its removal needs a sibling proof first.
///
/// Verus proves the routing (`routed`): every update is routed exactly once, a forwarded run
/// is exactly the consecutive updates under the subtrie's path, taken subtries hold disjoint runs
/// in order, and keys, paths and every update that is not deferred are left as they were, so the
/// taken subtries see their updates unchanged. Termination is not proved.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verifier::exec_allows_no_decreases_clause)]
#[allow(clippy::too_many_arguments)]
#[cfg_attr(verus_keep_ghost, verus_spec(
    requires
        old(taken)@.len() == 0,
        paths_sorted(old(sorted)@),
    ensures
        exists|r: Seq<Route>| #[trigger] routed(old(sorted)@, final(sorted)@, final(taken)@, r)
            && runs_complete(final(sorted)@, r),
))]
pub(super) fn route_updates<F: FnMut(B256, ProofV2TargetParent)>(
    trie: &mut ArenaParallelSparseTrie,
    cursor: &mut ArenaCursor,
    sorted: &mut Vec<SortedUpdate>,
    taken: &mut Vec<TakenSubtrie>,
    updates: &mut B256Map<LeafUpdate>,
    proof_required_fn: &mut F,
    threshold: usize,
    parallelize_distributed_updates: bool,
) {
    #[cfg(verus_keep_ghost)]
    proof_decl! {
        let ghost s0 = old(sorted)@;
        let ghost mut routes: Seq<Route> = Seq::empty();
        assert(routed_upto(s0, sorted@, taken@, routes, 0));
    }
    let mut update_idx = 0;
    #[cfg_attr(verus_keep_ghost, verus_spec(
        invariant
            s0 == old(sorted)@,
            routed_upto(s0, sorted@, taken@, routes, update_idx as int),
    ))]
    while update_idx < sorted.len() {
        let step = seek_upper(trie, cursor, &sorted[update_idx], taken.as_slice());
        match step {
            UpperSeek::NeedsProof(proof_key, parent) => {
                request_proof(proof_required_fn, proof_key, parent);
                defer_update(updates, &sorted[update_idx]);
                #[cfg(verus_keep_ghost)]
                proof! {
                    lemma_route_one(s0, sorted@, sorted@, taken@, routes, update_idx as int, Route::Deferred);
                    routes = routes.push(Route::Deferred);
                }
            }
            // Subtrie — forward all consecutive updates under this subtrie's prefix.
            UpperSeek::Subtrie { index: child_idx, path: subtrie_root_path } => {
                let subtrie_start = update_idx;
                #[cfg_attr(verus_keep_ghost, verus_spec(
                    invariant
                        subtrie_start <= update_idx <= sorted@.len(),
                        s0 == old(sorted)@,
                        routed_upto(s0, sorted@, taken@, routes, subtrie_start as int),
                        forall|j: int| subtrie_start <= j < update_idx
                            ==> has_prefix_spec(nibbles(#[trigger] sorted@[j].1), nibbles(subtrie_root_path)),
                    decreases sorted@.len() - update_idx,
                ))]
                while update_idx < sorted.len() &&
                    has_prefix(&sorted[update_idx].1, &subtrie_root_path)
                {
                    update_idx += 1;
                }
                #[cfg(verus_keep_ghost)]
                proof! {
                    assert(prefix_run(sorted@, subtrie_start as int, update_idx as int, nibbles(subtrie_root_path)));
                }

                // Edge-case: if all updates are removals that could empty the
                // subtrie and collapse the parent onto a blinded sibling, request
                // a proof for the sibling and skip the subtrie's updates.
                if let Some(proof) = subtrie_collapse_proof(
                    trie,
                    cursor,
                    sorted.as_slice(),
                    subtrie_start,
                    update_idx,
                ) {
                    request_required_proof(proof_required_fn, proof);
                    let mut j = subtrie_start;
                    #[cfg_attr(verus_keep_ghost, verus_spec(
                        invariant
                            subtrie_start <= j <= update_idx <= sorted@.len(),
                            s0 == old(sorted)@,
                            routed_upto(s0, sorted@, taken@, routes, subtrie_start as int),
                        decreases update_idx - j,
                    ))]
                    while j < update_idx {
                        defer_update(updates, &sorted[j]);
                        j += 1;
                    }
                    #[cfg(verus_keep_ghost)]
                    proof! {
                        lemma_route_deferred(s0, sorted@, taken@, routes, subtrie_start as int, update_idx as int);
                        routes = extend_routes(routes, update_idx - subtrie_start, Route::Deferred);
                    }
                    // Pop the subtrie entry before continuing.
                    continue;
                }

                if take_for_parallel(
                    trie,
                    child_idx,
                    sorted.as_slice(),
                    subtrie_start,
                    update_idx,
                    threshold,
                    parallelize_distributed_updates,
                ) {
                    // Take subtrie for parallel update.
                    let subtrie = take_subtrie(
                        trie,
                        child_idx,
                        &subtrie_root_path,
                        update_idx - subtrie_start,
                    );
                    #[cfg(verus_keep_ghost)]
                    proof_decl! {
                        let ghost t0 = taken@;
                    }
                    taken.push((child_idx, subtrie, subtrie_start..update_idx));
                    #[cfg(verus_keep_ghost)]
                    proof! {
                        assert(taken@.drop_last() =~= t0);
                        lemma_route_run(s0, sorted@, t0, taken@, routes, subtrie_start as int,
                            update_idx as int, nibbles(subtrie_root_path), child_idx.slot(), true);
                        routes = extend_routes(routes, update_idx - subtrie_start, Route::Forwarded {
                            start: subtrie_start as int, end: update_idx as int, path: nibbles(subtrie_root_path),
                            slot: child_idx.slot(), taken: true });
                    }
                } else {
                    // Update inline.
                    update_subtrie_inline(
                        trie,
                        cursor,
                        child_idx,
                        sorted.as_slice(),
                        subtrie_start,
                        update_idx,
                        updates,
                        proof_required_fn,
                        &subtrie_root_path,
                    );
                    #[cfg(verus_keep_ghost)]
                    proof! {
                        lemma_route_run(s0, sorted@, taken@, taken@, routes, subtrie_start as int,
                            update_idx as int, nibbles(subtrie_root_path), child_idx.slot(), false);
                        routes = extend_routes(routes, update_idx - subtrie_start, Route::Forwarded {
                            start: subtrie_start as int, end: update_idx as int, path: nibbles(subtrie_root_path),
                            slot: child_idx.slot(), taken: false });
                    }
                }

                // Don't increment update_idx — already advanced past subtrie updates.
                continue;
            }
            UpperSeek::Upper(find_result) => {
                if let Some((key, proof_key, parent)) =
                    apply_upper(trie, cursor, &sorted[update_idx], find_result)
                {
                    request_proof(proof_required_fn, proof_key, parent);
                    #[cfg(verus_keep_ghost)]
                    proof_decl! {
                        let ghost sp = sorted@;
                    }
                    let update = mem::replace(&mut sorted[update_idx].2, touched_update());
                    defer_owned_update(updates, key, update);
                    #[cfg(verus_keep_ghost)]
                    proof! {
                        lemma_route_one(s0, sp, sorted@, taken@, routes, update_idx as int, Route::Deferred);
                        routes = routes.push(Route::Deferred);
                    }
                } else {
                    #[cfg(verus_keep_ghost)]
                    proof! {
                        lemma_route_one(s0, sorted@, sorted@, taken@, routes, update_idx as int, Route::Upper);
                        routes = routes.push(Route::Upper);
                    }
                }
            }
        }

        update_idx += 1;
    }
    #[cfg(verus_keep_ghost)]
    proof! {
        assert(routed(old(sorted)@, sorted@, taken@, routes));
        lemma_runs_complete(old(sorted)@, sorted@, taken@, routes);
    }
}
