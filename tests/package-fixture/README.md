# Installed-package contract fixture (test setup only)

Self-written fixture repository, pinned lodash 4.17.21 and luxon 3.7.2. CI provisions
it with `npm ci --prefix tests/package-fixture --ignore-scripts --no-audit --no-fund`.
With a warm npm cache, add `--offline`. The snail CLI never installs packages.

`tests/packages.rs` runs correctness/contract checks serially: a completed precise
lodash rewrite win, wrong rewrite refusal, exact imports/subpaths, missing/native
packages, versions + lockfile/read-list reporting, dependency closure, once-only
module loading, mocks, cache invalidation and luxon DST/timezone equivalence.
No containment probes are added or run by this test target.
