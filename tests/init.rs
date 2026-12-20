use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};

fn run(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_snail"))
        .current_dir(root)
        .env("SNAIL_USAGE_LOG", "off")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}
#[test]
fn stdout_scaffolds_are_strict_manifests_without_a_workdir() {
    let dir = tempfile::tempdir().unwrap();
    for lang in ["ts", "sql"] {
        let out = run(dir.path(), &["init", "--lang", lang]);
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        let parsed = snail::manifest::parse(&out.stdout).unwrap();
        assert_eq!(parsed.manifest.language, lang);
        assert!(parsed.manifest.candidates.is_empty());
    }
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
}
#[test]
fn output_is_atomic_contained_and_rejects_source_overlap() {
    let dir = tempfile::tempdir().unwrap();
    let out = run(
        dir.path(),
        &[
            "--workdir",
            "work",
            "init",
            "--lang",
            "ts",
            "--out",
            "nested/manifest.json",
        ],
    );
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(out.stdout.is_empty());
    snail::manifest::parse(&fs::read(dir.path().join("work/nested/manifest.json")).unwrap())
        .unwrap();
    let out = run(
        dir.path(),
        &[
            "--workdir",
            "work",
            "init",
            "--lang",
            "sql",
            "--out",
            "../outside.json",
        ],
    );
    assert_eq!(out.status.code(), Some(2));
    assert!(!dir.path().join("outside.json").exists());
    fs::write(
        dir.path().join("work/source.ts"),
        "function f(x: number){return x}",
    )
    .unwrap();
    let out = run(
        dir.path(),
        &[
            "--workdir",
            "work",
            "init",
            "--lang",
            "ts",
            "--code-file",
            "work/source.ts",
            "--lines",
            "1-1",
            "--out",
            "source.ts",
        ],
    );
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert_eq!(
        fs::read_to_string(dir.path().join("work/source.ts")).unwrap(),
        "function f(x: number){return x}"
    );
    assert_eq!(
        run(dir.path(), &["init", "--lang", "ts", "--out", "file.json"])
            .status
            .code(),
        Some(2)
    );
}
#[test]
#[cfg(unix)]
fn init_output_cannot_follow_a_symlink_outside_workdir() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("work")).unwrap();
    fs::create_dir(dir.path().join("outside")).unwrap();
    std::os::unix::fs::symlink(dir.path().join("outside"), dir.path().join("work/link")).unwrap();
    let out = run(
        dir.path(),
        &[
            "--workdir",
            "work",
            "init",
            "--lang",
            "ts",
            "--out",
            "link/scaffold.json",
        ],
    );
    assert_eq!(out.status.code(), Some(2));
    assert!(!dir.path().join("outside/scaffold.json").exists());
}
#[test]
fn source_scaffolds_detect_simple_ts_and_sql_parameters() {
    let dir = tempfile::tempdir().unwrap();
    let text = "// unchanged\nfunction sum(xs: number[], label: string, ok: boolean) { return xs.length; }\n";
    fs::write(dir.path().join("source.ts"), text).unwrap();
    let out = run(
        dir.path(),
        &[
            "init",
            "--lang",
            "ts",
            "--code-file",
            "source.ts",
            "--lines",
            "2-2",
        ],
    );
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["original"]["entry"], "sum");
    assert!(Path::new(v["original"]["code_file"]["path"].as_str().unwrap()).is_absolute());
    assert_eq!(
        v["inputs"]["types"],
        json!([{"type":"array","items":{"type":"number"}},{"type":"string"},{"type":"boolean"}])
    );
    snail::manifest::parse(&out.stdout).unwrap();
    assert_eq!(
        fs::read_to_string(dir.path().join("source.ts")).unwrap(),
        text
    );
    fs::write(
        dir.path().join("source.sql"),
        "SELECT $1::bigint, $2::text, '$90' AS literal;",
    )
    .unwrap();
    let out = run(
        dir.path(),
        &[
            "init",
            "--lang",
            "sql",
            "--code-file",
            "source.sql",
            "--lines",
            "1-1",
        ],
    );
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        v["postgres"]["parameters"],
        json!([{"type":"bigint"},{"type":"text"}])
    );
    snail::manifest::parse(&out.stdout).unwrap();
}
#[test]
fn source_flags_and_ranges_are_validated_without_execution() {
    let dir = tempfile::tempdir().unwrap();
    for args in [
        vec!["init", "--lang", "ts", "--code-file", "x.ts"],
        vec!["init", "--lang", "ts", "--lines", "1-2"],
    ] {
        assert_eq!(run(dir.path(), &args).status.code(), Some(2));
    }
    fs::write(dir.path().join("x.ts"), "function f(){").unwrap();
    assert_eq!(
        run(
            dir.path(),
            &[
                "init",
                "--lang",
                "ts",
                "--code-file",
                "x.ts",
                "--lines",
                "1-1"
            ]
        )
        .status
        .code(),
        Some(3)
    );
    fs::write(dir.path().join("x.ts"), "function f(){}").unwrap();
    for lines in ["1", "a-b", "0-1", "2-1", "1-99"] {
        let out = run(
            dir.path(),
            &[
                "init",
                "--lang",
                "ts",
                "--code-file",
                "x.ts",
                "--lines",
                lines,
            ],
        );
        assert!(!out.status.success(), "{lines}");
        assert!(out.stdout.is_empty());
    }
}

#[test]
#[cfg(unix)]
fn reviewer_readonly_regression_with_contended_source_lock() {
    let out = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/proofs/readonly-regression.py"
        ))
        .env("SNAIL_TEST_BINARY", env!("CARGO_BIN_EXE_snail"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
