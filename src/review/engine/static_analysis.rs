//! Deterministic static lane: high-precision regex rules over
//! the prep bundle's added lines. Pure and infallible — same
//! bundle in, same findings out, sorted by (severity, path,
//! line, id) so the dedupe merge is deterministic.
//!
//! Merge-conflict markers and private-key blocks are Tier A
//! (blocking); credential patterns and token prefixes are
//! Tier B (warning). Security-category rules are allowlisted
//! on test/fixture/mock/example paths: hits there are
//! suppressed from `findings` and recorded as
//! `test_fixture_secret_allowlisted` drops in
//! `suppressed_drops`. Redaction
//! (`redact_all_credential_patterns`) is unaffected — dummy
//! credentials in test files are still redacted in snippets.

use std::collections::HashMap;
use std::sync::OnceLock;

use regex::Regex;

use crate::review::engine::dedupe::severity_rank;
use crate::review::engine::prep::PrepBundle;
use crate::review::{
    category_wire_name, finding_fingerprint, Category, Evidence, Finding, GateStratum, Severity,
};

/// Lane-wide finding cap per run (after deterministic sort).
pub const MAX_STATIC_FINDINGS: usize = 25;
/// Per-rule, per-file hit cap — one noisy file must not starve
/// the lane of other files' findings.
pub const MAX_HITS_PER_RULE_PER_FILE: usize = 5;
/// Added-lines scan window per run.
pub const MAX_ADDED_LINES_SCANNED: usize = 50_000;
/// Per-line regex input window; longer lines are scanned over
/// their first 8 KiB (snippets still come from the real line).
const MAX_SCAN_LINE_BYTES: usize = 8 * 1024;
/// Drop reason recorded when a security-rule hit lands on a
/// test, fixture, mock, or example path and is allowlisted out
/// of `findings`.
pub const DROP_TEST_FIXTURE_SECRET: &str = "test_fixture_secret_allowlisted";
/// Total cap on recorded test-fixture suppressions per run.
/// Excess folds into one aggregate entry so an adversarial
/// fixture file cannot blow the OCI envelope drop budget
/// (`MAX_ENVELOPE_FINDER_DROPS`).
pub const MAX_SUPPRESSED_DROPS: usize = 256;

/// Static-rule tier: A rules are exempt from the verifier
/// gate; B rules are verifier-gated. Test/fixture path
/// allowlisting for security rules is orthogonal to tier —
/// it suppresses hits entirely rather than downgrading.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tier {
    A,
    B,
}

struct RuleDef {
    id: &'static str,
    tier: Tier,
    severity: Severity,
    category: Category,
    confidence: u8,
    pattern: &'static str,
    title: &'static str,
    body: &'static str,
    remediation: &'static str,
    redact_match: bool,
    /// When false, comment lines skip this rule (Tier B noise guard).
    scan_comments: bool,
}

