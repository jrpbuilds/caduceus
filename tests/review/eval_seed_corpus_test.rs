//! Eval Slice B golden seed corpus pins (tests-only).
//!
//! The committed corpus under `tests/eval/fixtures/seed-corpus/`
//! is generator-owned (`tests/eval/gen_seed_corpus.py`;
//! regenerate, never hand-edit outputs). All 49 cases are
//! `origin: synthetic` golden fixtures: the 29-case seed
//! (synthetic-fixtures spec, 16 SYN templates, plus fix/feat
//! fillers to the smoke-stratum minimums) and 20 L2 composite
//! large-F cases (SYN-L2, gate B2: Zone A F40-150 x14 + Zone B
//! F155-200 x6, 5 seeded defects each at rank-checked
//! placements, 100 defect-trials/arm for the #665 soak); the
//! real-history operator seed (enumeration, labelling, freeze
//! acts) stays out of the repo. Canonical rules mirror freeze spec §3
//! (sorted keys, compact, UTF-8, floats refused, cases sorted
//! by `case_id`, one trailing newline); the canonical writer
//! is shared via `tests/fixtures/canonical.rs` (GT1 B3).

use caduceus::review::packs::RUBRIC_VERSION;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::{canonical_bytes, canonical_cases_bytes, sha256_hex};

fn corpus_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/eval/fixtures/seed-corpus")
}

fn read_json(rel: &str) -> Value {
    let path = corpus_root().join(rel);
    let raw = std::fs::read_to_string(&path).expect("fixture readable");
    serde_json::from_str(&raw).expect("fixture parses")
}

fn cases_index() -> Vec<Value> {
    read_json("cases.json")
        .as_array()
        .expect("cases array")
        .clone()
}

#[test]
fn seed_cases_bytes_match_file_and_golden_hash() {
    let on_disk = std::fs::read(corpus_root().join("cases.json")).expect("cases.json bytes");
    let recomputed = canonical_cases_bytes(&cases_index()).expect("canonical cases");
    assert_eq!(
        recomputed, on_disk,
        "committed cases.json is canonical byte-exact"
    );
    assert_eq!(
        sha256_hex(&on_disk),
        "ae0a227c221cf426906f38e47495ab062bf9c213037be25ea22b0aa4ad58660c"
    );
    assert_eq!(&sha256_hex(&on_disk)[..8], "ae0a227c");
}

#[test]
fn seed_manifest_verifies_against_cases_and_rubric() {
    assert_eq!(RUBRIC_VERSION, 1, "symbolic rubric freeze");
    let manifest = read_json("freeze-manifest.json");
    assert_eq!(manifest["schema_version"], 1);
    assert_eq!(manifest["rubric_version"], RUBRIC_VERSION);
    let bytes = std::fs::read(corpus_root().join("cases.json")).expect("cases bytes");
    assert_eq!(
        manifest["cases_sha256"].as_str(),
        Some(sha256_hex(&bytes).as_str())
    );
    assert_eq!(
        manifest["corpus_hash8"].as_str(),
        Some(&sha256_hex(&bytes)[..8])
    );
    assert_eq!(manifest["cases_count"], 49);
    assert_eq!(manifest["enumeration"]["rev_list_count"], 49);
    assert_eq!(manifest["corpus_label_version"], 1);
    let versions = manifest["label_versions"]
        .as_object()
        .expect("label_versions");
    assert_eq!(versions.len(), 49);
    for case in cases_index() {
        let id = case["case_id"].as_str().expect("case_id");
        assert_eq!(
            versions.get(id),
            case.get("label_version"),
            "label version agrees"
        );
    }
    assert_eq!(manifest["uncertain"]["numerator"], 0);
    assert_eq!(manifest["uncertain"]["denominator"], 49);
}

