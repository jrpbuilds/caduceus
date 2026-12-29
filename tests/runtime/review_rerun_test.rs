//! Command and author matching. The polling step exercises structured rerun events.

use caduceus::daemon::tick::review_rerun::{comment_matches_rerun_command, is_trusted_author};

const DEFAULT_COMMAND: &str = "/caduceus review";

// ---------------------------------------------------------------------------
// Matcher
// ---------------------------------------------------------------------------

#[test]
fn matches_exact_command_case_insensitive() {
    assert!(comment_matches_rerun_command(
        "/caduceus Review",
        DEFAULT_COMMAND
    ));
    assert!(comment_matches_rerun_command(
        "/CADUCEUS REVIEW",
        DEFAULT_COMMAND
    ));
    assert!(comment_matches_rerun_command(
        "/caduceus review",
        DEFAULT_COMMAND
    ));
}

#[test]
fn matches_after_whitespace_normalization() {
    // Leading/trailing whitespace and collapsed internal runs must not
    // break the match.
    assert!(comment_matches_rerun_command(
        "  /caduceus   review  ",
        DEFAULT_COMMAND
    ));
    assert!(comment_matches_rerun_command(
        "\t/caduceus\t review\t",
        DEFAULT_COMMAND
    ));
}

#[test]
fn matches_on_its_own_line_among_other_text() {
    assert!(comment_matches_rerun_command(
        "looks good\n/caduceus review\nthanks",
        DEFAULT_COMMAND
    ));
    // Multi-line body where the command is the ONLY content.
    assert!(comment_matches_rerun_command(
        "/caduceus review\n",
        DEFAULT_COMMAND
    ));
}

#[test]
fn does_not_match_substring_in_longer_sentence() {
    // Regression for the substring-classification bug class (
    // decision): the command inside a sentence must NOT match.
    assert!(!comment_matches_rerun_command(
        "please /caduceus review this PR",
        DEFAULT_COMMAND
    ));
    assert!(!comment_matches_rerun_command(
        "/caduceus review please",
        DEFAULT_COMMAND
    ));
    assert!(!comment_matches_rerun_command(
        "run /caduceus review and /caduceus review",
        DEFAULT_COMMAND
    ));
}

#[test]
fn does_not_match_empty_or_blank_body() {
    assert!(!comment_matches_rerun_command("", DEFAULT_COMMAND));
    assert!(!comment_matches_rerun_command("   \n\t  ", DEFAULT_COMMAND));
}

#[test]
fn does_not_match_inside_fenced_code_block() {
    // Review feedback: an allowlisted author quoting the
    // command in a code sample must not false-trigger. Fences are
    // toggled the way GitHub's renderer toggles them.
    assert!(!comment_matches_rerun_command(
        "```\n/caduceus review\n```",
        DEFAULT_COMMAND
    ));
    assert!(!comment_matches_rerun_command(
        "```rust\n/caduceus review\n```",
        DEFAULT_COMMAND
    ));
    assert!(!comment_matches_rerun_command(
        "~~~\n/caduceus review\n~~~",
        DEFAULT_COMMAND
    ));
    // A command BEFORE a fence still matches (the fence only guards
    // the lines inside it).
    assert!(comment_matches_rerun_command(
        "/caduceus review\n```\n/caduceus review\n```",
        DEFAULT_COMMAND
    ));
    // A command AFTER a closing fence matches too.
    assert!(comment_matches_rerun_command(
        "```\nnot the trigger\n```\n/caduceus review",
        DEFAULT_COMMAND
    ));
}

#[test]
fn does_not_match_empty_command() {
    // An empty / whitespace-only configured command matches nothing.
    assert!(!comment_matches_rerun_command("/caduceus review", ""));
    assert!(!comment_matches_rerun_command("/caduceus review", "   "));
}

// ---------------------------------------------------------------------------
// Trust check
// ---------------------------------------------------------------------------

#[test]
fn trusted_author_exact_match() {
    let allowlist = vec!["bob".to_string(), "carol".to_string()];
    assert!(is_trusted_author("bob", &allowlist));
    assert!(is_trusted_author("carol", &allowlist));
    assert!(!is_trusted_author("alice", &allowlist));
    // GitHub logins compare case-insensitively; prefixes do not match.
    assert!(is_trusted_author("BOB", &allowlist));
    assert!(!is_trusted_author("b", &allowlist));
}

#[test]
fn untrusted_author_ignored_when_allowlist_empty() {
    // Fail-closed: an empty allowlist trusts nobody, so no trigger
    // comment can ever be enqueued (AC2 security posture).
    assert!(!is_trusted_author("bob", &[]));
    assert!(!is_trusted_author("alice", &[]));
}
