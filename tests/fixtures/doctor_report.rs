//! Doctor-report classification for the standalone binary's
//! canary skip-gate.
//!
//! The canary must skip (not fail) when `caduceus doctor` cannot run
//! green because the host is not configured for caduceus — while
//! still failing loudly on a malformed or contract-breaking report.
//!
//! P6-1/L10: re-keyed from the deleted Python doctor's verbose text
//! categories to the Rust `doctor --json` report
//! (`caduceus::readiness::ReadinessReport`). The Rust contract is:
//!
//! * exit `0` — report verdict `READY`, every check `pass`.
//! * exit `1` — report verdict `UNAVAILABLE`, at least one check
//!   `fail`. Every mandatory Rust check is a host-capability probe
//!   (platform/engine/mode/namespace/resources/filesystem/image/
//!   network/primitives), so a well-formed UNAVAILABLE report is an
//!   environmental (host-not-configured) outcome — the skip case.
//! * any other exit code is outside the plain-doctor contract
//!   (the 0/1/2 matrix belongs to `doctor --llm-probe`, which the
//!   canary never invokes) and fails safe.
//!
//! Fail-safe direction throughout: unparsable JSON, verdict/exit
//! mismatch, an unknown check id, or an exit-1 report with no
//! failing check all classify as Defect — format drift must never
//! widen the skip gate.

/// Classification of one doctor run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DoctorVerdict {
    /// Exit 0 with a READY report — every check healthy.
    Healthy,
    /// The host cannot support caduceus (or is not configured for
    /// it): exit 1 with a well-formed UNAVAILABLE report whose
    /// failing checks are all known host-capability probes.
    Skip(String),
    /// A malformed report, a verdict/exit mismatch, an unknown
    /// check id, or an out-of-contract exit code. The canary
    /// must fail.
    Defect(String),
}

/// The closed mandatory-check id set of the Rust doctor report
/// (`caduceus::readiness::CheckId`, snake_case wire names). An id
/// outside this set means the report shape drifted — fail safe.
const KNOWN_CHECK_IDS: &[&str] = &[
    "platform",
    "engine",
    "mode",
    "namespace",
    "resources",
    "filesystem",
    "image",
    "network",
    "primitives",
];

/// Classify a doctor run from its exit code and `--json` stdout.
///
/// `stdout` must be the JSON report of `caduceus doctor --json`.
/// Parsing never panics.
pub fn classify_doctor(exit_code: i32, stdout: &str) -> DoctorVerdict {
    match exit_code {
        0 => match parse_report(stdout) {
            Ok(verdict) if verdict == "READY" => DoctorVerdict::Healthy,
            Ok(other) => DoctorVerdict::Defect(format!(
                "doctor exited 0 but report verdict is {other:?}, not READY"
            )),
            Err(err) => DoctorVerdict::Defect(format!(
                "doctor exited 0 but stdout is not a parsable --json report: {err}"
            )),
        },
        1 => classify_unavailable(stdout),
        code => DoctorVerdict::Defect(format!(
            "doctor exited {code}, outside the plain-doctor 0/1 contract"
        )),
    }
}

/// Exit 1: skip only on a well-formed UNAVAILABLE report with at
/// least one failing check and no unknown check ids.
fn classify_unavailable(stdout: &str) -> DoctorVerdict {
    let report = match parse_report_value(stdout) {
        Ok(report) => report,
        Err(err) => {
            return DoctorVerdict::Defect(format!(
                "doctor exited 1 but stdout is not a parsable --json report: {err}"
            ));
        }
    };
    let verdict = report
        .get("verdict")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    if verdict != "UNAVAILABLE" {
        return DoctorVerdict::Defect(format!(
            "doctor exited 1 but report verdict is {verdict:?}, not UNAVAILABLE"
        ));
    }
    let Some(checks) = report.get("checks").and_then(serde_json::Value::as_array) else {
        return DoctorVerdict::Defect(
            "doctor exited 1 but report has no checks array — failing safe".to_string(),
        );
    };
    let mut saw_fail = false;
    for check in checks {
        let id = check
            .get("id")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if !KNOWN_CHECK_IDS.contains(&id) {
            return DoctorVerdict::Defect(format!(
                "doctor reported unknown check id {id:?} — failing safe.\n{stdout}"
            ));
        }
        if check.get("status").and_then(serde_json::Value::as_str) == Some("fail") {
            saw_fail = true;
        }
    }
    if !saw_fail {
        return DoctorVerdict::Defect(format!(
            "doctor exited 1 with verdict UNAVAILABLE but no failing checks — \
             failing safe.\n{stdout}"
        ));
    }
    DoctorVerdict::Skip(format!(
        "doctor exit 1 with UNAVAILABLE verdict (host not configured for \
         caduceus; environmental): {}",
        first_fail_id(checks).unwrap_or_default()
    ))
}

