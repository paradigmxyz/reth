# Aeneas proofs for `reth-trie-sparse`

A Lean model of part of `reth-trie-sparse`, generated from the Rust code by
[Charon](https://github.com/AeneasVerif/charon) and [Aeneas](https://github.com/AeneasVerif/aeneas),
and proofs about it. Node encodings and the root are checked against
[EthLib](https://github.com/ethereum/EthLib)'s Lean specification of RLP and the Merkle Patricia
Trie (Yellow Paper appendices B–D).

**From empty:** [`new_batch_roots`](RethTrieSparse/Spec/History.lean). Starting at
`ArenaSparseSubtrie::new(false)`, alternate leaf-update batches and root reads. Every returned
root matches EthLib's specification after the corresponding prefix of the updates. The next
batch uses the actual arena, root index and buffers returned by the last read. Epochs may
differ, keys may repeat, and an empty batch reads the root again. The only assumptions are
64-nibble paths, values shorter than 2^30 bytes and room for the initial slot plus three
slots per update. [`new_update_leaves_root`](RethTrieSparse/Spec/UpdNew.lean) is the
one-batch result.

**From a root proof:** [`from_proof_history`](RethTrieSparse/Spec/Lifecycle.lean). Start at
`ArenaParallelSparseTrie::default()`, install a valid root, hash it, reveal a proof slice,
prune, reveal a second slice, then alternate leaf updates and root reads. After **every**
batch the returned bytes match EthLib's root after applying the edits not deferred for
missing proofs. Supply all non-root nodes in the second slice and
[`from_proof_history_complete`](RethTrieSparse/Spec/Lifecycle.lean) gives the unfiltered
result with no proof requests. Neither result assumes a starting arena, correct caches
or any intermediate state. The one-batch results are `from_proof_root` and `from_proof_complete`.

These are **release-mode, single-arena compositions**, not the public parallel dispatcher.
They drive the extracted subtrie method directly, then call the upper trie's `root()` on the
returned arena. In a debug build, a nonempty batch on an empty subtrie trips the Rust
precondition that the dispatcher should not keep an empty embedded subtrie. Neither that
debug-only check nor the leaf-counter debug assertions are part of the model.

**For an existing sparse arena**, start with [`update_leaves_sparse_root`](RethTrieSparse/Spec/UpdSparse.lean).
It compares the result against the complete trie, skipping exactly the indices that the Rust
implementation appends to its proof-request queue. For the whole sequence, see
[`prune_reveal_update_root`](RethTrieSparse/Spec/Cycle.lean): prune, reveal a proof slice,
edit the remaining sparse tree, then read the root.

## What is proved

### The arena

`RethTrieSparse/Spec/NodeArena.lean` specifies `NodeArena` by two partial maps, occupied slot ↦ node
(`nodesView`) and live blinded slot ↦ RLP (`blindedView`), and an invariant `Wf`. For every operation:
it does not panic under its stated precondition, keeps `Wf`, and changes the maps exactly as stated.

- `new`, `with_capacity`, `default`: empty maps.
- `insert` (reusing a free slot or pushing), `remove`, `drain_node`, `get`, `contains_key`,
  `arena[idx]`, `arena[idx] = …`, `len`.
- `insert_blinded`, `blinded`, `take_blinded`.
- `Index::new` and the `BranchChild` tag-bit packing: `revealed`, `blinded`, `is_blinded`,
  `revealed_index`, `blinded_slot`.
- `len` counts the occupied slots exactly while every free slot is on the free list (`Tight`), which
  `insert`, `remove` and `arena[idx] = …` keep. `drain_node` gives that up on purpose.

### Node encodings

`RethTrieSparse/Spec/Encoding.lean` and `Spec/WalkLemmas.lean`:

- `encode_leaf`: an uncached leaf is cached with exactly `n(leaf)`, EthLib's node reference (its RLP
  when shorter than 32 bytes, otherwise `0xa0` and its Keccak-256), and that reference is pushed onto
  `rlp_node_buf`. The epoch is `new_epoch` for a dirty leaf and `UNMODIFIED` otherwise. A cached leaf
  only pushes its cached reference. No other node changes.
- `encode_blinded_extension`: the same for an extension whose branch is blinded.
- `BranchNodeRef::rlp` over the children's references and the state mask is the reference of the
  branch (`branch_rlp_ref`); likewise `ExtensionNodeRef::rlp` (`ext_rlp_ref`) and
  `LeafNodeRef::rlp` (`leaf_rlp_ref`).
- `get_branch_masks` and `branch_node_compact` do not panic when the children are ready.

### The hashing walk

`Spec/Walk*.lean` prove `update_cached_rlp`, which caches the RLP reference of every dirty node with
an explicit-stack walk (`ArenaCursor`, `encode_dirty_branches`).

- `Spec/Abstract.lean` defines an abstract trie (`ATrie`: empty, blinded reference, leaf, extension,
  16-slot branch) with its reference, encoding and root hash. An arena node `denotes` the abstract
  trie below it (`subtreeAt`).
- `update_cached_rlp_spec`: if the arena's nodes are well formed (`NodesOK`: leaf values fit RLP's
  length bound, extension keys are not empty, a branch has one child per set bit, subtrie roots are
  cached) and every cached reference in it is right (`CacheOK`), and the root denotes `t` with
  `base_path.len() + height(t) ≤ 64`, then `update_cached_rlp` does not panic and returns `t`'s
  reference (word_rlp of `EMPTY_ROOT_HASH` for the empty trie), and the arena keeps its shape, its
  invariant and the correctness of every cached reference. The cursor's stack invariant, the scan for
  the next dirty child, the children loop and termination (every step caches a dirty node) are
  proved along the way (`next_spec`, `children_spec`, `body_spec`).
