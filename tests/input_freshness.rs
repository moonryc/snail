//! Input-contract checks only: inspect the real generator without timing code.
use serde_json::json;
use std::{
    fs,
    io::Write,
    process::{Command, Stdio},
};

#[test]
fn scalar_timed_inputs_are_distinct_within_and_across_batches() {
    let dir = tempfile::tempdir().unwrap();
    // The extra operation exists only in this temporary test copy, never in
    // the shipped worker. It counts inputs before invocation or measurement.
    let harness = include_str!("../src/harness.cjs").replacen(
        "  if(request.op==='diagnose') {",
        r#"  if(request.op==='inputcounts') {
    const all=new Set(),rows=[];
    for(const b of request.batches){const distinct=new Set();let repeats=0;
      for(let call=0;call<b.count;call++){
        const key=stringify(batchArgs(0,b.batch,call));
        distinct.add(key);if(all.has(key))repeats++;all.add(key);
      }
      rows.push({calls:b.count,distinct:distinct.size,repeats});
    }
    result={rows,total:all.size};
  } else if(request.op==='diagnose') {"#,
        1,
    );
    fs::write(dir.path().join("harness.cjs"), harness).unwrap();
    fs::write(dir.path().join("source.js"), "function f(x){return x;}").unwrap();
    let batches: Vec<_> = (0..130)
        .chain(100_130..100_260)
        .map(|batch| json!({"batch":batch,"count":if batch<2||(100_130..100_132).contains(&batch){8}else{512}}))
        .collect();
    let total = 32 + 256 * 512;
    for ty in [
        json!({"type":"number","domain":"integer"}),
        json!({"type":"number","domain":"finite"}),
        json!({"type":"string","scale":false}),
    ] {
        fs::write(dir.path().join("plan.json"),serde_json::to_vec(&json!({"language":"js","entry":"f","inputs":{"seed":42,"types":[ty],"cases":[]},"sizes":[16,64,256],"mocks":[],"imports":{},"patterns":{}})).unwrap()).unwrap();
        let mut child = Command::new("node")
            .arg(dir.path().join("harness.cjs"))
            .arg(dir.path().join("plan.json"))
            .arg(dir.path().join("source.js"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(
            child.stdin.take().unwrap(),
            "{}",
            json!({"op":"inputcounts","batches":batches})
        )
        .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8(out.stdout).unwrap();
        let counted: serde_json::Value =
            serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
        assert_eq!(counted["total"], total, "{ty}: {counted}");
        for row in counted["rows"].as_array().unwrap() {
            assert_eq!(row["calls"], row["distinct"], "{ty}: {row}");
            assert_eq!(row["repeats"], 0, "{ty}: {row}");
        }
    }
}
