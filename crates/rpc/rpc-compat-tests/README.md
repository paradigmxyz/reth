# RPC compatibility tests

Runs Execution APIs `.io` conversations against an embedded Reth node using the
fixture genesis, chain, and forkchoice. Responses use the shared RPC compatibility
comparer. Variable results and fixture trace callbacks decode existing Reth/Alloy
RPC types; they do not perform OpenRPC schema validation. Fixture JavaScript
assertions run with Boa. Unsupported result types or callback references fail.

From the workspace root, point the runner at an Execution APIs checkout:

```sh
cargo run --locked -p reth-rpc-compat-tests -- --fixture /path/to/execution-apis --check
cargo run --locked -p reth-rpc-compat-tests -- --fixture /path/to/execution-apis
```

Use `--include 'eth_call/*'` or `--exclude 'debug_*'` to filter canonical test IDs.
`--timeout-secs` sets the request timeout; `--fail-fast` stops on an unexpected
result. JSON-RPC error codes are compared; diagnostic messages are ignored.
`--check-error-data` also compares optional error data.

`expected-failures.txt` contains exact test IDs with comments explaining each
known incompatibility. Expected failures still execute. Unexpected passes,
unknown IDs, empty selections, and unexpected failures fail the run. Transport
errors cannot be waived. JSON and JUnit reports are written to `target/rpc-compat`.

The `rpc-compat` workflow defaults to `ethereum/execution-apis`, branch `main`.
For cross tests, run it manually with `fixture_repository` and `fixture_branch`.
The checked-out revision is recorded in the report.
