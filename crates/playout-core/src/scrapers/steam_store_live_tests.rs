// Port of src/main/scrapers/steam-store.live.test.ts.
//
// Live checks against Steam's public, keyless endpoints (docs/research/metadata-apis.md §5). They only run when
// PLAYOUT_LIVE=1 is set, so the normal suite never touches the network (without it each test passes at once); every
// call is bounded by its own timeout.

use super::steam_store::{
    first_available_url, load_steam_app_details, map_steam_app_details, steam_cdn_url,
    steam_current_players,
};

const PORTAL_2: i64 = 620;

fn live() -> bool {
    std::env::var("PLAYOUT_LIVE").is_ok_and(|value| value == "1")
}

#[tokio::test]
async fn reads_appdetails_for_portal_2_and_maps_it() {
    if !live() {
        return;
    }
    let data = load_steam_app_details(PORTAL_2)
        .await
        .expect("an answer")
        .expect("a store page");
    assert_eq!(data.name.as_deref(), Some("Portal 2"));
    let result = map_steam_app_details(PORTAL_2, &data);
    assert_eq!(result.metadata.release_date.as_deref(), Some("2011-04-18"));
    assert_eq!(result.metadata.developers, Some(vec!["Valve".to_string()]));
    let description = result.metadata.description.expect("a description");
    assert!(description.encode_utf16().count() > 100);
    assert!(!regex::Regex::new(r"<[^>]+>")
        .expect("a pattern")
        .is_match(&description));
    assert!(result.media.screenshots.is_some_and(|s| !s.is_empty()));
}

#[tokio::test]
async fn returns_null_for_an_app_without_a_store_page() {
    if !live() {
        return;
    }
    assert_eq!(
        load_steam_app_details(999_999_999)
            .await
            .expect("an answer"),
        None
    );
}

#[tokio::test]
async fn finds_the_full_size_cdn_art() {
    if !live() {
        return;
    }
    for file in ["library_600x900_2x.jpg", "library_hero.jpg", "logo.png"] {
        let url = steam_cdn_url(PORTAL_2, file);
        assert_eq!(first_available_url(&[url.clone()]).await, Some(url));
    }
}

#[tokio::test]
async fn reads_the_current_player_count() {
    if !live() {
        return;
    }
    assert!(steam_current_players(PORTAL_2)
        .await
        .is_some_and(|count| count > 0));
    assert_eq!(steam_current_players(999_999_999).await, None);
}