fn first_fail_id(checks: &[serde_json::Value]) -> Option<String> {
    checks.iter().find_map(|check| {
        if check.get("status").and_then(serde_json::Value::as_str) == Some("fail") {
            check
                .get("id")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        } else {
            None
        }
    })
}

fn parse_report(stdout: &str) -> Result<String, String> {
    let value = parse_report_value(stdout)?;
    value
        .get("verdict")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| "report has no string verdict field".to_string())
}

fn parse_report_value(stdout: &str) -> Result<serde_json::Value, String> {
    if stdout.trim().is_empty() {
        return Err("empty stdout".to_string());
    }
    serde_json::from_str(stdout).map_err(|err| err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEALTHY: &str = r#"{"schema_version":"1.0.0","verdict":"READY","checks":[{"id":"platform","status":"pass","detail":"ok","remediation":null},{"id":"image","status":"pass","detail":"ok","remediation":null}]}"#;

    const UNAVAILABLE: &str = r#"{"schema_version":"1.0.0","verdict":"UNAVAILABLE","checks":[{"id":"platform","status":"pass","detail":"ok","remediation":null},{"id":"image","status":"fail","detail":"no engine","remediation":"install podman"}]}"#;

    #[test]
    fn healthy_exit_zero_is_healthy() {
        assert_eq!(classify_doctor(0, HEALTHY), DoctorVerdict::Healthy);
    }

    #[test]
    fn exit_zero_with_ready_mismatch_is_defect() {
        assert!(matches!(
            classify_doctor(0, UNAVAILABLE),
            DoctorVerdict::Defect(_)
        ));
    }

    #[test]
    fn exit_zero_with_empty_output_is_defect() {
        assert!(matches!(
            classify_doctor(0, "   \n"),
            DoctorVerdict::Defect(_)
        ));
    }

    #[test]
    fn exit_one_unavailable_skips() {
        assert!(matches!(
            classify_doctor(1, UNAVAILABLE),
            DoctorVerdict::Skip(_)
        ));
    }

    #[test]
    fn exit_one_with_unknown_check_id_fails_safe() {
        let report = r#"{"schema_version":"1.0.0","verdict":"UNAVAILABLE","checks":[{"id":"quantum","status":"fail","detail":"unexpected","remediation":"see docs"}]}"#;
        assert!(matches!(
            classify_doctor(1, report),
            DoctorVerdict::Defect(_)
        ));
    }

    #[test]
    fn exit_one_without_failing_checks_fails_safe() {
        assert!(matches!(
            classify_doctor(1, HEALTHY),
            DoctorVerdict::Defect(_)
        ));
    }

    #[test]
    fn exit_one_unparsable_fails_safe() {
        assert!(matches!(
            classify_doctor(1, "not json"),
            DoctorVerdict::Defect(_)
        ));
        assert!(matches!(classify_doctor(1, ""), DoctorVerdict::Defect(_)));
    }

    #[test]
    fn exit_two_is_outside_plain_doctor_contract() {
        // Exit 2 belongs to the --llm-probe matrix, which the canary
        // never invokes; plain doctor is 0/1 only.
        assert!(matches!(
            classify_doctor(2, UNAVAILABLE),
            DoctorVerdict::Defect(_)
        ));
    }

    #[test]
    fn out_of_contract_exit_code_fails() {
        assert!(matches!(
            classify_doctor(127, UNAVAILABLE),
            DoctorVerdict::Defect(_)
        ));
    }
}
