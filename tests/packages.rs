#![cfg(target_os = "macos")]
//! Package correctness/contract tests only. No installs by the CLI.
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/package-fixture")
}
fn manifest(original: &str, candidate: &str, names: &[&str]) -> Value {
    json!({"version":1,"language":"js","packages":names,
        "original":{"code":original,"entry":"f"},
        "candidates":[{"id":"rewrite","code":candidate,"source":"agent"}],
        "inputs":{"cases":[{"args":[[1,2,3]]},{"args":[[]]}],"types":[{"type":"array","items":{"type":"number","domain":"integer"}}],"generated_sizes":[10,1000,10000],"seed":42}})
}
fn run(root: &Path, repo: &Path, input: &Value, mode: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_snail"))
        .args(["--no-usage-log", "--workdir"])
        .arg(root.join("run"))
        .arg("--repo")
        .arg(repo)
        .args(["--known-fixes", "off", "--mode", mode])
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
    child.wait_with_output().unwrap()
}
fn report(root: &Path, out: &Output) -> Value {
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&fs::read(root.join("run/report.json")).unwrap()).unwrap()
}
fn installed() {
    assert!(
        fixture().join("node_modules/lodash/package.json").is_file(),
        "provision pinned test fixture: npm ci --prefix tests/package-fixture --ignore-scripts --no-audit --no-fund"
    );
}
fn local(root: &Path, name: &str, metadata: Value, source: &str) -> PathBuf {
    let repo = root.join("repo");
    let package = repo.join("node_modules").join(name);
    fs::create_dir_all(&package).unwrap();
    fs::write(repo.join("package.json"), "{}").unwrap();
    fs::write(repo.join("package-lock.json"), "local test lock v1\n").unwrap();
    fs::write(package.join("package.json"), metadata.to_string()).unwrap();
    fs::write(package.join("index.js"), source).unwrap();
    repo
}

#[test]
fn exact_package_manifest_and_static_import_contract() {
    use snail::packages::{prepare_code, validate_names};
    for names in [
        vec!["lodash".into(), "lodash/fp".into()],
        vec!["@scope/pkg/sub".into()],
    ] {
        validate_names(&names, "js").unwrap();
    }
    for bad in [
        "",
        "../lodash",
        "lodash/../luxon",
        "node:fs",
        "/lodash",
        "lodash/",
        "@scope",
        "lodash\\fp",
    ] {
        assert!(validate_names(&[bad.into()], "js").is_err(), "{bad}");
    }
    let names = vec!["lodash".into()];
    for code in [
        "require('luxon')",
        "if(false) require('luxon')",
        "import _ from 'luxon';",
        "require('lodash/fp')",
        "require(name)",
        "import('lodash')",
    ] {
        assert!(prepare_code(code, &names).is_err(), "{code}");
    }
    for code in [
        "// require('luxon')\nfunction f(){return 'import x from luxon'}",
        "const _=require('lodash');function f(x){return _.sum(x)}",
        "import _ from 'lodash';function f(x){return _.sum(x)}",
        "import {sum as total} from 'lodash';function f(x){return total(x)}",
        "import * as _ from 'lodash';function f(x){return _.sum(x)}",
    ] {
        assert!(prepare_code(code, &names).is_ok(), "{code}");
    }
}

