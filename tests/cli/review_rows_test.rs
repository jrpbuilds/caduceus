use super::parse_result_document;

#[test]
fn unsupported_v2_document_surfaces_parse_error() {
    // Schema v2 blobs are no longer a supported shape: the rows
    // layer surfaces them as an unsupported-version parse error,
    // never as rendered verdict/summary.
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
    let err = parse_error.expect("unsupported-version parse error");
    assert!(
        err.starts_with("unsupported schema_version 2"),
        "err: {err}"
    );
}
