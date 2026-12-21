# offset-keyset

Self-written public toy example; no application code.

Expected winner: `kf:offset-keyset` (measured, not hard-coded). A real unique NOT NULL primary key has gaps (id = 2*i). The original scans wide heap rows up to the offset. The candidate locates the actual key boundary in a narrow, all-visible index, then reads only the requested page. Run the shared SQL fixture setup and VACUUM from ../../README.md.

Counterexample: skip.json orders by a repeated payload, not the declared unique key. It must skip. A false unique declaration also fails database index verification in tests.

Run with `--workdir ./.snail-work/offset-keyset --mode quick` and stdin from
`examples/known-fixes/offset-keyset/manifest.json`, following
[the setup instructions](../../README.md). For the counterexample use `skip.json`
and inspect the corresponding rule's explicit `skipped: ...` reason.
No declaration or candidate source label bypasses correctness/timing checks.
Use precise mode to report confidence intervals; environmental noise can keep
the original or select another candidate.