- `update_cached_rlp_root`: when that trie is canonical (no empty or one-child branches, no empty
  extension keys) and holds exactly the entries of an EthLib trie, the returned node is the reference
  of the root's encoding `e` and `keccak(e)` is EthLib's `root` of that trie
  (`Spec/AbstractRoot.lean`: `root_eq_rootHash`).

### `root()`

`Spec/Root.lean` and `Spec/RootSize.lean`.

- `update_subtrie_hashes_spec`: every subtrie that needs hashing is taken out of the upper arena,
  hashed, and put back into the slot it was taken from; afterwards every subtrie's root is cached with
  the right reference, and every node of the upper arena denotes the same trie as before
  (`UpperSim`). The precondition (`UpperNodesOK`) is `NodesOK` with "subtrie roots are cached"
  replaced by "subtries are ready to hash" (`SubReady`).
- [`hash_parallel_eq_loop`](RethTrieSparse/Spec/Root.lean): for subtries ready to
  hash, the extracted parallel worker returns exactly the same vector as the serial
  loop, including each slot index, buffer and epoch. The theorem uses the ordered
  map model below, not an assumption about the worker or equality of the roots.
- `root_enc_size`: with 64-nibble keys, the RLP of a non-empty canonical trie is at least 33 bytes, so
  its reference is a hash and the `expect` on `as_hash()` in `root()` cannot fail.
  `keys_of_secured`: a secured EthLib trie has 64-nibble keys.
- `root_spec`: under `UpperNodesOK` and `CacheOK`, with no trie updates collected and no subtries when
  the root is not a branch, if the root denotes a trie holding exactly the entries of a secured EthLib
  trie, then `root()` does not panic and returns EthLib's `root` of that trie (the empty trie
  included).
- `root_spec_sparse` (`Spec/Root.lean`, `Spec/Blind.lean`): the same guarantee holds if the arena
  contains blinded children. `Hides view t` supplies a canonical completion `t` with exactly the
  target entries: each hidden nonempty subtree is represented by its correct inline or hashed
  node reference. The proof shows that hiding nodes preserves the reference and does not increase
  the walk's height. It does not assume equality of the two roots or injectivity of Keccak.
