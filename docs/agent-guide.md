# snail
Run snail if it is on PATH, or `./target/release/snail` after `cargo build --release --locked --offline`.
It checks agent-supplied function rewrites and selects faster correct code from a JSON manifest on stdin.
It supports TS/JS snippets, pure Python functions with an explicit shared interpreter, isolated PostgreSQL queries, and read-only single-table SQLite queries over a trusted template file (macOS only; see [SQLite](sqlite.md)), not React/JSX/TSX.
Command: `snail --workdir <workdir> --mode quick < manifest.json` (see rule 1 for where `<workdir>` must be).
Stdout is selected code only, or the unchanged original. Retaining the original is not a correctness certificate.
Reports go to `<workdir>/report.json`; `--report nested/result.json` is relative to workdir and must stay inside it.
Installed-package imports require an exact allowlist in the manifest, e.g. `"packages": ["lodash", "lodash/fp"]`; package subpaths are separate and packages must already be installed in the target `--repo`.
Tiny JS manifest:
```json
{"version":1,"language":"js","original":{"code":"function f(x){return x+1;}","entry":"f"},"candidates":[{"id":"rewrite","code":"function f(x){return 1+x;}","source":"agent"}],"inputs":{"cases":[{"args":[1]}],"types":[{"type":"number","domain":"integer"}]}}
```
Exit codes: 0 success (also original retained); 2 usage; 3 manifest; 4 refused/unsafe or unsupported.
Environment/runtime failures use 6; 5 is reserved and is not emitted by normal selection. Internal/I/O failures use 70.
Known-fix proposals are on by default; `--known-fixes off` disables them. They pass the same checks as agent candidates. Known fixes are narrow (exact body match): you must still write your own candidates.
## Rules
1. Evaluation requires `--workdir`. Without a repo, use a caller-controlled, repo-local ignored directory such as `./.snail-work/`. When using `--repo` (or a manifest `repo`), choose a caller-controlled directory outside the repo, not `/tmp`, such as a sibling `../snail-work/`; it must not overlap the repo in either direction, including through symlinks. `doctor` and `init` without `--out` do not require `--workdir`.
2. TS/JS needs the official nodejs.org Node 24+; otherwise exit 6. It also needs macOS and sandbox-exec; there is no unsandboxed fallback.
3. SQL: only your own throwaway Postgres container; bind it to `127.0.0.1` and wait for TCP readiness with `pg_isready -h 127.0.0.1`. Never use a shared development database.
4. `--mode quick` (10-second target budget, not a hard deadline) is exploratory; use precise mode for a decision (`--mode precise`, the default).
5. A winner is a suggestion: still run the target repo's own tests and follow its commit rules.
6. Use `code_file` (`{path, start_line, end_line}`) + `snail init --lang ts|sql` instead of pasting code into a manifest.
7. `snail doctor` checks local readiness (normally a few seconds; exit 0 = OK, 7 = a check failed). See adoption.md for probe limits.
8. Use precise mode for decisions; selection needs ≥8 samples at the largest size, for both the baseline and the candidate. Check `decision.reason` and each `not_selected_reason` (e.g. “too few samples (N<8)”, “interval coverage below required level”, “conservative gain below the floors”); keep the original when no candidate qualifies.
9. Manifest options (see manifest and SQL docs): `unique_by` on arrays; string `samples`/`pattern`; `enum` + virtual `imports`; `max_parameters` (default 16, max 64). SQL supports CTEs, INSERT (marked writing), date/time + JSON functions; `snail pg-template --adopt NAME`.
10. Query-count mode runs the repo's own test outside the sandbox and needs a disposable Postgres server started with pg_stat_statements, where every database belongs to snail; never a shared or dev server (snail refuses one with exit 6). REVOKE CONNECT on the system databases too, because snail refuses a server where the run role can connect elsewhere. See [query-count.md](query-count.md).
11. `decision.reason: "baseline_timeout"`: the original took longer than the per-request timeout (2 s quick / 5 s precise). One request is a whole correctness pass (~100 calls) or timed batch, not one call. Read `decision.guidance` (also on stderr), then shrink the input sizes first or set `"limits":{"request_timeout_ms":N}` (1000..=60000; quick never exceeds its 8 s budget, so use precise for long calls). It applies to the original and all candidates alike.
12. Precise takes at most 128 fresh samples per size. The 128-round worst-case estimate is informational. For worker-backed evaluation, `estimated_runtime_exceeded` stops only if the minimum 8-round plan is projected to exceed 10 minutes. PostgreSQL instead reports the estimate and `limit_ms` for information; its 60-second evaluation budget governs sampling. Try quick mode, fewer candidates, fewer or smaller sizes, or fewer cases. Quick keeps its own budget.
13. TS/JS and Python: add `inputs.must_differ` pairs such as `[[0,1]]` when explicit cases must return different values. An invalid original pair is exit 3; a collapsing candidate fails correctness. Not available for SQL or SQLite.
14. `original_not_repeatable` names the first differing case. Seed random data or pass time as an input; retaining the original is not a pass.
15. Same-source copies cannot win even if a measured difference clears the floors. TS/JS also treats certain inline block comment edits as copies; a function that reads its own source via `Function.prototype.toString` can observe those edits, so this conservative veto may reject a real gain.
16. Bugs and features: contact the snail maintainers.
Full docs: [Quick start](../README.md), [manifest](manifest.md), [SQL](sql.md), [known fixes](known-fixes.md), [examples](../examples/README.md).
More: [exit codes](exit-codes.md), [execution and limits](execution.md), [reports](report.md), [cache](cache.md), [adoption](adoption.md).

