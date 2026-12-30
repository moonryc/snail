pub mod cache;
pub mod code_file;
pub mod diagnostics;
pub mod doctor;
pub mod error;
pub mod execution;
pub mod init;
mod json_input;
pub mod known_fixes;
pub mod manifest;
pub mod packages;
pub mod patch;
pub mod python;
pub mod query_count;
pub mod report;
pub mod selection;
pub mod sql;
#[doc(hidden)]
pub mod timing_trace;
pub mod usage;
pub mod workload;

use clap::ValueEnum;
use serde::Serialize;

#[derive(Clone, Copy, Debug, Default, Serialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Quick,
    #[default]
    Precise,
}

/// Preserve all input bytes; add LF only when the code does not already end in LF.
pub fn stdout_code(code: &str) -> String {
    if code.ends_with('\n') {
        code.to_owned()
    } else {
        format!("{code}\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newline_policy_preserves_existing_bytes() {
        for code in ["f()", "f()\n", "f()\n\n", "f()\r\n"] {
            let output = stdout_code(code);
            assert!(output.starts_with(code));
            assert!(output.ends_with('\n'));
            assert_eq!(stdout_code(&output), output);
        }
    }
}

mod source_lex;

mod string_pattern;

mod readonly_links;

pub mod relative_imports;

pub mod sqlite;
