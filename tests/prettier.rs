#![cfg(target_os = "macos")]
//! Self-written trusted-tool stand-ins, no installs/network dependencies.
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
const ORIGINAL: &str = "function f(n){let sum=0;for(let repeat=0;repeat<20;repeat++){sum=0;for(let i=0;i<4;i++)sum+=Math.sqrt(Math.abs(n)+i);}return sum+n+1;}";
const CANDIDATE: &str =
    "function f(n){let sum=0;for(let i=0;i<4;i++)sum+=Math.sqrt(Math.abs(n)+i);return sum+n+1;}";
const FORMATTED: &str = "function f(n) {\n  let sum = 0;\n  for (let i = 0; i < 4; i++) sum += Math.sqrt(Math.abs(n) + i);\n  return sum + n + 1;\n}\n";
fn repo(root: &Path, formatter: Option<&str>) -> std::path::PathBuf {
    let repo = root.join("repo");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(repo.join("src/f.js"), ORIGINAL).unwrap();
    fs::write(repo.join("package.json"), "{}").unwrap();
    fs::write(
        repo.join(".prettierrc.json"),
        r#"{"marker":"config-from-copy"}"#,
    )
    .unwrap();
    if let Some(script) = formatter {
        let package = repo.join("node_modules/prettier");
        fs::create_dir_all(&package).unwrap();
        fs::write(
            package.join("package.json"),
            r#"{"name":"prettier","version":"0.0.0-fixture","bin":{"prettier":"cli.cjs"}}"#,
        )
        .unwrap();
        fs::write(package.join("formatter-fixture.cjs"), script).unwrap();
        fs::write(package.join("cli.cjs"), r#"
const fs=require('node:fs'),path=require('node:path');
if(process.argv.includes('--file-info')){
 const rel=path.relative(process.cwd(),process.argv.at(-1));
 const ignored=fs.existsSync('.prettierignore')&&fs.readFileSync('.prettierignore','utf8').split(/\r?\n/).includes(rel);
 console.log(JSON.stringify({ignored}));process.exit(0);
}
if(process.argv.includes('--stdin-filepath')&&!process.argv.includes('--check')){
 const file=path.join(process.env.TMPDIR,'formatter-fixture-input.js');
 fs.writeFileSync(file,fs.readFileSync(0,'utf8'));
 process.argv=[process.argv[0],process.argv[1],'--write',file];
 process.on('beforeExit',()=>process.stdout.write(fs.readFileSync(file,'utf8')));
}
require('./formatter-fixture.cjs');
"#).unwrap();
    }
    repo
}
fn run(root: &Path, repo: &Path, candidate: &str) -> (Value, String) {
    let _lock = SERIAL.lock().unwrap();
    let input = json!({"version":1,"language":"js","repo":repo,"original":{"code":ORIGINAL,"entry":"f"},"candidates":[{"id":"rewrite","code":candidate,"source":"agent"}],"inputs":{"cases":[{"args":[1]}],"types":[{"type":"number"}]}});
    let mut child = Command::new(env!("CARGO_BIN_EXE_snail"))
        .args([
            "--workdir",
            root.join("run").to_str().unwrap(),
            "--mode",
            "precise",
            "--known-fixes",
            "off",
        ])
        .env("SNAIL_USAGE_LOG", "off")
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
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let report = serde_json::from_slice(&fs::read(root.join("run/report.json")).unwrap()).unwrap();
    (report, String::from_utf8(output.stdout).unwrap())
}

#[test]
fn formatter_precedes_correctness_and_timing_and_stdout_is_measured_code() {
    let dir = tempfile::tempdir().unwrap();
    // The fixture only succeeds after a native network denial; formatting is
    // in the trusted-tool profile, never in a candidate worker.
    let script = format!(
        r#"
const fs=require('node:fs'),net=require('node:net');
const file=process.argv.at(-1);
if(process.argv.includes('--write')) {{
  if(JSON.parse(fs.readFileSync('.prettierrc.json','utf8')).marker!=='config-from-copy')process.exit(3);
  if(!fs.readFileSync(file,'utf8').includes('PRE_FORMAT_MARKER'))process.exit(4);
  function done(error){{if(!['EPERM','EACCES','ERR_ACCESS_DENIED'].includes(error.code))process.exit(5);fs.writeFileSync(file,{});}}
  try{{const socket=net.connect({{host:'127.0.0.1',port:9}});socket.on('connect',()=>process.exit(6));socket.on('error',done);}}catch(e){{done(e);}}
}}else if(!process.argv.includes('--check'))process.exit(7);
"#,
        serde_json::to_string(FORMATTED).unwrap()
    );
    let repo = repo(dir.path(), Some(&script));
    let input = "function f(n){return PRE_FORMAT_MARKER;}";
    let (report, output) = run(dir.path(), &repo, input);
    let c = &report["candidates"][0];
    assert_eq!(c["formatting"]["status"], "formatted", "{report:#}");
    assert_eq!(
        c["formatting"]["input_hash"],
        format!("{:x}", Sha256::digest(input.as_bytes()))
    );
    assert_eq!(
        c["formatting"]["output_hash"],
        format!("{:x}", Sha256::digest(FORMATTED.as_bytes()))
    );
    assert!(
        matches!(c["status"].as_str(), Some("passed" | "winner")),
        "{report:#}"
    );
    assert_eq!(c["measurements"]["post_timing_checks_passed"], true);
    assert!(c["measurements"]["timed_calls_checked"].as_u64().unwrap() > 0);
    assert_eq!(report["quick_budget_reached"], false, "{report:#}");
    assert_eq!(
        report["decision"]["winner"], "rewrite",
        "positive winner test must complete: {report:#}"
    );
    assert_eq!(output, FORMATTED);
    for m in [&report["original_measurements"], &c["measurements"]] {
        let samples = m["samples_per_size"].as_array().unwrap();
        assert_eq!(samples.len(), 1, "{report:#}");
        assert!(
            samples.iter().all(|n| n.as_u64().unwrap() >= 3),
            "{report:#}"
        );
    }
    assert_eq!(fs::read_to_string(repo.join("src/f.js")).unwrap(), ORIGINAL);
}

#[test]
fn formatter_failure_or_broken_install_refuses_candidate_before_checks() {
    for broken in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let repo = repo(
            dir.path(),
            Some("process.exit(process.argv.includes('--write')?2:0);"),
        );
        if broken {
            fs::remove_file(repo.join("node_modules/prettier/cli.cjs")).unwrap();
        }
        let (report, output) = run(dir.path(), &repo, CANDIDATE);
        let c = &report["candidates"][0];
        assert_eq!(c["formatting"]["status"], "refused", "{report:#}");
        assert_eq!(c["status"], "failed");
        assert!(
            c["reason"]
                .as_str()
                .unwrap()
                .contains("Prettier formatting")
        );
        assert_eq!(c["measurements"]["timed_calls_checked"], 0);
        assert!(c["measurements"]["edge_cases_passed"].is_null());
        assert_eq!(report["decision"]["winner"], "original");
        assert_eq!(output, format!("{ORIGINAL}\n"));
        assert_eq!(fs::read_to_string(repo.join("src/f.js")).unwrap(), ORIGINAL);
    }
}

