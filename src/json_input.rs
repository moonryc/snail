//! Normalize configuration without changing Python literal dictionary order or
//! integer/float distinctions. Legacy languages retain their existing JSON model.
use crate::error::{Error, ExitCode};
use serde_json::Value;

pub(crate) fn parse(input: &[u8]) -> Result<Value, Error> {
    let _: serde::de::IgnoredAny =
        serde_json::from_slice(input).map_err(|e| Error::invalid(format!("invalid JSON: {e}")))?;
    // Reject reserved representation fields rather than interpreting a data
    // object as the JSON library's scalar metadata. Decode escaped key spellings.
    let mut i = 0;
    while i < input.len() {
        if input[i] != b'"' {
            i += 1;
            continue;
        }
        let start = i;
        i += 1;
        while i < input.len() {
            if input[i] == b'\\' {
                i += 2;
            } else if input[i] == b'"' {
                i += 1;
                break;
            } else {
                i += 1;
            }
        }
        let end = i;
        while i < input.len() && input[i].is_ascii_whitespace() {
            i += 1;
        }
        if input.get(i) == Some(&b':') {
            let name: String = serde_json::from_slice(&input[start..end])
                .map_err(|e| Error::invalid(format!("invalid JSON field: {e}")))?;
            if matches!(
                name.as_str(),
                "$serde_json::private::Number" | "$serde_json::private::RawValue"
            ) {
                return Err(Error::new(
                    ExitCode::Unsupported,
                    format!("reserved JSON metadata field {name:?} is not supported in input data"),
                ));
            }
        }
    }
    let mut value: Value =
        serde_json::from_slice(input).map_err(|e| Error::invalid(format!("invalid JSON: {e}")))?;
    // Native scalar backends preserve raw integer/real token distinctions.
    // SQLite's caller data is restricted to scalars and byte arrays.
    let native_exact = value["language"] == "python" || value["language"] == "sqlite";
    normalize(&mut value, native_exact, false, true)?;
    Ok(value)
}
pub(crate) fn canonical(value: &Value, python: bool) -> Result<Vec<u8>, Error> {
    let mut value = value.clone();
    normalize(&mut value, python, false, false)?;
    serde_json::to_vec(&value).map_err(|e| Error::internal("cannot canonicalize manifest", e))
}
pub(crate) fn sort_keys(value: &mut Value, python: bool) {
    normalize(value, python, false, false).expect("key sorting cannot change numbers");
}
fn normalize(value: &mut Value, python: bool, case: bool, numbers: bool) -> Result<(), Error> {
    match value {
        Value::Object(object) => {
            let enumeration = object.get("type").is_some_and(|value| value == "enum");
            object.sort_keys();
            for (key, value) in object {
                if python && ((case && key == "args") || (enumeration && key == "values")) {
                    continue;
                }
                if key == "cases"
                    && let Value::Array(cases) = value
                {
                    for case in cases {
                        normalize(case, python, true, numbers)?;
                    }
                } else {
                    normalize(value, python, false, numbers)?;
                }
            }
        }
        Value::Array(values) => {
            for value in values {
                normalize(value, python, false, numbers)?;
            }
        }
        Value::Number(number) if !python && numbers => {
            let text = number.to_string();
            let integer = !text.contains(['.', 'e', 'E']);
            *number = if text == "-0" {
                serde_json::Number::from_f64(-0.0).unwrap()
            } else if integer && text.starts_with('-') && text.parse::<i64>().is_ok() {
                text.parse::<i64>().unwrap().into()
            } else if integer && text.parse::<u64>().is_ok() {
                text.parse::<u64>().unwrap().into()
            } else {
                // Typed numeric deserialization retains the legacy parser's
                // rounding policy even when untyped numbers retain raw digits.
                let number = serde_json::from_str::<f64>(&text)
                    .ok()
                    .filter(|value| value.is_finite())
                    .ok_or_else(|| Error::invalid("JSON number is out of range"))?;
                serde_json::Number::from_f64(number).unwrap()
            };
        }
        _ => (),
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn python_literals_keep_order_and_numeric_kinds() {
        let value=parse(br#"{"language":"python","inputs":{"cases":[{"args":[{"z":1,"a":2},9007199254740993123456789,1.0,1,-0.0]}]}}"#).unwrap();
        let args = &value["inputs"]["cases"][0]["args"];
        assert_eq!(
            args[0]
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["z", "a"]
        );
        assert_eq!(args[1].to_string(), "9007199254740993123456789");
        assert_eq!(args[2].to_string(), "1.0");
        assert_eq!(args[3].to_string(), "1");
        assert_eq!(args[4].as_f64().unwrap().to_bits(), (-0.0_f64).to_bits());
    }
    #[test]
    fn sqlite_tokens_preserve_integer_real_and_signed_zero() {
        let value = parse(br#"{"language":"sqlite","inputs":{"cases":[{"args":[-9223372036854775808,9223372036854775807,9223372036854775808,1,1.0,-0.0,1e400]}]}}"#).unwrap();
        let args = &value["inputs"]["cases"][0]["args"];
        assert_eq!(args[0].as_i64(), Some(i64::MIN));
        assert_eq!(args[1].as_i64(), Some(i64::MAX));
        assert_eq!(args[2].as_i64(), None);
        assert_eq!(args[3].to_string(), "1");
        assert_eq!(args[4].to_string(), "1.0");
        assert_eq!(args[5].as_f64().unwrap().to_bits(), (-0.0_f64).to_bits());
        assert!(args[6].as_f64().is_none());
    }

    #[test]
    fn legacy_configuration_stays_canonical() {
        let a=parse(br#"{"language":"js","inputs":{"cases":[{"args":[{"z":1e0,"a":2},-0,9007199254740993]}]}}"#).unwrap();
        let b=parse(br#"{"inputs":{"cases":[{"args":[{"a":2,"z":1.0},-0.0,9007199254740993]}]},"language":"js"}"#).unwrap();
        assert_eq!(a, b);
        assert_eq!(
            a["inputs"]["cases"][0]["args"][1]
                .as_f64()
                .unwrap()
                .to_bits(),
            (-0.0_f64).to_bits()
        );
        assert!(parse(br#"{"language":"js","x":1e999}"#).is_err());
    }
    #[test]
    fn legacy_float_rounding_and_report_serialization_are_unchanged() {
        for raw in [
            "-0",
            "-0.0",
            "0e0",
            "1e0",
            "1.0000000000000001",
            "0.0000009999999999999998",
            "9007199254740993.0",
            "18446744073709551616",
            "1.7976931348623155e308",
            "2.2250738585072012e-308",
            "4.9406564584124654e-324",
        ] {
            let expected = serde_json::from_str::<f64>(raw).unwrap();
            let value =
                parse(format!("{{\"language\":\"js\",\"number\":{raw}}}").as_bytes()).unwrap();
            assert_eq!(
                value["number"].as_f64().unwrap().to_bits(),
                expected.to_bits(),
                "{raw}"
            );
            let encoded = canonical(&value, false).unwrap();
            let encoded: Value = serde_json::from_slice(&encoded).unwrap();
            assert_eq!(
                encoded["number"].to_string(),
                serde_json::json!(expected).to_string(),
                "canonicalization reparsed {raw}"
            );
        }
        assert_eq!(
            serde_json::json!([1, 1.0, -0.0, f64::NAN]).to_string(),
            "[1,1.0,-0.0,null]"
        );
        assert_ne!(serde_json::json!(1), serde_json::json!(1.0));
    }
    #[test]
    fn reserved_metadata_keys_are_refused_not_reinterpreted() {
        for key in [
            "$serde_json::private::Number",
            "$serde_json::private::RawValue",
        ] {
            let input = serde_json::json!({"payload":{key:"3"}}).to_string();
            let error = parse(input.as_bytes()).unwrap_err();
            assert_eq!(error.code, ExitCode::Unsupported);
            assert!(error.message.contains(key), "{error}");
        }
        assert!(
            parse(br#"{"payload":{"\u0024serde_json::private::Number":"3"}}"#)
                .unwrap_err()
                .message
                .contains("reserved JSON")
        );
        assert!(parse(br#"{"text":"{\"$serde_json::private::Number\":\"3\"}"}"#).is_ok());
    }
}
