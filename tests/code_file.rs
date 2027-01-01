use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs;
use std::process::{Command, Stdio};

fn manifest(path: &str, start: usize, end: usize) -> Value {
    json!({"version":1,"language":"ts","original":{"code_file":{"path":path,"start_line":start,"end_line":end},"entry":"f"},"candidates":[],"inputs":{"cases":[{"args":[2]}],"types":[{"type":"number"}]}})
}

#[test]
fn ranges_are_read_only_relative_to_manifest_and_report_only_hash_range() {
    if !cfg!(target_os = "macos") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let nested = dir.path().join("manifest-dir");
    fs::create_dir(&nested).unwrap();
    let source =
        "// SOURCE_PATH_SENTINEL\nfunction f(x: number) {\n  return x * 2;\n}\n// outside range\n";
    let file = nested.join("SOURCE_PATH_SENTINEL.ts");
    fs::write(&file, source).unwrap();
    let mut permissions = fs::metadata(&file).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&file, permissions).unwrap();
    let path = nested.join("manifest.json");
    fs::write(&path, manifest("SOURCE_PATH_SENTINEL.ts", 2, 4).to_string()).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_snail"))
        .current_dir(dir.path())
        .env("SNAIL_USAGE_LOG", "off")
        .args([
            "--manifest",
            path.to_str().unwrap(),
            "--workdir",
            "run",
            "--mode",
            "quick",
            "--known-fixes",
            "off",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        "function f(x: number) {\n  return x * 2;\n}\n"
    );
    assert_eq!(fs::read_to_string(&file).unwrap(), source);
    let report: Value =
        serde_json::from_slice(&fs::read(dir.path().join("run/report.json")).unwrap()).unwrap();
    let record = &report["code_files"][0];
    assert_eq!(record.as_object().unwrap().len(), 4);
    assert_eq!(record["start_line"], 2);
    assert_eq!(record["end_line"], 4);
    assert_eq!(
        record["file_hash"],
        format!("{:x}", Sha256::digest(source.as_bytes()))
    );
    assert!(
        !serde_json::to_string(record)
            .unwrap()
            .contains("SOURCE_PATH_SENTINEL")
    );
}

#[test]
fn strict_ranges_paths_hashes_and_candidate_sources() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source.ts");
    fs::write(
        &source,
        "function f(x: number){return x}\nconst f = (x: number) => x;\n",
    )
    .unwrap();
    let mut value = manifest("source.ts", 1, 1);
    value["candidates"] = json!([{"id":"candidate","code_file":{"path":source,"start_line":2,"end_line":2},"source":"agent"}]);
    let parse = |v: &Value| snail::manifest::parse_with_base(v.to_string().as_bytes(), dir.path());
    let parsed = parse(&value).unwrap();
    assert_eq!(parsed.code_files.len(), 2);
    assert!(parsed.manifest.candidates[0].code.contains("=>"));
    let hash = parsed.hash;
    fs::write(
        &source,
        "function f(x: number){return x}\nconst f = (x: number) => x;\n// change outside range\n",
    )
    .unwrap();
    assert_ne!(parse(&value).unwrap().hash, hash);
    for (start, end) in [(0, 1), (2, 1), (1, 99), (1, 2)] {
        assert!(parse(&manifest("source.ts", start, end)).is_err());
    }
    value["original"]["code"] = json!("function f(){}");
    assert!(parse(&value).is_err());
    let mut value = manifest("source.ts", 1, 1);
    value["original"]["code_file"]["unknown"] = json!(true);
    assert!(parse(&value).is_err());
    assert!(parse(&manifest("missing.ts", 1, 1)).is_err());
    assert!(parse(&manifest(".", 1, 1)).is_err());
    fs::write(&source, [0xff, 0xfe]).unwrap();
    assert!(parse(&manifest("source.ts", 1, 1)).is_err());
}

#[test]
fn source_sql_requires_one_real_statement() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source.sql");
    let mut value = json!({"language":"sql","original":{"code_file":{"path":"source.sql","start_line":1,"end_line":1}}});
    for sql in ["SELECT 1; SELECT 2;", "SELECT (", "-- just a comment"] {
        fs::write(&source, sql).unwrap();
        assert!(snail::code_file::resolve(&mut value.clone(), dir.path()).is_err());
    }
    fs::write(&source, "SELECT 1; -- one statement").unwrap();
    let records = snail::code_file::resolve(&mut value, dir.path()).unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(value["original"]["code"], "SELECT 1; -- one statement");
}

