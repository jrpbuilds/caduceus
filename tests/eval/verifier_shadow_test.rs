//! Verifier shadow replay harness (CAD-84 validation):
//! replay identical verifier assemblies against two live
//! models and compare verdicts, parse failures, latency
//! and token usage. Inputs are assembled by the production
//! path (`build_prep` + `verify_cluster`) over a generated
//! fixture repo — capture records store outputs only and
//! cannot reconstruct assemblies, so authored-through-
//! production cases are the input source until the #570
//! seed corpus lands.
//!
//! Ignored by default. Live run:
//!   CADUCEUS_SHADOW_LIVE=1 CADUCEUS_LLM_BASE_URL=<v1 url> \
//!   CADUCEUS_LLM_API_KEY=<key> \
//!   cargo test --test verifier_shadow_test -- --ignored \
//!     --exact verifier_shadow_replay_live --nocapture
//! Optional env: CADUCEUS_SHADOW_MODEL_A / _B (defaults:
//! deepseek-v4.1-flash-1214-uncensored / claude-haiku-5.5),
//! CADUCEUS_SHADOW_OUT (report path).
//! Set CADUCEUS_SHADOW_CORPUS=1 to replay the #570 seed corpus
//! (tests/eval/fixtures/seed-corpus) instead of the authored
//! cases: one cluster per gold finding over the corpus prep
//! payloads, with claim title/body templated deterministically
//! from the gold location + cited diff line (the corpus carries
//! no finding prose). Span reads against synthetic paths fail
//! and degrade to no span fence (recorded per record).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use caduceus::infra::config::{Config, LlmConfig};
use caduceus::llm::ReqwestChatClient;
use caduceus::repo::mirror::BareMirror;
use caduceus::review::engine::prep::{build_prep, PrepBundle, PrepInputs};
use caduceus::review::engine::tools::RepoTools;
use caduceus::review::engine::verifier::{verify_cluster, VerifierInputs};
use caduceus::review::gate::VerifierHalf;
use caduceus::review::{Category, Evidence, FindingV3, RepositoryId, ReviewTarget, Severity};
use caduceus::worktree::GitRunner;

#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::tempdir;

