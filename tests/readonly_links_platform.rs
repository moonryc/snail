#![cfg(not(target_os = "macos"))]
use serde_json::json;
use std::{fs, process::Command};

#[test]
fn repository_links_refuse_without_the_read_only_platform() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::create_dir(repo.join("node_modules")).unwrap();
    fs::write(repo.join("node_modules/dep.json"), "{}").unwrap();
    fs::write(repo.join("src/f.js"), "function f(x) { return x; }\n").unwrap();
    fs::write(repo.join("test.cjs"), "console.log('ready');\n").unwrap();
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .arg(&repo)
            .status()
            .unwrap()
            .success()
    );
    for (index, manifest) in [
        json!({"version":1,"kind":"query_count","repo":repo,"test_command":["node","test.cjs"],"db_url_env":"DATABASE_URL","code_file":{"path":"src/f.js","start_line":1,"end_line":1},"candidates":[],"postgres":{"template":"snail_tpl_platform"}}),
        json!({"version":1,"language":"js","repo":repo,"original":{"code_file":{"path":"repo/src/f.js","start_line":1,"end_line":1},"entry":"f"},"candidates":[],"inputs":{"cases":[],"types":[{"type":"number"}]}}),
    ].into_iter().enumerate() {
        let input = root.path().join(format!("manifest-{index}.json"));
        fs::write(&input, manifest.to_string()).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_snail")).env("SNAIL_USAGE_LOG", "off")
            .arg("--manifest").arg(input).arg("--workdir").arg(root.path().join(format!("run-{index}"))).output().unwrap();
        assert_eq!(out.status.code(), Some(6), "{}", String::from_utf8_lossy(&out.stderr));
        assert!(String::from_utf8_lossy(&out.stderr).contains("read-only dependency links need macOS"));
        assert!(out.stdout.is_empty());
    }
}
