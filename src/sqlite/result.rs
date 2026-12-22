//! Typed result comparison. The native materializer must enforce limits while
//! collecting rows, not only when it eventually calls this module.

use sha2::{Digest, Sha256};
use std::cmp::Ordering;

use super::resources::{MAX_RESULT_BYTES, MAX_RESULT_ROWS};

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

/// Compact typed outcome identity for the private worker protocol. Floating
/// values enter the canonical encoding as bits, never lossy JSON numbers.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Fingerprint {
    pub digest: [u8; 32],
    pub rows: usize,
    pub columns: usize,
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
    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        if self.rows.len() > MAX_RESULT_ROWS {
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

impl ResultSet {
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) fn fingerprint(&self, ordered: bool) -> Result<Fingerprint, &'static str> {
        self.validate()?;
        let mut hash = Sha256::new();
        hash.update(b"snail-sqlite-result-v1");
        hash.update([u8::from(ordered)]);
        hash.update((self.columns.len() as u64).to_le_bytes());
        for column in &self.columns {
            hash.update((column.len() as u64).to_le_bytes());
            hash.update(column.as_bytes());
        }
        hash.update((self.rows.len() as u64).to_le_bytes());
        let mut rows: Vec<_> = self.rows.iter().map(Vec::as_slice).collect();
        if !ordered {
            rows.sort_unstable_by(|left, right| row_cmp(left, right));
        }
        for row in rows {
            for cell in row {
                hash.update([cell.tag()]);
                match cell {
                    Cell::Null => (),
                    Cell::Integer(value) => hash.update(value.to_le_bytes()),
                    Cell::Real(value) => hash.update(value.to_bits().to_le_bytes()),
                    Cell::Text(bytes) | Cell::Blob(bytes) => {
                        hash.update((bytes.len() as u64).to_le_bytes());
                        hash.update(bytes);
                    }
                }
            }
        }
        Ok(Fingerprint {
            digest: hash.finalize().into(),
            rows: self.rows.len(),
            columns: self.columns.len(),
        })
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
    fn fingerprints_preserve_bits_types_duplicates_names_and_row_policy() {
        let left = result(vec![
            vec![Cell::Real(-0.0)],
            vec![Cell::Integer(i64::MAX)],
            vec![Cell::Integer(i64::MAX)],
        ]);
        let swapped = result(vec![
            vec![Cell::Integer(i64::MAX)],
            vec![Cell::Real(-0.0)],
            vec![Cell::Integer(i64::MAX)],
        ]);
        assert_eq!(left.fingerprint(false), swapped.fingerprint(false));
        assert_ne!(left.fingerprint(true), swapped.fingerprint(true));
        for other in [
            result(vec![vec![Cell::Real(0.0)]]),
            result(vec![vec![Cell::Integer(0)]]),
            result(vec![vec![Cell::Text(vec![0])]]),
            result(vec![vec![Cell::Blob(vec![0])]]),
        ] {
            assert_ne!(left.fingerprint(false), other.fingerprint(false));
        }
        assert_ne!(
            result(vec![vec![Cell::Real(-0.0)]]).fingerprint(false),
            result(vec![vec![Cell::Real(0.0)]]).fingerprint(false)
        );
        assert_ne!(
            result(vec![vec![Cell::Text(vec![0])]]).fingerprint(false),
            result(vec![vec![Cell::Blob(vec![0])]]).fingerprint(false)
        );
        assert_ne!(
            left.fingerprint(false),
            result(vec![vec![Cell::Real(-0.0)], vec![Cell::Integer(i64::MAX)]]).fingerprint(false)
        );
        let mut renamed = left.clone();
        renamed.columns[0] = "renamed".into();
        assert_ne!(left.fingerprint(false), renamed.fingerprint(false));
        assert!(
            result(vec![vec![Cell::Real(f64::INFINITY)]])
                .fingerprint(false)
                .is_err()
        );
        assert!(
            result(vec![vec![Cell::Real(f64::NAN)]])
                .fingerprint(false)
                .is_err()
        );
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
