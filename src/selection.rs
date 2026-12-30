//! Pure selection seam: no execution, I/O, clocks, or randomness.
use serde::{Deserialize, Serialize};

use crate::{Mode, manifest::Thresholds};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ConfidenceRange {
    pub lower: f64,
    pub upper: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Timing {
    #[serde(default)]
    pub samples: usize,
    pub size: u64,
    pub median_us: f64,
    pub confidence_us: ConfidenceRange,
}

#[derive(Debug)]
pub struct Evaluation {
    pub id: String,
    pub passed: bool,
    pub timings: Vec<Timing>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Decision {
    pub winner: String,
    pub reason: String,
    /// Actionable next step for a retained original (e.g. `baseline_timeout`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guidance: Option<String>,
}

impl Decision {
    pub fn original(reason: &str) -> Self {
        Self {
            winner: "original".to_owned(),
            reason: reason.to_owned(),
            guidance: None,
        }
    }
}

const MAX_PRECISE_ROUNDS: usize = 128;

pub(crate) fn maximum_samples(mode: Mode) -> usize {
    match mode {
        Mode::Quick => minimum_samples(Mode::Quick),
        Mode::Precise => MAX_PRECISE_ROUNDS,
    }
}

/// Rank and actual fixed-n IID coverage of the shared sign interval.
/// Adaptive stopping and dependent runtime noise do not acquire this guarantee.
pub(crate) fn median_interval_parameters(n: usize) -> Option<(usize, f64)> {
    if !(3..=MAX_PRECISE_ROUNDS).contains(&n) {
        return None;
    }
    let mut tail = 2_f64.powi(-(n as i32));
    let mut mass = tail;
    let mut k = 0;
    while k + 1 < n / 2 {
        let next = mass * (n - k) as f64 / (k + 1) as f64;
        if 2.0 * (tail + next) > 0.05 {
            break;
        }
        tail += next;
        mass = next;
        k += 1;
    }
    Some((k, 1.0 - 2.0 * tail))
}
pub(crate) fn confidence_level(timings: &[Timing]) -> Option<f64> {
    if timings.is_empty() {
        return None;
    }
    timings.iter().try_fold(1.0_f64, |level, t| {
        Some(level.min(median_interval_parameters(t.samples)?.1))
    })
}
/// A stopping hint, not authorization: either conservative gains clear both
/// floors, or even the optimistic bounds cannot clear them.
pub(crate) fn bounds_decided(
    base: &Timing,
    candidate: &Timing,
    thresholds: Thresholds,
    mode: Mode,
) -> bool {
    if !thresholds.is_valid()
        || !valid_timings(std::slice::from_ref(base))
        || !valid_timings(std::slice::from_ref(candidate))
        || base.samples.min(candidate.samples) < minimum_samples(mode)
    {
        return false;
    }
    let conservative = base.confidence_us.lower - candidate.confidence_us.upper;
    let optimistic = base.confidence_us.upper - candidate.confidence_us.lower;
    (at_least(
        conservative,
        base.confidence_us.lower * thresholds.min_relative_gain,
    ) && at_least(conservative, thresholds.min_absolute_gain_us))
        || !at_least(
            optimistic,
            base.confidence_us.upper * thresholds.min_relative_gain,
        )
        || !at_least(optimistic, thresholds.min_absolute_gain_us)
}

fn valid_timings(timings: &[Timing]) -> bool {
    !timings.is_empty()
        && timings.windows(2).all(|w| w[0].size < w[1].size)
        && timings.iter().all(|t| {
            t.size > 0
                && t.median_us.is_finite()
                && t.median_us > 0.0
                && t.confidence_us.lower.is_finite()
                && t.confidence_us.upper.is_finite()
                && t.confidence_us.lower >= 0.0
                && t.confidence_us.lower <= t.median_us
                && t.median_us <= t.confidence_us.upper
        })
}

/// Fixed relative small-size allowance, paired with the absolute gain floor.
pub const MAX_SMALL_SIZE_REGRESSION: f64 = 0.05;

/// Relative numerical tolerance for inclusive timing comparisons, not permission
/// to lower the manifest's plan floors. Scaling to the compared gains avoids
/// making the absolute floor depend on the baseline's magnitude.
const COMPARISON_RELATIVE_TOLERANCE: f64 = 1e-9;

fn at_least(actual: f64, required: f64) -> bool {
    actual >= required
        || required - actual <= actual.abs().max(required.abs()) * COMPARISON_RELATIVE_TOLERANCE
}

/// A deciding-size interval is resolved at the existing five-percent
/// maximum endpoint distance from its median. Sampling may aim tighter.
pub fn interval_resolved(t: &Timing) -> bool {
    valid_timings(std::slice::from_ref(t))
        && at_least(
            t.median_us * 0.05,
            (t.confidence_us.upper - t.median_us).max(t.median_us - t.confidence_us.lower),
        )
}

/// One qualification path for selection and diagnostic explanations. An absolute
/// allowance prevents tiny, relatively large regressions from rejecting wins.
fn qualification_failure(
    original: &[Timing],
    candidate: &Evaluation,
    thresholds: Thresholds,
    mode: Mode,
) -> Option<String> {
    if !thresholds.is_valid() || !valid_timings(original) {
        return Some("baseline timings or thresholds invalid/unavailable".to_owned());
    }
    if !candidate.passed {
        return Some("candidate failed correctness, style, or sampling".to_owned());
    }
    if candidate.id.trim().is_empty() || candidate.id == "original" {
        return Some("invalid candidate id".to_owned());
    }
    if !valid_timings(&candidate.timings)
        || candidate.timings.len() != original.len()
        || original
            .iter()
            .zip(&candidate.timings)
            .any(|(b, t)| b.size != t.size)
    {
        return Some("incomplete, invalid, or mismatched timings".to_owned());
    }
    let n = original
        .last()
        .unwrap()
        .samples
        .min(candidate.timings.last().unwrap().samples);
    let minimum = minimum_samples(mode);
    if n < minimum {
        return Some(format!("too few samples ({n}<{minimum})"));
    }
    let required = if matches!(mode, Mode::Precise) {
        0.95
    } else {
        0.75
    };
    if [original.last().unwrap(), candidate.timings.last().unwrap()]
        .iter()
        .any(|t| {
            median_interval_parameters(t.samples)
                .is_none_or(|(_, level)| !at_least(level, required))
        })
    {
        return Some("interval coverage below required level".into());
    }
    for (base, measured) in original
        .iter()
        .zip(&candidate.timings)
        .take(original.len() - 1)
    {
        let regression = measured.median_us - base.median_us;
        if !at_least(
            base.median_us * (1.0 + MAX_SMALL_SIZE_REGRESSION),
            measured.median_us,
        ) && !at_least(thresholds.min_absolute_gain_us, regression)
        {
            return Some(format!(
                "regression at size {}: +{:.3} us (+{:.2}%) exceeds 5% AND {:.3} us",
                base.size,
                regression,
                regression / base.median_us * 100.0,
                thresholds.min_absolute_gain_us
            ));
        }
    }
    let base = original.last().unwrap(); // Nonempty, valid, matching sets above.
    let measured = candidate.timings.last().unwrap();
    let gain = base.median_us - measured.median_us;
    if base.median_us < thresholds.min_absolute_gain_us
        && measured.median_us < thresholds.min_absolute_gain_us
    {
        return Some(format!(
            "largest size below the measurable floor ({:.3} us); no speedup verdict",
            thresholds.min_absolute_gain_us
        ));
    }
    if gain <= 0.0 {
        return Some(if gain == 0.0 {
            "largest size: no measured speedup".to_owned()
        } else {
            format!(
                "largest size: {:.2}× slower ({:+.2}% time)",
                measured.median_us / base.median_us,
                (measured.median_us / base.median_us - 1.0) * 100.0
            )
        });
    }
    if !at_least(gain, base.median_us * thresholds.min_relative_gain) {
        return Some(format!(
            "largest size gain {:.2}% < {:.2}%",
            gain / base.median_us * 100.0,
            thresholds.min_relative_gain * 100.0
        ));
    }
    if !at_least(gain, thresholds.min_absolute_gain_us) {
        return Some(format!(
            "largest size gain {:.3} us < {:.3} us",
            gain, thresholds.min_absolute_gain_us
        ));
    }
    let conservative_gain = base.confidence_us.lower - measured.confidence_us.upper;
    if !at_least(
        conservative_gain,
        base.confidence_us.lower * thresholds.min_relative_gain,
    ) || !at_least(conservative_gain, thresholds.min_absolute_gain_us)
    {
        return Some("conservative gain below the floors".into());
    }
    None
}

/// Explain a non-winner using exactly the selector's qualification predicates.
/// Failed execution's more specific diagnostic may be supplied by the caller.
pub fn not_selected_reason(
    original: &[Timing],
    candidate: &Evaluation,
    thresholds: Thresholds,
    decision: &Decision,
    mode: Mode,
) -> Option<String> {
    if candidate.id == decision.winner {
        return None;
    }
    qualification_failure(original, candidate, thresholds, mode).or_else(|| {
        Some(if decision.winner == "original" {
            format!("selection unavailable: {}", decision.reason)
        } else {
            format!(
                "slower than winner {} at largest size, or tied and later in manifest order",
                decision.winner
            )
        })
    })
}

/// Require resolved deciding intervals and both inclusive gain floors from
/// the candidate upper bound to baseline lower bound, as well as median floors.
/// A smaller-size regression disqualifies only when BOTH >5% and >the absolute
/// floor. Among qualifiers, lowest largest-size median wins; manifest order ties.
pub fn select(
    original: &[Timing],
    candidates: &[Evaluation],
    thresholds: Thresholds,
    mode: Mode,
) -> Decision {
    if !thresholds.is_valid() || !valid_timings(original) {
        return Decision::original("invalid_baseline_or_thresholds");
    }
    let mut winner = None;
    let mut best_largest_median = f64::INFINITY;
    for candidate in candidates {
        if qualification_failure(original, candidate, thresholds, mode).is_some() {
            continue;
        }
        let largest_median = candidate.timings.last().unwrap().median_us;
        if largest_median < best_largest_median {
            winner = Some(candidate.id.clone());
            best_largest_median = largest_median;
        }
    }
    match winner {
        Some(winner) => Decision {
            winner,
            reason: "gain_thresholds_met_at_largest_size".to_owned(),
            guidance: None,
        },
        None => Decision::original("no_qualifying_candidate"),
    }
}

pub fn minimum_samples(mode: Mode) -> usize {
    if matches!(mode, Mode::Precise) { 8 } else { 3 }
}

#[cfg(test)]
mod tests {
    #[test]
    fn actual_order_statistic_coverage_is_reported_not_clipped() {
        assert_eq!(median_interval_parameters(3), Some((0, 0.75)));
        assert_eq!(median_interval_parameters(8), Some((0, 0.9921875)));
        assert!(median_interval_parameters(2).is_none());
        assert!(median_interval_parameters(MAX_PRECISE_ROUNDS + 1).is_none());
        for n in 8..=MAX_PRECISE_ROUNDS {
            let (_, level) = median_interval_parameters(n).unwrap();
            assert!((0.95..1.0).contains(&level));
        }
    }
    #[test]
    fn wide_but_separated_order_statistic_intervals_win() {
        let base =
            crate::execution::summarize(16, &[80.0, 90.0, 95.0, 100.0, 100.0, 105.0, 110.0, 120.0])
                .unwrap();
        let measured =
            crate::execution::summarize(16, &[15.0, 18.0, 19.0, 20.0, 20.0, 21.0, 22.0, 25.0])
                .unwrap();
        assert!(!interval_resolved(&base));
        assert!(!interval_resolved(&measured));
        let candidate = Evaluation {
            id: "rewrite".into(),
            passed: true,
            timings: vec![measured],
        };
        for mode in [Mode::Quick, Mode::Precise] {
            assert!(bounds_decided(
                &base,
                &candidate.timings[0],
                Thresholds::default(),
                mode
            ));
            assert_eq!(
                select(
                    std::slice::from_ref(&base),
                    std::slice::from_ref(&candidate),
                    Thresholds::default(),
                    mode
                )
                .winner,
                "rewrite"
            );
        }
    }
    #[test]
    fn narrow_overlapping_order_statistic_intervals_lose() {
        let base = crate::execution::summarize(
            16,
            &[99.0, 99.5, 100.0, 100.0, 100.0, 100.0, 100.5, 101.0],
        )
        .unwrap();
        let measured =
            crate::execution::summarize(16, &[98.5, 99.0, 99.5, 99.5, 99.5, 99.5, 100.0, 100.5])
                .unwrap();
        assert!(interval_resolved(&base));
        assert!(interval_resolved(&measured));
        assert!(base.confidence_us.lower < measured.confidence_us.upper);
        let candidate = Evaluation {
            id: "rewrite".into(),
            passed: true,
            timings: vec![measured],
        };
        for mode in [Mode::Quick, Mode::Precise] {
            assert!(bounds_decided(
                &base,
                &candidate.timings[0],
                Thresholds::default(),
                mode
            ));
            assert_eq!(
                select(
                    std::slice::from_ref(&base),
                    std::slice::from_ref(&candidate),
                    Thresholds::default(),
                    mode
                )
                .winner,
                "original"
            );
        }
    }
    #[test]
    fn a_resolved_but_insufficient_conservative_gain_has_its_own_reason() {
        let mut base = timings([100.0; 3]);
        base.truncate(1);
        base[0].confidence_us = ConfidenceRange {
            lower: 95.0,
            upper: 105.0,
        };
        let mut measured = timings([85.0; 3]);
        measured.truncate(1);
        measured[0].confidence_us = ConfidenceRange {
            lower: 80.75,
            upper: 89.25,
        };
        let candidate = Evaluation {
            id: "rewrite".into(),
            passed: true,
            timings: measured,
        };
        let decision = select(
            &base,
            std::slice::from_ref(&candidate),
            Thresholds::default(),
            Mode::Precise,
        );
        assert_eq!(decision.winner, "original");
        assert_eq!(
            not_selected_reason(
                &base,
                &candidate,
                Thresholds::default(),
                &decision,
                Mode::Precise
            )
            .as_deref(),
            Some("conservative gain below the floors")
        );
    }
    #[test]
    fn precise_requires_eight_samples_from_each_deciding_variant() {
        for (baseline_n, candidate_n) in [(3, 3), (7, 7), (3, 8), (7, 8), (8, 3), (8, 7), (8, 8)] {
            let mut base = timings([100.0; 3]);
            base.truncate(1);
            base[0].samples = baseline_n;
            let mut measured = timings([80.0; 3]);
            measured.truncate(1);
            measured[0].samples = candidate_n;
            let candidate = Evaluation {
                id: "rewrite".into(),
                passed: true,
                timings: measured,
            };
            let decision = select(
                &base,
                std::slice::from_ref(&candidate),
                Thresholds::default(),
                Mode::Precise,
            );
            if baseline_n.min(candidate_n) < 8 {
                assert_eq!(decision.winner, "original");
                assert_eq!(
                    not_selected_reason(
                        &base,
                        &candidate,
                        Thresholds::default(),
                        &decision,
                        Mode::Precise
                    )
                    .unwrap(),
                    format!("too few samples ({}<8)", baseline_n.min(candidate_n))
                );
            } else {
                assert_eq!(decision.winner, "rewrite");
            }
            assert_eq!(
                select(&base, &[candidate], Thresholds::default(), Mode::Quick).winner,
                "rewrite"
            );
        }
    }

    use super::*;

    fn timings(medians: [f64; 3]) -> Vec<Timing> {
        medians
            .into_iter()
            .enumerate()
            .map(|(i, median)| Timing {
                samples: 8,
                size: 10_u64.pow(i as u32 + 1),
                median_us: median,
                confidence_us: ConfidenceRange {
                    // Point intervals isolate threshold boundary contracts;
                    // uncertainty has dedicated synthetic-sample tests.
                    lower: median,
                    upper: median,
                },
            })
            .collect()
    }

    fn candidate(id: &str, medians: [f64; 3]) -> Evaluation {
        Evaluation {
            id: id.to_owned(),
            passed: true,
            timings: timings(medians),
        }
    }

    fn choose(candidates: &[Evaluation]) -> Decision {
        select(
            &timings([100.0, 200.0, 300.0]),
            candidates,
            Thresholds::default(),
            Mode::Precise,
        )
    }

    #[test]
    fn slowdown_and_noise_are_not_negative_percent_gains() {
        for (a, b, expected) in [
            (0.2, 0.45, "below the measurable floor"),
            (10.0, 22.4, "2.24× slower"),
            (10.0, 10.0, "no measured speedup"),
        ] {
            let base = timings([10.0, 10.0, a]);
            let rewrite = candidate("rewrite", [10.0, 10.0, b]);
            let decision = select(
                &base,
                std::slice::from_ref(&rewrite),
                Thresholds::default(),
                Mode::Precise,
            );
            let reason = not_selected_reason(
                &base,
                &rewrite,
                Thresholds::default(),
                &decision,
                Mode::Precise,
            )
            .unwrap();
            assert!(reason.contains(expected), "{reason}");
            assert!(!reason.contains("gain -"), "{reason}");
        }
    }

    #[test]
    fn unresolved_synthetic_samples_cannot_win_on_medians() {
        let base =
            crate::execution::summarize(16, &[732.0, 780.0, 810.0, 856.0, 880.0, 943.0].repeat(4))
                .unwrap();
        let measured =
            crate::execution::summarize(16, &[695.0, 710.0, 725.0, 731.0, 790.0, 854.0].repeat(4))
                .unwrap();
        assert!(base.median_us - measured.median_us >= base.median_us * 0.1);
        let candidate = Evaluation {
            id: "memo".into(),
            passed: true,
            timings: vec![measured],
        };
        let decision = select(
            std::slice::from_ref(&base),
            std::slice::from_ref(&candidate),
            Thresholds::default(),
            Mode::Precise,
        );
        assert_eq!(decision.winner, "original");
        assert_eq!(
            not_selected_reason(
                &[base],
                &candidate,
                Thresholds::default(),
                &decision,
                Mode::Precise
            )
            .as_deref(),
            Some("conservative gain below the floors")
        );
    }
    #[test]
    fn resolved_intervals_must_clear_conservative_gain_floors() {
        let base =
            crate::execution::summarize(16, &[990.0, 995.0, 1000.0, 1005.0, 1010.0]).unwrap();
        for (samples, expected) in [
            ([880.0, 890.0, 895.0, 900.0, 909.0], "original"),
            ([880.0, 882.0, 885.0, 887.0, 891.0], "rewrite"),
        ] {
            let measured = crate::execution::summarize(16, &samples).unwrap();
            let candidate = Evaluation {
                id: "rewrite".into(),
                passed: true,
                timings: vec![measured],
            };
            assert_eq!(
                select(
                    std::slice::from_ref(&base),
                    &[candidate],
                    Thresholds::default(),
                    Mode::Quick
                )
                .winner,
                expected
            );
        }
        let base = crate::execution::summarize(16, &[3.29, 3.295, 3.3, 3.305, 3.31]).unwrap();
        let measured = crate::execution::summarize(16, &[2.28, 2.285, 2.29, 2.295, 2.3]).unwrap();
        assert_eq!(
            select(
                &[base],
                &[Evaluation {
                    id: "rewrite".into(),
                    passed: true,
                    timings: vec![measured]
                }],
                Thresholds::default(),
                Mode::Quick
            )
            .winner,
            "original"
        );
    }
    #[test]
    fn exact_threshold_is_inclusive() {
        assert_eq!(choose(&[candidate("a", [90.0, 180.0, 270.0])]).winner, "a");
    }

    #[test]
    fn fractional_threshold_boundaries_are_inclusive_but_not_materially_lower() {
        for (baseline, rewritten, expected) in [
            (10.1, 9.09, "a"),           // exactly 10%, just over 1us
            (3.3, 2.3, "a"),             // exactly 1us, over 10%
            (10.1, 9.09001, "original"), // below relative floor beyond roundoff
            (3.3, 2.30001, "original"),  // below absolute floor beyond roundoff
        ] {
            assert_eq!(
                select(
                    &timings([baseline; 3]),
                    &[candidate("a", [rewritten; 3])],
                    Thresholds::default(),
                    Mode::Precise
                )
                .winner,
                expected,
                "{baseline} -> {rewritten}"
            );
        }
    }

    #[test]
    fn largest_size_only_win_is_selected() {
        let decision = choose(&[candidate("a", [100.0, 205.0, 6.0])]);
        assert_eq!(decision.winner, "a");
        assert_eq!(decision.reason, "gain_thresholds_met_at_largest_size");
    }

    #[test]
    fn smaller_sizes_accept_relative_or_absolute_allowance() {
        assert_eq!(choose(&[candidate("a", [105.0, 210.0, 6.0])]).winner, "a");
        for medians in [[105.001, 200.0, 6.0], [100.0, 210.001, 6.0]] {
            assert_eq!(choose(&[candidate("a", medians)]).winner, "original");
        }
    }

    #[test]
    fn hand_measured_dedupe_win_allows_sub_microsecond_small_regression() {
        let mut base = timings([0.49, 106.0, 8078.0]);
        let mut rewrite = candidate("set", [1.35, 34.6, 473.0]);
        for (b, size) in base.iter_mut().zip([10, 1000, 10000]) {
            b.size = size;
        }
        for (t, size) in rewrite.timings.iter_mut().zip([10, 1000, 10000]) {
            t.size = size;
        }
        let decision = select(
            &base,
            std::slice::from_ref(&rewrite),
            Thresholds::default(),
            Mode::Precise,
        );
        assert_eq!(decision.winner, "set");
        assert_eq!(
            not_selected_reason(
                &base,
                &rewrite,
                Thresholds::default(),
                &decision,
                Mode::Precise
            ),
            None
        );
    }

    #[test]
    fn two_microseconds_and_fifty_percent_small_regression_still_loses() {
        let base = timings([4.0, 106.0, 8078.0]);
        let rewrite = candidate("set", [6.0, 34.6, 473.0]);
        let decision = select(
            &base,
            std::slice::from_ref(&rewrite),
            Thresholds::default(),
            Mode::Precise,
        );
        assert_eq!(decision.winner, "original");
        let reason = not_selected_reason(
            &base,
            &rewrite,
            Thresholds::default(),
            &decision,
            Mode::Precise,
        )
        .unwrap();
        assert!(
            reason.contains("regression at size 10: +2.000 us (+50.00%)"),
            "{reason}"
        );
    }

    #[test]
    fn absolute_regression_allowance_is_inclusive_configured_and_tolerant() {
        for (base, rewrite, allowance, winner) in [
            (1.0, 2.0, 1.0, "a"),
            (3.3, 4.3, 1.0, "a"),
            (3.3, 4.30001, 1.0, "original"),
            (4.0, 6.0, 2.0, "a"),
            (4.0, 6.00001, 2.0, "original"),
        ] {
            let decision = select(
                &timings([base, 100.0, 300.0]),
                &[candidate("a", [rewrite, 100.0, 200.0])],
                Thresholds {
                    min_relative_gain: 0.1,
                    min_absolute_gain_us: allowance,
                },
                Mode::Precise,
            );
            assert_eq!(
                decision.winner, winner,
                "{base} -> {rewrite}, allowance {allowance}"
            );
        }
    }

    #[test]
    fn losers_have_specific_gain_or_winner_reasons() {
        let base = timings([100.0, 200.0, 300.0]);
        let insufficient = candidate("low-gain", [100.0, 200.0, 287.4]);
        let decision = select(
            &base,
            std::slice::from_ref(&insufficient),
            Thresholds::default(),
            Mode::Precise,
        );
        assert_eq!(
            not_selected_reason(
                &base,
                &insufficient,
                Thresholds::default(),
                &decision,
                Mode::Precise
            )
            .unwrap(),
            "largest size gain 4.20% < 10.00%"
        );
        let small = timings([1.0; 3]);
        let insufficient = candidate("low-absolute-gain", [0.5; 3]);
        let decision = select(
            &small,
            std::slice::from_ref(&insufficient),
            Thresholds::default(),
            Mode::Precise,
        );
        assert!(
            not_selected_reason(
                &small,
                &insufficient,
                Thresholds::default(),
                &decision,
                Mode::Precise
            )
            .unwrap()
            .contains("0.500 us < 1.000 us")
        );
        let fast = candidate("fast", [10.0, 20.0, 100.0]);
        let slower = candidate("slower", [10.0, 20.0, 200.0]);
        let decision = select(&base, &[fast], Thresholds::default(), Mode::Precise);
        assert!(
            not_selected_reason(
                &base,
                &slower,
                Thresholds::default(),
                &decision,
                Mode::Precise
            )
            .unwrap()
            .contains("slower than winner fast")
        );
    }

    #[test]
    fn smaller_gains_cannot_replace_largest_size_gain_floor() {
        assert_eq!(
            choose(&[candidate("a", [1.0, 2.0, 271.0])]).winner,
            "original"
        );
    }

    #[test]
    fn single_supplied_size_is_the_largest_size() {
        let base = timings([100.0; 3]);
        let mut rewrite = candidate("a", [90.0; 3]);
        rewrite.timings.truncate(1);
        assert_eq!(
            select(&base[..1], &[rewrite], Thresholds::default(), Mode::Precise).winner,
            "a"
        );
    }

    #[test]
    fn requires_absolute_gain_too() {
        assert_eq!(
            select(
                &timings([1.0; 3]),
                &[candidate("a", [0.5; 3])],
                Thresholds::default(),
                Mode::Precise
            )
            .winner,
            "original"
        );
        let thresholds = Thresholds {
            min_relative_gain: 0.10,
            min_absolute_gain_us: 1.0,
        };
        assert_eq!(
            select(
                &timings([10.0; 3]),
                &[candidate("a", [9.0; 3])],
                thresholds,
                Mode::Precise
            )
            .winner,
            "a"
        );
    }

    #[test]
    fn failed_and_empty_keep_original() {
        assert_eq!(choose(&[]).winner, "original");
        let mut failed = candidate("a", [1.0; 3]);
        failed.passed = false;
        assert_eq!(choose(&[failed]).winner, "original");
    }

    #[test]
    fn fastest_largest_size_wins_and_ties_keep_first() {
        assert_eq!(
            choose(&[
                candidate("a", [50.0, 80.0, 200.0]),
                candidate("b", [80.0, 100.0, 190.0]),
                candidate("c", [10.0, 20.0, 190.0])
            ])
            .winner,
            "b"
        );
    }

    #[test]
    fn invalid_or_mismatched_measurements_never_win() {
        for median in [f64::NAN, f64::INFINITY, -1.0, 0.0] {
            assert_eq!(choose(&[candidate("a", [median; 3])]).winner, "original");
        }
        let mut bad = candidate("a", [1.0; 3]);
        bad.timings.pop();
        assert_eq!(choose(&[bad]).winner, "original");
        let mut bad = candidate("a", [1.0; 3]);
        bad.timings[0].size = 2;
        assert_eq!(choose(&[bad]).winner, "original");
        let mut bad = candidate("a", [1.0; 3]);
        bad.timings[0].confidence_us.lower = 2.0;
        assert_eq!(choose(&[bad]).winner, "original");
        let mut bad = candidate("a", [1.0; 3]);
        bad.timings[0].confidence_us.upper = f64::INFINITY;
        assert_eq!(choose(&[bad]).winner, "original");
    }

    #[test]
    fn invalid_baseline_or_thresholds_keep_original() {
        assert_eq!(
            select(&[], &[], Thresholds::default(), Mode::Precise).winner,
            "original"
        );
        assert_eq!(
            select(
                &timings([f64::NAN; 3]),
                &[],
                Thresholds::default(),
                Mode::Precise
            )
            .reason,
            "invalid_baseline_or_thresholds"
        );
        assert_eq!(
            select(
                &timings([100.0; 3]),
                &[candidate("a", [1.0; 3])],
                Thresholds {
                    min_relative_gain: f64::NAN,
                    min_absolute_gain_us: 1.0
                },
                Mode::Precise
            )
            .winner,
            "original"
        );
    }

    #[test]
    fn lower_thresholds_cannot_bypass_plan_floors() {
        for thresholds in [
            Thresholds {
                min_relative_gain: 0.0,
                min_absolute_gain_us: 1.0,
            },
            Thresholds {
                min_relative_gain: 0.1,
                min_absolute_gain_us: 0.0,
            },
        ] {
            assert_eq!(
                select(
                    &timings([10.0; 3]),
                    &[candidate("a", [1.0; 3])],
                    thresholds,
                    Mode::Precise
                )
                .reason,
                "invalid_baseline_or_thresholds"
            );
        }
    }
}
