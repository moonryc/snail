//! Bounded diagnostics with hashed path abbreviations. Diagnostics do not decide equality.
use serde_json::Value;
use sha2::{Digest, Sha256};
pub const MAX_LINE: usize = 768;
pub const MAX_FAILURES: usize = 8;
pub fn bounded(text: &str) -> String {
    if text.chars().count() <= MAX_LINE {
        return text.to_owned();
    }
    format!(
        "{}… [sha256:{}]",
        text.chars().take(MAX_LINE - 85).collect::<String>(),
        digest(text)
    )
}
pub fn digest(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}
pub fn path(text: &str) -> String {
    if text.chars().count() <= 180 {
        text.to_owned()
    } else {
        format!(
            "{}…[sha256:{}]",
            text.chars().take(90).collect::<String>(),
            digest(text)
        )
    }
}
pub fn difference(expected: Option<&Value>, actual: Option<&Value>) -> String {
    if let (Some(e), Some(a)) = (expected, actual)
        && e["path"] != a["path"]
        && a["value"] != "<end object>"
        && (e["value"] == "<end object>" || a["path"].as_str() < e["path"].as_str())
    {
        let path = a["path"].as_str().unwrap_or("$");
        let value = a["value"]
            .as_str()
            .unwrap_or("<missing>")
            .chars()
            .take(200)
            .collect::<String>();
        return format!("{}: expected <missing>, actual {value}", self::path(path));
    }
    let path = expected
        .or(actual)
        .and_then(|v| v["path"].as_str())
        .unwrap_or("$");
    let value = |v: Option<&Value>| {
        v.and_then(|v| v["value"].as_str())
            .unwrap_or("<missing>")
            .chars()
            .take(200)
            .collect::<String>()
    };
    // Different leaf paths mean a missing key/element, not the next key's value.
    let actual = actual.filter(|a| expected.is_none_or(|e| e["path"] == a["path"]));
    format!(
        "{}: expected {}, actual {}",
        self::path(path),
        value(expected),
        value(actual)
    )
}
pub fn first(expected: &[Value], actual: &[Value]) -> String {
    let index = (0..expected.len().max(actual.len()))
        .find(|i| expected.get(*i) != actual.get(*i))
        .unwrap_or(0);
    difference(expected.get(index), actual.get(index))
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn first_path_and_readable_values_are_not_hidden_by_preview_bounds() {
        let a = vec![json!({"path":"$.unit","value":"\"lbs\""})];
        let b = vec![json!({"path":"$.unit","value":"\"gal\""})];
        assert_eq!(first(&a, &b), "$.unit: expected \"lbs\", actual \"gal\"");
        let path = format!("$.{}", "long".repeat(200));
        let v = json!({"path":path,"value":"x".repeat(1000)});
        let line = difference(Some(&v), None);
        assert!(line.chars().count() < MAX_LINE);
        assert!(line.contains(&digest(&path)));
        let huge = json!({"path":format!("$.{}", "k".repeat(20_000)),"value":"x"});
        assert!(difference(Some(&huge), None).len() < MAX_LINE);
    }
}
