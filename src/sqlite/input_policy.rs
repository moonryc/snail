//! SQLite scalar-domain adapter over the shared deterministic input scheduler.
//!
//! Parameter sets vary within one fixed template; they do not imply database
//! scaling. TEXT is Unicode scalar UTF-8 by definition, so the shared isolated
//! UTF-16-surrogate edge is outside its domain. No generated or caller-supplied
//! value is filtered or silently replaced after it has been emitted.

use super::parameters::{Parameter, ParameterType};
use crate::error::{Error, ExitCode};
use crate::manifest::{NumberDomain, TypeDescription};
use crate::python::input_policy::{Generation, Policy, SqliteDomain};
use crate::python::inputs::{Budget, Literal};

fn unsupported(message: &'static str) -> Error {
    Error::new(ExitCode::Unsupported, message)
}

fn description(parameter: &ParameterType) -> Result<(TypeDescription, SqliteDomain), Error> {
    parameter.validate().map_err(unsupported)?;
    Ok(match parameter {
        ParameterType::Integer {} => (
            TypeDescription::Number {
                domain: NumberDomain::Integer,
            },
            SqliteDomain::Standard,
        ),
        ParameterType::Real {} => (
            TypeDescription::Number {
                domain: NumberDomain::Finite,
            },
            SqliteDomain::Standard,
        ),
        ParameterType::Text {} => (
            TypeDescription::String {
                samples: Vec::new(),
                pattern: None,
                scale: Some(false),
            },
            SqliteDomain::UnicodeScalar,
        ),
        ParameterType::Blob {} => (
            TypeDescription::Array {
                items: Box::new(TypeDescription::Number {
                    domain: NumberDomain::Integer,
                }),
                scale: Some(false),
                unique_by: Vec::new(),
            },
            SqliteDomain::ByteArray,
        ),
        ParameterType::Nullable { items } => {
            let (inner, domain) = description(items)?;
            (
                TypeDescription::Nullable {
                    of: Box::new(inner),
                },
                domain,
            )
        }
    })
}

