//! Shared Link-header parsing for GitHub pagination.
//!
//! RFC 8288 values are `<URI-reference>` segments. Commas inside
//! `<...>` are part of the URL, not segment separators. A malformed
//! segment is skipped so a later `rel="next"` can still be used.
//! [`parse_next_link`] additionally refuses a next URL whose scheme,
//! host, or effective port differs from the client's `api_base`.

use std::collections::HashSet;

use url::Url;

use crate::github::client::http_helpers::same_origin;
use crate::github::Response;
use crate::infra::error::{CaduceusError, CaduceusResult};

/// Split a Link header on commas that sit outside `<...>`.
fn link_segments(header: &str) -> Vec<&str> {
    let mut segments = Vec::new();
    let mut start = 0usize;
    let mut in_brackets = false;
    for (i, ch) in header.char_indices() {
        match ch {
            '<' => in_brackets = true,
            '>' => in_brackets = false,
            ',' if !in_brackets => {
                segments.push(header[start..i].trim());
                start = i + ch.len_utf8();
            }
            _ => {}
        }
    }
    segments.push(header[start..].trim());
    segments
}

fn url_for_rel(header: &str, rel_name: &str) -> Option<String> {
    let wanted = format!("rel=\"{rel_name}\"");
    for segment in link_segments(header) {
        if segment.is_empty() {
            continue;
        }
        let mut parts = segment.split(';');
        let Some(url_part) = parts.next() else {
            continue;
        };
        let url_part = url_part.trim();
        let Some(url) = url_part.strip_prefix('<').and_then(|s| s.strip_suffix('>')) else {
            continue;
        };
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

/// True when the query string has a `page` parameter. `per_page=`
/// must not count: a naive `contains("page=")` matches that key.
pub(crate) fn query_has_page_param(url: &str) -> bool {
    let query = url.split_once('?').map(|(_, q)| q).unwrap_or("");
    query.split('&').any(|pair| {
        let key = pair.split_once('=').map(|(k, _)| k).unwrap_or(pair);
        key == "page"
    })
}

/// Record *url* in *visited*. A repeat is a pagination cycle.
pub(crate) fn remember_page_url(
    visited: &mut HashSet<String>,
    url: &Url,
    label: &str,
) -> CaduceusResult<()> {
    if visited.insert(url.as_str().to_string()) {
        Ok(())
    } else {
        Err(CaduceusError::Other(format!(
            "{label}: cyclic pagination Link at {url}"
        )))
    }
}

/// Keep *next_url* when it already names a page; otherwise append
/// `page=` / `per_page=` so fixtures that omit a query still paginate.
pub(crate) fn synthesize_next_page_query(
    next_url: &str,
    next_page_number: u32,
    per_page: u32,
) -> String {
    if query_has_page_param(next_url) {
        return next_url.to_string();
    }
    let (path, query) = next_url.split_once('?').unwrap_or((next_url, ""));
    let extra = format!("page={next_page_number}&per_page={per_page}");
    if query.is_empty() {
        format!("{path}?{extra}")
    } else {
        format!("{path}?{query}&{extra}")
    }
}

/// Parse `Link: rel="next"` and require the URL to share `api_base`'s
/// scheme, host, and effective port. `Ok(None)` means the last page.
/// A cross-origin or unparseable next URL is a hard error so the hop
/// is never fetched.
pub fn parse_next_link(api_base: &Url, response: &Response) -> CaduceusResult<Option<Url>> {
    use reqwest::header::LINK;
    let Some(header) = response.headers.get(LINK).and_then(|h| h.to_str().ok()) else {
        return Ok(None);
    };
    let Some(raw) = next_url_from_link_header(header) else {
        return Ok(None);
    };
    same_origin_next_url(api_base, &raw)
}

/// Parse *raw* as an absolute URL and refuse it unless it is
/// same-origin with *api_base*.
pub fn same_origin_next_url(api_base: &Url, raw: &str) -> CaduceusResult<Option<Url>> {
    let url = Url::parse(raw).map_err(|err| {
        CaduceusError::Other(format!(
            "pagination Link rel=next URL is unparseable: {err}"
        ))
    })?;
    if !same_origin(api_base, &url) {
        return Err(CaduceusError::Other(format!(
            "pagination refused cross-origin next URL {}://{}",
            url.scheme(),
            url.host_str().unwrap_or("?")
        )));
    }
    Ok(Some(url))
}
