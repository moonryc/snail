//! Explicit, snapshot-checked output; never edits the measured source file.
use std::path::Path;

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
    let (before, file_hash) =
        crate::code_file::read(&range, Path::new(""), &parsed.manifest.language)
            .map_err(|_| changed())?;
    if file_hash != record.file_hash {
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
    let after = if before.ends_with('\n') {
        crate::stdout_code(&replacement)
    } else {
        replacement.trim_end_matches('\n').to_owned()
    };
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
    for (prefix, text) in [('-', before.as_str()), ('+', after.as_str())] {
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

    fn parsed(root: &Path, source: &str, start: usize, end: usize) -> ParsedManifest {
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/value.ts"), source).unwrap();
        crate::manifest::parse_with_base(json!({"version":1,"language":"ts","repo":root,"original":{"code_file":{"path":"src/value.ts","start_line":start,"end_line":end},"entry":"f"},"candidates":[],"inputs":{"cases":[{"args":[2]}],"types":[{"type":"number"}]}}).to_string().as_bytes(), root).unwrap()
    }

    #[test]
    fn unified_patch_preserves_export_class_and_unmeasured_lines() {
        for source in [
            "// before\nexport function f(x: number) {\n  return x*2;\n}\n// after\n",
            "class C {\n  static f(x: number) {\n    return x*2;\n  }\n}\n",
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
            assert!(actual.contains(if source.starts_with("class") {
                "static f("
            } else {
                "export function f("
            }));
        }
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
        let root=tempfile::tempdir().unwrap();
        let mut parsed=parsed(root.path(),"import {double} from './util';\nexport function f(x:number) { return double(x); }\n",2,2);
        let helper=root.path().join("src/util.ts");
        fs::write(&helper,"export const double=(x:number)=>x*2;\n").unwrap();
        parsed.resolved_packages.module_context=crate::relative_imports::Context::discover(&parsed).unwrap();
        parsed.resolved_packages.hash_graph();
        fs::write(&helper,"export const double=(x:number)=>x*3;\n").unwrap();
        let error=render(&parsed,"rewrite","function f(x:number) { return x*2; }").unwrap_err();
        assert_eq!(error.code as u8,3);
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
}
