use super::*;

#[test]
fn a_domain_pattern_takes_the_domain_and_its_subdomains() {
    let pattern = "https://*.example.com/*";
    assert!(matches(pattern, "https://api.example.com/v1?x=1"));
    assert!(matches(pattern, "https://a.b.example.com/"));
    assert!(matches(pattern, "https://example.com/v1"));
    assert!(!matches(pattern, "http://api.example.com/v1"));
    assert!(!matches(pattern, "https://badexample.com/v1"));
}

#[test]
fn the_host_is_never_looked_for_in_the_path() {
    let pattern = "*://*.example.com/*";
    assert!(!matches(pattern, "https://evil.test/://a.example.com/x"));
    assert!(!matches(
        pattern,
        "https://evil.test/?u=https://api.example.com/"
    ));
    assert!(matches(pattern, "https://user@api.example.com:8443/x"));
}

#[test]
fn the_path_is_a_wildcard_and_keeps_its_query() {
    let pattern = "https://shop.test/api/*/token*";
    assert!(matches(pattern, "https://shop.test/api/v2/token?grant=1"));
    assert!(!matches(pattern, "https://shop.test/api/token"));
    assert!(!matches(pattern, "https://shop.test/other/v2/token"));
    assert!(matches(
        "https://shop.test/exact",
        "https://shop.test/exact#part"
    ));
    assert!(!matches(
        "https://shop.test/exact",
        "https://shop.test/exactly"
    ));
}

#[test]
fn the_web_view_is_asked_for_the_bare_domain_too() {
    assert_eq!(
        web_view_filters("https://*.example.com/*"),
        ["https://*.example.com/*", "https://example.com/*"]
    );
    assert_eq!(web_view_filters("<all_urls>"), ["*"]);
    assert_eq!(web_view_filters("https://a.test/x"), ["https://a.test/x"]);
}
