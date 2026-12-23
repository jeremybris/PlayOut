use super::allow::{
    clamp_scroll, external_href, host_of, web_viewer_decision, WebViewerDecision, EXTERNAL_URL_MAX,
};

// describe('webViewerDecision')

#[test]
fn shows_steams_store_and_community_and_pcgamingwiki_over_https() {
    for url in [
        "https://store.steampowered.com/app/620/",
        "https://steamcommunity.com/app/620/workshop/",
        "https://steamcommunity.com/sharedfiles/filedetails/?id=1",
        "https://pcgamingwiki.com/api/appid.php?appid=620",
        "https://www.pcgamingwiki.com/wiki/Portal_2",
        "https://STORE.steampowered.com/app/620/",
    ] {
        assert_eq!(web_viewer_decision(url), WebViewerDecision::Allow, "{url}");
    }
}

#[test]
fn sends_look_alikes_other_sites_and_plain_http_to_the_default_browser() {
    for url in [
        "https://steamcommunity.com.evil.com/app/620/",
        "https://evil-steamcommunity.com/",
        "https://evil.com/?https://steamcommunity.com/",
        "https://help.steampowered.com/",
        "https://www.youtube.com/watch?v=x",
        "http://store.steampowered.com/app/620/",
        "https://user:pass@steamcommunity.com/",
        "https://steamcommunity.com:8443/",
        "https://steamcommunity.com@evil.com/",
    ] {
        assert_eq!(
            web_viewer_decision(url),
            WebViewerDecision::External,
            "{url}"
        );
    }
}

#[test]
fn blocks_every_other_scheme() {
    for url in [
        "data:text/html,<script>alert(1)</script>",
        "javascript:alert(1)",
        "file:///C:/Windows/win.ini",
        "steam://run/620",
        "blob:https://steamcommunity.com/1234",
        "about:blank",
        "not a url",
        "",
    ] {
        assert_eq!(web_viewer_decision(url), WebViewerDecision::Block, "{url}");
    }
}

// describe('externalHref')

#[test]
fn hands_over_the_canonical_http_s_address_never_another_scheme_or_a_huge_one() {
    assert_eq!(
        external_href("HTTPS://Example.COM/a b").as_deref(),
        Some("https://example.com/a%20b")
    );
    assert_eq!(
        external_href("http://example.com").as_deref(),
        Some("http://example.com/")
    );
    assert_eq!(external_href("javascript:alert(1)"), None);
    assert_eq!(external_href("file:///C:/x"), None);
    assert_eq!(
        external_href(&format!(
            "https://example.com/{}",
            "a".repeat(EXTERNAL_URL_MAX)
        )),
        None
    );
}

// describe('helpers')

#[test]
fn reads_the_host_and_clamps_scroll_steps() {
    assert_eq!(
        host_of("https://Steamcommunity.com/app/1/"),
        "steamcommunity.com"
    );
    assert_eq!(host_of("nope"), "");
    assert_eq!(clamp_scroll(120.4), 120);
    assert_eq!(clamp_scroll(1e9), 5000);
    assert_eq!(clamp_scroll(-1e9), -5000);
    assert_eq!(clamp_scroll(f64::NAN), 0);
    // Halves go up, as Math.round's do.
    assert_eq!(clamp_scroll(2.5), 3);
    assert_eq!(clamp_scroll(-2.5), -2);
    assert_eq!(clamp_scroll(0.49999999999999994), 0);
    // PORT-NOTE: `clampScroll('5')` (0 in the TypeScript) does not compile here: the parameter is a number.
}
