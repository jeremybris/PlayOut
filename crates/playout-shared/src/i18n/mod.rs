// <generated-mods> (keep this block; module list is generated)
pub mod core;
#[cfg(test)]
mod core_tests;
#[cfg(test)]
mod locales_tests;
// </generated-mods>

// PlayOut's translations, bound to the language files in assets/i18n/locales (see EXTRACTION.md for how code uses
// them and docs/TRANSLATING.md for how to add a language). Every locales/<code>/*.json is embedded at build time
// (include_dir, where the TS used import.meta.glob), so a new language folder or a new namespace file needs no code
// change: a folder with a _language.json is a language the Language setting offers. (build.rs has Cargo
// look at the folder, so that an added file is embedded too.)
//
// Code outside this folder normally uses the bound helpers instead: use_t() / t() from playout_ui::i18n in the UI,
// t_main() from playout_core::i18n in the backend.

use std::collections::HashSet;
use std::sync::{Arc, LazyLock};

use include_dir::{include_dir, Dir};
use indexmap::IndexMap;
use parking_lot::Mutex;
use serde_json::Value;

use self::core::{build_catalogs, create_translator_from, list_languages, Catalog};

pub use self::core::{
    interpolate, match_language, pick_language, placeholders, steam_language_code,
    LanguageCandidate, LanguageInfo, LanguageSource, PickedLanguage, Translate, TranslateVar,
    TranslateVars, SOURCE_LANGUAGE, STEAM_LANGUAGES,
};
pub use crate::translate_vars;

static LOCALES: Dir<'static> = include_dir!("$CARGO_MANIFEST_DIR/assets/i18n/locales");

/// './locales/*/*.json' -> parsed JSON, in path order: what the TS `import.meta.glob` produced.
static FILES: LazyLock<IndexMap<String, Value>> = LazyLock::new(|| {
    let mut found: Vec<(String, Value)> = Vec::new();
    for dir in LOCALES.dirs() {
        for file in dir.files() {
            let path = file.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let key = format!("./locales/{}", path.to_string_lossy().replace('\\', "/"));
            let bytes = file.contents();
            let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
            // PORT-NOTE: Vite failed the build on a malformed language file; here the file is left out and said.
            match serde_json::from_slice::<Value>(bytes) {
                Ok(data) => found.push((key, data)),
                Err(err) => tracing::warn!("[i18n] {key} is not valid JSON: {err}"),
            }
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found.into_iter().collect()
});

static CATALOGS: LazyLock<IndexMap<String, Catalog>> = LazyLock::new(|| build_catalogs(&FILES));

/// The embedded language files by path ("./locales/es/app.json" -> its JSON).
pub fn locale_files() -> &'static IndexMap<String, Value> {
    &FILES
}

/// Every language PlayOut has, English first: what Settings > System > Language lists.
pub fn languages() -> Vec<LanguageInfo> {
    list_languages(&CATALOGS)
}

/// The codes of every language PlayOut has.
pub fn language_codes() -> Vec<String> {
    languages().into_iter().map(|l| l.code).collect()
}

/// One language's description, or None when PlayOut does not have it.
pub fn language_info(code: &str) -> Option<LanguageInfo> {
    CATALOGS.get(code).map(|c| c.info.clone())
}

/// The language to show for a saved setting: the code itself when PlayOut has it, else its closest match ("es-MX"
/// -> "es"), else English. '' (not chosen yet) is English too.
pub fn resolve_language(code: Option<&str>) -> String {
    code.filter(|c| !c.is_empty())
        .and_then(|c| match_language(c, &language_codes()))
        .filter(|c| !c.is_empty())
        .unwrap_or_else(|| SOURCE_LANGUAGE.to_string())
}

/// The language `Intl`, `localeCompare` and `toLocaleTimeString` used without a `locale`: the one the system's own UI is
/// in (a BCP 47 tag).
pub fn system_locale() -> &'static str {
    static SYSTEM: LazyLock<String> =
        LazyLock::new(|| sys_locale::get_locale().unwrap_or_else(|| "en-US".to_string()));
    &SYSTEM
}

static WARNED: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

/// A key English does not have is a bug in the code: said once per key, in development (debug builds) only.
fn report_missing(key: &str) {
    if !cfg!(debug_assertions) {
        return;
    }
    if !WARNED.lock().insert(key.to_string()) {
        return;
    }
    tracing::warn!(
        "[i18n] missing key \"{key}\": add it to crates/playout-shared/assets/i18n/locales/en"
    );
}

/// A translator for `lang` (resolved like resolve_language), falling back to English, then to the key.
pub fn create_translator(lang: &str) -> Translate {
    create_translator_from(
        &CATALOGS,
        &resolve_language(Some(lang)),
        Some(Arc::new(report_missing)),
    )
}