- `root_spec_effect` and [`root_reusable`](RethTrieSparse/Spec/Reread.lean) additionally
  establish that the returned state satisfies the input conditions for the next call,
  including when there are embedded subtries. The root is cached, collection stays off,
  all cached references are correct, and hashed subtries are still `SubReady`.
  `RootEffect.single` preserves the stronger update invariant and arena size in the
  single-arena case, which is used by `new_batch_roots`.

### Initialization

- [`upper_default_spec`, `default_root`](RethTrieSparse/Spec/Initialize.lean): the public
  constructor creates one live slot containing the empty root. Calling `root()` immediately
  gives EthLib's empty root.
- `set_root_spec`, `default_set_root`: the public `set_root(p, false)` accepts a valid root
  proof at the empty path. This can be an empty root, a leaf or a node with hidden children
  whose references match the supplied complete trie. For a canonical trie with 64-nibble
  keys (or the empty trie), the next `root()` returns EthLib's root. `set_root_wrong_path`
  separately proves the release assertion fails if the path is nonempty.
- [`hash_installed`](RethTrieSparse/Spec/Lifecycle.lean) views the installed nonempty arena,
  index and buffers as a single subtrie at the empty path (`asSingle`), hashes it, and proves
  the cache and ownership conditions needed for the rest of the sequence.
- For `from_proof_history`, the completion must be nonempty and canonical. Both proof slices
  must describe it, each with non-root ancestors supplied first. Paths are already hashed,
  64 nibbles long; values must fit the encoder (less than 2^30 bytes). For slice lengths
  `a` and `b` and `u` edits in total, the sufficient node and handle bounds are
  `1 + 2*(a+b) + 3*u ≤ 2^31` and `17 + 18*a + 16*b ≤ 2^31`, respectively. Validity of the
  proofs is a premise; the decoder is not an authenticator.

### Revealing proofs

- `Realizes.view` and `root_of_image` (`Spec/SparseView.lean`): assign each occupied slot its
  completed subtree. An edge must point to its child or store the child's reference; a cached
  node must store the reference of its image. These local checks imply the recursive `Hides`
  relation, the shape and cache preconditions of the walk, and the EthLib result at a canonical
  root with 64-nibble keys. This is for a single arena, with no embedded subtries.
- `from_proof_node_spec` (`Spec/Decode.lean`): decoding a valid proof creates a node of the
  specified image. Branches use exactly the mask-sized prefix of the RLP stack, with a distinct
  fresh side-table handle per child. The decoder accepts an extension alone or paired with its
  branch. Input validity is a hypothesis, not a claim that the Rust decoder authenticates proofs.
- `reveal_branch` and `reveal_extension` (`Spec/Reveal.lean`): at a blinded child, opening the
  selected edge with a matching proof preserves the completed image of every occupied index,
  existing cursor links and cache validity. The old branch handle is released only after rewriting
  the slot; extension hydration keeps the extension's cache and epoch. This assumes exclusive
  ownership of each live handle and room for two nodes and sixteen handles per proof.
- `reveal_nodes_spec` (`Spec/ProofPath.lean`, `ProofOrder.lean`, `ProofPair.lean`,
  `RevealLoop.lean`): the entire extracted `ArenaSparseSubtrie::reveal_nodes` batch succeeds,
  leaves every input path visible, preserves prior edges, and keeps the subtrie ready to hash
  when updates are not collected. Each proof must describe a node of the same canonical trie
  at its stated path; every strict ancestor must be visible initially or supplied earlier.
  This is an input condition, not an assumption about what `seek` or the decoder returns.
  The proof covers skips, adjacent extension/branch pairs and cursor drain.
- `reveal_nodes_root`: at the empty base path with 64-nibble keys, hashing the returned arena,
  index and buffers gives EthLib's root of the same completed entries.

### Pruning