fn materialize(parameter: &ParameterType, literal: Literal) -> Result<Parameter, Error> {
    match (parameter, literal) {
        (ParameterType::Nullable { .. }, Literal::Null) => Ok(Parameter::Null),
        (ParameterType::Nullable { items }, value) => materialize(items, value),
        (ParameterType::Integer {}, Literal::Integer(value)) => value
            .parse::<i64>()
            .map(Parameter::Integer)
            .map_err(|_| unsupported("generated SQLite integer is out of range")),
        (ParameterType::Real {}, Literal::Float(bits)) => {
            let value = f64::from_bits(bits);
            if value.is_finite() {
                Ok(Parameter::Real(value))
            } else {
                Err(unsupported("generated SQLite real is non-finite"))
            }
        }
        (ParameterType::Text {}, Literal::Text(units)) => String::from_utf16(&units)
            .map(Parameter::Text)
            .map_err(|_| unsupported("generated SQLite text is not Unicode scalar UTF-8")),
        (ParameterType::Blob {}, Literal::Array(values)) => values
            .into_iter()
            .map(|value| match value {
                Literal::Integer(value) => value
                    .parse::<u8>()
                    .map_err(|_| unsupported("generated SQLite byte is out of range")),
                _ => Err(unsupported("generated SQLite blob has a non-byte element")),
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Parameter::Blob),
        _ => Err(unsupported(
            "generated SQLite parameter has the wrong storage class",
        )),
    }
}

pub(crate) struct SqlitePolicy {
    parameters: Vec<ParameterType>,
    shared: Policy,
}
impl SqlitePolicy {
    pub(crate) fn new(parameters: Vec<ParameterType>, seed: u32) -> Result<Self, Error> {
        if parameters.len() > 64 {
            return Err(unsupported("too many SQLite generator parameters"));
        }
        let (types, domains): (Vec<_>, Vec<_>) = parameters
            .iter()
            .map(description)
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .unzip();
        Ok(Self {
            parameters,
            shared: Policy::new_sqlite(types, seed, &domains)?,
        })
    }
    fn convert(&self, values: Vec<Literal>) -> Result<Vec<Parameter>, Error> {
        if values.len() != self.parameters.len() {
            return Err(unsupported("generated SQLite parameter count mismatch"));
        }
        self.parameters
            .iter()
            .zip(values)
            .map(|(kind, value)| materialize(kind, value))
            .collect()
    }
    /// Generator types and scaling metadata as reported by the shared policy.
    /// SQLite measures one fixed template, so the status is always unscaled.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) fn types(&self) -> serde_json::Value {
        serde_json::json!(self.shared.types())
    }
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) fn scaling(&self) -> serde_json::Value {
        let mut scaling = self.shared.scaling();
        scaling["status"] = "unscaled".into();
        scaling["template"] = "fixed".into();
        scaling["memo_sensitive"] = self.shared.memo_sensitive().into();
        scaling
    }
    pub(crate) fn coverage_len(&self) -> usize {
        self.shared.coverage.len()
    }
    pub(crate) fn generated(
        &self,
        request: Generation,
        budget: &mut Budget,
    ) -> Result<Vec<Parameter>, Error> {
        if request
            .coverage
            .is_some_and(|index| index >= self.coverage_len())
        {
            return Err(unsupported("SQLite coverage index out of range"));
        }
        self.convert(self.shared.generated(request, budget)?)
    }
    pub(crate) fn seeded(&self, index: u32, budget: &mut Budget) -> Result<Vec<Parameter>, Error> {
        self.convert(self.shared.seeded(index, budget)?)
    }
    pub(crate) fn batch(
        &self,
        size_index: usize,
        size: u32,
        batch: u32,
        call: u32,
        budget: &mut Budget,
    ) -> Result<Vec<Parameter>, Error> {
        self.convert(self.shared.batch(size_index, size, batch, call, budget)?)
    }
    /// Extra cases supplement, never replace, all shared edge/coverage/seeded
    /// cases. Each starts from a separately generated base argument vector.
    pub(crate) fn boundary_witnesses(
        &self,
        budget: &mut Budget,
    ) -> Result<Vec<Vec<Parameter>>, Error> {
        let mut out = Vec::new();
        for (i, kind) in self.parameters.iter().enumerate() {
            let inner = match kind {
                ParameterType::Nullable { items } => items.as_ref(),
                _ => kind,
            };
            let values: Vec<Parameter> = match inner {
                ParameterType::Integer {} => {
                    vec![Parameter::Integer(i64::MIN), Parameter::Integer(i64::MAX)]
                }
                ParameterType::Real {} => vec![
                    Parameter::Real(f64::MIN),
                    Parameter::Real(f64::MAX),
                    Parameter::Real(f64::MIN_POSITIVE),
                ],
                ParameterType::Text {} => vec![
                    Parameter::Text("\u{d7ff}".into()),
                    Parameter::Text("\u{e000}".into()),
                    Parameter::Text("\u{10ffff}".into()),
                ],
                ParameterType::Blob {} => vec![
                    Parameter::Blob(vec![]),
                    Parameter::Blob(vec![0]),
                    Parameter::Blob(vec![255]),
                ],
                ParameterType::Nullable { .. } => {
                    return Err(unsupported("nested SQLite nullable type"));
                }
            };
            for value in values {
                // Charge each additional witness conservatively, including its
                // replacement storage; no shared input budget is increased.
                let extra = match &value {
                    Parameter::Text(v) => v.len().saturating_mul(2),
                    Parameter::Blob(v) => v.len(),
                    _ => 8,
                };
                budget.charge(32usize.saturating_add(extra))?;
                let mut row = self.generated(
                    Generation {
                        index: out.len() as u32,
                        size: 4,
                        ..Generation::default()
                    },
                    budget,
                )?;
                row[i] = value;
                out.push(row);
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn kinds() -> Vec<ParameterType> {
        vec![
            ParameterType::Integer {},
            ParameterType::Real {},
            ParameterType::Text {},
            ParameterType::Blob {},
            ParameterType::Nullable {
                items: Box::new(ParameterType::Text {}),
            },
        ]
    }

    #[test]
    fn declared_scalar_and_byte_domains_keep_shared_schedule() {
        let a = SqlitePolicy::new(kinds(), 17).unwrap();
        let b = SqlitePolicy::new(kinds(), 17).unwrap();
        let mut a_budget = Budget::default();
        let mut b_budget = Budget::default();
        let mut bytes = BTreeSet::new();
        let mut nulls = false;
        for i in 0..96 {
            let request = Generation {
                index: i,
                size: 7,
                edge: i % 2 == 0,
                ordinal: i,
                ..Generation::default()
            };
            let row = a.generated(request, &mut a_budget).unwrap();
            let same = b.generated(request, &mut b_budget).unwrap();
            assert_eq!(row, same);
            assert!(matches!(row[0], Parameter::Integer(_)));
            assert!(matches!(row[1], Parameter::Real(v) if v.is_finite()));
            assert!(matches!(row[2], Parameter::Text(_)));
            if let Parameter::Blob(blob) = &row[3] {
                bytes.extend(blob.iter().copied());
            } else {
                panic!("wrong blob type");
            }
            nulls |= matches!(row[4], Parameter::Null);
        }
        assert!(bytes.len() >= 16, "seeded byte coverage is too narrow");
        assert!(nulls);
        for i in 0..a.coverage_len() {
            a.generated(
                Generation {
                    coverage: Some(i),
                    size: 4,
                    ..Generation::default()
                },
                &mut a_budget,
            )
            .unwrap();
        }
        assert!(
            a.generated(
                Generation {
                    coverage: Some(a.coverage_len()),
                    ..Generation::default()
                },
                &mut a_budget
            )
            .is_err()
        );
        assert_eq!(
            a.seeded(4, &mut a_budget).unwrap(),
            b.seeded(4, &mut b_budget).unwrap()
        );
        assert_eq!(
            a.batch(0, 4, 3, 7, &mut a_budget).unwrap(),
            b.batch(0, 4, 3, 7, &mut b_budget).unwrap()
        );
    }

    #[test]
    fn boundary_witnesses_are_additive_and_exact() {
        let policy = SqlitePolicy::new(kinds(), 123).unwrap();
        let mut budget = Budget::default();
        let rows = policy.boundary_witnesses(&mut budget).unwrap();
        assert!(rows.iter().any(|r| r[0] == Parameter::Integer(i64::MIN)));
        assert!(rows.iter().any(|r| r[0] == Parameter::Integer(i64::MAX)));
        assert!(rows.iter().any(|r| r[3] == Parameter::Blob(vec![])));
        assert!(rows.iter().any(|r| r[3] == Parameter::Blob(vec![0])));
        assert!(rows.iter().any(|r| r[3] == Parameter::Blob(vec![255])));
        assert!(
            rows.iter()
                .any(|r| r[2] == Parameter::Text("\u{10ffff}".into()))
        );
        assert!(materialize(&ParameterType::Real {}, Literal::Float(f64::NAN.to_bits())).is_err());
        assert!(materialize(&ParameterType::Text {}, Literal::Text(vec![0xd800])).is_err());
        assert!(
            materialize(
                &ParameterType::Blob {},
                Literal::Array(vec![Literal::Integer("256".into())])
            )
            .is_err()
        );
        assert!(
            matches!(materialize(&ParameterType::Real {}, Literal::Float((-0.0f64).to_bits())), Ok(Parameter::Real(v)) if v.to_bits() == (-0.0f64).to_bits())
        );
    }
}
