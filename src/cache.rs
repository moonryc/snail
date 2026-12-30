//! Optional workdir-only cache. The on-disk schema cannot contain source or values.
use crate::{
    Mode,
    manifest::ParsedManifest,
    report::{Measurements, Report, Workspace},
    selection::{self, Evaluation, Timing},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    fs,
    io::{Read, Write},
    path::PathBuf,
    time::Instant,
};

pub const CAP: usize = 1000;

/// Partition the current remaining budget, not the original run budget. A
/// pair may use time an earlier pair left unused, but not a later pair's share.
pub(crate) fn confirmation_deadlines(now: Instant, cutoff: Instant, count: usize) -> Vec<Instant> {
    if count == 0 {
        return vec![];
    }
    let slot = cutoff.saturating_duration_since(now) / count as u32;
    (1..count)
        .map(|pair| (now + slot * pair as u32).min(cutoff))
        .chain(std::iter::once(cutoff))
        .collect()
}

#[derive(Clone, Copy, Default)]
pub struct Options {
    pub disabled: bool,
    pub clear: bool,
    pub timings: bool,
}
pub struct Context<'a> {
    pub workspace: &'a Workspace,
    pub options: Options,
    pub start: Instant,
}
impl Context<'_> {
    // Reserve two seconds for report serialization, atomic output and cleanup.
    pub fn deadline(&self, mode: Mode) -> Instant {
        self.start
            + std::time::Duration::from_secs(if matches!(mode, Mode::Quick) { 8 } else { 60 })
    }
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    key: String,
    passed: bool,
    check_digest: String,
    timings: Vec<Timing>,
    samples: Vec<usize>,
    confidence: Option<f64>,
}
fn hash(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}
fn valid_hash(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit())
}
fn directory(workspace: &Workspace) -> Option<PathBuf> {
    let dir = workspace.root().join("cache");
    if let Ok(m) = fs::symlink_metadata(&dir) {
        if !m.is_dir() || m.file_type().is_symlink() {
            return None;
        }
    } else {
        fs::create_dir(&dir).ok()?;
    }
    Some(dir)
}
pub fn clear(workspace: &Workspace) {
    // Do not follow a cache symlink, or recursively delete caller-owned subtrees.
    if let Some(dir) = directory(workspace)
        && let Ok(files) = fs::read_dir(dir)
    {
        for file in files.flatten() {
            if file.file_type().is_ok_and(|t| t.is_file()) && owned_name(&file.path()) {
                let _ = fs::remove_file(file.path());
            }
        }
    }
}
fn owned_name(path: &std::path::Path) -> bool {
    path.file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.strip_suffix(".json").is_some_and(valid_hash))
}
/// Normalization is deliberately conservative: code bytes are preserved. JSON
/// input structure is explicitly canonicalized; literal Python dictionaries
/// retain their observable field order.
pub fn keys(parsed: &ParsedManifest, runtime: &str, data: Option<&str>, mode: Mode) -> Vec<String> {
    let m = &parsed.manifest;
    // Hash shared, potentially MiB-sized input material once, not once per
    // variant. This keeps key construction within the same quick wall budget.
    let mut context = json!({
        "tool":env!("CARGO_PKG_VERSION"), "language":m.language, "runtime":runtime,
        "entry":m.original.entry, "baseline":hash(m.original.code.as_bytes()),
        "inputs":m.inputs, "seed":parsed.generation_seed, "mocks":m.mocks,
        "thresholds":[m.thresholds.min_relative_gain,m.thresholds.min_absolute_gain_us],
        "mode":mode, "postgres":m.postgres, "data":data,
        "repo":m.repo, "known_fixes":m.known_fixes,
        "imports":m.imports, "packages":m.packages, "resolved_packages":parsed.resolved_packages.provenance
    });
    // A configured per-request timeout is part of the key (effective value for
    // this key's mode), so entries never mix timeout settings. Omitting it
    // keeps the legacy key.
    if m.configured_request_timeout_ms().is_some() {
        context["request_timeout_ms"] = json!(m.request_timeout_ms(mode));
    }
    if let Some(python) = &m.python {
        context["python"] = serde_json::to_value(python).expect("serializable Python options");
    }
    if let Some(sqlite) = &m.sqlite {
        context["sqlite"] = serde_json::to_value(sqlite).expect("serializable SQLite options");
    }
    let common = hash(
        &crate::json_input::canonical(&context, matches!(m.language.as_str(), "python" | "sqlite"))
            .expect("serializable cache context"),
    );
    std::iter::once((&m.original.code, false))
        .chain(m.candidates.iter().map(|c| (&c.code, c.sql_pack)))
        .map(|(code, packed)| {
            hash(&serde_json::to_vec(&json!([common, hash(code.as_bytes()), packed])).unwrap())
        })
        .collect()
}
pub struct Session {
    mode: Mode,
    dir: Option<PathBuf>,
    keys: Vec<String>,
    pub hits: Vec<Option<Entry>>,
}
impl Session {
    pub fn new(
        context: Option<&Context<'_>>,
        parsed: &ParsedManifest,
        runtime: &str,
        data: Option<&str>,
        mode: Mode,
    ) -> Self {
        let enabled = context.is_some_and(|c| !c.options.disabled);
        let dir = context
            .filter(|_| enabled)
            .and_then(|c| directory(c.workspace));
        if dir.is_none() {
            return Self {
                mode,
                dir: None,
                keys: Vec::new(),
                hits: vec![None; parsed.manifest.candidates.len() + 1],
            };
        }
        // Precise is its own key namespace. Quick only imports precise entries;
        // exploratory results are never promoted to precise measurements.
        let keys = keys(parsed, runtime, data, mode);
        let lookup = keys_for_precise(parsed, runtime, data);
        // Native selection needs independent parent-wall evidence. Stored body
        // summaries never substitute for fresh paired samples of both clocks.
        let reuse = enabled
            && !matches!(parsed.manifest.language.as_str(), "python" | "sqlite")
            && (matches!(mode, Mode::Quick) || context.is_some_and(|c| c.options.timings));
        let hits = lookup
            .iter()
            .map(|key| {
                if !reuse {
                    return None;
                }
                let path = dir.as_ref()?.join(format!("{key}.json"));
                if !fs::symlink_metadata(&path).ok()?.file_type().is_file() {
                    return None;
                }
                let mut bytes = Vec::new();
                fs::File::open(&path)
                    .ok()?
                    .take(32 * 1024 + 1)
                    .read_to_end(&mut bytes)
                    .ok()?;
                if bytes.len() > 32 * 1024 {
                    return None;
                }
                let mut entry: Entry = serde_json::from_slice(&bytes).ok()?;
                if entry.key != *key
                    || !entry.passed
                    || !valid_hash(&entry.check_digest)
                    || entry.timings.is_empty()
                    || entry.timings.len() > 3
                    || entry.samples.len() != entry.timings.len()
                    || entry
                        .samples
                        .iter()
                        .any(|n| *n < 3 || *n > selection::maximum_samples(Mode::Precise))
                    || entry.samples.last().copied().unwrap_or(0) < selection::minimum_samples(mode)
                    || entry.timings.iter().any(|t| {
                        !t.median_us.is_finite()
                            || t.median_us <= 0.
                            || t.confidence_us.lower < 0.
                            || t.confidence_us.lower > t.median_us
                            || t.confidence_us.upper < t.median_us
                    })
                {
                    return None;
                }
                // Older entries keep counts separately; interval narrowness
                // cannot substitute for measured evidence.
                for (timing, n) in entry.timings.iter_mut().zip(&entry.samples) {
                    timing.samples = *n;
                }
                // A touch implements LRU without adding arbitrary metadata to schema.
                if let Ok(f) = fs::OpenOptions::new().write(true).open(path) {
                    let _ = f.set_modified(std::time::SystemTime::now());
                }
                Some(entry)
            })
            .collect();
        Self {
            dir,
            keys,
            hits,
            mode,
        }
    }
    pub fn hit(&self, i: usize) -> bool {
        self.hits[i].is_some()
    }
    /// Either side of the comparison may have editable imported numbers.
    pub fn needs_confirmation(&self, i: usize) -> bool {
        self.hit(0) || self.hit(i)
    }
    fn largest_timing(&self, i: usize, samples: &[Vec<Vec<f64>>], sizes: &[u64]) -> Option<Timing> {
        let size = *sizes.last()?;
        if let Some(entry) = &self.hits[i] {
            entry.timings.last().filter(|t| t.size == size).cloned()
        } else {
            crate::execution::summarize(size, samples[i].last()?)
        }
    }
    /// Cached hints may stop/prune planning; fresh confirmation still gates selection.
    pub fn sampling_decided(
        &self,
        active: &[bool],
        samples: &[Vec<Vec<f64>>],
        sizes: &[u64],
        thresholds: crate::manifest::Thresholds,
    ) -> bool {
        active[0]
            && self.largest_timing(0, samples, sizes).is_some_and(|base| {
                active.iter().enumerate().skip(1).all(|(i, yes)| {
                    !yes || self.hit(i)
                        || self.largest_timing(i, samples, sizes).is_some_and(|t| {
                            selection::bounds_decided(&base, &t, thresholds, self.mode)
                        })
                })
            })
    }
    /// Largest-size hints may nominate and rank work, never decide the small-size guard.
    pub fn confirmation_order(
        &self,
        active: &[bool],
        samples: &[Vec<Vec<f64>>],
        sizes: &[u64],
        thresholds: crate::manifest::Thresholds,
    ) -> Vec<usize> {
        if !active[0] {
            return vec![];
        }
        let Some(base) = self.largest_timing(0, samples, sizes) else {
            return vec![];
        };
        let mut order: Vec<_> = (1..active.len())
            .filter_map(|i| {
                if !active[i] || !self.needs_confirmation(i) {
                    return None;
                }
                let hint = self.largest_timing(i, samples, sizes)?;
                let median = hint.median_us;
                let candidate = Evaluation {
                    id: "confirmation".into(),
                    passed: true,
                    timings: vec![hint],
                };
                (selection::select(
                    std::slice::from_ref(&base),
                    std::slice::from_ref(&candidate),
                    thresholds,
                    self.mode,
                )
                .winner
                    == candidate.id)
                    .then_some((i, median))
            })
            .collect();
        order.sort_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0)));
        order.into_iter().map(|(i, _)| i).collect()
    }
    /// Never explain an imported comparison by applying the smaller-size guard to cached data.
    pub(crate) fn cached_not_selected_reason(
        &self,
        index: usize,
        measurements: &Measurements,
        original: &[Timing],
        candidate: &Evaluation,
        thresholds: crate::manifest::Thresholds,
        decision: &selection::Decision,
    ) -> Option<String> {
        if decision.winner == candidate.id {
            return None;
        }
        if !self.needs_confirmation(index) {
            // The winner may come from a separate confirmation cohort. Do
            // not describe a qualifying primary candidate as slower.
            return (decision.winner != "original"
                && self.hits.iter().any(Option::is_some)
                && selection::select(
                    original,
                    std::slice::from_ref(candidate),
                    thresholds,
                    self.mode,
                )
                .winner
                    == candidate.id)
                .then(|| {
                    format!(
                        "another qualifying candidate was selected: {}",
                        decision.winner
                    )
                });
        }
        if let Some(confirmation) = &measurements.cache_confirmation {
            return Some(if confirmation.confirmed {
                if decision.winner == "original" {
                    format!("selection unavailable: {}", decision.reason)
                } else {
                    format!(
                        "another qualifying candidate was selected: {}",
                        decision.winner
                    )
                }
            } else {
                "not selected: unconfirmed cached timing".into()
            });
        }
        let hint = Evaluation {
            id: candidate.id.clone(),
            passed: candidate.passed,
            timings: candidate.timings.last().cloned().into_iter().collect(),
        };
        let original: &[Timing] = original.last().map_or(&[], std::slice::from_ref);
        let nomination =
            selection::select(original, std::slice::from_ref(&hint), thresholds, self.mode);
        selection::not_selected_reason(original, &hint, thresholds, &nomination, self.mode)
            .or_else(|| Some("not selected: unconfirmed cached timing".into()))
    }
    /// Crown only from fresh evidence; editable cached medians never rank finalists.
    pub fn select(
        &self,
        original: &[Timing],
        evaluations: &[Evaluation],
        measurements: &[&Measurements],
        thresholds: crate::manifest::Thresholds,
    ) -> selection::Decision {
        // Do not compare independently calibrated or adaptively stopped
        // timings, nor primary-run evidence with a later confirmation pair.
        // If the qualified field is incomparable, retain its manifest order.
        let mut qualified = Vec::new();
        for (offset, (evaluation, m)) in evaluations.iter().zip(measurements).enumerate() {
            if !evaluation.passed {
                continue;
            }
            if self.needs_confirmation(offset + 1) {
                if let Some(confirmation) = m
                    .cache_confirmation
                    .as_ref()
                    .filter(|c| c.confirmed && c.samples >= selection::minimum_samples(self.mode))
                {
                    let rank = confirmation
                        .common_batch_rank
                        .as_ref()
                        .map(|(counts, median)| (Some(counts.as_slice()), *median));
                    qualified.push((evaluation, rank));
                }
            } else if selection::select(
                original,
                std::slice::from_ref(evaluation),
                thresholds,
                self.mode,
            )
            .winner
                == evaluation.id
            {
                let rank = evaluation.timings.last().map(|t| (None, t.median_us));
                qualified.push((evaluation, rank));
            }
        }
        let winner = qualified.first().map(|(first, rank)| {
            let rankable = rank.is_some_and(|(schedule, _)| {
                qualified
                    .iter()
                    .all(|(_, rank)| rank.is_some_and(|(counts, _)| schedule == counts))
            });
            let best = if rankable {
                qualified
                    .iter()
                    .min_by(|a, b| a.1.unwrap().1.total_cmp(&b.1.unwrap().1))
                    .map_or(*first, |(evaluation, _)| *evaluation)
            } else {
                first
            };
            best.id.clone()
        });
        match winner {
            Some(winner) => selection::Decision {
                winner,
                reason: "gain_thresholds_met_at_largest_size".into(),
                guidance: None,
            },
            None => selection::Decision::original("no_qualifying_candidate"),
        }
    }
    pub fn apply(&self, i: usize, m: &mut Measurements) {
        if let Some(e) = &self.hits[i] {
            m.timings_per_size = e.timings.clone();
            m.samples_per_size = e.samples.clone();
            m.confidence_level = e.confidence;
            m.sampling_status =
                Some("from cache: precise timings; current correctness checks rerun; fresh confirmation required for selection".into());
            m.from_cache = true;
        }
    }
    pub fn store(&self, report: &Report<'_>) {
        let Some(dir) = &self.dir else {
            return;
        };
        for (i, m) in std::iter::once(&report.original_measurements)
            .chain(report.candidates.iter().map(|c| &c.measurements))
            .enumerate()
        {
            // Never overwrite a precise entry with imported/stale timings.
            if m.from_cache {
                continue;
            }
            let passed = m.post_timing_checks_passed
                && m.edge_cases_failed.is_empty()
                && m.edge_cases_passed.is_some();
            let entry = Entry {
                key: self.keys[i].clone(),
                passed,
                check_digest: m.check_digest.clone().unwrap_or_else(|| {
                    hash(
                        &serde_json::to_vec(&json!([
                            m.edge_cases_passed,
                            m.edge_cases_failed,
                            m.post_timing_checks_passed
                        ]))
                        .unwrap(),
                    )
                }),
                timings: if passed {
                    m.timings_per_size.clone()
                } else {
                    vec![]
                },
                samples: m.samples_per_size.clone(),
                confidence: m.confidence_level,
            };
            let path = dir.join(format!("{}.json", entry.key));
            if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink() || !m.is_file())
            {
                continue;
            }
            let temp = dir.join(format!(".{}-{}.tmp", entry.key, std::process::id()));
            if let Ok(mut f) = fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&temp)
            {
                let result = serde_json::to_vec(&entry)
                    .ok()
                    .and_then(|bytes| f.write_all(&bytes).ok())
                    .and_then(|_| f.sync_all().ok());
                drop(f);
                if result.is_some() {
                    let _ = fs::rename(&temp, &path);
                }
                let _ = fs::remove_file(temp);
            }
        }
        if let Ok(files) = fs::read_dir(dir) {
            let mut files: Vec<_> = files
                .flatten()
                .filter(|f| owned_name(&f.path()) && f.file_type().is_ok_and(|t| t.is_file()))
                .collect();
            files.sort_by_key(|f| f.metadata().and_then(|m| m.modified()).ok());
            let excess = files.len().saturating_sub(CAP);
            for f in files.into_iter().take(excess) {
                let _ = fs::remove_file(f.path());
            }
        }
    }
}
fn keys_for_precise(parsed: &ParsedManifest, runtime: &str, data: Option<&str>) -> Vec<String> {
    keys(parsed, runtime, data, Mode::Precise)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::CacheConfirmation;
    #[test]
    fn ordered_json_keeps_legacy_cache_and_manifest_hashes() {
        let first=crate::manifest::parse(br#"{"version":1,"language":"js","known_fixes":{"enabled":false},"original":{"entry":"f","code":"function f(x){return x;}"},"candidates":[{"id":"copy","source":"agent","code":"function f(x){return x;}"}],"inputs":{"cases":[{"args":[{"z":1e0,"a":2}]}],"generated_sizes":[2,8,24]}}"#).unwrap();
        let second=crate::manifest::parse(br#"{"inputs":{"generated_sizes":[2,8,24],"cases":[{"args":[{"a":2,"z":1.0}]}]},"candidates":[{"code":"function f(x){return x;}","source":"agent","id":"copy"}],"original":{"code":"function f(x){return x;}","entry":"f"},"known_fixes":{"enabled":false},"language":"js","version":1}"#).unwrap();
        assert_eq!(first.hash, second.hash);
        assert_eq!(first.generation_seed, second.generation_seed);
        assert_eq!(
            keys(&first, "runtime-identity", None, Mode::Precise),
            keys(&second, "runtime-identity", None, Mode::Precise)
        );
        // Reference the previous sorted-map JSON representation independently
        // of the cache's canonicalization, including nested typed structures.
        fn sorted(value: &mut serde_json::Value) {
            match value {
                serde_json::Value::Object(map) => {
                    map.sort_keys();
                    for value in map.values_mut() {
                        sorted(value);
                    }
                }
                serde_json::Value::Array(values) => {
                    for value in values {
                        sorted(value);
                    }
                }
                _ => (),
            }
        }
        let m = &first.manifest;
        let mut context = json!({"tool":env!("CARGO_PKG_VERSION"),"language":m.language,"runtime":"runtime-identity","entry":m.original.entry,"baseline":hash(m.original.code.as_bytes()),"inputs":m.inputs,"seed":first.generation_seed,"mocks":m.mocks,"thresholds":[m.thresholds.min_relative_gain,m.thresholds.min_absolute_gain_us],"mode":Mode::Precise,"postgres":m.postgres,"data":null,"repo":m.repo,"known_fixes":m.known_fixes,"imports":m.imports,"packages":m.packages,"resolved_packages":first.resolved_packages.provenance});
        sorted(&mut context);
        let common = hash(&serde_json::to_vec(&context).unwrap());
        let expected = hash(
            &serde_json::to_vec(&json!([common, hash(m.original.code.as_bytes()), false])).unwrap(),
        );
        assert_eq!(
            keys(&first, "runtime-identity", None, Mode::Precise),
            vec![expected.clone(), expected]
        );
    }
    #[test]
    fn precise_cache_confirmation_needs_eight_fresh_samples() {
        let thresholds = crate::manifest::Thresholds::default();
        for n in 3..8 {
            let result = CacheConfirmation::measured(
                &[1],
                &[vec![100.0; n]],
                &[vec![20.0; n]],
                thresholds,
                Mode::Precise,
            );
            assert!(!result.confirmed);
            assert_eq!(result.reason, Some(format!("too few samples ({n}<8)")));
        }
        assert!(
            CacheConfirmation::measured(
                &[1],
                &[vec![100.0; 8]],
                &[vec![20.0; 8]],
                thresholds,
                Mode::Precise
            )
            .confirmed
        );
        assert!(
            CacheConfirmation::measured(
                &[1],
                &[vec![100.0; 3]],
                &[vec![20.0; 3]],
                thresholds,
                Mode::Quick
            )
            .confirmed
        );
    }
    #[test]
    fn cached_nomination_ignores_smaller_hints_and_fresh_confirmation_enforces_them() {
        let sizes = [2, 8];
        let thresholds = crate::manifest::Thresholds::default();
        let mode = Mode::Precise;
        let paired = |small, largest| vec![vec![small; 8], vec![largest; 8]];
        let baseline = paired(10., 100.);
        let actual_win = paired(10., 20.);
        let apparent_win = paired(50., 20.);
        let timing_hint = |points: &[Vec<f64>]| {
            sizes
                .iter()
                .zip(points)
                .map(|(&size, v)| crate::execution::summarize(size, v).unwrap())
                .collect::<Vec<_>>()
        };
        let entry = |points: &[Vec<f64>]| {
            Some(Entry {
                key: String::new(),
                passed: true,
                check_digest: String::new(),
                timings: timing_hint(points),
                samples: vec![8, 8],
                confidence: Some(0.99),
            })
        };
        let mut cache = Session {
            mode,
            dir: None,
            keys: vec![],
            hits: vec![entry(&baseline), entry(&apparent_win)],
        };
        // Stale data that looks slower on a smaller input cannot veto nomination.
        assert_eq!(
            cache.confirmation_order(&[true; 2], &[], &sizes, thresholds),
            vec![1]
        );
        assert!(
            CacheConfirmation::measured(&sizes, &baseline, &actual_win, thresholds, mode).confirmed
        );
        // Stale data that hides a regression cannot authorize selection.
        cache.hits[1] = entry(&actual_win);
        let original = timing_hint(&baseline);
        let evaluation = Evaluation {
            id: "rewrite".into(),
            passed: true,
            timings: timing_hint(&actual_win),
        };
        assert_eq!(
            cache.confirmation_order(&[true; 2], &[], &sizes, thresholds),
            vec![1]
        );
        assert_eq!(
            selection::select(
                &original,
                std::slice::from_ref(&evaluation),
                thresholds,
                mode
            )
            .winner,
            "rewrite"
        );
        let fresh = CacheConfirmation::measured(&sizes, &baseline, &apparent_win, thresholds, mode);
        assert!(
            fresh
                .reason
                .as_deref()
                .unwrap()
                .starts_with("regression at size 2:")
        );
        let measurements = Measurements {
            cache_confirmation: Some(fresh),
            ..Measurements::default()
        };
        assert_eq!(
            cache
                .select(&original, &[evaluation], &[&measurements], thresholds)
                .winner,
            "original"
        );
        let incomplete = CacheConfirmation::measured(
            &sizes,
            &baseline,
            &[vec![10.; 7], vec![20.; 8]],
            thresholds,
            mode,
        );
        assert!(!incomplete.confirmed);
    }
    #[test]
    fn confirmation_budget_protects_later_pairs() {
        let start = Instant::now();
        let after = |ms| start + std::time::Duration::from_millis(ms);
        assert_eq!(
            confirmation_deadlines(start, after(90), 3),
            [after(30), after(60), after(90)]
        );
        assert_eq!(confirmation_deadlines(start, after(90), 1), [after(90)]);
        assert_eq!(confirmation_deadlines(after(90), start, 2), [start; 2]);
        assert!(confirmation_deadlines(start, after(90), 0).is_empty());
    }

    #[test]
    fn cached_finalists_require_complete_fresh_evidence_and_rank_by_it() {
        let timing = |median| Timing {
            samples: 8,
            size: 1,
            median_us: median,
            confidence_us: selection::ConfidenceRange {
                lower: median,
                upper: median,
            },
        };
        let entry = |median| {
            Some(Entry {
                key: "0".repeat(64),
                passed: true,
                check_digest: "1".repeat(64),
                timings: vec![timing(median)],
                samples: vec![3],
                confidence: Some(0.75),
            })
        };
        let session = Session {
            mode: Mode::Quick,
            dir: None,
            keys: vec![],
            hits: vec![entry(100.), entry(0.001), entry(0.002)],
        };
        let candidates = vec![
            Evaluation {
                id: "first".into(),
                passed: true,
                timings: vec![timing(0.001)],
            },
            Evaluation {
                id: "next".into(),
                passed: true,
                timings: vec![timing(0.002)],
            },
        ];
        let mut first = Measurements::default();
        let mut next = Measurements::default();
        let thresholds = crate::manifest::Thresholds::default();
        assert_eq!(
            session
                .select(&[timing(100.)], &candidates, &[&first, &next], thresholds)
                .winner,
            "original"
        );
        first.cache_confirmation =
            Some(CacheConfirmation::incomplete("quick budget reached".into()));
        assert_eq!(
            session
                .select(&[timing(100.)], &candidates, &[&first, &next], thresholds)
                .winner,
            "original"
        );
        next.cache_confirmation = Some(CacheConfirmation::measured(
            &[1],
            &[vec![100.; 3]],
            &[vec![10.; 3]],
            thresholds,
            Mode::Quick,
        ));
        assert_eq!(
            session
                .select(&[timing(100.)], &candidates, &[&first, &next], thresholds)
                .winner,
            "next"
        );
        // Both pairs qualify, but without common batches nothing ranks them.
        first.cache_confirmation = Some(CacheConfirmation::measured(
            &[1],
            &[vec![100.; 3]],
            &[vec![50.; 3]],
            thresholds,
            Mode::Quick,
        ));
        assert_eq!(
            session
                .select(&[timing(100.)], &candidates, &[&first, &next], thresholds)
                .winner,
            "first"
        );
        let first_points = [vec![50.; 8]];
        let next_points = [vec![10., 10., 10., 70., 70., 70., 70., 70.]];
        let evidence = |points: &[Vec<f64>], count| {
            let mut confirmation = CacheConfirmation::measured(
                &[1],
                &[vec![100.; 8]],
                points,
                thresholds,
                Mode::Quick,
            );
            assert!(confirmation.confirmed);
            confirmation.set_common_batches(points, &[count], Mode::Quick);
            Some(confirmation)
        };
        first.cache_confirmation = evidence(&first_points, 8);
        next.cache_confirmation = evidence(&next_points, 8);
        assert_eq!(
            session
                .select(&[timing(100.)], &candidates, &[&first, &next], thresholds)
                .winner,
            "next", // Same three batches: 10 < 50, despite the adaptive tail's median of 70.
        );
        next.cache_confirmation = evidence(&next_points, 1);
        assert_eq!(
            session
                .select(&[timing(100.)], &candidates, &[&first, &next], thresholds)
                .winner,
            "first", // Same seeds, different counts: no timing comparison.
        );
        let mixed = Session {
            mode: Mode::Quick,
            dir: None,
            keys: vec![],
            hits: vec![None, entry(0.002), None],
        };
        let mixed_candidates = [
            Evaluation {
                id: "first".into(),
                passed: true,
                timings: vec![timing(0.002)],
            },
            Evaluation {
                id: "next".into(),
                passed: true,
                timings: vec![timing(10.)],
            },
        ];
        let decision = mixed.select(
            &[timing(100.)],
            &mixed_candidates,
            &[&first, &next],
            thresholds,
        );
        assert_eq!(decision.winner, "first"); // No numeric rank across primary/finalist data.
        assert_eq!(
            mixed
                .cached_not_selected_reason(
                    2,
                    &next,
                    &[timing(100.)],
                    &mixed_candidates[1],
                    thresholds,
                    &decision,
                )
                .as_deref(),
            Some("another qualifying candidate was selected: first")
        );
        // Three samples and both unchanged floors are mandatory.
        assert!(
            !CacheConfirmation::measured(
                &[1],
                &[vec![100.; 2]],
                &[vec![10.; 2]],
                thresholds,
                Mode::Quick
            )
            .confirmed
        );
        assert!(
            !CacheConfirmation::measured(
                &[1],
                &[vec![100.; 3]],
                &[vec![95.; 3]],
                thresholds,
                Mode::Quick
            )
            .confirmed
        );
        assert!(
            !CacheConfirmation::measured(
                &[1],
                &[vec![1.; 3]],
                &[vec![0.5; 3]],
                thresholds,
                Mode::Quick
            )
            .confirmed
        );
        // A discarded hint is still unconfirmed, not a new measurement.
        let parsed=crate::manifest::parse(&serde_json::to_vec(&json!({"version":1,"language":"js","known_fixes":{"enabled":false},"original":{"entry":"f","code":"function f(x){return x;}"},"candidates":[{"id":"first","source":"agent","code":"function f(x){return x;}"}],"inputs":{"seed":42,"cases":[{"args":[1]}],"types":[{"type":"number","domain":"integer"}],"generated_sizes":[2,8,24]}})).unwrap()).unwrap();
        let mut report = Report::step1(&parsed, Mode::Quick);
        report.candidates[0].status = "failed";
        report.candidates[0].reason = Some("post-checks incomplete".into());
        report.candidates[0].measurements.cache_confirmation =
            Some(CacheConfirmation::incomplete("quick budget reached".into()));
        report.refresh_timing_sources(&session);
        assert_eq!(
            report.candidates[0].timings,
            "cached (unconfirmed, not selected)"
        );
        assert_eq!(
            report.candidates[0].not_selected_reason.as_deref(),
            Some("not selected: unconfirmed cached timing")
        );
        assert_eq!(
            report.candidates[0].reason.as_deref(),
            Some("post-checks incomplete")
        );
    }
    #[test]
    fn configured_request_timeout_is_part_of_the_cache_key() {
        let parse = |limits: Option<serde_json::Value>| {
            let mut manifest = json!({"version":1,"language":"js","original":{"entry":"f","code":"function f(x){return x;}"},"candidates":[{"id":"copy","source":"agent","code":"function f(x){return x;}"}],"inputs":{"seed":42,"cases":[{"args":[1]}],"generated_sizes":[2,8,24]}});
            if let Some(limits) = limits {
                manifest["limits"] = limits;
            }
            crate::manifest::parse(&serde_json::to_vec(&manifest).unwrap()).unwrap()
        };
        let omitted = parse(None);
        let empty = parse(Some(json!({})));
        let five = parse(Some(json!({"request_timeout_ms":5000})));
        let twelve = parse(Some(json!({"request_timeout_ms":12000})));
        let twenty = parse(Some(json!({"request_timeout_ms":20000})));
        for mode in [Mode::Quick, Mode::Precise] {
            let key = |parsed: &ParsedManifest| keys(parsed, "runtime", None, mode);
            // No configured timeout keeps the legacy key.
            assert_eq!(key(&omitted), key(&empty));
            assert_ne!(key(&omitted), key(&five));
            assert_ne!(key(&five), key(&twelve));
            assert_ne!(omitted.hash, five.hash);
            assert_ne!(five.hash, twelve.hash);
        }
        // Precise uses the configured value; quick clamps both to the 8 s
        // budget, so their quick keys describe the same effective timeout.
        assert_ne!(
            keys(&twelve, "runtime", None, Mode::Precise),
            keys(&twenty, "runtime", None, Mode::Precise)
        );
        assert_eq!(
            keys(&twelve, "runtime", None, Mode::Quick),
            keys(&twenty, "runtime", None, Mode::Quick)
        );
        assert_eq!(twelve.manifest.request_timeout_ms(Mode::Quick), 8000);
        assert_eq!(twelve.manifest.request_timeout_ms(Mode::Precise), 12000);
        assert_eq!(omitted.manifest.request_timeout_ms(Mode::Quick), 2000);
        assert_eq!(omitted.manifest.request_timeout_ms(Mode::Precise), 5000);
    }
}
