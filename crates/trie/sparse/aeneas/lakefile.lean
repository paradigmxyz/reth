import Lake
open Lake DSL

-- Lean model of `reth-trie-sparse` extracted with Charon + Aeneas, with proofs about it.
-- See README.md.

require aeneas from git "https://github.com/AeneasVerif/aeneas.git" @
  "0a8562fa5bf989a4ecfd7d89af51f6b70509142b" / "backends/lean"

-- Reference specification of the Merkle Patricia Trie and RLP (Yellow Paper appendices B-D).
require EthLib from git "https://github.com/ethereum/EthLib.git" @
  "ff2280535e7965374ec163ebc7f1572cc18c79df"

package «reth_trie_sparse_proofs» where
  leanOptions := #[⟨`weak.linter.dupNamespace, false⟩]

@[default_target] lean_lib RethTrieSparse {}