#[test]
fn source_sql_trim_uses_the_inline_parser_without_changing_the_source() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = json!({"language":"sql","original":{"code_file":{"path":"source.sql","start_line":1,"end_line":1}}});
    for sql in [
        "SELECT trim(FROM ' x ');\n",
        "SELECT trim(/* default */ LEADING FROM ' x ');\n",
        "SELECT trim(TRAILING 'x' FROM 'ax');\n",
    ] {
        fs::write(dir.path().join("source.sql"), sql).unwrap();
        let mut value = manifest.clone();
        let records = snail::code_file::resolve(&mut value, dir.path()).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(value["original"]["code"], sql);
    }
}

#[test]
fn v8_refuses_bad_syntax_and_asi_neighbor_before_any_evaluation() {
    if !cfg!(target_os = "macos") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    for source in ["function f(x){let = ;}", "const f = x => x\nfunction g(){}"] {
        fs::write(dir.path().join("source.ts"), source).unwrap();
        let mut m = manifest("source.ts", 1, source.lines().count());
        // The declaration is lexically balanced; compilation must still refuse it.
        m["candidates"] = json!([]);
        fs::write(dir.path().join("manifest.json"), m.to_string()).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_snail"))
            .current_dir(dir.path())
            .env("SNAIL_USAGE_LOG", "off")
            .args([
                "--manifest",
                "manifest.json",
                "--workdir",
                "run",
                "--mode",
                "quick",
            ])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(3), "{out:?}");
        assert!(out.stdout.is_empty());
        assert!(!dir.path().join("run/report.json").exists());
    }
}

#[test]
fn read_only_sources_cannot_be_report_or_cache_outputs() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("source.ts"), "function f(x){return x}").unwrap();
    let parsed = snail::manifest::parse_with_base(
        manifest("source.ts", 1, 1).to_string().as_bytes(),
        dir.path(),
    )
    .unwrap();
    let workspace = snail::report::Workspace::create(dir.path()).unwrap();
    assert!(
        workspace
            .protect_code_files(Some(std::path::Path::new("source.ts")), &parsed.code_files)
            .is_err()
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("source.ts")).unwrap(),
        "function f(x){return x}"
    );
}

#[test]
fn whole_file_lexical_context_refuses_nonlive_or_partial_tokens() {
    let dir = tempfile::tempdir().unwrap();
    for (text, start, end, lang) in [
        (
            "// line comment\u{2028}/*\nfunction f(x){return x}\n*/\n",
            2,
            2,
            "js",
        ),
        (
            "/*\nfunction f(x){for(let i=0;i<5000;i++)Math.sqrt(i);return x}\n*/\nfunction f(x){return x+1000}\n",
            2,
            2,
            "js",
        ),
        (
            "const s = `outer ${`nested ${1}`}\nfunction f(x){return x}\n`;\n",
            2,
            2,
            "js",
        ),
        ("const s = '\\\nfunction f(x){return x}\\\n';\n", 2, 2, "js"),
        ("function f(x){return x} /*\nmore\n*/\n", 1, 1, "js"),
        ("const f=x=>`\nhello\n`\n", 1, 2, "js"),
        ("/*\nSELECT 1;\n*/\n", 2, 2, "sql"),
        ("SELECT $tag$\nSELECT 1;\n$tag$;\n", 2, 2, "sql"),
        ("SELECT 'a\nSELECT 1;\nb';\n", 2, 2, "sql"),
        ("SELECT \"a\nSELECT 1;\nb\";\n", 2, 2, "sql"),
    ] {
        fs::write(dir.path().join("source"), text).unwrap();
        let mut m = manifest("source", start, end);
        m["language"] = json!(lang);
        assert!(
            snail::manifest::parse_with_base(m.to_string().as_bytes(), dir.path()).is_err(),
            "accepted nonlive {lang}: {text}"
        );
    }
}
#[test]
fn unrelated_overloads_are_not_one_function() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("source"),
        "function g(x:number):number;\nfunction f(x:number){return x}\n",
    )
    .unwrap();
    assert!(
        snail::manifest::parse_with_base(
            manifest("source", 1, 2).to_string().as_bytes(),
            dir.path()
        )
        .is_err()
    );
    fs::write(
        dir.path().join("source"),
        "function f(x:number):number;\nfunction f(x:number){return x}\n",
    )
    .unwrap();
    assert!(
        snail::manifest::parse_with_base(
            manifest("source", 1, 2).to_string().as_bytes(),
            dir.path()
        )
        .is_ok()
    );
}

