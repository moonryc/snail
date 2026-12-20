use std::fmt;

/// Stable process status codes; reserved codes are not emitted in step 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ExitCode {
    Success = 0,
    Usage = 2,
    InvalidManifest = 3,
    Unsupported = 4,
    NoCandidatePassed = 5,
    RuntimeUnavailable = 6,
    CheckFailed = 7,
    Internal = 70,
    Interrupted = 130,
    Terminated = 143,
}

#[derive(Debug)]
pub struct Error {
    pub code: ExitCode,
    pub message: String,
}

impl Error {
    pub fn new(code: ExitCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(ExitCode::InvalidManifest, message)
    }

    pub fn internal(context: &str, error: impl fmt::Display) -> Self {
        Self::new(ExitCode::Internal, format!("{context}: {error}"))
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Paths and parser diagnostics must not turn a failure into multiple lines.
        let message = self.message.replace(['\r', '\n'], " ");
        if message.chars().count() > 240 {
            write!(f, "{}...", message.chars().take(237).collect::<String>())
        } else {
            f.write_str(&message)
        }
    }
}

impl std::error::Error for Error {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_codes() {
        assert_eq!(
            [
                ExitCode::Success as u8,
                ExitCode::Usage as u8,
                ExitCode::InvalidManifest as u8,
                ExitCode::Unsupported as u8,
                ExitCode::NoCandidatePassed as u8,
                ExitCode::RuntimeUnavailable as u8,
                ExitCode::CheckFailed as u8,
                ExitCode::Internal as u8,
            ],
            [0, 2, 3, 4, 5, 6, 7, 70]
        );
    }

    #[test]
    fn long_errors_are_bounded_on_unicode_character_boundaries() {
        let message = Error::invalid("界".repeat(300)).to_string();
        assert_eq!(message.chars().count(), 240);
        assert!(message.ends_with("..."));
    }

    #[test]
    fn errors_are_one_line() {
        assert_eq!(
            Error::invalid("bad\ninput\rpath").to_string(),
            "bad input path"
        );
    }
}
