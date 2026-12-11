//! The Merkle-Patricia trie node encoding, as Ethereum's yellow paper (appendices B, C and D)
//! defines it, written as Verus spec functions.
//!
//! Byte strings are `Seq<u8>` and nibble paths `Seq<u8>` with every element below 16. Nothing here
//! is trusted except [`keccak256`], which is left uninterpreted: proofs may use only that it
//! returns 32 bytes.

use vstd::prelude::*;

verus! {

/// The big-endian bytes of `n`, without leading zeros (empty for zero).
pub open spec fn be_bytes(n: nat) -> Seq<u8>
    decreases n,
{
    if n == 0 {
        Seq::empty()
    } else {
        be_bytes(n / 256).push((n % 256) as u8)
    }
}

/// An RLP length prefix: `offset` is `0x80` for strings and `0xc0` for lists.
pub open spec fn rlp_header(offset: nat, len: nat) -> Seq<u8> {
    if len < 56 {
        seq![(offset + len) as u8]
    } else {
        seq![(offset + 55 + be_bytes(len).len()) as u8] + be_bytes(len)
    }
}

/// The RLP encoding of a byte string. A single byte below `0x80` is its own encoding.
pub open spec fn rlp_string(b: Seq<u8>) -> Seq<u8> {
    if b.len() == 1 && b[0] < 0x80 {
        b
    } else {
        rlp_header(0x80, b.len()) + b
    }
}

/// The RLP encoding of a list, given the concatenated encodings of its items.
pub open spec fn rlp_list(payload: Seq<u8>) -> Seq<u8> {
    rlp_header(0xc0, payload.len()) + payload
}

/// Every element is a nibble.
pub open spec fn is_nibbles(p: Seq<u8>) -> bool {
    forall|i: int| 0 <= i < p.len() ==> #[trigger] p[i] < 16
}

/// Nibbles packed pairwise into bytes, high nibble first. `p` has even length.
pub open spec fn pack(p: Seq<u8>) -> Seq<u8>
    decreases p.len(),
{
    if p.len() < 2 {
        Seq::empty()
    } else {
        seq![(p[0] * 16 + p[1]) as u8] + pack(p.subrange(2, p.len() as int))
    }
}

/// The hex-prefix encoding of a path (yellow paper, appendix C): a flag nibble (2 for a leaf, plus
/// 1 when the path has odd length), the odd path's first nibble or a zero pad, then the path.
pub open spec fn hex_prefix(p: Seq<u8>, leaf: bool) -> Seq<u8> {
    let flag: nat = if leaf { 2 } else { 0 };
    if p.len() % 2 == 1 {
        seq![((flag + 1) * 16 + p[0]) as u8] + pack(p.subrange(1, p.len() as int))
    } else {
        seq![(flag * 16) as u8] + pack(p)
    }
}

/// A leaf node: the hex-prefixed remaining key and the value, each RLP-encoded as a string.
pub open spec fn leaf_rlp(key: Seq<u8>, value: Seq<u8>) -> Seq<u8> {
    rlp_list(rlp_string(hex_prefix(key, true)) + rlp_string(value))
}

/// An extension node: the hex-prefixed key and the child's reference, already RLP-encoded.
pub open spec fn extension_rlp(key: Seq<u8>, child: Seq<u8>) -> Seq<u8> {
    rlp_list(rlp_string(hex_prefix(key, false)) + child)
}

/// TRUSTED (uninterpreted): Keccak-256.
pub uninterp spec fn keccak256(b: Seq<u8>) -> Seq<u8>;

/// TRUSTED: a Keccak-256 digest is 32 bytes.
pub broadcast axiom fn axiom_keccak256_len(b: Seq<u8>)
    ensures
        (#[trigger] keccak256(b)).len() == 32,
;

/// How a parent refers to a node with encoding `enc`: inline when shorter than 32 bytes,
/// otherwise as the RLP string of its Keccak-256 hash.
pub open spec fn node_ref(enc: Seq<u8>) -> Seq<u8> {
    if enc.len() < 32 {
        enc
    } else {
        seq![0xa0u8] + keccak256(enc)
    }
}

} // verus!