const RULES: &[RuleDef] = &[
    RuleDef {
        id: "core/merge-conflict-marker",
        tier: Tier::A,
        severity: Severity::Blocking,
        category: Category::Correctness,
        confidence: 95,
        pattern: r"^(<{7}( |$)|={7}$|>{7}( |$))",
        title: "Merge conflict marker committed",
        body: "An unresolved merge-conflict marker was added on this line. The file likely contains a conflicted region that was committed without resolution.",
        remediation: "Resolve the conflicted region, remove all markers (`<<<<<<<`, `=======`, `>>>>>>>`), and re-run the merge/tests before committing.",
        redact_match: false,
        scan_comments: true,
    },
    RuleDef {
        id: "core/private-key-block",
        tier: Tier::A,
        severity: Severity::Blocking,
        category: Category::Security,
        confidence: 95,
        pattern: r"-----BEGIN [A-Z ]*PRIVATE KEY(?: BLOCK)?-----",
        title: "Private key material committed",
        body: "A private-key header (PEM or OpenPGP) was added. Key material must never live in the repository — anyone with clone access has the credential.",
        remediation: "Remove the key from the tree, rotate/revoke it (treat it as compromised), and load keys from the environment or a secret manager instead.",
        redact_match: true,
        scan_comments: true,
    },
    RuleDef {
        id: "core/cloud-credential",
        tier: Tier::B,
        severity: Severity::Warning,
        category: Category::Security,
        confidence: 85,
        pattern: r"AKIA[0-9A-Z]{16}",
        title: "Possible cloud access key committed",
        body: "Text matching an AWS access-key-id shape was added. If this is a live credential it must be rotated immediately.",
        remediation: "Confirm whether the key is live; if so rotate it now, remove it from the tree and history, and inject credentials via the environment.",
        redact_match: true,
        scan_comments: true,
    },
    RuleDef {
        id: "core/high-confidence-token",
        tier: Tier::B,
        severity: Severity::Warning,
        category: Category::Security,
        confidence: 90,
        pattern: r"(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{8,}|github_pat_[A-Za-z0-9_]{8,}|glpat-[A-Za-z0-9_-]{8,}|sk_live_[A-Za-z0-9]{8,}|ASIA[0-9A-Z]{16}",
        title: "High-confidence credential token committed",
        body: "Text matching a high-confidence credential prefix was added. If this is a live token it must be rotated immediately.",
        remediation: "Confirm whether the token is live; if so rotate it now, remove it from the tree and history, and inject credentials via the environment.",
        redact_match: true,
        scan_comments: true,
    },
    RuleDef {
        id: "core/credential-assignment",
        tier: Tier::B,
        severity: Severity::Warning,
        category: Category::Security,
        confidence: 85,
        pattern: r#"(?i)\b(password|passwd|secret|api[_-]?key)\s*[:=]\s*['"][^'"]{8,}['"]"#,
        title: "Hard-coded credential value",
        body: "A credential-shaped name was assigned a string literal on this line. Hard-coded secrets leak through clones, forks, and CI logs.",
        remediation: "Move the value to the environment or a secret manager and reference it by name; treat the committed value as compromised.",
        redact_match: true,
        scan_comments: false,
    },
];

/// Tier of a static-lane finding, derived from its
/// `source_finder` rule id at capture/dedupe wrap. The tier
/// is read from the rule's own `RULES` entry, so the Tier-A
/// catalogue cannot drift from the
/// table the scan itself enforces. Any other `static:*` id
/// reads Tier B — fail-safe, so an uncatalogued rule cannot
/// silently win representative over a verified LLM row.
/// Non-static rows are `None`.
pub(crate) fn static_tier_for(source_finder: &str) -> Option<Tier> {
    let id = source_finder.strip_prefix("static:")?;
    Some(
        RULES
            .iter()
            .find(|def| def.id == id)
            .map_or(Tier::B, |def| def.tier),
    )
}

pub(crate) fn is_secret_rule(source_finder: &str) -> bool {
    source_finder
        .strip_prefix("static:")
        .and_then(|id| RULES.iter().find(|def| def.id == id))
        .is_some_and(|def| def.redact_match)
}

struct CompiledRule {
    def: &'static RuleDef,
    regex: Regex,
}

fn compiled_rules() -> &'static [CompiledRule] {
    static RULES_COMPILED: OnceLock<Vec<CompiledRule>> = OnceLock::new();
    RULES_COMPILED.get_or_init(|| {
        RULES
            .iter()
            .map(|def| CompiledRule {
                def,
                regex: Regex::new(def.pattern).expect("static rule pattern must compile"),
            })
            .collect()
    })
}

/// Outcome of one static-lane pass.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StaticReport {
    pub findings: Vec<Finding>,
    /// Security-rule hits suppressed by the test/fixture
    /// allowlist, recorded as captured drops for the capture
    /// record's `finder_drops`. Capped at
    /// [`MAX_SUPPRESSED_DROPS`] with an aggregate excess entry.
    pub suppressed_drops: Vec<super::finder::CapturedDrop>,
    /// Files actually entered by the scan loop: files the
    /// line budget never reached are NOT counted here.
    pub files_scanned: usize,
    /// Changed files never entered because the added-line
    /// budget ran out first.
    pub files_over_budget: usize,
    /// Findings dropped by the per-rule-per-file cap or the lane
    /// cap (counted, never silent).
    pub hits_dropped: usize,
}

