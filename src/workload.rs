//! Independent real-input sets supplement, rather than replace, generation.
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::Mode;
use crate::cache::{Context, Options};
use crate::error::Error;
use crate::manifest::{ParsedManifest, TestCase, Thresholds, Workload};
use crate::report::{Measurements, Report};
use crate::selection::{self, Decision, Evaluation};

pub(crate) fn validate(sets: &[Workload]) -> Result<(), Error> {
    let mut names = std::collections::HashSet::new();
    if sets.len() > 8 {
        return Err(Error::invalid("workload supports at most 8 named sets"));
    }
    for set in sets {
        if set.name.is_empty()
            || set.name.len() > 64
            || set.name == "generated"
            || !set
                .name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
            || !names.insert(&set.name)
            || set.cases.is_empty()
            || set.cases.len() > 128
            || set.cases.iter().any(|c| c.args.len() > 64)
            || serde_json::to_vec(&set.cases).unwrap().len() > 1024 * 1024
        {
            return Err(Error::invalid(
                "workload requires unique names (1..64 ASCII letters/digits/_/-, not generated), 1..128 cases, <=64 args per case, <=1 MiB of cases per set",
            ));
        }
    }
    Ok(())
}

/// Every timed batch covers the entire set an equal number of times. In
/// particular, a slow baseline cannot calibrate away the later real cases.
#[derive(Clone, Copy)]
pub(crate) struct Batch {
    quantum: usize,
    max_cycles: usize,
}
impl Batch {
    pub(crate) fn new(cases: &[TestCase]) -> Self {
        let quantum = cases.len().max(1);
        let bytes = serde_json::to_vec(cases)
            .unwrap()
            .len()
            .saturating_mul(16)
            .max(1);
        Self {
            quantum,
            max_cycles: ((16 * 1024 * 1024 / bytes).max(1)).min((65_536 / quantum).max(1)),
        }
    }
    pub(crate) fn iterations(self, requested: usize) -> usize {
        requested.div_ceil(self.quantum).clamp(1, self.max_cycles) * self.quantum
    }
}

#[derive(Serialize)]
pub struct InputSetReport {
    pub name: String,
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub case_count: Option<usize>,
    pub decision: Decision,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pre_run_estimate: Option<crate::report::PreRunEstimate>,
    pub original_measurements: Measurements,
    pub candidates: Vec<SetCandidate>,
    pub module_graph_hash: Option<String>,
    pub detected_node: Option<String>,
    pub detected_postgres: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub python_context_hash: Option<String>,
}
#[derive(Serialize)]
pub struct SetCandidate {
    pub id: String,
    pub code_hash: String,
    pub status: &'static str,
    pub qualified: bool,
    pub measurements: Measurements,
    pub reason: Option<String>,
    pub not_selected_reason: Option<String>,
}
impl InputSetReport {
    fn capture(
        name: &str,
        kind: &'static str,
        case_count: Option<usize>,
        report: &Report<'_>,
        thresholds: Thresholds,
        mode: Mode,
        initial_hashes: &[String],
    ) -> Self {
        Self {
            name: name.to_owned(),
            kind,
            case_count,
            decision: report.decision.clone(),
            pre_run_estimate: report.pre_run_estimate.clone(),
            original_measurements: report.original_measurements.clone(),
            candidates: report
                .candidates
                .iter()
                .enumerate()
                .map(|(index, c)| {
                    let passed = matches!(c.status, "passed" | "winner")
                        && c.selection_ineligible_reason.is_none()
                        && c.measurements.post_timing_checks_passed
                        && report.original_measurements.post_timing_checks_passed;
                    let qualifies =
                        |baseline: &[selection::Timing], timings: &[selection::Timing]| {
                            selection::select(
                                baseline,
                                &[Evaluation {
                                    id: c.id.to_owned(),
                                    passed,
                                    timings: timings.to_vec(),
                                }],
                                thresholds,
                                mode,
                            )
                            .winner
                                == c.id
                        };
                    let qualified = qualifies(
                        &report.original_measurements.timings_per_size,
                        &c.measurements.timings_per_size,
                    ) && (report.python.is_none() && report.sqlite.is_none()
                        || crate::execution::native_wall_qualifies(
                            &report.original_measurements.parent_wall_timings_per_size,
                            &Evaluation {
                                id: c.id.to_owned(),
                                passed,
                                timings: c.measurements.parent_wall_timings_per_size.clone(),
                            },
                            thresholds,
                            mode,
                        ));
                    SetCandidate {
                        id: c.id.to_owned(),
                        code_hash: c
                            .formatting
                            .and_then(|f| f.output_hash.as_ref())
                            .cloned()
                            .unwrap_or_else(|| initial_hashes[index].clone()),
                        status: c.status,
                        qualified,
                        measurements: c.measurements.clone(),
                        reason: c.reason.clone(),
                        not_selected_reason: c.not_selected_reason.clone(),
                    }
                })
                .collect(),
            module_graph_hash: report.packages.module_graph_hash.clone(),
            detected_node: report.runtime_versions.detected_node.clone(),
            detected_postgres: report.runtime_versions.detected_postgres.clone(),
            python_context_hash: report
                .python
                .as_ref()
                .or(report.sqlite.as_ref())
                .map(|info| {
                    format!(
                        "{:x}",
                        Sha256::digest(
                            crate::json_input::canonical(info, true)
                                .expect("serializable Python context")
                        )
                    )
                }),
        }
    }
    fn same_context(&self, other: &Self) -> bool {
        self.module_graph_hash == other.module_graph_hash
            && self.detected_node == other.detected_node
            && self.detected_postgres == other.detected_postgres
            && self.python_context_hash == other.python_context_hash
    }
}

