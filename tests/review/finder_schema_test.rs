use super::*;

fn assert_no_numeric_bounds(value: &serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, child) in map {
                assert!(
                    key != "minimum" && key != "maximum",
                    "candidate_schema must not carry numeric bound {key:?}"
                );
                assert_no_numeric_bounds(child);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                assert_no_numeric_bounds(item);
            }
        }
        _ => {}
    }
}

#[test]
fn candidate_schema_has_no_numeric_bounds() {
    assert_no_numeric_bounds(&candidate_schema());
}
