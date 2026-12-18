//! Verifier shadow replay harness (CAD-84 validation):
//! replay identical verifier assemblies against two live
//! models and compare verdicts, parse failures, latency
//! and token usage. Inputs are assembled by the production
//! path (`build_prep` + `verify_cluster`) over a generated
//! fixture repo — capture records store outputs only and
//! cannot reconstruct assemblies, so authored-through-
//! production cases are the input source until the #570
//! seed corpus lands.
//! Run 4 scales the authored set to 116 clusters: the 52
//! run-1/2 clusters retained verbatim plus 64 same-method
//! additions authored for run 4 (28 accurate/inverted pairs
//! and 8 wrong-category variants), truth by construction
//! against the authored bodies.
//!
//! Ignored by default. Live run:
//!   CADUCEUS_SHADOW_LIVE=1 CADUCEUS_LLM_BASE_URL=<v1 url> \
//!   CADUCEUS_LLM_API_KEY=<key> \
//!   cargo test --test verifier_shadow_test -- --ignored \
//!     --exact verifier_shadow_replay_live --nocapture
//! Optional env: CADUCEUS_SHADOW_MODEL_A / _B (defaults:
//! deepseek-v4.1-flash-1214-uncensored / claude-haiku-5.5),
//! CADUCEUS_SHADOW_OUT (report path).

