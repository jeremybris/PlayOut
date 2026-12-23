use std::sync::Arc;

use parking_lot::Mutex;
use playout_shared::types::ArtKind;
use serde_json::json;

use super::igdb_external::{
    create_igdb_external_source, igdb_queries, IgdbExternalOptions, IgdbExternalSource,
    IgdbQueries, IgdbQueryGame,
};
use super::test_support::{answer, art_game, fast_limiter, stub_fetch, test_settings};
use crate::logger::Logger;
use crate::scrapers::http::FetchRequest;
use crate::scrapers::types::{ArtIds, ArtSourceId, DirectArtSource};

const BASE: &str = "https://igdb.test/v4";
const TOKEN: &str = "https://twitch.test/token";

fn source() -> IgdbExternalSource {
    create_igdb_external_source(IgdbExternalOptions {
        base_url: Some(BASE.into()),
        token_url: Some(TOKEN.into()),
        limiter: Some(fast_limiter()),
        log: Some(Logger::silent()),
        ..Default::default()
    })
}

fn ids(steam: Option<i64>, gog: Option<&str>, igdb: Option<&str>) -> ArtIds {
    ArtIds {
        steam_app_id: steam,
        gog_product_id: gog.map(Into::into),
        igdb_id: igdb.map(Into::into),
        ..Default::default()
    }
}

#[test]
fn builds_the_steam_external_id_query_and_the_stored_id_query() {
    let game = |id: &str, ids: ArtIds| IgdbQueryGame {
        game_id: id.into(),
        ids,
    };
    let queries = igdb_queries(&[
        game("a", ids(Some(620), None, None)),
        game("b", ids(Some(440), None, Some("1020"))),
        game("c", ids(None, None, Some("x"))),
    ]);
    assert_eq!(
        queries.by_steam.as_deref(),
        Some("fields cover.image_id,external_games.uid,external_games.external_game_source; where external_games.uid = (\"620\",\"440\") & external_games.external_game_source = 1; limit 500;")
    );
    assert_eq!(
        queries.by_id.as_deref(),
        Some("fields cover.image_id,external_games.uid,external_games.external_game_source; where id = (1020); limit 500;")
    );
    assert_eq!(igdb_queries(&[]), IgdbQueries::default());
}

#[tokio::test]
async fn needs_twitch_credentials() {
    let fetch = stub_fetch(vec![]);
    let s = source();
    assert!(!s.is_configured(&test_settings()));
    assert_eq!(s.batch_size(), 500);
    assert!(fetch.calls().is_empty());
}

#[tokio::test]
async fn fetches_a_token_once_then_resolves_covers_by_steam_appid_and_by_stored_igdb_id() {
    let bodies: Arc<Mutex<Vec<String>>> = Arc::default();
    let seen = bodies.clone();
    let fetch = stub_fetch(vec![
        (
            TOKEN.to_string(),
            answer(json!({ "access_token": "tok", "expires_in": 3600 })),
        ),
        (
            format!("{BASE}/games"),
            Box::new(move |request: &FetchRequest| {
                let body = String::from_utf8(request.body.clone().unwrap_or_default()).unwrap();
                let rows = if body.contains("where id") {
                    json!([{ "id": 1020, "cover": { "image_id": "co1020" } }])
                } else {
                    json!([
                        {
                            "id": 7,
                            "cover": { "image_id": "co7" },
                            "external_games": [
                                { "uid": "620", "external_game_source": 1 },
                                { "uid": "something", "external_game_source": 5 }
                            ]
                        },
                        { "id": 8, "external_games": [{ "uid": "440", "category": 1 }] }
                    ])
                };
                seen.lock().push(body);
                (200, rows)
            }),
        ),
    ]);
    let mut settings = test_settings();
    settings.scrapers.igdb.client_id = "id".into();
    settings.scrapers.igdb.client_secret = "secret".into();
    let s = source();
    assert!(s.is_configured(&settings));
    let games = [
        art_game("steam", "620", ids(Some(620), None, None)),
        art_game("steam", "440", ids(Some(440), None, None)),
        art_game("gog", "1", ids(None, Some("1"), Some("1020"))),
        art_game("gog", "2", ids(None, Some("2"), None)),
    ];
    let token_calls = || fetch.calls().iter().filter(|c| *c == TOKEN).count();
    let found = s
        .candidates(&games, &[ArtKind::Cover], &settings)
        .await
        .unwrap();
    assert_eq!(token_calls(), 1);
    assert_eq!(bodies.lock().len(), 2);
    let mut keys: Vec<&String> = found.keys().collect();
    keys.sort();
    assert_eq!(keys, ["gog:1", "steam:620"]);
    let cover = &found["steam:620"][&ArtKind::Cover][0];
    assert_eq!(
        cover.url.as_deref(),
        Some("https://images.igdb.com/igdb/image/upload/t_cover_big_2x/co7.jpg")
    );
    assert_eq!((cover.width, cover.height), (Some(528), Some(704)));
    assert_eq!(cover.source, ArtSourceId::IgdbExternal);
    let url = found["gog:1"][&ArtKind::Cover][0].url.clone();
    assert!(url.unwrap().contains("co1020"));

    s.candidates(&games, &[ArtKind::Cover], &settings)
        .await
        .unwrap();
    assert_eq!(token_calls(), 1);
    assert!(s
        .candidates(&games, &[ArtKind::Hero], &settings)
        .await
        .unwrap()
        .is_empty());
}