/// Token shapes in the extended redaction set:
/// GitHub personal-access tokens,
/// fine-grained PATs, `sk-` keys, bearer credentials, Slack
/// `xox[baprs]-` tokens, bare JWTs, and unquoted env-style
/// credential assignments. Minimum lengths keep ordinary
/// prose ("sk-" prefixes, short words) out of the redactor.
fn token_shape_regexes() -> &'static [Regex] {
    static TOKEN_SHAPES: OnceLock<Vec<Regex>> = OnceLock::new();
    TOKEN_SHAPES.get_or_init(|| {
        [
            r"(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{8,}",
            r"github_pat_[A-Za-z0-9_]{8,}",
            r"glpat-[A-Za-z0-9_-]{8,}",
            r"sk-[A-Za-z0-9_-]{8,}",
            r"sk_live_[A-Za-z0-9]{8,}",
            r"rk_live_[A-Za-z0-9]{8,}",
            r"whsec_[A-Za-z0-9]{8,}",
            r"AIza[0-9A-Za-z_-]{8,}",
            r"npm_[A-Za-z0-9]{8,}",
            r"pypi-[A-Za-z0-9_-]{8,}",
            r"hf_[A-Za-z0-9]{8,}",
            r"ASIA[0-9A-Z]{16}",
            r"AGE-SECRET-KEY-1[A-Z0-9]+",
            r"(?i)\bBearer\s+\S{8,}",
            r"(?i)\bAuthorization\s*:\s*Basic\s+\S{8,}",
            r"xox[baprs]-[A-Za-z0-9-]{10,}",
            r"xoxe\.[A-Za-z0-9-]{10,}",
            r"xapp-[A-Za-z0-9-]{10,}",
            r"eyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+",
            r"(?i)\w*password\w*\s*[:=]\s*\S{8,}",
            r"(?i)\w*passwd\w*\s*[:=]\s*\S{8,}",
            r"(?i)\w*secret\w*\s*[:=]\s*\S{8,}",
            r"(?i)\w*apikey\w*\s*[:=]\s*\S{8,}",
            r"(?i)\w*api[_-]key\w*\s*[:=]\s*\S{8,}",
            r#"(?i)"(?:password|passwd|secret|api[_-]?key|token|aws_secret_access_key)"\s*:\s*"[^"]{8,}""#,
        ]
        .iter()
        .map(|pattern| Regex::new(pattern).expect("token shape pattern must compile"))
        .collect()
    })
}

fn replace_regex_matches(text: &str, regex: &Regex) -> String {
    if !regex.is_match(text) {
        return text.to_string();
    }
    let mut next = String::with_capacity(text.len());
    let mut last = 0usize;
    for m in regex.find_iter(text) {
        next.push_str(&text[last..m.start()]);
        next.push_str("\u{00ab}redacted\u{00bb}");
        // Preserve source line structure: a match spanning
        // lines (e.g. `\s+` inside a bearer shape) must not
        // renumber the lines that follow it — read_file
        // citations are line numbers into the source file.
        for _ in 0..text[m.start()..m.end()].matches('\n').count() {
            next.push('\n');
        }
        last = m.end();
    }
    next.push_str(&text[last..]);
    next
}

/// Redact private-key body lines: everything between a
/// `-----BEGIN ... PRIVATE KEY-----` marker (PEM, or the
/// OpenPGP `... PRIVATE KEY BLOCK-----` variant) and its
/// END marker is key material (the header line itself is left for the
/// credential-pattern pass below). Same-line remainders are
/// key material too: after a BEGIN marker, and before/after
/// an END marker, any non-blank remainder is replaced with
/// `«redacted»` (crit.1). An unterminated block redacts to
/// end-of-text — fail-closed for snippet windows.
///
/// Crit.3 record (escaped `\n`): snippet/serving windows are
/// built from real lines, so an escaped PEM is a single real
/// line whose BEGIN-present remainder crit.1 truncates whole
/// (body, END marker, trailing all replaced). Residual
/// uncovered: body material with no BEGIN marker in-window
/// (accepted by record) and
/// non-literal encodings (`\u000a`, double-escaped `\\n`).
/// Escaped normalisation is rejected: it would mutate bytes
/// the token-shape/quote passes and goldens consume.
fn redact_pem_bodies(text: &str) -> String {
    crate::infra::error::redact_pem_bodies_with_marker(text, "\u{00ab}redacted\u{00bb}")
}

