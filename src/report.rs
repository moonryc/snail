use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use serde::Serialize;

use crate::Mode;
use crate::error::{Error, ExitCode};
use crate::manifest::{ParsedManifest, Runtime};
use crate::selection::{Decision, Timing};

#[derive(Serialize)]
pub struct Report<'a> {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub input_sets: Vec<crate::workload::InputSetReport>,
    pub tool_version: &'static str,
    pub timing_method: &'static str,
    #[serde(skip_serializing_if = "<[crate::code_file::Record]>::is_empty")]
    pub code_files: &'a [crate::code_file::Record],
    pub manifest_hash: &'a str,
    pub mode: Mode,
    pub exploratory: bool,
    pub quick_budget_reached: bool,
    pub total_wall_ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timing_trace: Option<crate::timing_trace::Trace>,
    pub max_samples_per_size: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pre_run_estimate: Option<PreRunEstimate>,
    pub decision: Decision,
    pub verdict_basis: Option<&'static str>,
    pub verdict_note: Option<&'static str>,
    pub memo_sensitive: Option<bool>,
    pub candidates: Vec<CandidateReport<'a>>,
    pub known_fixes: Vec<crate::known_fixes::RuleReport>,
    pub runtime_versions: RuntimeVersions<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub python: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sqlite: Option<serde_json::Value>,
    pub original_measurements: Measurements,
    pub execution: Option<ExecutionDetails>,
    pub packages: crate::packages::Provenance,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub postgres: Option<crate::sql::SqlDetails>,
}

#[derive(Clone, Debug, Serialize)]
pub struct PreRunEstimate {
    pub setup_ms: f64,
    pub round_ms: f64,
    pub min_rounds: usize,
    pub min_estimated_ms: f64,
    pub max_rounds: usize,
    pub estimated_ms: f64,
    pub limit_ms: u64,
    pub limit_enforced: bool,
}

#[derive(Serialize)]
pub struct CandidateReport<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workload_qualified: Option<bool>,
    /// A checked (and possibly timed) candidate can still be ineligible to win.
    #[serde(skip)]
    pub(crate) selection_ineligible_reason: Option<&'static str>,
    pub id: &'a str,
    pub source: &'a crate::manifest::Source,
    pub parameter_binding: Option<&'static str>,
    pub status: &'static str,
    pub timings: &'static str,
    pub measurements: Measurements,
    pub reason: Option<String>,
    pub not_selected_reason: Option<String>,
    pub style_checks: Vec<StyleCheck>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub formatting: Option<&'a crate::execution::Formatting>,
}

impl CandidateReport<'_> {
    pub(crate) fn record_cache_confirmation(
        &mut self,
        mut confirmation: CacheConfirmation,
        budget_incomplete: bool,
    ) {
        debug_assert!(!budget_incomplete || !confirmation.confirmed);
        confirmation.budget_incomplete = budget_incomplete;
        if let Some(reason) = confirmation.budget_rejection_reason() {
            self.reason = Some(reason);
        }
        self.measurements.cache_confirmation = Some(confirmation);
    }
}

#[derive(Clone, Default, Serialize)]
pub struct Measurements {
    pub from_cache: bool,
    pub cache_confirmation: Option<CacheConfirmation>,
    pub check_digest: Option<String>,
    pub timings_per_size: Vec<Timing>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub parent_wall_timings_per_size: Vec<Timing>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_gain_floor: Option<NativeGainFloor>,
    pub confidence_level: Option<f64>,
    pub edge_cases_passed: Option<u64>,
    pub edge_cases_failed: Vec<String>,
    pub samples_per_size: Vec<usize>,
    pub sampling_status: Option<String>,
    pub timed_calls_checked: u64,
    pub post_timing_checks_passed: bool,
}

/// A local, descriptive estimate; it does not qualify or predict a winner.
#[derive(Clone, Debug, Serialize)]
pub struct NativeGainFloor {
    pub size: u64,
    pub parent_noise_us: f64,
    pub excess_trusted_phase_us: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub excess_by_phase_us: Option<NativePhaseExcess>,
    pub minimum_confirmable_body_gain_us: f64,
}

#[derive(Clone, Debug, Serialize)]
pub struct NativePhaseExcess {
    pub guards: f64,
    pub encoding: f64,
    pub finalization: f64,
}

impl NativeGainFloor {
    pub(crate) fn with_phase_excess(mut self, phases: [f64; 3]) -> Option<Self> {
        if phases
            .iter()
            .any(|value| !value.is_finite() || *value < 0.0)
        {
            return None;
        }
        self.excess_by_phase_us = Some(NativePhaseExcess {
            guards: phases[0],
            encoding: phases[1],
            finalization: phases[2],
        });
        Some(self)
    }