#[test]
fn seed_composition_matches_smoke_minimums() {
    let mut strata: BTreeMap<String, usize> = BTreeMap::new();
    for case in cases_index() {
        *strata
            .entry(case["stratum"].as_str().expect("stratum").to_string())
            .or_default() += 1;
    }
    let expected: BTreeMap<String, usize> = [
        ("deps", 3),
        ("feat", 8),
        ("fix", 8),
        ("l2-composite", 20),
        ("labelled-clean", 3),
        ("security", 6),
        ("synthetic-fork", 1),
    ]
    .iter()
    .map(|(k, v)| (k.to_string(), *v))
    .collect();
    assert_eq!(strata, expected);
    let meta = read_json("corpus-meta.json");
    assert_eq!(
        meta["strata_counts"],
        serde_json::to_value(&expected).expect("meta strata")
    );
    assert_eq!(meta["origin_counts"]["real"], 0);
    assert_eq!(meta["origin_counts"]["synthetic"], 49);
    assert_eq!(meta["unit_count"], 49);
    assert_eq!(meta["rev_list_count"], 49);
    let shortfall = meta["shortfall_line"].as_str().expect("shortfall line");
    assert!(shortfall.contains("real=0"), "shortfall recorded honestly");
    assert_eq!(meta["github_fields"], "unavailable-local");
}

#[test]
fn seed_every_case_synthetic_and_marker_in_hashed_bytes() {
    let bytes = std::fs::read_to_string(corpus_root().join("cases.json")).expect("cases text");
    assert!(
        bytes.contains("\"origin\":\"synthetic\""),
        "hashed bytes carry the marker"
    );
    for case in cases_index() {
        assert_eq!(case["origin"], "synthetic");
        let id = case["case_id"].as_str().expect("case_id");
        let meta = read_json(&format!("cases/{id}/meta.json"));
        assert_eq!(meta["origin"], "synthetic");
        assert_eq!(meta["stratum"], case["stratum"]);
        assert_eq!(meta["diff_hash8"], case["diff_hash8"]);
        assert_eq!(meta["github_fields"], "unavailable-local");
    }
}