#[test]
#[cfg(target_os = "macos")]
fn pinned_lodash_rewrite_wins_wrong_rewrite_fails_and_reports_exact_reads() {
    installed();
    let dir = tempfile::tempdir().unwrap();
    let original = "import _ from 'lodash'; function f(xs){let result;for(let i=0;i<24;i++)result=_.sum(xs);return result;}";
    let candidate = "function f(xs){let total=0;for(const x of xs)total+=x;return total;}";
    let input = manifest(original, candidate, &["lodash"]);
    let out = run(dir.path(), &fixture(), &input, "precise");
    let r = report(dir.path(), &out);
    assert_eq!(
        r["decision"]["winner"], "rewrite",
        "{}",
        r["original_measurements"]["sampling_status"]
    );
    assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), candidate);
    assert_eq!(
        r["candidates"][0]["measurements"]["post_timing_checks_passed"],
        true
    );
    assert_eq!(
        r["candidates"][0]["measurements"]["timings_per_size"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert!(
        r["candidates"][0]["measurements"]["samples_per_size"]
            .as_array()
            .unwrap()
            .iter()
            .all(|n| n.as_u64().unwrap() >= 3)
    );
    let root = fs::canonicalize(fixture().join("node_modules/lodash")).unwrap();
    let lock = fs::canonicalize(fixture().join("package-lock.json")).unwrap();
    let mut reads = vec![
        json!(root.join("lodash.js")),
        json!(root.join("package.json")),
        json!(lock),
    ];
    reads.sort_by_key(|v| v.as_str().unwrap().to_owned());
    assert_eq!(r["packages"]["read_allowlist"], json!(reads));
    assert_eq!(r["packages"]["packages"][0]["version"], "4.17.21");
    use sha2::{Digest, Sha256};
    assert_eq!(
        r["packages"]["lockfile_hash"],
        format!("{:x}", Sha256::digest(fs::read(&lock).unwrap()))
    );
    assert_eq!(
        r["packages"]["packages"][0]["lockfile_hash"],
        r["packages"]["lockfile_hash"]
    );
    let mut wrong = input;
    wrong["candidates"][0]["code"] = json!("function f(xs){return 123;}");
    let out = run(dir.path(), &fixture(), &wrong, "quick");
    let r = report(dir.path(), &out);
    assert_eq!(r["candidates"][0]["status"], "failed");
    assert_eq!(r["decision"]["winner"], "original");
}

#[test]
#[cfg(target_os = "macos")]
fn unlisted_import_missing_package_and_native_addon_are_refused() {
    installed();
    let dir = tempfile::tempdir().unwrap();
    let input = manifest(
        "function f(xs){return xs.length}",
        "import {DateTime} from 'luxon';function f(xs){return xs.length}",
        &["lodash"],
    );
    let out = run(dir.path(), &fixture(), &input, "quick");
    let r = report(dir.path(), &out);
    assert_eq!(r["candidates"][0]["status"], "failed");
    assert!(
        r["candidates"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("package not allowlisted: luxon")
    );
    let input = manifest(
        "const dt=require('luxon');function f(xs){return xs.length}",
        "function f(xs){return xs.length}",
        &["lodash"],
    );
    let out = run(dir.path(), &fixture(), &input, "quick");
    assert_eq!(out.status.code(), Some(4));
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("package not allowlisted: luxon"));
    let input = manifest(
        "function f(xs){return xs.length}",
        "function f(xs){return xs.length}",
        &["snail-missing-package-fixture"],
    );
    let out = run(dir.path(), &fixture(), &input, "quick");
    assert_eq!(out.status.code(), Some(6));
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("package snail-missing-package-fixture not found (looked in:")
    );
    let repo = local(
        dir.path(),
        "fake-native",
        json!({"name":"fake-native","version":"1.0.0","main":"index.js"}),
        "module.exports={};",
    );
    fs::write(
        repo.join("node_modules/fake-native/fake.node"),
        b"test-only fake addon",
    )
    .unwrap();
    let input = manifest(
        "function f(xs){return xs.length}",
        "function f(xs){return xs.length}",
        &["fake-native"],
    );
    let out = run(dir.path(), &repo, &input, "quick");
    assert_eq!(out.status.code(), Some(6));
    assert!(String::from_utf8_lossy(&out.stderr).contains("native addon not supported"));
    fs::remove_file(repo.join("node_modules/fake-native/fake.node")).unwrap();
    fs::write(
        repo.join("node_modules/fake-native/package.json"),
        json!({"name":"fake-native","version":"1.0.0","scripts":{"postinstall":"build-fixture"}})
            .to_string(),
    )
    .unwrap();
    let out = run(dir.path(), &repo, &input, "quick");
    assert_eq!(out.status.code(), Some(6));
    assert!(String::from_utf8_lossy(&out.stderr).contains("native addon not supported"));
}

