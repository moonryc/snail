//! Private owned-worker functional execution. Public sampling/controller
//! integration must independently validate every result and parent wall clock.
use super::*;
use crate::sqlite::parameters::ParameterType;
use crate::sqlite::result::Fingerprint;
use std::time::Instant;

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Execution {
    sql: String,
    parameters: Vec<ParameterType>,
    cases: Vec<Vec<serde_json::Value>>,
    ordered: bool,
}
impl Execution {
    pub(super) fn validate(&self) -> Result<(), Error> {
        if self.sql.is_empty()
            || self.sql.len() > crate::sqlite::resources::MAX_SQL_BYTES as usize
            || self.cases.is_empty()
            || self.cases.len() > 256
            || self.parameters.len() > 64
        {
            return Err(Error::invalid("invalid SQLite execution request bounds"));
        }
        Ok(())
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Outcome {
    pub fingerprint: Fingerprint,
    pub body_ns: u64,
}
#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Executed {
    pub snapshot_digest: [u8; 32],
    pub ordered: bool,
    pub outcomes: Vec<Outcome>,
    pub total_ns: u64,
}

pub(super) fn execute<'a>(
    ready: &'a crate::sqlite::boundary::Ready<'a>,
    role: &WorkerRole,
    request: &Execution,
) -> Result<Executed, Error> {
    let started = Instant::now();
    request.validate()?;
    let options = crate::sqlite::options::Options {
        template: ready.snapshot().path().to_path_buf(),
        parameters: request.parameters.clone(),
    };
    let cases = options.decode_cases(&request.cases).map_err(unsupported)?;
    let connection = crate::sqlite::connection::Connection::open(ready).map_err(unavailable)?;
    let result = (|| {
        role.recheck()?;
        let schema =
            crate::sqlite::admission::verified_schema(connection.catalog().map_err(unavailable)?)
                .map_err(unsupported)?;
        let stamp = ready.snapshot().revalidated_stamp().map_err(unsupported)?;
        if !schema.matches_image(&stamp) {
            return Err(unsupported("SQLite schema image changed"));
        }
        let facts =
            crate::sqlite::admission::analyze(&request.sql, &schema).map_err(unsupported)?;
        let mut prepared: crate::sqlite::connection::Prepared<'_, '_> = connection
            .prepare(
                &request.sql,
                &schema,
                facts,
                request.parameters.len(),
                request.ordered,
            )
            .map_err(unsupported)?;
        let result = (|| {
            let mut outcomes = Vec::with_capacity(cases.len());
            let ordered = prepared.ordered();
            let mut batch = prepared.batch().map_err(unavailable)?;
            for case in &cases {
                role.recheck()?;
                let invocation = batch.run(case).map_err(unavailable)?;
                let body_ns = u64::try_from(invocation.elapsed.as_nanos())
                    .map_err(|_| unavailable("invalid SQLite invocation clock"))?;
                if body_ns == 0 {
                    return Err(unavailable("invalid SQLite invocation clock"));
                }
                // Full native materialization/reset/clear is already timed.
                // Canonicalization and drops remain inside the independent
                // worker/parent wall, never an uncharged candidate speedup.
                let fingerprint = invocation
                    .result
                    .fingerprint(ordered)
                    .map_err(unavailable)?;
                outcomes.push(Outcome {
                    fingerprint,
                    body_ns,
                });
            }
            batch.finish().map_err(unavailable)?;
            role.recheck()?;
            Ok(Executed {
                snapshot_digest: stamp.digest,
                ordered,
                outcomes,
                total_ns: 0,
            })
        })();
        let finalized = prepared.finish().map_err(unavailable);
        match (result, finalized) {
            (Err(error), _) => Err(error),
            (Ok(_), Err(error)) => Err(error),
            (Ok(reply), Ok(())) => Ok(reply),
        }
    })();
    let closed = connection.close().map_err(unavailable);
    role.recheck()?;
    let mut reply = match (result, closed) {
        (Err(error), _) => return Err(error),
        (Ok(_), Err(error)) => return Err(error),
        (Ok(reply), Ok(())) => reply,
    };
    reply.total_ns = u64::try_from(started.elapsed().as_nanos())
        .map_err(|_| unavailable("invalid SQLite worker clock"))?;
    if reply
        .outcomes
        .iter()
        .try_fold(0u64, |sum, result| sum.checked_add(result.body_ns))
        .is_none_or(|sum| sum > reply.total_ns)
    {
        return Err(unavailable("invalid SQLite aggregate invocation clock"));
    }
    Ok(reply)
}
