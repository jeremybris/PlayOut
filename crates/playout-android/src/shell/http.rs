// 'http.fetch' of the shell (PlayOutBridge.java httpFetch), in Rust: one request with the redirects followed by
// hand, so a 303 (or a 301 / 302 after a POST) turns into a GET the way browsers do, and the answer's headers
// describe the body as it is handed over (decoded).
//
// PORT-NOTE: on a device this method existed because a WebView page cannot reach hosts that send no CORS headers.
// Rust code has no such limit (PlayOut's shared services use their own HTTP client), so the only callers left are the
// bridge's users that still ask for 'http.fetch' by name, and the in-memory stand-in (native_fake.rs).

use std::time::Duration;

use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig, STANDARD};
use base64::engine::DecodePaddingMode;
use base64::{alphabet, Engine};
use indexmap::IndexMap;
use reqwest::header::{HeaderName, HeaderValue, LOCATION, USER_AGENT};
use reqwest::Method;

use crate::backend::native::{NativeError, NativeHttpRequest, NativeHttpResponse};

/// Android's `Base64.decode(text, Base64.DEFAULT)`: padding optional, line breaks and spaces ignored.
pub(crate) fn decode_base64_lenient(text: &str) -> Result<Vec<u8>, NativeError> {
    const LENIENT: GeneralPurpose = GeneralPurpose::new(
        &alphabet::STANDARD,
        GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
    );
    let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    LENIENT
        .decode(compact)
        .map_err(|err| NativeError::new("EFAIL", format!("bad base-64: {err}")))
}

/// A response with its body as bytes (before it is saved to a file or encoded for the answer).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FetchedResponse {
    pub status: i64,
    pub status_text: String,
    pub url: String,
    pub headers: IndexMap<String, String>,
    /// Empty for a HEAD request.
    pub body: Vec<u8>,
}

fn failed(err: impl std::fmt::Display) -> NativeError {
    NativeError::new("EFAIL", err.to_string())
}

/// Send `req` and read the whole answer. `client` must not follow redirects itself.
pub async fn fetch(
    client: &reqwest::Client,
    req: &NativeHttpRequest,
) -> Result<FetchedResponse, NativeError> {
    let mut url = req.url.clone();
    let mut method = req
        .method
        .clone()
        .unwrap_or_else(|| "GET".to_string())
        .to_uppercase();
    let follow = req.redirect.as_deref().unwrap_or("follow") != "manual";
    let timeout = req.timeout_ms.unwrap_or(60_000).max(0) as u64;
    let mut body = match req.body.as_deref() {
        Some(text) => Some(decode_base64_lenient(text)?),
        None => None,
    };

    for _hop in 0..8 {
        let verb = Method::from_bytes(method.as_bytes()).map_err(failed)?;
        let mut request = client
            .request(verb, &url)
            .timeout(Duration::from_millis(timeout));
        let mut has_agent = false;
        if let Some(headers) = &req.headers {
            for (key, value) in headers {
                let lower = key.to_lowercase();
                // Set by the connection itself; a caller's own values would break the transfer.
                if matches!(
                    lower.as_str(),
                    "host" | "content-length" | "accept-encoding" | "connection"
                ) {
                    continue;
                }
                if lower == "user-agent" {
                    has_agent = true;
                }
                let name = HeaderName::from_bytes(key.as_bytes()).map_err(failed)?;
                let value = HeaderValue::from_str(value).map_err(failed)?;
                request = request.header(name, value);
            }
        }
        if !has_agent {
            request = request.header(USER_AGENT, "PlayOut-Android");
        }
        if let Some(bytes) = &body {
            if method != "GET" && method != "HEAD" {
                request = request.body(bytes.clone());
            }
        }
        let response = request.send().await.map_err(failed)?;
        let status = response.status().as_u16() as i64;
        let location = response
            .headers()
            .get(LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        if let (true, Some(location)) = (
            follow && (300..400).contains(&status) && status != 304,
            location,
        ) {
            url = url::Url::parse(&url)
                .and_then(|base| base.join(&location))
                .map_err(failed)?
                .to_string();
            if status == 303 || ((status == 301 || status == 302) && method == "POST") {
                method = "GET".to_string();
                body = None;
            }
            continue;
        }
        let mut headers: IndexMap<String, String> = IndexMap::new();
        for (name, value) in response.headers() {
            let lower = name.as_str().to_lowercase();
            // The body arrives decoded: these would describe bytes the caller never sees.
            if matches!(
                lower.as_str(),
                "content-encoding" | "content-length" | "transfer-encoding"
            ) {
                continue;
            }
            let value = String::from_utf8_lossy(value.as_bytes()).to_string();
            match headers.get_mut(&lower) {
                Some(joined) => {
                    joined.push_str(", ");
                    joined.push_str(&value);
                }
                None => {
                    headers.insert(lower, value);
                }
            }
        }
        let status_text = response
            .status()
            .canonical_reason()
            .unwrap_or("")
            .to_string();
        let bytes = if method == "HEAD" {
            Vec::new()
        } else {
            response.bytes().await.map_err(failed)?.to_vec()
        };
        return Ok(FetchedResponse {
            status,
            status_text,
            url,
            headers,
            body: bytes,
        });
    }
    Err(NativeError::new("EFAIL", "EFAIL: too many redirects"))
}

/// 'http.fetch' as the shell answers it: the body base64, or saved to `saveTo` (only for a 2xx answer) and ''.
pub async fn http_fetch(
    client: &reqwest::Client,
    req: &NativeHttpRequest,
) -> Result<NativeHttpResponse, NativeError> {
    let fetched = fetch(client, req).await?;
    let save_to = req.save_to.as_deref().unwrap_or("");
    let mut encoded = String::new();
    if !save_to.is_empty() && (200..300).contains(&fetched.status) {
        let path = save_to.to_string();
        let bytes = fetched.body;
        tokio::task::spawn_blocking(move || std::fs::write(&path, bytes))
            .await
            .map_err(failed)?
            .map_err(|err| super::files::io_error(&err, save_to))?;
    } else {
        encoded = STANDARD.encode(&fetched.body);
    }
    Ok(NativeHttpResponse {
        status: fetched.status,
        status_text: fetched.status_text,
        url: fetched.url,
        headers: fetched.headers,
        body: encoded,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_is_read_the_way_android_reads_it() {
        assert_eq!(decode_base64_lenient("aGVsbG8=").unwrap(), b"hello");
        assert_eq!(decode_base64_lenient("aGVsbG8").unwrap(), b"hello");
        assert_eq!(decode_base64_lenient("aGVs\nbG8=\n").unwrap(), b"hello");
        assert_eq!(decode_base64_lenient("%%%").unwrap_err().code, "EFAIL");
    }
}
