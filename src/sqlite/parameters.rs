//! Validated SQLite parameter values, independent of any database connection.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// SQLite storage classes supported as input; null must be explicitly enabled.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub enum ParameterType {
    Integer {},
    Real {},
    Text {},
    Blob {},
    Nullable { items: Box<ParameterType> },
}

/// A validated value. No implicit cross-storage-class coercion is performed.
#[derive(Clone, Debug, PartialEq)]
pub enum Parameter {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl ParameterType {
    /// Validate a parameter grammar even when no case happens to exercise it.
    pub fn validate(&self) -> Result<(), &'static str> {
        if let Self::Nullable { items } = self
            && matches!(**items, Self::Nullable { .. })
        {
            return Err("nested nullable parameter type");
        }
        Ok(())
    }

    pub fn decode(&self, value: &Value) -> Result<Parameter, &'static str> {
        self.validate()?;
        match self {
            Self::Nullable { items } => {
                if value.is_null() {
                    Ok(Parameter::Null)
                } else {
                    items.decode(value)
                }
            }
            Self::Integer {} => value
                .as_i64()
                .map(Parameter::Integer)
                .ok_or("expected signed 64-bit integer"),
            Self::Real {} => match value.as_number() {
                Some(number) if number.is_f64() => number
                    .as_f64()
                    .filter(|v| v.is_finite())
                    .map(Parameter::Real)
                    .ok_or("expected finite real"),
                _ => Err("expected finite real"),
            },
            Self::Text {} => value
                .as_str()
                .map(|s| Parameter::Text(s.to_owned()))
                .ok_or("expected text"),
            Self::Blob {} => {
                let bytes = value.as_array().ok_or("expected byte array")?;
                bytes
                    .iter()
                    .map(|v| {
                        v.as_u64()
                            .and_then(|n| u8::try_from(n).ok())
                            .ok_or("expected byte array")
                    })
                    .collect::<Result<Vec<_>, _>>()
                    .map(Parameter::Blob)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn storage_classes_are_explicit_and_checked() {
        assert_eq!(
            ParameterType::Integer {}.decode(&json!(-2)),
            Ok(Parameter::Integer(-2))
        );
        assert!(ParameterType::Integer {}.decode(&json!(1.0)).is_err());
        assert!(ParameterType::Integer {}.decode(&json!(u64::MAX)).is_err());
        assert_eq!(
            ParameterType::Real {}.decode(&json!(1.5)),
            Ok(Parameter::Real(1.5))
        );
        assert!(ParameterType::Real {}.decode(&json!(1)).is_err());
        assert_eq!(
            ParameterType::Text {}.decode(&json!("a\u{0}b")),
            Ok(Parameter::Text("a\0b".into()))
        );
        assert_eq!(
            ParameterType::Blob {}.decode(&json!([0, 255])),
            Ok(Parameter::Blob(vec![0, 255]))
        );
        for value in [json!([-1]), json!([256]), json!([1.0]), json!("AA")] {
            assert!(ParameterType::Blob {}.decode(&value).is_err());
        }
    }

    #[test]
    fn null_requires_one_nullable_layer() {
        assert!(ParameterType::Text {}.decode(&Value::Null).is_err());
        let nullable = ParameterType::Nullable {
            items: Box::new(ParameterType::Text {}),
        };
        assert_eq!(nullable.decode(&Value::Null), Ok(Parameter::Null));
        assert_eq!(
            nullable.decode(&json!("x")),
            Ok(Parameter::Text("x".into()))
        );
        let nested = ParameterType::Nullable {
            items: Box::new(nullable),
        };
        assert!(nested.decode(&Value::Null).is_err());
        assert!(nested.decode(&json!("x")).is_err());
    }
}
