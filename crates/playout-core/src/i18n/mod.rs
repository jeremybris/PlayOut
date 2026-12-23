// <generated-mods> (keep this block; module list is generated)
#[cfg(test)]
mod index_tests;
// </generated-mods>
// PlayOut's language on the main side (playout_shared::i18n, docs/TRANSLATING.md): t_main() translates the text
// main shows or sends (notices, toasts, dialogs, tray menu) into the saved language (settings.system.language), and
// the first start picks that language from Steam's or Windows' own.

use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use parking_lot::RwLock;
use playout_shared::api::Unsubscribe;
use playout_shared::i18n::{
    create_translator, language_codes, pick_language, resolve_language, steam_language_code,
    LanguageCandidate, LanguageSource, PickedLanguage, Translate, TranslateVars,
};
use playout_shared::types::{Settings, SettingsPatch, SystemSettingsPatch};

use crate::home_button::io::{create_real_io, reg_query, RegData, RunCommand, RunCommandOptions};
use crate::host::host;
use crate::logger::{create_logger, Logger};

/// A listener of [`on_main_language_change`].
type LanguageListener = Arc<dyn Fn(&str) + Send + Sync>;

struct MainLanguage {
    language: String,
    translate: Translate,
    listeners: Vec<(u64, LanguageListener)>,
    next_listener_id: u64,
}

/// The language before setup_language runs (English), and its translator.
static INITIAL: LazyLock<(String, Translate)> = LazyLock::new(|| {
    let language = resolve_language(Some(""));
    let translate = create_translator(&language);
    (language, translate)
});

fn initial_state() -> Arc<RwLock<MainLanguage>> {
    let (language, translate) = &*INITIAL;
    Arc::new(RwLock::new(MainLanguage {
        language: language.clone(),
        translate: translate.clone(),
        listeners: Vec::new(),
        next_listener_id: 0,
    }))
}

/// The program's one main language.
#[cfg(not(test))]
fn state() -> Arc<RwLock<MainLanguage>> {
    static STATE: LazyLock<Arc<RwLock<MainLanguage>>> = LazyLock::new(initial_state);
    STATE.clone()
}

// PORT-NOTE: vitest gave every test file its own copy of this module; Rust's tests share one process. In this
// crate's tests each thread (so each test) has its own main language, or a test that switches to Spanish would
// change the messages that tests running beside it compare. A test's other threads see English.
#[cfg(test)]
fn state() -> Arc<RwLock<MainLanguage>> {
    thread_local! {
        static STATE: Arc<RwLock<MainLanguage>> = initial_state();
    }
    STATE.with(Arc::clone)
}

/// Translate into the saved language (English until setup_language runs). Keys and {vars} as in the UI's t().
pub fn t_main(key: &str, vars: Option<&TranslateVars>) -> String {
    // The translator is called outside the lock: it may report a missing key through the logger.
    let translate = state().read().translate.clone();
    translate(key, vars)
}

/// The language t_main() uses now (a code PlayOut has).
pub fn main_language() -> String {
    state().read().language.clone()
}

/// Call `listener` with the new language whenever it changes, for text main built once and keeps (the tray menu,
/// a window title): rebuild it there. Returns the unsubscribe.
pub fn on_main_language_change(listener: impl Fn(&str) + Send + Sync + 'static) -> Unsubscribe {
    let state = state();
    let id = {
        let mut state = state.write();
        let id = state.next_listener_id;
        state.next_listener_id += 1;
        state.listeners.push((id, Arc::new(listener)));
        id
    };
    Box::new(move || {
        let removed = {
            let mut state = state.write();
            let at = state.listeners.iter().position(|(other, _)| *other == id);
            at.map(|at| state.listeners.remove(at))
        };
        // Outside the lock: what the listener owned may use this module when it is dropped.
        drop(removed);
    })
}

/// Switch t_main() to `code` (resolved to a language PlayOut has). Exported for tests.
pub fn set_main_language(code: &str) {
    let next = resolve_language(Some(code));
    let state = state();
    {
        let mut state = state.write();
        if next == state.language {
            return;
        }
        state.language = next.clone();
        state.translate = create_translator(&next);
    }
    // Outside the lock: a listener may call t_main(), subscribe or unsubscribe. The list is read anew for each one,
    // as JavaScript walks a Set: a listener removed meanwhile is not called, one added meanwhile is.
    let mut last: Option<u64> = None;
    loop {
        let entry = state
            .read()
            .listeners
            .iter()
            .find(|(id, _)| last.is_none_or(|last| *id > last))
            .cloned();
        let Some((id, listener)) = entry else {
            break;
        };
        last = Some(id);
        listener(&next);
    }
}

const STEAM_KEY: &str = "HKCU\\Software\\Valve\\Steam";