pub(crate) fn activate(
    base: &ParsedManifest,
    workload: &Workload,
) -> Result<ParsedManifest, Error> {
    let mut parsed = base.clone();
    parsed.active_workload = true;
    parsed.manifest.inputs.cases = workload.cases.clone();
    parsed.manifest.inputs.must_differ = None;
    parsed.manifest.workload.clear();
    if let Some(pg) = &mut parsed.manifest.postgres {
        // Reuse the ordinary typed case validator before installing the one
        // fixed workload point. External SQL manifests still require 3 scales.
        pg.validate(&parsed.manifest.inputs)?;
        pg.scales = vec![crate::sql::Scale {
            size: workload.cases.len() as u64,
            args: workload.cases[0].args.clone(),
            jitter: vec![0; pg.parameters.len()],
        }];
        pg.active_workload = Some(workload.cases.iter().map(|c| c.args.clone()).collect());
    } else if parsed.manifest.language != "sqlite" {
        parsed.manifest.inputs.generated_sizes = Some(vec![workload.cases.len() as u64]);
    }
    parsed.hash = format!(
        "{:x}",
        Sha256::digest(
            crate::json_input::canonical(
                &serde_json::json!({"generated_manifest":base.hash,"workload":workload}),
                matches!(base.manifest.language.as_str(), "python" | "sqlite")
            )
            .unwrap()
        )
    );
    Ok(parsed)
}
fn one<'a>(
    parsed: &'a mut ParsedManifest,
    mode: Mode,
    url: Option<&str>,
    options: crate::sql::RunOptions,
    context: &Context<'_>,
) -> Result<Report<'a>, Error> {
    if parsed.manifest.language == "sql" {
        crate::sql::evaluate_cached(parsed, mode, url, options, Some(context))
    } else {
        crate::execution::evaluate_cached(parsed, mode, context.workspace, Some(context))
    }
}

