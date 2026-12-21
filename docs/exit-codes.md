# Stable exit codes

| Code | Meaning |
| ---: | --- |
| 0 | Success, including original retained, empty candidates, no qualifying winner, `--help`, `--version`. |
| 2 | Usage/arguments: missing `--workdir`, invalid flags/mode, workdir exists but is not a directory, report path outside workdir/traversal/non-file, SQL missing --pg-url or a template/scratch maintenance URL. |
| 3 | Invalid JSON/manifest/schema/version/value (including unknown fields or duplicate candidate IDs). |
| 4 | Unsupported language or feature, including React/JSX/TSX UI, non-erasable TS syntax, execution safety limits, disallowed SQL/unsafe template objects, empty referenced SQL tables. |
| 5 | Reserved: no candidate passed checks. **Not emitted** by normal selection: retaining the original is success, even if every candidate fails. Retaining an unverified original is not a correctness certificate. |
| 6 | Runtime unavailable: missing/incompatible Node 24+, missing macOS sandbox-exec, failed sandbox startup probe, PostgreSQL unavailable, unmarked/busy/missing template, adoption ownership/idleness/server mismatch, or failed scratch cleanup. Never runs TS/JS unsandboxed. |
| 130 / 143 | SQL SIGINT / SIGTERM: rollback/close/drop owned scratch, then exit without winner code. Cleanup failure takes precedence as exit 6. |
| 7 | `doctor`: at least one enabled readiness check failed (structured results still printed). |
| 70 | Internal/environment I/O error, including inability to read stdin, create/write/rename a report, or write stdout. |

Failures produce one short human line on stderr, prefixed `snail:` (capped at
240 diagnostic characters), and no intentional stdout content. No JSON error
mode is provided. Argument validation happens first; manifest validation then
runs before report creation. A missing workdir is an argument error even with
empty stdin. Usage errors do not print a multi-line usage banner; use `--help`.

SQL candidate runtime/mismatch/timeout failures normally retain the original
with exit 0 and an explicit report reason. A failed baseline is not certified.
Schema/SQL-policy/setup/cleanup failures produce no winner.

A workdir may already have been created when manifest validation fails. No
report is written for such failures; an existing report is left unchanged.
Report writes complete before code is emitted; write failure does not announce
a winner on stdout. An OS error mid-stdout-write can of course leave partial
code with exit 70. Neither report replacement nor stdout writes form a combined
transaction.

Successful TS/JS evaluations print one stderr summary with verdict basis and
scaled path (plus `memo-sensitive` when applicable); stdout still contains only
the selected code. SQL does not print the TS/JS scaling summary; optional `--pg-progress` adds a scratch lifecycle event on stderr (also on interrupted/error runs).

Query-count manifests have additional [exit-4 safety refusals](query-count.md):
missing `db_url_env`, URL/non-clone endpoint arguments, copy failure, detected
source changes, unavailable clone dbid or scoped statistics. Missing
`pg_stat_statements` preload is **exit 6**, including `doctor --pg-url`; the
diagnostic includes `-c shared_preload_libraries=pg_stat_statements`. Ordinary
doctor check failures remain exit 7. Failed/nondeterministic variants are reported
and cannot win; original retention is exit 0.