#[test]
fn formatted_semantic_changes_still_fail_all_normal_checks() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(
        dir.path(),
        Some(
            "const fs=require('node:fs');if(process.argv.includes('--write'))fs.writeFileSync(process.argv.at(-1),'function f(n) { return n - 1; }\\n');",
        ),
    );
    let (report, output) = run(dir.path(), &repo, CANDIDATE);
    let c = &report["candidates"][0];
    assert_eq!(c["formatting"]["status"], "formatted");
    assert_eq!(c["status"], "failed", "{report:#}");
    assert!(
        !c["measurements"]["edge_cases_failed"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(report["decision"]["winner"], "original");
    assert_eq!(output, format!("{ORIGINAL}\n"));
}

#[test]
fn absent_prettier_leaves_candidate_bytes_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path(), None);
    let code = CANDIDATE;
    let (report, output) = run(dir.path(), &repo, code);
    assert!(report["candidates"][0].get("formatting").is_none());
    assert!(
        matches!(
            report["candidates"][0]["status"].as_str(),
            Some("passed" | "winner")
        ),
        "{report:#}"
    );
    let expected = if report["decision"]["winner"] == "rewrite" {
        code
    } else {
        ORIGINAL
    };
    assert_eq!(output, format!("{expected}\n"));
}

#[test]
fn installed_prettier_interoperability_when_explicitly_supplied() {
    let Ok(package) = std::env::var("SNAIL_TEST_PRETTIER_PACKAGE") else {
        eprintln!("SKIP: optional real formatter smoke needs SNAIL_TEST_PRETTIER_PACKAGE");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path(), None);
    fs::create_dir(repo.join("node_modules")).unwrap();
    std::os::unix::fs::symlink(package, repo.join("node_modules/prettier")).unwrap();
    fs::write(repo.join(".prettierrc.json"), r#"{"semi":false}"#).unwrap();
    let (report, output) = run(dir.path(), &repo, CANDIDATE);
    let expected = "function f(n) {\n  let sum = 0\n  for (let i = 0; i < 4; i++) sum += Math.sqrt(Math.abs(n) + i)\n  return sum + n + 1\n}\n";
    let c = &report["candidates"][0];
    assert_eq!(c["formatting"]["status"], "formatted", "{report:#}");
    assert_eq!(
        c["formatting"]["output_hash"],
        format!("{:x}", Sha256::digest(expected.as_bytes()))
    );
    assert!(
        matches!(c["status"].as_str(), Some("passed" | "winner")),
        "{report:#}"
    );
    assert_eq!(report["quick_budget_reached"], false, "{report:#}");
    assert_eq!(report["decision"]["winner"], "rewrite", "{report:#}");
    assert_eq!(output, expected);
    assert_eq!(report["quick_budget_reached"], false, "{report:#}");
    for m in [
        &report["original_measurements"],
        &report["candidates"][0]["measurements"],
    ] {
        let samples = m["samples_per_size"].as_array().unwrap();
        assert_eq!(samples.len(), 1, "{report:#}");
        assert!(
            samples.iter().all(|n| n.as_u64().unwrap() >= 3),
            "{report:#}"
        );
    }
    assert_eq!(fs::read_to_string(repo.join("src/f.js")).unwrap(), ORIGINAL);
}

fn real_package() -> Option<std::path::PathBuf> {
    let package = std::env::var_os("SNAIL_TEST_PRETTIER_PACKAGE").map(std::path::PathBuf::from);
    if package.is_none() {
        eprintln!("SKIP real Prettier review regression: supply SNAIL_TEST_PRETTIER_PACKAGE");
    }
    package
}
fn install_fixture(repo: &Path, package: &Path) {
    fs::create_dir_all(repo.join("node_modules")).unwrap();
    std::os::unix::fs::symlink(package, repo.join("node_modules/prettier")).unwrap();
}
#[test]
fn reviewer_inherited_config_overrides_and_editorconfig_use_the_real_file_path() {
    let Some(package) = real_package() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("workspace");
    let repo = repo(&parent.join("packages/pkg"), None);
    fs::write(parent.join(".prettierrc.json"),r#"{"semi":true,"overrides":[{"files":"packages/pkg/repo/src/*.js","options":{"semi":false}}]}"#).unwrap();
    fs::write(
        parent.join(".editorconfig"),
        "root=true\n[*]\nindent_style=space\nindent_size=6\n",
    )
    .unwrap();
    // Hoisted installation, matching the reviewer's subpackage regression.
    install_fixture(&parent, &package);
    fs::remove_file(repo.join(".prettierrc.json")).unwrap();
    let (report, output) = run(dir.path(), &repo, CANDIDATE);
    let expected = "function f(n) {\n      let sum = 0\n      for (let i = 0; i < 4; i++) sum += Math.sqrt(Math.abs(n) + i)\n      return sum + n + 1\n}\n";
    assert_eq!(
        report["candidates"][0]["formatting"]["output_hash"],
        format!("{:x}", Sha256::digest(expected.as_bytes())),
        "{report:#}"
    );
    assert_eq!(report["decision"]["winner"], "rewrite", "{report:#}");
    assert_eq!(output, expected);
    assert_eq!(fs::read_to_string(repo.join("src/f.js")).unwrap(), ORIGINAL);
}
#[test]
fn reviewer_ignored_file_is_explicitly_skipped_and_not_a_raw_winner() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(
        dir.path(),
        Some(
            "if(process.argv.includes('--write'))require('node:fs').writeFileSync(process.argv.at(-1),'SHOULD_NOT_FORMAT');",
        ),
    );
    fs::write(repo.join(".prettierignore"), "src/f.js\n").unwrap();
    let (report, output) = run(dir.path(), &repo, CANDIDATE);
    let c = &report["candidates"][0];
    assert_eq!(c["formatting"]["status"], "skipped (ignored)", "{report:#}");
    assert_eq!(c["measurements"]["timed_calls_checked"], 0);
    assert_ne!(report["decision"]["winner"], "rewrite");
    assert_eq!(output, format!("{ORIGINAL}\n"));
}
#[test]
fn reviewer_real_prettier_ignores_and_preserves_distinct_bounded_failure_diagnostics() {
    let Some(package) = real_package() else {
        return;
    };
    let mut reasons = Vec::new();
    for kind in ["ignored", "syntax", "plugin"] {
        let dir = tempfile::tempdir().unwrap();
        let repo = repo(dir.path(), None);
        install_fixture(&repo, &package);
        fs::remove_file(repo.join(".prettierrc.json")).unwrap();
        let input = if kind == "syntax" {
            "function f(n){return ;;;;;; } broken@"
        } else {
            CANDIDATE
        };
        if kind == "ignored" {
            fs::write(repo.join(".prettierignore"), "src/f.js\n").unwrap();
        }
        if kind == "plugin" {
            fs::write(
                repo.join("prettier.config.cjs"),
                "module.exports={parser:'review-parser',plugins:['./plugin.cjs']};",
            )
            .unwrap();
            fs::write(repo.join("plugin.cjs"),r#"module.exports={parsers:{'review-parser':{parse(){throw new Error('PROOF_PLUGIN_THROW /tmp/OUTSIDE_PATH_SENTINEL/secret '+ 'x'.repeat(600))},astFormat:'estree',locStart(){return 0},locEnd(){return 0}}}};"#).unwrap();
        }
        let (report, output) = run(dir.path(), &repo, input);
        let c = &report["candidates"][0];
        assert_ne!(report["decision"]["winner"], "rewrite", "{report:#}");
        assert_eq!(output, format!("{ORIGINAL}\n"));
        assert_eq!(c["measurements"]["timed_calls_checked"], 0);
        if kind == "ignored" {
            assert_eq!(c["formatting"]["status"], "skipped (ignored)");
        } else {
            let reason = c["formatting"]["reason"].as_str().unwrap();
            assert!(reason.contains("exit 2"), "{reason}");
            assert!(reason.chars().count() <= 300, "{reason}");
            assert!(!reason.contains("OUTSIDE_PATH_SENTINEL"), "{reason}");
            if kind == "plugin" {
                assert!(reason.contains("PROOF_PLUGIN_THROW"), "{reason}");
            }
            reasons.push(reason.to_owned());
        }
    }
    assert_ne!(reasons[0], reasons[1]);
}

#[test]
fn unsupported_parent_config_import_fails_closed_with_named_context() {
    let Some(package) = real_package() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("workspace");
    let repo = repo(&parent.join("packages/pkg"), None);
    install_fixture(&parent, &package);
    fs::remove_file(repo.join(".prettierrc.json")).unwrap();
    fs::write(
        parent.join("prettier.config.cjs"),
        "module.exports=require('./external-options.cjs');",
    )
    .unwrap();
    fs::write(
        parent.join("external-options.cjs"),
        "module.exports={semi:false};",
    )
    .unwrap();
    let (report, output) = run(dir.path(), &repo, CANDIDATE);
    let c = &report["candidates"][0];
    assert_eq!(c["formatting"]["status"], "refused", "{report:#}");
    assert!(
        c["formatting"]["reason"]
            .as_str()
            .unwrap()
            .contains("unsupported config inheritance"),
        "{report:#}"
    );
    assert_eq!(c["measurements"]["timed_calls_checked"], 0);
    assert_eq!(report["decision"]["winner"], "original");
    assert_eq!(output, format!("{ORIGINAL}\n"));
}
