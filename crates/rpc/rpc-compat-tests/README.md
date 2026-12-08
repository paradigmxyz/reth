# RPC compatibility tests

Runs Execution APIs `.io` conversations against an embedded Reth node using the
fixture genesis, chain, and forkchoice. Responses use the shared RPC compatibility
comparer. Variable results and fixture trace callbacks decode existing Reth/Alloy
RPC types; they do not perform OpenRPC schema validation. Fixture JavaScript
assertions run synchronously with Boa; promises and module loading are unsupported.
Unsupported result types or callback references fail. Scripts supplement exact
comparison unless the fixture header explicitly marks the case `speconly`.

From the workspace root, point the runner at an Execution APIs checkout:

```sh
cargo run --locked -p reth-rpc-compat-tests -- --fixture /path/to/execution-apis --check
cargo run --locked -p reth-rpc-compat-tests -- --fixture /path/to/execution-apis
```

Use `--include 'eth_call/*'` or `--exclude 'debug_*'` to filter canonical test IDs.
Cases share node state and execute in path order. Filters do not replay prerequisites;
run the full suite for state-changing cases such as `testing_commitBlockV1`.
`--timeout-secs` sets the request timeout; `--fail-fast` stops on an unexpected
result. JSON-RPC error codes are compared; diagnostic messages are ignored.
`--check-error-data` also compares optional error data.

`expected-failures.txt` contains exact test IDs with comments explaining each
known incompatibility. Expected failures still execute. Unexpected passes,
unknown IDs, empty selections, and unexpected failures fail the run. Transport
errors and malformed responses cannot be waived. JSON and JUnit reports are written
to `target/rpc-compat`.

The `rpc-compat` workflow defaults to `ethereum/execution-apis`, branch `main`.
For cross tests, run it manually with `fixture_repository` and `fixture_branch`.
The workflow passes the checked-out commit through `--fixture-revision` for the
report. Local runs can supply that option; otherwise the report records the fixture
path.