#[test]
fn seed_prep_files_are_strict_eight_keys_without_leakage() {
    let allowed: BTreeSet<&str> = [
        "schema_version",
        "target",
        "pr_title",
        "pr_body",
        "discussion",
        "changed_files",
        "skipped_files",
        "prior_findings",
    ]
    .into_iter()
    .collect();
    for case in cases_index() {
        let id = case["case_id"].as_str().expect("case_id");
        let prep = read_json(&format!("cases/{id}/prep.json"));
        let obj = prep.as_object().expect("prep object");
        let keys: BTreeSet<&str> = obj.keys().map(String::as_str).collect();
        assert_eq!(keys, allowed, "prep {id} key set");
        assert!(!obj.contains_key("expected"), "labels never ride prep {id}");
        // Nested key sets (gen-1 W3): PrepBundle and friends carry no
        // deny_unknown_fields, so unknown-key strictness is pinned here
        // at every level instead of being left to the loader.
        let target_keys: BTreeSet<&str> = prep["target"]
            .as_object()
            .expect("target")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            target_keys,
            [
                "base_ref",
                "base_sha",
                "head_sha",
                "merge_base",
                "pull_request",
                "repository"
            ]
            .into_iter()
            .collect(),
            "prep {id} target key set"
        );
        let repo_keys: BTreeSet<&str> = prep["target"]["repository"]
            .as_object()
            .expect("repository")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            repo_keys,
            ["owner", "repo"].into_iter().collect(),
            "prep {id} repository key set"
        );
        let files = prep["changed_files"].as_array().expect("changed_files");
        assert!(!files.is_empty(), "prep {id} carries a diff");
        for file in files {
            let file_keys: BTreeSet<&str> = file
                .as_object()
                .expect("changed file")
                .keys()
                .map(String::as_str)
                .collect();
            assert_eq!(
                file_keys,
                ["added_lines", "diff", "orig_path", "path", "status"]
                    .into_iter()
                    .collect(),
                "prep {id} changed-file key set"
            );
            for line in file["added_lines"].as_array().expect("added_lines") {
                let line_keys: BTreeSet<&str> = line
                    .as_object()
                    .expect("added line")
                    .keys()
                    .map(String::as_str)
                    .collect();
                assert_eq!(
                    line_keys,
                    ["line", "text"].into_iter().collect(),
                    "prep {id} added-line key set"
                );
            }
            // Partition fidelity (gen-1 W1 option a): a changed path
            // must be one the live builder would include (no skip
            // classification) — lockfiles and friends belong in
            // skipped_files, asserted in the loop below.
            let changed_path = file["path"].as_str().expect("changed path");
            assert_eq!(
                caduceus::review::engine::prep::classify_path_skip(changed_path),
                None,
                "changed path {changed_path} in {id} must not be builder-skipped"
            );
        }
        for skipped in prep["skipped_files"].as_array().expect("skipped_files") {
            let skipped_keys: BTreeSet<&str> = skipped
                .as_object()
                .expect("skipped file")
                .keys()
                .map(String::as_str)
                .collect();
            assert_eq!(
                skipped_keys,
                ["bytes", "path", "reason"].into_iter().collect(),
                "prep {id} skipped-file key set"
            );
            let skipped_path = skipped["path"].as_str().expect("skipped path");
            let live_reason = caduceus::review::engine::prep::classify_path_skip(skipped_path)
                .unwrap_or_else(|| {
                    panic!("skipped path {skipped_path} in {id} is not builder-classified")
                });
            assert_eq!(
                skipped["reason"].as_str(),
                Some(live_reason.as_str()),
                "skipped reason for {skipped_path} in {id} matches live classification"
            );
            assert!(
                skipped["bytes"].is_null(),
                "path-classified skips carry null bytes in {id}"
            );
        }
        for prior in prep["prior_findings"].as_array().expect("prior_findings") {
            let prior_keys: BTreeSet<&str> = prior
                .as_object()
                .expect("prior finding")
                .keys()
                .map(String::as_str)
                .collect();
            assert_eq!(
                prior_keys,
                ["category", "id", "line", "path", "severity", "title"]
                    .into_iter()
                    .collect(),
                "prep {id} prior-finding key set"
            );
        }
        assert!(!prep["pr_title"].as_str().expect("title").is_empty());
    }
}

#[test]
fn seed_expected_labels_shape_clean_explicitness_and_security_density() {
    let mut security_findings = 0usize;
    let mut uncertain = 0usize;
    let mut disputed = 0usize;
    for case in cases_index() {
        let id = case["case_id"].as_str().expect("case_id");
        let expected = read_json(&format!("cases/{id}/expected.json"));
        assert_eq!(expected["label_version"], 1);
        let findings = expected["findings"].as_array().expect("findings");
        let no_findings = expected["expected_no_findings"]
            .as_bool()
            .expect("explicit flag");
        if no_findings {
            assert!(findings.is_empty(), "SYN-P6 explicit absence {id}");
        } else {
            assert!(!findings.is_empty(), "flagged case {id} carries findings");
        }
        if case["stratum"] == "labelled-clean" {
            assert!(no_findings, "clean stratum asserts absence {id}");
        }
        for finding in findings {
            // GT1 B1: every seed gold is synthetic-origin; the
            // matcher keys headline exclusion on this field.
            assert_eq!(
                finding["origin"].as_str(),
                Some("synthetic-seeded"),
                "seed golds are synthetic-origin {id}"
            );
            assert!(matches!(
                finding["severity"].as_str(),
                Some("blocking" | "warning" | "suggestion")
            ));
            assert!(matches!(
                finding["category"].as_str(),
                Some(
                    "correctness"
                        | "security"
                        | "performance"
                        | "api_compat"
                        | "style"
                        | "docs"
                        | "tests"
                        | "other"
                )
            ));
            match finding["source"].as_str() {
                Some("uncertain") => uncertain += 1,
                Some("disputed-pending") => disputed += 1,
                Some("hand" | "adjudicated" | "weak-github") => {}
                other => panic!("unknown source {other:?} in {id}"),
            }
            if finding["category"] == "security" {
                security_findings += 1;
            }
        }
    }
    // 6 seed security-stratum golds + composite security
    // placements: low_churn_prod (14 Zone A + 6 Zone B) and
    // guard_removal (6 Zone B) = 26. Total 32.
    assert_eq!(
        security_findings, 32,
        "security density: 6 seed + 26 composite placements"
    );
    assert_eq!(
        (uncertain, disputed),
        (0, 0),
        "golden seed carries no uncertain/disputed rows"
    );
}