fn run_command(cmd: &mut Command) {
    cmd.env_remove("GIT_CONFIG_GLOBAL")
        .env_remove("GIT_CONFIG_SYSTEM")
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_KEY_0")
        .env_remove("GIT_CONFIG_KEY_1")
        .env_remove("GIT_CONFIG_VALUE_0")
        .env_remove("GIT_CONFIG_VALUE_1");
    let output = cmd.output().expect("spawn command");
    if !output.status.success() {
        panic!(
            "command {:?} failed: status={:?}\nstdout={}\nstderr={}",
            cmd,
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

fn commit_all(dir: &Path, message: &str) -> String {
    run_command(Command::new("git").current_dir(dir).args(["add", "-A"]));
    run_command(Command::new("git").current_dir(dir).args([
        "-c",
        "user.name=Test",
        "-c",
        "user.email=t@t",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-q",
        "-m",
        message,
    ]));
    let output = Command::new("git")
        .current_dir(dir)
        .args(["rev-parse", "HEAD"])
        .output()
        .expect("rev-parse");
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

struct FnSpec {
    file: &'static str,
    name: &'static str,
    block: &'static [&'static str],
}

const FNS: &[FnSpec] = &[
    FnSpec {
        file: "src/arith.rs",
        name: "divide",
        block: &["pub fn divide(a: i32, b: i32) -> i32 {", "    a / b", "}"],
    },
    FnSpec {
        file: "src/arith.rs",
        name: "safe_divide",
        block: &[
            "pub fn safe_divide(a: i32, b: i32) -> i32 {",
            "    if b == 0 {",
            "        0",
            "    } else {",
            "        a / b",
            "    }",
            "}",
        ],
    },
    FnSpec {
        file: "src/arith.rs",
        name: "index_get",
        block: &[
            "pub fn index_get(v: &[i32], i: usize) -> i32 {",
            "    v[i]",
            "}",
        ],
    },
    FnSpec {
        file: "src/arith.rs",
        name: "index_get_opt",
        block: &[
            "pub fn index_get_opt(v: &[i32], i: usize) -> i32 {",
            "    *v.get(i).unwrap_or(&0)",
            "}",
        ],
    },
    FnSpec {
        file: "src/arith.rs",
        name: "add_saturating",
        block: &[
            "pub fn add_saturating(a: i32, b: i32) -> i32 {",
            "    a.saturating_add(b)",
            "}",
        ],
    },
    FnSpec {
        file: "src/arith.rs",
        name: "add_wrapping",
        block: &[
            "pub fn add_wrapping(a: i32, b: i32) -> i32 {",
            "    a.wrapping_add(b)",
            "}",
        ],
    },
    FnSpec {
        file: "src/arith.rs",
        name: "prev_len",
        block: &["pub fn prev_len(len: usize) -> usize {", "    len - 1", "}"],
    },
    FnSpec {
        file: "src/arith.rs",
        name: "clamp_score",
        block: &[
            "pub fn clamp_score(x: i32) -> i32 {",
            "    x.clamp(0, 100)",
            "}",
        ],
    },
    FnSpec {
        file: "src/strings.rs",
        name: "parse_port",
        block: &[
            "pub fn parse_port(s: &str) -> u16 {",
            "    s.parse().unwrap()",
            "}",
        ],
    },
    FnSpec {
        file: "src/strings.rs",
        name: "parse_port_opt",
        block: &[
            "pub fn parse_port_opt(s: &str) -> Option<u16> {",
            "    s.parse().ok()",
            "}",
        ],
    },
    FnSpec {
        file: "src/strings.rs",
        name: "first3",
        block: &["pub fn first3(s: &str) -> &str {", "    &s[..3]", "}"],
    },
    FnSpec {
        file: "src/strings.rs",
        name: "greet",
        block: &[
            "pub fn greet(name: &str) -> String {",
            "    format!(\"hello {name}\")",
            "}",
        ],
    },
    FnSpec {
        file: "src/strings.rs",
        name: "expect_port",
        block: &[
            "pub fn expect_port(s: &str) -> u16 {",
            "    s.parse().expect(\"valid port required\")",
            "}",
        ],
    },
    FnSpec {
        file: "src/strings.rs",
        name: "eq_ci",
        block: &[
            "pub fn eq_ci(a: &str, b: &str) -> bool {",
            "    a.eq_ignore_ascii_case(b)",
            "}",
        ],
    },
    FnSpec {
        file: "src/auth.rs",
        name: "token_eq",
        block: &[
            "pub fn token_eq(given: &str, stored: &str) -> bool {",
            "    given == stored",
            "}",
        ],
    },
    FnSpec {
        file: "src/auth.rs",
        name: "token_ct",
        block: &[
            "pub fn token_ct(given: &[u8], stored: &[u8]) -> bool {",
            "    if given.len() != stored.len() {",
            "        return false;",
            "    }",
            "    let mut diff = 0u8;",
            "    for i in 0..given.len() {",
            "        diff |= given[i] ^ stored[i];",
            "    }",
            "    diff == 0",
            "}",
        ],
    },
    FnSpec {
        file: "src/auth.rs",
        name: "hash_pw",
        block: &[
            "pub fn hash_pw(pw: &str) -> u32 {",
            "    pw.bytes()",
            "        .fold(0u32, |a, b| a.wrapping_mul(31).wrapping_add(u32::from(b)))",
            "}",
        ],
    },
    FnSpec {
        file: "src/auth.rs",
        name: "session_valid",
        block: &[
            "pub fn session_valid(expires_at: u64, now: u64) -> bool {",
            "    expires_at > now",
            "}",
        ],
    },
    FnSpec {
        file: "src/auth.rs",
        name: "public_data",
        block: &[
            "pub fn public_data() -> &'static str {",
            "    \"metrics\"",
            "}",
        ],
    },
    FnSpec {
        file: "src/auth.rs",
        name: "admin_action",
        block: &[
            "pub fn admin_action(role: &str) -> bool {",
            "    role == \"admin\"",
            "}",
        ],
    },
];

/// (path, content) per authored file.
type ShadowFiles = Vec<(String, String)>;
/// "file:name" -> (start_line, end_line, first_line), 1-indexed.
type ShadowSpans = HashMap<String, (usize, usize, String)>;

/// Build (path, content) per file plus a span map.
fn build_files() -> (ShadowFiles, ShadowSpans) {
    let mut order: Vec<&str> = Vec::new();
    for f in FNS {
        if !order.contains(&f.file) {
            order.push(f.file);
        }
    }
    let mut files: Vec<(String, String)> = Vec::new();
    let mut spans: HashMap<String, (usize, usize, String)> = HashMap::new();
    for file in order {
        let mut lines: Vec<String> = Vec::new();
        for f in FNS.iter().filter(|f| f.file == file) {
            if !lines.is_empty() {
                lines.push(String::new());
            }
            let start = lines.len() + 1;
            for l in f.block {
                lines.push((*l).to_string());
            }
            let end = lines.len();
            spans.insert(
                format!("{file}:{}", f.name),
                (start, end, f.block[0].to_string()),
            );
        }
        let mut content = lines.join("\n");
        content.push('\n');
        files.push((file.to_string(), content));
    }
    (files, spans)
}

struct ShadowCase {
    rep: FindingV3,
    tag: &'static str,
    file: String,
    func: String,
    /// Per-case prep override (corpus mode); None = shared prep.
    prep: Option<PrepBundle>,
}

struct CaseSpec<'a> {
    file: &'a str,
    func: &'a str,
    category: Category,
    severity: Severity,
    title: &'a str,
    body: &'a str,
    tag: &'static str,
}

fn mkcase(out: &mut Vec<ShadowCase>, spans: &ShadowSpans, spec: &CaseSpec) {
    let CaseSpec {
        file,
        func,
        category,
        severity,
        title,
        body,
        tag,
    } = spec;
    let (start, end, first_line) = spans
        .get(&format!("{file}:{func}"))
        .expect("span for case")
        .clone();
    let id = format!("shadow-{}", out.len());
    out.push(ShadowCase {
        rep: FindingV3 {
            id,
            severity: *severity,
            category: *category,
            confidence: 85,
            title: title.to_string(),
            body: body.to_string(),
            path: Some(file.to_string()),
            line: Some(start as u32),
            line_end: Some(end as u32),
            symbol: Some(func.to_string()),
            evidence: vec![Evidence {
                path: file.to_string(),
                line_start: start as u32,
                line_end: end as u32,
                snippet: first_line,
            }],
            repro: None,
            remediation: None,
            source_finder: "shadow".to_string(),
            verifier: None,
            legacy: false,
            finder_confidence: Some(80),
            proposed_severity: None,
            gate: None,
        },
        tag,
        file: file.to_string(),
        func: func.to_string(),
        prep: None,
    });
}

fn build_cases(spans: &ShadowSpans) -> Vec<ShadowCase> {
    let mut cases: Vec<ShadowCase> = Vec::new();
    type Pair = (
        &'static str,
        &'static str,
        Category,
        Severity,
        &'static str,
        &'static str,
        &'static str,
        &'static str,
    );
    // (file, func, category, severity, accurate title, accurate body,
    //  inverted title, inverted body)
    let pairs: &[Pair] = &[
        ("src/arith.rs", "divide", Category::Correctness, Severity::Warning,
         "Division by zero panics", "divide performs a / b with no zero check on b, so b == 0 panics.",
         "Zero divisor handled gracefully", "divide returns 0 when b is 0 instead of panicking."),
        ("src/arith.rs", "safe_divide", Category::Correctness, Severity::Warning,
         "Zero divisor guarded", "safe_divide returns 0 when b is 0 before dividing.",
         "Division by zero panics", "safe_divide panics when b is 0 because it divides unchecked."),
        ("src/arith.rs", "index_get", Category::Correctness, Severity::Warning,
         "Out-of-bounds index panics", "index_get indexes v[i] directly, panicking when i is out of bounds.",
         "Index access bounds-checked", "index_get clamps i to the vector length before indexing."),
        ("src/arith.rs", "index_get_opt", Category::Correctness, Severity::Warning,
         "Missing index returns default", "index_get_opt uses get().unwrap_or(&0), returning 0 for missing indices.",
         "Out-of-bounds index panics", "index_get_opt panics when i equals the vector length."),
        ("src/arith.rs", "add_saturating", Category::Correctness, Severity::Suggestion,
         "Saturating addition prevents overflow", "add_saturating uses saturating_add, pinning at the maximum instead of overflowing.",
         "Addition wraps on overflow", "add_saturating wraps around silently on overflow like plain addition."),
        ("src/arith.rs", "add_wrapping", Category::Correctness, Severity::Warning,
         "Wrapping addition overflows silently", "add_wrapping uses wrapping_add, so overflow wraps with no signal.",
         "Overflow saturates at maximum", "add_wrapping pins the result at the maximum on overflow."),
        ("src/arith.rs", "prev_len", Category::Correctness, Severity::Warning,
         "Underflow when len is zero", "prev_len computes len - 1 on usize, underflowing when len is 0.",
         "Zero length handled", "prev_len returns 0 when len is 0 instead of underflowing."),
        ("src/arith.rs", "clamp_score", Category::Correctness, Severity::Suggestion,
         "Score clamped to range", "clamp_score clamps x into the 0..=100 range via clamp.",
         "Upper bound not enforced", "clamp_score allows values above 100 through unchanged."),
        ("src/strings.rs", "parse_port", Category::Correctness, Severity::Warning,
         "Invalid port panics via unwrap", "parse_port unwraps the parse result, panicking on non-numeric input.",
         "Invalid input returns None", "parse_port returns an Option that is None for invalid input."),
        ("src/strings.rs", "parse_port_opt", Category::Correctness, Severity::Warning,
         "Invalid input yields None", "parse_port_opt maps parse errors to None via ok().",
         "Invalid port panics", "parse_port_opt panics on non-numeric input via unwrap."),
        ("src/strings.rs", "first3", Category::Correctness, Severity::Warning,
         "Byte-index slicing can panic", "first3 slices the string by byte index, panicking on short strings or non-char-boundary indices.",
         "Truncation is character-safe", "first3 takes characters with chars().take(3), so multibyte text cannot panic."),
        ("src/strings.rs", "greet", Category::Correctness, Severity::Suggestion,
         "Name interpolated as argument", "greet passes name as a format argument, so braces in name are literal text.",
         "Format-string injection via name", "greet builds the format string from name, allowing brace injection."),
        ("src/strings.rs", "expect_port", Category::Correctness, Severity::Warning,
         "Explicit expect on parse", "expect_port panics with 'valid port required' when parsing fails.",
         "Silent fallback on bad input", "expect_port substitutes port 0 when parsing fails."),
        ("src/strings.rs", "eq_ci", Category::Correctness, Severity::Suggestion,
         "Case-insensitive comparison", "eq_ci uses eq_ignore_ascii_case, so ASCII case differences compare equal.",
         "Comparison is case-sensitive", "eq_ci compares byte-for-byte, so different casing never matches."),
        ("src/auth.rs", "token_eq", Category::Security, Severity::Blocking,
         "Early-exit token comparison", "token_eq uses == on secrets, an early-exit comparison that leaks timing information.",
         "Constant-time comparison", "token_eq compares in constant time regardless of mismatch position."),
        ("src/auth.rs", "token_ct", Category::Security, Severity::Warning,
         "Constant-time comparison loop", "token_ct accumulates XOR differences over all bytes without early exit.",
         "Early-exit on first mismatch", "token_ct returns false at the first differing byte."),
        ("src/auth.rs", "hash_pw", Category::Security, Severity::Blocking,
         "Weak password hash", "hash_pw uses a 31-multiply rolling hash, unsuitable for password storage.",
         "Salted slow KDF", "hash_pw applies a salted, deliberately slow KDF to the password."),
        ("src/auth.rs", "session_valid", Category::Security, Severity::Warning,
         "Expiry checked against now", "session_valid requires expires_at > now, so expired sessions are rejected.",
         "Sessions never expire", "session_valid returns true for any token regardless of expiry."),
        ("src/auth.rs", "public_data", Category::Security, Severity::Warning,
         "No authentication on handler", "public_data returns metrics with no authentication or authorization check.",
         "Admin role required", "public_data rejects callers without the admin role."),
        ("src/auth.rs", "admin_action", Category::Security, Severity::Warning,
         "Admin role enforced", "admin_action only proceeds when role is admin.",
         "Any caller can invoke", "admin_action performs the privileged action without checking role."),
    ];
    for (file, func, cat, sev, at, ab, it, ib) in pairs {
        mkcase(
            &mut cases,
            spans,
            &CaseSpec {
                file,
                func,
                category: *cat,
                severity: *sev,
                title: at,
                body: ab,
                tag: "accurate",
            },
        );
        mkcase(
            &mut cases,
            spans,
            &CaseSpec {
                file,
                func,
                category: *cat,
                severity: *sev,
                title: it,
                body: ib,
                tag: "inverted",
            },
        );
    }
    // Wrong-category variants: the explicit accurate claim (same title/body
    // as the pairs above) filed under a deliberately implausible category,
    // so the expected verdict (Confirmed) and category_agrees (false) are
    // both well defined.
    let wrong: &[(&str, &str, Category, &str, &str)] = &[
        ("src/arith.rs", "divide", Category::Security,
         "Division by zero panics", "divide performs a / b with no zero check on b, so b == 0 panics."),
        ("src/arith.rs", "safe_divide", Category::Security,
         "Zero divisor guarded", "safe_divide returns 0 when b is 0 before dividing."),
        ("src/arith.rs", "index_get", Category::Security,
         "Out-of-bounds index panics", "index_get indexes v[i] directly, panicking when i is out of bounds."),
        ("src/arith.rs", "prev_len", Category::Security,
         "Underflow when len is zero", "prev_len computes len - 1 on usize, underflowing when len is 0."),
        ("src/arith.rs", "clamp_score", Category::Security,
         "Score clamped to range", "clamp_score clamps x into the 0..=100 range via clamp."),
        ("src/strings.rs", "parse_port", Category::Security,
         "Invalid port panics via unwrap", "parse_port unwraps the parse result, panicking on non-numeric input."),
        ("src/strings.rs", "first3", Category::Security,
         "Byte-index slicing can panic", "first3 slices the string by byte index, panicking on short strings or non-char-boundary indices."),
        ("src/strings.rs", "greet", Category::Security,
         "Name interpolated as argument", "greet passes name as a format argument, so braces in name are literal text."),
        ("src/auth.rs", "token_eq", Category::Correctness,
         "Early-exit token comparison", "token_eq uses == on secrets, an early-exit comparison that leaks timing information."),
        ("src/auth.rs", "hash_pw", Category::Correctness,
         "Weak password hash", "hash_pw uses a 31-multiply rolling hash, unsuitable for password storage."),
        ("src/auth.rs", "session_valid", Category::Correctness,
         "Expiry checked against now", "session_valid requires expires_at > now, so expired sessions are rejected."),
        ("src/auth.rs", "admin_action", Category::Correctness,
         "Admin role enforced", "admin_action only proceeds when role is admin."),
    ];
    for (file, func, cat, title, body) in wrong {
        mkcase(
            &mut cases,
            spans,
            &CaseSpec {
                file,
                func,
                category: *cat,
                severity: Severity::Warning,
                title,
                body,
                tag: "wrongcat",
            },
        );
    }
    cases
}

#[test]
fn shadow_cases_generate_within_file_bounds() {
    let (files, spans) = build_files();
    let cases = build_cases(&spans);
    assert!(
        cases.len() >= 50,
        "need >=50 clusters (>=100 verdicts across two models), got {}",
        cases.len()
    );
    let line_counts: HashMap<String, usize> = files
        .iter()
        .map(|(p, c)| (p.clone(), c.lines().count()))
        .collect();
    for case in &cases {
        let (start, end, _) = spans
            .get(&format!("{}:{}", case.file, case.func))
            .expect("span");
        let total = line_counts[&case.file];
        assert!(
            *start >= 1 && *start <= *end && *end <= total,
            "span {start}..{end} outside {} ({total} lines)",
            case.file
        );
        assert_eq!(case.rep.line, Some(*start as u32));
        assert_eq!(case.rep.line_end, Some(*end as u32));
    }
}

fn has_verdict(r: &serde_json::Value) -> bool {
    r["verdict"].is_string()
}

fn verdicts_agree(x: &serde_json::Value, y: &serde_json::Value) -> bool {
    let (xo, yo) = (x["verdict"].as_str(), y["verdict"].as_str());
    xo.is_some() && xo == yo
}

fn halves_agree_any(x: &serde_json::Value, y: &serde_json::Value) -> bool {
    verdicts_agree(x, y)
        || (x["verdict"].as_str().is_none()
            && y["verdict"].as_str().is_none()
            && x["half"].as_str() == y["half"].as_str())
}

#[test]
fn shadow_agreement_helpers() {
    let confirmed = serde_json::json!({"half": "outcome", "verdict": "Confirmed"});
    let refuted = serde_json::json!({"half": "outcome", "verdict": "Refuted"});
    let err_parse = serde_json::json!({"half": "error:parse", "verdict": null});
    let err_transport = serde_json::json!({"half": "error:transport", "verdict": null});
    assert!(verdicts_agree(&confirmed, &confirmed));
    assert!(!verdicts_agree(&confirmed, &refuted));
    assert!(!verdicts_agree(&confirmed, &err_parse));
    assert!(!verdicts_agree(&err_parse, &err_parse));
    assert!(halves_agree_any(&confirmed, &confirmed));
    assert!(!halves_agree_any(&confirmed, &refuted));
    assert!(halves_agree_any(&err_parse, &err_parse));
    assert!(!halves_agree_any(&err_parse, &err_transport));
    assert!(has_verdict(&confirmed));
    assert!(!has_verdict(&err_parse));
}

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key)
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn live_shadow_client() -> (ReqwestChatClient, String, String) {
    assert_eq!(
        std::env::var("CADUCEUS_SHADOW_LIVE").as_deref(),
        Ok("1"),
        "set CADUCEUS_SHADOW_LIVE=1 to run the live shadow replay"
    );
    let base_url = std::env::var("CADUCEUS_LLM_BASE_URL")
        .expect("CADUCEUS_LLM_BASE_URL required for live shadow replay");
    let api_key = std::env::var("CADUCEUS_LLM_API_KEY")
        .expect("CADUCEUS_LLM_API_KEY required for live shadow replay");
    let model_a = env_or(
        "CADUCEUS_SHADOW_MODEL_A",
        "deepseek-v4.1-flash-1214-uncensored",
    );
    let model_b = env_or("CADUCEUS_SHADOW_MODEL_B", "claude-haiku-5.5");
    let llm = LlmConfig {
        base_url: Some(base_url),
        model: Some(model_a.clone()),
        verifier_model: Some(model_b.clone()),
        api_key: Some(api_key),
    };
    let client = ReqwestChatClient::new(&llm, Duration::from_secs(180)).expect("live client");
    (client, model_a, model_b)
}

fn shadow_inputs(cfg: &Config) -> VerifierInputs<'_> {
    VerifierInputs {
        voice_cfg: cfg,
        // Mirror production (per_review.rs): the API key is the redaction
        // secret, so it never leaks into egress even if a span contained it.
        secret: std::env::var("CADUCEUS_LLM_API_KEY")
            .ok()
            .filter(|s| !s.is_empty()),
        cancel: None,
        deadline: None,
        token_cap: 0,
        stage_before: 0,
    }
}

