// Port of src/main/scrapers/store-sizes.test.ts. (Rate limiting is covered by http_tests.rs: store_sizes.rs's limiters
// do not wait in tests.)
use std::sync::Arc;

use futures::FutureExt;
use parking_lot::Mutex;
use serde_json::{json, Map, Value};
use url::Url;

use super::http::{set_fetch_for_tests, FetchRequest, FetchResponse, HttpError};
use super::store_sizes::{
    gog_install_size, gog_installer_bytes, same_game_key, steam_app_id_by_title,
    steam_install_bytes, steamcmd_install_size,
};

/// A depot as api.steamcmd.net lists it: a public manifest with its installed size as a string.
fn depot_with(size: f64, fields: Value) -> Value {
    let mut depot = json!({
        "manifests": {
            "public": {
                "gid": "7146186447519000000",
                "size": size.to_string(),
                "download": (size / 2.0).to_string()
            }
        }
    });
    let object = depot.as_object_mut().expect("an object");
    object.extend(fields.as_object().cloned().unwrap_or_default());
    depot
}

fn depot(size: f64) -> Value {
    depot_with(size, json!({}))
}

fn config(size: f64, config: Value) -> Value {
    depot_with(size, json!({ "config": config }))
}

fn bytes(depots: Value) -> Option<i64> {
    steam_install_bytes(depots.as_object())
}

/// Shaped like api.steamcmd.net/v1/info/620 (Portal 2): the content depot, a Windows binaries depot, Mac and Linux
/// binaries, per-language voice depots, the DLC depot, an optional depot and the shared redistributables.
fn portal_2_depots() -> Value {
    json!({
        "621": depot(11_200_000_000.0),
        "622": config(320_000_000.0, json!({ "oslist": "windows" })),
        "623": config(330_000_000.0, json!({ "oslist": "macos" })),
        "624": config(310_000_000.0, json!({ "oslist": "linux" })),
        "625": config(450_000_000.0, json!({ "language": "french" })),
        "626": config(460_000_000.0, json!({ "language": "german" })),
        "627": config(5_000_000.0, json!({ "language": "english" })),
        "629": depot_with(900_000_000.0, json!({ "dlcappid": "644" })),
        "630": depot_with(1_000_000_000.0, json!({ "optional": "1" })),
        "228988": { "depotfromapp": "228980", "sharedinstall": "1", "config": { "oslist": "windows" } },
        "228990": depot_with(102_000_000.0, json!({ "depotfromapp": "228980", "sharedinstall": "1" })),
        "branches": { "public": { "buildid": "18452730", "timeupdated": "1790187113" } },
        "baselanguages": "english",
        "workshopdepot": "620",
        "privatebranches": "1"
    })
}
const PORTAL_2_BYTES: i64 = 11_200_000_000 + 320_000_000 + 5_000_000;

/// The installed stub; dropping it puts the real transport back (`vi.unstubAllGlobals()`).
struct Stub {
    urls: Arc<Mutex<Vec<String>>>,
}

impl Stub {
    fn urls(&self) -> Vec<String> {
        self.urls.lock().clone()
    }
}

impl Drop for Stub {
    fn drop(&mut self) {
        set_fetch_for_tests(None);
    }
}

