# public-n-plus-one-batched-query

Self-written public toy showing repeated local query setup versus one batch over a list of IDs. It uses no real application code or data.

## Run

```sh
cargo build --release --locked --offline
./target/release/snail --workdir ./.snail-work/public-n-plus-one-batched-query --mode quick \
  < examples/known-fixes/public-n-plus-one-batched-query/manifest.json
rm -rf ./.snail-work/public-n-plus-one-batched-query
```

Expected winner: `rewrite`, when measured. The baseline repeats a deliberately nontrivial setup loop for each ID; one call amortizes that overhead. The fixture includes duplicates, so `looks-equivalent` (which deduplicates with a `Set`) is semantically wrong and must be rejected.

No built-in known-fix currently recognizes this helper/query structure; `await-loop` is not applicable. The synthetic setup loop is not a model of database/network latency, and the candidate must still pass all correctness checks. Quick-mode timing can be noisy; passing the rewrite is the important check, not requiring it to win.