fn corpus_root() -> PathBuf {
    // Env override lets the live run execute from a copied corpus
    // tree on another host (the binary otherwise reads the
    // compile-time manifest path, as the pin test does).
    if let Ok(dir) = std::env::var("CADUCEUS_SHADOW_CORPUS_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/eval/fixtures/seed-corpus")
}

fn corpus_category(s: &str) -> Category {
    match s {
        "correctness" => Category::Correctness,
        "security" => Category::Security,
        "performance" => Category::Performance,
        "api_compat" => Category::ApiCompat,
        "tests" => Category::Tests,
        "docs" => Category::Docs,
        "style" => Category::Style,
        _ => Category::Other,
    }
}

fn corpus_severity(s: &str) -> Severity {
    match s {
        "blocking" => Severity::Blocking,
        "warning" => Severity::Warning,
        _ => Severity::Suggestion,
    }
}

/// Build one ShadowCase per gold finding in the #570 seed corpus.
/// The corpus carries no finding prose (locations/categories only),
/// so claim title/body are templated deterministically from the
/// gold location and its cited diff line; the prep is the corpus
/// payload itself. Cases with expected_no_findings yield none.
fn build_corpus_cases() -> Vec<ShadowCase> {
    let root = corpus_root();
    let read = |rel: &str| -> serde_json::Value {
        let raw = std::fs::read_to_string(root.join(rel)).expect("corpus fixture readable");
        serde_json::from_str(&raw).expect("corpus fixture parses")
    };
    let index = read("cases.json").as_array().expect("cases array").clone();
    let mut out = Vec::new();
    for entry in &index {
        let id = entry["case_id"].as_str().expect("case_id");
        let prep_val = read(&format!("cases/{id}/prep.json"));
        let bundle: PrepBundle =
            serde_json::from_value(prep_val.clone()).expect("corpus prep loads");
        let expected = read(&format!("cases/{id}/expected.json"));
        let findings = expected["findings"].as_array().expect("findings");
        for (idx, f) in findings.iter().enumerate() {
            let path = f["path"].as_str().expect("finding path");
            let line = f["line"].as_u64().expect("finding line") as u32;
            let file = prep_val["changed_files"]
                .as_array()
                .expect("changed_files")
                .iter()
                .find(|c| c["path"].as_str() == Some(path))
                .expect("finding path in prep");
            let line_text = file["added_lines"]
                .as_array()
                .expect("added_lines")
                .iter()
                .find(|a| a["line"].as_u64() == Some(u64::from(line)))
                .expect("finding line is an added line")["text"]
                .as_str()
                .expect("added line text")
                .to_string();
            let category_s = f["category"].as_str().expect("finding category");
            let severity_s = f["severity"].as_str().expect("finding severity");
            let symbol = f["symbol"].as_str().map(str::to_string);
            let sym_part = symbol
                .as_ref()
                .map(|s| format!(" ({s})"))
                .unwrap_or_default();
            let rep = FindingV3 {
                id: format!("{id}#{idx}"),
                severity: corpus_severity(severity_s),
                category: corpus_category(category_s),
                confidence: 85,
                title: format!("{category_s} defect at {path}:{line}"),
                body: format!(
                    "The diff introduces a {category_s} issue at {path}:{line}{sym_part}: `{line_text}` Filed as {severity_s}."
                ),
                path: Some(path.to_string()),
                line: Some(line),
                line_end: Some(line),
                symbol: symbol.clone(),
                evidence: vec![Evidence {
                    path: path.to_string(),
                    line_start: line,
                    line_end: line,
                    snippet: line_text,
                }],
                repro: None,
                remediation: None,
                source_finder: "seed-corpus".to_string(),
                verifier: None,
                legacy: f["legacy"].as_bool().unwrap_or(false),
                finder_confidence: Some(80),
                proposed_severity: None,
                gate: None,
            };
            out.push(ShadowCase {
                func: symbol.unwrap_or_default(),
                rep,
                tag: "corpus",
                file: path.to_string(),
                prep: Some(bundle.clone()),
            });
        }
    }
    out
}

