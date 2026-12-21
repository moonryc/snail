# Local readiness and usage

`snail doctor [--pg-url URL] [--json]` checks workdir writes, official Node
24+ compatible startup, Seatbelt/Node permissions and network denial, cache and
usage journal permissions. Each check is one text line; `--json` emits an array
of `{check,status,detail}` objects (`ok`, `failed`, or `skipped`). Exit **0** means
all enabled checks passed, **7** means a check failed. It reads no stdin.

Use `--workdir DIR` before `doctor` to check a particular workdir; otherwise
it allocates and removes an empty temporary diagnostic workdir. No submitted
code is run. Official Node metadata and compatibility are checked, not binary
provenance/signatures. Network access is denied by the same execution profile;
the diagnostic attempts only a denied literal-loopback socket, with no DNS or
successful connection. No external network is used unless `--pg-url` is explicit.
PostgreSQL checks also inspect the statistics preload for query-count readiness
([details](query-count.md)); reachable servers missing it return exit 6 with
`-c shared_preload_libraries=pg_stat_statements`. Other failed checks return 7.
PostgreSQL checks are read-only: connect and inspect the current role's CREATEDB
or superuser bit, never create a database. The existing local-only/plaintext
policy applies (`--pg-allow-remote-plaintext` explicitly opts into remote use).
Node is capped at 2 seconds and the entire PostgreSQL subprocess at 3 seconds;
normal local diagnostics finish under 10 seconds, including failed connections.
As elsewhere, a stalled filesystem or unbounded OS scheduling is not a hard
real-time guarantee. No URL or low-level error text is printed by doctor.

## Opt-out local usage journal

Evaluations (including failed manifests), doctor and pg-template and init append one
metadata-only JSON line to `$XDG_STATE_HOME/snail/usage.jsonl` when
`XDG_STATE_HOME` is a nonempty absolute path, otherwise
`~/.local/state/snail/usage.jsonl`. With neither a valid state directory nor
`HOME`, default logging is disabled. Override with
`SNAIL_USAGE_LOG=/absolute/file.jsonl`; disable with **`--no-usage-log`** or
**`SNAIL_USAGE_LOG=off`**. Help/version and argument parsing errors do not count
as runs. This is a local file, not telemetry: nothing is sent anywhere.

Fields: `timestamp` (UTC RFC3339), `tool_version`, `mode` (quick/precise/doctor/
pg-template/init), `language` (ts/js/sql or null), `exit_code`, `win` (boolean),
`candidate_count` (effective proposals), `wall_ms`, `dropped` (lock-contention drops since the last successful record),
and `manifest_hash` (SHA-256
of the canonical parsed manifest, null if unavailable). This is **unsalted
SHA-256**: equal manifests have equal hashes, and someone with journal access
can confirm a guessed manifest by hashing it. It is not anonymization. No code, paths, names,
entry identifiers, URLs, input values, or error text are journaled. Diagnostic
and template runs have null language/hash and zero candidates. On errors before
parsing/validation, unavailable metadata is null/zero. The journal is not a
source-of-truth audit log; logging failure never changes the result or exit code.

This journal, its `.lock` file and one `.1` rotated copy are the **only agreed
exception** to workdir-only writes (besides doctor's own temporary workdir).
Records use one `O_APPEND` write under an OS file lock. Lock contention retries
for up to approximately 50 ms; a still-busy lock silently skips logging and
appends a one-byte drop marker to the existing `.lock` file. The next successful
record includes `dropped` since the preceding successful record, then resets
that pending count. Acknowledged offsets in `.lock` preserve markers that race
with journal I/O; metadata contains only dots and byte offsets, not run data.
Lock metadata reads are bounded to 8 MiB; excessively large/unreadable metadata
skips logging nonfatally. Permission/filesystem errors remain nonfatal. At 5 MiB the old
journal is renamed to `.1`, replacing the previous copy. Rotation is serialized
with appends. Files are created mode 0600; existing public/nonregular files and
final-component symlinks are refused. Use a trusted parent directory, just as
for the workdir. No code or paths enter any journal/lock/rotation file.

Before logging, the journal compares device/inode identities of the active log,
its `.lock`, and `.1` rotation target with all declared `code_file` sources and
any `--manifest FILE` input. An alias (including a hard link) skips all logging
without changing the command exit code, even on validation errors.

## Functions using installed packages

Use the target repo, not snail's checkout: `snail --repo /path/to/target
--workdir /separate/run --mode precise < manifest.json`. Add only the exact
specifiers used by the function, e.g. `"packages": ["lodash", "luxon"]`;
subpaths such as `lodash/fp` need their own entry. Never solve an unavailable
package by having snail install it: provision the target with its normal
trusted tooling first. See [package contracts and limitations](manifest.md#installed-package-allowlist).
Inspect `report.packages` for versions, lockfile identity and the complete
additional filesystem read list before adopting a result. Preserve the target's
own tests and run them on the selected rewrite. Quick results remain exploratory.
Native/install-built packages and ESM-only modules are not supported.

When Node is missing, doctor reports `node not found on PATH (searched: N)` and
marks its dependent sandbox check `skipped: node not found`; normal execution
returns exit 6 with the same lookup detail. Empty PATH entries count as a current
directory search, following PATH semantics.
