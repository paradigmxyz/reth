# Sparse-trie generator policy

Rift is the coverage-guided fuzzer; its autopilot revises the fresh-input generator.
An objective is a saved input whose verdict reports a difference between the two tries.
Inputs are version-4 JSON tapes: a fixture seed and exactly sixteen rounds, each with
at most thirty-two actions and four updates per batch. Actions update accounts/storage,
reveal proofs, prewarm, prune, snapshot or clone; a serialized tape fixes execution.
[README.md](README.md) describes the full schema and fixed root/update checks.

Improve fresh inputs for differential execution of the persistent and existing arena sparse
tries. Rift may change only `src/generator.rs`; the input format remains
`sparse-trie-differential-v4`.

Use live source coverage to find trie paths the corpus misses, then change the generated
operation sequences, key structure, leaf values, pruning cutoffs or snapshot histories to reach
them. Preserve the bounded version-4 input format and deterministic output for a given seed.
The initial generator delegates to the same input generator as the original workload.

Execution, validation, mutation operators, the 72 initial corpus inputs, assertions, coverage
instrumentation and differential verdicts are fixed outside the allowed file. A generator
revision changes only fresh inputs; it cannot replace those components. Do not add target
execution, callbacks, threads, external processes, file or network access to the generator.

Keep changes on a separate generator branch, not the persistent-trie implementation PR.
Use Rift's `get_coverage` revision filter to compare sites reached directly by a revision's
fresh inputs, and compare its saved objectives with the predecessor's. Corpus
maturity and mutation ancestry are not evidence of a generator improvement. A seed remapping
alone is not a substantive improvement. If the evidence supports no useful change, say so.
