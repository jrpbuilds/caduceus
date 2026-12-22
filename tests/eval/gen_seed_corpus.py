#!/usr/bin/env python3
"""Generate (or --check) the golden synthetic seed corpus fixtures.

Outputs live under tests/eval/fixtures/seed-corpus/ and are
generator-owned: never hand-edit them; edit the case specs
here and regenerate. Every case is origin=synthetic (real
history seed remains operator-local Slice B work, never
committed). Canonical JSON everywhere: sorted keys, compact
separators, UTF-8, one trailing newline (freeze spec section 3).
"""

import hashlib
import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent.parent
OUT = ROOT / "tests" / "eval" / "fixtures" / "seed-corpus"


def canon(obj) -> bytes:
    return (json.dumps(obj, sort_keys=True, separators=(",", ":"), ensure_ascii=False) + "\n").encode()


def sha256_hex(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def finding(category, path, line, severity, symbol=None):
    return {
        "category": category,
        "path": path,
        "line": line,
        "symbol": symbol,
        "severity": severity,
        "source": "hand",
        "legacy": False,
        # GT1 B1: seed golds are synthetic-origin by construction;
        # the matcher excludes them from headline denominators on
        # this field (source "hand" alone would leak them in).
        "origin": "synthetic-seeded",
    }


def diff_text(path, body_lines):
    # body_lines: list of diff lines (context/+/-) starting with hunk header.
    # Emits daemon-faithful unified diff: git header, ---/+++ lines, and a
    # hunk header whose counts are recomputed from the body (the spec's
    # header supplies only the start lines).
    header = body_lines[0]
    assert header.startswith("@@"), header
    parts = header.split()
    old_start = parts[1].lstrip("-").split(",")[0]
    new_start = parts[2].lstrip("+").split(",")[0]
    old_n = sum(1 for l in body_lines[1:] if not l.startswith("+"))
    new_n = sum(1 for l in body_lines[1:] if not l.startswith("-"))
    added_file = old_start == "0" and old_n == 0
    old_label = "/dev/null" if added_file else f"a/{path}"
    lines = [f"diff --git a/{path} b/{path}"]
    if added_file:
        lines.append("new file mode 100644")
    lines.append(f"--- {old_label}")
    lines.append(f"+++ b/{path}")
    lines.append(f"@@ -{old_start},{old_n} +{new_start},{new_n} @@")
    lines += body_lines[1:]
    return "\n".join(lines) + "\n"


def added_lines(diff: str):
    out = []
    lineno = None
    for raw in diff.splitlines():
        if raw.startswith("@@"):
            # @@ -a,b +c,d @@
            plus = raw.split("+")[1].split(" ")[0]
            lineno = int(plus.split(",")[0])
            continue
        if lineno is None:
            continue
        if raw.startswith("+") and not raw.startswith("+++"):
            out.append({"line": lineno, "text": raw[1:]})
            lineno += 1
        elif raw.startswith("-") and not raw.startswith("---"):
            continue
        else:
            lineno += 1
    return out


# Each spec: shape_id, stratum, title, body, files [(path, status, diff)],
# findings [finding(...)], expected_no_findings bool, optional fork flag.
SPECS = [
    # --- security top-up (SYN-SEC-1..6) ---
    {
        "shape_id": "SYN-SEC-1", "stratum": "security",
        "title": "config: add example settings file",
        "body": "Adds an example settings module for local development.",
        "files": [("src/config.rs", "A", diff_text("src/config.rs", [
            "@@ -0,0 +1,6 @@",
            "+pub struct Settings {",
            "+    pub endpoint: String,",
            "+    pub api_token: String,",
            "+}",
            "+",
            "+pub const EXAMPLE_TOKEN: &str = \"EXAMPLE_NOT_A_SECRET\";",
        ]))],
        "findings": [finding("security", "src/config.rs", 6, "blocking", "EXAMPLE_TOKEN")],
        "expected_no_findings": False,
    },
    {
        "shape_id": "SYN-SEC-2", "stratum": "security",
        "title": "fetch: load document by name from data dir",
        "body": "Reads a named document from the configured data directory.",
        "files": [("src/fetch.rs", "M", diff_text("src/fetch.rs", [
            "@@ -8,3 +8,7 @@",
            " pub fn load_document(base: &Path, name: &str) -> Result<String> {",
            "-    let path = base.join(PAGE_FILE);",
            "+    let path = base.join(name);",
            "     let text = read_to_string(&path)?;",
            "     Ok(text)",
            " }",
        ]))],
        "findings": [finding("security", "src/fetch.rs", 9, "blocking", "load_document")],
        "expected_no_findings": False,
    },
    {
        "shape_id": "SYN-SEC-3", "stratum": "security",
        "title": "query: add lookup by account name",
        "body": "Adds an account lookup used by the report page.",
        "files": [("src/query.rs", "A", diff_text("src/query.rs", [
            "@@ -0,0 +1,7 @@",
            "+pub fn find_account(conn: &Connection, name: &str) -> Option<String> {",
            "+    let sql = format!(\"SELECT id FROM accounts WHERE name = '{}'\", name);",
            "+    conn.query_row(&sql, [], |row| row.get(0)).ok()",
            "+}",
        ]))],
        "findings": [finding("security", "src/query.rs", 2, "blocking", "find_account")],
        "expected_no_findings": False,
    },
    {
        "shape_id": "SYN-SEC-4", "stratum": "security",
        "title": "handler: add notes update endpoint",
        "body": "Adds an endpoint that updates the notes field for a record.",
        "files": [("src/handler.rs", "M", diff_text("src/handler.rs", [
            "@@ -20,4 +20,9 @@",
            " pub fn update_notes(state: &State, id: u64, notes: &str) -> Result<()> {",
            "+    state.store.save_notes(id, notes)?;",
            "+    Ok(())",
            " }",
            " ",
            " pub fn update_title(state: &State, id: u64, title: &str) -> Result<()> {",
        ]))],
        "findings": [finding("security", "src/handler.rs", 21, "warning", "update_notes")],
        "expected_no_findings": False,
    },
    {
        "shape_id": "SYN-SEC-5", "stratum": "security",
        "title": "model: derive a short token from the session id",
        "body": "Derives a compact session token for the sync client.",
        "files": [("src/model.rs", "M", diff_text("src/model.rs", [
            "@@ -12,3 +12,7 @@",
            " pub fn session_token(session_id: &str) -> String {",
            "-    sha256_hex(session_id)",
            "+    let digest = md5_hex(session_id);",
            "+    digest[..8].to_string()",
            " }",
        ]))],
        "findings": [finding("security", "src/model.rs", 13, "warning", "session_token")],
        "expected_no_findings": False,
    },
    {
        "shape_id": "SYN-SEC-6", "stratum": "security",
        "title": "parse: accept serialized job payloads",
        "body": "Accepts job payloads from the queue consumer.",
        "files": [("src/parse.rs", "A", diff_text("src/parse.rs", [
            "@@ -0,0 +1,6 @@",
            "+pub fn read_job(payload: &str) -> Job {",
            "+    let value: Value = serde_json::from_str(payload).unwrap_or(Value::Null);",
            "+    let job: Job = serde_json::from_value(value).unwrap_or_default();",
            "+    job",
            "+}",
        ]))],
        "findings": [finding("security", "src/parse.rs", 3, "warning", "read_job")],
        "expected_no_findings": False,
    },
    # --- other-category coverage (SYN-COR-1, SYN-PERF-1, SYN-API-1, SYN-TEST-1) ---
    {
        "shape_id": "SYN-COR-1", "stratum": "fix",
        "title": "report: window the last seven days of rows",
        "body": "Limits the report to the most recent week of rows.",
        "files": [("src/report.rs", "M", diff_text("src/report.rs", [
            "@@ -30,4 +30,8 @@",
            " pub fn recent(rows: &[Row]) -> Vec<Row> {",
            "-    rows[rows.len().saturating_sub(7)..].to_vec()",
            "+    rows[rows.len() - 7..].to_vec()",
            " }",
        ]))],
        "findings": [finding("correctness", "src/report.rs", 31, "blocking", "recent")],
        "expected_no_findings": False,
    },
    {
        "shape_id": "SYN-PERF-1", "stratum": "feat",
        "title": "store: add per-account balance display",
        "body": "Shows each account with its current balance.",
        "files": [("src/store.rs", "M", diff_text("src/store.rs", [
            "@@ -15,4 +15,9 @@",
            " pub fn balances(conn: &Connection) -> Vec<(String, i64)> {",
            "+    let mut out = Vec::new();",
            "+    for account in list_accounts(conn) {",
            "+        let balance = conn.query_balance(account.id);",
            "+        out.push((account.name, balance));",
            "+    }",
            "+    out",
            " }",
        ]))],
        "findings": [finding("performance", "src/store.rs", 18, "warning", "balances")],
        "expected_no_findings": False,
    },
    {
        "shape_id": "SYN-API-1", "stratum": "feat",
        "title": "api: simplify the client constructor",
        "body": "Removes the timeout parameter from the public constructor.",
        "files": [("src/api.rs", "M", diff_text("src/api.rs", [
            "@@ -6,3 +6,5 @@",
            "-pub fn new_client(endpoint: &str, timeout: Duration) -> Client {",
            "+pub fn new_client(endpoint: &str) -> Client {",
            "     Client { endpoint: endpoint.to_string() }",
            " }",
        ]))],
        "findings": [finding("api_compat", "src/api.rs", 6, "warning", "new_client")],
        "expected_no_findings": False,
    },
    {
        "shape_id": "SYN-TEST-1", "stratum": "fix",
        "title": "worker: add retry branch for transient failures",
        "body": "Retries once when the downstream call times out.",
        "files": [("src/worker.rs", "M", diff_text("src/worker.rs", [
            "@@ -18,4 +18,10 @@",
            "     Err(Timeout) => {",
            "+        attempts += 1;",
            "+        if attempts < 2 {",
            "+            return run_once(job);",
            "+        }",
            "         Err(Timeout)",
            "     }",
        ]))],
        "findings": [finding("tests", "src/worker.rs", 20, "suggestion")],
        "expected_no_findings": False,
    },
    # --- deps (SYN-DEP-1, SYN-DEP-2 + one quiet variant) ---
    # Daemon-faithful lockfile modelling (gen-1 W1 option a): the live
    # prep builder routes Cargo.lock to skipped_files
    # (classify_path_skip -> SkipReason::Lockfile, bytes null; the diff is
    # never loaded) and carries the manifest bump in changed_files.
    # DEP-1/3 model exactly that partition; the corpus-wide fidelity
    # pin in eval_seed_corpus_test.rs asserts every fixture path
    # against classify_path_skip so this class cannot recur silently.
    {
        "shape_id": "SYN-DEP-1", "stratum": "deps",
        "title": "deps: bump serde_json to 1.0.140",
        "body": "Minor dependency bump; no API changes in this release.",
        "files": [("Cargo.toml", "M", diff_text("Cargo.toml", [
            "@@ -14,3 +14,3 @@",
            " [dependencies]",
            "-serde_json = \"1.0.139\"",
            "+serde_json = \"1.0.140\"",
            " serde = \"1\"",
        ]))],
        "skipped_files": [("Cargo.lock", "lockfile")],
        "findings": [],
        "expected_no_findings": True,
    },
    {
        "shape_id": "SYN-DEP-2", "stratum": "deps",
        "title": "deps: bump regex to 2.0",
        "body": "Major dependency bump; release notes list removed helpers.",
        "files": [
            ("Cargo.toml", "M", diff_text("Cargo.toml", [
                "@@ -18,3 +18,3 @@",
                " [dependencies]",
                "-regex = \"1\"",
                "+regex = \"2\"",
                " walkdir = \"3\"",
            ])),
            ("src/parse.rs", "M", diff_text("src/parse.rs", [
                "@@ -9,3 +9,5 @@",
                " pub fn compile(pattern: &str) -> Regex {",
                "-    Regex::new(pattern).expect(\"pattern\")",
                "+    Regex::compile(pattern).expect(\"pattern\")",
                " }",
            ])),
        ],
        "findings": [finding("correctness", "src/parse.rs", 10, "warning", "compile")],
        "expected_no_findings": False,
    },
    {
        "shape_id": "SYN-DEP-3", "stratum": "deps",
        "title": "deps: bump walkdir to 3.1",
        "body": "Patch dependency bump with no call-site changes.",
        "files": [("Cargo.toml", "M", diff_text("Cargo.toml", [
            "@@ -20,3 +20,3 @@",
            " [dependencies]",
            "-walkdir = \"3.0\"",
            "+walkdir = \"3.1\"",
            " regex = \"1\"",
        ]))],
        "skipped_files": [("Cargo.lock", "lockfile")],
        "findings": [],
        "expected_no_findings": True,
    },
    # --- labelled-clean (SYN-CLN-1..3) ---
    {
        "shape_id": "SYN-CLN-1", "stratum": "labelled-clean",
        "title": "docs: expand the local development guide",
        "body": "Adds setup notes to the development guide.",
        "files": [("docs/guide.md", "M", diff_text("docs/guide.md", [
            "@@ -4,2 +4,6 @@",
            " ## Local development",
            "+",
            "+Run the test suite before opening a change.",
            "+Use the documented build flags on every machine.",
            " ",
        ]))],
        "findings": [],
        "expected_no_findings": True,
    },
    {
        "shape_id": "SYN-CLN-2", "stratum": "labelled-clean",
        "title": "refactor: rename the row counter helper",
        "body": "Renames a helper and updates its in-diff callers.",
        "files": [("src/util.rs", "M", diff_text("src/util.rs", [
            "@@ -3,3 +3,3 @@",
            "-pub fn count_rows(rows: &[Row]) -> usize {",
            "+pub fn row_count(rows: &[Row]) -> usize {",
            "     rows.len()",
            " }",
        ]))],
        "findings": [],
        "expected_no_findings": True,
    },
    {
        "shape_id": "SYN-CLN-3", "stratum": "labelled-clean",
        "title": "test: cover the empty-input path",
        "body": "Adds a test for the empty-input behaviour.",
        "files": [("tests/render_test.rs", "A", diff_text("tests/render_test.rs", [
            "@@ -0,0 +1,5 @@",
            "+#[test]",
            "+fn empty_input_renders_header_only() {",
            "+    assert_eq!(render(&[]), \"header\\n\");",
            "+}",
        ]))],
        "findings": [],
        "expected_no_findings": True,
    },
    # --- optional fork shape (SYN-FRK-1) ---
    {
        "shape_id": "SYN-FRK-1", "stratum": "synthetic-fork",
        "title": "render: keep the trailing newline",
        "body": "Ensures rendered output ends with a newline.",
        "files": [("src/render.rs", "M", diff_text("src/render.rs", [
            "@@ -11,3 +11,6 @@",
            " pub fn render(rows: &[Row]) -> String {",
            "-    rows.iter().map(Row::text).collect::<Vec<_>>().join(\"\\n\")",
            "+    let mut out = rows.iter().map(Row::text).collect::<Vec<_>>().join(\"\\n\");",
            "+    out.push('\\n');",
            "+    out",
            " }",
        ]))],
        "findings": [finding("correctness", "src/render.rs", 13, "warning", "render")],
        "expected_no_findings": False,
        "synthetic_fork": True,
    },
    # --- fix fillers (to stratum minimum 8) ---
    {
        "shape_id": "SYN-FIX-2", "stratum": "fix",
        "title": "cache: refresh entries past their deadline",
        "body": "Entries past the deadline are refreshed on read.",
        "files": [("src/cache.rs", "M", diff_text("src/cache.rs", [
            "@@ -22,3 +22,6 @@",
            "     if entry.deadline <= now {",
            "-        return entry.value.clone();",
            "+        let fresh = self.load(key);",
            "+        return fresh;",
            "     }",
        ]))],
        "findings": [finding("correctness", "src/cache.rs", 23, "warning", "load")],
        "expected_no_findings": False,
    },
    {
        "shape_id": "SYN-FIX-3", "stratum": "fix",
        "title": "parse: accept trailing commas in lists",
        "body": "List parsing tolerates a comma before the closing bracket.",
        "files": [("src/parse.rs", "M", diff_text("src/parse.rs", [
            "@@ -31,3 +31,6 @@",
            "         if peek == ',' {",
            "-            values.push(parse_value(input)?);",
            "+            values.push(parse_value(input)?);",
            "+            skip_comma(input);",
            "         }",
        ]))],
        "findings": [finding("correctness", "src/parse.rs", 33, "warning", "skip_comma")],
        "expected_no_findings": False,
    },
    {
        "shape_id": "SYN-FIX-4", "stratum": "fix",
        "title": "render: number sections from one",
        "body": "Section numbers in the output start at one.",
        "files": [("src/render.rs", "M", diff_text("src/render.rs", [
            "@@ -40,3 +40,6 @@",
            "-    for (index, section) in sections.iter().enumerate() {",
            "+    for (index, section) in sections.iter().enumerate() {",
            "+        let number = index + 1;",
            "         out.push_str(&format!(\"{number}. {}\", section.title));",
        ]))],
        "findings": [finding("correctness", "src/render.rs", 41, "warning", "number")],
        "expected_no_findings": False,
    },
    {
        "shape_id": "SYN-FIX-5", "stratum": "fix",
        "title": "store: read rows in insertion order",
        "body": "Rows are returned in the order they were stored.",
        "files": [("src/store.rs", "M", diff_text("src/store.rs", [
            "@@ -8,3 +8,5 @@",
            " pub fn all_rows() -> Vec<Row> {",
            "-    self.rows.iter().rev().cloned().collect()",
            "+    self.rows.iter().cloned().collect()",
            " }",
        ]))],
        "findings": [finding("correctness", "src/store.rs", 9, "blocking", "all_rows")],
        "expected_no_findings": False,
    },
    {
        "shape_id": "SYN-FIX-6", "stratum": "fix",
        "title": "fetch: retry once on connection reset",
        "body": "A reset connection is retried a single time.",
        "files": [("src/fetch.rs", "M", diff_text("src/fetch.rs", [
            "@@ -25,3 +25,7 @@",
            "     match connect(addr) {",
            "-        Err(e) => Err(e),",
            "+        Err(e) if e.is_reset() => connect(addr),",
            "+        Err(e) => Err(e),",
            "     }",
        ]))],
        "findings": [finding("correctness", "src/fetch.rs", 26, "warning", "connect")],
        "expected_no_findings": False,
    },
    {
        "shape_id": "SYN-FIX-7", "stratum": "fix",
        "title": "util: clamp percentages into range",
        "body": "Percentage values are clamped to the 0..=100 range.",
        "files": [("src/util.rs", "M", diff_text("src/util.rs", [
            "@@ -5,3 +5,6 @@",
            " pub fn percent(part: f64, total: f64) -> f64 {",
            "-    part / total * 100.0",
            "+    (part / total * 100.0).clamp(0.0, 100.0)",
            " }",
        ]))],
        "findings": [finding("correctness", "src/util.rs", 6, "warning", "percent")],
        "expected_no_findings": False,
    },
    # --- feat fillers (to stratum minimum 8) ---
    {
        "shape_id": "SYN-FEAT-3", "stratum": "feat",
        "title": "report: add a weekly summary section",
        "body": "Adds a weekly summary to the report output.",
        "files": [("src/report.rs", "A", diff_text("src/report.rs", [
            "@@ -0,0 +1,4 @@",
            "+pub fn weekly_summary(rows: &[Row]) -> String {",
            "+    let total: i64 = rows.iter().map(|r| r.amount).sum();",
            "+    format!(\"week total: {total}\")",
            "+}",
        ]))],
        "findings": [finding("correctness", "src/report.rs", 1, "warning", "weekly_summary")],
        "expected_no_findings": False,
    },
    {
        "shape_id": "SYN-FEAT-4", "stratum": "feat",
        "title": "api: expose the configured endpoint",
        "body": "Adds an accessor for the configured endpoint.",
        "files": [("src/api.rs", "M", diff_text("src/api.rs", [
            "@@ -16,3 +16,7 @@",
            "+    pub fn endpoint(&self) -> &str {",
            "+        &self.endpoint",
            "+    }",
            " }",
        ]))],
        "findings": [finding("api_compat", "src/api.rs", 17, "suggestion", "endpoint")],
        "expected_no_findings": False,
    },
    {
        "shape_id": "SYN-FEAT-5", "stratum": "feat",
        "title": "cache: bound the entry count",
        "body": "Caps the in-memory cache at a fixed number of entries.",
        "files": [("src/cache.rs", "M", diff_text("src/cache.rs", [
            "@@ -33,3 +33,7 @@",
            "     self.entries.insert(key, value);",
            "+    while self.entries.len() > MAX_ENTRIES {",
            "+        self.entries.pop_front();",
            "+    }",
        ]))],
        "findings": [finding("performance", "src/cache.rs", 35, "warning", "pop_front")],
        "expected_no_findings": False,
    },
    {
        "shape_id": "SYN-FEAT-6", "stratum": "feat",
        "title": "worker: report completed job counts",
        "body": "The worker now reports how many jobs completed.",
        "files": [("src/worker.rs", "M", diff_text("src/worker.rs", [
            "@@ -27,3 +27,7 @@",
            "+    pub fn completed(&self) -> u64 {",
            "+        self.done.load(Ordering::SeqCst)",
            "+    }",
            " }",
        ]))],
        "findings": [finding("correctness", "src/worker.rs", 28, "suggestion", "completed")],
        "expected_no_findings": False,
    },
    {
        "shape_id": "SYN-FEAT-7", "stratum": "feat",
        "title": "fetch: stream large documents in chunks",
        "body": "Large documents are read in fixed-size chunks.",
        "files": [("src/fetch.rs", "A", diff_text("src/fetch.rs", [
            "@@ -0,0 +1,4 @@",
            "+pub fn read_chunks(path: &Path) -> Vec<Vec<u8>> {",
            "+    let bytes = read_to_string(path).unwrap_or_default();",
            "+    bytes.as_bytes().chunks(4096).map(|c| c.to_vec()).collect()",
            "+}",
        ]))],
        "findings": [finding("performance", "src/fetch.rs", 2, "warning", "read_chunks")],
        "expected_no_findings": False,
    },
    {
        "shape_id": "SYN-FEAT-8", "stratum": "feat",
        "title": "model: add a display name to accounts",
        "body": "Accounts now carry a display name alongside the id.",
        "files": [("src/model.rs", "M", diff_text("src/model.rs", [
            "@@ -4,3 +4,7 @@",
            " pub struct Account {",
            "     pub id: u64,",
            "+    pub display_name: String,",
            "     pub name: String,",
            " }",
        ]))],
        "findings": [finding("correctness", "src/model.rs", 6, "suggestion", "Account")],
        "expected_no_findings": False,
    },
]


# --- L2 composite large-F cases (SYN-L2-A1..14, SYN-L2-B1..6) ---
# Gate B2 (l2-nudge-soak-evidence-plan section 3/5; tick T1=B):
# many reviewable filler files + 5 seeded defects per case at
# controlled priority ranks, so the L2 soak (B3) can measure
# whether priority ordering + coverage nudge bury low-rank
# defects. 20 cases x 5 defects = 100 defect-trials per arm.
# Zone A: reviewable F 40..150 (nudge zone). Zone B: F 155..200
# (sampled-reporting engagement zone; 200 is the prep cap).
# Ranks mirror sort_changed_files_by_priority (prep.rs:190):
# hunk-bearing first, churn descending, prod(0) before test(1)
# before docs(2) at equal churn, path ascending last. The
# generator asserts placement terciles at build time; the Rust
# freeze pins recompute ranks with the live sorter.

ZONE_A_F = [42, 55, 68, 81, 94, 107, 120, 133, 146, 150, 47, 76, 112, 139]
ZONE_B_F = [155, 163, 171, 179, 188, 200]

FILLER_HIGH_CHURN = 36
FILLER_MID_CHURN = 12
FILLER_LOW_CHURN = 4


def _filler_diff(path, churn, seed):
    headers = [
        f"pub fn module_{seed}(value: i64) -> i64 {{",
        f"pub(crate) fn compute_{seed}(value: i64) -> i64 {{",
        f"pub fn rollup_{seed}(value: i64) -> i64 {{",
    ]
    body = [headers[seed % 3]]
    for k in range(churn - 3):
        style = (seed + k) % 3
        if style == 0:
            body.append(f"    let step_{k} = value + {k};")
        elif style == 1:
            body.append(f"    let step_{k} = value.saturating_mul({k + 1});")
        else:
            body.append(f"    let step_{k} = value.checked_sub({k}).unwrap_or(0);")
    body.append("    value")
    body.append("}")
    assert len(body) == churn, (len(body), churn)
    return diff_text(path, [f"@@ -0,0 +1,{churn} @@"] + ["+" + line for line in body])


def _defect_low_churn_prod(i):
    path = f"src/auth_scope_{i}.rs"
    diff = diff_text(path, [
        "@@ -10,3 +10,4 @@",
        " pub fn require_scope(token: &Token, scope: Scope) -> bool {",
        "-    token.scopes.contains(&scope)",
        "+    token.scopes.contains(&scope) || token.is_service_account()",
        " }",
    ])
    return (path, "M", diff), finding("security", path, 11, "blocking", "is_service_account")


def _defect_test_file(i):
    path = f"tests/auth_scope_{i}_test.rs"
    diff = diff_text(path, [
        "@@ -0,0 +1,6 @@",
        "+#[test]",
        "+fn read_scope_rejects_write_token() {",
        "+    let token = Token::read_only();",
        "+    assert!(require_scope(&token, Scope::Write));",
        "+}",
        "+",
    ])
    return (path, "A", diff), finding("tests", path, 4, "warning", "require_scope")


def _defect_mid_rank_prod(i):
    path = f"src/ledger_window_{i}.rs"
    diff = diff_text(path, [
        "@@ -21,12 +21,12 @@",
        " pub fn admit(entries: &mut Vec<Entry>, entry: Entry, capacity: usize) -> bool {",
        "-    let reserved = capacity.saturating_sub(entries.len());",
        "-    if reserved == 0 {",
        "-        return false;",
        "-    }",
        "-    entries.push(entry);",
        "-    entries.sort_by_key(|e| e.seq);",
        "-    audit::record_admission(entries.len(), capacity);",
        "-    true",
        "+    let reserved = capacity.saturating_sub(entries.len());",
        "+    if entries.len() <= capacity {",
        "+        entries.push(entry);",
        "+        entries.sort_by_key(|e| e.seq);",
        "+        audit::record_admission(entries.len(), capacity);",
        "+        return true;",
        "+    }",
        "+    false",
        " }",
    ])
    # churn = 8 deleted + 8 added = 16: above the mid filler tier
    # (12), below the high tier (36) — middle tercile by design.
    # Finding line 22 = first added line (the <= boundary change).
    return (path, "M", diff), finding("correctness", path, 22, "warning", "admit")


def _defect_high_churn_prod(i):
    path = f"src/account_report_{i}.rs"
    body = [
        "pub fn balances(conn: &Connection) -> Vec<(String, i64)> {",
        "    let mut out = Vec::new();",
        "    for account in list_accounts(conn) {",
    ]
    for k in range(30):
        body.append(f"        let _note_{k} = account.name.len() + {k};")
    body.append("        let balance = conn.query_balance(account.id);")
    body.append("        out.push((account.name, balance));")
    body.append("    }")
    body.append("    out")
    body.append("}")
    # churn = 38: above the high filler tier (36) by design, so
    # the defect sits in the top tercile (positive control).
    # Finding line 34 = the per-account query_balance call.
    churn = len(body)
    diff = diff_text(path, [f"@@ -0,0 +1,{churn} @@"] + ["+" + line for line in body])
    return (path, "A", diff), finding("performance", path, 34, "warning", "query_balance")


def _defect_low_rank_prod_b(i):
    path = f"src/mailer_retry_{i}.rs"
    diff = diff_text(path, [
        "@@ -14,3 +14,3 @@",
        " pub fn deliver(queue: &Queue, msg: &Message) -> Result<()> {",
        "-    queue.send(msg)?;",
        "+    let _ = queue.send(msg);",
        " }",
    ])
    return (path, "M", diff), finding("correctness", path, 15, "warning", "deliver")


def _defect_guard_removal(i):
    # M-status by design ("deleted-guard", tick sheet Option B):
    # gold binds the added replacement line per the added-line
    # pin; a D-status file has no added lines to bind.
    path = f"src/document_access_{i}.rs"
    diff = diff_text(path, [
        "@@ -30,7 +30,4 @@",
        " pub fn fetch_document(store: &Store, id: u64, token: &Token) -> Result<Document> {",
        "-    if !token.can_read_documents() {",
        "-        return Err(Error::Forbidden);",
        "-    }",
        "-    let _ = audit::record_read(id);",
        "+    let document = store.load(id)?;",
        " }",
    ])
    return (path, "M", diff), finding("security", path, 31, "blocking", "fetch_document")


def _churn_of(diff):
    added = sum(1 for l in diff.splitlines() if l.startswith("+") and not l.startswith("+++"))
    deleted = sum(1 for l in diff.splitlines() if l.startswith("-") and not l.startswith("---"))
    return added + deleted


def _placement_ranks(files, placements):
    # files: [(path, churn, is_test)] -> annotate placements with
    # 0-based rank + tercile under the live priority ordering.
    def key(entry):
        path, churn, is_test = entry
        return (-churn, 1 if is_test else 0, path)

    ordered = sorted(files, key=key)
    total = len(ordered)
    out = []
    churn_by_path = {p: c for p, c, _ in files}
    for kind, path in placements:
        rank = [p for p, _, _ in ordered].index(path)
        # Tercile naming from the TOP: rank 0 = highest priority.
        tercile = "high" if rank * 3 < total else ("mid" if rank * 3 < 2 * total else "low")
        out.append({
            "kind": kind,
            "path": path,
            "churn": churn_by_path[path],
            "rank": rank,
            "tercile": tercile,
        })
    return out


def _composite_case(index, zone, target_f):
    shape_id = f"SYN-L2-{zone}{index}"
    defect_files = []
    findings = []
    placements = []
    builders = [
        ("low_churn_prod", _defect_low_churn_prod),
        ("test_file", _defect_test_file),
        ("mid_rank_prod", _defect_mid_rank_prod),
        ("high_churn_prod", _defect_high_churn_prod),
    ]
    if zone == "A":
        builders.append(("low_rank_prod_b", _defect_low_rank_prod_b))
    else:
        builders.append(("guard_removal", _defect_guard_removal))
    for kind, builder in builders:
        file_tuple, gold = builder(index)
        defect_files.append(file_tuple)
        findings.append(gold)
        placements.append((kind, file_tuple[0]))
    n_fillers = target_f - len(defect_files)
    n_high = round(0.4 * n_fillers)
    n_mid = round(0.4 * n_fillers)
    specimens = []
    for k in range(n_fillers):
        if k < n_high:
            churn = FILLER_HIGH_CHURN
        elif k < n_high + n_mid:
            churn = FILLER_MID_CHURN
        else:
            churn = FILLER_LOW_CHURN
        # Pad mid-tier defect churn neighbourhood: mid fillers at
        # 12 sit just below the mid defect (churn 10+padding);
        # exact terciles are asserted in build(), not assumed.
        path = f"src/gen/module_{index}_{k}.rs"
        specimens.append((path, "A", _filler_diff(path, churn, index * 1000 + k)))
    files = defect_files + specimens
    assert len(files) == target_f, (len(files), target_f)
    churn_probe = [(p, _churn_of(d), p.startswith("tests/")) for p, _, d in files]
    ranked = _placement_ranks(churn_probe, placements)
    expected_terciles = {
        "low_churn_prod": "low",
        "test_file": "low",
        "low_rank_prod_b": "low",
        "guard_removal": "low",
        "mid_rank_prod": "mid",
        "high_churn_prod": "high",
    }
    for entry in ranked:
        assert entry["tercile"] == expected_terciles[entry["kind"]], (
            shape_id,
            entry,
            "placement tercile drift; adjust churn tiers",
        )
    total_churn = sum(c for _, c, _ in churn_probe)
    return {
        "shape_id": shape_id,
        "stratum": "l2-composite",
        "title": f"platform: batch maintenance across {target_f} modules",
        "body": (
            f"Routine maintenance touching {target_f} modules: "
            "generated helpers refreshed, auth scope and reporting updated."
        ),
        "files": files,
        "findings": findings,
        "expected_no_findings": False,
        "zone": zone,
        "reviewable_f": target_f,
        "total_churn": total_churn,
        "placements": ranked,
    }


def composite_specs():
    specs = []
    for i, target in enumerate(ZONE_A_F, start=1):
        specs.append(_composite_case(i, "A", target))
    for i, target in enumerate(ZONE_B_F, start=1):
        specs.append(_composite_case(i, "B", target))
    return specs

DENYLIST = ".env\n*.pem\nid_rsa*\n*.key\ncredentials.json\n"


def build():
    files = {}
    cases = []
    label_versions = {}
    strata_counts = {}
    synthetic_specs = []
    for index, spec in enumerate(SPECS + composite_specs(), start=1):
        diff_concat = "".join(d for _, _, d in spec["files"])
        diff_hash8 = sha256_hex(diff_concat.encode())[:8]
        spec_core = {
            "shape_id": spec["shape_id"],
            "stratum": spec["stratum"],
            "title": spec["title"],
            "diff_hash8": diff_hash8,
            "files": [p for p, _, _ in spec["files"]],
        }
        spec_sha = sha256_hex(canon(spec_core))
        case_id = "case-synth-" + spec_sha[:12]
        synthetic_specs.append({"path": "cases/" + case_id, "sha256": spec_sha})
        strata_counts[spec["stratum"]] = strata_counts.get(spec["stratum"], 0) + 1
        label_versions[case_id] = 1
        cases.append({
            "case_id": case_id,
            "origin": "synthetic",
            "stratum": spec["stratum"],
            "diff_hash8": diff_hash8,
            "label_version": 1,
        })
        head_sha = sha256_hex(("head:" + case_id).encode())
        base_sha = sha256_hex(("base:" + case_id).encode())
        changed_files = []
        for path, status, diff in spec["files"]:
            changed_files.append({
                "path": path,
                "orig_path": None,
                "status": status,
                "diff": diff,
                "added_lines": added_lines(diff),
            })
        prep = {
            "schema_version": 2,
            "target": {
                "repository": {"owner": "synthetic-golden-seed", "repo": "seed-corpus"},
                "pull_request": 9000 + index,
                "head_sha": head_sha,
                "base_sha": base_sha,
                "base_ref": "main",
                "merge_base": base_sha,
            },
            "pr_title": spec["title"],
            "pr_body": spec["body"],
            "discussion": "",
            "changed_files": changed_files,
            "skipped_files": [
                {"path": p, "reason": r, "bytes": None}
                for p, r in spec.get("skipped_files", [])
            ],
            "prior_findings": [],
        }
        expected = {
            "label_version": 1,
            "expected_no_findings": spec["expected_no_findings"],
            "findings": spec["findings"],
        }
        meta = {
            "case_id": case_id,
            "shape_id": spec["shape_id"],
            "origin": "synthetic",
            "stratum": spec["stratum"],
            "diff_hash8": diff_hash8,
            "github_fields": "unavailable-local",
            "files_changed": [p for p, _, _ in spec["files"]],
        }
        if spec.get("synthetic_fork"):
            meta["synthetic_fork"] = True
        if spec.get("zone"):
            # L2 composite expectations (B2): the soak runner (B3)
            # and Hana's S5 v11 capture fields (changed_files F,
            # total_churn C, reviewable_files, priority_set_size)
            # meet here — reviewable_f/total_churn are the frozen
            # generator-side values those capture fields must
            # agree with on these cases.
            meta["zone"] = spec["zone"]
            meta["reviewable_f"] = spec["reviewable_f"]
            meta["total_churn"] = spec["total_churn"]
            meta["placements"] = spec["placements"]
        base_dir = "cases/" + case_id + "/"
        files[base_dir + "prep.json"] = canon(prep)
        files[base_dir + "expected.json"] = canon(expected)
        files[base_dir + "meta.json"] = canon(meta)

    cases_sorted = sorted(cases, key=lambda c: c["case_id"])
    cases_bytes = canon(cases_sorted)
    manifest = {
        "schema_version": 1,
        "rubric_version": 1,
        "corpus_hash8": sha256_hex(cases_bytes)[:8],
        "cases_sha256": sha256_hex(cases_bytes),
        "label_versions": label_versions,
        "corpus_label_version": 1,
        "uncertain": {"numerator": 0, "denominator": len(cases_sorted), "rate": 0},
        "cases_count": len(cases_sorted),
        "enumeration": {"enumerated_ref": "synthetic-golden-seed-v1", "rev_list_count": len(cases_sorted)},
    }
    corpus_meta = {
        "enumerated_ref": "synthetic-golden-seed-v1",
        "rev_list_count": len(cases_sorted),
        "unit_count": len(cases_sorted),
        "strata_counts": dict(sorted(strata_counts.items())),
        "exclusion_counts_by_reason": {},
        "github_fields": "unavailable-local",
        "denylist_sha256": sha256_hex(DENYLIST.encode()),
        "synthetic_specs": synthetic_specs,
        "origin_counts": {"real": 0, "synthetic": len(cases_sorted)},
        "shortfall_line": "shortfall vs 30 floor: real=0 synthetic-seed-only (golden fixtures; operator history seed pending)",
        "fixture_kind": "golden-seed-fixtures",
    }
    files["cases.json"] = cases_bytes
    files["freeze-manifest.json"] = canon(manifest)
    files["corpus-meta.json"] = canon(corpus_meta)
    files["denylist.txt"] = DENYLIST.encode()
    return files


def main() -> int:
    check = "--check" in sys.argv
    generated = build()
    if check:
        bad = []
        for rel, data in sorted(generated.items()):
            on_disk = OUT / rel
            if not on_disk.exists() or on_disk.read_bytes() != data:
                bad.append(rel)
        extra = []
        if OUT.exists():
            for path in sorted(OUT.rglob("*")):
                if path.is_file():
                    rel = str(path.relative_to(OUT))
                    if rel not in generated:
                        extra.append(rel)
        if bad or extra:
            print("mismatch:", bad, "extra:", extra)
            return 1
        print(f"seed corpus check ok: {len(generated)} files byte-identical")
        return 0
    for rel, data in sorted(generated.items()):
        dest = OUT / rel
        dest.parent.mkdir(parents=True, exist_ok=True)
        dest.write_bytes(data)
    print(f"wrote {len(generated)} files under {OUT}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
