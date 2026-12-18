The EIP-8483 runtime fixtures are the validator, builder and standalone leanXMSS
verifier bytecode from the Hegota devnet 1 specification at `35150b7f`.

`builder.calldata` uses the first chain ID 1 proof of possession from
`leanxmss_pop_chain_1.json` at `ae0d9ae76297cf71119929b10c9074ded6a61e90`
in the execution specs. The validator test inserts the 40-byte VRF data and
two-byte sweep threshold before the proof.

The XMSS key is 40 bytes and the proof is 2,264 bytes. Validator and builder
records are 150 and 108 bytes, including the source address.
