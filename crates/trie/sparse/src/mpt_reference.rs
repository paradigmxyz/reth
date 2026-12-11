//! An executable Merkle-Patricia trie node encoder that Verus proves equal to the spec in
//! `crate::verus::mpt`.
//!
//! Nothing in the node uses it. Its tests compare it byte for byte with `alloy-trie`'s encoders,
//! which is the evidence behind the trusted `alloy-trie` specs in `crate::verus::alloy`: if those
//! specs described the wrong encoding, these tests would fail.

use alloc::vec::Vec;
#[cfg(verus_keep_ghost)]
use {crate::verus::mpt::*, vstd::prelude::*};

#[cfg(verus_keep_ghost)]
verus! {

/// `256^k`.
spec fn pow256(k: nat) -> nat
    decreases k,
{
    if k == 0 { 1 } else { 256 * pow256((k - 1) as nat) }
}

/// A number below `256^k` has at most `k` big-endian bytes.
proof fn lemma_be_bytes_len(n: nat, k: nat)
    requires
        n < pow256(k),
    ensures
        be_bytes(n).len() <= k,
    decreases n,
{
    if n != 0 {
        assert(k > 0);
        lemma_be_bytes_len(n / 256, (k - 1) as nat);
    }
}

/// Packing appends a byte per nibble pair.
proof fn lemma_pack_push(p: Seq<u8>, x: u8, y: u8)
    requires
        p.len() % 2 == 0,
    ensures
        pack(p.push(x).push(y)) == pack(p).push((x * 16 + y) as u8),
    decreases p.len(),
{
    if p.len() == 0 {
        reveal_with_fuel(pack, 2);
        assert(p.push(x).push(y).subrange(2, 2) =~= Seq::<u8>::empty());
        assert(pack(p.push(x).push(y)) =~= pack(p).push((x * 16 + y) as u8));
    } else {
        let q = p.subrange(2, p.len() as int);
        lemma_pack_push(q, x, y);
        assert(p.push(x).push(y).subrange(2, p.len() + 2int) =~= q.push(x).push(y));
        assert(pack(p.push(x).push(y)) =~= pack(p).push((x * 16 + y) as u8));
    }
}

} // verus!

/// Appends the big-endian bytes of `n`, without leading zeros.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(
    ensures
        final(out)@ == old(out)@ + be_bytes(n as nat),
    decreases n,
))]
fn push_be_bytes(out: &mut Vec<u8>, n: usize) {
    if n != 0 {
        push_be_bytes(out, n / 256);
        out.push((n % 256) as u8);
        #[cfg(verus_keep_ghost)]
        proof! {
            assert(final(out)@ =~= old(out)@ + be_bytes(n as nat));
        }
    }
}

/// Appends an RLP length prefix: `offset` is `0x80` for strings and `0xc0` for lists.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(
    requires
        offset == 0x80 || offset == 0xc0,
    ensures
        final(out)@ == old(out)@ + rlp_header(offset as nat, len as nat),
))]
fn push_rlp_header(out: &mut Vec<u8>, offset: u8, len: usize) {
    if len < 56 {
        out.push(offset + len as u8);
    } else {
        let mut len_bytes = Vec::new();
        push_be_bytes(&mut len_bytes, len);
        #[cfg(verus_keep_ghost)]
        proof! {
            assert(pow256(8) == 0x1_0000_0000_0000_0000) by (compute_only);
            lemma_be_bytes_len(len as nat, 8);
        }
        out.push(offset + 55 + len_bytes.len() as u8);
        out.extend_from_slice(&len_bytes);
        #[cfg(verus_keep_ghost)]
        proof! {
            assert(final(out)@ =~= old(out)@ + rlp_header(offset as nat, len as nat));
        }
    }
}

/// Appends the RLP encoding of the byte string `b`.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(
    ensures
        final(out)@ == old(out)@ + rlp_string(b@),
))]
fn push_rlp_string(out: &mut Vec<u8>, b: &[u8]) {
    if b.len() == 1 && b[0] < 0x80 {
        out.push(b[0]);
        #[cfg(verus_keep_ghost)]
        proof! {
            assert(final(out)@ =~= old(out)@ + rlp_string(b@));
        }
    } else {
        push_rlp_header(out, 0x80, b.len());
        out.extend_from_slice(b);
        #[cfg(verus_keep_ghost)]
        proof! {
            assert(final(out)@ =~= old(out)@ + rlp_string(b@));
        }
    }
}

/// The hex-prefix encoding of the nibble path `path`.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    requires
        is_nibbles(path@),
    ensures
        r@ == hex_prefix(path@, leaf),
))]
pub(crate) fn encode_hex_prefix(path: &[u8], leaf: bool) -> Vec<u8> {
    let flag: u8 = if leaf { 2 } else { 0 };
    let mut out = Vec::with_capacity(path.len() / 2 + 1);
    let mut i = if path.len() % 2 == 1 {
        out.push((flag + 1) * 16 + path[0]);
        1
    } else {
        out.push(flag * 16);
        0
    };
    #[cfg_attr(verus_keep_ghost, verus_spec(
        invariant
            is_nibbles(path@),
            i <= path.len(),
            (path.len() - i) % 2 == 0,
            out@ == hex_prefix(path@, leaf).subrange(0, 1) + pack(path@.subrange((path.len() % 2) as int, i as int)),
        decreases path.len() - i,
    ))]
    while i < path.len() {
        #[cfg(verus_keep_ghost)]
        proof! {
            lemma_pack_push(path@.subrange((path.len() % 2) as int, i as int), path[i as int], path[i + 1]);
            assert(path@.subrange((path.len() % 2) as int, i + 2int)
                =~= path@.subrange((path.len() % 2) as int, i as int).push(path[i as int]).push(path[i + 1]));
        }
        out.push(path[i] * 16 + path[i + 1]);
        i += 2;
    }
    #[cfg(verus_keep_ghost)]
    proof! {
        assert(path@.subrange((path.len() % 2) as int, path.len() as int) =~= if path.len() % 2 == 1 {
            path@.subrange(1, path.len() as int)
        } else {
            path@
        });
        assert(out@ =~= hex_prefix(path@, leaf));
    }
    out
}

