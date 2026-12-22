use super::*;
#[test]
fn same_typed_arguments_are_not_interchangeable() {
    let root = tempfile::tempdir().unwrap();
    let mut input = plan(
        json!({"code":"function f(a,b) { return Math.max(a,b); }","entry":"f"}),
        "function f(a,b) { return a; }",
    );
    input["inputs"]["types"] = json!([{"type":"number"},{"type":"number"}]);
    input["inputs"]["cases"] = json!([{"args":[2,7]},{"args":[8,3]}]);
    let report = run(root.path(), &input);
    assert_eq!(report["candidates"][0]["status"], "failed");
}
#[test]
fn returning_a_value_does_not_match_throwing_it() {
    let root = tempfile::tempdir().unwrap();
    let input = plan(
        json!({"code":"function f(x) { if(x<0) throw 'negative'; return x; }","entry":"f"}),
        "function f(x) { if(x<0) return 'negative'; return x; }",
    );
    let report = run(root.path(), &input);
    assert_eq!(report["candidates"][0]["status"], "failed");
}
#[test]
fn null_does_not_stand_in_for_undefined() {
    let root = tempfile::tempdir().unwrap();
    let input = plan(
        json!({"code":"function f(x) { return x<0?undefined:x; }","entry":"f"}),
        "function f(x) { return x<0?null:x; }",
    );
    let report = run(root.path(), &input);
    assert_eq!(report["candidates"][0]["status"], "failed");
}
