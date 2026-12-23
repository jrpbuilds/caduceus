//! Auto-merge refusal pin. (The lifecycle-matrix store tests in
//! this file were retired with the issue queue store in P6-3b,
//! #958; the audit-hook pin survives.)

use caduceus::runtime::audit::refuse_auto_merge;

#[test]
fn refuse_auto_merge_returns_error() {
    let result = refuse_auto_merge();
    assert!(result.is_err(), "refuse_auto_merge must return Err");

    let msg = result.unwrap_err().to_string();
    assert!(
        msg.to_lowercase().contains("auto-merge"),
        "error message should reference auto-merge: {msg}"
    );
    assert!(
        msg.to_lowercase().contains("human review"),
        "error message should reference human review: {msg}"
    );
}