- `remove_pruned_node_spec`, `remove_pruned_node_root` (`Spec/Cut.lean`): cutting a cached
  non-root child replaces the correct branch slot with a fresh handle to the same reference.
  If the child is an extension, its revealed backing branch is freed too. The parent remains
  on the cursor, the live nodes keep their images and caches, and the root is still EthLib's
  root of the original entries. This needs a valid cursor, a forest with unique child indices
  and parents, no embedded subtries, and space for the extra reference.
- `adopt_blinded_spec` and `mark_spec` (`Spec/Marks.lean`): adoption moves the side table and
  its free list without moving the source nodes. The new bitmap is empty; marking a handle
  sets exactly its untagged bit, including when the bitmap has to grow.
- `sweep.sweep_blinded_spec` (`Spec/Sweep*.lean`): the full side-table sweep, including
  truncation after the last marked slot. On the non-compacting path the free list is exactly
  the unmarked indices below that end, in descending order. On the compacting path live RLPs
  move to distinct positions given by their rank in the bitmap. Every branch handle is rewritten
  accordingly, leaving revealed indices, masks and caches alone. With all referenced slots
  marked and all marks in bounds, `sweep_blinded_sound` preserves the completed image of every
  occupied node, handle ownership and the forest invariant.
- `pruning.prune_spec` (`Spec/Copy*.lean`, `Spec/Prune.lean`): the full extracted
  `ArenaSparseSubtrie::prune` returns unchanged for a zero cutoff or a root without a
  physical branch. Otherwise it copies into a dense arena. Each branch slot is either
  already hidden, replaced by its reference if its epoch is older than the cutoff, or
  pointed at the copied child. A revealed extension is moved with its backing branch.
  The proof tracks which positions still refer to the source during the copy. No
  destination index is reused, no source slot is drained twice and the size subtraction
  cannot wrap. This assumes a well-formed forest with a live root, correct local images,
  non-shared handles, cached children in branch slots, room for the path, and capacity for
  at most one new reference per occupied source slot.
- `pruning.prune_ready`, `pruning.prune_root` and `pruning.prune_reveal_root`: the result
  is ready for hashing. At the empty base path with 64-nibble keys and trie-update collection
  off, hashing after pruning gives EthLib's root of the **original** entries. The same holds
  if a proof slice is revealed before hashing, with all non-root ancestors supplied in prefix
  order and enough room for the additional nodes and handles. No assumptions about the
  intermediate arena or its returned root are needed.

### Composing the operations

[Cycle](RethTrieSparse/Spec/Cycle.lean) ties these proofs to the leaf-update proofs below.
`pruning.prune_reveal_update_root` takes only conditions on the initial nonempty
single arena and the inputs. The proof slice must describe nodes of the same completed trie,
with non-root ancestors supplied first. Allow room for the pruning sweep, two node slots and
sixteen handles per proof, plus three slots and one request per update. The proof derives
ownership, shape, cache, key-depth and size conditions at every handoff.

- [RevealLayout](RethTrieSparse/Spec/RevealLayout.lean) shows that an installed edge
  only points to a newly allocated, previously unowned node. The final drain keeps the
  ownership and cached-child properties needed to prune again.
- [Remaining](RethTrieSparse/Spec/Remaining.lean) shows every new request after the update
  batch addresses a genuine non-root node of the original trie **not supplied** in the slice.
- The final root equals EthLib's root after applying the other updates in input order.
  In particular, `pruning.prune_reveal_all_update_root` proves that supplying all
  non-root nodes leaves the request queue unchanged and applies the whole batch.

[`batch_reads_spec`](RethTrieSparse/Spec/History.lean) reuses the state returned by
each root call for the next batch. A readout pairs the newly appended request suffix
with the actual returned hash. The proof uses the suffix to skip indices in **that batch**
and applies the remaining edits in order to the previous list of bindings. Neither an
edit nor a root read introduces a hidden edge. Every request, even several batches later,
therefore points to a path already hidden before the first edit. After `prepare_proof_spec`,
that path must be a non-root path of the original completion, absent from the second
proof slice. The driver does not fetch proofs, clear the queue, or retry skipped edits.

