//! Eval Slice B golden seed corpus pins (tests-only).
//!
//! The committed corpus under `tests/eval/fixtures/seed-corpus/`
//! is generator-owned (`tests/eval/gen_seed_corpus.py`;
//! regenerate, never hand-edit outputs). All 29 cases are
//! `origin: synthetic` golden fixtures shaped by the
//! synthetic-fixtures spec (16 SYN templates) plus fix/feat
//! fillers to the smoke-stratum minimums; the real-history
//! operator seed (enumeration, labelling, freeze acts) stays
//! out of the repo. Canonical rules mirror freeze spec §3
//! (sorted keys, compact, UTF-8, floats refused, cases sorted
//! by `case_id`, one trailing newline) — duplicated here as a
//! small standalone reader; the Slice A harness core carries
//! its own copies and dedupe is deferred.

use caduceus::review::packs::RUBRIC_VERSION;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

fn corpus_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/eval/fixtures/seed-corpus")
}

fn read_json(rel: &str) -> Value {
    let path = corpus_root().join(rel);
    let raw = std::fs::read_to_string(&path).expect("fixture readable");
    serde_json::from_str(&raw).expect("fixture parses")
}

fn write_canonical(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                out.push_str(&i.to_string());
            } else if let Some(u) = n.as_u64() {
                out.push_str(&u.to_string());
            } else {
                panic!("float in canonical fixture bytes");
            }
        }
        Value::String(s) => out.push_str(&serde_json::to_string(s).expect("string encode")),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (i, key) in keys.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(key).expect("key encode"));
                out.push(':');
                write_canonical(&map[*key], out);
            }
            out.push('}');
        }
    }
}

fn canonical_bytes(value: &Value) -> Vec<u8> {
    let mut s = String::new();
    write_canonical(value, &mut s);
    s.into_bytes()
}

fn canonical_cases_bytes(cases: &[Value]) -> Vec<u8> {
    let mut sorted: Vec<Value> = cases.to_vec();
    sorted.sort_by(|a, b| {
        a["case_id"]
            .as_str()
            .expect("case_id")
            .cmp(b["case_id"].as_str().expect("case_id"))
    });
    let mut bytes = canonical_bytes(&Value::Array(sorted));
    bytes.push(b'\n');
    bytes
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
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
    let recomputed = canonical_cases_bytes(&cases_index());
    assert_eq!(
        recomputed, on_disk,
        "committed cases.json is canonical byte-exact"
    );
    assert_eq!(
        sha256_hex(&on_disk),
        "c42e06dd400acdd2b826c40a142d419c1865d66f1df0cecb3c5e70582c0aec23"
    );
    assert_eq!(&sha256_hex(&on_disk)[..8], "c42e06dd");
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
    assert_eq!(manifest["cases_count"], 29);
    assert_eq!(manifest["enumeration"]["rev_list_count"], 29);
    assert_eq!(manifest["corpus_label_version"], 1);
    let versions = manifest["label_versions"]
        .as_object()
        .expect("label_versions");
    assert_eq!(versions.len(), 29);
    for case in cases_index() {
        let id = case["case_id"].as_str().expect("case_id");
        assert_eq!(
            versions.get(id),
            case.get("label_version"),
            "label version agrees"
        );
    }
    assert_eq!(manifest["uncertain"]["numerator"], 0);
    assert_eq!(manifest["uncertain"]["denominator"], 29);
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
    assert_eq!(meta["origin_counts"]["synthetic"], 29);
    assert_eq!(meta["unit_count"], 29);
    assert_eq!(meta["rev_list_count"], 29);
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
            assert_eq!(
                skipped["bytes"].as_u64(),
                Some(0),
                "path-classified skips carry bytes 0 in {id}"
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
    assert_eq!(
        security_findings, 6,
        "security stratum reaches >=6 expected findings"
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
        let mut bytes = canonical_bytes(&core);
        bytes.push(b'\n');
        let expect_id = format!("case-synth-{}", &sha256_hex(&bytes)[..12]);
        assert_eq!(id, expect_id, "synthetic case-id scheme");
    }
    assert_eq!(ids.len(), 29);
    assert_eq!(diffs.len(), 29, "E5 dedupe: distinct diff content");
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
        assert!(files.len() <= 3, "SYN-P7 file bound {id}");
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
        assert!(added <= 150, "SYN-P7 added-lines bound {id}");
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
    assert_eq!(specs.len(), 29);
    let rows = std::fs::read_dir(corpus_root().join("cases")).expect("cases dir");
    assert_eq!(rows.count(), 29, "one directory per case");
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
        let mut bytes = canonical_bytes(&core);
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
