# TS/JS execution (step 2)

Requires **macOS, `/usr/bin/sandbox-exec`, and an official nodejs.org Node 24+
build on PATH**. Tested with v24.22.3; CI installs Node 24. Homebrew/custom builds
may depend on dylibs outside the startup allowlist and fail closed. Missing or
incompatible runtimes/profile/probe return **exit 6** before submitted code runs.
The probe must confirm unrestricted `fs.read` is **false**. No unsafe bypass.

## Function contract and TypeScript

Supply a self-contained, pure, deterministic function snippet exposing the same
simple `original.entry` identifier in every variant. Declarations, const/let
arrows, sync functions, async functions and thenables work. Installed CommonJS
packages require the exact [manifest allowlist](manifest.md#installed-package-allowlist);
static imports are lowered to realm-local CommonJS exports. No ESM-only packages,
application entrypoints, React/JSX/TSX, or general Node APIs.
Use realm-native language intrinsics (Math, Array, String, Object, Date, Promise,
etc.). Console is silenced; process exposes a minimal env/version view. `require`
denies unlisted dependencies; `fetch` denies network I/O. Node utility modules, Buffer, URL and
other host objects are deliberately **not** exported into the candidate realm.
Forbidden-operation bookkeeping is **best effort**; the OS layers enforce I/O
containment. Catching a denial does not make an observed forbidden attempt pass.

TS uses dependency-free Node **`module.stripTypeScriptTypes(source,{mode:'strip'})`**,
not a transpiler. Annotations/interfaces/generics work; Node's
`ERR_UNSUPPORTED_TYPESCRIPT_SYNTAX` (enums, value namespaces, parameter properties)
in **any variant** means **exit 4**. Other syntax/entry/execution failures are
reported per variant. The JSX lexical heuristic is not an execution boundary.

An embedded `include_str!` harness, code, plan and profiles are written beneath
`--workdir` in a fresh execution directory. Normal exit removes it; abrupt kill
may leave files. VM isolation is defense in depth, **not an OS security boundary**.
The harness captures host primordials before evaluation; inputs, spies, timers,
thenable resolvers, errors and wrappers visible to snippets are context-realm
values. A private bridge transports JSON strings, not host objects/callbacks.
Rust authenticates exact-shape replies with fresh unpredictable request nonces,
bounds/drains the reader, and rejects duplicate, unsolicited or malformed frames.

## Sandbox layers

Every original, candidate and repository checker runs under:

1. **Seatbelt**: deny default, explicit **deny network*** (TCP/UDP/HTTP/local
   sockets). Execute only the detected Node binary; no fork or Mach-service
   lookup grant. Read exact code/harness/plan/Node paths plus `/System/Library`,
   `/usr/lib`, timezone data, randomness/null devices, root-directory data and
   ancestor metadata needed for startup. `sysctl-read` remains allowed: a tested
   narrow four-name allowlist broke official Node startup. There is **no**
   sysctl-write, `ipc-posix-shm`, or signal-self grant; removing the latter two
   still passes the native probe/containment tests. System read allowances are
   not grants in Node's second layer.
2. **Node `--permission`**: exact-file harness/variant grants, **not the whole workdir**,
   plus only isolated-preload module files, their package.json metadata and the
   lockfile. Lazy module sources remain in the sealed, content-hashed plan; no
   package directory grants are added.
   No fs-write, child-process, worker, native-addon, WASI or inspector grants.
   Repository checkers separately get trusted dependency/source reads and writes
   only within their copy, never the original repo.
3. **Parent wall limits**: requests have **2 s quick / 5 s precise** caps
   (`limits.request_timeout_ms` sets one 1–60 s cap for both modes, quick
   clamped to 8 s), also bounded by a shared **8 s / 60 s** evaluation deadline.
   An original request that hits its cap is reported as `baseline_timeout`. Startup-only native
   probes use 1.2 s. Timeout kills the entire owned process group and waits.
   Top-level VM evaluation additionally has a 500 ms timeout. Idle workers are
   **SIGSTOP**ped; **SIGCONT** surrounds their requests. Candidate processes do
   not execute concurrently with another variant's requests. This does not
   remove unrelated host load or prove absence of deferred work within a request.
4. **Resources/env**: 192 MiB V8 old-space, 8 MiB reply frames, bounded reader
   queue, discarded execution stderr. Clear env, then set only TZ/LANG/HOME/TMPDIR;
   HOME/TMPDIR point into workdir. No inherited NODE_OPTIONS, PATH or credentials.

Old-space is **not RSS/native-buffer/disk/CPU-quota containment**. Native memory
can exceed it. Use a disposable VM for hostile resource exhaustion. Seatbelt is
deprecated; OS/Node upgrades can require profile maintenance (fail closed).
The caller must own/trust workdir and must not concurrently replace directories.

### What tests prove

- CLI candidates attempt TCP, fetch, outside sentinel/home `.ssh` reads, outside
  writes, child processes and workers. Observed attempts fail even if swallowed;
  no connection/file effect occurs, and candidates cannot win.
- Independent native tests bypass all VM wrappers and use real Node APIs. They
  require EPERM/EACCES/ERR_ACCESS_DENIED. Deliberately widened Node fs grants
  still cannot bypass Seatbelt's outside-read/write boundary.
- Native pause/resume state and protocol tests check idle workers stop, wrong
  nonces/extra replies fail, and implausibly low reported times fail Rust's
  wall-clock sanity check. Constructor/primordial/thenable/mock attack fixtures
  cannot forge clocks or replies. Infinite loops/pending promises fail boundedly.

These are empirical tests, not a proof against every VM/V8 bug. Best-effort
bookkeeping is not a sandbox. The binary does not certify a retained original.

## Deterministic cases and equality

`inputs.types` is additive v1: one description per ordinary argument. If omitted,
infer from the first explicit case and first array element (an actual null stays
null; an empty array defaults to numbers). This is intentionally limited for
heterogeneous/nested data: supply representative types/preconditions. Nullable descriptions and optional object fields are supported; general unions
remain unsupported. See the [type grammar](manifest.md#type-description-grammar).
SQL has a separate scalar/array/nullable parameter grammar; see [SQL](sql.md).

`inputs.seed` is optional u32. Default: first big-endian 32 bits of SHA-256 of
compact canonical `{original,inputs,mocks}` (absent mocks normalized to `[]`).
Candidate/threshold/repo changes cannot change cases. No clock/OS randomness is
used for generation. Argument/array position and recursive field paths mix into
the index, so same-typed arguments are not forced equal.

For **UTC and America/New_York** run explicit cases, 33 edge and 16 seeded cases:

- numbers: 0, **-0**, NaN, ±Infinity, safe-integer bounds, 2^53, positive/negative
  fractions, **±2^31 and adjacent boundaries**; seeded cases also vary fractions;
- strings: empty, composed/decomposed accents, combining marks, emoji/ZWJ, RTL,
  NUL, non-BMP and lone UTF-16 surrogates; seeded/scaled strings also use Unicode;
- arrays: empty/singleton, duplicates, unsorted; nested objects;
- distinct null/undefined, booleans;
- Date: epoch/invalid, leap day, US DST spring/fall boundaries.

Number `domain`: **any** (default, includes -0/NaN/infinities), **finite**
(includes -0/fractions, excludes nonfinite), **integer** (safe integers, excludes
-0). These are generated-input preconditions, not assertions about arbitrary
production inputs. **Explicit cases are never filtered.** Recursive effective
inferred/defaulted domains are recorded in `execution.input_types`.

Three benchmark-size inputs are initially checked, then **every timed call's
result is checked outside its timer**, using fresh deterministic batch/call
content shared across variants. Inputs are cloned into the context realm;
mutation cannot contaminate a later input. Content-addressed caches do not get
repeated retained benchmark arguments, but generation is finite and not an
exhaustive freshness/memoization guarantee. Memoization-sensitive workloads,
external side effects and nondeterminism remain outside this finite-check
contract. Repeat the full checks **after timing in the same contexts** to
catch state changes. Sharing contexts intentionally preserves these checks;
V8 feedback from edge cases is not reset before benchmarking.

Equality: canonical tagged deep values, Object.is-style numbers (NaN equals
NaN; -0 differs from 0), exact UTF-16, null/undefined, bigint, booleans,
order-sensitive arrays (holes distinct), sorted own enumerable object keys,
Date epoch (including invalid Date, captured native brand method). Only actual
plain/null-prototype objects are accepted, not an Object-looking custom
prototype. Return-only object property order is ignored. Outcomes distinguish
**return / resolve / throw / reject**; sync→async is not equivalent. Errors compare class name and
exact message, ignoring stack/location. Thenables are settled inside the realm;
no host resolver is exposed. A throwing `then` accessor is unsupported.

Every checked and timed call also compares the argument graph **after the call**.
After settlement, a host event-loop turn drains queued microtasks before hashing
the outcome. Existing request/wall deadlines still bound non-settling queues;
this drain is outside the invocation clock. Checked inputs are retained through
each check phase and their argument graphs are hashed again after a 75 ms quiet
period, detecting later mutation of earlier checked inputs. This finite period
is not an exhaustive background-work guarantee and does not extend deadlines.
`Atomics.wait`, `Atomics.waitAsync`, `SharedArrayBuffer`, `FinalizationRegistry`
and `WeakRef` are refused with named errors, including caught access attempts;
they can schedule or retain work outside the tracked timer model.
Different argument mutation fails with `mutates its arguments differently`;
equivalent mutation by both variants is allowed. Pre-call identity anchors detect
replacement of input nodes by equal-looking copies. The joint argument/result
graph preserves shared references and return-to-input aliasing: returning an
input is not equivalent to returning its copy. Input preparation and all graph
encoding/comparison stay outside the call's clock. Argument graphs are hashed
in bounded chunks rather than materialized as another input-sized tree. The
only admitted function arguments are the tool-owned mock spies; their identity,
slot and own-property state are included.

For argument graphs, own-property order, data descriptors, nonenumerable/extra
properties, extensibility, Date state and supported prototype kinds are included.
Return-only values retain sorted enumerable-object-key comparison, but preserve
sharing. Arbitrary prototype behavior and cross-invocation retained identities
are not an exhaustive observable-state contract. Except for owned argument
spies above, function values fail closed, as do cycles, symbols, Map/Set, proxies
and typed-array/class-instance values. Accessors in compared own properties are
unsupported.
Errors still compare class and message, not arbitrary exception-object identity.
Checks return SHA-256 **digests and bounded previews**, not full trees in a huge
JSON frame.

`mocks` append named realm-native spies in manifest order. Record canonical
arguments at call time and compare the global call sequence plus outcome.
Returns can be async. Calls belong to their own invocation token; late/retained
spies cannot be attributed to a later invocation. Snapshot on completion.
Mock execution/recording cost is included; comparison/hash is outside the clock.

## Three-size timing and selection

Sizes default to `[10,1000,100000]`. Scale exactly one collection: explicit
`scale: true`, otherwise the first eligible array in depth-first argument/sorted
field order, falling back to the first string. Object envelopes preserve size;
nested arrays stay at four elements for timing (ordinary edges up to eight),
with **untimed correctness-only** lengths **9, 17, 64** for each non-scaled
array node. These probes expand one node at a time, keeping other arrays at two
elements and wrappers present; positive numeric values avoid cancellation hiding
skipped tails. The supplemental nested-length coverage ends at **64**, not all
possible lengths: supply explicit larger cases for length-specific behavior.
Nested strings stay at four
Unicode repeats plus a bounded seed suffix. An array's size is its element count,
not every row's string length or every nested dimension. `scale: false` excludes
a collection. Scalar-only/no eligible collection runs are **unscaled**, reported
with `verdict_basis: "unscaled"` and the note "no input scaling: the gain is
measured at a single input size". Only the first generated size is measured;
a candidate may win there with the same ≥10% relative and ≥1 µs absolute gain
floors. This does not claim size-based scaling. Scaled runs still require all
three sizes. All explicit/edge/seeded/three-size correctness checks still run
before and after timing, including for unscaled inputs. Size is a generator parameter,
not byte count. Benchmark wrappers along the selected path stay present/non-null;
edge/seeded checks still cover nullable/optional branches. For unscaled batches, number/string/Date content is distinct per call and batch
within the supported 30-round/65536-call limits, using an injective index mapping
rather than numbers modulo size. One such leaf is selected through object/array
and wrapper envelopes; its wrappers stay present during timing. Explicit, edge,
seeded and forced-wrapper checks still test the absent/null branches. Shapes
without such a leaf (booleans, null, undefined, or combinations thereof) are
labelled **memo-sensitive**; content reuse cannot be excluded for these finite
small domains. This does not detect all possible memo-key projections or prove
representative real-world cache behavior.

One persistent process per variant, rotating measured
order **A B C / B C A / C A B** with idle processes stopped.

Two checked warmup rounds calibrate a **shared iteration count per size**
on the original and the fastest observed body
toward **2 ms quick / 20 ms precise** of measured calls. Initial count is at most eight, further
bounded by size. Clamp to 1–65536 calls, a 100,000 size×count materialization
budget, and the remaining wall budget using observed full checking cost. Very
cheap/large-output functions may not reach 2 ms quick / 20 ms precise; report the actual count and
per-call median rather than hiding the cap. The calibrated measured count is the
same for all variants. Each batch is one request, avoiding per-call pipe traffic.

Each call's `process.hrtime.bigint` clock covers invocation, async settlement and
mock execution, not input generation/cloning, result canonicalization/hash or
comparison. Every result is hashed before the next call. Rust compares all
hashes to the original's oracle outside timing; it also rejects a reported batch
accounting time implausibly below Rust wall time (a conservative sanity guard,
not a second microbenchmark). Near-noise functions still include ordinary
invocation/thenable-detection/clock overhead.

- **Quick**: three measured rounds, exploratory median range **[min,max], 75%**
  fixed-n IID median coverage, not 95%. Reserve observed time for final checks plus a scheduling margin;
  an in-flight request still obeys its own cap and the shared deadline. Before a round, estimate whether it fits; budget exhaustion keeps
  complete earlier rounds, discarding a partial round rather than marking its
  unvisited variants failed. Fewer than three samples cannot select a winner.
  Slow stdin/storage/host scheduling prevents a hard real-time CLI guarantee.
  The precise full-plan estimate does not replace or extend this quick budget.
- **Precise**: adaptive **8–128** measured rounds, target relative median-interval
  width ≤5%, clear gain bounds, or a wall/sample cap. Order-statistic/sign-test ranges have at least
  **95% fixed-n IID** coverage; the actual level for the chosen rank/count is
  reported, not clipped to 0.95. Fewer than 8 fresh samples cannot win in precise.
  Partial sets at a wall cap retain their actual level. Adaptive stopping and dependent real
  runtimes make these descriptive ranges, **not sequential/significance proofs**.
  After short checked calibration and before measured rounds, snail projects
  both the minimum 8-round plan and the maximum 128-round plan using observed
  wall time and calibrated calls for each size. It includes the oracle, only
  surviving variants that need fresh samples, setup, and a final-check allowance.
  Real workload batches include every case. Only an 8-round projection over
  10 minutes retains the original before measured samples for that input set;
  the 128-round projection is informational. Existing wall/request limits may
  stop a run earlier. Cache-only runs skip primary calibration; separately
  bounded fresh cache confirmation remains required for a winner.

Before sampling, TS/JS, Python and SQLite check the original once in its timed
worker and replay the same ordered inputs in a fresh, untimed original process.
Valid `inputs.must_differ` pairs are required on the first complete result,
before replay. Differences in outcome, arguments, or mock effects (where
applicable) retain the original as `original_not_repeatable` and identify the
first differing case. This can detect cross-process variation, including random
values memoized per process. It does not guarantee purity or detect state that
starts identically and advances identically in both processes. Timed checks and
same-worker post-checks still check for drift. All timed workers start with one
ordinary correctness pass; the untimed oracle supplies expected fingerprints
and never runs mismatch diagnostics. Supplemental diagnostic reruns use fresh
processes, never the measured workers or the oracle. Existing Python cross-hash-seed checks are
separate. PostgreSQL checks repeated executions under its transaction and
ordering rules, including permitted peer/row reorderings.

An exact executable copy, or a TS/JS copy differing only by recognized inline
block comments, can pass correctness and have measurements but cannot win.

Selector: largest-size gain **≥10% AND ≥1 µs**, or stricter manifest floors.
A smaller-size regression disqualifies only if **>5% AND
>min_absolute_gain_us** (inclusive allowances, numeric roundoff tolerance).
Rank qualifying largest-size medians; exact ties keep manifest order. Every
loser has `not_selected_reason`. Timed winners are not deterministic under noise;
cases and the pure selector are. If the baseline fails or has insufficient
verified timings/postchecks, retain its exact code (exit 0) with the reason.
Timeout/incomplete diagnostics identify the phase (edge checks, calibration,
timing or post-timing checks), variant, size index (zero-based or n/a for
non-size cases) and case/batch. Initial/post-check mismatches include canonical
expected/actual previews, each bounded to 200 characters. Below-floor medians
are identified as noise; slowdowns use `2.24× slower (+124% time)`, never a
negative percent "gain". `baseline_timing_incomplete:` always includes a reason.

## Repository checks

`repo` is **caller-trusted** configuration and installed tooling. Refuse a workdir
inside/overlapping it, including symlinks, **exit 2 before creating that workdir**.
Copy regular files **once**, skipping `.git`, `node_modules`, `target`, `dist`,
`.next`, symlinks; 10000 entries / 32 MiB and shared deadline. Dependencies are
read-only links, with nearest/hoisted package lookup (including scoped packages).
`link_readonly` adds explicit repo-relative dependency roots; discovered
`node_modules` and explicit roots are excluded before copy limits are counted.
Linked roots cannot contain a `code_file` or lie inside its directory tree.
Links require macOS (exit 6 elsewhere), and repository workspace backlinks outside
`node_modules` are refused with the dependency package name.
Repository tool reads use the existing read-path mechanism; dependency access
is not added to the untrusted candidate's package capabilities. See
[the dependency trust boundary](query-count.md#copies-trusted-test-execution-and-limits).
Copy limits, missing/broken tools, unusable config, ignored files and timeouts
are explicit **skipped infrastructure** for diagnostic checks. Pre-formatting
with a detected Prettier is mandatory: failure to copy/run/format refuses the
candidate (never silently evaluates the unformatted code). No installs,
downloads, npm scripts or writes to the original.

Locate the original selected snippet within a copied JS/TS source file and replace only
that snippet, preserving path/globs/module context. If not locatable, use a
`src/snail-candidate` fallback (`.ts` for TS repos, otherwise `.js`); this is not
a reconstruction of an unknown integration context. Compare each candidate to
**the original in the same file/config**; disqualify only **new diagnostics**,
using message/rule multisets, ignoring source-location shifts. Baseline issues
(e.g. unused entry) alone cannot disqualify a rewrite.

Resolve `typescript`/`eslint`/`prettier` package.json **bin**, searching repo
ancestors for hoisted installs; do not feed pnpm shell shims to Node. A
self-contained Node `.bin` script is a fallback. Tools remain under Seatbelt and
Node permissions. Timeout: **10 s or remaining global budget**, whichever first;
diagnostic output capped at 1 MiB. Parent writes reject rewritten copy symlinks.

- tsc: --noEmit/--pretty false, derived config extending copied tsconfig, explicit
  candidate `files`, no unrelated inherited include/exclude; allow/checkJs for JS.
- eslint: --no-ignore/--max-warnings 0/JSON; compare rule/severity/message counts.
- prettier: use the real repository cwd and `--stdin-filepath <original repo
  file>` for both formatting and `--check`; only the candidate bytes are supplied
  on stdin. This retains ancestor configs, filename overrides and `.editorconfig`
  up to filesystem root `/`, exactly as native Prettier's path lookup does (not
  just the Git/repo boundary). Only known ancestor config
  files (not ancestor directory trees) are added to trusted read capabilities.
  Unsupported imports outside those capabilities refuse with **unsupported
  config inheritance** rather than silently using defaults.
  `--file-info` detects ignored paths before formatting: report **skipped
  (ignored)**, retain the raw input, and refuse admission as a formatted winner.
  All formatting runs **before candidate correctness, style, cache or timing**,
  outside candidate workers but inside the same no-network Seatbelt/Node profile.
  Writes are only to the trusted copy, never the original cwd/file. Failed,
  timed-out, empty, oversized or nonregular/symlink output refuses the candidate.
  Process failures retain the exit code and one sanitized stderr line (roughly
  300 characters maximum); outside-repository paths and terminal controls are
  removed. The original is not reformatted. A missing Prettier leaves code
  unchanged; a detected broken installation is a refusal, not a skip.
  Formatted bytes undergo every existing check and timed-output/postcheck before
  selection; printed winners are exactly measured bytes (normal stdout LF
  policy), never a later cosmetic rewrite. Known-fix proposals use the same path.

`candidate.formatting` records status (`formatted` / `refused` / `skipped
(ignored)`), input/output SHA-256 code hashes and an optional reason, never code.
Ignored/refused entries have no output hash and no timed calls. Repositories,
configs and plugins are caller-trusted. **The repo's Prettier must be
deterministic**; this is a requirement, not a determinism test. Formatting is
not a semantic authority: changed behavior still fails ordinary correctness.

External absolute configs, plugins needing child/native access, or unrepresented
module contexts may be skipped. These checks are limited diagnostics, not a
replacement for the target repository's full build/test gate.

If every checked original input throws or rejects, no timing or winner selection
is meaningful: the original is retained with
`original fails on all inputs: nothing to compare`. This also covers large error
messages whose diagnostic detail is omitted. Mixed successful/exceptional input
sets still compare the full outcome kind, error class and message normally.
An observed `ReferenceError` from the original on **any** checked input instead
retains the original with
`original has an unresolved name: the measured context is incomplete`.
This conservative context policy covers checks during sampling too, survives a
failed/discarded worker, and does not depend on diagnostic message size.

## Limits and deferred scope

Schema errors **exit 3**: stdin >8 MiB, unknown/invalid fields, >8 mocks,
type depth >5 (root 0: **six levels**), >128 type nodes across arguments.
Execution caps **exit 4**: >16 candidates, >256 explicit cases, >256 KiB code per
variant, sizes >1,000,000. These execution caps do not alter old v1 parsing.
[SQL execution](sql.md) is implemented separately in step 3; known fixes step 4; cache/further quick
policy step 5. General union generation remains unsupported.

Generated contracts additionally support object-array `unique_by`, literal string
samples, bounded simple patterns, and string/numeric enum types. See
[generated input contracts](manifest.md#generated-input-contracts) for exact
bounds, timed sample scheduling and exhausted uniqueness-domain behavior. Virtual
`imports` are JSON-only enum objects created and frozen in the candidate realm;
no file capabilities are added. Constraints can cap effective generated sizes.

Finite-domain coverage does not rely on positional strides: dedicated untimed
checks sweep every enum value, sample and pattern branch. Timed ordinals advance
independently per leaf type and array element/retry. Samples supplement the
unconstrained string edges, never replace them. `scaling.unique_arrays` records
requested/actual length pairs observed in initial correctness and size probes
(up to 64 distinct pairs per array), with a note that finite key domains can
shorten arrays. This is not a claim of full requested cardinality in every call.

Candidate upper bound must be at least 10% and 1 µs below baseline lower bound
(or stricter manifest floors), inclusively, in addition to median floors and
small-size rules. Wide but separated intervals may win; interval narrowness
alone cannot. Precise needs at least 8 fresh deciding observations; fewer gives
`too few samples (N<8)`. Quick requires 3 and remains exploratory. Overlapping or
insufficient bounds report `conservative gain below the floors`. The 5% width
criterion remains a stopping target and report label, not a selection gate.
Sampling ranges are not sequential/significance proofs.

Calibration preserves a shared input count for every variant. The baseline
keeps its per-mode work target (20 ms precise, 2 ms quick), while the fastest
observed body targets a 1 ms floor,
subject to the unchanged input-memory and slowest-variant wall caps. Two
calibration batches are excluded from measured samples. Fresh cached-winner
confirmation likewise calibrates two checked batches before 8–128 fresh measured pairs in precise (until a bound decision or
budget/sample cap), or 3 in quick. Tiny helpers are not exempt from timing qualification.
