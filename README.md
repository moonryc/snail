# snail

## What snail is

snail is a local CLI that selects a correct, faster TS/JS or Python function, or PostgreSQL
or SQLite query from supplied candidates using a JSON manifest, generated correctness
checks and measured timings. It is one Rust binary with no runtime installs,
downloads, telemetry or updates. macOS only today for the complete TS/JS workflow,
with the official nodejs.org Node 24+ build for TS/JS; Python has a separate native CPython requirement; PostgreSQL is optional (the SQL-only
workflow also runs on Linux). See the quick start below.

**v1.2.0:** strict manifest v1, workdir-only atomic reports and hash/timing cache,
checked TS/JS and isolated PostgreSQL evaluation, repo-Prettier formatting before
checks/timing, doctor/init/source-range adoption, installed-package allowlists,
deterministic known-fix proposals,
exploratory quick mode and adaptive precise timing. Candidates must pass every
correctness check, every timed output check and post-timing checks before selection.

## Python execution

The development tree includes a native Python function backend for explicitly
selected macOS shared 64-bit release GIL CPython 3.12. Runtime, source-range,
package, resource, measurement and build restrictions are described in the
[Python guide](docs/python.md). Python CLI integration is in progress; no release
or final gate is implied.

## SQLite queries

On macOS, snail checks and times read-only SQLite queries against one trusted,
offline template database, each variant in its own owned read-only worker. The
verdict holds for that template's data size only. Linux and other platforms
refuse SQLite execution with exit 6. See the [SQLite guide](docs/sqlite.md).

## Query counts for ORM tests

Use [`kind: "query_count"`](docs/query-count.md) to run a trusted repository test
against independent code copies and template database clones. Passing rewrites
need repeatable query-call counts, a 20% reduction (configurable, minimum 10%) and
no more than 10% extra rows. No timing verdict is used. Requires a disposable
local PostgreSQL 14+ server with `-c shared_preload_libraries=pg_stat_statements`.
Never use a shared/dev server. Database inventory and clone-only LOGIN checks
refuse unsafe configurations before tests run; [setup](docs/query-count.md)
requires explicit administrator CONNECT provisioning.

## Adoption

`snail init --lang ts` (or `sql`) prints a strict manifest scaffold. Add
`--code-file source.ts --lines 10-16` for an existing function, or
`--workdir ./.snail-work/run init --lang ts --out manifest.json` to write inside the workdir.
See [init scaffolds](docs/init.md).

