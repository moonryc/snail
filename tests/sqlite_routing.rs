//! SQLite requests must never silently use a JavaScript execution/source path.
use snail::{
    Mode,
    error::{Error, ExitCode},
    manifest,
    report::Workspace,
};

fn refuses_sqlite<T>(result: Result<T, Error>) {
    let error = match result {
        Err(error) => error,
        Ok(_) => panic!("SQLite request reached a different backend"),
    };
    assert!(matches!(
        error.code,
        ExitCode::Unsupported | ExitCode::InvalidManifest | ExitCode::RuntimeUnavailable
    ));
    assert!(error.message.contains("SQLite"), "{error}");
}

fn missing_sqlite_context() -> manifest::ParsedManifest {
    let mut parsed = manifest::parse(br#"{"version":1,"language":"js","original":{"code":"function f(){return 0}","entry":"f"},"candidates":[{"id":"alternative","code":"function f(){return 0}","source":"agent"}],"inputs":{"cases":[{"args":[]}]}}"#).unwrap();
    parsed.manifest.language = "sqlite".into();
    parsed
}

#[test]
fn sqlite_without_its_context_never_uses_javascript_execution() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = Workspace::create(temp.path()).unwrap();
    let mut parsed = missing_sqlite_context();
    refuses_sqlite(snail::execution::evaluate(
        &mut parsed,
        Mode::Quick,
        &workspace,
    ));
    let mut parsed = missing_sqlite_context();
    let context = snail::cache::Context {
        workspace: &workspace,
        options: Default::default(),
        start: std::time::Instant::now(),
    };
    refuses_sqlite(snail::workload::evaluate_cached(
        &mut parsed,
        Mode::Quick,
        None,
        Default::default(),
        &context,
    ));
}

#[test]
fn sqlite_source_range_never_accepts_a_javascript_declaration() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("query.sql"), "function f(){return 0}\n").unwrap();
    let range = snail::code_file::Range {
        path: "query.sql".into(),
        start_line: 1,
        end_line: 1,
    };
    refuses_sqlite(snail::code_file::read(&range, temp.path(), "sqlite"));
}

#[test]
fn sqlite_source_resolution_never_uses_javascript_context() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("query.sql"), "function f(){return 0}\n").unwrap();
    let mut raw = serde_json::json!({
        "version": 1, "language": "sqlite",
        "original": {"entry": "f", "code_file": {
            "path": "query.sql", "start_line": 1, "end_line": 1
        }}, "candidates": [], "inputs": {"cases": [{"args": []}]}
    });
    refuses_sqlite(snail::code_file::resolve(&mut raw, temp.path()));
}
