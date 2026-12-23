use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use parking_lot::Mutex;
use playout_shared::api::Unsubscribe;
use playout_shared::defaults::default_settings;
use playout_shared::i18n::{LanguageSource, PickedLanguage};
use playout_shared::types::{Settings, SettingsPatch};

use super::{
    detect_language, main_language, on_main_language_change, read_steam_language,
    set_main_language, setup_language, t_main, DetectLanguageDeps, LanguageSettings,
};
use crate::home_button::io::{CommandResult, RunCommand, RunCommandOptions};
use crate::logger::Logger;

/// A logger that writes nowhere.
fn quiet() -> Logger {
    Logger::silent()
}

/// Puts English back when the test ends (the TS `afterEach`). Each test thread has its own main language.
struct ResetLanguage;

impl Drop for ResetLanguage {
    fn drop(&mut self) {
        set_main_language("en");
    }
}

type SettingsListener = Arc<dyn Fn(&Settings) + Send + Sync>;

struct FakeSettings {
    settings: Mutex<Settings>,
    listeners: Mutex<Vec<SettingsListener>>,
}

impl FakeSettings {
    fn emit(&self, s: Settings) {
        *self.settings.lock() = s.clone();
        let listeners = self.listeners.lock().clone();
        for l in listeners {
            l(&s);
        }
    }

    fn current(&self) -> Settings {
        self.settings.lock().clone()
    }
}

impl LanguageSettings for FakeSettings {
    fn get(&self) -> Settings {
        self.settings.lock().clone()
    }

    fn update(&self, patch: SettingsPatch) -> Settings {
        let mut settings = self.settings.lock();
        if let Some(system) = &patch.system {
            system.apply_to(&mut settings.system);
        }
        settings.clone()
    }

    fn on_change(&self, listener: SettingsListener) -> Unsubscribe {
        self.listeners.lock().push(listener);
        Box::new(|| {})
    }
}

fn fake_settings(language: &str) -> FakeSettings {
    let mut settings = default_settings();
    settings.system.language = language.to_string();
    FakeSettings {
        settings: Mutex::new(settings),
        listeners: Mutex::new(Vec::new()),
    }
}

struct FakeDeps {
    /// Err = the read throws.
    steam: Result<Option<&'static str>, &'static str>,
    system: Result<Vec<&'static str>, &'static str>,
    available: Option<Vec<&'static str>>,
    steam_calls: AtomicUsize,
}

