use serde_json::{Value, json};

fn manifest() -> Value {
    json!({"version":1,"language":"js","original":{"code":"function f(x) { return x*2; }","entry":"f"},"candidates":[],"inputs":{"cases":[{"args":[2]}],"types":[{"type":"number"}],"generated_sizes":[16,64,256]}})
}

#[test]
fn real_sets_are_additive_and_do_not_change_generated_inputs() {
    let original = manifest();
    let baseline = snail::manifest::parse(original.to_string().as_bytes()).unwrap();
    let mut supplied = original;
    supplied["workload"] = json!([{"name":"observed","cases":[{"args":[37]}]}]);
    let parsed = snail::manifest::parse(supplied.to_string().as_bytes()).unwrap();
    assert_eq!(parsed.generation_seed, baseline.generation_seed);
    assert_ne!(parsed.hash, baseline.hash);
    assert_eq!(parsed.manifest.inputs.cases[0].args, vec![json!(2)]);
    assert_eq!(
        parsed.manifest.inputs.generated_sizes,
        Some(vec![16, 64, 256])
    );
}

#[test]
fn workload_names_cases_and_resource_bounds_are_strict() {
    for workload in [
        json!([{"name":"observed","cases":[]}]),
        json!([{"name":"generated","cases":[{"args":[2]}]}]),
        json!([{"name":"observed","cases":[{"args":[2]}]},{"name":"observed","cases":[{"args":[3]}]}]),
        json!([{"name":"observed","cases":[{"args":vec![0;65]}]}]),
        json!([{"name":"observed","cases":[{"args":[2]}],"replace_generated":true}]),
    ] {
        let mut input = manifest();
        input["workload"] = workload;
        assert!(snail::manifest::parse(input.to_string().as_bytes()).is_err());
    }
}

#[cfg(target_os = "macos")]
mod execution {
    use super::*;
    use std::fs;
    use std::io::Write;
    use std::process::{Command, Stdio};

