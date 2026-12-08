EIP-8483 test fixtures from ethereum/execution-specs at
125ebfd7f1801e2b6d9ca3a5f3928ff56dd05fb1:

- `validator.bin` and `builder.bin` are the unmodified runtime bytecode from
  `packages/testing/src/execution_testing/forks/forks/eips/bogota/contracts/`.
- The calldata files use the first proof from `leanxmss_pop_chain_1.json` in
  that directory (chain ID 1). Validator data appends 32 bytes of `0x11` to
  the XMSS key before the signature.

These are the provisional single-tree leanXMSS contracts, not the older
bytecode in EIP-8483 at edba685d. The proof is 1556 bytes. The runtime checks
proofs; the execution client only collects its output. Deployment is through
ordinary transactions or genesis allocation; activation does not inject code.
