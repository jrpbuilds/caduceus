//! Regression pins for `sanitise_fences` via the public prompt
//! builders: a converted fence must keep its info string on the
//! fence line, so a language tag never reads as the first line of
//! the fenced body.

use caduceus::github::issue::{IssueComment, IssueEvent, IssueKey};
use caduceus::github::pr::PullRequestDetail;
use caduceus::prompt::build_prompt;
use caduceus::review::{RepositoryId, ReviewTarget};
use caduceus::worker::review_prompt::{
    build_review_prompt, ReviewPromptInput, ReviewPromptOutcome,
};
use caduceus::{IssueDetail, TicketType};
use chrono::{TimeZone, Utc};

fn prompt_with_body(body: &str) -> String {
    let issue = IssueDetail {
        key: IssueKey {
            owner: "owner".to_string(),
            repo: "repo".to_string(),
            number: 1,
        },
        title: "Test issue".to_string(),
        body: body.to_string(),
        labels: Vec::new(),
        comments: vec![IssueComment {
            author: "alice".to_string(),
            body: "first".to_string(),
            created_at: Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap(),
        }],
        trusted_comments: Vec::new(),
        events: vec![IssueEvent {
            kind: "labeled".to_string(),
            actor: "alice".to_string(),
            created_at: Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap(),
            label_name: Some("bug".to_string()),
        }],
        fetched_at: Utc.with_ymd_and_hms(2024, 1, 4, 0, 0, 0).unwrap(),
    };
    build_prompt(&issue, TicketType::Code, "{}", "branch", "").expect("build")
}

fn review_prompt_with_diff(diff: &str) -> String {
    let target = ReviewTarget {
        repository: RepositoryId {
            owner: "octocat".to_string(),
            repo: "hello-world".to_string(),
        },
        pull_request: 42,
        head_sha: "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef".to_string(),
        base_sha: "cafebabecafebabecafebabecafebabecafebabe".to_string(),
        base_ref: "main".to_string(),
        merge_base: "abcdef01abcdef01abcdef01abcdef01abcdef01".to_string(),
    };
    let pr = PullRequestDetail {
        number: Some(42),
        title: Some("Add docs".to_string()),
        body: Some("Please review.".to_string()),
        draft: false,
        author: Some("octocat".to_string()),
        state: Some("open".to_string()),
        merged: Some(false),
        merged_at: None,
        base: None,
        head: None,
    };
    let input = ReviewPromptInput {
        target: &target,
        pr: &pr,
        diff,
        repo_context: "",
        discussion: "",
        instruction: "",
    };
    match build_review_prompt(&input).expect("build") {
        ReviewPromptOutcome::Bounded { prompt } => prompt,
        ReviewPromptOutcome::Oversized { .. } => panic!("expected Bounded, got Oversized"),
    }
}

#[test]
fn sanitise_fences_preserves_bash_info_string_on_fence_line() {
    let prompt = prompt_with_body("```bash\necho hi\n```\n");
    assert!(
        prompt.contains("~~~~~~bash\necho hi\n~~~~~~\n"),
        "bash tag must stay on the fence line: {prompt}"
    );
    assert!(
        !prompt.contains("~~~~~~\nbash"),
        "bash tag must not be pushed into the fence body: {prompt}"
    );
    assert!(!prompt.contains("```bash"), "payload fence survived");
}

#[test]
fn sanitise_fences_preserves_yaml_info_string_on_fence_line() {
    let prompt = prompt_with_body("```yaml\nkey: value\n```\n");
    assert!(
        prompt.contains("~~~~~~yaml\nkey: value\n~~~~~~\n"),
        "yaml tag must stay on the fence line: {prompt}"
    );
    assert!(
        !prompt.contains("~~~~~~\nyaml"),
        "yaml tag must not be pushed into the fence body: {prompt}"
    );
    assert!(!prompt.contains("```yaml"), "payload fence survived");
}

#[test]
fn sanitise_fences_bare_fence_adds_no_blank_line() {
    let prompt = prompt_with_body("before\n```\ncode\n```\nafter\n");
    assert!(
        prompt.contains("before\n~~~~~~\ncode\n~~~~~~\nafter\n"),
        "bare fence must keep exactly its own newline: {prompt}"
    );
    assert!(
        !prompt.contains("~~~~~~\n\ncode"),
        "bare fence gained a blank line: {prompt}"
    );
}

#[test]
fn sanitise_fences_preserves_nested_longer_fences() {
    // The +3 lengthening keeps the outer fence longer than the
    // inner one, so the inner converted fence cannot close it.
    let prompt = prompt_with_body("````markdown\n```bash\necho nested\n```\n````\n");
    assert!(
        prompt.contains("~~~~~~~markdown\n~~~~~~bash\necho nested\n~~~~~~\n~~~~~~~\n"),
        "nested fences must keep info strings and relative lengths: {prompt}"
    );
    assert!(!prompt.contains("````"), "payload fence survived");
}

#[test]
fn sanitise_fences_inline_run_stays_on_same_line() {
    let prompt = prompt_with_body("check ``` fences and `code` plus ``snippet`` here\n");
    assert!(
        prompt.contains("check ~~~~~~ fences and `code` plus ``snippet`` here\n"),
        "inline run must not split the line, short runs survive: {prompt}"
    );
    assert!(
        !prompt.contains("~~~~~~\nfences"),
        "inline run gained a newline: {prompt}"
    );
}

#[test]
fn sanitise_fences_closing_fence_trailing_text_stays_on_fence_line() {
    let prompt = prompt_with_body("```\ncode\n``` done\n");
    assert!(
        prompt.contains("~~~~~~\ncode\n~~~~~~ done\n"),
        "trailing text must stay on the converted fence line: {prompt}"
    );
}

#[test]
fn sanitise_fences_run_at_eof_without_newline() {
    let prompt = prompt_with_body("```bash\necho hi\n```");
    assert!(
        prompt.contains("~~~~~~bash\necho hi\n~~~~~~\n```"),
        "EOF run must not gain a trailing blank line: {prompt}"
    );
}

#[test]
fn sanitise_fences_preserves_info_string_with_crlf() {
    let prompt = prompt_with_body("```bash\r\ncode\r\n```\r\n");
    assert!(
        prompt.contains("~~~~~~bash\r\ncode\r\n~~~~~~\r\n"),
        "CRLF info string must stay on the fence line: {prompt}"
    );
}

#[test]
fn sanitise_fences_review_diff_preserves_markdown_info_string() {
    // The reported false positive: a diff adding a Markdown file
    // whose fences carry language tags must not render those tags
    // as the first line of a tilde-fence body.
    let diff = "+++ b/README.md\n@@ -1 +1,4 @@\n+```bash\n+echo hi\n+```\n";
    let prompt = review_prompt_with_diff(diff);
    assert!(
        prompt.contains("+~~~~~~bash\n+echo hi\n+~~~~~~"),
        "diff fence tag must stay on the fence line: {prompt}"
    );
    assert!(
        !prompt.contains("~~~~~~\n+bash") && !prompt.contains("~~~~~~\nbash"),
        "diff fence tag was pushed into the fence body: {prompt}"
    );
    assert!(
        !prompt.contains("+```bash"),
        "payload fence survived in diff"
    );
}