/// Appends the RLP list whose items' concatenated encodings are `payload`.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    ensures
        r@ == rlp_list(payload@),
))]
fn rlp_list_of(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    push_rlp_header(&mut out, 0xc0, payload.len());
    out.extend_from_slice(payload);
    #[cfg(verus_keep_ghost)]
    proof! {
        assert(out@ =~= rlp_list(payload@));
    }
    out
}

/// The RLP encoding of a leaf node with remaining key `key` (nibbles) and value `value`.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    requires
        is_nibbles(key@),
    ensures
        r@ == leaf_rlp(key@, value@),
))]
pub(crate) fn encode_leaf(key: &[u8], value: &[u8]) -> Vec<u8> {
    let mut payload = Vec::new();
    push_rlp_string(&mut payload, &encode_hex_prefix(key, true));
    push_rlp_string(&mut payload, value);
    #[cfg(verus_keep_ghost)]
    proof! {
        assert(payload@ =~= rlp_string(hex_prefix(key@, true)) + rlp_string(value@));
    }
    rlp_list_of(&payload)
}

/// The RLP encoding of an extension node with key `key` (nibbles) and RLP-encoded child
/// reference `child`.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    requires
        is_nibbles(key@),
    ensures
        r@ == extension_rlp(key@, child@),
))]
pub(crate) fn encode_extension(key: &[u8], child: &[u8]) -> Vec<u8> {
    let mut payload = Vec::new();
    push_rlp_string(&mut payload, &encode_hex_prefix(key, false));
    payload.extend_from_slice(child);
    #[cfg(verus_keep_ghost)]
    proof! {
        assert(payload@ =~= rlp_string(hex_prefix(key@, false)) + child@);
    }
    rlp_list_of(&payload)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::keccak256;
    use alloy_trie::nodes::encode_path_leaf;
    use proptest::prelude::*;
    use reth_trie_common::{ExtensionNodeRef, LeafNodeRef, Nibbles, RlpNode};

    /// What `crate::verus::mpt::node_ref` says a parent stores for a node encoded as `enc`.
    fn node_ref(enc: &[u8]) -> Vec<u8> {
        if enc.len() < 32 {
            enc.to_vec()
        } else {
            [&[0xa0][..], keccak256(enc).as_slice()].concat()
        }
    }

    fn nibble_path() -> impl Strategy<Value = Vec<u8>> {
        prop::collection::vec(0u8..16, 0..=64)
    }

    // Values cross the 55-byte boundary where RLP switches to a long length prefix, and include
    // the single bytes that encode as themselves.
    fn bytes() -> impl Strategy<Value = Vec<u8>> {
        prop_oneof![
            prop::collection::vec(any::<u8>(), 0..=1),
            prop::collection::vec(any::<u8>(), 0..=120),
        ]
    }

    // A child reference is an inline node (under 32 bytes) or the 33-byte RLP of a hash.
    fn child_ref() -> impl Strategy<Value = Vec<u8>> {
        prop_oneof![
            prop::collection::vec(any::<u8>(), 0..32),
            any::<[u8; 32]>().prop_map(|hash| [&[0xa0][..], &hash[..]].concat()),
        ]
    }

    proptest! {
        /// `alloy_trie::nodes::encode_path_leaf` is the hex-prefix encoding.
        #[test]
        fn hex_prefix_matches_alloy(path in nibble_path(), leaf: bool) {
            let nibbles = Nibbles::from_nibbles(&path);
            prop_assert_eq!(&encode_path_leaf(&nibbles, leaf)[..], &encode_hex_prefix(&path, leaf)[..]);
        }

        /// The trusted spec of `LeafNodeRef::rlp`: it appends the leaf's encoding to the buffer and
        /// returns the reference to the whole buffer.
        #[test]
        fn leaf_rlp_matches_alloy(key in nibble_path(), value in bytes(), prefix in bytes()) {
            let nibbles = Nibbles::from_nibbles(&key);
            let mut buf = prefix.clone();
            let rlp_node: RlpNode = LeafNodeRef { key: &nibbles, value: &value }.rlp(&mut buf);
            let expected = [&prefix[..], &encode_leaf(&key, &value)[..]].concat();
            prop_assert_eq!(&buf, &expected);
            prop_assert_eq!(&rlp_node[..], &node_ref(&expected)[..]);
        }

        /// The trusted spec of `ExtensionNodeRef::rlp`, likewise.
        #[test]
        fn extension_rlp_matches_alloy(key in nibble_path(), child in child_ref(), prefix in bytes()) {
            let nibbles = Nibbles::from_nibbles(&key);
            let mut buf = prefix.clone();
            let rlp_node = ExtensionNodeRef::new(&nibbles, &child).rlp(&mut buf);
            let expected = [&prefix[..], &encode_extension(&key, &child)[..]].concat();
            prop_assert_eq!(&buf, &expected);
            prop_assert_eq!(&rlp_node[..], &node_ref(&expected)[..]);
        }
    }

    /// The trusted spec of `Nibbles`: at most 64 nibbles, each below 16.
    #[test]
    fn nibbles_are_nibbles() {
        let nibbles = Nibbles::from_nibbles(vec![0xf; 64]);
        assert_eq!(nibbles.len(), 64);
        assert!(nibbles.to_vec().iter().all(|nibble| *nibble < 16));
    }
}
