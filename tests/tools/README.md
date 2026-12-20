# Real formatting fixture

CI explicitly provisions pinned Prettier 3.9.10 with:

```sh
npm ci --prefix tests/tools --ignore-scripts --no-audit --no-fund
SNAIL_TEST_PRETTIER_PACKAGE="$PWD/tests/tools/node_modules/prettier" python3 scripts/test.py
```

With a warm npm cache, provisioning also works with `--offline`. This is test
setup only: snail never installs a formatter. Every formatter invocation still
runs without network access, with writes limited to the workdir copy. Timing
regressions run serially in precise mode and require an actual complete winner.
