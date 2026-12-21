# batch-mock

Self-written public toy example; no application code.

Expected winner: `kf:batch-mock` (measured, not hard-coded). The declared batch adapter has one latency wait, returning the ordered scalar results and expanding to exactly the same logical scalar mock trace. The await-loop rule is disabled here to isolate batching; with both enabled either safe proposal can win.

Counterexample: skip.json removes the batch declaration: no implicit batch implementation is invented.

Run with `--workdir ./.snail-work/batch-mock --mode quick` and stdin from
`examples/known-fixes/batch-mock/manifest.json`, following
[the setup instructions](../../README.md). For the counterexample use `skip.json`
and inspect the corresponding rule's explicit `skipped: ...` reason.
No declaration or candidate source label bypasses correctness/timing checks.
Use precise mode to report confidence intervals; environmental noise can keep
the original or select another candidate.
