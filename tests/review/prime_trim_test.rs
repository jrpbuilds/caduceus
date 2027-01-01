//! Prime trim pins: large-diff (B2/B3-edge) preps stub
//! prime diff sections past `PRIME_TRIM_BUDGET_BYTES`; B0/B1
//! primes assemble unchanged. The trim is live in v3, not a
//! gated candidate.

use caduceus::review::engine::finder::build_messages;
use caduceus::review::engine::lanes::CORRECTNESS_LANE;
use caduceus::review::engine::prep::{AddedLine, ChangedFile, PrepBundle};
use caduceus::review::{RepositoryId, ReviewTarget};

fn bundle(files: Vec<ChangedFile>) -> PrepBundle {
    PrepBundle {
        schema_version: 1,
        target: ReviewTarget {
            repository: RepositoryId {
                owner: "o".to_string(),
                repo: "r".to_string(),
            },
            pull_request: 1,
            head_sha: "h".to_string(),
            base_sha: "b".to_string(),
            base_ref: "main".to_string(),
            merge_base: "b".to_string(),
        },
        pr_title: "t".to_string(),
        pr_body: String::new(),
        discussion: String::new(),
        changed_files: files,
        skipped_files: Vec::new(),
        prior_findings: Vec::new(),
    }
}

fn changed(path: &str, diff: String, added: usize) -> ChangedFile {
    ChangedFile {
        path: path.to_string(),
        orig_path: None,
        status: 'M',
        diff,
        added_lines: (0..added)
            .map(|i| AddedLine {
                line: i as u32 + 1,
                text: String::new(),
            })
            .collect(),
    }
}

fn diff_with_marker(marker: &str, pad: usize) -> String {
    format!("@@ -1 +1 @@ {marker}\n+{}", "x".repeat(pad))
}

fn user_of(bundle: &PrepBundle) -> String {
    let messages = build_messages(bundle, None, None, &CORRECTNESS_LANE).messages;
    messages[1]
        .content
        .as_deref()
        .expect("user prime")
        .to_string()
}

#[test]
fn prime_trim_inactive_at_b1_edge() {
    // 15 files / churn exactly 1500 (100 added per file): the
    // B1 bucket edge. Prime keeps every full diff even though
    // the total exceeds the trim budget.
    let files: Vec<ChangedFile> = (0..15)
        .map(|i| {
            changed(
                &format!("src/f{i}.rs"),
                diff_with_marker(&format!("MARKER{i}"), 32 * 1024),
                100,
            )
        })
        .collect();
    let user = user_of(&bundle(files));
    for i in 0..15 {
        assert!(user.contains(&format!("MARKER{i}")), "full diff {i} kept");
    }
    assert!(
        !user.contains("trimmed in prime"),
        "no prime trim at the B1 edge"
    );
}

#[test]
fn prime_trim_stubs_beyond_budget_on_many_files() {
    // 20 files (file-count edge) of ~32 KiB diffs: full diffs
    // ride only to the cumulative budget, later files become
    // named stubs reachable via tools.
    let files: Vec<ChangedFile> = (0..20)
        .map(|i| {
            changed(
                &format!("src/f{i}.rs"),
                diff_with_marker(&format!("MARKER{i}"), 32 * 1024),
                0,
            )
        })
        .collect();
    let user = user_of(&bundle(files));
    let present: Vec<usize> = (0..20)
        .filter(|&i| user.contains(&format!("MARKER{i}")))
        .collect();
    assert!(
        present.len() >= 2 && present.len() < 20,
        "some full diffs kept, rest stubbed: {present:?}"
    );
    assert_eq!(present[0], 0, "first file always verbatim");
    assert!(
        !user.contains("MARKER19"),
        "last file diff trimmed out of prime"
    );
    assert!(
        user.contains("diff for src/f19.rs"),
        "trimmed file still named"
    );
    assert!(
        user.contains("trimmed in prime under the large-diff candidate"),
        "stub footer present"
    );
    assert!(
        user.len() < 300 * 1024,
        "prime bounded near budget: {} bytes",
        user.len()
    );
}

#[test]
fn prime_trim_active_by_churn_alone() {
    // Two files, but churn 2000 crosses the B2 churn edge:
    // trim activates, second file stubs.
    let files = vec![
        changed("src/f0.rs", diff_with_marker("MARKER0", 200 * 1024), 1000),
        changed("src/f1.rs", diff_with_marker("MARKER1", 200 * 1024), 1000),
    ];
    let user = user_of(&bundle(files));
    assert!(user.contains("MARKER0"), "first file verbatim");
    assert!(!user.contains("MARKER1"), "second file stubbed");
    assert!(user.contains("diff for src/f1.rs"), "stub heading present");
    assert!(
        user.contains("1 file section(s) trimmed in prime"),
        "single-stub footer"
    );
}

