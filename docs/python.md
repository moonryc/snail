# Python function execution

The Python backend in the current development tree targets **macOS, 64-bit,
release, GIL-enabled CPython 3.12 with a compatible shared library**. Other
platforms, static-only, debug and free-threaded builds are not supported. Select
the interpreter explicitly in the manifest:

```json
{"language":"python","python":{"interpreter":"./.venv/bin/python3"}}
```

This is an options fragment, not a complete manifest. Select the actual binary,
not a shell wrapper or launcher. A supported venv executable may be a symlink;
its selected path and environment remain significant and must not silently be
replaced by the base interpreter's environment. Provision the environment before
running snail. There is no installation, network resolution or environment
activation during a run. The selected runtime and admitted package code are
trusted; sandboxing and finite state checks do not establish safety against all
interpreter defects.

For a native macOS build, `SNAIL_BUILD_PYTHON` selects the CPython 3.12 SDK
interpreter whose development headers compile the adapter. If unset, the build
tries `python3.12`; unavailable headers leave native support unavailable.
`SNAIL_TEST_PYTHON` selects the interpreter for Python-specific tests. These are
build/test settings, not substitutes for the manifest's runtime selection.

The planned CLI integration provides `snail init --lang python --interpreter PATH`
with a typed identity scaffold using `f(x: 'int')`, and
`snail doctor --interpreter PATH --json` to
check the selected native worker without requiring Node. The existing default
doctor remains unchanged. `init --code-file FILE --lines a-b` infers only simple
inert string annotations (`'int'`, `'float'`, `'bool'`, `'str'`,
`'list[T]'`, such as `'list[int]'`) and refuses ambiguous untyped input
schemas. Runtime admission allows only absent, `None` or literal-string
annotations; bare annotations such as `int` or `list[int]` are refused.

## Source and dependencies

Source files and dependency snapshots must use UTF-8; conflicting encoding
declarations are refused, and a UTF-8 byte-order marker is supported.
Source-range selection uses AST/token positions to identify one complete
function or method and attached decorators. Only synchronous functions and
methods with an unused receiver are supported; only the builtin `staticmethod`
and `classmethod` decorators without arguments are admitted. Decorator semantics are retained during replacement. Defaults are restricted to immutable literals, and multiline
string contents must survive range restoration unchanged. No surrounding file
is executed and implicit module, receiver or class state is not reconstructed.
Unsupported or ambiguous ranges fail closed. Patch output restores only the
selected range and checks the source snapshot before emission.

Only approved pure-Python distributions and the supported standard-library
import graph are snapshotted. Runtime, distribution, source and resource
identities are pinned; package names and import names are distinct. Native
site-package extensions, editable installs and `.pth` execution/fallback are not
supported. Imports and initialization are outside timed calls. Missing or changed
dependencies cause refusal rather than an alternative environment being used.
Each startup validation pass checks every inventory file freshly, without
repeating SDK reads/hashes within that pass. Runtime metadata must name the same
canonical files and expected hashes as the inventory. Dependency bytes are
checked first; selection/configuration, runtime aliases and runtime bytes are
checked last, immediately before loading the shared interpreter in the child.
When runtime paths alias the same file, its byte check keeps the final alias's
position rather than moving the last check earlier.
The SDK and dependency tree must remain trusted and unchanged during the run;
revalidation does not make checking and loading atomic against another process.

## Correctness and measurement

Rust owns scheduling, correctness, clock bounds and winner selection. Correctness
runs under fixed hash seeds 0 and 1 in separate workers; timings are not pooled
across seeds. Return/raise outcomes and post-call argument graphs are checked,
including container kind, dictionary order, number kind and aliasing. Unsupported
values, resource failures, incomplete checks and seed-sensitive behavior cannot
establish a win. Logical value and output bounds, CPU limits and parent-owned
wall deadlines apply; there is **no hard RSS quota claim**.
Each worker's CPU-time limit (RLIMIT_CPU) equals the shared evaluation budget:
8 s quick, 60 s precise. `limits.request_timeout_ms` (up to 60 s) only changes
how long the parent waits for one request and cannot raise this limit. A
single-threaded worker reaches the wall deadline first; if the original's worker
is still killed by SIGXCPU (for example, native threads), snail reports
`baseline_timeout` with guidance naming the CPU-time limit, not a crash. SQLite
workers have the same per-worker CPU limit and classification.