    pub(crate) fn new(
        base: &Timing,
        candidate: &Timing,
        thresholds: crate::manifest::Thresholds,
        mode: Mode,
        excess_trusted_phase_us: f64,
    ) -> Option<Self> {
        let valid = |timing: &Timing| {
            timing.size > 0
                && timing.samples >= crate::selection::minimum_samples(mode)
                && timing.median_us.is_finite()
                && timing.median_us > 0.0
                && timing.confidence_us.lower.is_finite()
                && timing.confidence_us.upper.is_finite()
                && timing.confidence_us.lower >= 0.0
                && timing.confidence_us.lower <= timing.median_us
                && timing.median_us <= timing.confidence_us.upper
        };
        if !valid(base)
            || !valid(candidate)
            || base.size != candidate.size
            || !thresholds.is_valid()
            || !excess_trusted_phase_us.is_finite()
            || excess_trusted_phase_us < 0.0
        {
            return None;
        }
        let noise = (base.median_us - base.confidence_us.lower)
            + (candidate.confidence_us.upper - candidate.median_us);
        let relative = thresholds.min_relative_gain;
        let absolute = thresholds.min_absolute_gain_us;
        let required_parent_gain = (base.median_us * relative)
            .max(absolute)
            .max(noise + (base.confidence_us.lower * relative).max(absolute));
        let minimum_body_gain = required_parent_gain + excess_trusted_phase_us;
        if !noise.is_finite() || !minimum_body_gain.is_finite() {
            return None;
        }
        Some(Self {
            size: base.size,
            parent_noise_us: noise,
            excess_trusted_phase_us,
            excess_by_phase_us: None,
            minimum_confirmable_body_gain_us: minimum_body_gain,
        })
    }
}

/// Fresh, alternating measurements, separate from the imported summaries.
#[derive(Clone, Serialize)]
pub struct CacheConfirmationSize {
    pub size: u64,
    pub original: Option<Timing>,
    pub candidate: Option<Timing>,
    pub samples: usize,
}

#[derive(Clone, Serialize)]
pub struct CacheConfirmation {
    // Retain the largest-size summary in the original fields.
    pub original: Option<Timing>,
    pub candidate: Option<Timing>,
    pub samples: usize,
    pub confidence_level: Option<f64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub smaller_sizes: Vec<CacheConfirmationSize>,
    /// Calls per measured batch, in ascending size order.
    pub calibrated_iterations_per_size: Vec<usize>,
    // Only usable against another finalist with the same seeded schedule.
    #[serde(skip)]
    pub(crate) common_batch_rank: Option<(Vec<usize>, f64)>,
    pub confirmed: bool,
    pub reason: Option<String>,
    #[serde(skip)]
    budget_incomplete: bool,
}
impl CacheConfirmation {
    fn budget_rejection_reason(&self) -> Option<String> {
        self.budget_incomplete.then(|| {
            format!(
                "not selected: cache confirmation incomplete ({})",
                self.reason.as_deref().unwrap_or("budget reached"),
            )
        })
    }

    pub fn measured(
        sizes: &[u64],
        baseline: &[Vec<f64>],
        candidate: &[Vec<f64>],
        thresholds: crate::manifest::Thresholds,
        mode: crate::Mode,
    ) -> Self {
        let invalid = || Self::incomplete("fresh samples invalid or incomplete".into());
        if sizes.len() != baseline.len() || sizes.len() != candidate.len() {
            return invalid();
        }
        let mut points: Vec<_> = sizes
            .iter()
            .zip(baseline.iter().zip(candidate))
            .map(|(&size, (b, c))| CacheConfirmationSize {
                size,
                original: crate::execution::summarize(size, b),
                candidate: crate::execution::summarize(size, c),
                samples: b.len().min(c.len()),
            })
            .collect();
        let minimum = crate::selection::minimum_samples(mode);
        let reason = if let Some(point) = points.iter().find(|p| p.samples < minimum) {
            let at_size = if points.len() > 1 {
                format!(" at size {}", point.size)
            } else {
                String::new()
            };
            Some(format!(
                "too few samples ({}<{minimum}){at_size}",
                point.samples
            ))
        } else {
            let original: Option<Vec<_>> = points.iter().map(|p| p.original.clone()).collect();
            let candidate: Option<Vec<_>> = points.iter().map(|p| p.candidate.clone()).collect();
            match (original, candidate) {
                (Some(original), Some(timings)) => {
                    let evaluation = crate::selection::Evaluation {
                        id: "confirmation".into(),
                        passed: true,
                        timings,
                    };
                    let decision = crate::selection::select(
                        &original,
                        std::slice::from_ref(&evaluation),
                        thresholds,
                        mode,
                    );
                    crate::selection::not_selected_reason(
                        &original,
                        &evaluation,
                        thresholds,
                        &decision,
                        mode,
                    )
                }
                _ => Some("fresh samples invalid or incomplete".into()),
            }
        };
        let Some(largest) = points.pop() else {
            return invalid();
        };
        Self {
            original: largest.original,
            candidate: largest.candidate,
            samples: largest.samples,
            confidence_level: crate::selection::median_interval_parameters(largest.samples)
                .map(|(_, level)| level),
            smaller_sizes: points,
            calibrated_iterations_per_size: vec![],
            common_batch_rank: None,
            confirmed: reason.is_none(),
            reason,
            budget_incomplete: false,
        }
    }