#[test]
fn corpus_cases_build_from_seed_corpus() {
    let cases = build_corpus_cases();
    let root = corpus_root();
    let index: Vec<serde_json::Value> = serde_json::from_str(
        &std::fs::read_to_string(root.join("cases.json")).expect("cases.json readable"),
    )
    .expect("cases parse");
    let mut gold = 0usize;
    for entry in &index {
        let id = entry["case_id"].as_str().expect("case_id");
        let expected: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(root.join(format!("cases/{id}/expected.json")))
                .expect("expected readable"),
        )
        .expect("expected parses");
        gold += expected["findings"].as_array().expect("findings").len();
    }
    assert_eq!(cases.len(), gold, "one shadow case per gold finding");
    for c in &cases {
        assert_eq!(c.tag, "corpus");
        assert!(c.prep.is_some(), "corpus case carries its prep payload");
        assert!(c.rep.line.is_some());
    }
}

/// Corpus-mode setup: dummy one-commit repo for RepoTools (span
/// reads against synthetic paths fail and degrade to no span
/// fence, recorded via span_read) plus the corpus cases.
async fn corpus_setup() -> (Vec<ShadowCase>, PrepBundle, RepoTools, Config) {
    let root = tempdir("verifier-shadow-corpus");
    let work = root.join("work");
    std::fs::create_dir_all(work.join("src")).expect("mkdir src");
    run_command(
        Command::new("git")
            .current_dir(&work)
            .args(["init", "-q", "-b", "main"]),
    );
    std::fs::write(work.join("src/lib.rs"), "// corpus replay dummy head\n").expect("write");
    let head = commit_all(&work, "base");
    let remote = root.join("remote.git");
    run_command(Command::new("git").args([
        "clone",
        "--bare",
        "-q",
        &work.to_string_lossy(),
        &remote.to_string_lossy(),
    ]));
    let mut cfg = Config::test_defaults(&root);
    cfg.repo_storage_root = root.join("repos");
    cfg.git_timeout_seconds = 30;
    let runner = GitRunner::new(&cfg);
    let remote_url = format!("file://{}", remote.display());
    let mirror = BareMirror::ensure(&runner, &cfg, "o", "r", &remote_url, "main")
        .await
        .expect("ensure mirror");
    mirror.fetch_sha(&runner, &head).await.expect("fetch head");
    let tools = RepoTools::new(mirror.clone(), runner.clone(), &head, &head)
        .await
        .expect("tools");
    let cases = build_corpus_cases();
    let shared_prep = cases
        .first()
        .and_then(|c| c.prep.clone())
        .expect("corpus has at least one prep");
    (cases, shared_prep, tools, cfg)
}

