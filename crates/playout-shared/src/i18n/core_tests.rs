use std::sync::Arc;

use indexmap::IndexMap;
use parking_lot::Mutex;
use serde_json::{json, Value};

use super::core::{
    build_catalogs, create_translator_from, interpolate, list_languages, match_language,
    parse_locale_path, pick_language, placeholders, plural_keys, steam_language_code, Catalog,
    LanguageCandidate, LanguageSource, LocalePath, MissingKeyReporter, PickedLanguage,
};
use crate::translate_vars;

fn files() -> IndexMap<String, Value> {
    let mut files = IndexMap::new();
    let mut add = |path: &str, data: Value| {
        files.insert(path.to_string(), data);
    };
    add(
        "./locales/en/_language.json",
        json!({ "name": "English", "nativeName": "English" }),
    );
    add(
        "./locales/en/demo.json",
        json!({
            "hello": "Hello {name}",
            "nested": { "deep": "Deep" },
            "games_one": "{count} game",
            "games_other": "{count} games",
            "onlyEnglish": "Only English",
            "ignored": 7
        }),
    );
    add(
        "./locales/es/_language.json",
        json!({
            "code": "wrong",
            "name": "Spanish",
            "nativeName": "Español",
            "machineTranslated": true
        }),
    );
    add(
        "./locales/es/demo.json",
        json!({
            "hello": "Hola {name}",
            "games_one": "{count} juego",
            "games_other": "{count} juegos"
        }),
    );
    add(
        "./locales/de/_language.json",
        json!({ "name": "German", "nativeName": "Deutsch" }),
    );
    // A folder without _language.json is not offered.
    add(
        "./locales/fr/demo.json",
        json!({ "hello": "Bonjour {name}" }),
    );
    files
}

fn catalogs() -> IndexMap<String, Catalog> {
    build_catalogs(&files())
}

#[test]
fn reads_languages_from_folders_that_have_language_json_english_first() {
    let catalogs = catalogs();
    let codes: Vec<String> = list_languages(&catalogs)
        .into_iter()
        .map(|l| l.code)
        .collect();
    assert_eq!(codes, vec!["en", "de", "es"]);
    let es = &catalogs.get("es").unwrap().info;
    // The folder name wins over a copied code.
    assert_eq!(es.code, "es");
    assert_eq!(es.native_name, "Español");
    assert!(es.machine_translated);
    assert!(!catalogs.get("de").unwrap().info.machine_translated);
}

#[test]
fn flattens_namespaces_and_nested_objects_to_dotted_keys_ignoring_non_strings() {
    let catalogs = catalogs();
    let en = &catalogs.get("en").unwrap().messages;
    assert_eq!(en.get("demo.nested.deep").map(String::as_str), Some("Deep"));
    assert!(!en.contains_key("demo.ignored"));
}

#[test]
fn translates_falls_back_to_english_then_to_the_key_reported() {
    let catalogs = catalogs();
    let calls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let missing: MissingKeyReporter = {
        let calls = calls.clone();
        Arc::new(move |key: &str| calls.lock().push(key.to_string()))
    };
    let t = create_translator_from(&catalogs, "es", Some(missing));
    assert_eq!(
        t("demo.hello", Some(&translate_vars! { "name" => "Ana" })),
        "Hola Ana"
    );
    assert_eq!(t("demo.onlyEnglish", None), "Only English");
    assert!(calls.lock().is_empty());
    assert_eq!(t("demo.nope", None), "demo.nope");
    assert_eq!(*calls.lock(), vec!["demo.nope".to_string()]);
}

