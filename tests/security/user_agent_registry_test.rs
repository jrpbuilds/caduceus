//! H5b User-Agent construction-site registry pin (#930, #860
//! remainder): every `reqwest::Client::builder()` site in `src/`
//! must be registered here with its user_agent disposition. A new
//! unregistered construction site fails this test. The checks
//! client path rides the github `with_config`/`with_cache` sites
//! and the app-provider token client; those entries enumerate it
//! from day one. The inert `Client::new` site is registered with
//! `user_agent = false` as a justified-none (type-only call sites,
//! no real I/O) — changing that disposition is a deliberate edit
//! here, never a silent drift.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// (relative path, enclosing fn name) -> carries `.user_agent(..)`.
fn registry() -> BTreeMap<(String, String), bool> {
    BTreeMap::from([
        (
            ("src/github/client/app_provider.rs".into(), "new".into()),
            true,
        ),
        (
            ("src/github/client/client_core.rs".into(), "new".into()),
            false,
        ),
        (
            (
                "src/github/client/client_core.rs".into(),
                "with_config".into(),
            ),
            true,
        ),
        (
            (
                "src/github/client/client_core.rs".into(),
                "with_cache".into(),
            ),
            true,
        ),
        (("src/llm/client.rs".into(), "new".into()), true),
        (
            (
                "src/llm/pricing/fetch.rs".into(),
                "fetch_pricing_cards_once".into(),
            ),
            true,
        ),
        (
            ("src/llm/registry.rs".into(), "fetch_registry_index".into()),
            true,
        ),
    ])
}

fn rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let entries = match std::fs::read_dir(&current) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                out.push(path);
            }
        }
    }
}

fn fn_name_of(line: &str) -> Option<String> {
    let rest = line.split("fn ").nth(1)?;
    let name: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

#[test]
fn user_agent_construction_sites_match_registry() {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let src = manifest.join("src");
    let mut files = Vec::new();
    rs_files(&src, &mut files);

    let mut found: BTreeMap<(String, String), bool> = BTreeMap::new();
    for file in &files {
        let text = std::fs::read_to_string(file)
            .unwrap_or_else(|err| panic!("read {}: {err}", file.display()));
        let rel = file
            .strip_prefix(&manifest)
            .expect("file under manifest dir")
            .to_string_lossy()
            .replace('\\', "/");
        let lines: Vec<&str> = text.lines().collect();
        for (idx, line) in lines.iter().enumerate() {
            if !line.contains("Client::builder()") || line.trim_start().starts_with("//") {
                continue;
            }
            // Enclosing fn: nearest preceding `fn <name>(` line.
            let mut enclosing = None;
            for back in (idx.saturating_sub(60)..idx).rev() {
                if let Some(name) = fn_name_of(lines[back]) {
                    enclosing = Some(name);
                    break;
                }
            }
            let enclosing =
                enclosing.unwrap_or_else(|| panic!("no enclosing fn for builder in {rel}"));
            let ua = lines[idx..(idx + 11).min(lines.len())]
                .iter()
                .any(|next| next.contains(".user_agent("));
            let key = (rel.clone(), enclosing);
            assert!(
                found.insert(key.clone(), ua).is_none(),
                "duplicate builder site key {key:?} — registry keys must stay unique"
            );
        }
    }

    assert_eq!(
        found,
        registry(),
        "reqwest client construction sites drifted from the UA registry; \
         register new sites deliberately (with their user_agent disposition) \
         or remove the site"
    );
}