/// Steam's interface language (Steam > Settings > Interface), as Steam names it ("spanish"); None without Steam.
/// `run` defaults to the real command runner.
pub async fn read_steam_language(run: Option<RunCommand>) -> anyhow::Result<Option<String>> {
    let run = run.unwrap_or_else(|| create_real_io().run());
    // reg.exe answers in a few milliseconds; the short timeout keeps a stuck one from holding up PlayOut's start.
    let with_timeout: RunCommand = Arc::new(move |file, args, _options| {
        run(
            file,
            args,
            Some(RunCommandOptions {
                timeout_ms: Some(3000),
            }),
        )
    });
    let value = reg_query(&with_timeout, STEAM_KEY, "Language").await?;
    Ok(match value.map(|v| v.data) {
        Some(RegData::Text(text)) if !text.is_empty() => Some(text),
        _ => None,
    })
}

/// Windows' display languages in the user's order, then the system UI's locale (from the same Windows setting).
async fn windows_languages() -> anyhow::Result<Vec<String>> {
    let host = host();
    let mut languages = host.preferred_system_languages();
    languages.push(host.locale());
    Ok(languages)
}

/// Where [`detect_language`] reads the candidates from.
#[async_trait]
pub trait DetectLanguageDeps: Send + Sync {
    async fn steam_language(&self) -> anyhow::Result<Option<String>>;
    async fn system_languages(&self) -> anyhow::Result<Vec<String>>;
    /// The languages PlayOut has; default (None): every locales folder.
    fn available(&self) -> Option<Vec<String>> {
        None
    }
}

/// The real sources: Steam's registry value and the system's languages.
struct RealDetectLanguageDeps;

#[async_trait]
impl DetectLanguageDeps for RealDetectLanguageDeps {
    async fn steam_language(&self) -> anyhow::Result<Option<String>> {
        // The registry is where Steam keeps it on Windows; elsewhere the system's languages decide.
        if cfg!(windows) {
            read_steam_language(None).await
        } else {
            Ok(None)
        }
    }

    async fn system_languages(&self) -> anyhow::Result<Vec<String>> {
        windows_languages().await
    }
}

/// The language a new install starts in: Steam's interface language when PlayOut has it, else the first of Windows'
/// languages it has (a region falls back to the bare language: es-MX -> es), else English.
pub async fn detect_language(
    deps: &dyn DetectLanguageDeps,
    log: Option<&Logger>,
) -> PickedLanguage {
    let steam_name = match deps.steam_language().await {
        Ok(name) => name,
        Err(err) => {
            if let Some(log) = log {
                log.warn(&format!("Steam language not read: {err}"));
            }
            None
        }
    };
    let steam = steam_language_code(steam_name.as_deref());
    let system = match deps.system_languages().await {
        Ok(system) => system,
        Err(err) => {
            if let Some(log) = log {
                log.warn(&format!("Windows languages not read: {err}"));
            }
            Vec::new()
        }
    };
    let available = deps.available().unwrap_or_else(language_codes);
    pick_language(
        &[
            LanguageCandidate {
                source: LanguageSource::Steam,
                codes: steam.into_iter().collect(),
            },
            LanguageCandidate {
                source: LanguageSource::Windows,
                codes: system,
            },
        ],
        &available,
    )
}

/// The parts of SettingsStore this module uses.
pub trait LanguageSettings: Send + Sync {
    fn get(&self) -> Settings;
    fn update(&self, patch: SettingsPatch) -> Settings;
    fn on_change(&self, listener: Arc<dyn Fn(&Settings) + Send + Sync>) -> Unsubscribe;
}

// PORT-NOTE: TypeScript passed the SettingsStore itself (structural typing); here the store gets the trait.
impl LanguageSettings for crate::store::settings_store::SettingsStore {
    fn get(&self) -> Settings {
        crate::store::settings_store::SettingsStore::get(self)
    }

    fn update(&self, patch: SettingsPatch) -> Settings {
        crate::store::settings_store::SettingsStore::update(self, patch)
    }

    fn on_change(&self, listener: Arc<dyn Fn(&Settings) + Send + Sync>) -> Unsubscribe {
        crate::store::settings_store::SettingsStore::on_change(self, move |next: &Settings| {
            listener(next)
        })
    }
}

/// At start, before any window opens: on the first start (no language saved yet) detect one and save it, so it never
/// changes on its own afterwards; then keep t_main() on the saved language, which Settings > System > Language
/// changes. `deps` defaults to Steam's registry value and the system's languages, `log` to the "i18n" logger.
pub async fn setup_language(
    settings: &dyn LanguageSettings,
    deps: Option<&dyn DetectLanguageDeps>,
    log: Option<&Logger>,
) {
    let default_log;
    let log: &Logger = match log {
        Some(log) => log,
        None => {
            default_log = create_logger("i18n");
            &default_log
        }
    };
    if settings.get().system.language.is_empty() {
        let deps = deps.unwrap_or(&RealDetectLanguageDeps);
        let PickedLanguage { code, source } = detect_language(deps, Some(log)).await;
        settings.update(SettingsPatch {
            system: Some(SystemSettingsPatch {
                language: Some(code.clone()),
                ..Default::default()
            }),
            ..Default::default()
        });
        log.info(&format!("language set to {code} (from {source})"));
    }
    set_main_language(&settings.get().system.language);
    // Kept for the whole run, as in the original: the unsubscribe is not used.
    let _unsubscribe = settings.on_change(Arc::new(|next: &Settings| {
        set_main_language(&next.system.language)
    }));
}