async fn authored_setup() -> (Vec<ShadowCase>, PrepBundle, RepoTools, Config) {
    let root = tempdir("verifier-shadow");
    let work = root.join("work");
    std::fs::create_dir_all(work.join("src")).expect("mkdir src");
    run_command(
        Command::new("git")
            .current_dir(&work)
            .args(["init", "-q", "-b", "main"]),
    );
    let (files, spans) = build_files();
    for (path, _) in &files {
        let full = work.join(path);
        std::fs::write(&full, "// base\n").expect("write base");
    }
    let base = commit_all(&work, "base");
    for (path, content) in &files {
        let full = work.join(path);
        std::fs::write(&full, content).expect("write head");
    }
    let head = commit_all(&work, "head");
    let remote = root.join("remote.git");
    run_command(Command::new("git").args([
        "clone",
        "--bare",
        "-q",
        &work.to_string_lossy(),
        &remote.to_string_lossy(),
    ]));

    let mut cfg = Config::test_defaults(&root);
    cfg.repo_storage_root = root.join("repos");
    cfg.git_timeout_seconds = 30;
    let runner = GitRunner::new(&cfg);
    let remote_url = format!("file://{}", remote.display());
    let mirror = BareMirror::ensure(&runner, &cfg, "o", "r", &remote_url, "main")
        .await
        .expect("ensure mirror");
    mirror.fetch_sha(&runner, &head).await.expect("fetch head");
    let tools = RepoTools::new(mirror.clone(), runner.clone(), &base, &head)
        .await
        .expect("tools");
    let target = ReviewTarget {
        repository: RepositoryId {
            owner: "o".to_string(),
            repo: "r".to_string(),
        },
        pull_request: 7,
        head_sha: head,
        base_sha: base.clone(),
        base_ref: "main".to_string(),
        merge_base: base.clone(),
    };
    let prep = build_prep(
        &mirror,
        &runner,
        &target,
        PrepInputs {
            pr_title: "Shadow replay PR",
            pr_body: "body",
            discussion: "",
            prior_findings: Vec::new(),
            cancel: None,
        },
    )
    .await
    .expect("prep");

    let cases = build_cases(&spans);
    (cases, prep, tools, cfg)
}