impl FakeDeps {
    fn new(
        steam: Result<Option<&'static str>, &'static str>,
        system: Result<Vec<&'static str>, &'static str>,
        available: Option<Vec<&'static str>>,
    ) -> Self {
        FakeDeps {
            steam,
            system,
            available,
            steam_calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl DetectLanguageDeps for FakeDeps {
    async fn steam_language(&self) -> anyhow::Result<Option<String>> {
        self.steam_calls.fetch_add(1, Ordering::SeqCst);
        match &self.steam {
            Ok(name) => Ok(name.map(str::to_string)),
            Err(message) => Err(anyhow::anyhow!("{message}")),
        }
    }

    async fn system_languages(&self) -> anyhow::Result<Vec<String>> {
        match &self.system {
            Ok(codes) => Ok(codes.iter().map(|c| c.to_string()).collect()),
            Err(message) => Err(anyhow::anyhow!("{message}")),
        }
    }

    fn available(&self) -> Option<Vec<String>> {
        self.available
            .as_ref()
            .map(|a| a.iter().map(|c| c.to_string()).collect())
    }
}

fn picked(code: &str, source: LanguageSource) -> PickedLanguage {
    PickedLanguage {
        code: code.to_string(),
        source,
    }
}

#[tokio::test]
async fn prefers_steams_language_then_windows_then_english() {
    let available = Some(vec!["en", "es"]);
    assert_eq!(
        detect_language(
            &FakeDeps::new(Ok(Some("latam")), Ok(vec!["en-US"]), available.clone()),
            None
        )
        .await,
        picked("es", LanguageSource::Steam)
    );
    assert_eq!(
        detect_language(
            &FakeDeps::new(
                Ok(Some("french")),
                Ok(vec!["de-DE", "es-MX"]),
                available.clone()
            ),
            None
        )
        .await,
        picked("es", LanguageSource::Windows)
    );
    assert_eq!(
        detect_language(
            &FakeDeps::new(Err("no reg.exe"), Err("no app"), available),
            Some(&quiet())
        )
        .await,
        picked("en", LanguageSource::Default)
    );
}

#[tokio::test]
async fn detects_and_saves_a_language_on_the_first_start_only_then_follows_the_setting() {
    let _reset = ResetLanguage;

    let deps = FakeDeps::new(Ok(Some("spanish")), Ok(vec![]), None);
    let fresh = fake_settings("");
    setup_language(&fresh, Some(&deps), Some(&quiet())).await;
    assert_eq!(fresh.current().system.language, "es");
    assert_eq!(main_language(), "es");
    assert_eq!(t_main("settingsSystem.language.label", None), "Idioma");

    let changed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen = changed.clone();
    let off = on_main_language_change(move |language| seen.lock().push(language.to_string()));
    let mut next = fresh.current();
    next.system.language = "en".to_string();
    fresh.emit(next);
    assert_eq!(t_main("settingsSystem.language.label", None), "Language");
    assert_eq!(*changed.lock(), vec!["en".to_string()]);
    off();

    // A language already chosen is never detected again.
    let chosen = fake_settings("en");
    let deps = FakeDeps::new(Ok(Some("spanish")), Ok(vec!["es"]), None);
    setup_language(&chosen, Some(&deps), Some(&quiet())).await;
    assert_eq!(deps.steam_calls.load(Ordering::SeqCst), 0);
    assert_eq!(chosen.current().system.language, "en");
}

#[tokio::test]
async fn reads_steams_language_with_reg_exe() {
    type Call = (String, Vec<String>, Option<RunCommandOptions>);
    let calls: Arc<Mutex<Vec<Call>>> = Arc::new(Mutex::new(Vec::new()));
    let seen = calls.clone();
    let run: RunCommand = Arc::new(move |file, args, options| {
        seen.lock().push((file.to_string(), args.to_vec(), options));
        Box::pin(async {
            CommandResult {
                code: Some(0),
                stdout:
                    "\r\nHKEY_CURRENT_USER\\Software\\Valve\\Steam\r\n    Language    REG_SZ    spanish\r\n"
                        .to_string(),
                stderr: String::new(),
            }
        })
    });
    assert_eq!(
        read_steam_language(Some(run)).await.unwrap(),
        Some("spanish".to_string())
    );
    assert_eq!(
        *calls.lock(),
        vec![(
            "reg.exe".to_string(),
            vec![
                "query".to_string(),
                "HKCU\\Software\\Valve\\Steam".to_string(),
                "/v".to_string(),
                "Language".to_string()
            ],
            Some(RunCommandOptions {
                timeout_ms: Some(3000)
            })
        )]
    );
    let missing: RunCommand = Arc::new(|_file, _args, _options| {
        Box::pin(async {
            CommandResult {
                code: Some(1),
                stdout: String::new(),
                stderr: String::new(),
            }
        })
    });
    assert_eq!(read_steam_language(Some(missing)).await.unwrap(), None);
}

/// Not in the original: JavaScript's Set gave this for free (a listener removed during a change is not called, one
/// added during it is), and so did vitest's module per test file (another thread's language is not this one's).
#[test]
fn listeners_may_unsubscribe_and_subscribe_during_a_change() {
    let _reset = ResetLanguage;
    let calls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let second: Arc<Mutex<Option<Unsubscribe>>> = Arc::new(Mutex::new(None));
    let added: Arc<Mutex<Option<Unsubscribe>>> = Arc::new(Mutex::new(None));

    let first = {
        let (calls, second, added) = (calls.clone(), second.clone(), added.clone());
        on_main_language_change(move |language| {
            calls.lock().push(format!("first {language}"));
            let off = second.lock().take();
            if let Some(off) = off {
                off();
                let calls = calls.clone();
                *added.lock() = Some(on_main_language_change(move |language| {
                    calls.lock().push(format!("added {language}"))
                }));
            }
        })
    };
    let seen = calls.clone();
    *second.lock() = Some(on_main_language_change(move |language| {
        seen.lock().push(format!("second {language}"))
    }));

    set_main_language("es");
    assert_eq!(*calls.lock(), vec!["first es", "added es"]);
    let other_thread = std::thread::spawn(main_language).join();
    assert_eq!(other_thread.expect("the thread ends"), "en");

    // The same language again is not a change.
    set_main_language("es");
    first();
    let off = added.lock().take();
    off.expect("the listener was added")();
    set_main_language("en");
    assert_eq!(*calls.lock(), vec!["first es", "added es"]);
}