#[test]
fn picks_plural_forms_with_intl_plural_rules() {
    let catalogs = catalogs();
    let en = create_translator_from(&catalogs, "en", None);
    assert_eq!(
        en("demo.games", Some(&translate_vars! { "count" => 1 })),
        "1 game"
    );
    assert_eq!(
        en("demo.games", Some(&translate_vars! { "count" => 3 })),
        "3 games"
    );
    let es = create_translator_from(&catalogs, "es", None);
    assert_eq!(
        es("demo.games", Some(&translate_vars! { "count" => 1 })),
        "1 juego"
    );
    assert_eq!(
        es("demo.games", Some(&translate_vars! { "count" => 0 })),
        "0 juegos"
    );
    // German has no strings: English plural forms.
    let de = create_translator_from(&catalogs, "de", None);
    assert_eq!(
        de("demo.games", Some(&translate_vars! { "count" => 2 })),
        "2 games"
    );
}

#[test]
fn fills_placeholders_and_leaves_unknown_ones_visible() {
    assert_eq!(
        interpolate("{a} and {b}", Some(&translate_vars! { "a" => 1 })),
        "1 and {b}"
    );
    assert_eq!(placeholders("{a} and {b}"), vec!["a", "b"]);
}

#[test]
fn parses_locale_paths() {
    assert_eq!(
        parse_locale_path("./locales/pt-BR/library.json"),
        Some(LocalePath {
            lang: "pt-BR".to_string(),
            namespace: "library".to_string()
        })
    );
    assert_eq!(
        parse_locale_path("C:\\x\\locales\\es\\a.json"),
        Some(LocalePath {
            lang: "es".to_string(),
            namespace: "a".to_string()
        })
    );
    assert_eq!(parse_locale_path("./other/en/a.json"), None);
}

#[test]
fn matches_a_wanted_language_to_the_closest_available_one() {
    let available = ["en", "es", "pt-BR"];
    assert_eq!(match_language("es-MX", &available).as_deref(), Some("es"));
    assert_eq!(match_language("es_419", &available).as_deref(), Some("es"));
    assert_eq!(
        match_language("PT-br", &available).as_deref(),
        Some("pt-BR")
    );
    assert_eq!(match_language("pt", &available).as_deref(), Some("pt-BR"));
    assert_eq!(match_language("fr-FR", &available), None);
    assert_eq!(match_language("", &available), None);
}

#[test]
fn maps_steams_language_names() {
    assert_eq!(steam_language_code(Some("spanish")).as_deref(), Some("es"));
    assert_eq!(
        steam_language_code(Some("latam")).as_deref(),
        Some("es-419")
    );
    assert_eq!(
        steam_language_code(Some(" SChinese ")).as_deref(),
        Some("zh-CN")
    );
    assert_eq!(steam_language_code(Some("koreana")).as_deref(), Some("ko"));
    assert_eq!(steam_language_code(Some("klingon")), None);
    assert_eq!(steam_language_code(None), None);
}

#[test]
fn picks_the_first_candidate_playout_has_else_english() {
    let available = ["en", "es"];
    let candidate = |source: LanguageSource, codes: &[&str]| LanguageCandidate {
        source,
        codes: codes.iter().map(|c| c.to_string()).collect(),
    };
    assert_eq!(
        pick_language(
            &[
                candidate(LanguageSource::Steam, &["fr"]),
                candidate(LanguageSource::Windows, &["de-DE", "es-MX"]),
            ],
            &available
        ),
        PickedLanguage {
            code: "es".to_string(),
            source: LanguageSource::Windows
        }
    );
    assert_eq!(
        pick_language(
            &[
                candidate(LanguageSource::Steam, &["es-419"]),
                candidate(LanguageSource::Windows, &["en-US"]),
            ],
            &available
        ),
        PickedLanguage {
            code: "es".to_string(),
            source: LanguageSource::Steam
        }
    );
    assert_eq!(
        pick_language(&[candidate(LanguageSource::Windows, &["ja"])], &available),
        PickedLanguage {
            code: "en".to_string(),
            source: LanguageSource::Default
        }
    );
}