    fn input(candidate: &str) -> Value {
        json!({"version":1,"language":"js","original":{"code":"function f(xs) { const out=[]; for(const x of xs) if(!out.includes(x)) out.push(x); return out; }","entry":"f"},"candidates":[{"id":"rewrite","source":"agent","code":candidate}],"inputs":{"cases":[{"args":[["a","a","b"]]}],"types":[{"type":"array","items":{"type":"string"}}],"generated_sizes":[128,256,512]},"workload":[{"name":"observed","cases":[{"args":[["observed-only","a","a"]]}]}]})
    }
    fn run(input: Value) -> Value {
        let root = tempfile::tempdir().unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_snail"))
            .env("SNAIL_USAGE_LOG", "off")
            .args([
                "--workdir",
                root.path().to_str().unwrap(),
                "--known-fixes",
                "off",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.to_string().as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&fs::read(root.path().join("report.json")).unwrap()).unwrap()
    }

    #[test]
    fn candidate_wrong_only_on_real_cases_cannot_win() {
        let report = run(input(
            "function f(xs) { return xs.includes('observed-only') ? [] : [...new Set(xs)]; }",
        ));
        assert_eq!(report["decision"]["winner"], "original");
        assert_eq!(report["input_sets"][0]["kind"], "generated");
        assert_eq!(report["input_sets"][1]["name"], "observed");
        assert_eq!(report["input_sets"][1]["candidates"][0]["status"], "failed");
        assert_eq!(report["candidates"][0]["workload_qualified"], false);
    }

    #[test]
    fn real_cases_never_replace_the_generated_correctness_gate() {
        let report = run(input(
            "function f(xs) { return xs.includes('observed-only') ? [...new Set(xs)] : []; }",
        ));
        assert_eq!(report["decision"]["winner"], "original");
        assert_eq!(report["input_sets"][0]["candidates"][0]["status"], "failed");
        assert!(
            report["input_sets"][1]["candidates"][0]["measurements"]["edge_cases_failed"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_shared_qualifier_can_win_without_winning_every_set_locally() {
        let mut input = input(
            "function f(xs) { if(xs[0]==='observed-only') { let out=[]; for(let pass=0;pass<8;pass++){out=[];for(const x of xs)if(!out.includes(x))out.push(x);}return out;} return [...new Set(xs)]; }",
        );
        input["candidates"][0]["id"] = json!("local-fast");
        input["candidates"].as_array_mut().unwrap().push(json!({"id":"shared-fast","source":"agent","code":"function f(xs) { return [...new Set([...new Set(xs)])]; }"}));
        let values: Vec<_> = (0..256).map(|i| format!("value-{i}")).collect();
        let mut observed = values.clone();
        observed.insert(0, "observed-only".into());
        input["workload"] = json!([
            {"name":"observed","cases":[{"args":[observed]}]},
            {"name":"bulk","cases":[{"args":[values.clone()]},{"args":[values]}]}
        ]);
        let report = run(input);
        assert_eq!(report["input_sets"].as_array().unwrap().len(), 3);
        assert_eq!(report["input_sets"][0]["decision"]["winner"], "local-fast");
        assert_eq!(report["input_sets"][1]["decision"]["winner"], "shared-fast");
        assert_eq!(
            report["decision"]["winner"], "shared-fast",
            "{}",
            report["decision"]
        );
        assert_eq!(report["candidates"][1]["workload_qualified"], true);
        for set in report["input_sets"].as_array().unwrap() {
            assert_eq!(set["original_measurements"]["from_cache"], false);
            assert!(
                set["original_measurements"]["post_timing_checks_passed"]
                    .as_bool()
                    .unwrap()
            );
        }
        for set in &report["input_sets"].as_array().unwrap()[1..] {
            let calls = set["original_measurements"]["timed_calls_checked"]
                .as_u64()
                .unwrap();
            assert!(calls > 0);
            assert_eq!(calls % set["case_count"].as_u64().unwrap(), 0);
        }
    }
}

#[test]
fn sql_real_cases_have_their_own_fixed_measurement_point() {
    use postgres::{Client, NoTls};
    use std::fs;
    use std::io::Write;
    use std::process::{Command, Stdio};
    use std::str::FromStr;
    let Ok(url) = std::env::var("SNAIL_TEST_PG_URL") else {
        eprintln!("SKIP: SNAIL_TEST_PG_URL missing (SQL workload contract)");
        assert!(
            std::env::var_os("SNAIL_CI").is_none(),
            "SNAIL_TEST_PG_URL is required"
        );
        return;
    };
    let mut admin = Client::connect(&url, NoTls).unwrap();
    let name = format!("snail_workload_{}", std::process::id());
    admin
        .batch_execute(&format!("CREATE DATABASE {name}"))
        .unwrap();
    struct Owned {
        url: String,
        name: String,
    }
    impl Drop for Owned {
        fn drop(&mut self) {
            if let Ok(mut c) = Client::connect(&self.url, NoTls) {
                let _ = c.batch_execute(&format!("DROP DATABASE {} WITH (FORCE)", self.name));
            }
        }
    }
    let _owned = Owned {
        url: url.clone(),
        name: name.clone(),
    };
    let mut config = postgres::Config::from_str(&url).unwrap();
    config.dbname(&name);
    let mut source = config.connect(NoTls).unwrap();
    source.batch_execute("CREATE TABLE rows(n integer NOT NULL); INSERT INTO rows SELECT generate_series(1,256); CREATE INDEX ON rows(n);").unwrap();
    let original = "SELECT n FROM rows WHERE n <= $1 ORDER BY n";
    let wrong = "SELECT n FROM rows WHERE n <= $1 AND $1 <> 37 ORDER BY n";
    assert_eq!(source.query(original, &[&37_i32]).unwrap().len(), 37);
    assert!(source.query(wrong, &[&37_i32]).unwrap().is_empty());
    drop(source);
    let root = tempfile::tempdir().unwrap();
    let setup = root.path().join("setup");
    let adopted = Command::new(env!("CARGO_BIN_EXE_snail"))
        .env("SNAIL_USAGE_LOG", "off")
        .args([
            "--workdir",
            setup.to_str().unwrap(),
            "--pg-url",
            &url,
            "pg-template",
            "--adopt",
            &name,
        ])
        .output()
        .unwrap();
    assert!(
        adopted.status.success(),
        "{}",
        String::from_utf8_lossy(&adopted.stderr)
    );
    let input = json!({"version":1,"language":"sql","original":{"code":original},"candidates":[{"id":"wrong","source":"agent","code":wrong}],"inputs":{"cases":[]},"postgres":{"template":name,"parameters":[{"type":"int"}],"scales":[{"size":16,"args":[8],"jitter":[1]},{"size":64,"args":[32],"jitter":[1]},{"size":256,"args":[128],"jitter":[1]}]},"workload":[{"name":"observed","cases":[{"args":[37]},{"args":[41]}]}]});
    let mut child = Command::new(env!("CARGO_BIN_EXE_snail"))
        .env("SNAIL_USAGE_LOG", "off")
        .args([
            "--workdir",
            root.path().to_str().unwrap(),
            "--pg-url",
            &url,
            "--mode",
            "quick",
            "--known-fixes",
            "off",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value =
        serde_json::from_slice(&fs::read(root.path().join("report.json")).unwrap()).unwrap();
    assert_eq!(report["decision"]["winner"], "original");
    assert_eq!(
        report["input_sets"][0]["candidates"][0]["measurements"]["edge_cases_failed"],
        json!([])
    );
    assert_eq!(report["input_sets"][1]["candidates"][0]["status"], "failed");
    assert_eq!(
        report["input_sets"][1]["original_measurements"]["timings_per_size"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}