/// Routes by URL prefix; a string body is sent as it is, anything else as JSON.
fn stub_fetch(routes: Vec<(&'static str, u16, Value)>) -> Stub {
    let urls: Arc<Mutex<Vec<String>>> = Arc::default();
    let recorded = Arc::clone(&urls);
    set_fetch_for_tests(Some(Arc::new(move |request: FetchRequest| {
        recorded.lock().push(request.url.clone());
        let route = routes
            .iter()
            .find(|(prefix, _, _)| request.url.starts_with(prefix));
        let response = match route {
            None => FetchResponse {
                status: 404,
                body: b"not found".to_vec(),
                ..FetchResponse::default()
            },
            Some((_, status, body)) => FetchResponse {
                status: *status,
                headers: vec![("content-type".to_string(), "application/json".to_string())],
                body: match body {
                    Value::String(text) => text.clone().into_bytes(),
                    other => other.to_string().into_bytes(),
                },
                ..FetchResponse::default()
            },
        };
        async move { Ok(response) }.boxed()
    })));
    Stub { urls }
}

fn origin_and_path(url: &Url) -> String {
    format!("{}{}", url.origin().ascii_serialization(), url.path())
}

fn param(url: &Url, name: &str) -> Option<String> {
    url.query_pairs()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

fn is_http_error<T: std::fmt::Debug>(result: anyhow::Result<T>) -> bool {
    result.unwrap_err().downcast_ref::<HttpError>().is_some()
}

// --- steamInstallBytes ---

#[test]
fn adds_up_the_windows_english_base_game_depots_of_a_portal_2_like_app() {
    assert_eq!(bytes(portal_2_depots()), Some(PORTAL_2_BYTES));
}

#[test]
fn counts_a_depot_without_oslist_or_language_for_every_system() {
    assert_eq!(bytes(json!({ "1": depot(100.0) })), Some(100));
    assert_eq!(bytes(json!({ "1": config(100.0, json!({})) })), Some(100));
    assert_eq!(
        bytes(json!({ "1": config(100.0, json!({ "oslist": "", "language": "" })) })),
        Some(100)
    );
}

#[test]
fn keeps_depots_that_list_windows_among_other_systems() {
    assert_eq!(
        bytes(json!({
            "1": config(100.0, json!({ "oslist": "windows,macos,linux" })),
            "2": config(50.0, json!({ "oslist": "macos,linux" }))
        })),
        Some(100)
    );
}

#[test]
fn leaves_out_dlc_optional_shared_and_low_violence_depots() {
    assert_eq!(
        bytes(json!({
            "1": depot(1000.0),
            "2": depot_with(10.0, json!({ "dlcappid": "12345" })),
            "3": depot_with(20.0, json!({ "optional": "1" })),
            "4": depot_with(30.0, json!({ "sharedinstall": "1" })),
            "5": depot_with(40.0, json!({ "depotfromapp": "228980", "sharedinstall": "1" })),
            "6": config(50.0, json!({ "lowviolence": "1" }))
        })),
        Some(1000)
    );
}

#[test]
fn leaves_out_the_steam_decks_own_build() {
    // INDIKA (1373960), 2026-11-05: the game and its Deck build, about the same size.
    assert_eq!(
        bytes(json!({
            "1373961": depot(52_160_000_000.0),
            "1373962": config(52_130_000_000.0, json!({ "steamdeck": "1" }))
        })),
        Some(52_160_000_000)
    );
}

#[test]
fn counts_only_the_windows_depot_when_unmarked_depots_of_about_its_size_are_other_copies_of_the_game(
) {
    // Black Desert (582660), 2026-11-05: Steam installs 582661 (88.14 GiB); the eight unmarked depots are other
    // versions of the client, 62-97 GB each.
    let gb = 1e9;
    assert_eq!(
        bytes(json!({
            "582661": config(94.64 * gb, json!({ "oslist": "windows" })),
            "582662": depot(85.51 * gb),
            "582663": depot(62.23 * gb),
            "582664": depot(62.19 * gb),
            "582665": depot(87.06 * gb),
            "582666": depot(92.48 * gb),
            "582667": depot(96.77 * gb),
            "582668": depot(86.39 * gb),
            "582669": depot(94.89 * gb),
            "228985": depot_with(1.0, json!({ "config": { "oslist": "windows" }, "sharedinstall": "1" }))
        })),
        Some(94_640_000_000)
    );
}

#[test]
fn keeps_unmarked_content_depots_much_larger_than_a_small_windows_program_depot() {
    // Call of Duty: Modern Warfare Remastered - Multiplayer (393100), 2026-11-05.
    let gb = 2f64.powi(30);
    assert_eq!(
        bytes(json!({
            "393101": config(0.03 * gb, json!({ "oslist": "windows" })),
            "393102": depot(19.6 * gb),
            "393103": depot(4.6 * gb),
            "393104": config(1.73 * gb, json!({ "language": "english" })),
            "393105": config(1.74 * gb, json!({ "language": "french" })),
            "393117": depot(34.93 * gb)
        })),
        // Whole bytes: see the PORT-NOTE in steam_install_bytes.
        Some(((0.03 + 19.6 + 4.6 + 1.73 + 34.93) * gb).round() as i64)
    );
}

#[test]
fn keeps_a_single_unmarked_content_depot_and_unmarked_parts_of_mixed_sizes() {
    assert_eq!(
        bytes(json!({
            "1": config(80.0, json!({ "oslist": "windows" })),
            "2": depot(90.0)
        })),
        Some(170)
    );
    assert_eq!(
        bytes(json!({
            "1": config(80.0, json!({ "oslist": "windows" })),
            "2": depot(90.0),
            "3": depot(5.0)
        })),
        Some(175)
    );
}

#[test]
fn is_undefined_when_a_windows_english_depot_is_borrowed_from_another_app() {
    // The borrowed content lists no size here: the sum would be a fraction of the install.
    assert_eq!(
        bytes(json!({
            "1": depot(1000.0),
            "2": depot_with(40.0, json!({ "depotfromapp": "228980" }))
        })),
        None
    );
    assert_eq!(
        bytes(json!({
            "1": depot(1000.0),
            "2": { "depotfromapp": "228980", "config": { "oslist": "windows", "language": "english" } }
        })),
        None
    );
}

#[test]
fn still_counts_a_game_whose_only_borrowed_depots_are_shared_redistributables() {
    assert_eq!(
        bytes(json!({
            "1": depot(1000.0),
            "2": { "depotfromapp": "228980", "sharedinstall": "1", "config": { "oslist": "windows" } }
        })),
        Some(1000)
    );
}

#[test]
fn ignores_a_borrowed_depot_that_a_windows_english_install_would_not_get_anyway() {
    let borrowed = |fields: Value| {
        let mut depot = depot_with(10.0, fields);
        depot["depotfromapp"] = json!("9");
        depot
    };
    assert_eq!(
        bytes(json!({
            "1": depot(1000.0),
            "2": borrowed(json!({ "config": { "oslist": "linux" } })),
            "3": borrowed(json!({ "config": { "language": "german" } })),
            "4": borrowed(json!({ "dlcappid": "12" })),
            "5": borrowed(json!({ "optional": "1" })),
            "6": borrowed(json!({ "config": { "lowviolence": "1" } }))
        })),
        Some(1000)
    );
}

#[test]
fn keeps_depots_whose_flags_are_explicitly_off() {
    assert_eq!(
        bytes(json!({
            "1": depot_with(
                1000.0,
                json!({ "optional": "0", "sharedinstall": "0", "config": { "lowviolence": "0" } })
            )
        })),
        Some(1000)
    );
}

#[test]
fn takes_only_english_among_language_depots() {
    assert_eq!(
        bytes(json!({
            "1": depot(1000.0),
            "2": config(200.0, json!({ "language": "english" })),
            "3": config(300.0, json!({ "language": "japanese" })),
            "4": config(400.0, json!({ "language": "schinese" }))
        })),
        Some(1200)
    );
}

#[test]
fn prefers_the_64_bit_depots_over_the_32_bit_ones_when_a_game_ships_both() {
    assert_eq!(
        bytes(json!({
            "1": depot(5000.0),
            "2": config(300.0, json!({ "oslist": "windows", "osarch": "32" })),
            "3": config(400.0, json!({ "oslist": "windows", "osarch": "64" }))
        })),
        Some(5400)
    );
}

#[test]
fn keeps_a_32_bit_depot_when_there_is_no_64_bit_one() {
    assert_eq!(
        bytes(json!({
            "1": depot(5000.0),
            "2": config(300.0, json!({ "oslist": "windows", "osarch": "32" }))
        })),
        Some(5300)
    );
}

#[test]
fn does_not_let_a_mac_64_bit_depot_drop_the_windows_32_bit_one() {
    assert_eq!(
        bytes(json!({
            "1": config(300.0, json!({ "oslist": "windows", "osarch": "32" })),
            "2": config(400.0, json!({ "oslist": "macos", "osarch": "64" }))
        })),
        Some(300)
    );
}

#[test]
fn skips_depots_without_a_usable_public_manifest_size() {
    assert_eq!(
        bytes(json!({
            "1": depot(1000.0),
            "2": { "manifests": { "public": "7146186447519000000" } },
            "3": { "manifests": {} },
            "4": {},
            "5": depot(0.0),
            "6": { "manifests": { "public": { "gid": "1", "size": "lots" } } },
            "7": "not a depot",
            "8": null
        })),
        Some(1000)
    );
    // A number instead of a string is read too.
    assert_eq!(
        bytes(json!({ "1": { "manifests": { "public": { "size": 2048 } } } })),
        Some(2048)
    );
}

#[test]
fn ignores_keys_that_are_not_depot_ids() {
    assert_eq!(
        bytes(json!({ "branches": depot(1000.0), "12a": depot(5.0), "1": depot(7.0) })),
        Some(7)
    );
}

#[test]
fn is_undefined_when_no_depot_qualifies() {
    assert_eq!(steam_install_bytes(None), None);
    assert_eq!(steam_install_bytes(Some(&Map::new())), None);
    assert_eq!(
        bytes(json!({
            "1": config(100.0, json!({ "oslist": "linux" })),
            "2": depot_with(100.0, json!({ "dlcappid": "9" })),
            "branches": {}
        })),
        None
    );
}

// --- steamcmdInstallSize ---

const INFO: &str = "https://api.steamcmd.net/v1/info/620";

#[tokio::test]
async fn reads_the_depots_of_the_requested_app() {
    let stub = stub_fetch(vec![(
        INFO,
        200,
        json!({
            "status": "success",
            "data": {
                "620": {
                    "_change_number": 1,
                    "common": { "name": "Portal 2" },
                    "depots": portal_2_depots()
                }
            }
        }),
    )]);
    assert_eq!(
        steamcmd_install_size(620).await.unwrap(),
        Some(PORTAL_2_BYTES)
    );
    assert_eq!(stub.urls(), [INFO]);
}

#[tokio::test]
async fn is_undefined_when_the_service_has_no_such_app_or_no_depots() {
    for data in [
        json!({ "620": {} }),
        json!({}),
        // Another app's depots are not this app's.
        json!({ "440": { "depots": portal_2_depots() } }),
    ] {
        let _stub = stub_fetch(vec![(
            INFO,
            200,
            json!({ "status": "success", "data": data }),
        )]);
        assert_eq!(steamcmd_install_size(620).await.unwrap(), None);
    }
}

#[tokio::test]
async fn throws_when_the_service_fails() {
    for (status, body) in [(403, "forbidden"), (200, "<html>not json</html>")] {
        let _stub = stub_fetch(vec![(INFO, status, json!(body))]);
        assert!(is_http_error(steamcmd_install_size(620).await));
    }
}

#[tokio::test]
async fn throws_when_the_service_answers_with_its_failed_envelope_or_no_status() {
    for (body, message) in [
        (json!({ "status": "failed", "data": {} }), "failed"),
        // Depots alongside a non-success status are not trusted either.
        (
            json!({ "status": "failed", "data": { "620": { "depots": portal_2_depots() } } }),
            "failed",
        ),
        (
            json!({ "data": { "620": { "depots": portal_2_depots() } } }),
            "no answer",
        ),
    ] {
        let _stub = stub_fetch(vec![(INFO, 200, body)]);
        let err = steamcmd_install_size(620).await.unwrap_err();
        assert!(err.to_string().contains(message), "{err}");
    }
}

// --- gogInstallerBytes ---

/// An installer entry as api.gog.com/products/{id}?expand=downloads lists it.
fn installer(os: &str, language: &str, total_size: Value) -> Value {
    json!({
        "id": format!("installer_{os}_{language}"),
        "name": "The Witcher 3: Wild Hunt - Game of the Year Edition",
        "os": os,
        "language": language,
        "language_full": language,
        "version": "4.04",
        "total_size": total_size,
        "files": [{
            "id": format!("{os}_{language}_1"),
            "size": total_size,
            "downlink": "https://api.gog.com/x"
        }]
    })
}

fn installer_bytes(installers: Vec<Value>) -> Option<i64> {
    gog_installer_bytes(Some(&json!({ "downloads": { "installers": installers } })))
}

#[test]
fn takes_the_english_windows_installer_when_there_is_a_choice() {
    assert_eq!(
        installer_bytes(vec![
            installer("windows", "fr", json!(51_000_000_000i64)),
            installer("mac", "en", json!(40_000_000_000i64)),
            installer("windows", "en", json!(50_000_000_000i64)),
            installer("linux", "en", json!(39_000_000_000i64)),
        ]),
        Some(50_000_000_000)
    );
}

#[test]
fn falls_back_to_the_first_windows_installer_without_an_english_one() {
    assert_eq!(
        installer_bytes(vec![
            installer("mac", "en", json!(3)),
            installer("windows", "de", json!(20)),
            installer("windows", "fr", json!(30)),
        ]),
        Some(20)
    );
}

#[test]
fn ignores_installers_without_a_positive_numeric_size() {
    assert_eq!(
        installer_bytes(vec![
            installer("windows", "en", json!(0)),
            installer("windows", "en", json!("123")),
            installer("windows", "de", json!(77)),
        ]),
        Some(77)
    );
}

#[test]
fn is_undefined_when_gog_lists_no_windows_installer() {
    assert_eq!(gog_installer_bytes(None), None);
    assert_eq!(gog_installer_bytes(Some(&Value::Null)), None);
    assert_eq!(gog_installer_bytes(Some(&json!({}))), None);
    assert_eq!(gog_installer_bytes(Some(&json!({ "downloads": {} }))), None);
    assert_eq!(installer_bytes(vec![]), None);
    assert_eq!(
        installer_bytes(vec![installer("mac", "en", json!(5))]),
        None
    );
}

// --- gogInstallSize ---

const PRODUCT: &str = "https://api.gog.com/products/1207664663";

#[tokio::test]
async fn asks_for_the_product_with_its_downloads_and_returns_the_installer_size() {
    let stub = stub_fetch(vec![(
        PRODUCT,
        200,
        json!({
            "id": 1207664663,
            "title": "The Witcher 3: Wild Hunt - Game of the Year Edition",
            "downloads": {
                "installers": [
                    installer("windows", "pl", json!(52_000)),
                    installer("windows", "en", json!(50_000))
                ]
            }
        }),
    )]);
    assert_eq!(gog_install_size("1207664663").await.unwrap(), Some(50_000));
    let urls = stub.urls();
    assert_eq!(urls.len(), 1);
    let url = Url::parse(&urls[0]).unwrap();
    assert_eq!(origin_and_path(&url), PRODUCT);
    assert_eq!(param(&url, "expand").as_deref(), Some("downloads"));
}

#[tokio::test]
async fn is_undefined_for_a_product_gog_no_longer_has_404_without_throwing() {
    let _stub = stub_fetch(vec![(PRODUCT, 404, json!({ "error": "not_found" }))]);
    assert_eq!(gog_install_size("1207664663").await.unwrap(), None);
}

#[tokio::test]
async fn is_undefined_when_the_product_lists_no_installer() {
    let _stub = stub_fetch(vec![(
        PRODUCT,
        200,
        json!({ "id": 1207664663, "downloads": { "installers": [] } }),
    )]);
    assert_eq!(gog_install_size("1207664663").await.unwrap(), None);
}

#[tokio::test]
async fn does_not_ask_gog_about_an_id_that_is_not_a_product_number() {
    let stub = stub_fetch(vec![]);
    assert_eq!(gog_install_size("").await.unwrap(), None);
    assert_eq!(gog_install_size("witcher3").await.unwrap(), None);
    assert_eq!(gog_install_size("12/../34").await.unwrap(), None);
    assert!(stub.urls().is_empty());
}

#[tokio::test]
async fn throws_on_other_failures_so_the_caller_can_retry_later() {
    let _stub = stub_fetch(vec![(PRODUCT, 403, json!("forbidden"))]);
    let err = gog_install_size("1207664663").await.unwrap_err();
    let http = err.downcast_ref::<HttpError>().expect("an HttpError");
    assert_eq!(http.status, 403);
}

// --- sameGameKey ---

#[test]
fn drops_the_tm_sign() {
    assert_eq!(
        same_game_key("DOOM Eternal™"),
        same_game_key("Doom Eternal")
    );
    assert_eq!(same_game_key("DOOM Eternal™"), "doom eternal");
    assert_eq!(same_game_key("Halo™®© Infinite"), "halo infinite");
    assert_eq!(
        same_game_key("Assassin’s Creed™ Odyssey"),
        same_game_key("Assassin’s Creed Odyssey")
    );
}

#[test]
fn ignores_r_and_c_signs_case_accents_and_punctuation() {
    assert_eq!(same_game_key("DOOM Eternal"), same_game_key("Doom Eternal"));
    assert_eq!(
        same_game_key("The Witcher® 3: Wild Hunt"),
        "the witcher 3 wild hunt"
    );
    assert_eq!(same_game_key("Pokémon Café"), "pokemon cafe");
    assert_eq!(
        same_game_key("Half-Life: Alyx"),
        same_game_key("Half Life Alyx")
    );
    assert_eq!(same_game_key("  S.T.A.L.K.E.R.  "), "s t a l k e r");
    assert_eq!(
        same_game_key("Tom Clancy’s The Division©"),
        same_game_key("Tom Clancy's The Division")
    );
}

#[test]
fn reads_ampersand_as_and() {
    assert_eq!(
        same_game_key("Ratchet & Clank"),
        same_game_key("Ratchet and Clank")
    );
    assert_eq!(same_game_key("Ratchet&Clank"), "ratchet and clank");
}

#[test]
fn keeps_sequels_and_longer_names_apart() {
    assert_ne!(same_game_key("Hades"), same_game_key("Hades II"));
    assert_ne!(same_game_key("Portal"), same_game_key("Portal 2"));
    assert_ne!(
        same_game_key("Celeste"),
        same_game_key("Celeste Soundtrack")
    );
}

#[test]
fn keeps_letters_of_other_scripts() {
    assert_ne!(same_game_key("ファイナルファンタジー"), "");
}

#[test]
fn is_empty_for_a_title_of_only_symbols() {
    assert_eq!(same_game_key("®©"), "");
    assert_eq!(same_game_key(" - : "), "");
    assert_eq!(same_game_key("   "), "");
}

#[test]
fn is_empty_for_a_lone_tm_sign() {
    assert_eq!(same_game_key("™"), "");
}

// --- steamAppIdByTitle ---

const SEARCH: &str = "https://store.steampowered.com/api/storesearch/";

fn hades_results() -> Value {
    json!({
        "total": 3,
        "items": [
            { "type": "app", "name": "Hades II", "id": 1145350 },
            { "type": "app", "name": "Hades", "id": 1145360 },
            { "type": "app", "name": "Hades Original Soundtrack", "id": 1306880 }
        ]
    })
}

/// The app found for a title when the store answers with `body`.
async fn found(body: Value, title: &str) -> Option<i64> {
    let _stub = stub_fetch(vec![(SEARCH, 200, body)]);
    steam_app_id_by_title(title).await.unwrap()
}

#[tokio::test]
async fn searches_the_store_in_english_and_returns_the_app_with_exactly_that_title() {
    let stub = stub_fetch(vec![(SEARCH, 200, hades_results())]);
    assert_eq!(steam_app_id_by_title("Hades").await.unwrap(), Some(1145360));
    let urls = stub.urls();
    assert_eq!(urls.len(), 1);
    let url = Url::parse(&urls[0]).unwrap();
    assert_eq!(origin_and_path(&url), SEARCH);
    assert_eq!(param(&url, "term").as_deref(), Some("Hades"));
    assert_eq!(param(&url, "l").as_deref(), Some("english"));
    assert_eq!(param(&url, "cc").as_deref(), Some("US"));
}

#[tokio::test]
async fn does_not_take_a_sequel_or_a_longer_name_for_the_game() {
    assert_eq!(found(hades_results(), "Hades II").await, Some(1145350));
    let sequel = json!({ "items": [{ "type": "app", "name": "Hades II", "id": 1145350 }] });
    assert_eq!(found(sequel, "Hades").await, None);
    assert_eq!(
        found(hades_results(), "Hades: Battle Out of Hell").await,
        None
    );
}

#[tokio::test]
async fn matches_across_r_signs_and_case() {
    let body = json!({
        "items": [{ "type": "app", "name": "The Witcher 3: Wild Hunt", "id": 292030 }]
    });
    assert_eq!(found(body, "THE WITCHER® 3: WILD HUNT").await, Some(292030));
}

#[tokio::test]
async fn matches_across_the_tm_sign() {
    let body = json!({ "items": [{ "type": "app", "name": "DOOM Eternal", "id": 782330 }] });
    assert_eq!(found(body, "Doom Eternal™").await, Some(782330));
}

#[tokio::test]
async fn is_undefined_when_two_apps_have_exactly_that_title_a_remake_and_its_original() {
    let two = json!({
        "items": [
            { "type": "app", "name": "Dead Space", "id": 17470 },
            { "type": "app", "name": "Dead Space™", "id": 1693980 },
            { "type": "app", "name": "Dead Space 2", "id": 47780 }
        ]
    });
    assert_eq!(found(two, "Dead Space").await, None);
    // A bundle of the same name does not make it ambiguous.
    let bundle = json!({
        "items": [
            { "type": "bundle", "name": "Dead Space", "id": 1 },
            { "type": "app", "name": "Dead Space", "id": 17470 }
        ]
    });
    assert_eq!(found(bundle, "Dead Space").await, Some(17470));
}

#[tokio::test]
async fn only_counts_apps_not_bundles_or_packages() {
    let body = json!({
        "items": [
            { "type": "sub", "name": "Hades", "id": 1 },
            { "type": "bundle", "name": "Hades", "id": 2 },
            { "type": "app", "name": "Hades" },
            { "type": "app", "name": "Hades", "id": 1145360 }
        ]
    });
    assert_eq!(found(body, "Hades").await, Some(1145360));
}

#[tokio::test]
async fn is_undefined_when_steam_finds_nothing() {
    let empty = json!({ "total": 0, "items": [] });
    assert_eq!(found(empty, "Some Epic Exclusive").await, None);
    assert_eq!(found(json!({}), "Some Epic Exclusive").await, None);
}

#[tokio::test]
async fn does_not_search_for_a_title_that_reduces_to_nothing() {
    let stub = stub_fetch(vec![]);
    assert_eq!(steam_app_id_by_title("®").await.unwrap(), None);
    assert_eq!(steam_app_id_by_title(" : ").await.unwrap(), None);
    assert_eq!(steam_app_id_by_title("").await.unwrap(), None);
    assert!(stub.urls().is_empty());
}

#[tokio::test]
async fn throws_when_the_store_fails() {
    let _stub = stub_fetch(vec![(SEARCH, 403, json!("forbidden"))]);
    assert!(is_http_error(steam_app_id_by_title("Hades").await));
}
