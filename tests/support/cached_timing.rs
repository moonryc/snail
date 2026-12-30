//! Edit only the original's precise entry in a test-owned workdir.
use serde_json::{Value, json};
use std::{fs, path::Path};

pub fn inflate_original(workdir: &Path, seed: &Value, sizes: &[u64]) {
    let timings = &seed["original_measurements"]["timings_per_size"];
    assert_eq!(seed["original_measurements"]["from_cache"], false, "{seed}");
    assert_eq!(
        seed["original_measurements"]["post_timing_checks_passed"], true,
        "{seed}"
    );
    assert!(!timings.as_array().unwrap().is_empty(), "{seed}");
    let mut matches = Vec::new();
    for file in fs::read_dir(workdir.join("cache")).unwrap() {
        let path = file.unwrap().path();
        let entry: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        if &entry["timings"] == timings {
            matches.push((path, entry));
        }
    }
    assert_eq!(matches.len(), 1, "expected only the original's cache entry");
    let (path, mut entry) = matches.pop().unwrap();
    let mut changed = 0;
    for timing in entry["timings"].as_array_mut().unwrap() {
        if sizes.contains(&timing["size"].as_u64().unwrap()) {
            for key in ["/median_us", "/confidence_us/lower", "/confidence_us/upper"] {
                let field = timing.pointer_mut(key).unwrap();
                *field = json!(field.as_f64().unwrap() * 100.0);
            }
            changed += 1;
        }
    }
    assert_eq!(changed, sizes.len());
    fs::write(path, serde_json::to_vec(&entry).unwrap()).unwrap();
}

pub fn rejected_fresh_finalist<'a>(report: &'a Value, sizes: &[u64]) -> &'a Value {
    assert_eq!(report["decision"]["winner"], "original", "{report:#}");
    assert_eq!(
        report["decision"]["reason"], "no_qualifying_candidate",
        "{report:#}"
    );
    let original = &report["original_measurements"];
    let candidate = &report["candidates"][0];
    assert_eq!(candidate["status"], "passed", "{report:#}");
    assert_eq!(candidate["timings"], "cached (unconfirmed, not selected)");
    assert_eq!(
        candidate["not_selected_reason"],
        "not selected: unconfirmed cached timing"
    );
    let measurements = &candidate["measurements"];
    for actor in [original, measurements] {
        assert_eq!(actor["from_cache"], true, "{report:#}");
        assert_eq!(actor["post_timing_checks_passed"], true, "{report:#}");
        assert!(
            actor["timed_calls_checked"].as_u64().unwrap() > 0,
            "{report:#}"
        );
    }
    // Only nominees have confirmation evidence. Incomplete or budget-refused
    // confirmations must not count as this proof.
    let proof = &measurements["cache_confirmation"];
    assert_eq!(proof["confirmed"], false, "{report:#}");
    let smaller = proof["smaller_sizes"].as_array().unwrap();
    assert_eq!(smaller.len() + 1, sizes.len(), "{proof:#}");
    for (point, &size) in smaller.iter().chain(std::iter::once(proof)).zip(sizes) {
        assert!(point["samples"].as_u64().unwrap() >= 8, "{proof:#}");
        assert_eq!(point["original"]["size"], size, "{proof:#}");
        assert_eq!(point["candidate"]["size"], size, "{proof:#}");
    }
    let reason = proof["reason"].as_str().unwrap();
    assert!(
        reason.starts_with("largest size")
            || reason.starts_with("regression at size ")
            || reason == "conservative gain below the floors",
        "{proof:#}"
    );
    proof
}
