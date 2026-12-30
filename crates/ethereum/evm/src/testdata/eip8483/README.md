The EIP-8483 runtime fixtures are the validator, builder and standalone leanXMSS
verifier bytecode from `tests-heze-devnet@v4.1.0` at
`cdef34d84708350fc8a0ed558bebcb88aea61e6e` in the execution specs.

`builder.hex` and `nonzero-leaf.hex` encode `builderProofs[0]` and
`validatorProofs[1]` from that revision's `leanxmss_pop_chain_1.json` for chain ID 1.
The validator test inserts the 40-byte VRF data and
two-byte sweep threshold before the proof. The consolidation uses the first
BLS key, 32 zero bytes and the second BLS key without a proof.

The XMSS key is 40 bytes and the proof is 2,264 bytes. Validator and builder
records are 150 and 108 bytes, including the source address.
