//! Explicit, snapshot-checked output; never edits the measured source file.
use std::{io::Read, path::Path};

use sha2::{Digest, Sha256};

use crate::code_file::{Range, Record};
use crate::error::Error;
use crate::manifest::ParsedManifest;

fn original(parsed: &ParsedManifest) -> Result<&Record, Error> {
    parsed
        .code_files
        .iter()
        .find(|r| r.variant == "original")
        .ok_or_else(|| Error::invalid("--emit patch requires original.code_file"))
}

pub fn validate(parsed: &ParsedManifest) -> Result<(), Error> {
    original(parsed).map(|_| ())
}

/// A SQLite winner was measured on one template's contents: refuse the patch
/// when that template changed or no measured template identity exists.
fn sqlite_unchanged(parsed: &ParsedManifest) -> bool {
    if parsed.manifest.language != "sqlite" {
        return true;
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let (Some(options), Some(expected)) =
        (&parsed.manifest.sqlite, parsed.sqlite_template_digest)
    {
        return crate::sqlite::source::SourceIdentity::capture(&options.template)
            .is_ok_and(|current| current.digest() == expected);
    }
    false
}

// Re-read bounded source snapshots, retaining the measured compilation only when
// its raw input hash is unchanged. Rediscovery also catches retargeted imports.
fn graph_unchanged(parsed: &ParsedManifest) -> bool {
    let measured = &parsed.resolved_packages;
    let Some(expected) = &measured.provenance.module_graph_hash else {
        return true;
    };
    let mut fresh = measured.clone();
    let Ok(mut context) = crate::relative_imports::Context::discover(parsed) else {
        return false;
    };
    if let (Some(current), Some(old)) = (&mut context, &measured.module_context) {
        for (id, module) in &mut current.modules {
            if let Some(previous) = old.modules.get(id)
                && previous.source_hash == module.source_hash
            {
                module.source = previous.source.clone();
            }
        }
    }
    fresh.module_context = context;
    if let Some(modules) = fresh.modules.as_object_mut() {
        for (file, module) in modules {
            if module
                .get("source")
                .and_then(serde_json::Value::as_str)
                .is_some()
            {
                let mut bytes = Vec::new();
                let Ok(input) = std::fs::File::open(file) else {
                    return false;
                };
                if input
                    .take(16 * 1024 * 1024 + 1)
                    .read_to_end(&mut bytes)
                    .is_err()
                    || bytes.len() > 16 * 1024 * 1024
                {
                    return false;
                }
                let Ok(source) = String::from_utf8(bytes) else {
                    return false;
                };
                module["source"] = source.into();
            }
        }
    }
    fresh.hash_graph();
    fresh.provenance.module_graph_hash.as_ref() == Some(expected)
}

pub fn clear_output(workspace: &crate::report::Workspace) -> Result<(), Error> {
    match std::fs::remove_file(workspace.root().join("winner.patch")) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::internal("cannot clear patch output", e)),
    }
}

/// Emit after path/collision validation. A refusal retains measurement evidence,
/// but invalidates winner selection and leaves no patch artifact.
pub fn emit(
    parsed: &ParsedManifest,
    winner: &str,
    code: &str,
    workspace: &crate::report::Workspace,
    report_path: Option<&Path>,
    report_document: &[u8],
) -> Result<(), Error> {
    match render(parsed, winner, code) {
        Ok(patch) => workspace.write_document(Some(Path::new("winner.patch")), &patch),
        Err(error) => {
            clear_output(workspace)?;
            let mut document: serde_json::Value = serde_json::from_slice(report_document)
                .map_err(|e| Error::internal("cannot decode emission report", e))?;
            let reason = error.to_string();
            document["patch_refusal"] = reason.clone().into();
            document["decision"] =
                serde_json::to_value(crate::selection::Decision::original(&reason)).unwrap();
            if let Some(candidates) = document["candidates"].as_array_mut() {
                for candidate in candidates {
                    if candidate["status"] == "winner" {
                        candidate["status"] = "passed".into();
                        candidate["not_selected_reason"] = reason.clone().into();
                    }
                }
            }
            let mut bytes = serde_json::to_vec_pretty(&document)
                .map_err(|e| Error::internal("cannot encode emission report", e))?;
            bytes.push(b'\n');
            workspace.write_document(report_path, &bytes)?;
            Err(error)
        }
    }
}

