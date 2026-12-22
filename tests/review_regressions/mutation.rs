use super::*;

#[test]
fn equal_returns_do_not_hide_different_argument_mutation() {
    let root=tempfile::tempdir().unwrap();
    let input:Value=serde_json::from_str(include_str!("mutation.json")).unwrap();
    let report=run(root.path(),&input);
    assert_eq!(report["candidates"][0]["status"],"failed");
    assert!(report["candidates"][0]["reason"].as_str().unwrap().contains("mutates its arguments differently"));
}