#[test]
#[cfg(target_os = "macos")]
fn pinned_luxon_keeps_dst_zone_checks_and_typescript_imports() {
    installed();
    let dir = tempfile::tempdir().unwrap();
    let original = "import {DateTime} from 'luxon';function f(text:string){return DateTime.fromISO(text,{zone:'America/New_York'}).toUTC().toISO();}";
    let mut input = manifest(
        original,
        "const {DateTime}=require('luxon');function f(text:string){return DateTime.fromISO(text,{zone:'America/New_York'}).toUTC().toISO();}",
        &["luxon"],
    );
    input["language"] = json!("ts");
    input["inputs"] = json!({"seed":42,"cases":[{"args":["2024-03-10T01:59:59"]},{"args":["2024-03-10T03:00:00"]},{"args":["2024-11-03T01:30:00-04:00"]},{"args":["2024-11-03T01:30:00-05:00"]}],"types":[{"type":"string","scale":false}]});
    let out = run(dir.path(), &fixture(), &input, "precise");
    let r = report(dir.path(), &out);
    assert!(matches!(
        r["candidates"][0]["status"].as_str(),
        Some("passed" | "winner")
    ));
    assert_eq!(
        r["candidates"][0]["measurements"]["post_timing_checks_passed"],
        true
    );
    assert_eq!(
        r["execution"]["timezones"],
        json!(["UTC", "America/New_York"])
    );
    assert_eq!(r["packages"]["packages"][0]["version"], "3.7.2");
}

#[test]
#[cfg(target_os = "macos")]
fn dependency_closure_loaded_once_mocks_work_and_versions_invalidate_cache() {
    let dir = tempfile::tempdir().unwrap();
    let repo = local(
        dir.path(),
        "parent",
        json!({"name":"parent","version":"1.0.0","dependencies":{"dep":"1.0.0"}}),
        "globalThis.fixtureLoads=(globalThis.fixtureLoads||0)+1;module.exports=require('dep');",
    );
    local(
        dir.path(),
        "dep",
        json!({"name":"dep","version":"1.0.0"}),
        "exports.sum=xs=>xs.reduce((a,b)=>a+b,0);",
    );
    let nested = repo.join("node_modules/parent/node_modules");
    fs::create_dir_all(&nested).unwrap();
    fs::rename(repo.join("node_modules/dep"), nested.join("dep")).unwrap();
    fs::create_dir_all(nested.join("unrelated")).unwrap();
    fs::write(
        nested.join("unrelated/package.json"),
        "{\"name\":\"unrelated\",\"version\":\"1.0.0\"}",
    )
    .unwrap();
    let code = "const pkg=require('parent');function f(xs,lookup){if(globalThis.fixtureLoads!==1)throw Error('loaded more than once');return lookup(pkg.sum(xs));}";
    let mut input = manifest(code, code, &["parent"]);
    input["mocks"] = json!([{"name":"lookup","returns":42}]);
    let out = run(dir.path(), &repo, &input, "precise");
    let r = report(dir.path(), &out);
    assert_eq!(
        r["candidates"][0]["measurements"]["post_timing_checks_passed"], true,
        "decision={} original_errors={}",
        r["decision"], r["original_measurements"]["edge_cases_failed"]
    );
    assert_eq!(r["packages"]["packages"].as_array().unwrap().len(), 2);
    assert_eq!(r["packages"]["read_allowlist"].as_array().unwrap().len(), 5);
    let excluded = r["packages"]["excluded_read_dirs"].as_array().unwrap();
    assert!(excluded.is_empty());
    assert!(
        !r["packages"]["read_allowlist"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p.as_str().unwrap().contains("unrelated"))
    );
    let out = run(dir.path(), &repo, &input, "quick");
    let r = report(dir.path(), &out);
    assert_eq!(r["original_measurements"]["from_cache"], true);
    fs::write(
        repo.join("node_modules/parent/package.json"),
        json!({"name":"parent","version":"2.0.0","dependencies":{"dep":"1.0.0"}}).to_string(),
    )
    .unwrap();
    let out = run(dir.path(), &repo, &input, "quick");
    let r = report(dir.path(), &out);
    assert_eq!(r["original_measurements"]["from_cache"], false);
    assert!(
        r["packages"]["packages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["name"] == "parent" && p["version"] == "2.0.0")
    );
    fs::write(repo.join("package-lock.json"), "local test lock v2\n").unwrap();
    let out = run(dir.path(), &repo, &input, "quick");
    let r = report(dir.path(), &out);
    assert_eq!(r["original_measurements"]["from_cache"], false);
}

#[test]
fn exact_lodash_fp_subpath_runs_without_granting_the_bare_name() {
    installed();
    let dir = tempfile::tempdir().unwrap();
    let code = "import {sum} from 'lodash/fp';function f(xs){return sum(xs);}";
    let input = manifest(
        code,
        "function f(xs){let total=0;for(const x of xs)total+=x;return total;}",
        &["lodash/fp"],
    );
    let out = run(dir.path(), &fixture(), &input, "precise");
    let r = report(dir.path(), &out);
    assert_eq!(
        r["candidates"][0]["measurements"]["post_timing_checks_passed"],
        true
    );
    assert_eq!(r["packages"]["packages"][0]["name"], "lodash/fp");
    assert_eq!(r["packages"]["packages"][0]["version"], "4.17.21");
    let input = manifest(
        code,
        "const _=require('lodash');function f(xs){return _.sum(xs);}",
        &["lodash/fp"],
    );
    let out = run(dir.path(), &fixture(), &input, "quick");
    let r = report(dir.path(), &out);
    assert_eq!(r["candidates"][0]["status"], "failed");
    assert!(
        r["candidates"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("package not allowlisted: lodash")
    );
}

#[test]
fn workdir_cannot_overwrite_hoisted_package_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let repo = local(
        dir.path(),
        "hoisted",
        json!({"name":"hoisted","version":"1.0.0"}),
        "module.exports={};",
    );
    let target = repo.join("project");
    fs::create_dir(&target).unwrap();
    fs::write(target.join("package.json"), "{}").unwrap();
    let input = manifest(
        "function f(xs){return xs.length}",
        "function f(xs){return xs.length}",
        &["hoisted"],
    );
    let mut child = Command::new(env!("CARGO_BIN_EXE_snail"))
        .args(["--no-usage-log", "--workdir"])
        .arg(repo.join("node_modules/hoisted"))
        .arg("--repo")
        .arg(target)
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
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("resolved package read allowlist"));
    assert!(!repo.join("node_modules/hoisted/report.json").exists());
}

