//! The parameters a window was opened with: what `window.location.search` was in the renderer.
//!
//! Electron loaded the same page for PlayOut's window (`index.html`), the overlay's (`?overlay=1`), the in-game
//! overlay's (`?overlay=1&ingame=1`), the mock (`?mock=1`) and the screenshot presets (`?screen=detail`). Here the
//! binary opens each window with the same string (`boot::WindowBoot::search`) and the code that read
//! `new URLSearchParams(window.location.search).get('overlay')` reads [`search_param`] instead: synchronous, no DOM.
//!
//! ```ignore
//! // TS:  new URLSearchParams(window.location.search).get('overlay') === '1'
//! page::search_param("overlay").as_deref() == Some("1")
//! ```

use std::cell::RefCell;

use crate::window_local::WindowLocal;

static SEARCH: WindowLocal<RefCell<String>> = WindowLocal::new(|| RefCell::new(String::new()));

/// Set this window's query string (`"?overlay=1&ingame=1"`, with or without the `?`). `boot` calls it before the
/// first render; tests call it to stand in for a page URL.
pub fn set_search(search: &str) {
    SEARCH.set(search.to_string());
}

/// `window.location.search`: `""` or a string that starts with `?`.
pub fn search() -> String {
    let raw = SEARCH.cloned();
    if raw.is_empty() || raw.starts_with('?') {
        raw
    } else {
        format!("?{raw}")
    }
}

/// `new URLSearchParams(window.location.search).get(name)`: the first value of `name`, decoded; `None` when absent.
pub fn search_param(name: &str) -> Option<String> {
    search_params()
        .into_iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value)
}

/// `new URLSearchParams(window.location.search).has(name)`.
pub fn has_search_param(name: &str) -> bool {
    search_params().iter().any(|(key, _)| key == name)
}

/// Every `name=value` pair, in order, decoded as `URLSearchParams` does (`+` is a space, `%XX` is a byte).
pub fn search_params() -> Vec<(String, String)> {
    parse_search(&search())
}

/// `[...new URLSearchParams(search)]` for any query string.
pub fn parse_search(search: &str) -> Vec<(String, String)> {
    let query = search.strip_prefix('?').unwrap_or(search);
    url::form_urlencoded::parse(query.as_bytes())
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_parameters_like_url_search_params() {
        assert_eq!(search(), "");
        assert_eq!(search_param("overlay"), None);
        set_search("overlay=1&ingame=1&name=a+b%21");
        assert_eq!(search(), "?overlay=1&ingame=1&name=a+b%21");
        assert_eq!(search_param("overlay").as_deref(), Some("1"));
        assert_eq!(search_param("name").as_deref(), Some("a b!"));
        assert!(has_search_param("ingame"));
        assert!(!has_search_param("screen"));
        set_search("?screen=detail");
        assert_eq!(search_param("screen").as_deref(), Some("detail"));
    }
}