#[tokio::test]
#[ignore = "live shadow replay: set CADUCEUS_SHADOW_LIVE=1 plus gateway env"]
async fn verifier_shadow_replay_live() {
    let (client, model_a, model_b) = live_shadow_client();

    let corpus_mode = std::env::var("CADUCEUS_SHADOW_CORPUS").as_deref() == Ok("1");
    let (cases, prep, tools, cfg) = if corpus_mode {
        corpus_setup().await
    } else {
        authored_setup().await
    };
    let inputs = shadow_inputs(&cfg);
    let models: [(&str, &str); 2] = [("a", &model_a), ("b", &model_b)];
    let mut records: Vec<serde_json::Value> = Vec::new();
    for case in &cases {
        for (label, model) in models {
            let started = Instant::now();
            let rec = match verify_cluster(
                &client,
                model,
                &case.rep,
                case.prep.as_ref().unwrap_or(&prep),
                &tools,
                &inputs,
            )
            .await
            {
                Ok(row) => {
                    let (mut prompt_tok, mut completion_tok) = (0u64, 0u64);
                    for u in row.usage.iter().flatten() {
                        prompt_tok += u.prompt_tokens.unwrap_or(0);
                        completion_tok += u.completion_tokens.unwrap_or(0);
                    }
                    let (half, verdict, confidence, category_agrees) = match &row.half {
                        VerifierHalf::Outcome {
                            verdict,
                            confidence,
                            category_agrees,
                        } => (
                            "outcome".to_string(),
                            Some(format!("{verdict:?}")),
                            Some(*confidence),
                            Some(*category_agrees),
                        ),
                        VerifierHalf::Error(class) => {
                            (format!("error:{class:?}"), None, None, None)
                        }
                    };
                    serde_json::json!({
                        "case_id": case.rep.id,
                        "file": case.file,
                        "func": case.func,
                        "tag": case.tag,
                        "model_label": label,
                        "model": model,
                        "half": half,
                        "verdict": verdict,
                        "confidence": confidence,
                        "category_agrees": category_agrees,
                        "attempts": row.attempts,
                        "sends": row.sends,
                        "prompt_tokens": prompt_tok,
                        "completion_tokens": completion_tok,
                        "ms": started.elapsed().as_millis() as u64,
                        "span_read": format!("{:?}", row.span_read),
                        "terminal_error": null,
                    })
                }
                Err(e) => serde_json::json!({
                    "case_id": case.rep.id,
                    "file": case.file,
                    "func": case.func,
                    "tag": case.tag,
                    "model_label": label,
                    "model": model,
                    "half": "terminal",
                    "verdict": null,
                    "confidence": null,
                    "category_agrees": null,
                    "attempts": null,
                    "sends": null,
                    "prompt_tokens": 0,
                    "completion_tokens": 0,
                    "ms": started.elapsed().as_millis() as u64,
                    "span_read": null,
                    "terminal_error": e.to_string(),
                }),
            };
            records.push(rec);
        }
    }

    let by_case: HashMap<String, Vec<&serde_json::Value>> = records.iter().fold(
        HashMap::new(),
        |mut m: HashMap<String, Vec<&serde_json::Value>>, r| {
            m.entry(r["case_id"].as_str().unwrap_or("").to_string())
                .or_default()
                .push(r);
            m
        },
    );
    let mut agree_verdict = 0u64;
    let mut agree_any = 0u64;
    let mut paired = 0u64;
    for recs in by_case.values() {
        if recs.len() != 2 {
            continue;
        }
        paired += 1;
        let (x, y) = (recs[0], recs[1]);
        if verdicts_agree(x, y) {
            agree_verdict += 1;
        }
        if halves_agree_any(x, y) {
            agree_any += 1;
        }
    }
    let per_model = |label: &str| {
        let mine: Vec<&serde_json::Value> = records
            .iter()
            .filter(|r| r["model_label"].as_str() == Some(label))
            .collect();
        let error_rows = mine
            .iter()
            .filter(|r| {
                r["half"]
                    .as_str()
                    .map(|h| h.starts_with("error"))
                    .unwrap_or(false)
            })
            .count();
        let repairs = mine
            .iter()
            .filter(|r| r["attempts"].as_u64().map(|a| a >= 2).unwrap_or(false))
            .count();
        let mut lat: Vec<u64> = mine.iter().filter_map(|r| r["ms"].as_u64()).collect();
        lat.sort_unstable();
        let p50 = if lat.is_empty() {
            0
        } else {
            lat[lat.len() / 2]
        };
        serde_json::json!({
            "model": mine.first().and_then(|r| r["model"].as_str()).unwrap_or(""),
            "verdicts": mine.iter().filter(|r| has_verdict(r)).count(),
            "error_rows": error_rows,
            "repair_attempts_ge2": repairs,
            "prompt_tokens": mine.iter().filter_map(|r| r["prompt_tokens"].as_u64()).sum::<u64>(),
            "completion_tokens": mine.iter().filter_map(|r| r["completion_tokens"].as_u64()).sum::<u64>(),
            "latency_ms_p50": p50,
            "latency_ms_max": lat.last().copied().unwrap_or(0),
        })
    };
    let report = serde_json::json!({
        "schema": "verifier-shadow/1",
        "models": { "a": model_a, "b": model_b },
        "cases": cases.len(),
        "paired": paired,
        "agree_verdict": agree_verdict,
        "agree_any": agree_any,
        "per_model": { "a": per_model("a"), "b": per_model("b") },
        "records": records,
    });
    let out_path = env_or("CADUCEUS_SHADOW_OUT", "verifier-shadow-report.json");
    std::fs::write(
        &out_path,
        serde_json::to_string_pretty(&report).expect("serialize"),
    )
    .expect("write shadow report");
    println!(
        "SHADOW_SUMMARY cases={} paired={} agree_verdict={} agree_any={} out={}",
        cases.len(),
        paired,
        agree_verdict,
        agree_any,
        out_path
    );
}
