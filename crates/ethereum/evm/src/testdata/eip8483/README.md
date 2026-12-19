The EIP-8483 runtime fixtures are the validator, builder and standalone leanXMSS
verifier bytecode from the Hegota devnet 1 specification at `35150b7f`.

`builder.calldata` and `nonzero-leaf.calldata` use the first and second chain ID 1 proofs from
`leanxmss_pop_chain_1.json` at `ae0d9ae76297cf71119929b10c9074ded6a61e90`
in the execution specs. The validator test inserts the 40-byte VRF data and
two-byte sweep threshold before the proof. The consolidation uses the first
BLS key, 32 zero bytes and the second BLS key without a proof.

The XMSS key is 40 bytes and the proof is 2,264 bytes. Validator and builder
records are 150 and 108 bytes, including the source address.