    /// Record the median of the same minimum-length prefix, not a median
    /// over different adaptively stopped sets of seeded batches. Callers
    /// supply the counts that define their full common batch schedule.
    pub(crate) fn set_common_batches(
        &mut self,
        candidate: &[Vec<f64>],
        schedule_counts: &[usize],
        mode: crate::Mode,
    ) {
        let minimum = crate::selection::minimum_samples(mode);
        self.common_batch_rank = self.candidate.as_ref().and_then(|timing| {
            let prefix = candidate.last()?.get(..minimum)?;
            let median = crate::execution::summarize(timing.size, prefix)?.median_us;
            Some((schedule_counts.to_vec(), median))
        });
    }

    pub fn incomplete(reason: String) -> Self {
        Self {
            original: None,
            candidate: None,
            samples: 0,
            confidence_level: None,
            smaller_sizes: vec![],
            calibrated_iterations_per_size: vec![],
            common_batch_rank: None,
            confirmed: false,
            reason: Some(reason),
            budget_incomplete: false,
        }
    }
}

#[derive(Serialize)]
pub struct RuntimeVersions<'a> {
    pub requested: Option<&'a Runtime>,
    pub detected_node: Option<String>,
    pub detected_postgres: Option<String>,
    pub status: &'static str,
}

impl<'a> Report<'a> {
    pub fn validate_runtime_sources(&self) -> Result<(), Error> {
        #[cfg(snail_python_native)]
        if let Some(info) = &self.python {
            crate::python::dependencies::verify_originals(info)?;
        }
        Ok(())
    }
    pub(crate) fn refresh_timing_sources(&mut self, cache: &crate::cache::Session) {
        for (offset, c) in self.candidates.iter_mut().enumerate() {
            c.timings = if !cache.hit(offset + 1) {
                "measured"
            } else if c
                .measurements
                .cache_confirmation
                .as_ref()
                .is_some_and(|v| v.confirmed)
            {
                "cached (confirmed)"
            } else {
                "cached (unconfirmed, not selected)"
            };
            if let Some(confirmation) = &c.measurements.cache_confirmation
                && !confirmation.confirmed
            {
                c.not_selected_reason = Some(
                    confirmation
                        .budget_rejection_reason()
                        .unwrap_or_else(|| "not selected: unconfirmed cached timing".into()),
                );
            }
        }
    }
    /// Successful execution summary on stderr; stdout remains code only.
    pub fn summary_text(&self) -> Option<String> {
        let execution = self.execution.as_ref()?;
        let path = execution.scaling["path"]
            .to_string()
            .chars()
            .take(200)
            .collect::<String>();
        Some(format!(
            "snail: verdict_basis={}, scaled_path={}{}",
            self.verdict_basis.unwrap_or("unknown"),
            path,
            if self.memo_sensitive == Some(true) {
                ", memo-sensitive"
            } else {
                ""
            }
        ))
    }

    /// Actionable stderr line for a retained original (e.g. `baseline_timeout`).
    pub fn guidance_text(&self) -> Option<String> {
        let guidance = self.decision.guidance.as_ref()?;
        Some(format!("snail: {}: {guidance}", self.decision.reason))
    }

    const RUNTIME_ESTIMATE_LIMIT_MS: u64 = 600_000;

    /// Project minimum and maximum primary sampling, before adaptive stopping or the wall cap.
    pub(crate) fn describe_runtime_estimate(
        &mut self,
        setup: Duration,
        round: Duration,
        limit_enforced: bool,
    ) {
        if !matches!(self.mode, Mode::Precise) {
            return;
        }
        let min_rounds = crate::selection::minimum_samples(self.mode);
        let max_rounds = self.max_samples_per_size;
        let project = |rounds: usize| setup.saturating_add(round.saturating_mul(rounds as u32));
        self.pre_run_estimate = Some(PreRunEstimate {
            setup_ms: setup.as_secs_f64() * 1000.0,
            round_ms: round.as_secs_f64() * 1000.0,
            min_rounds,
            min_estimated_ms: project(min_rounds).as_secs_f64() * 1000.0,
            max_rounds,
            estimated_ms: project(max_rounds).as_secs_f64() * 1000.0,
            limit_ms: Self::RUNTIME_ESTIMATE_LIMIT_MS,
            limit_enforced,
        });
    }

    pub(crate) fn record_runtime_estimate(&mut self, setup: Duration, round: Duration) -> bool {
        self.describe_runtime_estimate(setup, round, true);
        let Some(estimate) = &self.pre_run_estimate else {
            return false;
        };
        let min_rounds = estimate.min_rounds;
        let minimum = setup.saturating_add(round.saturating_mul(min_rounds as u32));
        if minimum <= Duration::from_millis(Self::RUNTIME_ESTIMATE_LIMIT_MS) {
            return false;
        }
        let reason = "estimated_runtime_exceeded";
        self.decision = Decision::original(reason);
        self.decision.guidance = Some(format!(
            "estimated minimum sampling plan ({min_rounds} rounds) exceeds 600 s ({:.1} s); use --mode quick, fewer candidates, fewer or smaller sizes, or fewer cases",
            minimum.as_secs_f64(),
        ));
        self.original_measurements.sampling_status = Some(reason.to_owned());
        self.mark_not_sampled(reason);
        true
    }

