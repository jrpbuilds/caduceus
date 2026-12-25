# AGENTS.md — Contributor Instructions

These requirements apply to human and automated contributors.
`CLAUDE.md` imports this file as the single source of truth.

## Repository Boundaries

- Keep this as one Rust crate producing the `caduceus` binary.
- Keep Python in `tests/`.
- Do not add top-level directories outside `.github/`, `docs/`,
  `oci-images/`, `packaging/`, `scripts/`, `src/`, and `tests/`
  without approval.
- Do not commit generated files.

## Safety

- Never edit daemon state, review claims, or run artifacts directly. Use the
  recovery procedures in [docs/recovery.md](docs/recovery.md).
- Never commit operator-generated prompt files or directories.
- Do not add `todo!()`, `unimplemented!()`, or new `unsafe` production code.

## Comments

Comment why, invariants, contracts, and trade-offs — never what the code
already shows. Names, signatures, and types are documentation too; do not
restate them in prose.

- No narration (`// Increment counter`), no section banners or separator
  lines, no commented-out code, no changelog, issue, slice, or plan
  references in comments. History lives in git, PRs, issues, and `docs/`
  — a comment that needs a ticket number to make sense does not belong.
- `///` only where the doc adds a contract the signature does not state
  (preconditions, errors, panics, ordering, ownership). This crate is
  `publish = false`: `pub` is for this repo's tests, not an external API,
  so most items need no `///`. Private items take `//` or nothing.
- `//!` module headers state purpose and invariants in about 12 lines or
  fewer, then point elsewhere. Normative tables and schemas live in one
  canonical place (code constants or `docs/`) and are linked, never
  duplicated per file. Long rationale goes to `docs/`; the comment keeps
  the invariant and the pointer.
- First line of a `///` is one short summary sentence. Keep comment lines
  at or under 100 characters, and update or delete comments in the same
  change that touches the lines they describe — stale is worse than absent.

Before:

```rust
// --- Advance the retry counter -----------------------------------
/// Increments the retry counter.
/// Returns the new count for this issue.
fn bump_retries(...) { ... }
```

After (nothing — the name says it; keep only the non-obvious part):

```rust
fn bump_retries(...) { ... } // saturating: overflow must not wrap to a free retry
```

Exceptions: license headers, `# Safety`/`# Errors`/`# Panics` sections
where they state real conditions, and a `//!` header that is itself the
single canonical contract for a module (keep it, and link to it instead of
copying it). Reviewers: flag added comments that only narrate, restate the
signature, or carry issue/slice references.

## Documentation style

Docs serve agents and humans. Write for skimming: exact commands first,
short sentences, tables for schemas/flags/defaults, prose only where a
table cannot say it. Update docs in the change that makes them false.

- One fact, one home. Link to the canonical page; never restate it.
- No history in normative pages. Amendment history, SHAs, and superseded
  wording go to `CHANGELOG.md`, git, or `docs/spec/` — never inline.
- No filler: no opener boilerplate, no bullets restated as paragraphs,
  no implementation diaries in operator pages, no counts that rot.
- Length budgets (ceilings): README ≤140 lines; install/recovery/architecture/testing ≤150;
  security/certification/migration ≤200; configuration/operations ≤250;
  CLI/auto-review ≤350.
- Every default/flag/exit claim must trace to shipped code or `--help`
  at the change head. Never document planned renames before they land.
- Relative links only. No wiki links. If the target page does not exist
  yet, drop the clause — never link nowhere, and never link from a
  shipped operator doc into `docs/spec/` (removed at release tag).
- Canonical operator paths: `docs/cli.md`, `docs/recovery.md`,
  `docs/install.md`, `docs/configuration.md`, `docs/operations.md`.
- Wrap Markdown prose at 100 columns or fewer. Keep lines readable.

## Commits

Every commit (and squash-merge PR title) follows
[Conventional Commits 1.0.0](https://www.conventionalcommits.org/en/v1.0.0/)
with a required, non-empty scope:

```text
<type>(<scope>): <description>
```

Type and scope are lowercase. The description is imperative, has no trailing
period, and keeps the complete subject at 80 characters or fewer. For example:
`feat(lang): add Polish language example`. Use the type and scope appropriate
to the actual change; the example is not a prescribed value.

Put tests in `tests/` as `<subject>_test.rs` or `<subject>_test.py`; do not add
inline test modules under `src/`. `Cargo.toml` uses explicit `[[test]]`
targets, and Cargo auto-discovery never finds nested `tests/**/*_test.rs` —
register each new file there or it silently never compiles or runs.

Run before pushing:

```bash
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo nextest run --locked --all-targets
uv run pytest -q tests/unit/
```

Run `uv sync` once after cloning to install the locked Python dependencies
(Python 3.12, managed by the committed `uv.lock`).

## Local builds

Sandboxed agent harnesses and RAM-backed `/tmp` hosts: `/tmp` is a
quota-capped RAM disk, and those harnesses may export `CARGO_TARGET_DIR`
under `/tmp`. External contributors on ordinary workstations can use the
commands above without these extra flags.

- Do not build or test on `/tmp`.
- Before `cargo` or `pytest`, set `TMPDIR` to `$HOME/.cache/build-tmp`
  (create it if needed).
- Pass `--target-dir <repo>/target` and `-j 6` on `clippy`, `test`, and
  `nextest`; `cargo fmt` takes neither flag.
- Do not start a second `cargo` while one is running.
- Free a full `/tmp` by removing stale `/tmp` build caches, not by deleting
  `<repo>/target`.
