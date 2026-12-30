# JSON report and workdir

`--workdir <DIR>` is mandatory. It is the only location where the running
application writes filesystem output: atomic reports, temporary harness/code/plan/profiles,
repository copies. No installs, downloads, telemetry, or updates. The optional hash/timing cache is
restricted to `<workdir>/cache/`; see [cache policy](cache.md). Missing
directories are created; a non-directory is refused. The application is one
Rust binary using an installed, sandboxed Node for TS/JS, or a caller-supplied
PostgreSQL server and tool-only template for [SQL](sql.md).

Default report is `report.json`. `--report nested/result.json` is relative to
workdir, not cwd. Absolute paths must remain inside the canonical workdir;
`..`, external symlink parents, final symlinks/directories are refused. The
workdir may itself be a symlink; its resolved target defines the boundary. The
caller must control the workdir and not concurrently replace paths/mounts.
Path containment alone is not the execution sandbox; see [execution](execution.md).

Validate the report path before launching code. Serialize report bytes, create
`.snail-report-<pid>-<attempt>.tmp` **beside the destination**, write + sync +
close, rename atomically over it. Existing reports survive write failures; no
stdout winner appears before report success. Cleanup removes temporary files on
normal errors; abrupt kill may leave them. Atomicity is not crash durability
(no directory fsync). No report is written on schema/unsupported/runtime-startup
errors. Per-variant execution/check/style/timing failures are instead recorded
in a successful report with original retention if needed.

## Fields

- `tool_version`: compiled package version.
- `timing_method`: method family used to collect the timing evidence. Older
  reports omit the field; infer it from `tool_version`.

  | Tool version | Timing method |
  |---|---|
  | 1.8.0 and earlier | `legacy` |
  | 1.9.0 | `symmetric-1` |
  | 1.9.1 onward (until the method changes) | `symmetric-2` |

- `manifest_hash`: lowercase SHA-256 of compact canonical input JSON: recursively
  sorted object keys, arrays/code bytes preserved, serde_json rendering (not
  RFC 8785/JCS). Explicit defaults/nulls differ from omitted fields. Duplicate
  JSON keys follow serde_json last-wins; callers should emit unique keys.
- `mode`: quick / precise. `exploratory` is always true for quick verdicts,
  even when timings came from a precise cache entry. `quick_budget_reached`
  identifies a round/check wall cap. `total_wall_ms` includes CLI startup,
  parsing, checks, evaluation and cache work up to report serialization (the
  external process wall also includes atomic report/output/cleanup).
- `max_samples_per_size`: maximum fresh measured samples per variant and size
  in the primary run (128 precise, 3 quick); also the maximum fresh pairs in
  each cache confirmation. Warmups and imported historical samples do not
  count against this cap.
- `pre_run_estimate` (precise only, after complete primary calibration):
  `{setup_ms, round_ms, min_rounds, min_estimated_ms, max_rounds, estimated_ms,
  limit_ms, limit_enforced}`. `limit_enforced` is false for PostgreSQL and true
  for worker-backed evaluation. Setup is elapsed setup/check/calibration time plus an allowance
  for final checks; the estimated round wall sums calibrated batches across
  sizes for surviving variants with fresh primary samples, plus the oracle.
  For worker-backed evaluation, only `min_estimated_ms = setup_ms + min_rounds *
  round_ms` (8 rounds) is compared against the 600 s limit. PostgreSQL reports
  the estimate for information; its 60 s evaluation budget governs sampling.
  `estimated_ms = setup_ms + max_rounds * round_ms` is the informational
  128-round worst-case projection, before
  adaptive stopping or the wall cap. Not present if calibration did not
  finish or all primary timings were imported. Named workload input sets
  report their respective projections under `input_sets`.
- Each measurements object has `check_digest` (SHA-256 of completed check
  fingerprints, never a correctness certificate) and `from_cache`; its `sampling_status` explicitly
  says `from cache` when precise timing summaries were reused. Correctness
  counters and post-check status always describe this run.