    pub(crate) fn record_original_not_repeatable(&mut self, case: &str) {
        let reason = "original_not_repeatable";
        let guidance = format!(
            "first differing case {case}; make the original deterministic (seed random data or pass time explicitly)"
        );
        self.decision = Decision::original(reason);
        self.decision.guidance = Some(guidance.clone());
        self.original_measurements.edge_cases_failed.push(guidance);
        self.original_measurements.sampling_status = Some(reason.to_owned());
        self.mark_not_sampled(reason);
    }

    fn mark_not_sampled(&mut self, reason: &str) {
        for candidate in &mut self.candidates {
            if matches!(candidate.status, "not evaluated" | "passed") {
                candidate.reason = Some(reason.to_owned());
                candidate.not_selected_reason = candidate.reason.clone();
            }
        }
    }

    pub fn budget_reached(parsed: &'a ParsedManifest, mode: Mode, context: &str) -> Self {
        let mut report = Self::step1(parsed, mode);
        report.quick_budget_reached = true;
        let budget = if matches!(mode, Mode::Quick) {
            "quick budget reached"
        } else {
            "evaluation budget reached"
        };
        let reason = format!("{budget}: {context}; original retained");
        report.decision = Decision::original(&reason);
        report.original_measurements.sampling_status = Some(reason);
        report
    }
    pub fn step1(parsed: &'a ParsedManifest, mode: Mode) -> Self {
        Self {
            known_fixes: parsed.known_fix_rules.clone(),
            input_sets: Vec::new(),
            tool_version: env!("CARGO_PKG_VERSION"),
            timing_method: "symmetric-2",
            manifest_hash: &parsed.hash,
            code_files: &parsed.code_files,
            mode,
            exploratory: matches!(mode, Mode::Quick),
            quick_budget_reached: false,
            total_wall_ms: 0.0,
            timing_trace: None,
            max_samples_per_size: crate::selection::maximum_samples(mode),
            pre_run_estimate: None,
            decision: Decision::original(if parsed.manifest.candidates.is_empty() {
                "no_candidates"
            } else {
                "evaluation_not_started"
            }),
            verdict_basis: None,
            verdict_note: None,
            memo_sensitive: None,
            candidates: parsed
                .manifest
                .candidates
                .iter()
                .map(|candidate| CandidateReport {
                    workload_qualified: None,
                    selection_ineligible_reason: None,
                    id: &candidate.id,
                    source: &candidate.source,
                    parameter_binding: candidate.sql_pack.then_some("pack all original parameters into one array at $1, preserving order and NULL elements"),
                    status: "not evaluated",
                    timings: "measured",
                    measurements: Measurements::default(),
                    reason: None,
                    not_selected_reason: None,
                    style_checks: Vec::new(),
                    formatting: parsed.formatting.iter().find(|f| f.candidate == candidate.id),
                })
                .collect(),
            runtime_versions: RuntimeVersions {
                requested: parsed.manifest.runtime.as_ref(),
                detected_node: None,
                detected_postgres: None,
                status: "not detected: evaluation not started",
            },
            original_measurements: Measurements::default(),
            execution: None,
            packages: parsed.resolved_packages.provenance.clone(),
            postgres: None,
            python: None,
            sqlite: None,
        }
    }
}