#[test]
#[cfg(unix)]
fn usage_targets_cannot_alias_any_source_or_manifest_even_on_validation_error() {
    use std::{
        io::Write,
        os::unix::fs::{MetadataExt, PermissionsExt},
    };
    for target in ["usage.jsonl", "usage.jsonl.lock", "usage.jsonl.1"] {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.ts");
        fs::write(&source, "function f(x: number){return x}\n").unwrap();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o600)).unwrap();
        fs::hard_link(&source, dir.path().join(target)).unwrap();
        let log = dir.path().join("usage.jsonl");
        if target.ends_with(".1") {
            fs::write(&log, vec![b'x'; 5 * 1024 * 1024]).unwrap();
            fs::set_permissions(&log, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let before = fs::read(&source).unwrap();
        let meta = fs::metadata(&source).unwrap();
        let before_log = fs::read(&log).ok();
        let mut m = manifest("source.ts", 1, 1);
        m["invalid_root_field"] = json!(true);
        let mut child = Command::new(env!("CARGO_BIN_EXE_snail"))
            .current_dir(dir.path())
            .env("SNAIL_USAGE_LOG", &log)
            .args(["--workdir", "run"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(m.to_string().as_bytes())
            .unwrap();
        assert_eq!(child.wait_with_output().unwrap().status.code(), Some(3));
        let after = fs::metadata(&source).unwrap();
        assert_eq!(fs::read(&source).unwrap(), before, "{target}");
        assert_eq!(
            (
                after.dev(),
                after.ino(),
                after.modified().unwrap(),
                after.mode()
            ),
            (
                meta.dev(),
                meta.ino(),
                meta.modified().unwrap(),
                meta.mode()
            )
        );
        assert_eq!(
            fs::read(&log).ok(),
            before_log,
            "logging was not skipped for {target}"
        );
        assert!(fs::exists(dir.path().join(target)).unwrap());
    }
    let dir = tempfile::tempdir().unwrap();
    let manifest = dir.path().join("manifest.json");
    fs::write(&manifest, "{}").unwrap();
    fs::set_permissions(&manifest, fs::Permissions::from_mode(0o600)).unwrap();
    fs::hard_link(&manifest, dir.path().join("usage.jsonl")).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_snail"))
        .current_dir(dir.path())
        .env("SNAIL_USAGE_LOG", dir.path().join("usage.jsonl"))
        .args(["--manifest", "manifest.json", "--workdir", "run"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(fs::read_to_string(manifest).unwrap(), "{}");
}

#[test]
fn division_and_regex_tokens_are_accepted_but_boundary_ambiguity_is_not() {
    let dir = tempfile::tempdir().unwrap();
    let text = "const ratio=10 / 2;\nconst re = /[/'\"`*]+/g;\nfunction f(x: number) {\n const re = /a{1,2}[/]/;\n return x / 2 + (re.test('a/') ? 1 : 0);\n}\n";
    fs::write(dir.path().join("source.ts"), text).unwrap();
    assert!(
        snail::manifest::parse_with_base(
            manifest("source.ts", 3, 6).to_string().as_bytes(),
            dir.path()
        )
        .is_ok()
    );
    let ambiguous = "const a = {} / identifier /*\nfunction f(x){return x}\n*/ tail / x;\n";
    fs::write(dir.path().join("source.ts"), ambiguous).unwrap();
    assert!(
        snail::manifest::parse_with_base(
            manifest("source.ts", 2, 2).to_string().as_bytes(),
            dir.path()
        )
        .is_err()
    );
}

#[test]
fn jsx_context_is_refused_before_range_but_top_level_helper_above_is_allowed() {
    let dir = tempfile::tempdir().unwrap();
    for extension in ["tsx", "jsx"] {
        let name = format!("source.{extension}");
        for (text, start, accepted) in [
            (
                "import React from 'react';\nfunction f(x){return x}\nconst C=()=> <div>don't stop</div>;\n",
                2,
                true,
            ),
            (
                "const C=()=> <div>don't stop</div>;\nfunction f(x){return x}\n",
                2,
                false,
            ),
            (
                "const C=()=> <div>\nfunction f(x){return x}\n</div>;\n",
                2,
                false,
            ),
            (
                "function wrapper(){\nfunction f(x){return x}\n}\n",
                2,
                false,
            ),
            (
                "const example='<div/>';\n// <div/>\nfunction f(x){return x}\nconst C=()=> <div/>;\n",
                3,
                true,
            ),
        ] {
            fs::write(dir.path().join(&name), text).unwrap();
            let result = snail::manifest::parse_with_base(
                manifest(&name, start, start).to_string().as_bytes(),
                dir.path(),
            );
            assert_eq!(result.is_ok(), accepted, "{name}: {text}");
            if !accepted && text.contains("const C") {
                assert!(
                    result
                        .err()
                        .unwrap()
                        .message
                        .contains("unsupported source context: JSX before the range")
                );
            }
        }
    }
}

#[test]
fn reviewer_legacy_comments_and_raw_unicode_separators_are_unsupported() {
    let dir = tempfile::tempdir().unwrap();
    let mut unexpected = Vec::new();
    {
        let name = "html_template_dead.source.js";
        fs::write(
            dir.path().join(name),
            include_str!("fixtures/source-context/html_template_dead.source.js"),
        )
        .unwrap();
        let result = snail::manifest::parse_with_base(
            manifest(name, 3, 3).to_string().as_bytes(),
            dir.path(),
        );
        if !result.is_err_and(|e| e.message.contains("unsupported source context")) {
            unexpected.push(name);
        }
    }
    {
        let name = "html_end_template_dead.source.js";
        fs::write(
            dir.path().join(name),
            include_str!("fixtures/source-context/html_end_template_dead.source.js"),
        )
        .unwrap();
        let result = snail::manifest::parse_with_base(
            manifest(name, 3, 3).to_string().as_bytes(),
            dir.path(),
        );
        if !result.is_err_and(|e| e.message.contains("unsupported source context")) {
            unexpected.push(name);
        }
    }
    {
        let name = "u2028_comment_regex_tick_dead.source.js";
        fs::write(
            dir.path().join(name),
            include_str!("fixtures/source-context/u2028_comment_regex_tick_dead.source.js"),
        )
        .unwrap();
        let result = snail::manifest::parse_with_base(
            manifest(name, 3, 3).to_string().as_bytes(),
            dir.path(),
        );
        if !result.is_err_and(|e| e.message.contains("unsupported source context")) {
            unexpected.push(name);
        }
    }
    {
        let name = "u2029_comment_regex_tick_dead.source.js";
        fs::write(
            dir.path().join(name),
            include_str!("fixtures/source-context/u2029_comment_regex_tick_dead.source.js"),
        )
        .unwrap();
        let result = snail::manifest::parse_with_base(
            manifest(name, 3, 3).to_string().as_bytes(),
            dir.path(),
        );
        if !result.is_err_and(|e| e.message.contains("unsupported source context")) {
            unexpected.push(name);
        }
    }
    assert!(
        unexpected.is_empty(),
        "reviewer nonlive ranges must be refused: {unexpected:?}"
    );
}
#[test]
fn angle_assertions_before_helpers_in_ts_mts_cts_are_not_jsx() {
    let dir = tempfile::tempdir().unwrap();
    for ext in ["ts", "mts", "cts"] {
        let name = format!("source.{ext}");
        fs::write(
            dir.path().join(&name),
            "const y = <T>x;\nfunction f(x){return x}\n",
        )
        .unwrap();
        assert!(
            snail::manifest::parse_with_base(
                manifest(&name, 2, 2).to_string().as_bytes(),
                dir.path()
            )
            .is_ok(),
            "{name}"
        );
    }
}

#[test]
fn special_markers_inside_strings_templates_and_html_markers_in_comments_are_allowed() {
    let dir = tempfile::tempdir().unwrap();
    let source = "const s='<!-- -->\u{2028}\u{2029}'; const t=`<!-- -->\u{2028}\u{2029}`; /* <!-- --> */ // <!-- -->\nfunction f(x){return x}\n";
    fs::write(dir.path().join("source.js"), source).unwrap();
    assert!(
        snail::manifest::parse_with_base(
            manifest("source.js", 2, 2).to_string().as_bytes(),
            dir.path()
        )
        .is_ok()
    );
}

#[test]
fn exported_and_single_method_ranges_resolve_to_inner_declarations() {
    let dir = tempfile::tempdir().unwrap();
    for text in [
        "export function f(x: number) { return x * 2; }\n",
        "export const f = (x: number) => x * 2;\n",
        "export default function(x: number) { return x * 2; }\n",
        "export async function f(x: number) { return x * 2; }\n",
    ] {
        fs::write(dir.path().join("source.ts"), text).unwrap();
        let p = snail::manifest::parse_with_base(
            manifest("source.ts", 1, 1).to_string().as_bytes(),
            dir.path(),
        )
        .unwrap();
        assert!(!p.manifest.original.code.contains("export"));
        assert!(p.manifest.original.code.contains("f"));
        assert_eq!(
            p.code_files[0].file_hash,
            format!("{:x}", Sha256::digest(text.as_bytes()))
        );
    }
    for method in [
        "f(x: number) { return x * 2; }",
        "static f(x: number) { return x * 2; }",
        "async f(x: number) { return x * 2; }",
        "static async f(x: number) { return x * 2; }",
        "public f(x: number) { return x * 2; }",
        "protected async f(x: number) { return x * 2; }",
        "private static f(x: number) { return x * 2; }",
        "public override f(x: number) { return x * 2; }",
        "public get f() { return 2; }",
        "protected set f(x: number) { void x; }",
        "get f() { return 2; }",
        "set f(x: number) { void x; }",
    ] {
        let text = format!("export class C {{\n  {method}\n  other() {{ return 1; }}\n}}\n");
        fs::write(dir.path().join("source.ts"), &text).unwrap();
        let p = snail::manifest::parse_with_base(
            manifest("source.ts", 2, 2).to_string().as_bytes(),
            dir.path(),
        )
        .unwrap();
        assert!(
            p.manifest.original.code.contains("function f("),
            "{}",
            p.manifest.original.code
        );
        assert!(!p.manifest.original.code.contains("other"));
        assert_eq!(p.code_files[0].start_line, 2);
    }
    for (text, start, end) in [
        ("class C {\n f() {}\n g() {}\n}\n", 2, 3),
        ("class C {\n readonly f() {}\n}\n", 2, 2),
        ("class C {\n @decorate\n f() {}\n}\n", 2, 2),
        ("const obj = {\n f() {}\n};\n", 2, 2),
        ("function outer() {\n f() {}\n}\n", 2, 2),
    ] {
        fs::write(dir.path().join("source.ts"), text).unwrap();
        assert!(
            snail::manifest::parse_with_base(
                manifest("source.ts", start, end).to_string().as_bytes(),
                dir.path()
            )
            .is_err(),
            "{text}"
        );
    }
}

#[test]
fn async_ranges_accept_nested_templates_and_destructured_defaults() {
    let dir = tempfile::tempdir().unwrap();
    for declaration in [
        r#"export async function f(n: number) {
  return `outer ${`<Widget /> ${`inner ${n}`}`} and \${literal}`;
}
"#,
        r#"export async function f({ a = false, b = String(Math.abs(-1)).concat('s') } = {}) {
  return await Promise.resolve(a ? b : '');
}
"#,
        r#"export async function f(
  { a = false, b = ((x: number) => x)(1) }: { a?: boolean; b?: number } = {},
): Promise<string> {
  return `outer ${a ? `inner ${b}` : 'none'}`;
}
"#,
    ] {
        let text = format!("// outside range\n{declaration}const after = true;\n");
        fs::write(dir.path().join("source.ts"), text).unwrap();
        let m = manifest("source.ts", 2, 1 + declaration.lines().count());
        let parsed = snail::manifest::parse_with_base(m.to_string().as_bytes(), dir.path())
            .unwrap_or_else(|e| panic!("refused {declaration}: {e}"));
        assert_eq!(
            parsed.manifest.original.code,
            declaration.strip_prefix("export ").unwrap()
        );
    }
}

const CLIPPED_ARROW: &str = "const f = (xs: string[], {scale = (() => 2)()} = {}) => xs.filter((x,i) => xs.indexOf(x) === i).length * scale\n  + 1;\n";

#[test]
fn arrow_ranges_cannot_clip_a_continuing_expression() {
    let dir = tempfile::tempdir().unwrap();
    for (head, next) in [
        (CLIPPED_ARROW, ""),
        ("const f = x => x\n", "// comment\n /* comment */ - 1;"),
        ("const f = x => x\n", "* 2;"),
        ("const f = x => x\n", "/ 2;"),
        ("const f = x => x\n", "(1);"),
        ("const f = x => x\n", "[0];"),
        ("const f = x => x\n", ".length;"),
        ("const f = x => x\n", "?.length;"),
        ("const f = x => x\n", "? 1 : 2;"),
        ("const f = x => x\n", "`tagged`;"),
        ("export const f = x => x\n", "/* not a terminator */ + 1;"),
    ] {
        let source = format!("{head}{next}");
        fs::write(dir.path().join("source.ts"), &source).unwrap();
        let m = manifest("source.ts", 1, 1);
        for m in [m.clone(), {
            let mut candidate = m;
            let range = candidate["original"]["code_file"].take();
            candidate["original"] = json!({"code":"function f(x) { return x; }", "entry":"f"});
            candidate["candidates"] =
                json!([{"id":"clipped", "source":"agent", "code_file":range}]);
            candidate
        }] {
            let error = snail::manifest::parse_with_base(m.to_string().as_bytes(), dir.path())
                .err()
                .unwrap_or_else(|| panic!("accepted clipped declaration: {source}"));
            assert_eq!(error.code, snail::error::ExitCode::InvalidManifest);
        }
    }
}

#[test]
fn complete_arrow_ranges_still_accept_trivia_and_automatic_semicolon_insertion() {
    let dir = tempfile::tempdir().unwrap();
    for (name, source, start, end) in [
        ("source.ts", CLIPPED_ARROW, 1, 2),
        (
            "source.ts",
            "// selected comment\nconst f = x => x /* trailer */\n// also selected\nconst after = 1;\n",
            1,
            3,
        ),
        ("source.ts", "const f = x => x;\n[1].forEach(f);\n", 1, 1),
        ("source.ts", "{\n  const f = x => x\n}\n", 2, 2),
        (
            "source.tsx",
            "export const f = x => x\nconst C = () => <p>don't stop</p>;\n",
            1,
            1,
        ),
    ] {
        fs::write(dir.path().join(name), source).unwrap();
        let m = manifest(name, start, end);
        snail::manifest::parse_with_base(m.to_string().as_bytes(), dir.path())
            .unwrap_or_else(|error| panic!("refused complete declaration: {source}\n{error}"));
    }
}

#[test]
fn clipped_arrow_refuses_before_evaluation_or_patch_emission() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("source.ts"), CLIPPED_ARROW).unwrap();
    let mut m = manifest("source.ts", 1, 1);
    m["candidates"] = json!([{"id":"rewrite", "source":"agent", "code":"const f = (xs: string[]) => new Set(xs).size * 2;"}]);
    m["inputs"] = json!({"cases":[{"args":[["a","a","b"]]}], "types":[{"type":"array","items":{"type":"string"}}], "generated_sizes":[128,256,512]});
    fs::write(dir.path().join("manifest.json"), m.to_string()).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_snail"))
        .current_dir(dir.path())
        .env("SNAIL_USAGE_LOG", "off")
        .args([
            "--manifest",
            "manifest.json",
            "--workdir",
            "run",
            "--emit",
            "patch",
            "--mode",
            "quick",
            "--known-fixes",
            "off",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("one complete function binding"),
        "{out:?}"
    );
    assert!(out.stdout.is_empty());
    assert!(!dir.path().join("run/report.json").exists());
    assert!(!dir.path().join("run/winner.patch").exists());
    assert_eq!(
        fs::read_to_string(dir.path().join("source.ts")).unwrap(),
        CLIPPED_ARROW
    );
}