use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use caduceus::infra::config::{Config, LlmConfig};
use caduceus::llm::ReqwestChatClient;
use caduceus::repo::mirror::BareMirror;
use caduceus::review::engine::prep::{build_prep, PrepInputs};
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
    // --- Run-4 additions (authored same-method cases; truth by
    // construction against the bodies below). ---
    FnSpec {
        file: "src/arith.rs",
        name: "mul_wrap",
        block: &[
            "pub fn mul_wrap(a: u32, b: u32) -> u32 {",
            "    a.wrapping_mul(b)",
            "}",
        ],
    },
    FnSpec {
        file: "src/arith.rs",
        name: "div_checked",
        block: &[
            "pub fn div_checked(a: i32, b: i32) -> Option<i32> {",
            "    a.checked_div(b)",
            "}",
        ],
    },
    FnSpec {
        file: "src/arith.rs",
        name: "last_elem",
        block: &[
            "pub fn last_elem(values: &[i32]) -> i32 {",
            "    values[values.len() - 1]",
            "}",
        ],
    },
    FnSpec {
        file: "src/arith.rs",
        name: "sum_all",
        block: &[
            "pub fn sum_all(values: &[i32]) -> i32 {",
            "    values.iter().sum()",
            "}",
        ],
    },
    FnSpec {
        file: "src/arith.rs",
        name: "abs_gap",
        block: &[
            "pub fn abs_gap(a: i32, b: i32) -> u32 {",
            "    a.abs_diff(b)",
            "}",
        ],
    },
    FnSpec {
        file: "src/arith.rs",
        name: "midpoint",
        block: &[
            "pub fn midpoint(a: i32, b: i32) -> i32 {",
            "    (a + b) / 2",
            "}",
        ],
    },
    FnSpec {
        file: "src/strings.rs",
        name: "shout",
        block: &[
            "pub fn shout(s: &str) -> String {",
            "    s.to_uppercase()",
            "}",
        ],
    },
    FnSpec {
        file: "src/strings.rs",
        name: "has_word",
        block: &[
            "pub fn has_word(s: &str, word: &str) -> bool {",
            "    s.contains(word)",
            "}",
        ],
    },
    FnSpec {
        file: "src/strings.rs",
        name: "first_segment",
        block: &[
            "pub fn first_segment(path: &str) -> &str {",
            "    path.split('/').next().unwrap_or(\"\")",
            "}",
        ],
    },
    FnSpec {
        file: "src/strings.rs",
        name: "display_or_unknown",
        block: &[
            "pub fn display_or_unknown(s: &str) -> &str {",
            "    let trimmed = s.trim();",
            "    if trimmed.is_empty() { \"unknown\" } else { trimmed }",
            "}",
        ],
    },
    FnSpec {
        file: "src/strings.rs",
        name: "repeat_pat",
        block: &[
            "pub fn repeat_pat(n: usize) -> String {",
            "    \"ab\".repeat(n)",
            "}",
        ],
    },
    FnSpec {
        file: "src/strings.rs",
        name: "byte_count",
        block: &[
            "pub fn byte_count(s: &str) -> usize {",
            "    s.len()",
            "}",
        ],
    },
    FnSpec {
        file: "src/auth.rs",
        name: "pw_long_enough",
        block: &[
            "pub fn pw_long_enough(password: &str) -> bool {",
            "    password.len() >= 8",
            "}",
        ],
    },
    FnSpec {
        file: "src/auth.rs",
        name: "session_extend",
        block: &[
            "pub fn session_extend(expires_at: u64, now: u64) -> u64 {",
            "    expires_at.max(now + 3600)",
            "}",
        ],
    },
    FnSpec {
        file: "src/auth.rs",
        name: "role_rank_ok",
        block: &[
            "pub fn role_rank_ok(have: u32, need: u32) -> bool {",
            "    have >= need",
            "}",
        ],
    },
    FnSpec {
        file: "src/auth.rs",
        name: "token_prefix",
        block: &[
            "pub fn token_prefix(token: &str, prefix: &str) -> bool {",
            "    token.starts_with(prefix)",
            "}",
        ],
    },
    FnSpec {
        file: "src/auth.rs",
        name: "audit_line",
        block: &[
            "pub fn audit_line(action: &str) -> String {",
            "    format!(\"action={action}\")",
            "}",
        ],
    },
    FnSpec {
        file: "src/auth.rs",
        name: "rate_allow",
        block: &[
            "pub fn rate_allow(count: u32, limit: u32) -> bool {",
            "    count < limit",
            "}",
        ],
    },
    FnSpec {
        file: "src/collections.rs",
        name: "dedupe_sorted",
        block: &[
            "pub fn dedupe_sorted(values: &mut Vec<i32>) {",
            "    values.sort();",
            "    values.dedup();",
            "}",
        ],
    },
    FnSpec {
        file: "src/collections.rs",
        name: "get_or_default",
        block: &[
            "pub fn get_or_default(map: &mut std::collections::HashMap<String, i32>, key: &str) -> i32 {",
            "    *map.entry(key.to_string()).or_insert(0)",
            "}",
        ],
    },
    FnSpec {
        file: "src/collections.rs",
        name: "count_items",
        block: &[
            "pub fn count_items(items: &[&str]) -> std::collections::HashMap<String, usize> {",
            "    let mut counts = std::collections::HashMap::new();",
            "    for item in items {",
            "        *counts.entry(item.to_string()).or_insert(0) += 1;",
            "    }",
            "    counts",
            "}",
        ],
    },
    FnSpec {
        file: "src/collections.rs",
        name: "top_two",
        block: &[
            "pub fn top_two(values: &[i32]) -> Vec<i32> {",
            "    let mut sorted = values.to_vec();",
            "    sorted.sort_unstable_by(|a, b| b.cmp(a));",
            "    sorted.truncate(2);",
            "    sorted",
            "}",
        ],
    },
    FnSpec {
        file: "src/collections.rs",
        name: "zip_pairs",
        block: &[
            "pub fn zip_pairs(a: &[i32], b: &[i32]) -> Vec<(i32, i32)> {",
            "    a.iter().zip(b.iter()).copied().collect()",
            "}",
        ],
    },
    FnSpec {
        file: "src/net.rs",
        name: "split_peer",
        block: &[
            "pub fn split_peer(addr: &str) -> (&str, &str) {",
            "    addr.rsplit_once(':').unwrap_or((addr, \"0\"))",
            "}",
        ],
    },
    FnSpec {
        file: "src/net.rs",
        name: "join_url",
        block: &[
            "pub fn join_url(base: &str, path: &str) -> String {",
            "    format!(\"{base}/{path}\")",
            "}",
        ],
    },
    FnSpec {
        file: "src/net.rs",
        name: "backoff_ms",
        block: &[
            "pub fn backoff_ms(attempt: u32) -> u64 {",
            "    100u64 << attempt.min(10)",
            "}",
        ],
    },
    FnSpec {
        file: "src/net.rs",
        name: "pool_clamped",
        block: &[
            "pub fn pool_clamped(n: usize) -> usize {",
            "    n.clamp(1, 64)",
            "}",
        ],
    },
    FnSpec {
        file: "src/net.rs",
        name: "peer_allowed",
        block: &[
            "pub fn peer_allowed(peer: &str, allowlist: &[&str]) -> bool {",
            "    allowlist.contains(&peer)",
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
        // --- Run-4 additions: accurate claim (true of the body above)
        // plus its inverted counterpart (false), same method as runs 1-2.
        ("src/arith.rs", "mul_wrap", Category::Correctness, Severity::Warning,
         "Wrapping multiplication wraps on overflow", "mul_wrap uses wrapping_mul, so overflow wraps modulo 2^32 with no signal.",
         "Multiplication saturates on overflow", "mul_wrap saturates at u32::MAX when the product overflows."),
        ("src/arith.rs", "div_checked", Category::Correctness, Severity::Warning,
         "Zero divisor yields None", "div_checked uses checked_div, returning None when b is 0.",
         "Zero divisor panics", "div_checked divides directly and panics when b is 0."),
        ("src/arith.rs", "last_elem", Category::Correctness, Severity::Warning,
         "Empty slice panics", "last_elem indexes values[values.len()-1] directly, panicking on an empty slice.",
         "Empty slice returns zero", "last_elem returns 0 when the slice is empty."),
        ("src/arith.rs", "sum_all", Category::Correctness, Severity::Suggestion,
         "Unchecked summation", "sum_all folds with Iterator::sum() and no checked_add calls, leaving overflow unchecked.",
         "Overflow-checked summation", "sum_all uses checked_add for every element and saturates on overflow."),
        ("src/arith.rs", "abs_gap", Category::Correctness, Severity::Suggestion,
         "Unsigned gap without overflow", "abs_gap uses abs_diff, returning the unsigned gap for any i32 pair.",
         "Gap computed with wrapping subtraction", "abs_gap subtracts with wrapping_sub, so extreme pairs wrap."),
        ("src/arith.rs", "midpoint", Category::Correctness, Severity::Warning,
         "Midpoint sum can overflow", "midpoint adds a + b before dividing, which overflows for large same-sign inputs.",
         "Overflow-safe midpoint", "midpoint averages via a + (b - a) / 2, avoiding overflow."),
        ("src/strings.rs", "shout", Category::Performance, Severity::Suggestion,
         "Allocates a new uppercased String", "shout calls to_uppercase, allocating a fresh String for the result.",
         "Mutates the input in place", "shout uppercases the borrow in place without allocating."),
        ("src/strings.rs", "has_word", Category::Correctness, Severity::Suggestion,
         "Substring presence check", "has_word uses contains, testing substring presence anywhere in s.",
         "Whole-string equality check", "has_word compares s for exact equality with word."),
        ("src/strings.rs", "first_segment", Category::Correctness, Severity::Warning,
         "Returns first path segment", "first_segment returns split('/').next(), the first slash-delimited segment.",
         "Returns the full path", "first_segment returns path unchanged, slashes included."),
        ("src/strings.rs", "display_or_unknown", Category::Correctness, Severity::Suggestion,
         "Blank input falls back to 'unknown'", "display_or_unknown returns 'unknown' when the trimmed input is empty.",
         "Blank input returned empty", "display_or_unknown returns the trimmed empty string for blank input."),
        ("src/strings.rs", "repeat_pat", Category::Correctness, Severity::Warning,
         "Repeat can panic on capacity overflow", "repeat_pat calls repeat(n) with no cap, so huge n panics on capacity overflow.",
         "Repeat size capped", "repeat_pat clamps n to a maximum before repeating."),
        ("src/strings.rs", "byte_count", Category::Correctness, Severity::Suggestion,
         "Length counts bytes", "byte_count returns s.len(), the byte length rather than the character count.",
         "Length counts characters", "byte_count counts Unicode scalar values via chars().count()."),
        ("src/auth.rs", "pw_long_enough", Category::Security, Severity::Warning,
         "Length-only password rule", "pw_long_enough checks only that the password is at least 8 bytes long.",
         "Complexity rules enforced", "pw_long_enough also requires mixed case and a digit."),
        ("src/auth.rs", "session_extend", Category::Security, Severity::Suggestion,
         "Expiry extended on activity", "session_extend pushes expiry to at least now + 3600 on each call.",
         "Expiry fixed at issuance", "session_extend returns the original expiry unchanged."),
        ("src/auth.rs", "role_rank_ok", Category::Security, Severity::Warning,
         "Rank comparison allows higher roles", "role_rank_ok treats any rank >= need as sufficient, not only equality.",
         "Exact rank match required", "role_rank_ok passes only when have equals need exactly."),
        ("src/auth.rs", "token_prefix", Category::Security, Severity::Blocking,
         "Prefix-only token acceptance", "token_prefix accepts any token starting with prefix, whatever follows it.",
         "Full token equality required", "token_prefix compares the whole token string for equality."),
        ("src/auth.rs", "audit_line", Category::Security, Severity::Suggestion,
         "Audit line omits the actor", "audit_line records only the action, with no actor identity in the entry.",
         "Actor recorded in audit line", "audit_line includes the acting user alongside the action."),
        ("src/auth.rs", "rate_allow", Category::Security, Severity::Warning,
         "Counter-only rate check", "rate_allow compares a pre-aggregated count against the limit, with no per-request timestamps.",
         "Sliding-window log checked", "rate_allow filters a timestamp log to the trailing window before counting."),
        ("src/collections.rs", "dedupe_sorted", Category::Correctness, Severity::Suggestion,
         "Sorts then dedups", "dedupe_sorted sorts the vector and then removes consecutive duplicates.",
         "Order preserved, duplicates removed", "dedupe_sorted removes duplicates while keeping first-occurrence order."),
        ("src/collections.rs", "get_or_default", Category::Correctness, Severity::Warning,
         "Missing key inserted with zero", "get_or_default uses entry().or_insert(0), inserting a zero entry for missing keys.",
         "Missing key is an error", "get_or_default returns an error for keys absent from the map."),
        ("src/collections.rs", "count_items", Category::Performance, Severity::Suggestion,
         "Counts accumulated in a hash map", "count_items accumulates per-item counts in a HashMap keyed by item.",
         "Linear scan per item", "count_items finds each count by linearly scanning a Vec of pairs."),
        ("src/collections.rs", "top_two", Category::Performance, Severity::Warning,
         "Full sort to take top two", "top_two sorts the whole slice descending before truncating to two elements.",
         "Single-pass largest-two selection", "top_two tracks the two largest values in one pass without sorting."),
        ("src/collections.rs", "zip_pairs", Category::Correctness, Severity::Suggestion,
         "Stops at the shorter input", "zip_pairs uses zip, which ends iteration at the shorter of the two slices.",
         "Panics on length mismatch", "zip_pairs asserts equal lengths and panics when they differ."),
        ("src/net.rs", "split_peer", Category::Correctness, Severity::Warning,
         "Splits at the last colon", "split_peer uses rsplit_once(':'), splitting host and port at the last colon.",
         "Port range validated", "split_peer parses the port and rejects values outside 0..=65535."),
        ("src/net.rs", "join_url", Category::Correctness, Severity::Warning,
         "Concatenation join", "join_url concatenates base and path with format!, without normalising slashes.",
         "Parsed and normalised join", "join_url parses both URLs and resolves dot segments before joining."),
        ("src/net.rs", "backoff_ms", Category::Performance, Severity::Suggestion,
         "Exponential backoff delay", "backoff_ms shifts 100 by the attempt count, doubling the delay each retry (capped by min(10)).",
         "Constant retry delay", "backoff_ms returns the same 100ms delay for every attempt."),
        ("src/net.rs", "pool_clamped", Category::Correctness, Severity::Suggestion,
         "Pool size clamped", "pool_clamped clamps the requested size into the 1..=64 range.",
         "Pool size used as given", "pool_clamped returns n unchanged, whatever size was requested."),
        ("src/net.rs", "peer_allowed", Category::Security, Severity::Warning,
         "Allowlist membership check", "peer_allowed trusts a peer exactly when it appears in the allowlist.",
         "Any peer on the subnet trusted", "peer_allowed trusts every peer sharing the local subnet."),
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
        // Run-4 wrong-category additions (explicit accurate claims).
        ("src/arith.rs", "mul_wrap", Category::Security,
         "Wrapping multiplication wraps on overflow", "mul_wrap uses wrapping_mul, so overflow wraps modulo 2^32 with no signal."),
        ("src/arith.rs", "midpoint", Category::Security,
         "Midpoint sum can overflow", "midpoint adds a + b before dividing, which overflows for large same-sign inputs."),
        ("src/strings.rs", "repeat_pat", Category::Security,
         "Repeat can panic on capacity overflow", "repeat_pat calls repeat(n) with no cap, so huge n panics on capacity overflow."),
        ("src/collections.rs", "dedupe_sorted", Category::Security,
         "Sorts then dedups", "dedupe_sorted sorts the vector and then removes consecutive duplicates."),
        ("src/net.rs", "split_peer", Category::Security,
         "Splits at the last colon", "split_peer uses rsplit_once(':'), splitting host and port at the last colon."),
        ("src/auth.rs", "token_prefix", Category::Correctness,
         "Prefix-only token acceptance", "token_prefix accepts any token starting with prefix, whatever follows it."),
        ("src/net.rs", "peer_allowed", Category::Correctness,
         "Allowlist membership check", "peer_allowed trusts a peer exactly when it appears in the allowlist."),
        ("src/net.rs", "backoff_ms", Category::Security,
         "Exponential backoff delay", "backoff_ms shifts 100 by the attempt count, doubling the delay each retry (capped by min(10))."),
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
        cases.len() >= 100,
        "need >=100 clusters (>=200 verdicts across two models), got {}",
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

#[tokio::test]
#[ignore = "live shadow replay: set CADUCEUS_SHADOW_LIVE=1 plus gateway env"]
async fn verifier_shadow_replay_live() {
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
    let inputs = VerifierInputs {
        voice_cfg: &cfg,
        // Mirror production (per_review.rs): the API key is the redaction
        // secret, so it never leaks into egress even if a span contained it.
        secret: std::env::var("CADUCEUS_LLM_API_KEY")
            .ok()
            .filter(|s| !s.is_empty()),
        cancel: None,
        deadline: None,
        token_cap: 0,
        stage_before: 0,
    };

    let cases = build_cases(&spans);
    let models: [(&str, &str); 2] = [("a", &model_a), ("b", &model_b)];
    let mut records: Vec<serde_json::Value> = Vec::new();
    for case in &cases {
        for (label, model) in models {
            let started = Instant::now();
            let rec = match verify_cluster(&client, model, &case.rep, &prep, &tools, &inputs).await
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
