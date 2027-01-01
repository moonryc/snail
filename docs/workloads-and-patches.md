# Real input sets and patch output

## Supplemental workloads

Timing manifests can add named real input sets:

```json
"workload": [
  {
    "name": "observed",
    "cases": [
      {"args": [["a", "b", "a"]]},
      {"args": [["c", "c", "d"]]}
    ]
  }
]
```

This **adds** checks and measurements. It never replaces `inputs`, generated
edge cases, seeded inputs, or generated sizes. A candidate must meet the usual
correctness, gain, and confidence requirements on the generated inputs **and
every** real set. Different sets can have different local winners: a candidate
that qualifies on all sets is eligible even when it is not locally fastest.
The eligible candidate with the best generated-input gain wins.

Real arguments are not resized or jittered. Each set is one measurement point;
its reported size is the number of declared cases. Every measured batch covers
all cases an equal number of times, using fresh argument objects. SQL cases are
parameter vectors checked against `postgres.parameters`; the normal generated
SQL scales and jitter still run independently.

The report's `input_sets` contains generated and real results separately,
including measurements, local decisions, and each candidate's `qualified`
flag. Top-level measurements remain the generated measurements;
`workload_qualified` records eligibility across the real sets. Changed dependency
graphs, runtimes, or formatted candidate code cannot produce a combined winner.
Workload runs use fresh measurements rather than cached checks or timings,
including when `--cache-timings` is passed. The normal overall time budget still
applies; incomplete checks or measurements retain the original.

Limits: eight sets; 1–128 cases and at most 1 MiB of case JSON per set; at most
64 arguments per case. Names are unique, 1–64 ASCII letters/digits/`_`/`-`, and
cannot be `generated`. This field is for function and SQL timing manifests;
query-count manifests already define their workload through a repository test.

## Patch output

```sh
snail --manifest manifest.json --workdir .run --emit patch
```

This additionally writes `.run/winner.patch`; stdout remains winning code.
`original.code_file` is required. The unified diff contains the filename,
1-based inclusive range, and SHA-256 of the original range. Only that range is
replaced, retaining its export or class-method context. The source is never
edited. An original winner produces an empty patch, replacing any stale patch.
The patch output cannot overlap an input file or the JSON report.

Immediately before emission, the entire source file is checked against its
initial content hash, including bytes outside the selected range. Changed or
unreadable source is exit **3**, with no winning patch. This is an emission
check, not an apply command; edits after emission require a new run.

For TS/JS, the exact replacement is parsed in the source file before emitting.
The selected range must still contain one complete declaration of the same
kind or one method of a top-level class. Neighboring statements and class
members must stay outside the range. In particular, a semicolonless candidate
that would absorb a following statement is refused (exit **3**); the diagnostic
names the line. A range or replacement cannot include a directive prologue or
hashbang, and a splice with a JavaScript/TypeScript early syntax error (such as
a duplicate declaration) is refused. Snail never adds a semicolon to measured
code. Stdout-only selection is unchanged.

Use `--repo` to obtain project-relative paths; otherwise paths inside the
current directory are relative to it, and outside paths are absolute. For a
project-relative patch, inspect it and apply from that project directory:

```sh
git apply --unidiff-zero .run/winner.patch
```

Patch emission also rechecks the measured module graph, including imported
relative and package source contents. A changed graph uses the same exit 3
`file changed since the run` refusal. For either a source change or a splice
refusal, the report retains measurement evidence
and records `patch_refusal`; selection is reset to the original and no
`winner.patch` is left behind.