#[derive(Serialize)]
pub struct ExecutionDetails {
    pub sandbox: &'static str,
    pub heap_limit_mib: Option<u64>,
    pub request_timeout_ms: u64,
    pub budget_ms: u64,
    pub total_wall_ms: f64,
    pub startup_ms: f64,
    pub validation_ms: f64,
    pub timezones: [&'static str; 2],
    pub seed: u32,
    pub iterations_per_sample: u64,
    pub calibrated_iterations_per_size: Vec<usize>,
    pub target_sample_us: u64,
    pub input_types: serde_json::Value,
    pub scaling: serde_json::Value,
}

#[derive(Serialize)]
pub struct StyleCheck {
    pub tool: String,
    pub status: String,
}

/// All write locations are resolved under a canonical workdir. This is path
/// containment, not a sandbox against concurrent hostile directory replacement.
pub struct Workspace {
    root: PathBuf,
}

impl Workspace {
    pub fn create(path: &Path) -> Result<Self, Error> {
        if path.as_os_str().is_empty() || (fs::symlink_metadata(path).is_ok() && !path.is_dir()) {
            return Err(Error::new(ExitCode::Usage, "--workdir must be a directory"));
        }
        fs::create_dir_all(path).map_err(|e| Error::internal("cannot create workdir", e))?;
        let root =
            fs::canonicalize(path).map_err(|e| Error::internal("cannot resolve workdir", e))?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Keep read-only input ranges out of every owned output namespace.
    pub fn protect_code_files(
        &self,
        requested: Option<&Path>,
        records: &[crate::code_file::Record],
    ) -> Result<(), Error> {
        let destination = self.report_path(requested)?;
        if records
            .iter()
            .any(|r| r.path == destination || r.path.starts_with(self.root.join("cache")))
        {
            return Err(Error::new(
                ExitCode::Usage,
                "code_file must not overlap the report or reserved cache directory",
            ));
        }
        Ok(())
    }

    pub fn workload_workspace(&self, index: usize) -> Result<Self, Error> {
        let relative = PathBuf::from(format!("workloads/{index}/report.json"));
        let marker = self.report_path(Some(&relative))?;
        let child = Self::create(marker.parent().unwrap())?;
        if child.root != self.root.join(format!("workloads/{index}")) {
            return Err(Error::new(
                ExitCode::Usage,
                "workload output directory must not be an alias",
            ));
        }
        Ok(child)
    }

    pub fn protect_workload_outputs(
        &self,
        requested: Option<&Path>,
        records: &[crate::code_file::Record],
    ) -> Result<(), Error> {
        let reserved = self.root.join("workloads");
        if self.report_path(requested)?.starts_with(&reserved)
            || records.iter().any(|r| r.path.starts_with(&reserved))
        {
            return Err(Error::new(
                ExitCode::Usage,
                "report and code_file must not overlap reserved workload outputs",
            ));
        }
        Ok(())
    }

    pub fn validate_patch_path(&self, report: Option<&Path>) -> Result<(), Error> {
        if self.report_path(report)? == self.report_path(Some(Path::new("winner.patch")))? {
            return Err(Error::new(
                ExitCode::Usage,
                "report must differ from winner.patch",
            ));
        }
        Ok(())
    }

    pub fn validate_report_path(&self, requested: Option<&Path>) -> Result<(), Error> {
        self.report_path(requested).map(|_| ())
    }

    fn report_path(&self, requested: Option<&Path>) -> Result<PathBuf, Error> {
        let requested = requested.unwrap_or_else(|| Path::new("report.json"));
        // Forbid traversal even if it would happen to land back inside the root.
        if requested.components().any(|c| c == Component::ParentDir) {
            return Err(Error::new(
                ExitCode::Usage,
                "--report must not contain '..'",
            ));
        }
        let filename = requested
            .file_name()
            .ok_or_else(|| Error::new(ExitCode::Usage, "--report must name a file"))?;
        let destination = self.root.join(requested);
        if destination.starts_with(self.root.join("cache")) {
            return Err(Error::new(
                ExitCode::Usage,
                "--report must not use the reserved cache directory",
            ));
        }
        let mut ancestor = destination
            .parent()
            .ok_or_else(|| Error::new(ExitCode::Usage, "--report must name a file"))?
            .to_path_buf();
        let mut missing = Vec::new();
        // Canonicalize the nearest existing parent before creating anything. This
        // also accepts macOS's /var -> /private/var alias and workdir symlinks.
        loop {
            match fs::symlink_metadata(&ancestor) {
                Ok(_) => break,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    let name = ancestor
                        .file_name()
                        .ok_or_else(|| Error::internal("cannot resolve report directory", e))?
                        .to_owned();
                    missing.push(name);
                    ancestor.pop();
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotADirectory => {
                    return Err(Error::new(
                        ExitCode::Usage,
                        "--report parent must be a directory inside --workdir",
                    ));
                }
                Err(e) => return Err(Error::internal("cannot inspect report directory", e)),
            }
        }
        let mut parent = fs::canonicalize(&ancestor)
            .map_err(|e| Error::internal("cannot resolve report directory", e))?;
        if !parent.starts_with(&self.root) || !parent.is_dir() {
            return Err(Error::new(
                ExitCode::Usage,
                "--report parent must be a directory inside --workdir",
            ));
        }
        let planned_parent = missing.iter().rev().fold(parent.clone(), |mut path, name| {
            path.push(name);
            path
        });
        if planned_parent
            .join(filename)
            .starts_with(self.root.join("cache"))
        {
            return Err(Error::new(
                ExitCode::Usage,
                "--report must not use the reserved cache directory",
            ));
        }
        for name in missing.into_iter().rev() {
            parent.push(name);
            fs::create_dir(&parent)
                .map_err(|e| Error::internal("cannot create report directory", e))?;
        }
        let destination = parent.join(filename);
        match fs::symlink_metadata(&destination) {
            Ok(meta) if !meta.is_file() || meta.file_type().is_symlink() => {
                return Err(Error::new(
                    ExitCode::Usage,
                    "--report must be a regular file, not a symlink or directory",
                ));
            }
            Ok(_) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(Error::internal("cannot inspect report path", e)),
        }
        Ok(destination)
    }

    pub fn write_report(&self, requested: Option<&Path>, report: &Report<'_>) -> Result<(), Error> {
        let destination_path = self.report_path(requested)?;
        let mut value = serde_json::to_value(report)
            .map_err(|e| Error::internal("cannot serialize report", e))?;
        // Bound all diagnostics, including tool messages and repeated failures.
        fn bound(value: &mut serde_json::Value) {
            match value {
                serde_json::Value::String(s) => *s = crate::diagnostics::bounded(s),
                serde_json::Value::Array(a) => {
                    for v in a {
                        bound(v);
                    }
                }
                serde_json::Value::Object(o) => {
                    for (k, v) in o {
                        if k == "edge_cases_failed"
                            && let Some(a) = v.as_array_mut()
                        {
                            a.truncate(crate::diagnostics::MAX_FAILURES);
                        }
                        bound(v);
                    }
                }
                _ => (),
            }
        }
        bound(&mut value);
        value["report_path"] = serde_json::json!(destination_path);
        // Keep report-object order canonical without reordering literal enum
        // dictionaries. Legacy inputs were normalized before evaluation.
        crate::json_input::sort_keys(&mut value, true);
        let mut bytes = serde_json::to_vec_pretty(&value)
            .map_err(|e| Error::internal("cannot serialize report", e))?;
        bytes.push(b'\n');
        self.write_document(requested, &bytes)
    }

    /// Atomic contained output for manifests; shares the report path policy.
    pub fn write_document(&self, requested: Option<&Path>, bytes: &[u8]) -> Result<(), Error> {
        let destination_path = self.report_path(requested)?;
        let report_directory = destination_path.parent().ok_or_else(|| {
            Error::new(
                ExitCode::Internal,
                "report destination has no parent directory",
            )
        })?;
        let (mut temp, mut file) = (0..100)
            .find_map(|attempt| {
                let path = report_directory.join(format!(
                    ".snail-report-{}-{attempt}.tmp",
                    std::process::id()
                ));
                if path == destination_path {
                    return None;
                }
                match OpenOptions::new().write(true).create_new(true).open(&path) {
                    Ok(file) => Some(Ok((
                        TemporaryReport {
                            path,
                            committed: false,
                        },
                        file,
                    ))),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => None,
                    Err(e) => Some(Err(Error::internal("cannot create temporary report", e))),
                }
            })
            .unwrap_or_else(|| {
                Err(Error::new(
                    ExitCode::Internal,
                    "cannot allocate temporary report",
                ))
            })?;
        file.write_all(bytes)
            .map_err(|e| Error::internal("cannot write report", e))?;
        file.sync_all()
            .map_err(|e| Error::internal("cannot flush report", e))?;
        drop(file);
        fs::rename(&temp.path, &destination_path)
            .map_err(|e| Error::internal("cannot replace report", e))?;
        temp.committed = true;
        Ok(())
    }
}

struct TemporaryReport {
    path: PathBuf,
    committed: bool,
}

impl Drop for TemporaryReport {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Duration, Mode, Report};

