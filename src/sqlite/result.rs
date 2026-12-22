//! Typed result comparison. The native materializer must enforce limits while
//! collecting rows, not only when it eventually calls this module.

use std::cmp::Ordering;

const MAX_ROWS: usize = 200_000;
const MAX_RESULT_BYTES: usize = 32 * 1024 * 1024;

/// Storage classes are intentionally not coerced across kinds.
#[derive(Clone, Debug)]
pub enum Cell {
    Null,
    Integer(i64),
    Real(f64),
    Text(Vec<u8>),
    Blob(Vec<u8>),
}

#[derive(Clone, Debug)]
pub struct ResultSet {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Cell>>,
}

impl Cell {
    fn tag(&self) -> u8 {
        match self {
            Self::Null => 0,
            Self::Integer(_) => 1,
            Self::Real(_) => 2,
            Self::Text(_) => 3,
            Self::Blob(_) => 4,
        }
    }

    fn cmp_exact(&self, other: &Self) -> Ordering {
        self.tag()
            .cmp(&other.tag())
            .then_with(|| match (self, other) {
                (Self::Null, Self::Null) => Ordering::Equal,
                (Self::Integer(a), Self::Integer(b)) => a.cmp(b),
                (Self::Real(a), Self::Real(b)) => a.to_bits().cmp(&b.to_bits()),
                (Self::Text(a), Self::Text(b)) | (Self::Blob(a), Self::Blob(b)) => a.cmp(b),
                _ => Ordering::Equal,
            })
    }
}

fn row_cmp(a: &[Cell], b: &[Cell]) -> Ordering {
    for (left, right) in a.iter().zip(b) {
        let cmp = left.cmp_exact(right);
        if cmp != Ordering::Equal {
            return cmp;
        }
    }
    a.len().cmp(&b.len())
}

impl ResultSet {
    fn validate(&self) -> Result<(), &'static str> {
        if self.rows.len() > MAX_ROWS {
            return Err("SQLite result row limit exceeded");
        }
        let mut bytes = 0usize;
        let mut add = |n: usize| {
            bytes = bytes
                .checked_add(n)
                .ok_or("SQLite result byte limit exceeded")?;
            if bytes > MAX_RESULT_BYTES {
                Err("SQLite result byte limit exceeded")
            } else {
                Ok(())
            }
        };
        for column in &self.columns {
            add(1)?;
            add(column.len())?;
        }
        for row in &self.rows {
            add(1)?;
            if row.len() != self.columns.len() {
                return Err("SQLite row column count mismatch");
            }
            for cell in row {
                add(1)?;
                match cell {
                    Cell::Null => (),
                    Cell::Integer(_) => add(8)?,
                    Cell::Real(value) if value.is_finite() => add(8)?,
                    Cell::Real(_) => return Err("non-finite SQLite result"),
                    Cell::Text(value) | Cell::Blob(value) => add(value.len())?,
                }
            }
        }
        Ok(())
    }
}

/// Compare complete validated results. `ordered` is allowed only after the
/// caller has proven the design's ordering and conservative tie conditions.
pub fn equivalent(
    original: &ResultSet,
    candidate: &ResultSet,
    ordered: bool,
) -> Result<bool, &'static str> {
    original.validate()?;
    candidate.validate()?;
    if original.columns != candidate.columns || original.rows.len() != candidate.rows.len() {
        return Ok(false);
    }
    if ordered {
        return Ok(original
            .rows
            .iter()
            .zip(&candidate.rows)
            .all(|(a, b)| row_cmp(a, b) == Ordering::Equal));
    }
    let mut left: Vec<_> = original.rows.iter().map(Vec::as_slice).collect();
    let mut right: Vec<_> = candidate.rows.iter().map(Vec::as_slice).collect();
    left.sort_unstable_by(|a, b| row_cmp(a, b));
    right.sort_unstable_by(|a, b| row_cmp(a, b));
    Ok(left
        .iter()
        .zip(right)
        .all(|(a, b)| row_cmp(a, b) == Ordering::Equal))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn result(rows: Vec<Vec<Cell>>) -> ResultSet {
        ResultSet {
            columns: vec!["value".into()],
            rows,
        }
    }
    #[test]
    fn ordering_duplicates_and_storage_classes() {
        let a = result(vec![
            vec![Cell::Integer(1)],
            vec![Cell::Integer(1)],
            vec![Cell::Integer(2)],
        ]);
        let b = result(vec![
            vec![Cell::Integer(2)],
            vec![Cell::Integer(1)],
            vec![Cell::Integer(1)],
        ]);
        let c = result(vec![
            vec![Cell::Integer(2)],
            vec![Cell::Integer(2)],
            vec![Cell::Integer(1)],
        ]);
        assert_eq!(equivalent(&a, &b, false), Ok(true));
        assert_eq!(equivalent(&a, &b, true), Ok(false));
        assert_eq!(equivalent(&a, &c, false), Ok(false));
        assert_eq!(
            equivalent(
                &result(vec![vec![Cell::Integer(1)]]),
                &result(vec![vec![Cell::Real(1.0)]]),
                false
            ),
            Ok(false)
        );
        assert_eq!(
            equivalent(
                &result(vec![vec![Cell::Text(vec![0])]]),
                &result(vec![vec![Cell::Blob(vec![0])]]),
                false
            ),
            Ok(false)
        );
        assert_eq!(
            equivalent(
                &result(vec![vec![Cell::Real(0.0)]]),
                &result(vec![vec![Cell::Real(-0.0)]]),
                false
            ),
            Ok(false)
        );
    }
    #[test]
    fn rejects_invalid_and_checks_column_identity() {
        let good = result(vec![vec![Cell::Null]]);
        assert!(equivalent(&good, &result(vec![vec![Cell::Real(f64::NAN)]]), false).is_err());
        assert!(equivalent(&good, &result(vec![vec![]]), false).is_err());
        let mut renamed = good.clone();
        renamed.columns[0] = "other".into();
        assert_eq!(equivalent(&good, &renamed, true), Ok(false));
    }
}
