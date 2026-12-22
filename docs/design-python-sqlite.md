# Python functions and SQLite queries

**Proposal, not shipped functionality.** This document adds no runtime support.
The implementation order is Python execution, then SQLite execution. Neither
changes the existing TS/JS or PostgreSQL contract by default.

## Shared contract

Keep manifest v1, supplied candidates, deterministic generated checks, quick and
precise modes, independent additive workloads, confidence intervals and gain
floors. Rust owns scheduling, correctness decisions, cache identity and winner
selection. An incomplete baseline, unsupported value, timeout or incomplete
post-check must never become a winner. Equal failures on every original input
are not evidence that a candidate is correct.

Use the existing exit meanings: invalid manifest/source or stale patch is 3,
unsupported semantics is 4, missing/incompatible execution support is 6; doctor
readiness failures remain 7. Reports distinguish admission, correctness,
measurement and cleanup failures. Stdout stays code only. No runtime installs,
network package resolution, environment activation or implicit migrations.

Proposed additions, subject to schema review:

```json
{"language":"python","python":{"interpreter":"./.venv/bin/python3"}}
```

```json
{"language":"sqlite","sqlite":{"template":"./fixtures/pages.db"}}
```

These are option fragments, not complete manifests. Existing `original`,
`candidates`, `inputs`, `workload` and `code_file` shapes remain applicable.
PostgreSQL options and PostgreSQL-specific known fixes do not apply to SQLite.

## Python runtime and isolation

Start with GIL-enabled CPython 3.12 on macOS. The interpreter is explicitly
selected in the manifest, or discovered and reported by `snail doctor` from the
current environment/PATH; no guessing a different environment after failure.
Doctor reports the selected executable, exact version, implementation, ABI,
shared library and environment root. Record both the selected venv path and its
resolved executable: resolving a symlink must not silently switch site-packages
to the base environment. Conda and venv environments are user-provisioned and
trusted, not downloaded or created by snail.

A bounded metadata-only probe uses isolated startup (`-I -S -B` equivalents),
without importing installed packages or running `.pth`, startup or customization
files. Pin the executable/shared-library identities, relevant environment
metadata and admitted source graph in reports/cache keys. Fail closed if a
compatible shared CPython library cannot be identified; do not fall back to an
unprotected script driver. Python execution on other platforms is unavailable
until an equivalent OS boundary is implemented and reviewed.

Each variant gets a persistent isolated worker. The proposed worker is a native
adapter calling the selected CPython API, not a Python script containing the
trusted benchmark driver. Python reflection must not expose driver frames,
protocol authentication state, clocks or validation objects. The native adapter
owns authenticated framing and exact-type value encoding; Rust independently
validates frames and results. Reuse established authentication primitives, not a
new protocol primitive. A plain `exec` globals dictionary is not a security
boundary. This bridge is a review gate before Python execution is enabled.

Apply the existing deny-default Seatbelt policy model: explicit deny-network and
no source/package writes, fork/child execution or extra service grants. Reads
cover only sealed inputs, the selected runtime's required files and admitted
packages. Inventory files rather than recursively granting an entire environment
prefix: stdlib and shared-library parents can contain unrelated site-packages.
Disable bytecode generation and user-site discovery. No writes to site-packages,
`__pycache__`, source repositories or the runtime environment are allowed. The
parent prepares artifacts before entering the profile and owns cleanup.

A narrow trusted stdlib/native-module inventory is necessary for CPython startup
and supported value types. Arbitrary native site-packages, FFI/dynamic native
loading and native modules exposing process/memory control are excluded. Pure
Python imports are not themselves an OS sandbox. Runtime/package trust and
resource limits must be documented separately from capability enforcement.

Clear inherited environment/credentials; fix locale/timezone for each declared
correctness context. Enforce the existing request/shared wall deadlines, bounded
frames, case/output limits and whole-process-group termination. No concurrent
variant execution. There is no promise of a hard RSS quota or protection from
all interpreter defects; unavailable isolation means refusal, not an unsafe flag.

## Python inputs, equality and source ranges

