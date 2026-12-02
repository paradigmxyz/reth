# EF fixture runner

Run a fixture file, a directory of fixtures, or a release's `fixtures` directory:

```sh
cargo run --release -p ef-test-runner -- reorgtest /path/to/fixtures --workers 4 --progress
```

`blocktest` imports `blockchain_tests`, `enginetest` runs `blockchain_tests_engine`, and
`reorgtest` runs `blockchain_tests_engine_reorg`. Reorg fixtures each launch a fresh local Ethereum
node with their genesis allocation and fork schedule. They exercise the real Engine API,
Ethereum RPC, payload builder and transaction pool without Docker or Hive. Datadirs use the system
temporary directory (`TMPDIR` on Linux).

The reorg runner supports all ten step types, including labelled side chains, explicit
head/safe/finalized states, client-built payloads, canonical blocks, account state, receipts,
logs and transaction status. It selects the first matching legal outcome and immediately runs
that outcome's branch before continuing. Disputed outcomes are accepted as specified by the
fixture and identified in client logs. Transport errors and request timeouts fail the fixture;
they cannot satisfy an expected JSON-RPC rejection.

Transaction status observations wait up to five seconds for the preferred status before accepting
another listed status. Before retrieving a payload, the runner waits for the builder's requested
transaction inclusion and exclusion conditions for the same bounded period, then verifies the
actual RPC response. The runner uses Reth's normal reorg behavior;
`minReorgDepth` does not change it, since Reth has no corresponding capacity-limit setting.

Use `--bal-sequential` to select sequential block execution, `--bal-report` to report the executor,
and `--storage.v2=false` to exercise the legacy storage layout. The node's normal storage layout
is the default. Like `enginetest`, reorg scripts use a raised persistence threshold to keep fixture
blocks in memory until shutdown. Disk unwinds, peer-sync delivery and process restarts require
separate node or Hive tests.

Verdicts are printed as a JSON array on stdout. `--progress` prints each verdict on stderr;
`RUST_LOG=info,engine::tree=debug` adds client logs there, including the selected reorg outcomes.
Exit status is 0 if every fixture passes, 1 for fixture failures, and 2 for discovery, loading,
empty-input or shutdown failures. The EF fixture workflow also replays failed cases individually
with client logs, preserving their original verdicts.
