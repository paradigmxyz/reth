module

public import EthLib.Serialization.Proofs.Rlp.Bound
public import EthLib.Execution.Proofs.Trie.Root
public import EthLib.Serialization.Proofs.Rlp.Loops

/-! # Bounds on EthLib encodings, independent of the extracted Rust model -/

@[expose] public section

open EthLib.Base EthLib.Serialization.Rlp EthLib.Execution.Trie

namespace reth_trie_sparse.spec

theorem encode_hash (h : Hash32) :
    encode (.bytes ⟨h.toArray⟩) = .ok (⟨#[0xa0]⟩ ++ ⟨h.toArray⟩) := by
  have hs : (⟨h.toArray⟩ : ByteArray).size = 32 := by simp [ByteArray.size]
  simp only [encode, encodeBytes, isSingleLowByte, hs]
  simp [lengthPrefix, PayloadKind.offset, Bind.bind, Except.bind, Pure.pure, Except.pure]

theorem length_packNibbles' :
    (x : List Nibble) → (h : x.length % 2 = 0) → (packNibbles x h).length = x.length / 2
  | [], _ => rfl
  | [_], h => by simp at h
  | _ :: _ :: rest, h => by
    simp only [packNibbles, List.length_cons, length_packNibbles' rest]
    omega

theorem size_hp (x : List Nibble) (isLeaf : Bool) :
    (nibbleListToCompact x isLeaf).size ≤ x.length / 2 + 1 := by
  unfold nibbleListToCompact
  split
  · simp [ByteArray.size, length_packNibbles']
    omega
  · simp [ByteArray.size, length_packNibbles']
    omega

theorem encode_bytes_small (d : ByteArray) (h : d.size < 2 ^ 32) :
    ∃ e, encode (.bytes d) = .ok e ∧ e.size ≤ d.size + 9 :=
  let ⟨e, he, hle, _⟩ := encode_bytes_exists_ok d (by omega)
  ⟨e, he, hle⟩

end reth_trie_sparse.spec