#[test]
fn target_self_reference_cannot_grant_the_entire_repository() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    fs::create_dir(&repo).unwrap();
    fs::write(
        repo.join("package.json"),
        json!({"name":"target-self","version":"1.0.0","exports":"./index.js"}).to_string(),
    )
    .unwrap();
    fs::write(repo.join("index.js"), "module.exports={};").unwrap();
    let input = manifest(
        "function f(xs){return xs.length}",
        "function f(xs){return xs.length}",
        &["target-self"],
    );
    let out = run(dir.path(), &repo, &input, "quick");
    assert_eq!(out.status.code(), Some(6));
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("resolved package root overlaps target repository: target-self")
    );
}

#[test]
fn luxon_default_zone_matches_native_offsets_across_worker_tz_variants() {
    installed();
    let dir = tempfile::tempdir().unwrap();
    let mut input = manifest(
        "function f(ms){return -new Date(ms).getTimezoneOffset()||0;}",
        "import {DateTime} from 'luxon';function f(ms){return DateTime.fromMillis(ms).offset||0;}",
        &["luxon"],
    );
    input["inputs"] = json!({"seed":42,"cases":[{"args":[1710053999000_i64]},{"args":[1710054000000_i64]},{"args":[1730611800000_i64]},{"args":[1730615400000_i64]}],"types":[{"type":"number","domain":"integer"}]});
    let out = run(dir.path(), &fixture(), &input, "precise");
    let r = report(dir.path(), &out);
    assert!(
        matches!(
            r["candidates"][0]["status"].as_str(),
            Some("passed" | "winner")
        ),
        "{}",
        r["candidates"][0]["reason"]
    );
    assert_eq!(
        r["candidates"][0]["measurements"]["post_timing_checks_passed"],
        true
    );
    assert_eq!(
        r["execution"]["timezones"],
        json!(["UTC", "America/New_York"])
    );
}

#[test]
fn typescript_namespace_validation_precedes_package_scan() {
    let dir = tempfile::tempdir().unwrap();
    let repo = local(
        dir.path(),
        "unused",
        json!({"name":"unused","version":"1.0.0"}),
        "module.exports={};",
    );
    let mut input = manifest(
        "function f(xs:number[]){return xs.length}",
        "namespace Values { export const value = 1; } function f(xs:number[]){return xs.length}",
        &[],
    );
    input["language"] = json!("ts");
    let out = run(dir.path(), &repo, &input, "quick");
    assert_eq!(out.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&out.stderr).contains("erasable syntax only"));
}