### Leaf updates and deletions

`Spec/Upd*.lean` prove `update_leaves` and its composition with `root`. `Upd t t' k v` says that `t'` holds the
entries of `t` with key `k` set to `v`. `Del t t' k` says the same with that key removed.
Both are instances of `Change` (`Spec/UpdAbstract.lean`), so the same lemmas lift both operations
from a changed child up to the root.

#### Sparse inputs and proof requests

- `AInv … t true` allows a sparse view of the completed trie `t` (`Presented` in
  [UpdDepth](RethTrieSparse/Spec/UpdDepth.lean)). Each blinded reference must match the
  nonempty subtree it hides. The default mode, `false`, requires the entire trie to be visible.
- [UpdPatch](RethTrieSparse/Spec/UpdPatch.lean) and [DelPatch](RethTrieSparse/Spec/DelPatch.lean)
  lift the edit through **any** such completion. Unrelated siblings need not be visible.
  [Frontier](RethTrieSparse/Spec/Frontier.lean) tracks the address and bytes of each hidden
  edge, including across extension splits and unary branch compression.
- [UpdGuard](RethTrieSparse/Spec/UpdGuard.lean) and [DelSibling](RethTrieSparse/Spec/DelSibling.lean)
  cover all three reasons to defer: a search reaches a hidden child, a split needs an extension's
  backing branch, or deletion would collapse onto a hidden sibling or backing branch. In the last
  case the dense index and the bit iterator select the same sibling. No binding changes on deferral.
- [UpdTickets](RethTrieSparse/Spec/UpdTickets.lean) defines `accepted` by filtering the input by
  **index**, not by key. The appended requests have strictly increasing, in-range indices. Each
  points at a reference already hidden at the beginning of the batch. The target is the supplied
  key on its own path, or the address of the hidden node packed and padded to 32 bytes. A known
  parent is strictly above it. The caller supplies each key alongside its nibble path; their
  correspondence is not checked here.
- `update_leaves_sparse_ready` and `update_leaves_sparse_root` in
  [UpdSparse](RethTrieSparse/Spec/UpdSparse.lean) prove the cache and root results below for
  the accepted subsequence. They require room for one request per input in addition to the
  node and value bounds. Existing requests are preserved and do not affect this batch's
  filter. A fully revealed input never defers, so the fully revealed theorems need no queue bound.

#### Arena and fully revealed specializations

- `seek_spec` (`Spec/UpdSeek.lean`): `ArenaCursor::seek` walks from the root along the key and stops at
  the deepest node on it, reporting which `SeekResult` case applies; the cursor's stack is a chain of
  parent/child links along the key (`SInv`). It needs `SeekOK`: no taken or subtrie nodes, extension
  keys not empty and pointing at branches, one child per set bit.
- `subtreeAt_frame`, `lift_chain` (`Spec/UpdArena.lean`, `Spec/UpdLift.lean`): when a node changes and the
  rest of the arena below each ancestor is kept, every ancestor on the cursor's stack denotes its old trie
  with the one child replaced. This needs that each node has one parent (`UniqParent`), a branch's
  children are distinct (`ChildNodup`), and there are no cycles below a node that denotes a trie.
- `upsert_revealed_root`, `upsert_empty_root` (`Spec/UpdLeaf.lean`) and `upsert_nochild_root`
  (`Spec/UpdNoChild.lean`): after a seek ending at a revealed leaf with the same key, at an empty root, or
  at an empty slot of a branch, `upsert_leaf` keeps the arena well formed, and the root then denotes `t'`
  with `Upd t t' key value` for its old trie `t`; if `t` was canonical, so is `t'`.
- `upsert_revealed_inv`, `upsert_empty_inv` (`Spec/UpdInv.lean`) and `upsert_nochild_root`: those three
  updates also keep `SeekOK`, `UniqParent` and `ChildNodup`, so the next update's assumptions hold.
