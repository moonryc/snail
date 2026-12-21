# await-loop

Self-written public toy example; no application code.

Expected winner: `kf:await-loop` (measured, not hard-coded). The independent injected async calls have 1ms of declared latency each. Promise.all overlaps latency while keeping item order and the identical scalar mock trace.

Counterexample: skip.json has an accumulator passed to the next call: this is a cross-iteration dependency, so the straight-line rule skips it.

Run with `--workdir ./.snail-work/await-loop --mode quick` and stdin from
`examples/known-fixes/await-loop/manifest.json`, following
[the setup instructions](../../README.md). For the counterexample use `skip.json`
and inspect the corresponding rule's explicit `skipped: ...` reason.
No declaration or candidate source label bypasses correctness/timing checks.
Use precise mode to report confidence intervals; environmental noise can keep
the original or select another candidate.