#[test]
fn incomplete_async_ranges_report_the_reason_and_source_line() {
    let dir = tempfile::tempdir().unwrap();
    for (text, end, line, explanation) in [
        (
            "// outside range\nexport async function f() {\n  return `outer ${1}`;\n}\n",
            3,
            2,
            "unclosed '{'",
        ),
        (
            "// outside range\nexport async function f() {\n  return `outer ${\n    `inner\n",
            4,
            4,
            "unclosed template literal",
        ),
        (
            "// outside range\nexport async function f() {\n  return `outer ${\n    1\n",
            4,
            3,
            "unclosed template interpolation",
        ),
        (
            "// outside range\nexport async function f() {\n  return `outer\n  suffix`;\n}\n",
            3,
            3,
            "boundary is inside a template literal",
        ),
        (
            "// outside range\nexport async function f() {\n  return (1;\n}\n",
            4,
            4,
            "unexpected '}' (expected ')')",
        ),
        (
            "// outside range\nexport async function f() {\n  return `outer ${\n    (1}`;\n}\n",
            5,
            4,
            "mismatched delimiter in template interpolation",
        ),
        (
            "// outside range\nexport async function f() {\n  return 'unterminated\n}\n",
            4,
            3,
            "unclosed string literal",
        ),
        (
            "// outside range\nexport async function f() {\n  /* unterminated\n}\n",
            4,
            3,
            "unclosed block comment",
        ),
    ] {
        fs::write(dir.path().join("source.ts"), text).unwrap();
        let m = manifest("source.ts", 2, end);
        let Err(error) = snail::manifest::parse_with_base(m.to_string().as_bytes(), dir.path())
        else {
            panic!("accepted incomplete code: {text}");
        };
        assert_eq!(error.code, snail::error::ExitCode::InvalidManifest);
        assert!(error.message.contains(explanation), "{}", error.message);
        assert!(
            error.message.contains(&format!("line {line}")),
            "{}",
            error.message
        );
    }
}

