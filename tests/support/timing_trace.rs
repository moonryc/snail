//! Assertions over dispatch metadata only; no private worker responses.
use serde_json::Value;

pub fn actor<'a>(report: &'a Value, role: &str, pair: Option<u64>, variant: u64) -> &'a Value {
    let trace = &report["timing_trace"];
    assert_eq!(trace["truncated"], false, "{trace}");
    let mut actors = trace["actors"].as_array().unwrap().iter().filter(|a| {
        a["role"] == role && a["pair"] == serde_json::json!(pair) && a["variant"] == variant
    });
    let actor = actors
        .next()
        .unwrap_or_else(|| panic!("missing {role} {pair:?}/{variant}: {trace}"));
    assert!(actors.next().is_none(), "duplicate actor: {trace}");
    actor
}

pub fn count(actor: &Value, operation: &str) -> u64 {
    actor["operations"][operation].as_u64().unwrap_or(0)
}

pub fn assert_measured_pair(left: &Value, right: &Value, native: bool) -> u64 {
    assert_eq!(left["sha256"], right["sha256"], "{left}\n{right}");
    assert_eq!(left["sha256"].as_str().unwrap().len(), 64);
    assert_eq!(left["events"], right["events"], "{left}\n{right}");
    assert_eq!(left["operations"], right["operations"], "{left}\n{right}");
    assert_eq!(count(left, "check"), 2, "{left}");
    let batches = count(left, "prepare");
    assert!(batches > 2, "only calibration or no batches: {left}");
    let expected_events = if native {
        assert_eq!(count(left, "native_sample"), batches, "{left}");
        assert_eq!(count(left, "batch_result"), batches, "{left}");
        2 + 3 * batches
    } else {
        assert_eq!(count(left, "sample"), batches, "{left}");
        2 + 2 * batches
    };
    // No oracle, diagnostics, seed replay, or other requests on timed actors.
    assert_eq!(left["events"], expected_events, "{left}");
    batches
}
