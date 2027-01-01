# Manifest v1

This page describes function/SQL timing manifests. The separate strict
[`kind: "query_count"` manifest](query-count.md) uses a trusted repository test
and database statistics instead of generated inputs and timing.

`snail --workdir ./work [--report report.json] [--mode quick|precise]` reads one
UTF-8 JSON object on stdin (maximum 8 MiB; excess is exit 3). Unknown fields are rejected on **every schema
object**; test argument objects and mock return values are arbitrary JSON data.
Rust validation is authoritative for cross-field rules, unique IDs, depth/node
limits and UI detection. [Machine-readable schema](manifest.schema.json).

Optional [`workload` sets](workloads-and-patches.md) add real inputs alongside
generated inputs. `--emit patch` writes a snapshot-checked range diff when
`original.code_file` is used.

Step 2 **extends v1 additively** with optional `inputs.types`, `inputs.seed`,
`mocks`, and `repo`. Existing step-1 manifests still parse; explicit cases and
fallback type inference need no migration. Execution has separate safety limits
(exit 4). Step 3 adds the strict optional `postgres` section and SQL execution;
SQL now requires that section at evaluation plus `--pg-url`. See [SQL](sql.md).

SQLite queries use `language: "sqlite"` with a `sqlite` section (template and
typed parameters) instead of `inputs.types`; see [SQLite](sqlite.md).

Report paths are relative to workdir: `snail --workdir ./.snail-work/run --report report.json`
writes `./.snail-work/run/report.json`. Passing `--report ./.snail-work/run/report.json` instead writes
`./.snail-work/run/.snail-work/run/report.json`. The report's `report_path` records the resolved location.

## Example

```sh
snail --workdir ./.snail-work/run --report report.json --mode quick < manifest.json
# Report: ./.snail-work/run/report.json. --report is relative to --workdir, not cwd;
# do not repeat the workdir as --report run/report.json.
```

```json
{
  "version": 1,
  "language": "ts",
  "original": {
    "code": "function sum(xs: number[]): number { return xs.reduce((a, x) => a + x, 0); }",
    "entry": "sum"
  },
  "candidates": [{
    "id": "loop",
    "code": "function sum(xs: number[]): number { let total = 0; for (const x of xs) total += x; return total; }",
    "source": "agent"
  }],
  "inputs": {
    "cases": [{"name": "empty", "args": [[]]}, {"name": "mixed", "args": [[1, -2, 3]]}],
    "types": [{"type": "array", "items": {"type": "number"}}],
    "generated_sizes": [10, 1000, 100000],
    "seed": 42
  }
}
```

The example is not a promised performance win; correctness includes NaN/-0 and
floating-point edges, then the measured selection rule decides. The fixture
`tests/fixtures/full.json` also exercises advisory requested-runtime metadata.

## Read-only source ranges

Use `--manifest path/to/manifest.json` instead of stdin to resolve relative source
paths against that manifest's directory. For stdin manifests, the base is cwd.
Absolute paths also work. No source file is modified, copied back or reformatted. Source paths may not
overlap the report destination or the reserved workdir cache directory.
Replace **either** an original's or a candidate's `code` with:

```json
"code_file": {"path":"src/math.ts", "start_line":10, "end_line":16}
```

Exactly one of `code` / `code_file` is required per variant. Lines are 1-based
and inclusive; CRLF and the selected bytes are preserved. The UTF-8 regular file
must be at most 8 MiB and the selected range at most 256 KiB. Missing files,
unknown fields, zero/reversed/out-of-file ranges, partial functions and multiple
statements are manifest errors (exit 3). Paths/errors from source reads are not
copied into diagnostics or the usage journal.

