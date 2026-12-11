EIP-8483 test fixtures from ethereum/execution-specs at
4463bddf34d833759a704992182d0c7a15fb749e:

- `validator.bin` and `builder.bin` are the unmodified runtime bytecode from
  `packages/testing/src/execution_testing/forks/forks/eips/bogota/contracts/`.
- `builder.calldata` uses the first proof from `leanxmss_pop_chain_1.json` in
  that directory (chain ID 1). The validator test reuses it, inserting 36
  bytes of `0x11` after the XMSS key and before the signature.

These are the provisional single-tree leanXMSS contracts, not the older
bytecode in EIP-8483 at edba685d. The XMSS key is 36 bytes and the proof is
1894 bytes. Validator and builder records are 140 and 104 bytes, including
the source address. The runtime checks proofs; the execution client only
collects its output. Deployment is through ordinary transactions or genesis
allocation; activation does not inject code.