// Not in the TS file: Intl.PluralRules became a hand-written CLDR table (see the PORT-NOTE on plural_category), so
// the table gets its own check against values Intl.PluralRules gives.
#[test]
fn plural_rules_match_intl_plural_rules() {
    let first = |lang: &str, count: f64| plural_keys(lang, "k", count)[0].clone();
    assert_eq!(plural_keys("en", "k", 1.0), vec!["k_one", "k_other", "k"]);
    assert_eq!(plural_keys("en", "k", 2.0), vec!["k_other", "k"]);
    assert_eq!(first("en", 1.5), "k_other");
    assert_eq!(first("fr", 0.0), "k_one");
    assert_eq!(first("fr", 1.5), "k_one");
    assert_eq!(first("fr", 2.0), "k_other");
    assert_eq!(first("pt-BR", 0.0), "k_one");
    assert_eq!(first("pt-PT", 0.0), "k_other");
    assert_eq!(first("ja", 1.0), "k_other");
    assert_eq!(first("zh-CN", 1.0), "k_other");
    for (count, category) in [
        (1.0, "one"),
        (21.0, "one"),
        (2.0, "few"),
        (24.0, "few"),
        (5.0, "many"),
        (11.0, "many"),
        (112.0, "many"),
        (1.5, "other"),
    ] {
        assert_eq!(first("ru", count), format!("k_{category}"), "ru {count}");
    }
    for (count, category) in [
        (1.0, "one"),
        (2.0, "few"),
        (5.0, "many"),
        (12.0, "many"),
        (22.0, "few"),
        (1.5, "other"),
    ] {
        assert_eq!(first("pl", count), format!("k_{category}"), "pl {count}");
    }
    for (count, category) in [
        (0.0, "zero"),
        (1.0, "one"),
        (2.0, "two"),
        (5.0, "few"),
        (11.0, "many"),
        (100.0, "other"),
    ] {
        assert_eq!(first("ar", count), format!("k_{category}"), "ar {count}");
    }
    assert_eq!(first("cs", 3.0), "k_few");
    assert_eq!(first("cs", 1.5), "k_many");
    assert_eq!(first("es", 1_000_000.0), "k_many");
    // Written with at most three fraction digits, halves up: 1.0005 is "1.001", 1.0004 and 0.9995 are "1".
    assert_eq!(first("en", 1.0005), "k_other");
    assert_eq!(first("en", 1.0004), "k_one");
    assert_eq!(first("en", 0.9995), "k_one");
    assert_eq!(first("en", 0.9994), "k_other");
    for (lang, count, category) in [
        ("kok", 0.5, "one"),
        ("csw", 0.0, "one"),
        ("blo", 0.0, "zero"),
        ("cv", 0.0, "zero"),
        ("lld", 1_000_000.0, "many"),
        ("scn", 1_000_000.0, "many"),
        ("sgs", 2.0, "two"),
        ("sgs", 22.0, "few"),
        ("sgs", 1.5, "many"),
    ] {
        assert_eq!(
            first(lang, count),
            format!("k_{category}"),
            "{lang} {count}"
        );
    }
    // An unknown folder name: English rules.
    assert_eq!(first("tlh", 1.0), "k_one");
    assert_eq!(first("en", f64::NAN), "k_other");
}

// Not in the TS file: String(number) is hand-written here.
#[test]
fn interpolates_numbers_as_javascript_writes_them() {
    assert_eq!(
        interpolate(
            "{a} {b} {c} {d}",
            Some(&translate_vars! { "a" => 3.0, "b" => 1.5, "c" => -0.0, "d" => 1e21 })
        ),
        "3 1.5 0 1e+21"
    );
}

// Not in the TS file: String.prototype.trim is hand-written here (the BOM is white space, U+0085 is not).
#[test]
fn trims_as_javascript_does() {
    let available = ["en", "es"];
    assert_eq!(
        match_language("\u{feff}\u{a0}es ", &available).as_deref(),
        Some("es")
    );
    assert_eq!(match_language("\u{85}es", &available), None);
}