#[test]
fn prime_trim_stubs_oversized_first_file() {
    // An oversized first file still stubs so total fenced diff
    // bytes strictly honor the active prime trim budget.
    let mut files = vec![changed(
        "src/f0.rs",
        diff_with_marker("MARKERBIG", 300 * 1024),
        0,
    )];
    for i in 1..20 {
        files.push(changed(
            &format!("src/f{i}.rs"),
            diff_with_marker(&format!("MARKER{i}"), 1024),
            0,
        ));
    }
    let user = user_of(&bundle(files));
    assert!(!user.contains("MARKERBIG"), "oversized first file stubbed");
    assert!(
        user.contains("diff for src/f0.rs"),
        "first stub heading present"
    );
    assert!(!user.contains("MARKER19"), "tail files stubbed");
    assert!(
        user.contains("diff for src/f19.rs"),
        "tail stub heading present"
    );
}

#[test]
fn prime_trim_is_prefix_not_first_fit() {
    // Mixed sizes past the file-count edge: f0 (~100 KiB) rides
    // verbatim, f1 (~200 KiB) trips the 256 KiB budget and
    // stubs, and f2 (~100 KiB) must stub too even though it
    // would fit f0's leftover budget — prefix semantics, so a
    // lower-priority later file never rides verbatim past a
    // stubbed higher-priority one.
    let mut files = vec![
        changed("src/f0.rs", diff_with_marker("MARKER0", 100 * 1024), 0),
        changed("src/f1.rs", diff_with_marker("MARKER1", 200 * 1024), 0),
        changed("src/f2.rs", diff_with_marker("MARKER2", 100 * 1024), 0),
    ];
    for i in 3..16 {
        files.push(changed(
            &format!("src/f{i}.rs"),
            diff_with_marker(&format!("MARKER{i}"), 16),
            0,
        ));
    }
    let user = user_of(&bundle(files));
    assert!(user.contains("MARKER0"), "first file verbatim");
    assert!(!user.contains("MARKER1"), "over-budget file stubbed");
    assert!(
        !user.contains("MARKER2"),
        "later smaller file also stubbed (prefix, not first-fit)"
    );
    assert!(
        user.contains("diff for src/f2.rs"),
        "later file still named as stub"
    );
}

#[test]
fn prime_trim_orders_source_before_fixture_bulk() {
    // Fast-follow: prep order is churn-descending, so a
    // huge fixture diff otherwise rides verbatim first (the
    // first-file exemption) and crowds source out of the
    // budget. Under the trim, path-class order puts source
    // first and the fixture bulk stubs.
    let mut files = vec![changed(
        "tests/eval/fixtures/bulk/prep.json",
        diff_with_marker("FIXTURE-BULK", 300 * 1024),
        8000,
    )];
    for i in 0..3 {
        files.push(changed(
            &format!("src/s{i}.rs"),
            diff_with_marker(&format!("SOURCE{i}"), 1024),
            10,
        ));
    }
    let user = user_of(&bundle(files));
    for i in 0..3 {
        assert!(user.contains(&format!("SOURCE{i}")), "source {i} verbatim");
    }
    assert!(
        !user.contains("FIXTURE-BULK"),
        "fixture bulk stubbed, not verbatim"
    );
    assert!(user.contains("prime trimmed"), "stub marker present");
    let source_pos = user.find("SOURCE0").expect("source rendered");
    let fixture_pos = user
        .find("tests/eval/fixtures/bulk/prep.json")
        .expect("fixture stub named");
    assert!(
        source_pos < fixture_pos,
        "source sections precede the fixture stub"
    );
}

#[test]
fn prime_trim_orders_source_before_src_fixtures_bulk() {
    // The fixtures arm uniquely matters here (Tomas delta):
    // src/fixtures/bulk.rs is NOT a test path, so only the
    // `fixtures` component demotes it behind source. Without
    // the fixtures arm both files are class 0 and prep order
    // rides the bulk verbatim first (first-file exemption).
    let files = vec![
        changed(
            "src/fixtures/bulk.rs",
            diff_with_marker("FIXTURE-SRC-BULK", 300 * 1024),
            8000,
        ),
        changed("src/s0.rs", diff_with_marker("SOURCE0", 1024), 10),
    ];
    let user = user_of(&bundle(files));
    assert!(
        user.contains("SOURCE0"),
        "source verbatim ahead of fixture bulk"
    );
    assert!(
        !user.contains("FIXTURE-SRC-BULK"),
        "src/fixtures bulk stubbed, not verbatim"
    );
    assert!(user.contains("prime trimmed"), "stub marker present");
    let source_pos = user.find("SOURCE0").expect("source rendered");
    let fixture_pos = user
        .find("src/fixtures/bulk.rs")
        .expect("fixture stub named");
    assert!(
        source_pos < fixture_pos,
        "source section precedes the src/fixtures stub"
    );
}

