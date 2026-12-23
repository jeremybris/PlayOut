// logs/store-import.log: one line per HTTP attempt of a store's owned-library import and one outcome line per
// import, so an import that failed ("HTTP 502 Bad Gateway") shows which endpoint answered what, how fast, and
// whether the retries were spent. Never holds a credential: the query string is dropped and the body excerpt of a
// failed answer is redacted.
use std::sync::LazyLock;

use regex::Regex;

use crate::scrapers::http::HttpAttempt;

use super::types::{describe_error, redact_secrets};

const BODY_CHARS: usize = 200;

/// `text.slice(0, max)`: JavaScript counts UTF-16 units; a character that would be cut in half is left out.
fn utf16_prefix(text: &str, max: usize) -> &str {
    let mut units = 0;
    for (index, ch) in text.char_indices() {
        units += ch.len_utf16();
        if units > max {
            return &text[..index];
        }
    }
    text
}

/// Host + path of a URL, without its query string (where API keys and tokens travel).
pub fn endpoint_of(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(parsed) => {
            // `URL.host`: the host name, and the port when it is not the scheme's own.
            let host = match parsed.port() {
                Some(port) => format!("{}:{port}", parsed.host_str().unwrap_or("")),
                None => parsed.host_str().unwrap_or("").to_string(),
            };
            format!("{host}{}", parsed.path())
        }
        Err(_) => url.split(['?', '#']).next().unwrap_or("").to_string(),
    }
}

static URL_QUERY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(https?://[^\s\u{FEFF}?#)"']+)[?#][^\s\u{FEFF})"']*"#).expect("URL_QUERY regex")
});

/// Drop the query string (and fragment) of every URL inside a text: account ids such as `steamid=` travel there.
pub fn strip_url_queries(text: &str) -> String {
    URL_QUERY.replace_all(text, "${1}").into_owned()
}

/// An error for an outcome line of the trace: credentials masked and every URL reduced to host + path.
pub fn describe_for_trace(err: &anyhow::Error) -> String {
    strip_url_queries(&describe_error(err))
}

static WHITESPACE_RUN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\s\u{FEFF}]+").expect("WHITESPACE_RUN regex"));

/// "steam GET api.steampowered.com/IPlayerService/GetOwnedGames/v1/ attempt 1/4: HTTP 502 Bad Gateway, 312 ms,
/// 157 bytes, retry in 2000 ms, body: "<html>..."".
pub fn format_attempt(source: &str, a: &HttpAttempt) -> String {
    let mut parts: Vec<String> = Vec::new();
    parts.push(if a.status != 0 {
        match a.status_text.as_deref().filter(|text| !text.is_empty()) {
            Some(status_text) => format!("HTTP {} {status_text}", a.status),
            None => format!("HTTP {}", a.status),
        }
    } else {
        strip_url_queries(&redact_secrets(a.error.as_deref().unwrap_or("no answer")))
    });
    parts.push(format!("{} ms", a.duration_ms));
    if let Some(bytes) = &a.bytes {
        parts.push(format!("{bytes} bytes"));
    }
    if let Some(retry_after) = a.retry_after.as_deref().filter(|text| !text.is_empty()) {
        parts.push(format!(
            "retry-after {}",
            utf16_prefix(&redact_secrets(retry_after), 40)
        ));
    }
    if let Some(retry_in_ms) = &a.retry_in_ms {
        parts.push(format!("retry in {retry_in_ms} ms"));
    }
    if let Some(body) = a.body.as_deref().filter(|text| !text.is_empty()) {
        let redacted = redact_secrets(body);
        let collapsed = WHITESPACE_RUN.replace_all(&redacted, " ");
        let excerpt = utf16_prefix(collapsed.trim(), BODY_CHARS);
        if !excerpt.is_empty() {
            // JSON.stringify of a string: quoted and escaped.
            let quoted =
                serde_json::to_string(excerpt).unwrap_or_else(|_| format!("\"{excerpt}\""));
            parts.push(format!("body: {quoted}"));
        }
    }
    format!(
        "{source} {} {} attempt {}/{}: {}",
        a.method,
        endpoint_of(&a.url),
        a.attempt,
        a.attempts,
        parts.join(", ")
    )
}