/// Redact matches of EVERY credential pattern in `text`,
/// regardless of which rule fired: a line carrying
/// two different-shaped credentials must publish neither, and
/// finder-minted snippets get the same treatment at mint time.
/// The set is the pinned extended set:
/// the credential-assignment/cloud-key/PEM-header patterns plus
/// PEM body lines and the token shapes above. This is THE
/// redactor for finder/static snippet minting, model-text
/// conversion, prep egress, tool serving, and sticky display.
pub fn redact_all_credential_patterns(text: &str) -> String {
    let mut out = redact_pem_bodies(text);
    for rule in compiled_rules().iter().filter(|r| r.def.redact_match) {
        out = replace_regex_matches(&out, &rule.regex);
    }
    for shape in token_shape_regexes() {
        out = replace_regex_matches(&out, shape);
    }
    redact_url_userinfo(&out)
}

fn redact_url_userinfo(text: &str) -> String {
    static URL_USERINFO: OnceLock<Regex> = OnceLock::new();
    let regex = URL_USERINFO.get_or_init(|| {
        Regex::new(r"([A-Za-z][A-Za-z0-9+.-]*://)([^/\s:@]+):([^/\s@]+)@")
            .expect("URL userinfo pattern must compile")
    });
    if !regex.is_match(text) {
        return text.to_string();
    }
    let mut next = String::with_capacity(text.len());
    let mut last = 0usize;
    for caps in regex.captures_iter(text) {
        let whole = caps.get(0).expect("url userinfo match");
        next.push_str(&text[last..whole.start()]);
        next.push_str(&caps[1]);
        next.push_str(&caps[2]);
        next.push_str(":\u{00ab}redacted\u{00bb}@");
        last = whole.end();
    }
    next.push_str(&text[last..]);
    next
}

fn is_comment_line(text: &str) -> bool {
    let trimmed = text.trim_start();
    trimmed.starts_with("//")
        || trimmed.starts_with('#')
        || trimmed.starts_with("/*")
        || trimmed.starts_with('*')
}

pub(crate) fn is_test_path(path: &str) -> bool {
    let lower = path.to_lowercase();
    if lower
        .split('/')
        .any(|component| matches!(component, "tests" | "test" | "__tests__"))
    {
        return true;
    }
    let base = lower.rsplit('/').next().unwrap_or(&lower);
    base.starts_with("test_")
        || base.contains("_test.")
        || base.contains("_test_")
        || base.ends_with("test.php")
}

/// Test/fixture/example allowlist for security-rule suppression.
/// Broader than [`is_test_path`]: also matches fixture, mock,
/// stub, fake, spec, and example directory components, plus
/// spec/test/fixture/mock/stub/example basename patterns.
/// `factories`/`seeders` match only as `database/factories`
/// or `database/seeders` (Laravel/ORM convention) so production
/// paths like `src/factories/user.rs` still fire at full severity.
/// `is_test_path` itself is unchanged so `prime_path_class` and
/// `is_guarded_marker_path` keep their exact existing semantics.
pub fn is_test_or_fixture_path(path: &str) -> bool {
    if is_test_path(path) {
        return true;
    }
    let lower = path.to_lowercase();
    let components: Vec<&str> = lower.split('/').collect();
    // Directory components only — the basename is matched separately
    // below. A bare `foo.spec` basename (e.g. an RPM packaging spec)
    // is not a test file.
    let dirs = &components[..components.len().saturating_sub(1)];
    if dirs.iter().any(|component| {
        matches!(
            *component,
            "fixtures"
                | "__fixtures__"
                | "fixture"
                | "testdata"
                | "test_data"
                | "mocks"
                | "__mocks__"
                | "mock"
                | "stubs"
                | "fakes"
                | "spec"
                | "specs"
                | "example"
                | "examples"
        )
    }) {
        return true;
    }
    // Laravel/ORM convention: database/factories and database/seeders
    // are fixture directories; bare factories/ or seeders/ elsewhere
    // (e.g. src/factories/) are production code.
    if dirs
        .windows(2)
        .any(|pair| matches!(pair, ["database", "factories"] | ["database", "seeders"]))
    {
        return true;
    }
    let base = lower.rsplit('/').next().unwrap_or(&lower);
    base.contains(".spec.")
        || base.contains(".test.")
        || base.contains(".fixture.")
        || base.contains(".mock.")
        || base.contains(".stub.")
        || base.contains(".example.")
        || base.ends_with(".example")
        || base.starts_with("fixture_")
        || base.contains("_fixture.")
        || base
            .rsplit_once('.')
            .is_some_and(|(stem, _)| stem.ends_with("_spec"))
}