#[test]
fn contextual_ranges_compile_before_correctness_evaluation() {
    if !cfg!(target_os = "macos") {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let shapes = [
        ("export function f(x: number) { return x * 2; }\n", 1),
        ("export const f = (x: number) => x * 2;\n", 1),
        ("export default function(x: number) { return x * 2; }\n", 1),
        ("export async function f(x: number) { return x * 2; }\n", 1),
        (
            "export async function f(x: number) { return Number(`outer ${`<Widget /> ${x * 2}`}`.split(' ').pop()); }\n",
            1,
        ),
        (
            "export async function f(x: number, { a = false, b = Math.abs(Number('2')) } = {}) { return a ? 0 : x * b; }\n",
            1,
        ),
        ("class C {\n f(x: number) { return x * 2; }\n}\n", 2),
        ("class C {\n static f(x: number) { return x * 2; }\n}\n", 2),
        ("class C {\n async f(x: number) { return x * 2; }\n}\n", 2),
        (
            "class C {\n static async f(x: number) { return x * 2; }\n}\n",
            2,
        ),
        ("class C {\n get f() { return 2; }\n}\n", 2),
        ("class C {\n set f(x: number) { void x; }\n}\n", 2),
    ];
    let mut m = manifest("source-0.ts", 1, 1);
    m["inputs"]["generated_sizes"] = json!([1, 2, 3]);
    let mut candidates = Vec::new();
    for (i, (text, line)) in shapes.iter().enumerate() {
        let path = format!("source-{i}.ts");
        fs::write(root.path().join(&path), text).unwrap();
        if i > 0 {
            candidates.push(json!({"id":format!("shape-{i}"), "source":"agent", "code_file":{"path":path,"start_line":line,"end_line":line}}));
        }
    }
    m["candidates"] = json!(candidates);
    fs::write(root.path().join("manifest.json"), m.to_string()).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_snail"))
        .current_dir(root.path())
        .env("SNAIL_USAGE_LOG", "off")
        .args([
            "--manifest",
            "manifest.json",
            "--workdir",
            "run",
            "--mode",
            "quick",
            "--known-fixes",
            "off",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: Value =
        serde_json::from_slice(&fs::read(root.path().join("run/report.json")).unwrap()).unwrap();
    assert_eq!(report["code_files"].as_array().unwrap().len(), shapes.len());
    for (i, (text, _)) in shapes.iter().enumerate() {
        assert_eq!(
            fs::read_to_string(root.path().join(format!("source-{i}.ts"))).unwrap(),
            *text
        );
    }
}

#[test]
fn code_file_repository_tools_link_dependency_directories() {
    if !cfg!(target_os = "macos") {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    fs::create_dir_all(repo.join("src")).unwrap();
    for directory in ["node_modules", "vendor"] {
        fs::create_dir(repo.join(directory)).unwrap();
        fs::File::create(repo.join(directory).join("large.dat"))
            .unwrap()
            .set_len(513 * 1024 * 1024)
            .unwrap();
    }
    fs::write(
        repo.join("src/f.ts"),
        "export function f(x: number) { return x * 2; }\n",
    )
    .unwrap();
    fs::create_dir_all(repo.join("node_modules/typescript")).unwrap();
    fs::write(
        repo.join("node_modules/typescript/package.json"),
        r#"{"name":"typescript","version":"0.0.0","bin":{"tsc":"cli.cjs"}}"#,
    )
    .unwrap();
    fs::write(
        repo.join("node_modules/typescript/cli.cjs"),
        r#"const fs=require('node:fs'),assert=require('node:assert/strict');
assert(fs.lstatSync('node_modules').isSymbolicLink());
assert(fs.lstatSync('vendor').isSymbolicLink());
assert.equal(JSON.parse(fs.readFileSync('vendor/data.json','utf8')).ready,true);
assert(fs.readFileSync('src/f.ts','utf8').startsWith('export function f'));
"#,
    )
    .unwrap();
    fs::write(repo.join("vendor/data.json"), r#"{"ready":true}"#).unwrap();
    let mut m = manifest("repo/src/f.ts", 1, 1);
    m["candidates"] =
        json!([{"id":"same","source":"agent","code":"function f(x: number) { return x * 2; }"}]);
    m["repo"] = json!(repo);
    m["link_readonly"] = json!(["vendor"]);
    fs::write(root.path().join("manifest.json"), m.to_string()).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_snail"))
        .current_dir(root.path())
        .env("SNAIL_USAGE_LOG", "off")
        .args([
            "--manifest",
            "manifest.json",
            "--workdir",
            "run",
            "--mode",
            "quick",
            "--known-fixes",
            "off",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: Value =
        serde_json::from_slice(&fs::read(root.path().join("run/report.json")).unwrap()).unwrap();
    let checks = report["candidates"][0]["style_checks"].as_array().unwrap();
    assert!(
        checks
            .iter()
            .any(|c| c["tool"] == "tsc" && c["status"] == "passed"),
        "{checks:#?}"
    );
    assert_eq!(
        fs::read_to_string(repo.join("src/f.ts")).unwrap(),
        "export function f(x: number) { return x * 2; }\n"
    );
}

#[test]
fn method_receivers_are_refused_in_sources_and_candidates() {
    let fixture =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/method-context");
    let input = fs::read(fixture.join("this.json")).unwrap();
    let parsed = snail::manifest::parse_with_base(&input, &fixture);
    assert!(
        parsed.is_err(),
        "receiver-dependent methods cannot be measured without an instance"
    );
    assert!(
        parsed
            .err()
            .unwrap()
            .to_string()
            .contains("method uses this/super: not supported yet")
    );
    let root = tempfile::tempdir().unwrap();
    for source in [
        "total(x) { return this.rate * x; }",
        "total(x) { return super.total(x); }",
    ] {
        fs::write(
            root.path().join("svc.js"),
            format!("class Pricing extends Base {{\n {source}\n}}\n"),
        )
        .unwrap();
        let mut m = manifest("svc.js", 2, 2);
        m["original"]["entry"] = json!("total");
        let error = snail::manifest::parse_with_base(m.to_string().as_bytes(), root.path())
            .err()
            .unwrap();
        assert!(
            error
                .to_string()
                .contains("method uses this/super: not supported yet")
        );
    }
    fs::write(
        root.path().join("svc.js"),
        "class C {\n f(x) { /* this; super */ return x + 'this super'.length; }\n}\n",
    )
    .unwrap();
    let mut m = manifest("svc.js", 2, 2);
    assert!(snail::manifest::parse_with_base(m.to_string().as_bytes(), root.path()).is_ok());
    for candidate in [
        "function f(x) { return this.rate * x; }",
        "function f(x) { return super.f(x); }",
    ] {
        m["candidates"] = json!([{"id":"receiver","source":"agent","code":candidate}]);
        let parsed = snail::manifest::parse_with_base(m.to_string().as_bytes(), root.path());
        assert!(parsed.is_err());
        assert!(
            parsed
                .err()
                .unwrap()
                .to_string()
                .contains("method uses this/super: not supported yet")
        );
    }
}

#[test]
fn method_context_references_include_interpolation_code_and_class_names() {
    let fixture =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/method-context");
    for (name, reason) in [
        ("template", "method uses this/super: not supported yet"),
        ("class", "method references its class: not supported yet"),
    ] {
        let input = fs::read(fixture.join(format!("{name}.json"))).unwrap();
        let parsed = snail::manifest::parse_with_base(&input, &fixture);
        assert!(
            parsed.is_err(),
            "{name} context must not be lost by extraction"
        );
        assert!(parsed.err().unwrap().to_string().contains(reason));
    }
    let root = tempfile::tempdir().unwrap();
    for (source, reason) in [
        (
            r#"f(x) { return `outer${`inner${this.x}`}`; }"#,
            "method uses this/super: not supported yet",
        ),
        (
            r#"f(x) { return `${super.f(x)}`; }"#,
            "method uses this/super: not supported yet",
        ),
        (
            r#"static f(x) { return `outer${`inner${Pricing.rate}`}`; }"#,
            "method references its class: not supported yet",
        ),
        (
            r#"static f(x) { return Pr\u0069cing.rate; }"#,
            "method references its class: not supported yet",
        ),
        (
            "static f(x) { return \u{00a0}Pricing.rate; }",
            "method references its class: not supported yet",
        ),
    ] {
        fs::write(
            root.path().join("svc.js"),
            format!("class Pricing extends Base {{\n {source}\n}}\n"),
        )
        .unwrap();
        let m = manifest("svc.js", 2, 2);
        let parsed = snail::manifest::parse_with_base(m.to_string().as_bytes(), root.path());
        assert!(parsed.is_err(), "{source}");
        assert!(
            parsed.err().unwrap().to_string().contains(reason),
            "{source}"
        );
    }
    for source in [
        r#"f(x) { return `this super Pricing ${x}`; }"#,
        r#"f(x) { return `\${this.x}`; }"#,
    ] {
        fs::write(
            root.path().join("svc.js"),
            format!("class Pricing {{\n {source}\n}}\n"),
        )
        .unwrap();
        let mut m = manifest("svc.js", 2, 2);
        assert!(snail::manifest::parse_with_base(m.to_string().as_bytes(), root.path()).is_ok());
        for (candidate, reason) in [
            (
                r#"function f(x) { return `${this.x}`; }"#,
                "method uses this/super: not supported yet",
            ),
            (
                r#"function f(x) { return `outer${`inner${Pricing.rate}`}`; }"#,
                "method references its class: not supported yet",
            ),
        ] {
            m["candidates"] = json!([{"id":"context","source":"agent","code":candidate}]);
            let parsed = snail::manifest::parse_with_base(m.to_string().as_bytes(), root.path());
            assert!(parsed.is_err());
            assert!(parsed.err().unwrap().to_string().contains(reason));
        }
    }
}
