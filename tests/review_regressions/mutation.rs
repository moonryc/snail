use super::*;

#[test]
fn equal_returns_do_not_hide_different_argument_mutation() {
    let root = tempfile::tempdir().unwrap();
    let input: Value = serde_json::from_str(include_str!("mutation.json")).unwrap();
    let report = run(root.path(), &input);
    assert_eq!(report["candidates"][0]["status"], "failed");
    assert!(
        report["candidates"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("mutates its arguments differently")
    );
}

fn arrays(original: &str, candidate: &str) -> Value {
    let mut input = plan(json!({"code":original,"entry":"f"}), candidate);
    input["inputs"]["types"] =
        json!([{"type":"array","items":{"type":"number","domain":"integer"}}]);
    input["inputs"]["cases"] = json!([{"args":[[1,2,3]]}]);
    input
}

#[test]
fn returning_an_argument_is_not_returning_a_copy() {
    let root = tempfile::tempdir().unwrap();
    let report = run(
        root.path(),
        &arrays(
            "function f(xs) { return xs.slice(); }",
            "function f(xs) { return xs; }",
        ),
    );
    assert_eq!(report["candidates"][0]["status"], "failed");
}

#[test]
fn shared_return_references_are_part_of_the_outcome() {
    let root = tempfile::tempdir().unwrap();
    let input = arrays(
        "function f(xs) { const item={value:xs.length}; return [item,item]; }",
        "function f(xs) { return [{value:xs.length},{value:xs.length}]; }",
    );
    let report = run(root.path(), &input);
    assert_eq!(report["candidates"][0]["status"], "failed");
}

#[test]
fn replacing_an_input_node_with_an_equal_copy_is_a_mutation() {
    let root = tempfile::tempdir().unwrap();
    let mut input = plan(
        json!({"code":"function f(x) { return 0; }","entry":"f"}),
        "function f(x) { x.child={...x.child}; return 0; }",
    );
    input["inputs"]["types"] = json!([{"type":"object","fields":{"child":{"type":"object","fields":{"n":{"type":"number","domain":"integer"}}}}}]);
    input["inputs"]["cases"] = json!([{"args":[{"child":{"n":3}}]}]);
    let report = run(root.path(), &input);
    assert_eq!(report["candidates"][0]["status"], "failed");
    assert!(
        report["candidates"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("mutates its arguments differently")
    );
}

#[test]
fn equivalent_argument_mutation_is_allowed() {
    let root = tempfile::tempdir().unwrap();
    let report = run(
        root.path(),
        &arrays(
            "function f(xs) { return xs.reverse(); }",
            "function f(xs) { const out=xs.reverse(); return out; }",
        ),
    );
    assert_eq!(report["candidates"][0]["status"], "passed");
}

#[test]
fn mutation_during_timed_calls_is_checked() {
    let root = tempfile::tempdir().unwrap();
    let report = run(
        root.path(),
        &arrays(
            "function f(xs) { return xs.slice().reverse(); }",
            "let calls=0; function f(xs) { const out=xs.slice().reverse(); if(++calls>200) xs.reverse(); return out; }",
        ),
    );
    assert_eq!(report["candidates"][0]["status"], "failed");
    assert!(
        report["candidates"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("mutates its arguments differently"),
        "{}",
        report["candidates"][0]
    );
    assert!(
        report["candidates"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("timed"),
        "{}",
        report["candidates"][0]
    );
    assert!(
        report["candidates"][0]["measurements"]["edge_cases_passed"]
            .as_u64()
            .unwrap()
            > 0
    );
}

#[test]
fn owned_mock_argument_state_is_compared() {
    let root = tempfile::tempdir().unwrap();
    let mut input = plan(
        json!({"code":"function f(x, load) { return x; }","entry":"f"}),
        "function f(x, load) { load.note=1; return x; }",
    );
    input["mocks"] = json!([{"name":"load","returns":0}]);
    let report = run(root.path(), &input);
    assert_eq!(report["candidates"][0]["status"], "failed");
    assert!(
        report["candidates"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("mutates its arguments differently")
    );
}

fn deferred_failure(input: &Value) {
    let root = tempfile::tempdir().unwrap();
    let report = run(root.path(), input);
    assert_eq!(report["candidates"][0]["status"], "failed");
    assert!(
        report["candidates"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("mutates its arguments differently"),
        "{}",
        report["candidates"][0]
    );
}

#[test]
fn deferred_sync_mutation_is_checked() {
    let mut input: Value = serde_json::from_str(include_str!("late3.json")).unwrap();
    deferred_failure(&input);
    input["candidates"][0]["code"] = json!(
        input["candidates"][0]["code"]
            .as_str()
            .unwrap()
            .replace("i < 3;", "i < 50;")
    );
    deferred_failure(&input);
}

#[test]
fn deferred_async_mutation_is_checked() {
    let input: Value = serde_json::from_str(include_str!("lateasync.json")).unwrap();
    deferred_failure(&input);
}

#[test]
fn deferred_nonmutating_controls_are_allowed() {
    for fixture in [include_str!("late3.json"), include_str!("lateasync.json")] {
        let root = tempfile::tempdir().unwrap();
        let mut input: Value = serde_json::from_str(fixture).unwrap();
        input["candidates"][0]["code"] = json!(
            input["candidates"][0]["code"]
                .as_str()
                .unwrap()
                .replace("xs.reverse()", "xs.length")
        );
        let report = run(root.path(), &input);
        assert_eq!(
            report["candidates"][0]["status"], "passed",
            "{}",
            report["candidates"][0]
        );
        assert_eq!(
            report["candidates"][0]["measurements"]["post_timing_checks_passed"],
            true
        );
    }
}

#[test]
fn host_scheduling_primitives_are_refused() {
    for feature in [
        "Atomics.waitAsync",
        "Atomics.wait",
        "SharedArrayBuffer",
        "FinalizationRegistry",
        "WeakRef",
    ] {
        let root = tempfile::tempdir().unwrap();
        let input = arrays(
            "function f(xs) { return xs.map(x => x * 2); }",
            &format!("function f(xs) {{ void {feature}; return xs.map(x => x * 2); }}"),
        );
        let report = run(root.path(), &input);
        assert_eq!(report["candidates"][0]["status"], "failed");
        let reason = report["candidates"][0]["reason"].as_str().unwrap();
        assert!(
            reason.contains("host scheduling primitive") && reason.contains(feature),
            "{reason}"
        );
    }
    let root = tempfile::tempdir().unwrap();
    let report = run(
        root.path(),
        &arrays(
            "function f(xs) { return xs.map(x => x * 2); }",
            "function f(xs) { const a = new Int32Array(1); Atomics.add(a, 0, 1); return xs.map(x => x * 2); }",
        ),
    );
    assert_eq!(
        report["candidates"][0]["status"], "passed",
        "{}",
        report["candidates"][0]
    );
}

#[test]
fn host_scheduling_mutation_fixtures_are_refused() {
    for fixture in [
        include_str!("atomics.json"),
        include_str!("atomics50.json"),
        include_str!("finreg.json"),
    ] {
        let root = tempfile::tempdir().unwrap();
        let input: Value = serde_json::from_str(fixture).unwrap();
        let report = run(root.path(), &input);
        assert_eq!(report["candidates"][0]["status"], "failed");
        assert!(
            report["candidates"][0]["reason"]
                .as_str()
                .unwrap()
                .contains("host scheduling primitive"),
            "{}",
            report["candidates"][0]
        );
    }
}

#[test]
fn checked_arguments_are_revisited_at_end_of_phase() {
    let original = "function f(xs) { return xs.map(x => x * 2); }";
    for (action, expected) in [
        ("previous.reverse()", "failed"),
        ("previous.slice().reverse()", "passed"),
    ] {
        let root = tempfile::tempdir().unwrap();
        let code = format!(
            "let previous=null; function f(xs) {{ if(previous) {action}; previous=xs; return xs.map(x => x * 2); }}"
        );
        let report = run(root.path(), &arrays(original, &code));
        assert_eq!(
            report["candidates"][0]["status"], expected,
            "{}",
            report["candidates"][0]
        );
        if expected == "failed" {
            assert!(
                report["candidates"][0]["reason"]
                    .as_str()
                    .unwrap()
                    .contains("mutates its arguments differently"),
                "{}",
                report["candidates"][0]
            );
        }
    }
}