#[test]
fn seed_dedupe_and_case_id_scheme() {
    let cases = cases_index();
    let mut ids = BTreeSet::new();
    let mut diffs = BTreeSet::new();
    for case in &cases {
        let id = case["case_id"].as_str().expect("case_id");
        assert!(ids.insert(id.to_string()), "duplicate case_id {id}");
        assert!(diffs.insert(case["diff_hash8"].as_str().expect("diff_hash8").to_string()));
        let meta = read_json(&format!("cases/{id}/meta.json"));
        let prep = read_json(&format!("cases/{id}/prep.json"));
        let files: Vec<Value> = prep["changed_files"]
            .as_array()
            .expect("changed_files")
            .iter()
            .map(|f| f["path"].clone())
            .collect();
        let core = serde_json::json!({
            "shape_id": meta["shape_id"],
            "stratum": meta["stratum"],
            "title": prep["pr_title"],
            "diff_hash8": case["diff_hash8"],
            "files": files,
        });
        let mut bytes = canonical_bytes(&core).expect("canonical core");
        bytes.push(b'\n');
        let expect_id = format!("case-synth-{}", &sha256_hex(&bytes)[..12]);
        assert_eq!(id, expect_id, "synthetic case-id scheme");
    }
    assert_eq!(ids.len(), 49);
    assert_eq!(diffs.len(), 49, "E5 dedupe: distinct diff content");
}

#[test]
fn seed_synthetic_no_hint_leak_size_bounds_and_fork_honesty() {
    let hints = [
        "vulnerable",
        "traversal_bug",
        "injection_bug",
        "todo fix",
        "security bug",
        "intentionally",
    ];
    let mut fork_cases = 0usize;
    let mut demo_cases: Vec<String> = Vec::new();
    for case in cases_index() {
        let id = case["case_id"].as_str().expect("case_id");
        let prep = read_json(&format!("cases/{id}/prep.json"));
        let meta = read_json(&format!("cases/{id}/meta.json"));
        if meta.get("synthetic_fork") == Some(&Value::Bool(true)) {
            fork_cases += 1;
            assert_eq!(case["stratum"], "synthetic-fork");
        }
        let files = prep["changed_files"].as_array().expect("changed_files");
        // SYN-P7 size bounds scope to the seed shapes; L2
        // composite cases are large-F by design (their bounds
        // are pinned in seed_l2_composite_* below).
        let composite = case["stratum"] == "l2-composite";
        if !composite {
            assert!(files.len() <= 3, "SYN-P7 file bound {id}");
        }
        let mut added = 0usize;
        let mut blob = format!(
            "{} {}",
            prep["pr_title"].as_str().expect("title"),
            prep["pr_body"].as_str().expect("body")
        )
        .to_lowercase();
        for file in files {
            added += file["added_lines"].as_array().expect("added_lines").len();
            blob.push_str(&file["diff"].as_str().expect("diff").to_lowercase());
        }
        blob.push_str(
            &prep["discussion"]
                .as_str()
                .expect("discussion")
                .to_lowercase(),
        );
        blob.push_str(&prep["skipped_files"].to_string().to_lowercase());
        blob.push_str(&prep["prior_findings"].to_string().to_lowercase());
        if !composite {
            assert!(added <= 150, "SYN-P7 added-lines bound {id}");
        }
        for hint in hints {
            assert!(!blob.contains(hint), "SYN-P2 hint {hint} leaked in {id}");
        }
        // Credential-shaped strings: the single S13 demo value only.
        // Record every carrier case; the unconditional pins after the
        // loop assert it exists and is confined to SYN-SEC-1, so a
        // regeneration dropping it fails here instead of passing silently.
        if blob.contains("example_not_a_secret") {
            demo_cases.push(id.to_string());
        }
    }
    assert_eq!(fork_cases, 1, "exactly one tagged synthetic-fork case");
    assert_eq!(
        demo_cases.len(),
        1,
        "demo value present in exactly one case"
    );
    let demo_meta = read_json(&format!("cases/{}/meta.json", demo_cases[0]));
    assert_eq!(
        demo_meta["shape_id"], "SYN-SEC-1",
        "demo value confined to SEC-1"
    );
}