TS/JS ranges must be one self-contained function declaration, const/let/var
function binding, or exactly one method of a simple named top-level class.
`export function`, `export const`, `export default function` (named or anonymous),
and `export async function` are accepted. Export context is retained for copied
replacements; the measured code/candidate is the inner declaration. Anonymous
default functions get the manifest's `original.entry` name for isolated execution.
Class methods may be static, async, getters or setters; valid TS
`public`/`private`/`protected`/`override` modifiers are retained too.
`readonly` is not a valid modifier on a method (function-valued class fields are
not method ranges). A method is measured as
an equivalent standalone function with the same name and parameters, not as an
instance with class state. It must therefore be self-contained; surrounding
imports, constructors and neighboring members are not supplied. A method range
or any candidate for it that uses `this` or `super` is refused with
`method uses this/super: not supported yet`. The enclosing class name as an
identifier token is also refused, with `method references its class: not supported yet`.
These checks include code inside recursively nested template interpolations;
comments and literal text do not count. The token policy is conservative, not
full lexical-binding analysis.
Copied replacements restore the original method name and static/get/set context;
a replacement declaration must keep the method name and async modifier. Simple
method-form candidate code is also accepted for query-count replacements.
Decorators, computed/`#private` names and two methods in one range are refused.
A conservative lexical gate refuses neighboring statements. For a function
binding, the range must also match one complete declaration in the full-file
parse, with only whitespace or comments outside it. Include every line of a
continued arrow body, even where its first line would compile on its own.
Node strips types and V8 compiles (never executes) each normalized function
before evaluation. Ambiguous constructs (e.g. object return-type
literals before a declaration body, complex typed bindings) may be refused;
use an inline snippet for those. The usual official Node/macOS requirements still
apply. SQL uses the PostgreSQL parser and must be exactly one statement; all
existing allowlist/transaction checks still apply afterward.

`report.code_files` lists variant ID, SHA-256 `file_hash` of the **whole file**,
`start_line`, and `end_line`, not the file path or contents. Manifest identity
includes resolved code and source hash/range, so changing even unselected lines
changes the manifest hash. Generated-input seed still derives from resolved
original/inputs/mocks, never the path. Inline-only manifest hashes are unchanged.

## Fields

- Required: integer `version: 1`, `language` (`ts`, `js`, `sql`), `original`,
  `candidates` (possibly empty), and `inputs`.
- `original.code` and candidate `code`: nonblank strings. TS/JS require
  `original.entry` matching `[A-Za-z_$][A-Za-z0-9_$]*`; every rewrite exposes that
  same identifier. SQL must omit/null `entry`.
- Candidate `id`: unique, nonblank, case-sensitive, no normalization; `original`
  is reserved. `source` is `agent` or `known-fix`. No built-in fixes until step 4.
- `runtime`: optional/null object with optional/null nonblank `node` or `postgres`
  version strings. Node applies only to TS/JS; Postgres only to SQL. These are
  **advisory caller metadata**, not interpreted semver constraints. Detected
  versions are reported separately. Actual TS/JS execution requires Node 24+.