    fn estimate_manifest() -> crate::manifest::ParsedManifest {
        crate::manifest::parse(
            br#"{
                "version":1,"language":"js",
                "original":{"code":"function f(x) { return x; }","entry":"f"},
                "candidates":[{"id":"copy","code":"function f(x) { return x; }","source":"agent"}],
                "inputs":{"cases":[{"args":[1]}]}
            }"#,
        )
        .unwrap()
    }

    #[test]
    fn refresh_serializes_budget_specific_cache_confirmation_rejection() {
        let parsed = estimate_manifest();
        let mut cache = crate::cache::Session::new(None, &parsed, "node", None, Mode::Quick);
        cache.hits[1] = Some(
            serde_json::from_value(serde_json::json!({
                "key": "test-key",
                "passed": true,
                "check_digest": "0".repeat(64),
                "timings": [],
                "samples": []
            }))
            .unwrap(),
        );
        // Identical detail strings: only the explicit budget outcome changes
        // the rejection. An ordinary unconfirmed comparison still uses the old text.
        let detail = "budget reached: fresh SQL calibration incomplete";
        for (budget_incomplete, expected) in [
            (
                true,
                "not selected: cache confirmation incomplete (budget reached: fresh SQL calibration incomplete)",
            ),
            (false, "not selected: unconfirmed cached timing"),
        ] {
            let mut report = Report::step1(&parsed, Mode::Quick);
            report.candidates[0].record_cache_confirmation(
                super::CacheConfirmation::incomplete(detail.into()),
                budget_incomplete,
            );
            report.refresh_timing_sources(&cache);

            let report = serde_json::to_value(&report).unwrap();
            let candidate = &report["candidates"][0];
            assert_eq!(candidate["timings"], "cached (unconfirmed, not selected)");
            assert_eq!(candidate["not_selected_reason"], expected);
            let confirmation = &candidate["measurements"]["cache_confirmation"];
            assert_eq!(confirmation["reason"], detail);
            assert!(confirmation.get("budget_incomplete").is_none());
        }
    }

