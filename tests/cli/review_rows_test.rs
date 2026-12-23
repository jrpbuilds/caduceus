use super::parse_result_document;

#[test]
fn invalid_v2_document_surfaces_validation_parse_error() {
    // #829 G3 (gen-1 on #984): a v2 document that deserialises
    // but fails validation (success status with no review)
    // surfaces as a parse error at the rows layer, never as
    // rendered verdict/summary. The store rejects such rows
    // earlier (pinned in review_cli_test); this pins the
    // defense-in-depth branch directly.
    let doc = serde_json::json!({
        "schema_version": 2,
        "status": "success",
        "review": null,
        "meta": {
            "engine_version": "test-1",
            "finder_model": null,
            "verifier_model": null,
            "synth_model": null,
            "usage": null,
            "tool_calls": 0,
            "started_at": null,
            "finished_at": null,
            "migrated_from_schema_version": null
        }
    })
    .to_string();
    let (status, verdict, summary, parse_error) = parse_result_document(&doc);
    assert_eq!((status, verdict, summary), (None, None, None));
    let err = parse_error.expect("validation parse error");
    assert!(err.starts_with("schema v2 validation:"), "err: {err}");
}