- `split_spec` (`Spec/UpdSplit.lean`): when the key leaves a leaf's or an extension's key part way,
  `split_and_insert_leaf` shortens the old node, adds the new leaf and a two-child branch (under a new
  extension for a shared prefix) and hands the new node to `replace_head_index`; that node denotes `t'`
  with `Upd t t' key value`, canonical if `t` was, and only nodes below the old one or new nodes change.
- `upsert_diverged_root` (`Spec/UpdDiverged.lean`): after a seek ending where the key leaves a leaf's or
  an extension's key, `upsert_leaf` splits the node and `replace_head_index` points the parent's child
  slot (or the root) at the new node; the arena stays well formed and the root denotes `t'` with
  `Upd t t' key value`, canonical if `t` was. It assumes leaves sit at full key depth and that the head
  is not an extension over a blinded child (`update_leaves` asks for a proof instead in that case).
  If the root has no parent, the split also keeps `SeekOK`, `UniqParent` and `ChildNodup`, and the
  returned root still has no parent.
- `a1_inv`, `split_root_inv`, `split_parent_inv` (`Spec/UpdShape.lean`): the shape of the arena after
  each step of a split (old node rewritten, fresh leaf and branch, optional extension above them, parent
  slot repointed) keeps those three invariants; `replace_inv` puts them together for `replace_head_index`.
- `upsert_diverged_canon` (`Spec/UpdDepth.lean`): if the trie is canonical and all its keys have the
  inserted key's length, the depth facts `upsert_diverged_root` assumes hold (the head's subtree is
  canonical with keys of the remaining length), and the new trie is again canonical with keys of that
  length. The other three updates now also keep the root without a parent.
- `upsert_revealed_sinv`, `upsert_empty_sinv` (`Spec/UpdStep.lean`), `upsert_nochild_root` and
  `upsert_diverged_root`: after each of the four updates the cursor's stack is again a valid seek
  stack for the inserted key (so the next `seek` may start from it), the arena grows by at most 0, 0,
  1 and 3 nodes, and no new `EmptyRoot` node appears.
- `remove_leaf_spec` (`Spec/DelLeaf.lean`): removing a missing key is a no-op. Removing the last leaf
  creates an empty root and resets the cursor to the base path. Otherwise `remove_child` clears
  exactly one mask bit and erases its dense child. The remaining slots stay canonical, and their
  number is the population count of the new mask (`Spec/DelSlots.lean`, `Spec/DelPrune.lean`).
- `collapse_branch_spec`, `pruned_unary` (`Spec/DelCollapse.lean`, `Spec/DelLift.lean`): if only
  one child remains, prepend the old extension and the remaining nibble to that child's short key.
  A remaining branch moves to a fresh slot under a new extension. Redirect the parent or root
  and free the obsolete nodes. This preserves the entries, even if the deleted slot is reused,
  and the result is canonical again.
- `apply_leaf_update_spec` (`Spec/UpdLoop.lean`): a touch, a nonempty write or a deletion (a
  `Changed` update with an empty value) keeps the loop invariant `LInv` (the arena invariants above,
  `EmptyRoot` only at the root, the cursor a seek stack whose path starts with the subtrie's path, the
  root denoting an empty or canonical trie whose keys all have the same length) and applies the update
  to the trie. On a fully revealed canonical trie the seek never ends at a blinded node or a subtrie and
  no proof is requested.
- `update_leaves_spec`: for updates whose paths all have the same length and start with the subtrie's
  path, `update_leaves` (cursor reset, the loop, the drain back to the root) keeps the arena invariants
  (`AInv`), leaves the subtrie's path and proof requests alone, adds at most 3 nodes per update, and
  the root then denotes the trie with every update applied in order (`UpdsOf`). The proof does not
  need the input to be sorted.
- `StackMoves.cache`, `Pending.finish` and `Edit.commit` (`Spec/UpdCache.lean`): any stale cache is
  above a dirty node still on the stack. Editing a subtree makes every rewritten node dirty or free,
  except for the parent slot redirected to the new dirty head. Popping a dirty node marks both its
  logical parent and that parent's physical branch dirty. After the drain only the parentless root
  remains on the stack, so every cached reference is right.
