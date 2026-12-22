//! Language-neutral input descriptions. Materialization creates fresh exact
//! builtins; it does not call Python constructors, codecs, or user conversion hooks.
use crate::error::{Error, ExitCode};
#[cfg(snail_python_native)]
use crate::manifest::{NumberDomain, TypeDescription};
use serde::{Deserialize, Serialize};
use serde_json::Value;
#[cfg(snail_python_native)]
use std::collections::BTreeMap;

pub(crate) const MAX_NODES: usize = 2_001_024;
pub(crate) const MAX_BYTES: usize = 128 * 1024 * 1024;
fn refused(message: &str) -> Error {
    Error::new(ExitCode::Unsupported, message)
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(
    tag = "kind",
    content = "value",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub(crate) enum Literal {
    // Neutral optional-field branches are retained until language adaptation.
    Omitted,
    Undefined,
    Null,
    Boolean(bool),
    Integer(String),
    Float(u64),
    Text(Vec<u16>),
    Array(Vec<Literal>),
    Object(Vec<(String, Literal)>),
}
#[derive(Default)]
pub(crate) struct Budget {
    nodes: usize,
    bytes: usize,
}
impl Budget {
    pub(crate) fn charge(&mut self, bytes: usize) -> Result<(), Error> {
        self.nodes = self
            .nodes
            .checked_add(1)
            .ok_or_else(|| refused("Python input node limit"))?;
        if self.nodes > MAX_NODES {
            return Err(refused(
                "Python input batch exceeds its managed graph bounds",
            ));
        }
        self.add_bytes(bytes)
    }
    pub(crate) fn absorb(&mut self, other: Self) -> Result<(), Error> {
        self.nodes = self
            .nodes
            .checked_add(other.nodes)
            .ok_or_else(|| refused("Python input node limit"))?;
        if self.nodes > MAX_NODES {
            return Err(refused(
                "Python input batch exceeds its managed graph bounds",
            ));
        }
        self.add_bytes(other.bytes)
    }
    pub(crate) fn add_bytes(&mut self, bytes: usize) -> Result<(), Error> {
        self.bytes = self
            .bytes
            .checked_add(bytes)
            .ok_or_else(|| refused("Python input byte limit"))?;
        if self.bytes > MAX_BYTES {
            return Err(refused(
                "Python input batch exceeds its managed graph bounds",
            ));
        }
        Ok(())
    }
}
impl Literal {
    pub(crate) fn from_json(value: &Value, budget: &mut Budget) -> Result<Self, Error> {
        Self::decode(value, budget, 0)
    }
    fn decode(value: &Value, budget: &mut Budget, depth: usize) -> Result<Self, Error> {
        if depth > 256 {
            return Err(refused("Python input depth limit"));
        }
        budget.charge(32)?;
        Ok(match value {
            Value::Null => Self::Null,
            Value::Bool(value) => Self::Boolean(*value),
            Value::Number(value) => {
                let text = value.to_string();
                if !text.contains(['.', 'e', 'E']) {
                    if text.len() > 4300 {
                        return Err(refused(
                            "Python input integer exceeds its decimal digit bound",
                        ));
                    }
                    budget.add_bytes(text.len())?;
                    Self::Integer(if text == "-0" { "0".into() } else { text })
                } else {
                    let value = text
                        .parse::<f64>()
                        .ok()
                        .filter(|value| value.is_finite())
                        .ok_or_else(|| {
                            refused("Python input float is outside the finite binary64 range")
                        })?;
                    Self::Float(value.to_bits())
                }
            }
            Value::String(value) => {
                if value.len() > 8 * 1024 * 1024 {
                    return Err(refused("Python input string exceeds 8 MiB"));
                }
                budget.add_bytes(value.len() * 2)?;
                Self::Text(value.encode_utf16().collect())
            }
            Value::Array(values) => Self::Array(
                values
                    .iter()
                    .map(|value| Self::decode(value, budget, depth + 1))
                    .collect::<Result<_, _>>()?,
            ),
            Value::Object(fields) => Self::Object(
                fields
                    .iter()
                    .map(|(key, value)| {
                        budget.charge(key.len() * 2)?;
                        Ok((key.clone(), Self::decode(value, budget, depth + 1)?))
                    })
                    .collect::<Result<_, Error>>()?,
            ),
        })
    }
    #[cfg(snail_python_native)]
    pub(crate) fn infer(&self) -> TypeDescription {
        match self {
            Self::Omitted | Self::Undefined => TypeDescription::Undefined {},
            Self::Null => TypeDescription::Null {},
            Self::Boolean(_) => TypeDescription::Boolean {},
            Self::Integer(_) | Self::Float(_) => TypeDescription::Number {
                domain: NumberDomain::Any,
            },
            Self::Text(_) => TypeDescription::String {
                samples: vec![],
                pattern: None,
                scale: None,
            },
            Self::Array(values) => TypeDescription::Array {
                unique_by: vec![],
                items: Box::new(values.first().map(Self::infer).unwrap_or(
                    TypeDescription::Number {
                        domain: NumberDomain::Any,
                    },
                )),
                scale: None,
            },
            Self::Object(fields) => TypeDescription::Object {
                fields: fields
                    .iter()
                    .map(|(key, value)| (key.clone(), value.infer()))
                    .collect::<BTreeMap<_, _>>(),
            },
        }
    }
    #[cfg(snail_python_native)]
    pub(crate) fn materialize(
        &self,
        native: &super::native::Native,
    ) -> Result<super::native::Object, Error> {
        match self {
            Self::Omitted | Self::Undefined => Err(refused(
                "Python undefined/absent values have no standalone mapping",
            )),
            Self::Null => native.none(),
            Self::Boolean(value) => native.boolean(*value),
            Self::Integer(value) => native.integer(value),
            Self::Float(bits) => native.float(f64::from_bits(*bits)),
            Self::Text(value) => native.text16(value),
            Self::Array(values) => native.list(
                &values
                    .iter()
                    .map(|value| value.materialize(native))
                    .collect::<Result<Vec<_>, _>>()?,
            ),
            Self::Object(fields) => native.dictionary(
                &fields
                    .iter()
                    .filter(|(_, value)| !matches!(value, Self::Undefined | Self::Omitted))
                    .map(|(key, value)| Ok((native.string(key)?, value.materialize(native)?)))
                    .collect::<Result<Vec<_>, Error>>()?,
            ),
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn json_literals_preserve_precision_order_absence_and_scalar_kinds() {
        let value=crate::json_input::parse(br#"{"language":"python","inputs":{"cases":[{"args":[{"z":1,"a":null},9007199254740993123456789,1.0,1,-0.0]}]}}"#).unwrap();
        let args = &value["inputs"]["cases"][0]["args"];
        let literal = Literal::from_json(args, &mut Budget::default()).unwrap();
        let Literal::Array(values) = literal else {
            panic!("array")
        };
        let Literal::Object(fields) = &values[0] else {
            panic!("object")
        };
        assert_eq!(
            fields
                .iter()
                .map(|(key, _)| key.as_str())
                .collect::<Vec<_>>(),
            ["z", "a"]
        );
        assert_eq!(fields[1].1, Literal::Null);
        assert_eq!(
            values[1],
            Literal::Integer("9007199254740993123456789".into())
        );
        assert_eq!(values[2], Literal::Float(1.0_f64.to_bits()));
        assert_eq!(values[3], Literal::Integer("1".into()));
        assert_eq!(values[4], Literal::Float((-0.0_f64).to_bits()));
    }
    #[test]
    fn unsupported_numeric_forms_are_not_coerced() {
        let value = crate::json_input::parse(
            br#"{"language":"python","inputs":{"cases":[{"args":[1e999]}]}}"#,
        )
        .unwrap();
        assert!(
            Literal::from_json(&value["inputs"]["cases"][0]["args"], &mut Budget::default())
                .unwrap_err()
                .message
                .contains("binary64")
        );
        let value = serde_json::Value::String("x".repeat(8 * 1024 * 1024 + 1));
        assert!(
            Literal::from_json(&value, &mut Budget::default())
                .unwrap_err()
                .message
                .contains("8 MiB")
        );
    }
}
