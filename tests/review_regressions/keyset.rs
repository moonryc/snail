use super::*;
fn generated(sql: &str) -> snail::manifest::ParsedManifest {
    let input = json!({"version":1,"language":"sql","original":{"code":sql},"candidates":[],"inputs":{"cases":[{"args":[1,1]}]},"postgres":{"template":"fixture","scales":[{"size":16,"args":[1,1],"jitter":[1,1]},{"size":64,"args":[1,1],"jitter":[1,1]},{"size":256,"args":[1,1],"jitter":[1,1]}],"parameters":[{"type":"int"},{"type":"int"}]}});
    let mut parsed = snail::manifest::parse(input.to_string().as_bytes()).unwrap();
    snail::known_fixes::generate(&mut parsed, snail::known_fixes::Switch::On);
    parsed
}
#[test]
fn mixed_directions_and_inclusive_prefixes_do_not_propose_wrong_rows() {
    for sql in [
        "SELECT a,b FROM entries WHERE a>$1 OR(a=$1 AND b<$2) ORDER BY a ASC,b DESC LIMIT 8",
        "SELECT a,b FROM entries WHERE a>=$1 OR(a=$1 AND b>$2) ORDER BY a,b LIMIT 8",
    ] {
        let parsed = generated(sql);
        assert!(
            !parsed
                .manifest
                .candidates
                .iter()
                .any(|c| c.id == "kf:keyset-row-compare")
        );
    }
}
#[test]
fn observed_predicate_shapes_do_not_prove_nonnull_schema() {
    let parsed =
        generated("SELECT a,b FROM entries WHERE a>$1 OR(a=$1 AND b>$2) ORDER BY a,b LIMIT 8");
    let rule = parsed
        .known_fix_rules
        .iter()
        .find(|r| r.rule == "keyset-row-compare")
        .unwrap();
    assert_eq!(rule.status, "skipped");
    assert!(rule.reason.contains("NOT NULL"));
    assert!(rule.candidate_id.is_none());
}