    #[test]
    fn runtime_estimate_refuses_only_above_minimum_plan_limit() {
        let parsed = estimate_manifest();
        // Minimum: 40 s setup + 8 * 70 s = 600 s. The full plan is much
        // longer, but is informational. A 1 ms increase crosses the limit.
        for (setup_ms, refused) in [(39_999, false), (40_000, false), (40_001, true)] {
            let mut report = Report::step1(&parsed, Mode::Precise);
            report.candidates[0].status = "passed";
            assert_eq!(
                report.record_runtime_estimate(
                    Duration::from_millis(setup_ms),
                    Duration::from_secs(70),
                ),
                refused
            );
            let estimate = serde_json::to_value(&report.pre_run_estimate).unwrap();
            assert_eq!(estimate["min_rounds"], 8);
            assert_eq!(estimate["max_rounds"], 128);
            assert_eq!(estimate["limit_ms"], 600_000);
            assert_eq!(estimate["limit_enforced"], true);
            let check_millis = |field: &str, expected: u64| {
                assert!((estimate[field].as_f64().unwrap() - expected as f64).abs() < 1e-6);
            };
            check_millis("setup_ms", setup_ms);
            check_millis("round_ms", 70_000);
            check_millis("min_estimated_ms", setup_ms + 8 * 70_000);
            check_millis("estimated_ms", setup_ms + 128 * 70_000);
            if refused {
                let reason = "estimated_runtime_exceeded";
                assert_eq!(report.decision.winner, "original");
                assert_eq!(report.decision.reason, reason);
                assert_eq!(
                    report.original_measurements.sampling_status.as_deref(),
                    Some(reason)
                );
                assert_eq!(
                    report.candidates[0].not_selected_reason.as_deref(),
                    Some(reason)
                );
                let guidance = report.guidance_text().unwrap();
                assert!(guidance.contains("minimum sampling plan (8 rounds)"));
                assert!(guidance.contains("fewer candidates"));
            } else {
                assert_eq!(report.decision.reason, "evaluation_not_started");
                assert!(report.guidance_text().is_none());
                assert!(report.candidates[0].not_selected_reason.is_none());
            }
        }
    }

    #[test]
    fn runtime_estimate_leaves_quick_mode_unaffected() {
        let parsed = estimate_manifest();
        let mut report = Report::step1(&parsed, Mode::Quick);
        assert!(!report.record_runtime_estimate(Duration::from_secs(700), Duration::from_secs(70)));
        assert!(report.pre_run_estimate.is_none());
        assert_eq!(report.decision.reason, "evaluation_not_started");
    }

    #[test]
    fn native_gain_floor_is_an_optional_local_estimate() {
        use crate::selection::{ConfidenceRange, Timing};
        let timing = |size, samples, median_us, lower, upper| Timing {
            size,
            samples,
            median_us,
            confidence_us: ConfidenceRange { lower, upper },
        };
        let base = timing(1000, 8, 100.0, 95.0, 105.0);
        let candidate = timing(1000, 8, 70.0, 65.0, 76.0);
        let thresholds = crate::manifest::Thresholds::default();
        let estimate =
            super::NativeGainFloor::new(&base, &candidate, thresholds, crate::Mode::Precise, 3.0)
                .unwrap();
        for invalid in [
            [f64::NAN, 0.0, 0.0],
            [0.0, -1.0, 0.0],
            [0.0, 0.0, f64::INFINITY],
        ] {
            assert!(estimate.clone().with_phase_excess(invalid).is_none());
        }
        let estimate = estimate.with_phase_excess([0.5, 1.0, 1.5]).unwrap();
        assert_eq!(estimate.parent_noise_us, 11.0);
        assert_eq!(estimate.minimum_confirmable_body_gain_us, 23.5);
        let value = serde_json::to_value(&estimate).unwrap();
        assert_eq!(value["size"], 1000);
        assert_eq!(value["excess_trusted_phase_us"], 3.0);
        assert_eq!(value["excess_by_phase_us"]["finalization"], 1.5);
        assert!(
            serde_json::to_value(super::Measurements::default())
                .unwrap()
                .get("native_gain_floor")
                .is_none()
        );
        for extra in [-1.0, f64::NAN, f64::INFINITY] {
            assert!(
                super::NativeGainFloor::new(
                    &base,
                    &candidate,
                    thresholds,
                    crate::Mode::Precise,
                    extra
                )
                .is_none()
            );
        }
        for bad in [
            timing(0, 8, 70.0, 65.0, 76.0),
            timing(1001, 8, 70.0, 65.0, 76.0),
            timing(1000, 7, 70.0, 65.0, 76.0),
            timing(1000, 8, f64::NAN, 65.0, 76.0),
            timing(1000, 8, 70.0, 71.0, 76.0),
            timing(1000, 8, 70.0, -1.0, 76.0),
            timing(1000, 8, 70.0, 65.0, f64::INFINITY),
        ] {
            assert!(
                super::NativeGainFloor::new(&base, &bad, thresholds, crate::Mode::Precise, 3.0)
                    .is_none()
            );
        }
        let quick = timing(1000, 3, 70.0, 65.0, 76.0);
        assert!(
            super::NativeGainFloor::new(&base, &quick, thresholds, crate::Mode::Quick, 3.0)
                .is_some()
        );
        let too_few = timing(1000, 2, 70.0, 65.0, 76.0);
        assert!(
            super::NativeGainFloor::new(&base, &too_few, thresholds, crate::Mode::Quick, 3.0)
                .is_none()
        );
        let invalid_thresholds = crate::manifest::Thresholds {
            min_relative_gain: f64::NAN,
            ..thresholds
        };
        assert!(
            super::NativeGainFloor::new(
                &base,
                &candidate,
                invalid_thresholds,
                crate::Mode::Precise,
                3.0
            )
            .is_none()
        );
        let extreme = timing(1000, 8, f64::MAX, 0.0, f64::MAX);
        assert!(
            super::NativeGainFloor::new(
                &extreme,
                &extreme,
                thresholds,
                crate::Mode::Precise,
                f64::MAX
            )
            .is_none()
        );
    }
    use super::*;

