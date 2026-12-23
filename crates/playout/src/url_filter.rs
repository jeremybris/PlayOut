//! Chromium's URL match patterns (`https://*.example.com/api/*`), the form `webRequest`'s filters have.
//!
//! WebView2 filters requests by a plain wildcard over the whole address, where `*` also spans `/`: that is wider than a
//! match pattern, so the host asks it for [`web_view_filters`] and then checks every request with [`matches`].

struct Pattern<'a> {
    scheme: &'a str,
    host: &'a str,
    path: &'a str,
}

fn parse(pattern: &str) -> Option<Pattern<'_>> {
    let (scheme, rest) = pattern.split_once("://")?;
    let slash = rest.find('/').unwrap_or(rest.len());
    let (host, path) = rest.split_at(slash);
    Some(Pattern { scheme, host, path })
}

/// `*` is any run of characters; everything else is itself.
fn wildcard(pattern: &str, text: &str) -> bool {
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or("");
    let Some(mut rest) = text.strip_prefix(first) else {
        return false;
    };
    let parts: Vec<&str> = parts.collect();
    let Some((last, middle)) = parts.split_last() else {
        return rest.is_empty();
    };
    for part in middle {
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    rest.ends_with(last)
}

/// Whether `url` is one `pattern` names. `<all_urls>` is every address.
pub fn matches(pattern: &str, url: &str) -> bool {
    if pattern == "<all_urls>" {
        return true;
    }
    let (Some(want), Some(have)) = (parse(pattern), parse(url)) else {
        return false;
    };
    let scheme = have.scheme.to_ascii_lowercase();
    let scheme_fits = match want.scheme {
        "*" => matches!(scheme.as_str(), "http" | "https" | "ws" | "wss"),
        other => scheme == other.to_ascii_lowercase(),
    };
    if !scheme_fits {
        return false;
    }
    let host = have.host.rsplit('@').next().unwrap_or("");
    // A pattern without a port takes any port.
    let host = match host.rsplit_once(':') {
        Some((name, port))
            if !want.host.contains(':') && port.bytes().all(|b| b.is_ascii_digit()) =>
        {
            name
        }
        _ => host,
    };
    let host = host.to_ascii_lowercase();
    let want_host = want.host.to_ascii_lowercase();
    let host_fits = match want_host.strip_prefix("*.") {
        Some(domain) => host == domain || host.ends_with(&format!(".{domain}")),
        None => want_host == "*" || host == want_host,
    };
    if !host_fits {
        return false;
    }
    let path = have.path.split('#').next().unwrap_or("");
    let path = if path.is_empty() { "/" } else { path };
    wildcard(
        if want.path.is_empty() {
            "/*"
        } else {
            want.path
        },
        path,
    )
}

/// The wildcard filters that let through at least every address `pattern` names.
pub fn web_view_filters(pattern: &str) -> Vec<String> {
    if pattern == "<all_urls>" {
        return vec!["*".to_string()];
    }
    let mut filters = vec![pattern.to_string()];
    if let Some((scheme, rest)) = pattern.split_once("://*.") {
        filters.push(format!("{scheme}://{rest}"));
    }
    filters
}

#[cfg(test)]
#[path = "url_filter_tests.rs"]
mod tests;
