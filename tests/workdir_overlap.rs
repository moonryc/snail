use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

fn run(root: &Path, workdir: &str, repo: Option<&str>) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_snail"));
    command
        .current_dir(root)
        .env("SNAIL_USAGE_LOG", "off")
        .args(["--workdir", workdir, "--mode", "quick"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(repo) = repo {
        command.args(["--repo", repo]);
    }
    let mut child = command.spawn().unwrap();
    child.stdin.take().unwrap().write_all(br#"{"version":1,"language":"js","original":{"code":"function f(x){return x+1;}","entry":"f"},"candidates":[],"inputs":{"cases":[{"args":[1]}],"types":[{"type":"number","domain":"integer"}]}}"#).unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn workdir_placement_depends_on_repo_option() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    fs::create_dir(&repo).unwrap();

    let no_repo = run(&repo, ".snail-work", None);
    assert!(repo.join(".snail-work").is_dir(), "{no_repo:?}");
    assert_ne!(no_repo.status.code(), Some(2), "{no_repo:?}");

    let sibling = run(&repo, "../snail-work", Some("."));
    assert!(root.path().join("snail-work").is_dir(), "{sibling:?}");
    assert_ne!(sibling.status.code(), Some(2), "{sibling:?}");

    let refused = run(&repo, "nested-work", Some("."));
    assert_eq!(refused.status.code(), Some(2), "{refused:?}");
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains("caller-controlled directory outside the repo, not /tmp"),
        "{stderr}"
    );
    assert!(!repo.join("nested-work").exists());
}