/// A zero-context unified diff with provenance for the original inclusive range.
/// The whole source snapshot is checked, including bytes outside that range.
pub fn render(parsed: &ParsedManifest, winner: &str, code: &str) -> Result<Vec<u8>, Error> {
    let record = original(parsed)?;
    let range = Range {
        path: record.path.clone(),
        start_line: record.start_line,
        end_line: record.end_line,
    };
    let changed = || Error::invalid("file changed since the run: cannot emit patch");
    let language = parsed.manifest.language.as_str();
    let snapshot =
        crate::code_file::read_snapshot(&range, Path::new(""), language).map_err(|_| changed())?;
    if snapshot.hash != record.file_hash || !graph_unchanged(parsed) || !sqlite_unchanged(parsed) {
        return Err(changed());
    }
    if winner == "original" {
        return Ok(Vec::new());
    }
    let replacement = if let Some(fragment) = &record.fragment {
        fragment.replacement(code)?
    } else {
        code.to_owned()
    };
    // Source ranges contain complete lines. Preserve their final newline policy.
    let before = snapshot.code();
    let after = if before.ends_with('\n') {
        crate::stdout_code(&replacement)
    } else {
        replacement.trim_end_matches('\n').to_owned()
    };
    if matches!(language, "js" | "ts") {
        snapshot.verify_js_splice(&record.path, language, &after, record.end_line + 1)?;
    }
    if before == after {
        return Ok(Vec::new());
    }
    let cwd =
        std::env::current_dir().map_err(|e| Error::internal("cannot resolve patch base", e))?;
    let base = parsed.manifest.repo.as_deref().unwrap_or(&cwd);
    let base =
        std::fs::canonicalize(base).map_err(|e| Error::internal("cannot resolve patch base", e))?;
    let relative = record.path.strip_prefix(&base).ok();
    let file = relative.unwrap_or(&record.path);
    let file = file
        .to_str()
        .filter(|s| !s.chars().any(char::is_control))
        .ok_or_else(|| {
            Error::invalid("patch requires a UTF-8 filename without control characters")
        })?;
    let old_path = serde_json::to_string(&if relative.is_some() {
        format!("a/{file}")
    } else {
        file.to_owned()
    })
    .unwrap();
    let new_path = serde_json::to_string(&if relative.is_some() {
        format!("b/{file}")
    } else {
        file.to_owned()
    })
    .unwrap();
    let mut patch = format!(
        "# file: {}\n# range: {}-{}\n# original-range-sha256: {:x}\n--- {old_path}\n+++ {new_path}\n@@ -{},{} +{},{} @@\n",
        serde_json::to_string(file).unwrap(),
        record.start_line,
        record.end_line,
        Sha256::digest(before.as_bytes()),
        record.start_line,
        before.split_inclusive('\n').count(),
        record.start_line,
        after.split_inclusive('\n').count()
    );
    for (prefix, text) in [('-', before), ('+', after.as_str())] {
        for line in text.split_inclusive('\n') {
            patch.push(prefix);
            patch.push_str(line);
            if !line.ends_with('\n') {
                patch.push_str("\n\\ No newline at end of file\n");
            }
        }
    }
    Ok(patch.into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    use std::process::Command;

    fn try_parsed(
        root: &Path,
        source: &str,
        start: usize,
        end: usize,
    ) -> Result<ParsedManifest, Error> {
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/value.ts"), source).unwrap();
        crate::manifest::parse_with_base(json!({"version":1,"language":"ts","repo":root,"original":{"code_file":{"path":"src/value.ts","start_line":start,"end_line":end},"entry":"f"},"candidates":[],"inputs":{"cases":[{"args":[2]}],"types":[{"type":"number"}]}}).to_string().as_bytes(), root)
    }

    fn parsed(root: &Path, source: &str, start: usize, end: usize) -> ParsedManifest {
        try_parsed(root, source, start, end).unwrap()
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn sqlite_patch_requires_the_measured_template_contents() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("query.sql"), "SELECT id\nFROM items\n").unwrap();
        fs::write(root.path().join("template.db"), b"template bytes").unwrap();
        let mut parsed = crate::manifest::parse_with_base(json!({"version":1,"language":"sqlite","sqlite":{"template":"template.db"},"original":{"code_file":{"path":"query.sql","start_line":1,"end_line":2}},"candidates":[],"inputs":{"cases":[]}}).to_string().as_bytes(), root.path()).unwrap();
        let refused = |parsed: &ParsedManifest| {
            let error = render(parsed, "rewrite", "SELECT id FROM items").unwrap_err();
            assert_eq!(error.code, crate::error::ExitCode::InvalidManifest);
            assert!(error.message.contains("changed since the run"), "{error}");
        };
        // No measured template identity: never emit.
        refused(&parsed);
        let measured =
            crate::sqlite::source::SourceIdentity::capture(&root.path().join("template.db"))
                .unwrap()
                .digest();
        parsed.sqlite_template_digest = Some(measured);
        let patch =
            String::from_utf8(render(&parsed, "rewrite", "SELECT id FROM items").unwrap()).unwrap();
        assert!(patch.contains("+SELECT id FROM items"), "{patch}");
        fs::write(root.path().join("template.db"), b"changed bytes").unwrap();
        refused(&parsed);
    }

    #[test]
    fn unified_patch_preserves_export_class_and_unmeasured_lines() {
        for source in [
            "// before\nexport function f(x: number) {\n  return x*2;\n}\n// after\n",
            "class C {\n  static f(x: number) {\n    return x*2;\n  }\n  other(x: number) { return x; }\n}\n",
            "const Holder = class C {\n  static f(x: number) {\n    return x*2;\n  }\n  other(x: number) { return x; }\n};\n",
        ] {
            let root = tempfile::tempdir().unwrap();
            let parsed = parsed(root.path(), source, 2, 4);
            let patch =
                render(&parsed, "rewrite", "function f(x: number) { return 2*x; }").unwrap();
            let text = String::from_utf8(patch.clone()).unwrap();
            assert!(text.contains("# range: 2-4\n# original-range-sha256: "));
            assert!(text.contains("@@ -2,3 +2,1 @@"));
            fs::write(root.path().join("change.patch"), patch).unwrap();
            let output = Command::new("git")
                .current_dir(root.path())
                .args(["apply", "--unidiff-zero", "change.patch"])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let actual = fs::read_to_string(root.path().join("src/value.ts")).unwrap();
            assert_eq!(actual.lines().next(), source.lines().next());
            assert_eq!(actual.lines().last(), source.lines().last());
            assert!(actual.contains(if source.starts_with("// before") {
                "export function f("
            } else {
                assert!(actual.contains("  other(x: number) { return x; }\n"));
                "static f("
            }));
        }
    }

    #[test]
    fn patch_refuses_binding_continuations_in_the_unmeasured_suffix() {
        for (candidate, suffix) in [
            ("const f = (xs: string[]) => new Set(xs).size * 2", "+ 1;"),
            ("const f = (xs: string[]) => new Set(xs).size * 2", "- 1;"),
            ("const f = (xs: string[]) => value", "(1);"),
            ("const f = (xs: string[]) => value", "[1];"),
            ("const f = (xs: string[]) => value", "`template`;"),
        ] {
            let root = tempfile::tempdir().unwrap();
            let source = format!(
                "// prefix\nexport const f = (xs: string[]) => xs.filter((x,i) => xs.indexOf(x) === i).length * 2;\n{suffix}\n"
            );
            let parsed = parsed(root.path(), &source, 2, 2);
            let error = render(&parsed, "rewrite", candidate).unwrap_err();
            assert_eq!(error.code, crate::error::ExitCode::InvalidManifest);
            assert!(
                error
                    .message
                    .contains("candidate would join the following statement at line 3"),
                "{suffix}: {error}"
            );
            let terminated = format!("{candidate}; // explicit boundary");
            let patch =
                String::from_utf8(render(&parsed, "rewrite", &terminated).unwrap()).unwrap();
            assert!(
                patch.contains(&format!("+export {terminated}\n")),
                "{patch}"
            );
            assert!(!patch.contains(suffix), "{patch}");
        }
    }

    #[test]
    fn patch_rejects_an_unproven_original_or_changed_declaration_kind() {
        for (source, candidate) in [
            (
                "const f = (x: number) => x\n.toString();\n",
                "const f = (x: number) => x;",
            ),
            (
                "const f = (x: number) => x\n? 1 : 2;\n",
                "const f = (x: number) => x;",
            ),
            (
                "const f = (x: number) => x\n?.toString();\n",
                "const f = (x: number) => x;",
            ),
            (
                "export const f = (x: number) => x;\n",
                "function f(x: number) { return x; }",
            ),
            ("const f = (x: number) => x;\n", "let f = (x: number) => x;"),
        ] {
            let root = tempfile::tempdir().unwrap();
            let result = try_parsed(root.path(), source, 1, 1)
                .and_then(|parsed| render(&parsed, "rewrite", candidate));
            assert_eq!(
                result.unwrap_err().code,
                crate::error::ExitCode::InvalidManifest,
                "{source}"
            );
        }
    }

    #[test]
    fn patch_allows_semicolonless_binding_when_asi_preserves_the_boundary() {
        let root = tempfile::tempdir().unwrap();
        let parsed = parsed(
            root.path(),
            "const before = 1;\nconst f = (x: number) => x * 2;\nconst after = 3;\n",
            2,
            2,
        );
        let candidate = "const f = (x: number) => 2 * x // trailing comment";
        let patch = String::from_utf8(render(&parsed, "rewrite", candidate).unwrap()).unwrap();
        assert!(patch.contains(&format!("+{candidate}\n")), "{patch}");
        assert!(!patch.contains("const before") && !patch.contains("const after"));
    }

    #[test]
    fn patch_asi_refusal_keeps_evidence_and_removes_the_patch() {
        let root = tempfile::tempdir().unwrap();
        let source = "let f = x => 2 * x;\r\n\r\n// next statement\r\n+ 1;\r\n";
        fs::write(root.path().join("value.cjs"), source).unwrap();
        let parsed = crate::manifest::parse_with_base(
            json!({"version":1,"language":"js","repo":root.path(),"original":{"code_file":{"path":"value.cjs","start_line":1,"end_line":1},"entry":"f"},"candidates":[],"inputs":{"cases":[{"args":[2]}],"types":[{"type":"number"}]}}).to_string().as_bytes(),
            root.path(),
        ).unwrap();
        let workspace = crate::report::Workspace::create(&root.path().join("work")).unwrap();
        let artifact = workspace.root().join("winner.patch");
        fs::write(&artifact, "stale patch").unwrap();
        let evidence = json!({"decision":{"winner":"rewrite"},"candidates":[{"id":"rewrite","status":"winner","measurements":{"post_timing_checks_passed":true}}]});
        let error = emit(
            &parsed,
            "rewrite",
            "let f = x => x * 2",
            &workspace,
            None,
            &serde_json::to_vec(&evidence).unwrap(),
        )
        .unwrap_err();
        assert!(
            error
                .message
                .contains("would join the following statement at line 4")
        );
        assert!(!artifact.exists());
        assert_eq!(
            fs::read_to_string(root.path().join("value.cjs")).unwrap(),
            source
        );
        let report: serde_json::Value =
            serde_json::from_slice(&fs::read(workspace.root().join("report.json")).unwrap())
                .unwrap();
        assert_eq!(report["patch_refusal"], error.to_string());
        assert_eq!(report["decision"]["winner"], "original");
        assert_eq!(report["candidates"][0]["status"], "passed");
        assert_eq!(
            report["candidates"][0]["measurements"],
            evidence["candidates"][0]["measurements"]
        );
    }

    #[test]
    fn patch_preserves_a_missing_final_newline() {
        let root = tempfile::tempdir().unwrap();
        let parsed = parsed(
            root.path(),
            "// before\nfunction f(x) { return x*2; }",
            2,
            2,
        );
        let patch = render(&parsed, "rewrite", "function f(x) { return 2*x; }").unwrap();
        fs::write(root.path().join("change.patch"), patch).unwrap();
        let output = Command::new("git")
            .current_dir(root.path())
            .args(["apply", "--unidiff-zero", "change.patch"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            fs::read_to_string(root.path().join("src/value.ts")).unwrap(),
            "// before\nfunction f(x) { return 2*x; }"
        );
    }

    #[test]
    fn imported_source_changes_refuse_patch_after_snapshot_capture() {
        let root = tempfile::tempdir().unwrap();
        let mut parsed = parsed(
            root.path(),
            "import {double} from './util';\nexport function f(x:number) { return double(x); }\n",
            2,
            2,
        );
        let helper = root.path().join("src/util.ts");
        fs::write(&helper, "export const double=(x:number)=>x*2;\n").unwrap();
        parsed.resolved_packages.module_context =
            crate::relative_imports::Context::discover(&parsed).unwrap();
        parsed.resolved_packages.hash_graph();
        fs::write(&helper, "export const double=(x:number)=>x*3;\n").unwrap();
        let error = render(&parsed, "rewrite", "function f(x:number) { return x*2; }").unwrap_err();
        assert_eq!(error.code as u8, 3);
        assert!(error.to_string().contains("file changed since the run"));
    }

    #[test]
    fn changed_snapshot_is_manifest_error_even_outside_the_range() {
        let root = tempfile::tempdir().unwrap();
        let source = "// before\nfunction f(x) {\nreturn x*2;\n}\n// after\n";
        let parsed = parsed(root.path(), source, 2, 4);
        fs::write(
            root.path().join("src/value.ts"),
            source.replace("// after", "// other"),
        )
        .unwrap();
        let error = render(&parsed, "rewrite", "function f(x) { return 2*x; }").unwrap_err();
        assert_eq!(error.code as u8, 3);
        assert!(error.message.contains("file changed since the run"));
        assert!(render(&parsed, "original", &parsed.manifest.original.code).is_err());
    }

    #[test]
    fn unchanged_winner_produces_empty_diff() {
        let root = tempfile::tempdir().unwrap();
        let parsed = parsed(root.path(), "function f(x) { return x*2; }", 1, 1);
        assert!(
            render(&parsed, "original", &parsed.manifest.original.code)
                .unwrap()
                .is_empty()
        );
    }
    #[cfg(target_os = "macos")]
    #[test]
    fn python_method_patch_preserves_context_literals_and_snapshot_identity() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("rows.py");
        let selected = "    @classmethod\n    def f(cls,xs):\n        text = \"\"\"head\n  literal\n      tail\"\"\"\n        return (text, sorted(xs))\n";
        let source = format!("# before\nclass Rows:\n{selected}# after\n");
        fs::write(&file, &source).unwrap();
        let interpreter =
            std::env::var("SNAIL_TEST_PYTHON").unwrap_or_else(|_| "python3.12".into());
        let parsed=crate::manifest::parse_with_base(json!({"version":1,"language":"python","python":{"interpreter":interpreter},"repo":root.path(),"original":{"entry":"f","code_file":{"path":"rows.py","start_line":3,"end_line":2+selected.lines().count()}},"candidates":[],"inputs":{"cases":[{"args":[[1,3,2]]}],"types":[{"type":"array","items":{"type":"number","domain":"integer"}}]}}).to_string().as_bytes(),root.path()).unwrap();
        let candidate = "def f(xs):\n    text = \"\"\"head\n  literal\n      tail\"\"\"\n    values = list(xs)\n    values.sort()\n    return (text, values)\n";
        let patch = render(&parsed, "rewrite", candidate).unwrap();
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            source,
            "render never edits the source"
        );
        let text = std::str::from_utf8(&patch).unwrap();
        assert!(text.contains("# original-range-sha256: "));
        assert!(text.contains("# file: \"rows.py\"\n"));
        fs::write(root.path().join("change.patch"), patch).unwrap();
        let output = Command::new("git")
            .current_dir(root.path())
            .args(["apply", "--unidiff-zero", "change.patch"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let actual = fs::read_to_string(&file).unwrap();
        assert!(actual.starts_with("# before\nclass Rows:\n"));
        assert!(actual.ends_with("# after\n"));
        assert!(actual.contains("    @classmethod\n    def f(cls,xs):\n"));
        assert!(actual.contains("\"\"\"head\n  literal\n      tail\"\"\""));
        fs::write(&file, source.replace("# after", "# changed")).unwrap();
        let error = render(&parsed, "rewrite", candidate).unwrap_err();
        assert_eq!(error.code as u8, 3);
        assert!(error.to_string().contains("file changed since the run"));
    }
}