## When to use
Run snail on performance-sensitive TS/JS, Python or SQL you write or change: loops over large data, large or frequent queries, and code a review flagged as slow. Also run it when the owner asks for speed. Skip it for other code.

### Python example

Name the interpreter in the manifest (a shared CPython 3.12 build on macOS, or a venv made from it; see Input limits), then check it once with
`snail doctor --interpreter PATH --json`.

```json
{
  "version": 1,
  "language": "python",
  "original": {"code": "def total(xs: 'list[int]'):\n    out = 0\n    for x in xs:\n        out = out + x * x\n    return out\n", "entry": "total"},
  "candidates": [{"id": "gen", "source": "agent", "code": "def total(xs: 'list[int]'):\n    return sum(x * x for x in xs)\n"}],
  "inputs": {"cases": [{"args": [[1, 2, 3]]}, {"args": [[]]}],
             "types": [{"type": "array", "items": {"type": "number", "domain": "integer"}}],
             "generated_sizes": [10, 100, 1000]},
  "python": {"interpreter": "./.venv/bin/python3"}
}
```

Run it with `snail --workdir DIR < manifest.json`. snail keeps the original when no candidate is clearly faster;
here the generator expression usually is not, so the loop is printed.

## Input limits

Python requires a direct, 64-bit shared release GIL-enabled CPython 3.12
interpreter on macOS. Symlinks and provisioned virtual environments retain their
selected environment; forwarding launchers are refused with a diagnostic asking
for the interpreter executable directly.

Python timings are always freshly sampled. Stored function-body summaries are
not reused as native selection evidence: the existing gain floors must also be
confirmed independently by parent-measured batch walls. Both timing sets are
reported separately. Trusted phase costs use the original's per-size upper
interval bound, not positive-only differences between individual samples. Tiny
body gains can remain below the residual IPC/measurement noise. Inspect
`measurements.native_gain_floor.minimum_confirmable_body_gain_us` for the local
estimate; target gains clearly above it without lowering the 10%/1 µs floors.
This is descriptive, not authorization or a guarantee. Python's quick budget is
8 seconds; mandatory checks can exhaust it before calibration. Use precise mode
for meaningful winner contracts.

The object keys `$serde_json::private::Number` and
`$serde_json::private::RawValue` are reserved JSON representation metadata.
Inputs containing either key are refused with exit4 and an error naming the
key, rather than interpreting a data object as a scalar. This applies to all
languages; the same text inside a string value is allowed.