#[test]
fn ordinary_module_named_properties_are_not_module_operations() {
    use snail::packages::prepare_code;
    for code in [
        "function f(xs){const o={export:1};return o.export+xs.length;}",
        "function f(xs){const o={require:1};return o.require+xs.length;}",
        "function f(xs){const o={import:1};return o.import+xs.length;}",
        "function f(xs){const o={};o.import=1;return o.import+xs.length;}",
        "function f(xs){const o={require(x){return x.length}};return o.require(xs);}",
    ] {
        assert_eq!(prepare_code(code, &[]).unwrap(), code);
        let dir = tempfile::tempdir().unwrap();
        let repo = local(
            dir.path(),
            "unused",
            json!({"name":"unused","version":"1.0.0"}),
            "module.exports={};",
        );
        let out = run(dir.path(), &repo, &manifest(code, code, &[]), "quick");
        let r = report(dir.path(), &out);
        assert_ne!(r["candidates"][0]["status"], "failed");
    }
    for code in [
        "require('unlisted')",
        "import('unlisted')",
        "import x from 'unlisted';",
        "export const x=1;",
    ] {
        assert!(prepare_code(code, &[]).is_err());
    }
}

#[test]
fn loaded_source_edits_invalidate_cache_without_version_or_lock_changes() {
    let dir = tempfile::tempdir().unwrap();
    let repo = local(
        dir.path(),
        "edited",
        json!({"name":"edited","version":"1.0.0"}),
        "exports.count=xs=>xs.length;",
    );
    let code = "const pkg=require('edited');function f(xs){return pkg.count(xs);}";
    let input = manifest(code, code, &["edited"]);
    let out = run(dir.path(), &repo, &input, "precise");
    let first = report(dir.path(), &out);
    let out = run(dir.path(), &repo, &input, "quick");
    let hit = report(dir.path(), &out);
    assert_eq!(hit["original_measurements"]["from_cache"], true);
    fs::write(
        repo.join("node_modules/edited/index.js"),
        "exports.count=xs=>{ return xs.length; };\n",
    )
    .unwrap();
    let out = run(dir.path(), &repo, &input, "quick");
    let changed = report(dir.path(), &out);
    assert_ne!(
        first["packages"]["module_graph_hash"],
        changed["packages"]["module_graph_hash"]
    );
    assert_eq!(changed["original_measurements"]["from_cache"], false);
    assert_eq!(
        first["packages"]["lockfile_hash"],
        changed["packages"]["lockfile_hash"]
    );
    assert_eq!(
        first["packages"]["packages"][0]["version"],
        changed["packages"]["packages"][0]["version"]
    );
}

#[test]
fn unloaded_or_unresolvable_require_discovery_is_not_a_refusal() {
    let dir = tempfile::tempdir().unwrap();
    let repo = local(
        dir.path(),
        "discovery",
        json!({"name":"discovery","version":"1.0.0"}),
        "// require('./unused.mjs')\nif(false)require('./invalid.js');\ntry {require('./missing-file')}catch{}\nexports.count=xs=>xs.length;",
    );
    fs::write(
        repo.join("node_modules/discovery/unused.mjs"),
        "export const x=1;",
    )
    .unwrap();
    fs::write(
        repo.join("node_modules/discovery/invalid.js"),
        "not valid javascript !!!",
    )
    .unwrap();
    let code = "const pkg=require('discovery');function f(xs){return pkg.count(xs);}";
    let out = run(
        dir.path(),
        &repo,
        &manifest(code, code, &["discovery"]),
        "quick",
    );
    let r = report(dir.path(), &out);
    assert_ne!(r["candidates"][0]["status"], "failed");
}

#[test]
fn package_filename_and_dirname_are_root_relative() {
    let dir = tempfile::tempdir().unwrap();
    let repo = local(
        dir.path(),
        "paths",
        json!({"name":"paths","version":"1.0.0"}),
        "exports.file=__filename;exports.dir=__dirname;",
    );
    let input = manifest(
        "function f(xs){return xs.length+':index.js:.'}",
        "const pkg=require('paths');function f(xs){return xs.length+':'+pkg.file+':'+pkg.dir}",
        &["paths"],
    );
    let out = run(dir.path(), &repo, &input, "quick");
    let r = report(dir.path(), &out);
    assert_ne!(r["candidates"][0]["status"], "failed");
}

