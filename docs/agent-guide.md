# snail v1.3.0
Run `snail` (on PATH via `~/.local/bin/snail`); the repository release binary is `target/release/snail`.
It checks agent-supplied function rewrites and selects faster correct code from a JSON manifest on stdin.
It supports TS/JS snippets and isolated PostgreSQL queries, not React/JSX/TSX.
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
1. `--workdir` is required. For work code, use your work workdir (see rule 1); never put work code anywhere else. For public-repository work, use a repo-local ignored workdir such as `./.snail-work/`.
2. TS/JS needs the official nodejs.org Node 24+; otherwise exit 6. It also needs macOS and sandbox-exec; there is no unsandboxed fallback.
3. SQL: only your own throwaway Postgres container; bind it to `127.0.0.1` and wait for TCP readiness with `pg_isready -h 127.0.0.1`. Never use a shared development database.
4. `--mode quick` (10-second target budget, not a hard deadline) is exploratory; use precise mode for a decision (`--mode precise`, the default).
5. A winner is a suggestion: still run the target repo's own tests and follow its commit rules.
6. Use `code_file` (`{path, start_line, end_line}`) + `snail init --lang ts|sql` instead of pasting code into a manifest.
7. `snail doctor` checks the setup (<1 s; exit 0 = OK, 7 = a check failed).
8. IMPORTANT (since 1.3.0): trust a winner only from precise mode with ≥8 samples; “timing not resolved” means keep the original.
9. Manifest options (see manifest and SQL docs): `unique_by` on arrays; string `samples`/`pattern`; `enum` + virtual `imports`; `max_parameters` (default 16, max 64). SQL supports CTEs, INSERT (marked writing), date/time + JSON functions; `snail pg-template --adopt NAME`.
10. Bugs and features: contact the snail maintainers.
Full docs: [Quick start](../README.md), [manifest](manifest.md), [SQL](sql.md), [known fixes](known-fixes.md), [examples](../examples/README.md).
More: [exit codes](exit-codes.md), [execution and limits](execution.md), [reports](report.md), [cache](cache.md), [adoption](adoption.md).

## When to use
<!-- WHEN-TO-USE: pending the owner's decision; filled in before merge -->