- `update_leaves_ready`, `update_leaves_root` (`Spec/UpdRoot.lean`): with 64-nibble paths, a correct
  initial cache, no trie-update collection, leaf values shorter than 2^30 bytes, and room for three
  slots per update, a nonempty result is ready for the subtrie hashing pass. At the empty base path,
  passing the returned arena, root index and buffers to `root()` gives EthLib's root of a list model
  which applies the updates in order. Paths are already hashes: `pathTrie` packs them into bytes and
  doesn't hash the keys again. This composition covers a single fully revealed arena (no embedded
  subtries). It is not a proof of the parallel update dispatcher.

`update_leaves` is extracted with its loop body as `apply_leaf_update` (a `while` loop calling a
helper, which Aeneas translates, where the `for` loop over `iter().enumerate()` was not).
For deletion, the proof assumes trie-update collection is disabled (`UpdateMode`). This restriction
is not needed for touch and upsert batches. No proof of sortedness or uniqueness is needed:
later writes overwrite earlier writes to the same path.

`RethTrieSparse/Axioms.lean` fails the build if a guarded theorem uses `sorry` or an axiom beyond
Lean's standard three and the opaque items it lists.

## What is trusted

- **Charon and Aeneas**: that the generated `Types.lean` and `Funs.lean` mean what the Rust code does.
  The extraction builds with debug assertions off, as in release builds, and with `tracing` replaced by
  a no-op stand-in (`stubs/`), so logging is not part of the model.
- **The hand-written models** (`TypesExternal.lean`, `FunsExternal.lean`, `Model.lean`) of the code
  the extraction does not cover. The operations used on successful paths are definitions.
  External types, formatters and hashing methods still mentioned by the theorems are listed
  by the [axiom guards](RethTrieSparse/Axioms.lean). In particular:
  - `Nibbles` is a list of at most 64 nibbles; `RlpNode` is at most 33 bytes; `TrieMask` is a `u16`
    and its iterator yields the set bits in order; `SmallVec` is a list.
  - `LeafNodeRef::rlp`, `ExtensionNodeRef::rlp` and `BranchNodeRef::rlp` append EthLib's encoding
    of the node, then reference the buffer with `RlpNode::from_rlp`: the bytes themselves below 32
    bytes, otherwise `0xa0` and the Keccak-256 (EthLib's implementation) of them.
  - `Nibbles` operations fail where the Rust code's behaviour is undefined (`slice_unchecked` out of
    range, `push_unchecked` past 64).
  - `Vec::pop`, `clear`, `shrink_to`/`shrink_to_fit` (identity: capacity is not modelled),
    `mem::take`, `Option`'s `?`, and the `Clone` impls of `Copy` types.
  - Bitmap helpers model 64-bit population count and trailing zeros by testing the bits in
    order. Vector truncation takes a prefix. Capacity is represented by length; the proof of
    `shrink_excess_capacity` shows the result is independent of the capacity read.
  - `blinded_proof_parent` is extracted. The external `ProofV2TargetParent` model distinguishes
    no parent from a parent at depth zero and fails on depths of 64 or greater, as in Rust.
    `Option::map_or` calls the provided function for a present value.
  - Proof-node replacement uses an empty path and `EmptyRoot`. The error payload is erased
    to unit: only the success result occurs in the extracted subtrie reveal loop.
  - `Option::get_or_insert_default` returns the existing or default value with `some` as
    the write-back function. The trie-update maps (`HashMap`, `HashSet`) carry no data,
    clearing them returns unit and their iterators are empty. Neither `new(false)` nor
    `set_root(p, false)` selects the collection branch. The request queue is a vector;
    its contents are modelled.
- **Rayon**: the one-line generic `map_in_parallel` helper is modelled by Aeneas's
  `List.mapM_with_length`. For independent, owned inputs, collecting the results of a
  vector's parallel iterator into a vector preserves input order and applies the supplied
  function to each element. The worker that calls `update_cached_rlp` is extracted.
  Scheduling, resource exhaustion and Rayon's implementation are not verified.