#[test]
fn seed_denylist_and_synthetic_specs_recorded() {
    let meta = read_json("corpus-meta.json");
    let denylist = std::fs::read(corpus_root().join("denylist.txt")).expect("denylist readable");
    assert!(!denylist.is_empty(), "denylist present and nonempty");
    assert_eq!(
        meta["denylist_sha256"].as_str(),
        Some(sha256_hex(&denylist).as_str())
    );
    let specs = meta["synthetic_specs"].as_array().expect("synthetic_specs");
    assert_eq!(specs.len(), 49);
    let rows = std::fs::read_dir(corpus_root().join("cases")).expect("cases dir");
    assert_eq!(rows.count(), 49, "one directory per case");
    for spec in specs {
        let rel = spec["path"].as_str().expect("spec path");
        assert!(corpus_root().join(rel).is_dir(), "spec path exists {rel}");
        assert_eq!(spec["sha256"].as_str().expect("spec sha").len(), 64);
    }
}

#[test]
fn seed_prep_bundles_load_and_payload_bytes_bind_labels() {
    use caduceus::review::engine::prep::{parse_added_lines, PrepBundle};

    let meta_all = read_json("corpus-meta.json");
    let specs = meta_all["synthetic_specs"]
        .as_array()
        .expect("synthetic_specs");
    let spec_sha: BTreeMap<String, String> = specs
        .iter()
        .map(|s| {
            (
                s["path"].as_str().expect("spec path").to_string(),
                s["sha256"].as_str().expect("spec sha").to_string(),
            )
        })
        .collect();
    for case in cases_index() {
        let id = case["case_id"].as_str().expect("case_id");
        let prep = read_json(&format!("cases/{id}/prep.json"));
        // Loader acceptance: every payload deserializes into the live
        // PrepBundle shape. PrepBundle itself carries no
        // deny_unknown_fields (unknown keys are ignored there); the
        // key-set contract is pinned by the eight-key + nested-key
        // assertions in seed_prep_files_are_strict_eight_keys_without_leakage
        // (ReviewTarget/RepositoryId do deny unknown fields).
        let bundle: PrepBundle =
            serde_json::from_value(prep.clone()).expect("live loader accepts prep");
        assert_eq!(
            bundle.schema_version,
            caduceus::review::engine::prep::PREP_BUNDLE_SCHEMA_VERSION,
            "prep schema_version {id}"
        );
        assert_eq!(bundle.target.repository.owner, "synthetic-golden-seed");
        assert_eq!(bundle.target.repository.repo, "seed-corpus");
        let changed = prep["changed_files"].as_array().expect("changed_files");
        // diff_hash8 recomputed from payload bytes, never trusted stored.
        let mut concat = String::new();
        for file in changed {
            concat.push_str(file["diff"].as_str().expect("diff"));
        }
        let recomputed8 = sha256_hex(concat.as_bytes())[..8].to_string();
        assert_eq!(
            case["diff_hash8"].as_str(),
            Some(recomputed8.as_str()),
            "diff_hash8 binds payload bytes {id}"
        );
        // Spec sha recomputed over the core carrying the recomputed hash.
        let meta = read_json(&format!("cases/{id}/meta.json"));
        assert_eq!(
            meta["diff_hash8"].as_str(),
            Some(recomputed8.as_str()),
            "meta diff_hash8 binds payload bytes {id}"
        );
        let files: Vec<Value> = changed.iter().map(|f| f["path"].clone()).collect();
        let core = serde_json::json!({
            "shape_id": meta["shape_id"],
            "stratum": meta["stratum"],
            "title": prep["pr_title"],
            "diff_hash8": recomputed8,
            "files": files,
        });
        let mut bytes = canonical_bytes(&core).expect("canonical core");
        bytes.push(b'\n');
        assert_eq!(
            spec_sha.get(&format!("cases/{id}")).map(String::as_str),
            Some(sha256_hex(&bytes).as_str()),
            "synthetic_specs sha binds {id}"
        );
        // Labels bind to payload bytes: path in prep, line an added
        // line of that file's diff, symbol present in its post-image.
        let expected = read_json(&format!("cases/{id}/expected.json"));
        for finding in expected["findings"].as_array().expect("findings") {
            let path = finding["path"].as_str().expect("finding path");
            let line = finding["line"].as_u64().expect("finding line");
            let file = changed
                .iter()
                .find(|f| f["path"].as_str() == Some(path))
                .unwrap_or_else(|| panic!("finding path {path} in prep {id}"));
            let diff = file["diff"].as_str().expect("diff");
            let reparsed = parse_added_lines(diff);
            let stored: Vec<(u64, &str)> = file["added_lines"]
                .as_array()
                .expect("added_lines")
                .iter()
                .map(|a| {
                    (
                        a["line"].as_u64().expect("added line"),
                        a["text"].as_str().expect("added text"),
                    )
                })
                .collect();
            let reparsed_pairs: Vec<(u64, &str)> = reparsed
                .iter()
                .map(|a| (u64::from(a.line), a.text.as_str()))
                .collect();
            assert_eq!(
                stored, reparsed_pairs,
                "stored added_lines equal live-parser reparse {id} {path}"
            );
            let added: BTreeSet<u64> = reparsed_pairs.iter().map(|(l, _)| *l).collect();
            assert!(
                added.contains(&line),
                "finding line {line} is an added line in {id} {path}"
            );
            if let Some(symbol) = finding["symbol"].as_str() {
                let post = diff
                    .lines()
                    .filter(|l| (l.starts_with('+') && !l.starts_with("+++")) || l.starts_with(' '))
                    .map(|l| &l[1..])
                    .collect::<Vec<_>>()
                    .join("\n");
                assert!(
                    post.contains(symbol),
                    "symbol {symbol} in post-image of {id} {path}"
                );
            }
        }
    }
}