Manifests can reference read-only `code_file` line ranges; use `--manifest FILE`
for paths relative to the manifest directory. Exported declarations and single
class methods are supported; repository tools link installed dependencies rather
than copying them (`link_readonly` adds other dependency directories; links
require macOS). See [source ranges](docs/manifest.md#read-only-source-ranges).

Run `snail doctor --json` for bounded local readiness checks (exit 7 on a
failed check). Optional `--pg-url URL` checks PostgreSQL reach/CREATEDB without
changing databases. A local metadata-only usage journal is enabled; disable with
`--no-usage-log` or `SNAIL_USAGE_LOG=off`. See [doctor and usage](docs/adoption.md).

## Quick start

Run these commands from the repository root.

Requires Rust's populated dependency cache; TS/JS also requires macOS and official
Node 24+. No runtime installs or downloads.

```sh
cargo fetch --locked             # once, build-time only
cargo build --locked --offline
# TypeScript (function entry, deterministic typed inputs):
./target/debug/snail --workdir ./.snail-work/run-ts --mode quick < tests/fixtures/full.json
# PostgreSQL: use your own dedicated local throwaway server; see docs/sql.md.
export PG_URL=postgres://postgres:snail_fixture_only@127.0.0.1:55440/postgres
./target/debug/snail --workdir ./.snail-work/run-sql --pg-url "$PG_URL" pg-template \
  --template snail_tpl_known_fixes \
  --from examples/known-fixes/offset-keyset/fixture.sql
./target/debug/snail --workdir ./.snail-work/run-sql --mode quick --pg-url "$PG_URL" \
  < examples/known-fixes/in-any/manifest.json
```

Stdout is winning code only (or the unchanged original). Reports go to
`.snail-work/run-ts/report.json` and `.snail-work/run-sql/report.json`; `--report nested/result.json`
is relative to the workdir. Exit codes: **0** success (including original retained),
**2** usage, **3** invalid manifest, **4** unsupported, **5** reserved/no candidate,
**6** runtime unavailable, **70** internal/report failure; signals use 130/143.
See [the complete exit-code table](docs/exit-codes.md).

**TS/JS runtime: macOS + sandbox-exec + official nodejs.org Node 24+ build.** Other platforms refuse TS/JS
execution (exit 6), never fall back to unsandboxed execution. SQL runs on Linux/macOS
with an explicit caller-supplied PostgreSQL URL and tool-only template. Read the sandbox
limits and empirical-correctness caveats before submitting untrusted code.

```sh
# Once, populate Cargo's dependency cache (build-time only):
cargo fetch --locked
cargo build --locked --offline
./target/debug/snail --workdir ./.snail-work/run --report report.json --mode quick < tests/fixtures/full.json
# stdout: winning code only; details: ./.snail-work/run/report.json (NOT ./.snail-work/run/run/report.json)
```

For JS/TS, `--mode quick` has a ten-second total wall budget (eight seconds for evaluation,
two reserved for cleanup/report/output) and three exploratory samples targeting
2 ms each. It stops at round boundaries and reports **quick budget reached** with
complete measurements retained. Incomplete correctness checks always retain the
original; checks are never reduced to fit. Default `precise` uses adaptive 8–128
samples targeting 20 ms and a sixty-second cap. See [cache policy](docs/cache.md).
`--report <FILE>` is relative to workdir, not cwd: use `--workdir ./.snail-work/run
--report report.json` for `./.snail-work/run/report.json` (not `--report ./.snail-work/run/report.json`,
which would write `./.snail-work/run/.snail-work/run/report.json`). It must stay inside workdir. No code is emitted until the atomic
report is complete. Retaining the original is exit 0, including failed candidates;
the report explains what was checked, failed, skipped, or incomplete.
SQL uses the same quick evaluation budget, but separately bounded scratch DROP
cleanup includes PostgreSQL's forced checkpoint: up to 30 seconds per attempt
with the existing fallback retry, and a 500 ms lock timeout. Consequently SQL
quick runs can exceed ten seconds on busy/slow storage; query limits are unchanged.

Sizes scale **one collection**, including an array inside an object argument:
explicit `scale: true`, otherwise the first array in depth-first argument/field
order (falling back to the first string). Nested arrays/strings stay small.
Scalar-only inputs use one measured input size with the same gain floors and
can win, labelled `verdict_basis: "unscaled"` (not a size-scaling claim). Nullable values
and optional object fields have generated edge coverage. The stderr summary
shows verdict basis, scaled path, and a memo-sensitive warning for small domains
without distinct timed content; stdout remains code only;
see the [type grammar](docs/manifest.md#type-description-grammar).

- [Known-fix proposals and readable mismatch diagnostics](docs/known-fixes.md)
- [Public examples](examples/README.md)
- [Supplemental real input sets and patch output](docs/workloads-and-patches.md)
- [Read-only relative source imports](docs/relative-imports.md)
- [Approved Python/SQLite design proposal](docs/design-python-sqlite.md)
- [Agent guide](docs/agent-guide.md)
- [Manifest/schema, examples, selection rule](docs/manifest.md)
- [Execution, sandbox, tests, equality, timing, repository checks, limitations](docs/execution.md)
- [PostgreSQL setup, manifest, safety, equality and timing](docs/sql.md)
- [SQLite manifest, admission, equality and timing](docs/sqlite.md)
- [Fixed exit-code table](docs/exit-codes.md)
- [Report fields and workdir containment](docs/report.md)
- [JSON Schema](docs/manifest.schema.json)

Fixtures are self-written public examples. Never benchmark proprietary code in
this repo; keep private code and data in a private workdir.
Filesystem output stays under `--workdir` except the opt-out metadata-only
[local usage journal](docs/adoption.md); SQL changes only explicit tool-only
template/scratch databases on the supplied server. Tests create their own
temporary directories. macOS CI installs Node 24 and checks (a separate Ubuntu postgres:18 job runs
the real SQL suite with `SNAIL_TEST_PG_URL`):

```sh
cargo fmt --check
cargo clippy --locked --offline -- -D warnings
cargo test --locked --offline
cargo build --locked --offline
```

## Full check

```sh
cargo fmt --check
cargo clippy --locked --offline --all-targets -- -D warnings
python3 scripts/test.py
cargo build --locked --offline
```

The runner discovers every Cargo test and reconciles executed counts. Isolated
correctness-only tests run in parallel; DB/timing groups stay serial. It prints per-group
wall times and keeps logs under `target/test-groups/`. `cargo test --locked
--offline` remains supported. SQL fixtures self-skip without an explicit
`SNAIL_TEST_PG_URL`; configure your own throwaway container to exercise them.

Known-fix proposals are enabled by default (`--known-fixes off` disables them).
They receive no trust and must pass exactly the same checks as supplied candidates.

For native Python, timing reuse is disabled and `--cache-timings` is ignored.
For other supported execution paths, cached timing may order/prune work, but never alone selects a winner: any reused
comparison needs fresh alternating confirmation at every timed size, inside
the same budget and with unchanged gain and regression floors. Reports distinguish
`timings: measured`, `cached (confirmed)` and `cached (unconfirmed, not selected)`.

Precise winners need **at least eight fresh samples per deciding variant**,
including cached confirmation. Quick uses three and remains exploratory.
The 10% floor is applied to conservative interval bounds, not just medians:
with equal 2–5% relative interval half-widths, the median gain in practice needs
roughly **13–19%** (about 13.5–18.6%), plus the 1 µs absolute floor (or stricter manifest floors).


Generated input contracts include unique object-key tuples, string samples/simple
patterns and enum values with virtual named enum imports; see
[the contract reference](docs/manifest.md#generated-input-contracts).

Existing idle, role-owned PostgreSQL fixture databases can be explicitly adopted
with [`pg-template --adopt NAME`](docs/sql.md#explicit-adoption-of-existing-templates),
without import or changes to any other database.