- `decision`: winner candidate ID or `original`; stable reason. Measured winner:
  `gain_thresholds_met_at_largest_size`; other TS/JS reasons: `no_candidates`,
  `no_qualifying_candidate`, `baseline_execution_failed`, `baseline_timeout`,
  `baseline_timing_incomplete: <reason>`. `original_not_repeatable` names the
  first differing check when the same original sees the same inputs again;
  `estimated_runtime_exceeded` means the precise 8-round projection exceeds
  600 s and suggests quick mode, fewer candidates, fewer or smaller sizes, or
  fewer cases. Both retain original (exit 0) and
  include `decision.guidance`, also printed on stderr. A violated original
  `inputs.must_differ` pair is instead a manifest error (exit 3, no report).
  Baseline failure retains original but does not
  certify it. `baseline_timeout` means a request to the original (correctness
  pass, calibration, timing or post-timing checks) exceeded the per-request
  timeout, or its worker was killed by the CPU-time limit. Only for that reason
  does `decision.guidance` include the timeout, its source, the
  phase/case, the approximate calls in that request and how to proceed (reduce
  the input first, or raise [`limits.request_timeout_ms`](manifest.md#fields)). The same line is
  printed on stderr as `snail: baseline_timeout: <guidance>`. A timeout at the
  shared evaluation budget (not the per-request timeout) keeps the budget reasons. SQL uses the same measured reasons, not a deferred placeholder.
- `verdict_basis`: `"scaled"` for three measured sizes, `"unscaled"` for one
  measured input size when no argument collection scales; null before discovery
  or for non-TS/JS evaluation. Unscaled inputs may win using the same ≥10% and
  ≥1 µs floors. `verdict_note` is "no input scaling: the gain is measured at a
  single input size" for unscaled runs, otherwise null. No complexity/scaling
  improvement is implied by an unscaled verdict.
- `memo_sensitive`: true when an unscaled input shape has no number/string/Date
  freshness leaf and cannot guarantee distinct timed content (e.g. boolean-only);
  false when distinct content is available or scaling applies; null before
  discovery/non-TS/JS evaluation. It is a review warning, not a correctness failure.
- Successful TS/JS runs print one stderr summary containing `verdict_basis`,
  `scaled_path` (JSON path, truncated to 200 characters), and `memo-sensitive`
  when flagged. Stdout remains code only. SQL has no TS/JS scaling summary.
- `candidates`: manifest order. `id`, `status` (`winner`, `passed` correctness but
  not selected, `failed`, `skipped` (schema precondition), `not evaluated`), `reason`,
  `not_selected_reason` (null for winner, specific shared selector diagnosis for
  losers),
  `measurements`, `style_checks`. Every evaluated loser gets a reason identifying
  output/error/mock mismatch, forbidden operation, execution/time/resource
  failure, tool failure, smaller-size regression, largest-size gain shortfall,
  incomplete timings, or a faster qualifying candidate.
- `runtime_versions`: `requested` original advisory object/null; actual
  `detected_node`; `detected_postgres` for SQL (null for TS/JS); explanatory status.
- `sqlite` (SQLite only): library version and compile options, template SHA-256,
  parameter types, verdict scope notes, `snapshot_cleanup`, and `connection`
  with the snapshot hash/size, page size/count, logical size, cache budget,
  mmap setting, heap limit, connection flags/limits, statement deadline and
  comparison policy verified by every worker. SQLite verdicts are always
  `verdict_basis: "unscaled"` with a fixed-template `verdict_note`. See
  [SQLite](sqlite.md).
- `original_measurements` and each candidate's `measurements`:
  - `timings_per_size`: actual `{size, samples, median_us, confidence_us:{lower,upper}}`.
    Empty/partial means no complete eligible timing set, never fabricated data.
  - `native_gain_floor` (optional): a local diagnostic for native parent-clock
    evidence at `size`, with `parent_noise_us`, `excess_trusted_phase_us`, and
    `minimum_confirmable_body_gain_us`. The noise is the observed baseline
    median-to-lower-bound plus candidate upper-bound-to-median uncertainty. The
    estimate combines that uncertainty with the applicable parent gain floors
    and the measured excess trusted-phase cost per call. `excess_by_phase_us`
    separates charged median `guards`, `encoding`, and `finalization` costs
    (the latter includes private GC and retained-value rehash). These separate
    medians need not sum to the aggregate excess median. It describes these
    observed intervals and costs, not a guarantee that another body improvement
    can be confirmed. It is not a qualification or replacement for one: both
    independent body-clock and parent-clock qualification rules are unchanged.
  - `confidence_level`: actual fixed-n IID order-statistic coverage (minimum
    across reported sizes), e.g. **0.75** at 3 samples and **0.9921875** at 8.
    Precise deciding intervals require at least 8 fresh samples and at least 95%
    fixed-n coverage. This is **not adaptive-stop coverage**. Conservative
    bound-to-bound gains qualify winners; a wide but separated pair can win.
    The 5% precision label is a stopping heuristic, not a selection gate.
  - `edge_cases_passed`: count of matching explicit/generated/benchmark checks,
    including both timezone sets; baseline count is its completed checks.
    Null means not completed/run. This is not a mathematical correctness proof.
  - `edge_cases_failed`: indexed case names plus canonical expected/actual previews (≤200
    characters each) on initial/post-timing check mismatches, or run failure
    details. Timed-call mismatches identify batch/size/call, without value previews; empty does not imply checks were run (inspect passed/null).
  - `samples_per_size`: measured sample counts (warmups excluded).
  - `sampling_status`: quick/exploratory, stable, bound decision resolved with a wide
    interval, unresolved at a real round cap, insufficient,
    wall-budget cap retaining complete rounds, or failure detail. An interval's
    sample unit is the per-round per-call average, not each individual call.
    Timeout/incomplete details include phase, variant, zero-based size index
    (n/a for non-size checks), and case/batch. Slowdowns use a positive slower
    factor and signed time change, never negative percent "gain"; both medians
    below the absolute floor are described as below the measurable floor.
  - `timed_calls_checked`: verified calls including warmups, excluding oracle
    precomputation; every measured result/error/mock trace must match.
  - `post_timing_checks_passed`: full check suite repeated on the same context.
- `style_checks`: each tool name and passed / failed + new diagnostics / skipped
  infrastructure reason. Empty if no repo, correctness already failed, or not run.
- `report_path`: resolved absolute report destination; the one intentional
  filesystem path in normal report metadata. It varies with workdir/report.
- `postgres`: SQL-only details (omitted for TS/JS): tool-only template,
  scratch_cleaned, ordering/writing policy, timeouts, seed, calibrated counts,
  target sample time, total wall time and original/winner EXPLAIN (ANALYZE,
  BUFFERS) text at the largest scale. [SQL semantics](sql.md#equality-timing-and-reports).
- `execution`: null for SQL; otherwise sandbox description, 192 MiB **heap** cap
  (not RSS), request timeout, shared budget, `startup_ms`, `validation_ms`,
  `total_wall_ms`, timezones, effective seed, and `input_types` (recursive effective
  domains/inference). `scaling` records `status` (`scaled`, `unscaled`, or
  `unknown` if checks failed before discovery), `path` (argument index then field
  keys, or null), `collection` (array/string or null), the selection rule,
  `memo_sensitive`, and `correctness_nested_array_lengths` (`[9,17,64]`).
  `iterations_per_sample` is the initial maximum (8);
  `calibrated_iterations_per_size` gives the primary run's calls per batch;
  `target_sample_us` is 2000 in quick mode and 20000 in precise mode (subject to memory/wall clamps). Startup
  includes setup/probe plus variant startup. Validation measures completed
  correctness requests. Total covers evaluation and worker cleanup, not parsing,
  atomic report writing, stdout, or final filesystem cleanup. These are wall
  metrics, not benchmark medians or performance-selection inputs.

No timestamps, full source code, environment dumps or routine host paths other
than the requested resolved `report_path` are added. Diagnostics/previews can include relevant paths, values or source fragments. Measured timing/report
bytes vary between runs; deterministic cases/hash/pure selection are separate
from performance repeatability. Code-only stdout still obeys the exact newline
policy. CI tests inspect actual pass/fail/timing counts and outside I/O effects,
not only process exit status.

SQL `postgres.ordering_policy` is `unordered multiset`, `exact row order`, or
`ordered peer groups; multiset within equal output keys`. `order_note` is null
when keys are reconstructible, otherwise `order not total: peers compared exactly`.
This grouping relaxes only peer order, never exact metadata/NULL/cell equality.


## Timing dispatch trace

`--timing-trace` adds `timing_trace` for maintainer diagnostics only. Each actor has a `role`,
`pair` identifying the finalist when in a confirmation pair, `variant`
(the original is 0 and candidates start at 1), total `events`, an
`operations` count map, and a SHA-256 fingerprint of the ordered dispatch
names and trusted scheduler coordinates. Compare fingerprints and operation
counts between like-for-like timed actors in the same input set and phase.
SQL confirmation actors may also include `confirm_checkpoints`: bounded
`{calls, sha256}` snapshots at confirmation batch boundaries. `calls` counts
confirmation dispatches, and each hash covers the actor history through that
prefix. Compare a retained completed prefix even if a later lap was discarded.
A difference means those recorded dispatch histories were not symmetric;
in a test that expects parity, investigate the scheduler or an early actor
failure. The selector does not enforce trace parity at runtime. The trace omits
source, argument values, replies, and protocol nonces; it is not a record of
every operation, a correctness check, or a timing result. Omit the flag when
collecting performance measurements.
If `truncated` is true, a trace limit was reached and actor comparisons are
incomplete. Workload runs can report multiple actor groups in input-set order.

## Known fixes and readable mismatches

`known_fixes` is an ordered array of `{rule,status,reason,candidate_id}`. All five
rules are listed, including language mismatches, disabled rules and conservative
syntax skips. `status` is `applied` or `skipped`; skips include `skipped: <reason>`.
Applied rules point to ordinary candidates. Schema-dependent keyset proposals
remain skipped until NOT NULL verification; a nullable-schema skip has no
`candidate_id` and its staged candidate has status `skipped` with zero timed calls.
Candidate entries additionally carry `source` and nullable `parameter_binding` (the latter explains an IN scalar-list
to array binding change; printed code must be called with that binding).

Mismatch entries identify the first differing path with readable values, e.g.
`UTC:edge:0: $.unit: expected "lbs", actual "gal"`,
`$[3]: expected -0, actual 0`, or
`$.rows[12].total: expected NULL, actual 0` (SQL). Value previews are bounded to
200 characters; long paths are abbreviated with SHA-256 of the full path.
The entire diagnostic is limited to 768 characters and at most eight repeated
failures are listed per variant. Lone surrogates remain escaped;
opaque SQL binary values are labeled with bounded hex. Full canonical/wire
comparison still decides equality. Timed-only mismatch details are explicitly
labeled diagnostic reruns, never evidence to override an earlier failed check.
See [diagnostic limits and rules](known-fixes.md).

### Cached timing provenance

Each candidate has `timings: measured`, `cached (confirmed)` or
`cached (unconfirmed, not selected)`. For imported comparisons,
`measurements.cache_confirmation` exposes the fresh alternating largest-size
comparison, pair-specific fresh `calibrated_iterations_per_size` and paired
summaries in `smaller_sizes` when applicable. A confirmed
comparison has at least 8 measured pairs per size in precise or 3 in quick,
with the gain and regression guards evaluated on those pairs alone. Each timing
point carries its actual sample count. Historical counts cannot substitute for
fresh confirmation, including when only the baseline was cached. A confirmation
that lacks required evidence because the budget ran out is labelled
`not selected: cache confirmation incomplete (budget reached …)`. The primary
correctness status may still be `passed`; the candidate remains ineligible.
See [cache policy](cache.md).

A cached/unconfirmed hint can be discarded before it enters the measurement
block (for example, interrupted confirmation followed by failed post-checks).
Then `from_cache` remains false and no imported numbers are displayed, but the
candidate still has the cached/unconfirmed provenance and rejection label;
its separate correctness failure reason is preserved.

## Source range provenance

When a variant uses `code_file`, `code_files` contains `variant`, `file_hash`
(SHA-256 of the whole UTF-8 source file), `start_line`, and `end_line`. It never
contains the source path or contents. Inline-only reports omit this field.

## Candidate formatting

Detected repo Prettier runs before all candidate checks/timing. Each candidate
gets optional `formatting` with `candidate`, `status`, `input_hash`, `output_hash`
and `reason`. A refusal has no output hash and cannot execute/be selected.
Successful `output_hash` identifies the exact formatted bytes used for checks,
cache keys and measurements; stdout uses those same bytes, adding LF only if
needed. The original and inline-only/no-Prettier behavior remain unchanged.

## Sensitive diagnostics

Mismatch previews can contain **runtime values**, including literals returned by
the original function/query. They are written only to the workdir report (not
stdout or the metadata usage journal). `code_files` provenance itself stores
only hashes/ranges, not paths/source content; this does not anonymize the rest
of a correctness report. Treat the workdir report as potentially sensitive.

Ignored Prettier paths retain raw bytes but are not admitted as formatted
winners; their formatting status is `skipped (ignored)` and no output hash or
timed calls are recorded. Formatter failures retain an exit code and one bounded,
path-sanitized stderr line.

`packages` contains the additional TS/JS package capabilities and provenance:
`packages[]` records `name`, `version`, canonical `root`, `dependency` and
`lockfile_hash`; the enclosing object records `lockfile`, `lockfile_hash`,
`module_graph_hash` (SHA-256 of discovered module sources/edges, including lazy
modules), and `read_allowlist` (canonical preloaded module files, their package.json
metadata, and lockfile). `excluded_read_dirs` is retained as an empty compatibility
field: no package-directory grants remain. An empty
allowlist has empty arrays/null lockfile fields. These paths stay in the report,
never the usage journal or unhashed cache metadata.

`not selected: unconfirmed cached timing` applies to a nomination that did not
confirm, unless a more specific reason applies (such as an incomplete budget-limited
confirmation). If the largest-size hint did not nominate the candidate, its reason
explains that hint. Cached smaller-size medians are not used for rejection; a
fresh regression is reported in `measurements.cache_confirmation.reason`.

For generated arrays with `unique_by`, `execution.scaling.unique_arrays` lists
paths and requested/actual length pairs from initial correctness and size
probes, plus a finite-domain truncation note. These observations are bounded
and do not claim to enumerate all timed calls.