    #[test]
    fn path_traversal_and_non_files_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = Workspace::create(dir.path()).unwrap();
        for path in [
            "../escape.json",
            "child/../../escape.json",
            ".",
            "cache",
            "cache/report.json",
            "cache/nested/report.json",
        ] {
            assert_eq!(
                workspace
                    .report_path(Some(Path::new(path)))
                    .err()
                    .unwrap()
                    .code,
                ExitCode::Usage
            );
        }
        assert!(!dir.path().join("cache").exists());
        fs::create_dir(dir.path().join("directory")).unwrap();
        assert!(workspace.report_path(Some(Path::new("directory"))).is_err());
    }

    #[test]
    fn report_destination_cannot_collide_with_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = Workspace::create(dir.path()).unwrap();
        let parsed =
            crate::manifest::parse(include_bytes!("../tests/fixtures/empty.json")).unwrap();
        let name = format!(".snail-report-{}-0.tmp", std::process::id());
        workspace
            .write_report(
                Some(Path::new(&name)),
                &Report::step1(&parsed, Mode::Precise),
            )
            .unwrap();
        let report: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.path().join(&name)).unwrap()).unwrap();
        assert_eq!(report["decision"]["winner"], "original");
        assert_eq!(
            report["report_path"],
            serde_json::json!(workspace.root().join(&name))
        );
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn nested_report_uses_destination_directory_for_temporary_files() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = Workspace::create(dir.path()).unwrap();
        let parsed =
            crate::manifest::parse(include_bytes!("../tests/fixtures/empty.json")).unwrap();
        // Exhausting names in the root must not affect a nested report.
        for attempt in 0..100 {
            fs::write(
                dir.path().join(format!(
                    ".snail-report-{}-{attempt}.tmp",
                    std::process::id()
                )),
                "root sentinel",
            )
            .unwrap();
        }
        workspace
            .write_report(
                Some(Path::new("nested/report.json")),
                &Report::step1(&parsed, Mode::Precise),
            )
            .unwrap();
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 101);
        assert_eq!(fs::read_dir(dir.path().join("nested")).unwrap().count(), 1);
        // Exhaustion beside the destination must fail without overwriting it.
        let destination = dir.path().join("nested/report.json");
        let before = fs::read(&destination).unwrap();
        for attempt in 0..100 {
            fs::write(
                dir.path().join("nested").join(format!(
                    ".snail-report-{}-{attempt}.tmp",
                    std::process::id()
                )),
                "nested sentinel",
            )
            .unwrap();
        }
        let error = workspace
            .write_report(
                Some(Path::new("nested/report.json")),
                &Report::step1(&parsed, Mode::Quick),
            )
            .unwrap_err();
        assert_eq!(error.code, ExitCode::Internal);
        assert_eq!(fs::read(destination).unwrap(), before);
    }

    #[test]
    fn failure_to_allocate_temp_does_not_overwrite_existing_files() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = Workspace::create(dir.path()).unwrap();
        let parsed =
            crate::manifest::parse(include_bytes!("../tests/fixtures/empty.json")).unwrap();
        fs::write(dir.path().join("report.json"), "old report").unwrap();
        for attempt in 0..100 {
            fs::write(
                dir.path().join(format!(
                    ".snail-report-{}-{attempt}.tmp",
                    std::process::id()
                )),
                "existing",
            )
            .unwrap();
        }
        let error = workspace
            .write_report(None, &Report::step1(&parsed, Mode::Precise))
            .unwrap_err();
        assert_eq!(error.code, ExitCode::Internal);
        assert_eq!(
            fs::read_to_string(dir.path().join("report.json")).unwrap(),
            "old report"
        );
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 101);
        assert_eq!(
            fs::read_to_string(
                dir.path()
                    .join(format!(".snail-report-{}-0.tmp", std::process::id()))
            )
            .unwrap(),
            "existing"
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlink_escape_is_refused_before_creating_outside_directories() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        symlink(outside.path(), dir.path().join("link")).unwrap();
        symlink(
            outside.path().join("report.json"),
            dir.path().join("report.json"),
        )
        .unwrap();
        let workspace = Workspace::create(dir.path()).unwrap();
        assert!(
            workspace
                .report_path(Some(Path::new("link/new/report.json")))
                .is_err()
        );
        assert!(workspace.report_path(None).is_err());
        assert!(!outside.path().join("new").exists());
        assert!(!outside.path().join("report.json").exists());
    }
}