Use the same `types` grammar, seed derivation, explicit/edge/seeded case schedule,
scaling path and workload rules. Share language-neutral case descriptions and
conformance fixtures rather than silently inventing a second generator policy.
Python must not require Node to generate inputs. Fresh argument graphs are
materialized outside each timed batch; real workload cases are never resized or
replaced by generated data.

Initial mappings: strings to `str`, booleans to `bool`, null to `None`, arrays to
`list`, objects to string-keyed `dict`, nullable to its value or `None`, and enums
to their exact supported values. Integer-domain generation uses `int`; other
numeric generation uses `float`, including tagged non-finite values. Explicit
cases are not rounded or truncated to satisfy a claimed generator domain.
Optional object fields remain absent rather than becoming `None`. Standalone
undefined/optional arguments and Date descriptions are initially unsupported:
Python has no faithful undefined/invalid-Date counterpart. Refuse these schemas
with a reason, never drop the corresponding checks or conflate their values.

Canonical output encoding uses exact built-in types, not user `__eq__`, `repr`,
iteration or serialization hooks:

- Distinguish return from raise. Match supported exception type and bounded
  structured arguments, not tracebacks or only message text. Unresolved original
  names/incomplete context prevent selection even if some other cases return.
- Keep `bool`, `int` and `float` distinct. Preserve negative zero and infinities;
  canonical NaNs compare as NaNs, with no promise about payload bits. Bound integer
  size and all recursive values; unsupported subclasses/cycles fail closed.
- Keep list/tuple kinds and order. Preserve dictionary entry order and typed
  keys: Python dictionary iteration order is observable even though `dict ==`
  ignores it. Compare set/frozenset contents unordered, preserving kind and
  cardinality, using canonical elements rather than invoking user equality.
- Reject arbitrary instances, live iterators/generators, file handles and lazy
  results. Do not consume a generator and call that equivalent execution.

For `code_file`, use Python's AST/token positions to select exactly one complete
`def`, `async def` or class method, including its attached admitted decorators.
A decorator-only range or two definitions is invalid. Preserve indentation,
class/decorator context and unmeasured bytes in replacements. Candidates are inner
function declarations. Refuse unrelated decorators, executable defaults,
annotation evaluation and enclosing-class/global state that cannot be reproduced.
Never execute the surrounding file just to obtain the function.

For methods, reject any use of receiver/class state, including nested functions,
comprehensions and formatted-string expressions. An unused `self`/`cls` receiver
may be removed only in the measurement adapter and restored unchanged in a patch;
never substitute `None` and accept matching exceptions. Static methods need no
receiver. Class names and `super` dependencies are also refused. Initially execute
only synchronous functions; recognize async ranges but explicitly refuse their
execution until an asyncio scheduling/cancellation contract is approved.

## Python packages and timing

Use the existing exact package allowlist concept, resolved only in the selected
environment. Distinguish distribution metadata from import-module names. Admit a
bounded, snapshotted graph of pure Python modules and declared resources; record
versions and content hashes. No blanket site-packages read grant, editable paths
outside the admitted graph, package installers, `.pth` execution or native
site-package extensions. Missing imports name the package and searched directory.
Package code is user-trusted and still subject to OS restrictions. Dependency
initialization occurs before timers; initialization failure cannot qualify.

Cache the trusted `time.perf_counter_ns` callable in the native adapter before
candidate execution; never obtain the timer through candidate globals. Use
integer nanoseconds, checked positive durations and the existing Rust wall-clock
sanity checks. Reuse calibration, unscaled-input reporting, paired/randomized
sample ordering, sample counts, confidence intervals and absolute/relative gain
floors. Correctness, input cloning, output encoding and imports stay outside the
measured region. Check every timed output and repeat post-checks. Fix and report
one GC policy (normal GC enabled initially), interpreter settings and warmup
policy; do not selectively disable GC or discard inconvenient samples.

## SQLite lifecycle, admission and equality

