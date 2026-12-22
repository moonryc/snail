# SQLite query execution

snail checks and times read-only SQLite queries against one caller-supplied
template database. The original and every candidate run in their own owned
worker process over the same private, read-only copy of that template.

**Platform: macOS only.** The worker boundary uses Seatbelt. On Linux and other
platforms a SQLite manifest fails closed with exit 6 before the template is read
or copied; there is no unsandboxed fallback.

## Manifest

```json
{
  "version": 1,
  "language": "sqlite",
  "sqlite": {
    "template": "./fixtures/items.db",
    "parameters": [{"type": "integer"}]
  },
  "original": {"code": "SELECT id, label FROM items WHERE code + 0 = ?"},
  "candidates": [{
    "id": "seek",
    "code": "SELECT id, label FROM items WHERE code = ?",
    "source": "agent"
  }],
  "inputs": {"cases": [{"args": [7]}, {"args": [999]}], "seed": 11}
}
```

- `sqlite.template` is a path to a standalone SQLite file, relative to the
  manifest's directory (or the current directory for stdin).
- `sqlite.parameters` declares one storage class per `?`/`?N` parameter:
  `integer` (signed 64-bit), `real` (finite; write JSON reals with a fraction or
  exponent, such as `1.0`), `text` (UTF-8), `blob` (an array of bytes `0..=255`)
  or `{"type":"nullable","items":{...}}` around one of those. Values are bound
  as typed parameters, never interpolated, and are never coerced to another
  storage class.
- `inputs.cases` and every `workload` set must match the parameter types.
  `inputs.types` and `inputs.generated_sizes` do not apply; `inputs.seed` does.
- `original` and each candidate are SQL text (`code`) or a one-statement
  [`code_file` range](workloads-and-patches.md); `entry` is not used.
- `postgres`, `python`, `runtime`, `repo`, `packages`, `mocks`, `imports` and
  `link_readonly` are refused. PostgreSQL known fixes do not apply.

## The template

The template must be a **trusted, offline, standalone** database file, not a
live application database: snail does not detect other users of a file. It is
limited to 64 MiB and must be a regular file with a single link: a symbolic
link, a hard-linked file, a FIFO or another special file is refused (exit 3). A
`-journal`, `-wal` or `-shm` sidecar next to it is refused (exit 3) rather than
copied or checkpointed. A file that SQLite cannot open, configure or
integrity-check is an invalid template (exit 3). snail never opens the template
for writing.

The template is hashed twice while it is copied into a new private directory
beneath the workdir; any change during the copy is refused. All workers read
that copy. After the run, snail rechecks the template and refuses the result
(exit 3) if it changed. The copy is then removed; a cleanup failure, such as an
unexpected new file in the private directory, is an error (exit 70) and the
directory is left in place for inspection.

## Admitted queries

Each worker opens the copy read-only, verifies it with a full `integrity_check`,
and reads its schema from SQLite itself. A statement is admitted only if it is
exactly **one `SELECT` over one ordinary table** with:

- unqualified plain columns (not hidden or generated) whose comparison
  collation is `BINARY`, in the projection, `WHERE` and `ORDER BY`;
- `WHERE` built from comparisons, `AND`/`OR`, arithmetic, `||`, `IS [NOT] NULL`,
  literals and parameters;
- `ORDER BY` only when the order is proven total: the `ORDER BY` columns and
  the projection both include every column of a complete, non-partial unique
  key (such as the primary key) whose columns are `NOT NULL` and `BINARY`;
- constant `LIMIT`/`OFFSET` only after such a total `ORDER BY`. A candidate must
  keep the original's `LIMIT`/`OFFSET` exactly: adding, removing or changing a
  bound is refused, because it can agree on one template and differ on larger
  data. A bound written with an anonymous (`?`) or named (`:name`) parameter
  counts as unchanged only when the whole statement is unchanged; use a numbered
  parameter (`?2`) or a literal.

Joins, subqueries, CTEs, compound queries, functions, aggregates, `DISTINCT`,
wildcards, output aliases, views and virtual tables are refused for now, as are
every write, `PRAGMA`, `ATTACH` and transaction statement. Prepare-time checks,
SQLite's read-only flag and an authorizer apply in addition to this analysis.

A refused original exits 4. A refused candidate fails alone with a
`SQLite admission: …` reason, and the run continues.

Each connection uses defensive mode, untrusted-schema handling, disabled
extension loading, in-memory temporary storage, a fixed 1 MiB page cache,
`mmap_size=0`, fixed `sqlite3_limit` bounds, a hard heap limit and a 500 ms
deadline per statement. A resource or limit failure is never a comparable
outcome: it fails the variant (for the original, the baseline).

## Correctness

Outcomes compare the column count, names and order, and every cell's storage
class and exact value (integers exactly, reals by bits, text and blobs by bytes),
including duplicate rows. The **original** decides the row-order policy in every
worker:

- original without `ORDER BY`: rows compare as a multiset, whatever order a
  candidate produces;
- original with a proven total `ORDER BY`: a candidate must also prove a total
  order, and rows compare in order.

Inputs are the explicit cases plus deterministic generated parameters: edge
values, seeded values, type coverage and additional boundary witnesses (64-bit
integer extremes, extreme and smallest-normal reals, Unicode scalar boundaries,
empty and single-byte blobs). An active workload set uses only its own cases. A
query without parameters runs once per call with no arguments. Every timed call
is also checked against a separate reference worker for the original.

## Timing and verdict

Each worker prepares its statement once, outside timing. A timed call covers
binding, stepping, full row materialization, reset and clearing the bindings,
on a monotonic native clock; each batch runs in its own read transaction that
is rolled back afterwards. Hashing outcomes happens outside the native body
clock but inside the independent parent wall clock, for both variants alike. A
candidate must win on both clocks with the usual calibration, alternation, equal
warmup, confidence intervals, gain floors and post-timing checks. Timing reuse
from the cache is disabled, as for Python.

The verdict is for **this template's data only**: parameter sets vary, table
sizes do not, and the report says so (`verdict_basis: "unscaled"`). Connections
are warm and all workers share one copy, so they share the operating system's
page cache; other host load on that cache is not controlled. Client-side row
materialization is part of the measured time, unlike a server-only statistic.

## Report

`report.sqlite` records the pinned library version and compile options, the
template's SHA-256, the parameter types, the scope notes above and
`snapshot_cleanup`. `report.sqlite.connection` records what every worker
verified: the snapshot hash and size, page size and count, logical size, cache
size, mmap setting, hard heap limit, connection flags and limits, the statement
deadline and the comparison policy. Cache keys include the template contents
through this identity.

## Patches

With `--emit patch` and a `code_file` original, the patch is written only if
the source range and the template are unchanged since the run; otherwise snail
exits 3 and writes no patch.
