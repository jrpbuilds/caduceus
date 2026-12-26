use super::parse_rfc3339_unix;

#[test]
fn rfc3339_zulu_parses() {
    assert_eq!(parse_rfc3339_unix("1970-01-01T00:00:00Z"), Some(0));
    assert_eq!(
        parse_rfc3339_unix("2026-12-18T16:57:00Z"),
        parse_rfc3339_unix("2026-12-18T18:57:00+02:00")
    );
    assert_eq!(
        parse_rfc3339_unix("2026-12-18T16:57:00.123Z"),
        parse_rfc3339_unix("2026-12-18T16:57:00Z")
    );
    assert_eq!(
        parse_rfc3339_unix("2026-12-18T18:57:00.123456789+02:00"),
        parse_rfc3339_unix("2026-12-18T16:57:00Z")
    );
    assert_eq!(parse_rfc3339_unix("not-a-date"), None);
    assert_eq!(parse_rfc3339_unix("2026-13-01T00:00:00Z"), None);
}