Use a pinned SQLite library in an owned worker, not a shell or the Python
interpreter's SQLite version. Report the library version/build options. Linux and
macOS are targets; unsupported worker capability enforcement fails closed.

The caller supplies a trusted, offline standalone `.db` template, not an
application database. Reject journals/WAL/SHM sidecars rather than copying an
inconsistent live database or checkpointing the source. Bound the copy, check
source/copy hashes and refuse changes during copying. Create a unique scratch
copy beneath the workdir with create-new semantics. Never open the source for
writes, migrate it, remove its sidecars or terminate its users. Collisions with
inputs/report/cache paths are refused.

Variant workers read only the owned immutable scratch snapshot. Use independent
connections, equal warmup and driver-owned read transactions, rolled back after
each batch and on error. No user transaction control. Configure defensive mode,
untrusted-schema handling, extension loading disabled and memory-only temporary
storage before installing the candidate authorizer. Resource exhaustion fails;
there is no disk-spill write grant. Cleanup removes only the run's owned copy and
sidecars, including timeout/signal paths, and reports cleanup failure.

Admit exactly one deterministic SELECT/CTE statement with no executable tail.
Combine SQLite-dialect syntax validation, prepare-tail checks, the SQLite
read-only flag and an authorizer. Deny DDL/DML, writable CTEs, PRAGMA writes,
ATTACH/DETACH, VACUUM, extension loading, external-I/O functions and transaction
commands. Initially refuse all user PRAGMAs, virtual tables and nondeterministic
functions rather than claiming a complete safe subset of each. Do not register
user-defined/native functions. Prepare-time authorization covers referenced views
as well as the outer statement; read-only classification alone is insufficient.

Bind typed parameters, never interpolate SQL. Preserve NULL/INTEGER/REAL/TEXT/BLOB
kinds; reject unsupported inputs rather than allowing accidental coercion, such
as a NaN binding becoming NULL. SQLite parameter types need their own validated
scalar/nullable grammar; PostgreSQL arrays or casts are not portable by default.
Check column count/order/names and typed cell values. Preserve duplicate rows.
Without an outer ORDER BY compare row multisets; with ORDER BY require row order,
using the existing conservative tie handling. No numeric tolerance by default.

## SQLite timing and shared artifacts

Prepare outside measurement. Time complete bound execution through result-row
materialization with a monotonic native clock; canonical comparison/encoding is
outside timing. Report that client row materialization is included, unlike a
server-only execution statistic. Enforce operation/progress deadlines plus the
parent wall deadline, result bounds and interrupt/worker termination. Original
and candidate workers must not overlap.

Reuse calibration, paired samples, intervals, gain floors, post-checks and shared
workload eligibility. One template has fixed data cardinality: report a
fixed-template verdict, not a claim of scaling across database sizes. Parameter
sets may vary, but must not be relabelled as larger tables. Multi-template data
scaling can be a later explicit feature. Document warm connection state and that
unrelated host/OS page-cache load remains uncontrolled.

Cache/report identity includes source ranges, input policy, workloads, runtime,
package graph and template contents. Patch output remains range-only: recheck the
source/import graph and SQLite template identity at emission, refuse stale
snapshots with exit 3, retain the refusal report and leave no patch artifact.

## Deliberately later

No arbitrary Python application entrypoints, unadmitted relative Python imports,
custom equality hooks, native site-package extensions, threads, multiprocessing,
asyncio execution, generators/async generators or free-threaded interpreters in
the first Python implementation. No SQLite writes, shared/live databases,
extensions, custom virtual tables or query-count mode in the first SQLite
implementation. Async execution and wider package support need separate contracts,
not silent fallback behavior.

Before enabling either backend, review the native Python trust/protocol boundary,
exact runtime read inventory, value mapping and SQLite authorizer contract.
Acceptance fixtures are small correctness/admission cases: wrong return/raise,
NaN/zero/container distinctions, missing bindings, receiver refusal, unequal
arguments, parameter/NULL/duplicate/order differences, rollback/scratch identity,
timeout evidence and stale-patch refusal. Reuse the shared regression gate;
this proposal does not add containment or escape probes.
