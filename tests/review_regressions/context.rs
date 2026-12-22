use super::*;

fn refused(method: &str, candidate: &str, reason: &str) {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("rows.js");
    std::fs::write(
        &path,
        format!("class Meter {{\nstatic rate=2;\n{method}\n}}\n"),
    )
    .unwrap();
    let mut input = plan(
        json!({"code_file":{"path":path,"start_line":3,"end_line":3},"entry":"total"}),
        candidate,
    );
    input["inputs"]["types"] = json!([{"type":"array","items":{"type":"number"}}]);
    input["inputs"]["cases"] = json!([{"args":[[1,2]]}]);
    let error = match snail::manifest::parse(input.to_string().as_bytes()) {
        Ok(_) => panic!("incomplete receiver/class context was admitted"),
        Err(error) => error,
    };
    assert!(error.to_string().contains(reason), "{error}");
}
#[test]
fn missing_receiver_cannot_make_a_wrong_zero_result_win() {
    refused(
        "total(xs) { let n=0; for(let i=0;i<10000;i++) n+=i; return this.rate*(xs.length+n); }",
        "function total(xs) { return this.rate*0; }",
        "this/super",
    );
}
#[test]
fn interpolation_does_not_hide_a_missing_receiver() {
    refused(
        "total(xs) { return `value${`nested${this.rate*xs.length}`}`; }",
        "function total(xs) { return `value${this.rate*0}`; }",
        "this/super",
    );
}
#[test]
fn enclosing_class_names_are_not_standalone_bindings() {
    refused(
        "static total(xs) { return Meter.rate*xs.length; }",
        "function total(xs) { return Meter.rate*0; }",
        "references its class",
    );
}

#[cfg(target_os = "macos")]
#[test]
fn partially_unresolved_original_context_never_enters_timing() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("rows.js");
    std::fs::write(&path,"const factor=2;\nfunction f(x) { let n=0; for(let i=0;i<10000;i++) n+=i; if(x<0) return factor*x; return x; }\n").unwrap();
    let input = plan(
        json!({"code_file":{"path":path,"start_line":2,"end_line":2},"entry":"f"}),
        "function f(x) { if(x<0) return factor*0; return x; }",
    );
    let report = run(root.path(), &input);
    assert_eq!(
        report["decision"]["reason"],
        "original has an unresolved name: the measured context is incomplete"
    );
    assert_eq!(
        report["candidates"][0]["measurements"]["timed_calls_checked"],
        0
    );
}
