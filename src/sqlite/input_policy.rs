//! SQLite scalar-domain adapter over the shared deterministic input scheduler.
//!
//! Parameter sets vary within one fixed template; they do not imply database
//! scaling. TEXT is Unicode scalar UTF-8 by definition, so the shared isolated
//! UTF-16-surrogate edge is outside its domain. No generated or caller-supplied
//! value is filtered or silently replaced after it has been emitted.

use crate::error::{Error, ExitCode};
use crate::manifest::{NumberDomain, TypeDescription};
use crate::python::input_policy::{Generation, Policy, SqliteDomain};
use crate::python::inputs::{Budget, Literal};
use super::parameters::{Parameter, ParameterType};

fn unsupported(message: &'static str) -> Error { Error::new(ExitCode::Unsupported, message) }

fn description(parameter: &ParameterType) -> Result<(TypeDescription, SqliteDomain), Error> {
    parameter.validate().map_err(unsupported)?;
    Ok(match parameter {
        ParameterType::Integer {} => (TypeDescription::Number { domain: NumberDomain::Integer }, SqliteDomain::Standard),
        ParameterType::Real {} => (TypeDescription::Number { domain: NumberDomain::Finite }, SqliteDomain::Standard),
        ParameterType::Text {} => (TypeDescription::String { samples: Vec::new(), pattern: None, scale: Some(false) }, SqliteDomain::UnicodeScalar),
        ParameterType::Blob {} => (TypeDescription::Array { items: Box::new(TypeDescription::Number { domain: NumberDomain::Integer }), scale: Some(false), unique_by: Vec::new() }, SqliteDomain::ByteArray),
        ParameterType::Nullable { items } => {
            let (inner, domain) = description(items)?;
            (TypeDescription::Nullable { of: Box::new(inner) }, domain)
        }
    })
}

fn materialize(parameter: &ParameterType, literal: Literal) -> Result<Parameter, Error> {
    match (parameter, literal) {
        (ParameterType::Nullable { .. }, Literal::Null) => Ok(Parameter::Null),
        (ParameterType::Nullable { items }, value) => materialize(items, value),
        (ParameterType::Integer {}, Literal::Integer(value)) => value.parse::<i64>().map(Parameter::Integer).map_err(|_| unsupported("generated SQLite integer is out of range")),
        (ParameterType::Real {}, Literal::Float(bits)) => {
            let value = f64::from_bits(bits);
            if value.is_finite() { Ok(Parameter::Real(value)) } else { Err(unsupported("generated SQLite real is non-finite")) }
        }
        (ParameterType::Text {}, Literal::Text(units)) => String::from_utf16(&units).map(Parameter::Text).map_err(|_| unsupported("generated SQLite text is not Unicode scalar UTF-8")),
        (ParameterType::Blob {}, Literal::Array(values)) => values.into_iter().map(|value| match value {
            Literal::Integer(value) => value.parse::<u8>().map_err(|_| unsupported("generated SQLite byte is out of range")),
            _ => Err(unsupported("generated SQLite blob has a non-byte element")),
        }).collect::<Result<Vec<_>, _>>().map(Parameter::Blob),
        _ => Err(unsupported("generated SQLite parameter has the wrong storage class")),
    }
}

pub(crate) struct SqlitePolicy { parameters: Vec<ParameterType>, shared: Policy }
impl SqlitePolicy {
    pub(crate) fn new(parameters: Vec<ParameterType>, seed: u32) -> Result<Self, Error> {
        if parameters.len() > 64 { return Err(unsupported("too many SQLite generator parameters")); }
        let (types, domains): (Vec<_>, Vec<_>) = parameters.iter().map(description).collect::<Result<Vec<_>, _>>()?.into_iter().unzip();
        Ok(Self { parameters, shared: Policy::new_sqlite(types, seed, &domains)? })
    }
    fn convert(&self, values: Vec<Literal>) -> Result<Vec<Parameter>, Error> {
        if values.len() != self.parameters.len() { return Err(unsupported("generated SQLite parameter count mismatch")); }
        self.parameters.iter().zip(values).map(|(kind, value)| materialize(kind, value)).collect()
    }
    pub(crate) fn coverage_len(&self) -> usize { self.shared.coverage.len() }
    pub(crate) fn generated(&self, request: Generation, budget: &mut Budget) -> Result<Vec<Parameter>, Error> {
        if request.coverage.is_some_and(|index| index >= self.coverage_len()) { return Err(unsupported("SQLite coverage index out of range")); }
        self.convert(self.shared.generated(request, budget)?)
    }
    pub(crate) fn seeded(&self, index: u32, budget: &mut Budget) -> Result<Vec<Parameter>, Error> { self.convert(self.shared.seeded(index, budget)?) }
    pub(crate) fn batch(&self, size_index: usize, size: u32, batch: u32, call: u32, budget: &mut Budget) -> Result<Vec<Parameter>, Error> {
        self.convert(self.shared.batch(size_index, size, batch, call, budget)?)
    }
    /// Extra cases supplement, never replace, all shared edge/coverage/seeded
    /// cases. Each starts from a separately generated base argument vector.
    pub(crate) fn boundary_witnesses(&self, budget: &mut Budget) -> Result<Vec<Vec<Parameter>>, Error> {
        let mut out = Vec::new();
        for (i, kind) in self.parameters.iter().enumerate() {
            let inner = match kind { ParameterType::Nullable { items } => items.as_ref(), _ => kind };
            let values: Vec<Parameter> = match inner {
                ParameterType::Integer {} => vec![Parameter::Integer(i64::MIN), Parameter::Integer(i64::MAX)],
                ParameterType::Real {} => vec![Parameter::Real(f64::MIN), Parameter::Real(f64::MAX), Parameter::Real(f64::MIN_POSITIVE)],
                ParameterType::Text {} => vec![Parameter::Text("\u{d7ff}".into()), Parameter::Text("\u{e000}".into()), Parameter::Text("\u{10ffff}".into())],
                ParameterType::Blob {} => vec![Parameter::Blob(vec![]), Parameter::Blob(vec![0]), Parameter::Blob(vec![255])],
                ParameterType::Nullable { .. } => return Err(unsupported("nested SQLite nullable type")),
            };
            for value in values {
                let mut row = self.generated(Generation { index: out.len() as u32, size: 4, ..Generation::default() }, budget)?;
                row[i] = value;
                out.push(row);
            }
        }
        Ok(out)
    }
}