- **EthLib's definitions** (`encode`, `unencoded`, `encodeInternalNode`, `nibbleListToCompact`,
  `patricialize`, `root`).
- **Lean's kernel**.

## Not covered

- Collecting trie updates (`updates: Some(_)` in `encode_dirty_branches`).
- Updating an upper arena with embedded subtries (including the separate
  `maybe_collapse_or_remove_branch` loop), as opposed to `ArenaSparseSubtrie::update_leaves`.
- Fetching the requested proofs from a provider or automatically retrying deferred updates.
  A deferred write has **not** been applied by this batch.
- `NodeArena::iter`: the shared iterator adapter is not translated.
- The rest of `ArenaParallelSparseTrie` (parallel proof dispatch, subtrie scheduling, upper-arena pruning and compaction).
- The debug assertions about leaf counts, and the numerical accuracy of the counters.
- Callers outside the model are not checked against the preconditions here.

## Running

```bash
# Lean, at the version in lean-toolchain
curl https://elan.lean-lang.org/elan-init.sh -sSf | sh
lake exe cache get
lake build
# Optional: replay the declarations and their imports in a fresh Lean environment.
lake env leanchecker --fresh RethTrieSparse
```

To regenerate the model after changing the Rust code, put `charon` (built from the commit in
`charon-pin`) and `aeneas` (release `nightly-2026.12.11-0a8562f`) on `PATH` and run `./extract.sh`.
Never edit `Types.lean`, `Funs.lean` or the `*_Template.lean` files by hand. The templates list the
external functions the model needs; when they change, update `FunsExternal.lean` to match.

## Layout

| File | |
|---|---|
| `extract.sh`, `stubs/` | Charon + Aeneas invocation, no-op `tracing` |
| `RethTrieSparse/Types.lean`, `Funs.lean` | generated model |
| `RethTrieSparse/*External_Template.lean` | generated list of external items |
| `RethTrieSparse/TypesExternal.lean`, `FunsExternal.lean`, `Model.lean` | hand-written models (trusted) |
| `RethTrieSparse/Spec/NodeArena.lean` | `NodeArena` and `BranchChild` |
| `RethTrieSparse/Spec/Encoding.lean` | the encoders, against EthLib |
| `RethTrieSparse/Spec/Abstract.lean`, `AbstractRoot.lean` | abstract trie; its root is EthLib's |
| `RethTrieSparse/Spec/WalkDefs.lean` … `WalkMain.lean` | the hashing walk, `update_cached_rlp` |
| `RethTrieSparse/Spec/RootSize.lean` | the root's encoding is a hash |
| `RethTrieSparse/Spec/Root.lean` | `update_subtrie_hashes` and `root()` |
| `Spec/Blind.lean`, `SparseView.lean`, `SparseFrame.lean` | hidden edges and completed images |
| `Spec/Decode.lean`, `Hydrate.lean`, `Reveal.lean` | decoding and opening a proof node |
| `Spec/ProofPath.lean` … `RevealLoop.lean` | prefix order and the reveal batch |
| `Spec/Cut.lean`, `Marks.lean` | pruning a cached edge and marking live handles |
| `Spec/Sweep*.lean` | bitmap scans, recycling, compaction and handle relocation |
| `Spec/Copy*.lean`, `Prune.lean` | the copy frontier, epoch decisions and pruning to root |
| `Spec/Upd*.lean`, `Del*.lean` | leaf edits, branch collapse, cache invalidation and requests |
| `Spec/Remaining.lean`, `Cycle.lean` | compose pruning, proof batches, edits and hashing |
| `Spec/Reread.lean`, `History.lean` | reuse the returned state across batches and root calls |
| `Spec/Initialize.lean`, `Lifecycle.lean` | the public constructor and root proof through to the final root |
| `RethTrieSparse/Axioms.lean` | trust-base check |
