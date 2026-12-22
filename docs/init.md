# Manifest scaffolds

```sh
snail init --lang ts > manifest.json
snail init --lang sql > query.json
snail --workdir ./.snail-work/run init --lang ts --out manifest.json
snail init --lang ts --code-file src/math.ts --lines 10-16
```

`init` reads no stdin, runs no submitted code, contacts no network, and installs
nothing. By default it prints one JSON manifest to stdout without needing a
workdir. `--out FILE` requires `--workdir` and writes atomically inside it (relative
paths are relative to workdir, not cwd). It uses the same containment, symlink,
reserved-cache and temporary-file policy as reports. File mode/overwrite behavior
is the existing report behavior. It emits no winning code or performance claim.
The ordinary opt-out metadata usage journal applies (`mode: init`); it does not
store the scaffold, source paths, parameter names or code.

`--lang` is required and accepts `ts` or `sql`. The default TS scaffold is a pure
identity function with one numeric argument, one example and explicit generated
type. The SQL scaffold is `SELECT 1 AS value`, three empty-parameter scales, and
`snail_tpl_example` as a **placeholder** tool-only template name. Supply your
own dedicated template and PostgreSQL URL before evaluating SQL.

`--code-file F --lines a-b` must be supplied together. Lines are 1-based,
inclusive; all [source-range](manifest.md#read-only-source-ranges) read limits
and structural gates apply. Source files are never modified; output may not
overlap them. The scaffold uses an absolute `code_file.path`, so moving/redirecting
the manifest does not silently rebase its source. A scaffold is not a syntax,
correctness or type certificate: normal evaluation still compiles source and
runs every correctness/integrity check.

TS detects simple declaration/binding entry names and primitive `number`,
`string`, `boolean` parameters, including up to four array wrappers, generating
example args and `inputs.types`. Complex signatures, defaults, destructuring,
optional parameters and unknown types leave types/cases for you to fill in.
No application type checker or arbitrary dependency is loaded.

SQL's tokenizer detects real `$1`..`$16` placeholders, not strings/comments.
Simple adjacent casts infer int/integer/int4, bigint/int8, numeric/decimal, text
and timestamptz. Missing/unknown casts and missing parameter positions get **int
placeholders**: review them, do not treat inference as authoritative. Every
parameter gets a basic example and positive jitter in three scales. Complex
array/boolean/custom-type contracts need manual editing of the scaffold.

Before evaluation: review all types, examples, preconditions, mock contracts,
SQL template/parameters/scales, and add candidate code. Empty candidates are
intentional. No candidates are invented or trusted by init.

For TS `code_file` scaffolds, direct runtime package imports are checked from the
source directory and included in `packages`. Missing packages fail with exit 6
and `package X not found (looked in: <directory>)`, without writing a scaffold.
This check resolves metadata only; installed initializers are never executed.
See [relative source context](relative-imports.md).
