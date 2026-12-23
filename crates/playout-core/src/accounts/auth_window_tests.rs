use std::sync::Arc;

use indexmap::IndexMap;
use playout_shared::types::StoreSourceId;

use crate::host::testing::FakeHost;
use crate::host::RequestDetails;

use super::auth_window::{
    allow_popup, create_auth_windows, is_allowed_navigation, site_of, AuthWindowDeps,
};
use super::test_helpers::silent_log;
use super::types::{AuthPage, AuthRequestDetails};

fn sites(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

// describe('auth window navigation guard')

#[test]
fn reduces_hosts_to_their_registrable_site() {
    assert_eq!(
        site_of("https://store.steampowered.com/explore/").as_deref(),
        Some("steampowered.com")
    );
    assert_eq!(
        site_of("https://login.live.com/oauth20_desktop.srf").as_deref(),
        Some("live.com")
    );
    assert_eq!(
        site_of("https://shop.example.co.uk/x").as_deref(),
        Some("example.co.uk")
    );
    assert_eq!(site_of("not a url"), None);
}

#[test]
fn allows_main_frame_navigations_on_the_store_sites_only() {
    let steam = sites(&["steampowered.com", "steamcommunity.com"]);
    let steam = Some(steam.as_slice());
    assert!(is_allowed_navigation(
        "https://store.steampowered.com/login/",
        steam
    ));
    assert!(is_allowed_navigation(
        "https://steamcommunity.com/openid/",
        steam
    ));
    assert!(is_allowed_navigation("about:blank", steam));
    // A footer link, a look-alike host and a plain-http page are all blocked.
    assert!(!is_allowed_navigation(
        "https://evil.example/anything",
        steam
    ));
    assert!(!is_allowed_navigation(
        "https://store.steampowered.com.evil.example/",
        steam
    ));
    assert!(!is_allowed_navigation(
        "http://store.steampowered.com/",
        steam
    ));
    // Without an allow-list (hidden single-URL reads, tests) any https site passes.
    assert!(is_allowed_navigation("https://anything.example/", None));
    assert!(!is_allowed_navigation("javascript:alert(1)", None));
}

#[test]
fn judges_popups_by_the_allow_list_when_there_is_one_else_by_the_opener_site() {
    let epic = sites(&["epicgames.com"]);
    assert!(allow_popup(
        "https://www.epicgames.com/id/mfa",
        "https://www.epicgames.com/id/login",
        "https://www.epicgames.com/id/login",
        Some(&epic)
    ));
    // The page itself cannot widen the allow-list by being somewhere else.
    assert!(!allow_popup(
        "https://evil.example/popup",
        "https://evil.example/page",
        "https://www.epicgames.com/id/login",
        Some(&epic)
    ));
    assert!(allow_popup(
        "https://evil.example/popup",
        "https://evil.example/page",
        "https://a.example/",
        None
    ));
    assert!(!allow_popup(
        "http://evil.example/popup",
        "https://evil.example/page",
        "https://a.example/",
        None
    ));
}

// Not in the TypeScript tests: `session.webRequest` saw every page of the partition, so a request of an allowed
// popup is a capture too, and the capture closes both windows.
#[tokio::test]
async fn captures_a_request_of_an_allowed_popup_and_closes_it_with_the_window() {
    let fake = FakeHost::new();
    let _installed = fake.install();
    let windows = create_auth_windows(AuthWindowDeps {
        parent: Arc::new(|| None),
        log: silent_log(),
    });
    let hidden = windows.hidden(StoreSourceId::Ea);
    let loading = hidden.run(AuthPage::<String> {
        url: "https://www.ea.com/login".to_string(),
        allowed_sites: Some(sites(&["ea.com"])),
        request_filter: Some(vec!["https://api.ea.com/*".to_string()]),
        on_request: Some(Arc::new(|details: &AuthRequestDetails| {
            details
                .request_headers
                .as_ref()?
                .get("authorization")
                .cloned()
        })),
        ..AuthPage::default()
    });
    let playing = async {
        let window = loop {
            if let Some(window) = fake.window_by_label("auth:ea") {
                break window.id;
            }
            tokio::task::yield_now().await;
        };
        assert_eq!(fake.open_window(window, "https://evil.example/"), None);
        let popup = fake
            .open_window(window, "https://signin.ea.com/mfa")
            .expect("an allowed popup");
        fake.request(
            popup,
            RequestDetails {
                url: "https://api.ea.com/me".to_string(),
                request_headers: Some(IndexMap::from([(
                    "Authorization".to_string(),
                    "Bearer x".to_string(),
                )])),
            },
        );
        (window, popup)
    };
    let (captured, (window, popup)) = tokio::join!(loading, playing);
    assert_eq!(captured.expect("run").as_deref(), Some("Bearer x"));
    assert!(fake.window(window).expect("the window").destroyed);
    assert!(fake.window(popup).expect("the popup").destroyed);
}
