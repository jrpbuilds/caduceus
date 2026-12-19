//! Shared Link-header parsing for GitHub pagination.

fn url_for_rel(header: &str, rel_name: &str) -> Option<String> {
    let wanted = format!("rel=\"{rel_name}\"");
    for segment in header.split(',') {
        let segment = segment.trim();
        let mut parts = segment.split(';');
        let url_part = parts.next()?.trim();
        let url = url_part
            .strip_prefix('<')
            .and_then(|s| s.strip_suffix('>'))?;
        for rel in parts {
            if rel.trim() == wanted {
                return Some(url.to_string());
            }
        }
    }
    None
}

/// Extract the `rel="next"` URL out of a raw Link header. Returns
/// `None` when no `rel="next"` is present (signalling the last
/// page) or when the URL cannot be parsed. Exposed as `pub` so
/// the test suite can drive it directly without a network fixture.
pub fn next_url_from_link_header(header: &str) -> Option<String> {
    url_for_rel(header, "next")
}

/// Extract the `rel="last"` URL out of a raw Link header (the
/// final page), for last-page-first searches. `None` when the
/// header carries no `rel="last"` (GitHub omits it on single-page
/// responses).
pub fn last_url_from_link_header(header: &str) -> Option<String> {
    url_for_rel(header, "last")
}
