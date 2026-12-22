//! SQLite option and parameter-case validation, not yet wired into manifests.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::parameters::{Parameter, ParameterType};

const MAX_PARAMETERS: usize = 64;
const MAX_CASES: usize = 256;

/// SQLite uses one trusted standalone template and explicit storage types.
/// Parameter sets vary inputs, not the template's cardinality.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Options {
    pub template: PathBuf,
    #[serde(default)]
    pub parameters: Vec<ParameterType>,
}

impl Options {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.template.as_os_str().is_empty() {
            return Err("SQLite template path must not be empty");
        }
        if self.parameters.len() > MAX_PARAMETERS {
            return Err("too many SQLite parameters");
        }
        for parameter in &self.parameters {
            parameter.validate()?;
        }
        Ok(())
    }

    /// Validate each independent case without SQL interpolation or coercion.
    pub fn decode_cases(&self, cases: &[Vec<Value>]) -> Result<Vec<Vec<Parameter>>, &'static str> {
        self.validate()?;
        if cases.len() > MAX_CASES {
            return Err("too many SQLite cases");
        }
        cases
            .iter()
            .map(|case| {
                if case.len() != self.parameters.len() {
                    return Err("SQLite parameter count mismatch");
                }
                self.parameters
                    .iter()
                    .zip(case)
                    .map(|(kind, value)| kind.decode(value))
                    .collect()
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn options_are_strict_and_validate_every_parameter_case() {
        let options: Options = serde_json::from_value(json!({"template":"fixture.db","parameters":[{"type":"integer"},{"type":"nullable","items":{"type":"text"}}]})).unwrap();
        assert_eq!(
            options
                .decode_cases(&[vec![json!(1), Value::Null], vec![json!(2), json!("x")]])
                .unwrap()
                .len(),
            2
        );
        assert!(options.decode_cases(&[vec![json!(1)]]).is_err());
        assert!(
            options
                .decode_cases(&[vec![json!(1.0), Value::Null]])
                .is_err()
        );
        assert!(
            serde_json::from_value::<Options>(json!({"template":"fixture.db","writing":true}))
                .is_err()
        );
        assert!(
            serde_json::from_value::<Options>(
                json!({"template":"fixture.db","parameters":[{"type":"integer","extra":true}]})
            )
            .is_err()
        );
        let nested: Options = serde_json::from_value(json!({"template":"fixture.db","parameters":[{"type":"nullable","items":{"type":"nullable","items":{"type":"integer"}}}]})).unwrap();
        assert!(nested.validate().is_err());
        assert!(
            Options {
                template: PathBuf::new(),
                parameters: vec![]
            }
            .validate()
            .is_err()
        );
    }
}