pub fn evaluate_cached<'a>(
    parsed: &'a mut ParsedManifest,
    mode: Mode,
    url: Option<&str>,
    options: crate::sql::RunOptions,
    context: &Context<'_>,
) -> Result<Report<'a>, Error> {
    let base = (!parsed.manifest.workload.is_empty()).then(|| parsed.clone());
    let run_context = Context {
        workspace: context.workspace,
        options: Options {
            disabled: context.options.disabled || base.is_some(),
            ..context.options
        },
        start: context.start,
    };
    if base.is_some() {
        context
            .workspace
            .protect_workload_outputs(None, &parsed.code_files)?;
    }
    let mut report = one(parsed, mode, url, options, &run_context)?;
    let Some(base) = base else {
        return Ok(report);
    };
    let initial_hashes: Vec<String> = base
        .manifest
        .candidates
        .iter()
        .map(|c| format!("{:x}", Sha256::digest(c.code.as_bytes())))
        .collect();
    let mut sets = vec![InputSetReport::capture(
        "generated",
        "generated",
        None,
        &report,
        base.manifest.thresholds,
        mode,
        &initial_hashes,
    )];
    let is_preflight_stop = |decision: &Decision| {
        matches!(
            decision.reason.as_str(),
            "original_not_repeatable" | "estimated_runtime_exceeded"
        )
    };
    if is_preflight_stop(&report.decision) {
        report.input_sets = sets;
        return Ok(report);
    }
    let mut same_context = true;
    for (index, workload) in base.manifest.workload.iter().enumerate() {
        let mut active = activate(&base, workload)?;
        let workspace = context.workspace.workload_workspace(index)?;
        let context = Context {
            workspace: &workspace,
            options: run_context.options,
            start: run_context.start,
        };
        let measured = if std::time::Instant::now() >= context.deadline(mode) {
            Report::budget_reached(&active, mode, "workload set")
        } else {
            one(&mut active, mode, url, options, &context)?
        };
        let captured = InputSetReport::capture(
            &workload.name,
            "workload",
            Some(workload.cases.len()),
            &measured,
            base.manifest.thresholds,
            mode,
            &initial_hashes,
        );
        if captured.original_measurements.post_timing_checks_passed {
            same_context &= sets[0].same_context(&captured);
        }
        report.quick_budget_reached |= measured.quick_budget_reached;
        let stop = is_preflight_stop(&captured.decision);
        sets.push(captured);
        if stop {
            report.decision = measured.decision.clone();
            if let Some(guidance) = &mut report.decision.guidance {
                *guidance = format!("input set {}: {guidance}", workload.name);
            }
            for candidate in &mut report.candidates {
                if candidate.status == "winner" {
                    candidate.status = "passed";
                }
                candidate.not_selected_reason = Some(report.decision.reason.clone());
            }
            report.input_sets = sets;
            return Ok(report);
        }
    }
    let evaluations: Vec<_> = report
        .candidates
        .iter_mut()
        .enumerate()
        .map(|(i, c)| {
            if c.status == "winner" {
                c.status = "passed";
            }
            let same_code = sets[1..]
                .iter()
                .all(|s| s.candidates[i].code_hash == sets[0].candidates[i].code_hash);
            let real_qualified =
                same_context && same_code && sets[1..].iter().all(|s| s.candidates[i].qualified);
            c.workload_qualified = Some(real_qualified);
            if !real_qualified && matches!(c.status, "passed" | "winner") {
                c.not_selected_reason = Some(if let Some(reason) = c.selection_ineligible_reason {
                    reason.to_owned()
                } else if !same_context {
                    "input context changed between sets".to_owned()
                } else if !same_code {
                    "candidate code changed between input sets".to_owned()
                } else {
                    format!(
                        "does not win workload sets: {}",
                        sets[1..]
                            .iter()
                            .filter(|s| !s.candidates[i].qualified)
                            .map(|s| s.name.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                });
            }
            Evaluation {
                id: c.id.to_owned(),
                passed: sets[0].candidates[i].qualified && real_qualified,
                timings: c.measurements.timings_per_size.clone(),
            }
        })
        .collect();
    report.decision = selection::select(
        &report.original_measurements.timings_per_size,
        &evaluations,
        base.manifest.thresholds,
        mode,
    );
    if report.decision.winner == "original" {
        report.decision = if let Some(set) = sets
            .iter()
            .find(|s| !s.original_measurements.post_timing_checks_passed)
        {
            let mut decision =
                Decision::original(&format!("input set {}: {}", set.name, set.decision.reason));
            decision.guidance = set
                .decision
                .guidance
                .as_ref()
                .map(|g| format!("input set {}: {g}", set.name));
            decision
        } else {
            Decision::original(if same_context {
                "no candidate wins generated inputs and every workload set"
            } else {
                "input context changed between sets: original retained"
            })
        };
    } else if let Some(c) = report
        .candidates
        .iter_mut()
        .find(|c| c.id == report.decision.winner)
    {
        c.status = "winner";
        c.not_selected_reason = None;
    }
    report.input_sets = sets;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_input_sets_preserve_parent_wall_and_runtime_qualification() {
        use crate::selection::{ConfidenceRange, Timing};
        let parsed=crate::manifest::parse(br#"{"version":1,"language":"js","original":{"code":"function f(){return 0}","entry":"f"},"candidates":[{"id":"alternative","code":"function f(){return 0}","source":"agent"}],"inputs":{"cases":[{"args":[]}]}}"#).unwrap();
        let mut report = Report::step1(&parsed, Mode::Precise);
        let timing = |value| Timing {
            samples: 128,
            size: 1000,
            median_us: value,
            confidence_us: ConfidenceRange {
                lower: value,
                upper: value,
            },
        };
        report.python = Some(serde_json::json!({"runtime":"first"}));
        report.original_measurements.post_timing_checks_passed = true;
        report.original_measurements.timings_per_size = vec![timing(100.0)];
        report.original_measurements.parent_wall_timings_per_size = vec![timing(120.0)];
        report.candidates[0].status = "passed";
        report.candidates[0].measurements.post_timing_checks_passed = true;
        report.candidates[0].measurements.timings_per_size = vec![timing(50.0)];
        report.candidates[0]
            .measurements
            .parent_wall_timings_per_size = vec![timing(125.0)];
        let hashes = vec!["declaration".into()];
        let capture = |report: &Report<'_>| {
            InputSetReport::capture(
                "generated",
                "generated",
                None,
                report,
                parsed.manifest.thresholds,
                Mode::Precise,
                &hashes,
            )
        };
        assert!(!capture(&report).candidates[0].qualified);
        // SQLite is native too: a body-clock win cannot override a wall-clock loss.
        report.sqlite = report.python.take();
        assert!(!capture(&report).candidates[0].qualified);
        // Non-native workloads do not use the native parent-wall gate.
        let sqlite = report.sqlite.take();
        assert!(capture(&report).candidates[0].qualified);
        report.sqlite = sqlite;
        report.candidates[0]
            .measurements
            .parent_wall_timings_per_size = vec![timing(70.0)];
        let first = capture(&report);
        assert!(first.candidates[0].qualified);
        assert!(first.same_context(&capture(&report)));
        report.candidates[0].selection_ineligible_reason = Some("identical to original");
        assert!(!capture(&report).candidates[0].qualified);
        assert_eq!(report.candidates[0].status, "passed");
        report.sqlite = Some(serde_json::json!({"runtime":"second"}));
        assert!(!first.same_context(&capture(&report)));
    }
    #[test]
    fn workload_cannot_qualify_against_original_with_failed_finish() {
        use crate::selection::{ConfidenceRange, Timing};
        let parsed = crate::manifest::parse(
            br#"{
            "version":1,"language":"js",
            "original":{"code":"function f(){return 0}","entry":"f"},
            "candidates":[{"id":"alternative","code":"function f(){return (0)}","source":"agent"}],
            "inputs":{"cases":[{"args":[]}]}
        }"#,
        )
        .unwrap();
        let mut report = Report::step1(&parsed, Mode::Precise);
        let timing = |us| Timing {
            samples: 16,
            size: 1,
            median_us: us,
            confidence_us: ConfidenceRange {
                lower: us,
                upper: us,
            },
        };
        report.original_measurements.post_timing_checks_passed = true;
        report.original_measurements.timings_per_size = vec![timing(100.0)];
        report.candidates[0].status = "passed";
        report.candidates[0].measurements.post_timing_checks_passed = true;
        report.candidates[0].measurements.timings_per_size = vec![timing(50.0)];
        let capture = |report: &Report<'_>| {
            InputSetReport::capture(
                "named",
                "workload",
                Some(1),
                report,
                parsed.manifest.thresholds,
                Mode::Precise,
                &["alternative".into()],
            )
        };
        assert!(capture(&report).candidates[0].qualified);
        let error = "protocol integrity: unsolicited trailing reply";
        crate::execution::record_primary_finish_failure(&mut report, 0, error.into());
        let captured = capture(&report);
        assert_eq!(
            captured.original_measurements.sampling_status.as_deref(),
            Some(error)
        );
        assert!(!captured.original_measurements.post_timing_checks_passed);
        assert!(!captured.candidates[0].qualified);
    }

    #[test]
    fn every_batch_is_an_equal_weight_complete_cycle() {
        let cases: Vec<_> = (0..7)
            .map(|i| TestCase {
                name: None,
                args: vec![serde_json::json!(i)],
            })
            .collect();
        let batch = Batch::new(&cases);
        for count in [0, 1, 6, 7, 8, 100, usize::MAX / 2] {
            let rounded = batch.iterations(count);
            assert!(rounded >= cases.len());
            assert_eq!(rounded % cases.len(), 0);
            assert!(rounded <= 65_536);
        }
    }
}