#[test]
fn required_builtin_reports_package_and_name() {
    for source in [
        "const fs=require('fs');exports.count=xs=>xs.length;",
        "exports.count=xs=>{require('fs');return xs.length}",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let repo = local(
            dir.path(),
            "needs-fs",
            json!({"name":"needs-fs","version":"1.0.0"}),
            source,
        );
        let code = "const pkg=require('needs-fs');function f(xs){return pkg.count(xs)}";
        let out = run(
            dir.path(),
            &repo,
            &manifest(code, code, &["needs-fs"]),
            "quick",
        );
        assert_eq!(out.status.code(), Some(6));
        assert!(
            String::from_utf8_lossy(&out.stderr)
                .contains("package needs-fs requires built-in fs (not supported)")
        );
    }
}

#[test]
fn package_read_grants_are_loaded_files_not_trees_or_unused_optional_deps() {
    let dir = tempfile::tempdir().unwrap();
    let repo = local(
        dir.path(),
        "narrow",
        json!({"name":"narrow","version":"1.0.0","dependencies":{"used":"1.0.0","unused":"1.0.0"},"optionalDependencies":{"optional-addon":"1.0.0"}}),
        "const dep=require('used');exports.count=dep.count;",
    );
    local(
        dir.path(),
        "used",
        json!({"name":"used","version":"1.0.0"}),
        "exports.count=xs=>xs.length;",
    );
    local(
        dir.path(),
        "unused",
        json!({"name":"unused","version":"1.0.0"}),
        "module.exports={};",
    );
    local(
        dir.path(),
        "optional-addon",
        json!({"name":"optional-addon","version":"1.0.0","scripts":{"postinstall":"not executed"}}),
        "module.exports={};",
    );
    fs::write(
        repo.join("node_modules/optional-addon/fake.node"),
        "fixture only",
    )
    .unwrap();
    fs::write(
        repo.join("node_modules/narrow/unused-secret.txt"),
        "not in the read grants",
    )
    .unwrap();
    let code = "const pkg=require('narrow');function f(xs){return pkg.count(xs)}";
    let out = run(
        dir.path(),
        &repo,
        &manifest(code, code, &["narrow"]),
        "quick",
    );
    let r = report(dir.path(), &out);
    assert_ne!(r["candidates"][0]["status"], "failed");
    let mut expected = vec![
        "node_modules/narrow/index.js",
        "node_modules/narrow/package.json",
        "node_modules/used/index.js",
        "node_modules/used/package.json",
        "package-lock.json",
    ]
    .into_iter()
    .map(|p| fs::canonicalize(repo.join(p)).unwrap())
    .collect::<Vec<_>>();
    expected.sort();
    assert_eq!(r["packages"]["read_allowlist"], json!(expected));
    assert_eq!(r["packages"]["packages"].as_array().unwrap().len(), 2);
    // A lazily requested declared dependency still executes from the sealed,
    // hashed source graph; it does not require a directory read capability.
    fs::write(
        repo.join("node_modules/narrow/index.js"),
        "exports.count=xs=>require('used').count(xs);",
    )
    .unwrap();
    let out = run(
        dir.path(),
        &repo,
        &manifest(code, code, &["narrow"]),
        "quick",
    );
    let r = report(dir.path(), &out);
    assert_ne!(r["candidates"][0]["status"], "failed");
    assert!(
        r["packages"]["read_allowlist"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| !Path::new(p.as_str().unwrap()).is_dir())
    );
}

#[test]
fn actually_loaded_unsupported_lazy_module_is_refused() {
    for request in ["./unused.mjs", "missing-lazy-dependency"] {
        let dir = tempfile::tempdir().unwrap();
        let repo = local(
            dir.path(),
            "lazy-unsupported",
            json!({"name":"lazy-unsupported","version":"1.0.0"}),
            &format!("exports.count=xs=>require({});", json!(request)),
        );
        fs::write(
            repo.join("node_modules/lazy-unsupported/unused.mjs"),
            "export const value=1;",
        )
        .unwrap();
        let code = "const pkg=require('lazy-unsupported');function f(xs){return pkg.count(xs)}";
        let out = run(
            dir.path(),
            &repo,
            &manifest(code, code, &["lazy-unsupported"]),
            "quick",
        );
        assert_eq!(out.status.code(), Some(6));
        let reason = String::from_utf8_lossy(&out.stderr);
        assert!(reason.contains("only CommonJS") || reason.contains("missing-lazy-dependency"));
    }
}