/// Path-class guard for merge-conflict markers:
/// markers in docs/test/snapshot paths are usually quoted
/// examples, so the marker rule downgrades them to Warning
/// instead of Blocking. Guarded ⟺ test path or a docs
/// path (component `docs`/`doc`/`documentation` or a docs
/// basename suffix) or a snapshot path (component containing
/// `snapshot` or `.snap` basename). Mirrors
/// [`is_test_path`]'s lowercasing/component style.
fn is_guarded_marker_path(path: &str) -> bool {
    if is_test_path(path) {
        return true;
    }
    let lower = path.to_lowercase();
    if lower.split('/').any(|component| {
        matches!(component, "docs" | "doc" | "documentation") || component.contains("snapshot")
    }) {
        return true;
    }
    let base = lower.rsplit('/').next().unwrap_or(&lower);
    base.ends_with(".md")
        || base.ends_with(".markdown")
        || base.ends_with(".rst")
        || base.ends_with(".adoc")
        || base.ends_with(".txt")
        || base.ends_with(".snap")
}

/// Run the static lane over the prep bundle. Infallible by
/// construction: no I/O, no fallible parsing beyond the
/// pre-compiled constant patterns.
pub fn run_static(bundle: &PrepBundle) -> StaticReport {
    let rules = compiled_rules();
    let mut findings: Vec<Finding> = Vec::new();
    let mut suppressed_drops: Vec<super::finder::CapturedDrop> = Vec::new();
    let mut suppressed_per_rule_file: HashMap<(usize, &str), usize> = HashMap::new();
    let mut suppressed_excess: u64 = 0;
    let mut hits_dropped = 0usize;
    let mut per_rule_file: HashMap<(usize, &str), usize> = HashMap::new();
    let mut lines_scanned = 0usize;
    let mut files_entered = 0usize;

    let files_with_lines = bundle
        .changed_files
        .iter()
        .filter(|f| !f.added_lines.is_empty())
        .count();
    'files: for file in &bundle.changed_files {
        if lines_scanned >= MAX_ADDED_LINES_SCANNED {
            break;
        }
        if !file.added_lines.is_empty() {
            files_entered += 1;
        }
        for added in &file.added_lines {
            if lines_scanned >= MAX_ADDED_LINES_SCANNED {
                break;
            }
            lines_scanned += 1;
            // Per-line scan window at the largest char boundary
            // at or below the byte cap.
            let mut scan_end = added.text.len().min(MAX_SCAN_LINE_BYTES);
            while scan_end > 0 && !added.text.is_char_boundary(scan_end) {
                scan_end -= 1;
            }
            let scan_text = &added.text[..scan_end];
            for (rule_idx, rule) in rules.iter().enumerate() {
                // Comment-line guard: generic Tier B assignment
                // stays noise-controlled; high-precision prefixes
                // and Tier A rules still fire on comment lines.
                if !rule.def.scan_comments && is_comment_line(&added.text) {
                    continue;
                }
                let Some(_found) = rule.regex.find(scan_text) else {
                    continue;
                };
                // Test/fixture allowlist: security-rule hits on
                // test, fixture, mock, or example paths are
                // suppressed from findings and recorded as
                // captured drops. The check precedes the
                // per-rule-file budget so noisy fixtures never
                // starve production secret hits. All Tier B
                // rules are Category::Security, so the former
                // Tier-B test-path downgrade is unreachable and
                // has been removed.
                if rule.def.category == Category::Security && is_test_or_fixture_path(&file.path) {
                    let skey = (rule_idx, file.path.as_str());
                    let scount = suppressed_per_rule_file.entry(skey).or_insert(0);
                    if *scount >= MAX_HITS_PER_RULE_PER_FILE
                        || suppressed_drops.len() >= MAX_SUPPRESSED_DROPS
                    {
                        suppressed_excess = suppressed_excess.saturating_add(1);
                        continue;
                    }
                    *scount += 1;
                    suppressed_drops.push(super::finder::CapturedDrop {
                        reason: DROP_TEST_FIXTURE_SECRET,
                        label: super::finder::drop_label(rule.def.title),
                        count: 1,
                        source_finder: Some(format!("static:{}", rule.def.id)),
                        severity: Some(rule.def.severity),
                        category: Some(category_wire_name(rule.def.category).to_string()),
                        confidence: Some(rule.def.confidence),
                        path: Some(file.path.clone()),
                        line: Some(added.line),
                    });
                    continue;
                }
                let key = (rule_idx, file.path.as_str());
                let count = per_rule_file.entry(key).or_insert(0);
                if *count >= MAX_HITS_PER_RULE_PER_FILE {
                    hits_dropped += 1;
                    continue;
                }
                *count += 1;

                let mut severity = rule.def.severity;
                // Path-class guard: merge-conflict
                // markers in guarded paths downgrade to
                // Warning; the PEM rule is never guarded. The
                // rank gate keeps the guard monotone — it only
                // ever lowers severity, never raises a lower
                // base severity to Warning.
                if rule.def.id == "core/merge-conflict-marker"
                    && is_guarded_marker_path(&file.path)
                    && severity_rank(severity) < severity_rank(Severity::Warning)
                {
                    severity = Severity::Warning;
                }
                let proposed_severity = if severity != rule.def.severity {
                    Some(rule.def.severity)
                } else {
                    None
                };

                // Snippet comes from the scan window, redacted
                // across ALL credential patterns —
                // a non-credential rule firing on a credential
                // line must not republish the other credential,
                // and dedupe unions snippets across rules.
                let snippet: String = super::synth::truncate_bytes(
                    &redact_all_credential_patterns(scan_text),
                    crate::review::MAX_EVIDENCE_SNIPPET_BYTES,
                );

                let id = finding_fingerprint(
                    rule.def.category,
                    Some(&file.path),
                    Some(added.line),
                    None,
                    &snippet,
                );
                findings.push(Finding {
                    id,
                    severity,
                    category: rule.def.category,
                    confidence: rule.def.confidence,
                    title: rule.def.title.to_string(),
                    body: rule.def.body.to_string(),
                    path: Some(file.path.clone()),
                    line: Some(added.line),
                    line_end: Some(added.line),
                    symbol: None,
                    evidence: vec![Evidence {
                        path: file.path.clone(),
                        line_start: added.line,
                        line_end: added.line,
                        snippet,
                    }],
                    repro: None,
                    remediation: Some(rule.def.remediation.to_string()),
                    source_finder: format!("static:{}", rule.def.id),
                    verifier: None,
                    legacy: false,
                    finder_confidence: Some(rule.def.confidence),
                    proposed_severity,
                    gate: Some(GateStratum::StaticExempt),
                });
            }
            if lines_scanned >= MAX_ADDED_LINES_SCANNED {
                break 'files;
            }
        }
    }
    let files_scanned = files_entered;
    let files_over_budget = files_with_lines - files_entered;

    findings.sort_by(|a, b| {
        severity_rank(a.severity)
            .cmp(&severity_rank(b.severity))
            .then_with(|| a.path.cmp(&b.path))
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.id.cmp(&b.id))
    });
    if findings.len() > MAX_STATIC_FINDINGS {
        hits_dropped += findings.len() - MAX_STATIC_FINDINGS;
        findings.truncate(MAX_STATIC_FINDINGS);
    }

    if suppressed_excess > 0 {
        suppressed_drops.push(super::finder::CapturedDrop::minimal(
            DROP_TEST_FIXTURE_SECRET,
            format!("(+{suppressed_excess} more test-fixture secret suppressions)"),
            suppressed_excess,
        ));
    }

    StaticReport {
        findings,
        suppressed_drops,
        files_scanned,
        files_over_budget,
        hits_dropped,
    }
}