#[test]
fn prime_ordering_inactive_below_trim_threshold() {
    // Fast-follow identity: below the trim threshold the
    // ordering is not applied — prep order (fixture first)
    // is preserved verbatim, so small reviews render
    // byte-identical to the pre-ordering assembly.
    let files = vec![
        changed(
            "tests/eval/fixtures/bulk/prep.json",
            diff_with_marker("FIXTURE-SMALL", 64),
            5,
        ),
        changed("src/a.rs", diff_with_marker("SOURCE-A", 64), 5),
    ];
    let user = user_of(&bundle(files));
    let fixture_pos = user.find("FIXTURE-SMALL").expect("fixture verbatim");
    let source_pos = user.find("SOURCE-A").expect("source verbatim");
    assert!(
        fixture_pos < source_pos,
        "prep order preserved when trim inactive"
    );
    assert!(!user.contains("prime trimmed"), "no stubs under threshold");
}

#[test]
fn prime_trim_orders_source_tests_fixture_tiers() {
    // All three classes under the trim (churn edge): prep
    // order is fixture, tests, source; rendered order must
    // be source (0) < tests (1) < fixture bulk (2, stubbed).
    // The tests file (`tests/b.rs`, no fixtures component)
    // pins the class-1 is_test_path arm specifically.
    let files = vec![
        changed(
            "tests/eval/fixtures/c.json",
            diff_with_marker("FIXTURE-BULK", 300 * 1024),
            8000,
        ),
        changed("tests/b.rs", diff_with_marker("TEST-B", 1024), 10),
        changed("src/a.rs", diff_with_marker("SRC-A", 1024), 10),
    ];
    let user = user_of(&bundle(files));
    let src = user.find("SRC-A").expect("source verbatim");
    let tst = user.find("TEST-B").expect("test file verbatim");
    let fixture = user
        .find("tests/eval/fixtures/c.json")
        .expect("fixture stub named");
    assert!(src < tst, "source before tests");
    assert!(tst < fixture, "tests before fixture stub");
    assert!(!user.contains("FIXTURE-BULK"), "fixture bulk stubbed");
}

#[test]
fn prime_trim_stubs_include_hunk_line_ranges() {
    let files = vec![
        changed("src/f0.rs", diff_with_marker("MARKER0", 250 * 1024), 1400),
        ChangedFile {
            path: "src/f1.rs".to_string(),
            orig_path: None,
            status: 'M',
            diff: format!("@@ -786,10 +786,163 @@\n+added\n+{}", "p".repeat(10 * 1024)),
            added_lines: (786..=948)
                .map(|line| AddedLine {
                    line,
                    text: String::new(),
                })
                .collect(),
        },
    ];
    let user = user_of(&bundle(files));
    assert!(user.contains("MARKER0"), "first file verbatim");
    assert!(!user.contains("@@ -786,10 +786,163 @@"), "f1 diff stubbed");
    assert!(
        user.contains("lines 786-948"),
        "stub names the changed hunk window"
    );
    assert!(
        user.contains("read_file(path, start_line, end_line)"),
        "stub points at ranged read_file"
    );
}

#[test]
fn prime_trim_within_class_prep_order_deletions_last() {
    // Within one class the secondary invariants hold under
    // the trim (churn edge): prep order preserved between
    // additions, and the deletion renders after them even
    // though prep listed it first.
    let deletion = ChangedFile {
        path: "src/del.rs".to_string(),
        orig_path: None,
        status: 'D',
        diff: diff_with_marker("DEL-MARKER", 1024),
        added_lines: (0..600)
            .map(|i| AddedLine {
                line: i as u32 + 1,
                text: String::new(),
            })
            .collect(),
    };
    let files = vec![
        deletion,
        changed("src/keep1.rs", diff_with_marker("KEEP1", 1024), 600),
        changed("src/keep2.rs", diff_with_marker("KEEP2", 1024), 600),
    ];
    let user = user_of(&bundle(files));
    let keep1 = user.find("KEEP1").expect("first addition verbatim");
    let keep2 = user.find("KEEP2").expect("second addition verbatim");
    let del = user.find("DEL-MARKER").expect("deletion verbatim");
    assert!(keep1 < keep2, "prep order preserved within class");
    assert!(keep2 < del, "deletion last within class");
}