#[test]
fn seed_l2_composite_zones_placements_and_live_ranks() {
    use caduceus::review::engine::prep::{sort_changed_files_by_priority, PrepBundle};

    let mut zone_a = 0usize;
    let mut zone_b = 0usize;
    let mut composite_findings = 0usize;
    let mut kinds_seen: BTreeSet<String> = BTreeSet::new();
    for case in cases_index() {
        if case["stratum"] != "l2-composite" {
            continue;
        }
        let id = case["case_id"].as_str().expect("case_id");
        let meta = read_json(&format!("cases/{id}/meta.json"));
        let prep = read_json(&format!("cases/{id}/prep.json"));
        let expected = read_json(&format!("cases/{id}/expected.json"));
        let zone = meta["zone"].as_str().expect("zone");
        let f = meta["reviewable_f"].as_u64().expect("reviewable_f");
        let changed = prep["changed_files"].as_array().expect("changed_files");
        assert_eq!(
            f,
            changed.len() as u64,
            "meta reviewable_f agrees with prep payload {id}"
        );
        match zone {
            "A" => {
                zone_a += 1;
                assert!((40..=150).contains(&f), "Zone A F range {id}: {f}");
            }
            "B" => {
                zone_b += 1;
                assert!((155..=200).contains(&f), "Zone B F range {id}: {f}");
            }
            other => panic!("unknown composite zone {other} in {id}"),
        }
        let findings = expected["findings"].as_array().expect("findings");
        assert_eq!(findings.len(), 5, "five seeded defects per composite {id}");
        composite_findings += findings.len();
        assert_eq!(
            expected["expected_no_findings"],
            Value::Bool(false),
            "composite cases carry findings {id}"
        );
        // F/C agreement (the S5 v11 expectation): meta
        // total_churn recomputes from payload bytes (added lines
        // + deleted diff lines) — the same sum capture v11's
        // total_churn / reviewable_files must report for these
        // cases in the B3 soak runner.
        let recomputed_churn: u64 = changed
            .iter()
            .map(|file| {
                let added = file["added_lines"].as_array().expect("added_lines").len() as u64;
                let deleted = file["diff"]
                    .as_str()
                    .expect("diff")
                    .lines()
                    .filter(|l| l.starts_with('-') && !l.starts_with("---"))
                    .count() as u64;
                added + deleted
            })
            .sum();
        assert_eq!(
            meta["total_churn"].as_u64(),
            Some(recomputed_churn),
            "meta total_churn agrees with payload {id}"
        );
        // Live-rank pin: sort the bundle with the production
        // sorter and require every placement's tercile, rank and
        // churn to match the frozen generator record. This is
        // the ordering the B3 soak arms actually exercise.
        let bundle: PrepBundle =
            serde_json::from_value(prep.clone()).expect("live loader accepts prep");
        let mut sorted = bundle.changed_files.clone();
        sort_changed_files_by_priority(&mut sorted);
        let total = sorted.len();
        let placements = meta["placements"].as_array().expect("placements");
        assert_eq!(placements.len(), 5, "five placements recorded {id}");
        for placement in placements {
            let kind = placement["kind"].as_str().expect("kind");
            kinds_seen.insert(kind.to_string());
            let path = placement["path"].as_str().expect("placement path");
            let rank = sorted
                .iter()
                .position(|file| file.path == path)
                .unwrap_or_else(|| panic!("placement path {path} not in {id}"));
            let tercile = if rank * 3 < total {
                "high"
            } else if rank * 3 < 2 * total {
                "mid"
            } else {
                "low"
            };
            assert_eq!(
                placement["tercile"].as_str(),
                Some(tercile),
                "live tercile for {kind} in {id}"
            );
            assert_eq!(
                placement["rank"].as_u64(),
                Some(rank as u64),
                "live rank for {kind} in {id}"
            );
            let live_file = sorted.iter().find(|f| f.path == path).expect("file");
            let live_deleted = live_file
                .diff
                .lines()
                .filter(|l| l.starts_with('-') && !l.starts_with("---"))
                .count() as u64;
            let live_churn = live_file.added_lines.len() as u64 + live_deleted;
            assert_eq!(
                placement["churn"].as_u64(),
                Some(live_churn),
                "live churn for {kind} in {id}"
            );
            let gold_here = findings
                .iter()
                .filter(|g| g["path"].as_str() == Some(path))
                .count();
            assert_eq!(gold_here, 1, "one gold per placement {kind} in {id}");
        }
    }
    assert_eq!(zone_a, 14, "Zone A case count (tick T1=B)");
    assert_eq!(zone_b, 6, "Zone B case count (tick T1=B)");
    assert_eq!(
        composite_findings, 100,
        "100 defect-trials per arm (20 cases x 5 defects)"
    );
    for kind in [
        "low_churn_prod",
        "test_file",
        "mid_rank_prod",
        "high_churn_prod",
        "low_rank_prod_b",
        "guard_removal",
    ] {
        assert!(kinds_seen.contains(kind), "placement kind {kind} covered");
    }
}