- `link_readonly`: optional list of at most 32 extra repo-relative dependency
  directories for TS/JS repository tooling (`repo` or `--repo` required), e.g.
  `["vendor", "packages/shared-deps"]`. `node_modules` directories are discovered
  automatically. Linked directory contents do not count toward the copy byte/file
  limits. Paths must exist inside the canonical repo, without traversal or `.git`,
  and must not overlap one another. A link may neither contain a `code_file` nor
  lie within its containing directory tree. A root-level `code_file` therefore
  cannot be combined with dependency links; place measured source under a separate
  source directory. See [dependency trust limits](query-count.md#copies-trusted-test-execution-and-limits).
  Links require macOS; other platforms refuse with exit 6 and
  `read-only dependency links need macOS`. Workspace dependency symlinks that
  resolve into repository source outside `node_modules` are refused by package
  name, so tests cannot silently import the real original instead of the copy.
  This does not grant dependencies to the isolated candidate sandbox; package
  imports still require the independent package allowlist. Not an SQL option.
- `inputs.cases`: required array (may be empty). Each has required positional
  `args` array and optional/null string `name`. JSON cannot encode NaN, Infinity,
  undefined or Date; use type descriptions for their generated coverage.
- `inputs.must_differ`: optional array of up to 128 pairs of distinct zero-based
  indexes into `inputs.cases`, e.g. `[[0,1],[1,2]]`. In TS/JS and Python, both
  endpoints must return (or resolve) successfully and their canonical returned
  values must differ in **each** correctness timezone. Differences only in the
  arguments, mock calls, or return-to-input aliasing do not count. If the original
  violates a pair, the manifest is invalid (exit 3, no report or stdout). A
  candidate that violates a pair fails correctness; otherwise the full ordinary
  comparison still applies. Pairs apply to `inputs.cases`, not named workload
  sets. PostgreSQL and SQLite reject this field (exit 3).
- `inputs.generated_sizes`: optional/null, exactly three increasing positive u64
  integers if provided. Defaults to `[10,1000,100000]` at execution. Sizes drive
  generated benchmark inputs and are also checked once outside timing.
- `inputs.types`: optional/null array of recursive descriptions, one per ordinary
  argument. If missing/null, infer from the first explicit case; empty arrays
  infer number items. `[]` explicitly describes zero ordinary arguments.
- `inputs.seed`: optional/null u32; default first 32 big-endian bits of canonical
  hash of `{original,inputs,mocks}` (absent mocks become `[]`). Candidate/repo/
  threshold changes do not change cases. Generation is repeatable for the same
  source/inputs/mocks/seed and tool.
- `mocks`: optional array (default `[]`, maximum eight). Each strict object has
  required simple-identifier `name` (unique), arbitrary optional `returns`
  (default null), and optional boolean `asynchronous` (default false). Append one
  named spy function to the args per mock, in manifest order; compare canonical
  arguments and global call order as well as result/error. Example:
  `"mocks":[{"name":"save","returns":7,"asynchronous":true}]` for
  `async function f(x, save) { return await save(x); }`.
- `repo`: optional/null nonempty path to a **trusted** target repo. Use its already
  installed tsc/eslint/prettier in one temporary copy under workdir. Only **new**
  diagnostics versus the original disqualify; unavailable tools/config/copy
  limits are skipped. Overlapping workdir/repo is exit 2. Never installs or
  writes the target repo. [Details and integration limitations](execution.md#repository-checks).
- `postgres`: SQL-only strict configuration for a marked tool-only template,
  parameter types, three parameter scales, optional `writing` and timeouts.
  No connection URL/credentials in the manifest. See [SQL manifest](sql.md#manifest).
- `thresholds`: optional strict object; fields independently default to
  `min_relative_gain: 0.10`, `min_absolute_gain_us: 1.0`. They can only be stricter:
  relative finite in `[0.10,1]`; absolute finite and ≥1 microsecond. Lower floors
  are manifest errors (exit 3).
- `limits`: optional strict object. `limits.request_timeout_ms` is the
  per-request sandbox timeout, an integer **1000..=60000** (1 s to 60 s); other
  values or unknown fields are manifest errors (exit 3). Omitted, the defaults
  stay **2000 quick / 5000 precise**. One request is **not one call**: it is a
  whole correctness pass (every check of a variant: explicit, 33 edge and 16
  seeded cases in two time zones, coverage cases and one call per generated
  size, so about 100 calls for TS/JS/Python generated inputs) or one timed
  batch. Each call gets roughly the timeout divided by that count: an original
  that needs 1–2 s per call still times out at 20000 ms. **Reducing the input
  is usually the first fix**; raise the timeout when the calls are only a little
  too slow. The same
  value applies to the original and every candidate, in TS/JS, Python and SQLite
  (SQLite's fixed 500 ms per-statement limit still applies inside a request).
  The shared evaluation budget (8 s quick / 60 s precise) still bounds the run:
  quick mode clamps a larger value to 8000 ms, reports the effective value in
  `execution.request_timeout_ms` and prints a `snail: note:` line on stderr.
  PostgreSQL SQL refuses it (exit 3); use `postgres.statement_timeout_ms`.
  A configured value is part of the [cache](cache.md) key and the manifest hash,
  so cached timings never mix timeouts. Example: `"limits":{"request_timeout_ms":15000}`.
  When a request to the **original** exceeds the timeout, snail retains the
  original (exit 0, not certified) with `decision.reason: "baseline_timeout"`
  and a `decision.guidance` sentence (also on stderr as
  `snail: baseline_timeout: ...`) naming the timeout, phase and case, the
  approximate calls in that request, and the fix: reduce the input first, or
  raise `limits.request_timeout_ms`. A Python or SQLite original whose worker
  is killed by its CPU-time limit (equal to the 8 s / 60 s budget; see
  [Python](python.md#correctness-and-measurement)) is also `baseline_timeout`,
  with guidance naming that limit. A candidate timeout still fails only that
  candidate.

### Type description grammar

```text
{"type":"number","domain":"any" | "finite" | "integer"} | {"type":"string","scale": true | false} | {"type":"boolean"}
| {"type":"null"} | {"type":"undefined"} | {"type":"date"}
| {"type":"array","items": <description>,"scale": true | false}
| {"type":"object","fields":{"key": <description>, ...}}
| {"type":"nullable","of": <description>}
| {"type":"optional","of": <description>}  // on object fields (possibly wrapped) only
```

Number `domain` is optional, default `any`: includes -0/NaN/±Infinity. `finite`
retains -0/fractions, excludes nonfinite values; `integer` uses safe integers
and excludes -0. Domains recursively constrain **generated** values; explicit
cases are never filtered. Defaults/inference are recorded in the report.

`scale` is optional on arrays/strings. Exactly one collection scales: the one
marked `scale: true`, otherwise the first eligible array in a depth-first walk
(argument order, sorted object field keys), falling back to the first string.
`scale: false` excludes a collection. At most one `true` is allowed; a marker
inside another array is refused to avoid multiplying size at nested levels.
The selected path and `scaled`/`unscaled` status are reported in
`execution.scaling`. Arrays scale their **element count**, strings their Unicode
base repeat count (not bytes/code units). Other arrays use four elements (up to
eight for edges); other strings use four repeats plus a bounded seed suffix
(edges use a fixed Unicode list). Objects do not attenuate the selected size.
Numbers may vary magnitude with size; scalars do not scale the amount of work.
If there is no eligible collection, measure only the first generated size and
allow a winner using the same ≥10% relative and ≥1 µs absolute floors there.
The report labels `verdict_basis: "unscaled"` with the note
"no input scaling: the gain is measured at a single input size"; this is not a
size-scaling claim. Scaled runs keep all three size comparisons.

`nullable` generates null for one quarter of deterministic generated indexes,
including explicit null coverage in the edge suite; otherwise it generates `of`.
`optional` is allowed on object fields, including under other wrappers: one quarter of indexes omit the
key, one quarter include it as undefined, and half include a generated `of`.
Both `optional(nullable(T))` and `nullable(optional(T))` are supported on fields.
Each wrapper derives its own index before descending, so its child's branches
are not suppressed by the parent's residue filter. Untimed checks also force
every wrapper's null/missing/undefined branch separately through present ancestors.
This tests missing versus own-undefined distinctly. Shares are generator-index
rules, not promises about every small finite sample. Wrappers on the selected
scaling path are always present/non-null **in benchmark-size inputs** so all three
sizes exercise that collection. On unscaled inputs, wrappers along a selected
number/string/Date freshness path also stay present for distinct timed content;
all untimed wrapper checks still exercise null/missing/undefined.
Use explicit cases for application-specific combinations. For example:
`{"type":"object","fields":{"rows":{"type":"nullable","of":{"type":"array","items":{"type":"number"}}},"label":{"type":"optional","of":{"type":"string"}}}}`.

Maximum depth five (root zero: six levels, including wrappers), 128 nodes across
arguments, at most eight mocks: violations are **exit 3**, not execution-cap exit
4. No unknown fields even on leaf types. Objects have all listed fields except
those explicitly described as optional.
General unions remain unsupported. SQL has its separate scalar/array/nullable
grammar under `postgres.parameters`. No arbitrary class instances, shrinking,
or exhaustive combinations. Choose a suitable domain; the generator does not
learn a function's implicit preconditions. See [coverage and equality](execution.md#deterministic-cases-and-equality).

Execution limits are separately refused with exit 4: >16 candidates, >256
explicit cases, >256 KiB code per variant, or generated sizes >1,000,000. These
limits do not change the old v1 manifest parser's accepted size/code values.

### UI restriction

React/JSX/TSX remains unsupported (exit 4), including UI in candidates. A small
lexical heuristic masks quoted string literals, template literals (including
interpolations), comments, and common regex literals before looking for React/ReactDOM identifiers,
fragments, named closing tags, and self-closing tags. Actual React module
imports/requires are detected separately at real string-token positions.
`return "<b>" + x + "</b>"` and JSX-looking comments/templates pass; ordinary TS
generics/comparisons also pass. Real closing/self-closing JSX still fails.

This is not a parser or a security boundary: complex regex/division ambiguities, nested template syntax, incomplete/obfuscated JSX and JSX inside template interpolations have
heuristic limitations. Sandbox enforcement is independent of this check.
Node strips erasable TS only; enums/value namespaces/parameter properties return
exit 4. Exports and ESM-only packages are outside the snippet contract; static
imports from exact allowlisted CommonJS packages are supported (see below).

## Stdout, exits, determinism

Success stdout is **only selected code**, preserving the decoded code's UTF-8
bytes, with one LF appended only if missing. No trimming, CRLF conversion, labels,
logs, or timestamps. Help/version are conventional informational exceptions.
Write the atomic report before emitting code. Original retained is exit 0,
including no candidates or all candidates failed; inspect the report rather
than interpreting stdout as a correctness certificate. Exit 5 stays reserved.

Case generation, hashing, equality and the pure selection rule are deterministic.
Timing and measured winner/report bytes are **not** globally deterministic under
runtime noise; exact timing ties use manifest order. Clear-fixture quick tests
check the same stdout on repeated runs. Default mode is precise; quick is
bounded exploratory sampling. Cache remains step 5.

## Pure selection rule

`selection::select` receives actual baseline/candidate timings in manifest order.
Require nonempty, strictly increasing positive sizes, finite positive medians,
finite confidence bounds `0 <= lower <= median <= upper`, and matching sizes.
Failed/invalid/incomplete candidates cannot win. Measured execution additionally
requires all three sizes for scaled inputs (one for unscaled inputs). The
deciding-size conservative bounds must clear the floors below, with at least 8
fresh precise samples (3 in exploratory quick mode). This heuristic is not a formal significance proof.

Require both floors at the **largest size**, inclusively:

```text
original_median - candidate_median >= original_median * min_relative_gain
original_median - candidate_median >= min_absolute_gain_us

# Also required at the deciding (largest) size:
original_lower_bound - candidate_upper_bound >= original_lower_bound * min_relative_gain
original_lower_bound - candidate_upper_bound >= min_absolute_gain_us
```

A **smaller** size disqualifies only when **both** allowances are exceeded:

```text
candidate_median > original_median * 1.05
AND candidate_median - original_median > min_absolute_gain_us
```

Thus a sub-microsecond increase alone cannot disqualify a candidate under the
default 1 µs floor. The inclusive absolute allowance follows a stricter manifest
absolute threshold too.

Use relative roundoff tolerance `1e-9` times the larger compared magnitude
(gains for gain floors, medians for regression). This handles 10.1 → 9.09 μs
without permission to lower schema floors. Among qualifiers, lowest largest-size
median wins; exact ties keep the first in manifest order. Otherwise original.
[Sampling and interval interpretation](execution.md#three-size-timing-and-selection).

SQL URLs default to explicit local hosts/Unix sockets only. Non-local NoTls
connections require `--pg-allow-remote-plaintext` (unencrypted credentials/data).
Use a dedicated CREATEDB role without superuser; see [SQL setup](sql.md).


## Additive known-fix fields

`known_fixes` defaults to `{enabled:true, disabled_rules:[], unique_keys:[]}`.
`enabled:false` opts out even if the CLI says `--known-fixes on`. `disabled_rules`
selectively opts out by rule ID. `unique_keys` contains at most 16 unquoted,
lowercase `{table,column}` pairs declaring unique NOT NULL SQL ORDER BY keys;
the scratch database validates their indexes before the generated query is used.

A mock may declare `batch_of:"scalarMockName"`: both must be asynchronous,
non-nested declarations. The batch has no independent return behavior; omit its
`returns` (or use null). It expands its input array into the scalar logical trace
and returns an ordered array of independently decoded scalar return values.
Optional async `delay_ms` is an integer 0..5, default 0; it models latency in the
timer. A batch uses the scalar's delay once. These are explicit mock contracts,
not guesses about an arbitrary production dependency. See
[the exact rule preconditions and binding adapters](known-fixes.md).

Source ranges are checked in the **whole file lexical context**, not merely as
an isolated substring. Boundaries inside TS/JS comments, strings or templates
(including nested `${}`), or SQL comments/quoted/dollar-quoted text, are refused.
TS/JS uses previous-token context to distinguish division from regex literals
(including character classes/escapes). Parser-context-dependent cases branch
into both readings; a boundary must be live in every valid lexical reading.
Ambiguity that changes boundary liveness is refused, not guessed. Unclosed literals/comments
and excessive template nesting are refused. Same-name TS overload signatures
may precede the implementation; signatures for another name are refused.

For `.tsx`, `.jsx`, `.js`, `.mjs` and `.cjs`, JSX before the end of a range is refused with `unsupported source context: JSX
before the range`: JSX text (including apostrophes) is not ordinary JS lexical
context. JSX only after a range is allowed; a pure helper above a component can
be extracted, including after normal React imports. For `.tsx`/`.jsx` inputs the
range must also begin at brace depth zero in every valid lexical reading,
except a supported direct member of a simple named class.
Neither a nested helper nor function-looking JSX text can be promoted into an
original. The lexer uses bounded nesting/work/branch counts and fails closed
when source context is too complex. A helper below a component is refused. In `.ts`, `.mts` and `.cts`, angle
assertions such as `<T>x` are not treated as JSX.

JS/TS source files with legacy `<!--`/`-->` markers outside strings, template
text or comments are unsupported. Raw U+2028/U+2029 outside strings/template
text (including in comments) are also unsupported; ordinary LF/CRLF is fine.
When JSX prevents ordinary lexing of a later suffix, these special markers in
that suffix are conservatively unsupported regardless of quoting.

## Installed package allowlist

Optional TS/JS field **`"packages": ["lodash", "luxon", "lodash/fp"]`** grants
exact, case-sensitive module specifiers (at most 32, no duplicates, paths,
`..`, URLs, built-ins or wildcards). Omission means no packages. Listing
`lodash` does **not** authorize `lodash/fp`, or vice versa. SQL accepts only an
empty list. Both original and candidate snippets have the same capabilities.

```json
{
  "version": 1,
  "language": "js",
  "packages": ["lodash"],
  "original": {"code": "import _ from 'lodash'; function f(xs) { return _.sum(xs); }", "entry": "f"},
  "candidates": [],
  "inputs": {"cases": [{"args": [[1, 2, 3]]}], "types": [{"type": "array", "items": {"type": "number", "domain": "integer"}}]}
}
```

Set `repo` in the manifest or **`--repo /path/to/target`** on the CLI (overrides
`repo`). Otherwise package resolution starts at the CLI's current directory.
Node's own CommonJS resolution is used from that directory, including hoisted
and symlinked installs and package exports. A self-reference resolving to the
target repository (or its ancestor) is refused rather than granting that tree. The CLI **never installs or downloads**.
Missing packages/dependencies return exit **6** naming the package. The original
cannot execute an unlisted import/require (exit **4**); an unlisted candidate
is marked failed **before that candidate runs**, with a named refusal reason.
Literal `require('name')`, static default imports, named imports (including
`as` aliases), namespace imports and side-effect imports are supported. Imports
are lowered to the resolved CommonJS exports in the snippet's realm; exports,
ESM-only packages, combined default/named bindings, dynamic/computed module
requests and escaped identifiers are unsupported. Module operations in template
substitutions are conservatively refused. This is not a general application
module loader, TS transpiler or Node API grant.

Installed package code is evaluated in the worker's own realm and cached once
per worker, **before checks/timing**, including when a snippet calls require
inside its function. Mocks remain realm-local and work with package callbacks.
Packages must be pure and deterministic. Internal static CommonJS requests are
resolved by Node ahead of evaluation and restricted to the resolved dependency
closure. Optional missing dependencies and unsupported built-ins throw locally;
a package that requires them cannot load. Computed internal requests are refused
locally. Native `.node` files, `binding.gyp`, and packages declaring install or
postinstall hooks are refused (exit **6**, `native addon not supported`). No
lifecycle scripts run. Bounds: 128 dependency roots, 30,000 scanned files,
4,096 loaded modules and 16 MiB of module source or lockfile bytes (the existing
8 MiB worker protocol limit can refuse a large serialized graph earlier).

`report.packages` records every allowlisted specifier and resolved transitive
package's `name`, `version`, canonical `root`, `dependency` flag and
`lockfile_hash`. The nearest target/ancestor lockfile is selected in order
`package-lock.json`, `pnpm-lock.yaml`, `yarn.lock`; its SHA-256 and canonical path
are reported, or null if absent. `read_allowlist` lists only canonical files:
source files initialized by a bounded isolated package-preload worker, their
`package.json` metadata, and the lockfile. Node receives one `--allow-fs-read`
grant per file; Seatbelt adds the same literal files, never package trees.
Unreferenced dependencies (including optional installs) are not visited or granted.
The sealed plan may also contain statically discovered lazy CommonJS modules;
they execute from those in-memory sources without gaining filesystem access.
An unresolved/unsupported speculative require is refused only if actually loaded.
`__filename` and `__dirname` inside packages are root-relative, not install paths.
Existing harness/variant and runtime/system startup allowances are
unchanged; network and writes remain denied. Trusted repo formatting/checking
uses its existing separate copied-repo profile, not candidate capabilities.

Cache identity includes exact requested names, all resolved package versions
and roots, the lockfile hash, and `module_graph_hash` (SHA-256 of the resolved
module sources and edges, including valid discoverable lazy modules). Editing
installed source invalidates cached timings even without a version/lockfile bump.
Packages are read-only, caller-trusted installed inputs: do not modify them or
the lockfile during a run.

## Generated input contracts

Array descriptions accept `of` as an alias for `items` (not both). On object
arrays, `unique_by` names known, distinct fields:

```json
{"type":"array","of":{"type":"object","fields":{"system":{"type":"string"},"metric":{"type":"number","domain":"integer"}}},"unique_by":["system","metric"]}
```

All generated arrays, including edges, timed inputs and a supplemental untimed
4093-element probe, contain no repeated key tuple. Equality uses typed canonical
values (not string concatenation). Optional/missing fields compare as undefined.
A finite or difficult-to-generate key domain can produce fewer elements than the
requested size: generation stops after 64 consecutive duplicate attempts. Sizes
are upper bounds in this case; do not infer scaling from an exhausted key domain.
Explicit cases are caller-owned and are not filtered.

Strings accept `samples: ["ready", "", "雪"]` (at most 64, each <=65536 UTF-8
bytes). Each sample gets a dedicated untimed check through present wrappers.
Fresh timed batches rotate literal samples and ordinary generated strings using
`(batch + call) % (samples.length + 1)`, identically for original, oracle and
candidates. Samples are literal, not padded to the selected size; they can include
empty, Unicode and long strings. Default generated string edges and nested string bounds stay unchanged. These are deterministic coverage rules, not distribution weights
for production traffic.

Optional `pattern` constrains the **entire** generated string and every sample.
It supports Unicode literals, ASCII alphanumeric classes/ranges (`[a-z0-9]`),
`?`, `*`, `+`, `{m,n}`, and top-level `|`. Escape punctuation to use it literally.
No groups, lookarounds, anchors, negated classes, dot, backreferences or shorthand
classes. Unsupported/malformed patterns and nonmatching samples return exit 3.
Patterns are <=256 bytes, <=64 alternatives; repeats are bounded to 256 (`*` is
0..256, `+` is 1..256), total branch length <=4096 Unicode code points. These
bounds cap pattern-generated sizes; patterns need not provide distinct content.
Use explicit cases for other application preconditions.

`{"type":"enum","values":["A","B"]}` or `{"type":"enum","values":[1,2]}`
generates only those values. Supply 1..256 distinct strings **or** numbers; mixed
and empty lists are refused. Enum-only inputs are unscaled and memo-sensitive.

Virtual named enum imports need no installed package or source file:

```json
"imports": {"./status": {"Status": {"A":"A", "B":"B"}}}
```

Use `import { Status } from './status';` in each snippet. Exact relative names
starting `./` only, no `..` or empty path components. At most 32 modules / 64 KiB
serialized JSON; export names are simple identifiers and each exported enum object
has 1..256 string/numeric values. They are parsed into the sandbox's own realm,
frozen and shared by name **within one worker**, never read from disk. Original
and candidates receive the same definitions. Imports enter cache identity; SQL
refuses them. This supplies enum **objects**, not non-erasable TS enum declarations.

SQL supports `postgres.max_parameters` (default 16, hard max 64), nonrecursive
CTEs, explicit writing INSERT and deterministic date/time/JSON expressions;
see [the SQL contract](sql.md#deterministic-date-time-and-json-expressions).

`postgres.template` may reference a safe existing name after explicit
[`pg-template --adopt NAME`](sql.md#explicit-adoption-of-existing-templates).
Unmarked, system and scratch databases are never accepted as templates.

String samples are **additional** literal checks: they never replace the default
empty/Unicode edges on strings without a pattern. Patterned strings keep every
generated value inside the pattern. Every enum member, sample and alternation
branch receives a dedicated untimed check. Finite-domain timed ordinals are
independent of positional hashes and rotate per element and uniqueness retry;
all variants still receive identical batches. Literal sample validation uses
linear interval-NFA reachability (no ambiguous backtracking) and validates
identical literals once per type. Virtual enum export/member names `__proto__`,
`constructor` and `prototype` are refused.

Deciding-size conservative bounds must clear both floors. Width alone neither
accepts nor rejects a winner: a wide but clearly separated pair can qualify,
while narrow overlapping intervals cannot. A 5% precision target is only an
adaptive stopping heuristic/report label. Precise requires 8 fresh samples per deciding variant (otherwise
`too few samples (N<8)`) and stops at a fixed maximum of 128 samples per size;
quick takes up to 3 and remains exploratory. For worker-backed evaluation, after
calibration precise can stop before measured samples if the minimum 8-round plan
is projected to exceed 10 minutes. PostgreSQL instead reports that projection
and `limit_ms` for information; its 60-second evaluation budget governs
sampling. The 128-round worst-case projection is informational for all backends.
If a worker-backed minimum exceeds the limit, try quick mode, fewer candidates,
fewer or smaller sizes, or fewer cases. No manifest field changes these caps. See [execution limits](execution.md#three-size-timing-and-selection). Bounds that cannot clear the floors report
`conservative gain below the floors`. A real budget stop with missing timings
reports `budget reached`. Smaller-size regression allowances are unchanged.
Failure logs from CI are retained as artifacts; missing log files make the
upload step fail explicitly.

For equal 2–5% relative interval half-widths, the conservative 10% floor means
roughly 13–19% median gain (about 13.5–18.6%), in addition to the absolute floor.
This is not a separate raised threshold; it follows from comparing bounds.

### Relative source context

Function `code_file` runs inherit the original file's static imports. Relative
TS/JS sources must stay inside the repository and pass conservative module-purity
admission; bare package imports need the exact package allowlist. See
[relative imports](relative-imports.md) for resolution, limits and diagnostics.
