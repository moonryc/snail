# Known-fix proposals (step 4)

The CLI tries five deterministic rules against the **original only**, after manifest
validation. `--known-fixes on|off` defaults to `on`. Library users explicitly call
`known_fixes::generate(&mut parsed, Switch::On)` before evaluation. Disable all
rules in a manifest with `"known_fixes":{"enabled":false}`; disable individual
rules with `disabled_rules:["await-loop"]`. The CLI flag cannot override a manifest
opt-out. No new dependencies are needed.

These are proposals, not trusted transformations. Every candidate is appended
(after user candidates, in the order below), with `source:"known-fix"` and
`id:"kf:<rule>"`. It follows the **same** correctness, generated-edge, outcome-kind,
global mock-trace, fresh-input, every-timed-call, post-timing, sandbox/SQL rollback,
and statistical selection paths as an agent candidate. A source label grants no
capabilities. No rule changes the selector. Applied does not mean correct or fast.
The 16-candidate cap includes proposals; an occupied ID/capacity is an explicit
skip, never an overwrite. The manifest hash still identifies the submitted input,
not an internally expanded manifest.

## `await-loop`

Recognizes only a single `async function f(xs, dependency...)` declaration with
simple identifier parameters and this entire body (whitespace/semicolons may vary):

```js
const out = [];
for (const item of xs) { out.push(await get(item)); }
return out;
```

`xs` must be an unwrapped array input. The target is either `Promise.resolve` or
one injected, asynchronous scalar mock, bound by name in manifest order after all
ordinary arguments. The loop variable and output variable must be fresh locals;
`Array` and `Promise` must not be shadowed. Simple `number[]`-style parameter
annotations are accepted in TS, not arbitrary type syntax. Emits:

```js
return await Promise.all(Array.from(xs, item => get(item)));
```

`Array.from` follows for-of iteration, including sparse-array holes; `.map` would
silently skip those calls. The permitted inputs/mocks have no callable thenables,
getters, rejecting dependency, mutation, or externally observable per-item work.
Any additional statement, accumulator, alternate loop, computed target, index
lookup, conditional, comment/string/template, or unsupported token causes a skip.
This deliberately does **not** attempt general dependency analysis.

## `batch-mock`

Recognizes the same body, with `get` an injected async scalar mock. Requires a
second injected async mock such as:

```json
{"name":"batchGet","batch_of":"get","asynchronous":true}
```

Emits `return await batchGet(xs)`. This is a **declared semantic adapter**, not an
arbitrary second mock with a conveniently matching value. Its returns field must
be absent/null and its delay_ms omitted/0; its effective value and delay come from the scalar mock. For each
item, in order, it records the *scalar* logical call `get(item)` and produces a
fresh decoded copy of the scalar return. The whole batch resolves to the ordered
array. Empty batches record no calls. Duplicates and undefined items are retained.
Global call-sequence equality remains mandatory: no missing/extra/reordered scalar
calls are excused. Other mocks' normal trace behavior is unchanged. Nested/cyclic
batch declarations and synchronous declarations are invalid.

Ordinary async mocks may specify `delay_ms` (integer 0..5, default 0). It models
bounded async latency, included in timing; the call is recorded before waiting.
Batch latency is charged once per batch, not once per logical item. It does not
model production network/transaction behavior. Without latency a concurrency
rewrite can easily be slower; that is a valid non-selection outcome.

## `offset-keyset`

Requires exactly `SELECT <columns-or-*> FROM <one unaliased table> ORDER BY key
[ASC] LIMIT <positive integer literal> OFFSET <expression>`. No filters, joins,
aggregates, DISTINCT, CTEs, grouping, descending order, or qualified/quoted names.
Declare the unique, non-NULL ordering key:

```json
{"known_fixes":{"unique_keys":[{"table":"records","column":"id"}]}}
```

The ordinary SQL validator still checks all query constructs. In the scratch DB,
the declaration must be backed by a valid, nonpartial, single-key unique B-tree
index using its default operator class and the column's collation; the column
must be NOT NULL. A false declaration fails the candidate, never the original.

The rewrite seeks the **actual** offset boundary with an index-only subquery:

```sql
SELECT id, payload FROM records
WHERE id >= (SELECT id FROM records ORDER BY id LIMIT 1 OFFSET greatest(0,$1))
ORDER BY id LIMIT 10
```

It does not replace offset with `id > n`, infer the previous page cursor, or assume
keys are dense/positive. Gaps and exhausted pages are preserved. The boundary
still requires O(offset) index traversal: this is not an O(1) cursor API. A narrow,
all-visible index versus wide heap rows can make it worthwhile; other cases may
not win. A caller that already has the previous page's unique key should use a
real cursor query directly.

## `in-any`

Rewrites exactly one non-negated IN expression, leaving its surrounding expression
unchanged. Supports:

* At least two numeric SQL literals: `x IN (1,2,3)` → `x = ANY(ARRAY[1,2,3])`.
* The complete, homogeneous scalar parameter list `$1,$2,...`, in order, used
  nowhere else: `x IN ($1,$2)` → `x = ANY($1)` with internal binding metadata
  packing **all original arguments** into one array. Nullable scalar elements
  remain NULL elements. Nested arrays/mixed types/reused placeholders are skipped.
* `x IN (SELECT unnest($1))` when `$1` is declared an **unwrapped, nonnullable**
  array parameter → `x = ANY($1)`. Nullable arrays are skipped: IN over zero rows
  and ANY(NULL) do not have the same result. Nullable array *elements* are fine.

For the packed form, every explicit/generated/fresh timed argument vector is
adapted identically, outside the query timer like ordinary parameter encoding.
Its prepared parameter type and EXPLAIN binding are adapted too. The report's
`parameter_binding` explicitly describes this interface change: **if adopting the
printed query, bind one array instead of the original scalar placeholders**.
This metadata is internal, never enabled by a candidate-supplied source or ID.
The array already supplied to the unnest form needs no binding change. PostgreSQL
already optimizes many IN lists; merely changing syntax need not improve speed.

## `keyset-row-compare`

Recognizes a two- or three-column lexicographic WHERE predicate on one unaliased
table, for example:

```sql
SELECT a, b FROM page_entries
WHERE a > $1 OR (a = $1 AND b > $2)
ORDER BY a, b LIMIT 20
-- proposal: WHERE (a, b) > ($1, $2)
```

All inequalities must point the same way and ORDER BY must contain exactly those
columns, in that order and direction (`>`/`>=` with ASC, `<`/`<=` with DESC).
Default ASC is accepted. Mirrored operands (`$1 < a`) and factored/expanded
three-column chains are supported. Prefix comparisons **must be strict**; only
the final column may be inclusive: `a > $1 OR (a = $1 AND b >= $2)` becomes
`(a, b) >= ($1, $2)`, not a chain beginning with `a >= $1`.

Every column must have an actual **NOT NULL** constraint in the template schema,
verified on the scratch clone before preparing the proposal. The unqualified
table name resolves through the connection's `search_path`, just like the query. No manifest
assertion, index alone, current lack of NULLs, or observed output equality can
substitute for that constraint. This is a conservative policy choice: the recognized row comparison and OR
chain are also equivalent with nullable columns under SQL three-valued logic.
The rule nevertheless requires NOT NULL as its admission contract.
Nullable cursor parameters are still checked by the ordinary NULL equality suite.
Mixed directions, mismatching/missing ORDER BY, non-strict prefixes, incomplete
chains, expressions in place of columns/parameters, joins, aliases and CTEs skip
with a reason. No uniqueness declaration is needed, and an index is not required
for correctness (a matching composite B-tree can make the rewrite faster).
All other query clauses and parameter bindings are preserved.

Library generation stages a schema-dependent proposal internally. Until SQL
execution verifies the schema, the rule reports `skipped: NOT NULL schema
preconditions have not been checked`. Nullable columns leave a skipped rule
with no candidate ID, and a `skipped` candidate with zero timed calls; they are
never tested as a potential winner. Eligible proposals still undergo every
ordinary correctness, fresh timed-output and post-timing check. See the
[public example](../examples/known-fixes/keyset-row-compare/README.md).

## Reporting and diagnostics

`known_fixes` lists all five rules with `applied`/`skipped`, a reason (skips begin
`skipped:`), and nullable `candidate_id`. The normal candidate entry contains the
outcome, measurements, source, and optional parameter-binding note.

TS/JS output equality still uses full typed canonical digests, not previews.
Small check results carry readable leaf metadata. On larger failed checks a
bounded paginated diagnostic exchange locates the first differing leaf by prefix
digests; a long matching value cannot conceal a later path. Strings are JSON
strings, with escapes for lone surrogates; numbers preserve -0/NaN/Infinity.
Paths include object fields/array indices, outcome kinds, and mock-call arguments.
Values are limited to 200 characters but paths are not truncated. Timed-only
failures use an explicitly labeled diagnostic rerun of the same derived input;
stateful/nonreproducible failures remain failed, not re-certified by that rerun.
Timeout/worker failures say why diagnostics are unavailable; previews never decide
acceptance. SQL diagnostics retain the original row-order policy, locate differing
column metadata, rows/fields, NULLs, affected count or changed-table state, and
render common scalar types as readable values (opaque binary values retain a
bounded hex form). SQL timed-only failures likewise diagnose a rolled-back rerun.

See [public examples](../examples/README.md). Timings are machine-dependent; the
examples are opportunities, not baked-in winning decisions.

Diagnostic lines are bounded to 768 characters; at most eight repeated failures
are listed per variant. Long paths retain a prefix and SHA-256 of the full path.