The adapter measures calls using a protected monotonic clock; Rust bounds reported
durations by parent request walls. A winner also needs a gain visible in
parent-measured batch walls, in addition to the normal body-timing and workload
gain requirements. Inputs are prepared before the parent clock; one request runs
the entire batch, with immediate per-call state guards and outcome snapshots.
A separate, identically configured reference worker supplies expected outcomes:
neither measured actor gets an extra oracle/encoder warm-up. Both actors use the
same fresh-input calibration rounds. Strong identity references are released in
first-encounter order, not randomized hash-table order.
The parent subtracts directly measured Rust monotonic intervals for state guards,
outcome hashing, and private GC/retained-value rehashing. Invocation results and
tracebacks are released immediately after the snapshot, inside the hashing phase,
not carried into another call or batch. For each phase and size, per-call costs
are capped at the original's upper order-statistic interval bound. The interval
uses the same ranks as selection and only measured, non-warmup samples. All
variants, including the original, use that common bound; pairing individual
observations would penalize ordinary noise. Extra work above the bound remains
charged, even for byte-identical canonical outcomes: equal values and alias
shapes do not prove equal physical table capacity or allocation locality. As
observations arrive the bound and all adjusted walls are recomputed;
no incomplete round contributes to the final bound. The sum of exclusions must
not exceed the worker's observed
wall, which must not exceed the parent's observed wall. Adapter body-clock values
never determine the subtraction. Hash transfer and comparison happen in a
separate untimed request; calibration still uses the full physical driver cost.

Tiny body improvements may remain unconfirmable against residual IPC/measurement
uncertainty. `measurements.native_gain_floor` reports the observed parent noise,
charged trusted-phase excess, and an estimated minimum confirmable body gain at
the deciding size. `excess_by_phase_us` separates median charged guards,
encoding, and finalization (private GC plus retained-value rehash) costs; its
separately calculated medians need not sum to the aggregate median. This local
diagnostic is not a guarantee or a relaxed floor;
both timing sets must still qualify. Prefer meaningful improvements clearly
above that estimate, and keep the original when independent evidence is absent.

Both hash-seed correctness runs remain mandatory. The post-check reserve uses
only the active workers' primary-seed check costs, because those are the checks
repeated after timing. If correctness and its required post-check reserve exhaust
the quick budget, the report says that calibration and sampling never started.
If interpreter startup instead consumes the budget before checks can begin,
the report says `quick budget exhausted during interpreter startup; use precise`;
it does not present an unmeasured comparison as a verdict.
Workload sets are independently checked; a winner must qualify on all required
sets. Measurements are empirical, not a proof for inputs outside the checked cases.

Native Python timing reuse is disabled. `--cache-timings` is ignored for native
Python, even if requested; do not interpret the flag as evidence of reuse or a
cached timing verdict. Other cacheable metadata does not replace fresh checks.

## JSON interoperability

JSON object keys `$serde_json::private::Number` and
`$serde_json::private::RawValue` are reserved and refused across languages,
including escaped spellings; strings containing those texts as values are not
reserved. Python dictionaries retain observable insertion order, and integer and
floating number kinds remain distinct. Legacy non-Python cache canonicalization
continues to sort object keys for deterministic identities; a regression in
that canonicalization was caught and corrected. Enabling ordered JSON adds exact
build dependencies `equivalent` 1.0.3, `foldhash` 0.2.0, `hashbrown` 0.17.2
and `indexmap` 2.15.0.

Interpreter instrumentation is not supported: `sys.monitoring` (including import
aliases), tracing/profiling hooks, `threading`, `threading.Timer`, and `_thread`
are refused. The runtime fingerprint includes all six monitoring tool IDs and
event masks. Active monitoring tools or changed masks are rejected outside the
invocation clocks, as are changes to the captured interpreter settings.
