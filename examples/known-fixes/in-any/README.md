# in-any

Self-written public toy example; no application code.

Expected winner: `kf:in-any` (measured, not hard-coded). The original expands an existing nonnullable array through an unnest subquery. ANY avoids that materialization, short-circuits matches, and preserves the existing array parameter interface. The three array sizes are 128, 1024, 4096. Uses the shared SQL template setup from ../../README.md. Fixed-position scalar lists and numeric literal lists are supported too, but PostgreSQL already optimizes many such lists and they need not win.

Counterexample: skip.json makes the array itself nullable. IN over unnest(NULL) is false whereas ANY(NULL) is NULL, so it must skip rather than deliberately change semantics.

Run with `--workdir ./.snail-work/in-any --mode quick` and stdin from
`examples/known-fixes/in-any/manifest.json`, following
[the setup instructions](../../README.md). For the counterexample use `skip.json`
and inspect the corresponding rule's explicit `skipped: ...` reason.
No declaration or candidate source label bypasses correctness/timing checks.
Use precise mode to report confidence intervals; environmental noise can keep
the original or select another candidate.
