# public-await-all

Self-written public example about independent asynchronous score calculations; no application data or code.

## Run

```sh
cargo build --release --locked --offline
./target/release/snail --workdir ./.snail-work/public-await-all --mode quick \
  < examples/known-fixes/public-await-all/manifest.json
rm -rf ./.snail-work/public-await-all
```

Expected winner: `rewrite`, when measured. The sequential loop waits on every independent score calculation before starting the next; `Promise.all` overlaps their simulated latency while retaining the ordered result array. `looks-equivalent` returns that array rather than the required aggregate and must fail correctness checks.

The `await-loop` known-fix rule is expected to skip: this example returns a scalar reduction and does not match the rule's exact array-producing loop shape. Small synthetic delays and quick-mode timings are illustrative; machine noise may retain the original or pick another correct candidate. A valid candidate passing correctness is the acceptance check, not a timing win.
