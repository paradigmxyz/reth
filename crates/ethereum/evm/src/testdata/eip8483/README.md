EIP-8483 test fixtures from ethereum/execution-specs at
167dd231c4f3c7f456fd17007e329d3b5f53bc9a:

- `validator.bin` and `builder.bin` are the unmodified runtime bytecode from
  `packages/testing/src/execution_testing/forks/forks/eips/bogota/contracts/`.
- The calldata files use the first proof from `leanxmss_pop_chain_1.json` in
  that directory (chain ID 1). Validator data appends 32 bytes of `0x11` to
  the XMSS key before the signature.

These are the provisional single-tree leanXMSS contracts, not the older
bytecode in EIP-8483 at edba685d. The XMSS key is 36 bytes and the proof is
1894 bytes. Validator and builder records are 136 and 104 bytes, including
the source address. The runtime checks proofs; the execution client only
collects its output. Deployment is through ordinary transactions or genesis
allocation; activation does not inject code.
