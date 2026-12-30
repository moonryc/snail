# Workdir-only hash/timing cache

The optional cache lives only in `<workdir>/cache/`. This directory is reserved:
`--report` cannot target it, keeping report values out of cache files. `--no-cache` disables both
reads and writes; `--clear-cache` removes owned entries before the run (also works
with `--no-cache`). Cache errors are nonfatal: ignore a corrupt/unreadable entry,
run normally, and atomically replace it when possible. Cache directories and
entry symlinks are never followed. As with reports, callers must control the
workdir and not concurrently replace its paths.

Each entry is named by SHA-256 and contains **only hashes, a check pass/fail flag,
and numerical timing summaries**. Never source, inputs, outputs, SQL rows,
credentials, or unhashed key metadata. Writes use create-new temporary files,
sync/close, then same-directory rename. There are at most 1,000 owned entries,
evicted by least-recent access (file modification time). Abrupt termination may
leave an uncommitted `.tmp` file; it is never read as an entry. Concurrent runs
may duplicate work; there is no cross-process locking or transactional LRU.

Key material is hashed in memory: tool version, language, conservative normalized
variant code, original code identity, entry, actual detected Node/PostgreSQL
version, canonical typed inputs/cases/seed/sizes, effective generation seed,
mocks, thresholds, mode, repo identity, known-fix preconditions and SQL binding
adapter. A configured `limits.request_timeout_ms` adds its effective value for
the key's mode (omitting it keeps the earlier key). TS/JS also includes exact package specifiers, resolved versions/roots,
the selected lockfile SHA-256, and a SHA-256 of resolved module sources/edges
(including valid discoverable lazy modules). Installed source edits invalidate
timings even when versions and lockfiles do not change. Code normalization deliberately preserves code bytes (including
whitespace) to avoid changing literal/comment semantics; JSON object order and
defaults are normalized through the parsed data model. A harmless code formatting
change can therefore cause a miss. Changing another candidate alone does not
invalidate an unchanged variant. TS/JS keys include any `inputs.must_differ` pairs through the typed input
contract. Repo tooling and all correctness checks (including repeatability and
any must-differ pairs) rerun regardless of hits.

SQL adds template identity, a hash of explicit server/maintenance identity,
schema/column/index metadata and the full referenced-table data fingerprint
(order-independent, with duplicates retained). It computes that fingerprint on
the scratch clone outside timing. Template data or schema changes cause misses.
No SQL data is written into cache files. If a full fingerprint exceeds the
existing row/byte bounds, that run bypasses SQL caching rather than weakening
checks or treating a partial fingerprint as a cache identity. The scratch/template contract still
applies: use only a trusted, dedicated caller-controlled server.

Quick mode imports **precise** timing summaries for each unchanged variant when
available, and labels these measurements `from cache`; uncached variants are
measured normally. Quick results remain **exploratory**, even on a cache hit.
Quick entries have their own mode keys and are never promoted to precise timing.
Precise mode never reuses timings by default; explicitly opt in with
`--cache-timings`. All variants, including unchanged ones, undergo fresh initial
and post-timing correctness checks; cached pass flags never authorize selection.
Failure to complete any required check retains the original.

**A cached timing verdict can be stale when machine load, CPU frequency, server
settings or hardware changes.** Run precise mode without `--cache-timings`, or
use `--no-cache`/`--clear-cache`, for a new measurement. This is an empirical
optimization aid, not a correctness proof or an adaptive confidence guarantee.

## Quick budget

The CLI starts a shared monotonic wall clock before argument parsing. Evaluation
has eight seconds; two seconds are reserved for cleanup, report serialization,
atomic report writing and stdout. Calibration and sampling stop at round
boundaries when the estimated next round cannot fit alongside full post-checks;
in-flight deadline cancellation discards partial rounds. Reports say
`quick budget reached` and retain only complete rounds. No check is removed to
fit: incomplete checks retain the original. Bundled examples are regression
checked against ten seconds of external process wall time. The precise-only
10-minute projection is separate and does not apply to quick mode.

As with any synchronous CLI, blocked stdin, a stalled filesystem, a disconnected
PostgreSQL server or unbounded OS scheduling delays cannot be made to complete
by a userspace wall clock. Supply a complete manifest promptly and use a healthy
local workdir/server. PostgreSQL connection/query/lock limits and owned cleanup
remain in force; cleanup is never skipped to emit an unverified winner.

## Fresh confirmation, never a cache-only winner

Cache files are editable and are not a speed authority. Imported summaries may
nominate and order candidates using the largest-size gain only. If either
the candidate **or baseline** uses cached timing, selection requires at least
8 fresh alternating candidate/baseline measured rounds in precise, or 3
exploratory rounds in quick, at every timed size (one for unscaled runs). The
largest-size gain and all smaller-size regression guards use only those fresh
samples. Every finalist gets a fresh original and candidate
worker or prepared statement, checked and warmed on the same inputs. The
primary actors and each confirmation pair must pass their own same-context
post-checks. The oracle is not timed. Finalists split the wall time remaining
for confirmation, so one pair cannot consume a later pair's share. Only full
all-size rounds count. Qualified finalists can be ranked by fresh medians from
the same seeded batch prefix (3 samples in quick, 8 in precise) and the same
batch counts. When evidence is not comparable, including fresh primary vs.
confirmation timings, the first qualified candidate in manifest order wins.
Edited cache medians never rank a winner. When the budget prevents confirmation
from completing, `not_selected_reason` is
`not selected: cache confirmation incomplete (<budget detail>)`. Other
unconfirmed comparisons keep `not selected: unconfirmed cached timing`. In
both cases, the original or another fully confirmed/qualified candidate is retained.

Per-candidate `timings` is `measured`, `cached (confirmed)` or
`cached (unconfirmed, not selected)`. `measurements.cache_confirmation` contains
the fresh largest-size baseline/candidate summaries, sample count and verdict,
plus paired summaries and counts in `smaller_sizes` where applicable.
`calibrated_iterations_per_size` lists that pair's fresh calls per batch (empty
or partial if calibration did not complete). These are distinct from imported
`timings_per_size` and from the primary run's calibration counts. Confirmation is a short
current-run guard, not a claim that all old cached numbers remain accurate.
No MAC/key file is written anywhere. The existing quick budget and reserved
post-check/report time apply to confirmation as well.

Detected repository Prettier formats candidates before cache session/key creation.
Candidate code identity is the formatted code, not a cosmetic post-selection
rewrite. Formatting failures cannot load/cache/authorize candidate timings.

An imported comparison can fail to nominate a candidate on the largest-size
gain hint alone (for example, `largest size: ... slower`). The cache cannot
confirm or veto the smaller-size guard. A nomination that fails fresh confirmation
is labelled `unconfirmed cached timing`; see the confirmation reason for details.
Virtual enum definitions and the complete generated-input contract enter cache
identity.

Calibration preserves a shared input count for every variant. The baseline
keeps its per-mode work target (20 ms precise, 2 ms quick), while the fastest
observed body targets a 1 ms floor,
subject to the unchanged input-memory and slowest-variant wall caps. Two
calibration batches are excluded from measured samples. Fresh cached-winner
confirmation likewise calibrates two checked batches per size before 8–128 fresh
measured pairs per size in precise (until a bound decision or budget/sample cap),
or 3 in quick. Tiny helpers are not exempt from timing qualification.
