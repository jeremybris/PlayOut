use std::sync::Arc;

use futures::future::BoxFuture;
use indexmap::IndexMap;
use playout_shared::overlay::{OverrideStatus, OverrideStatusState};

use super::game_bar::{create_game_bar_override, CreateGameBarOverrideOptions, GameBarOverride};
use super::game_bar_links::{link_key, no_op_command, GameBarLinkRecord};
use super::io::{parse_reg_query, CommandResult, RegData, RegValue, RunCommand, RunCommandOptions};
use super::overrides_store::{create_overrides_store, OverridesStore};
use super::testing::{create_fake_windows, silent_log, FakeWindows};

const NEXUS: &str = "hkcu\\software\\microsoft\\gamebar|usenexusforgamebarenabled";
const CHORD: &str = "hkcu\\software\\microsoft\\gamebar|gamepadnexuschordenabled";
const LINKS: [&str; 2] = ["ms-gamebar", "ms-gamingoverlay"];

fn command_of(link: &str) -> String {
    format!(
        "{}\\shell\\open\\command|(default)",
        link_key(link).to_lowercase()
    )
}

fn value_of(link: &str, name: &str) -> String {
    format!("{}|{name}", link_key(link).to_lowercase())
}

fn sz(data: &str) -> RegValue {
    RegValue {
        r#type: "REG_SZ".to_string(),
        data: RegData::Text(data.to_string()),
    }
}

fn dword(data: i64) -> RegValue {
    RegValue {
        r#type: "REG_DWORD".to_string(),
        data: RegData::Number(data),
    }
}

fn reg_set(w: &FakeWindows, name: &str, value: RegValue) {
    w.registry.lock().insert(name.to_string(), value);
}

fn reg_get(w: &FakeWindows, name: &str) -> Option<RegValue> {
    w.registry.lock().get(name).cloned()
}

fn reg_data(w: &FakeWindows, name: &str) -> Option<RegData> {
    reg_get(w, name).map(|v| v.data)
}

fn reg_has(w: &FakeWindows, name: &str) -> bool {
    w.registry.lock().contains_key(name)
}

fn text(data: &str) -> Option<RegData> {
    Some(RegData::Text(data.to_string()))
}

fn adds(w: &FakeWindows) -> usize {
    w.commands
        .lock()
        .iter()
        .filter(|c| c.get(1).map(String::as_str) == Some("add"))
        .count()
}

/// This PC: both links exist as bare "URL Protocol" keys, opened by Game Bar's own app registration.
fn bare_links(w: &FakeWindows) {
    for link in LINKS {
        reg_set(w, &value_of(link, "(default)"), sz(&format!("URL:{link}")));
        reg_set(w, &value_of(link, "url protocol"), sz(""));
    }
}

struct Setup {
    w: FakeWindows,
    store: OverridesStore,
    game_bar: Arc<dyn GameBarOverride>,
}

fn override_with(run: RunCommand, store: &OverridesStore) -> Arc<dyn GameBarOverride> {
    create_game_bar_override(CreateGameBarOverrideOptions {
        run,
        store: store.clone(),
        log: silent_log(),
    })
}

fn setup(nexus: Option<i64>, chord: Option<i64>) -> Setup {
    let w = create_fake_windows();
    if let Some(nexus) = nexus {
        reg_set(&w, NEXUS, dword(nexus));
    }
    if let Some(chord) = chord {
        reg_set(&w, CHORD, dword(chord));
    }
    let store = create_overrides_store(Arc::clone(&w.io), "C:\\data");
    let game_bar = override_with(w.io.run(), &store);
    Setup { w, store, game_bar }
}

/// A runner that answers `result` where `fails(args)` says so, and is the fake Windows otherwise.
fn failing_run(
    w: &FakeWindows,
    fails: impl Fn(&[String]) -> bool + Send + Sync + 'static,
    result: CommandResult,
) -> RunCommand {
    let real = w.io.run();
    Arc::new(
        move |file: &str,
              args: &[String],
              options: Option<RunCommandOptions>|
              -> BoxFuture<'static, CommandResult> {
            if fails(args) {
                let result = result.clone();
                Box::pin(async move { result })
            } else {
                real(file, args, options)
            }
        },
    )
}

fn access_denied() -> CommandResult {
    CommandResult {
        code: Some(5),
        stdout: String::new(),
        stderr: "ERROR: Access is denied.".to_string(),
    }
}

fn state(state: OverrideStatusState) -> OverrideStatus {
    OverrideStatus {
        state,
        message: None,
    }
}

fn values(entries: &[(&str, Option<i64>)]) -> IndexMap<String, Option<i64>> {
    entries
        .iter()
        .map(|(name, value)| (name.to_string(), *value))
        .collect()
}

// --- parseRegQuery -------------------------------------------------------------------------------------------------

#[test]
fn reads_dword_and_string_values_as_reg_exe_prints_them() {
    let out = "\r\nHKEY_CURRENT_USER\\Software\\Microsoft\\GameBar\r\n    AutoGameModeEnabled    REG_DWORD    0x1\r\n    UseNexusForGameBarEnabled    REG_DWORD    0x0\r\n\r\n";
    assert_eq!(
        parse_reg_query(out, "UseNexusForGameBarEnabled"),
        Some(dword(0))
    );
    assert_eq!(parse_reg_query(out, "AutoGameModeEnabled"), Some(dword(1)));
    assert_eq!(parse_reg_query(out, "Missing"), None);
    assert_eq!(
        parse_reg_query(
            "    SteamPath    REG_SZ    c:/program files (x86)/steam\r\n",
            "SteamPath"
        ),
        Some(sz("c:/program files (x86)/steam"))
    );
    assert_eq!(
        parse_reg_query("    Empty    REG_SZ    \r\n", "Empty"),
        Some(sz(""))
    );
}

// --- Game Bar override -----------------------------------------------------------------------------------------------

#[tokio::test]
async fn reports_already_when_the_shortcuts_are_0_and_the_links_already_open_nothing_writing_nothing(
) {
    let Setup { w, game_bar, store } = setup(Some(0), Some(0));
    for link in LINKS {
        reg_set(&w, &command_of(link), sz(&no_op_command(None)));
    }
    assert_eq!(game_bar.apply().await, state(OverrideStatusState::Already));
    assert_eq!(adds(&w), 0);
    assert_eq!(store.read().await.unwrap().game_bar, None);
    assert_eq!(game_bar.restore().await, state(OverrideStatusState::Off));
}

#[tokio::test]
async fn points_the_game_bar_links_at_nothing_on_this_pc_shortcuts_already_off_and_puts_them_back_exactly(
) {
    let Setup { w, game_bar, store } = setup(Some(0), Some(0));
    bare_links(&w);
    assert_eq!(game_bar.apply().await, state(OverrideStatusState::Applied));
    for link in LINKS {
        assert_eq!(reg_data(&w, &command_of(link)), text(&no_op_command(None)));
        assert!(reg_has(&w, &value_of(link, "noopenwith")));
    }
    let record = store.read().await.unwrap();
    assert_eq!(
        record
            .game_bar
            .and_then(|g| g.links)
            .and_then(|links| links.get("ms-gamebar").cloned()),
        Some(GameBarLinkRecord {
            key_existed: true,
            shell_existed: false,
            open_existed: Some(false),
            command_key_existed: Some(false),
            command: None,
            command_type: Some(None),
            key_default: Some(true),
            url_protocol: Some(Some(String::new())),
            no_open_with: false,
        })
    );
    // A second apply changes nothing more.
    let before = adds(&w);
    assert_eq!(game_bar.apply().await, state(OverrideStatusState::Applied));
    assert_eq!(adds(&w), before);

    assert_eq!(game_bar.restore().await, state(OverrideStatusState::Off));
    for link in LINKS {
        assert!(!reg_has(&w, &command_of(link)));
        assert!(!reg_has(&w, &value_of(link, "noopenwith")));
        // The link's own key stays as it was.
        assert_eq!(
            reg_data(&w, &value_of(link, "(default)")),
            text(&format!("URL:{link}"))
        );
    }
}

#[tokio::test]
async fn removes_link_keys_it_created_and_puts_back_a_command_another_program_had_set() {
    let Setup { w, game_bar, .. } = setup(Some(0), Some(0));
    reg_set(
        &w,
        &command_of("ms-gamebar"),
        sz("\"C:\\Tools\\other.exe\" %1"),
    );
    game_bar.apply().await;
    assert_eq!(
        reg_data(&w, &command_of("ms-gamebar")),
        text(&no_op_command(None))
    );
    game_bar.restore().await;
    assert_eq!(
        reg_data(&w, &command_of("ms-gamebar")),
        text("\"C:\\Tools\\other.exe\" %1")
    );
    // ms-gamingoverlay had no key at all: it is gone again.
    assert!(!w
        .registry
        .lock()
        .keys()
        .any(|k| k.contains("ms-gamingoverlay")));
}

#[tokio::test]
async fn reads_an_unset_default_as_none_never_as_the_text_reg_exe_prints_for_it() {
    let Setup { w, game_bar, .. } = setup(Some(0), Some(0));
    bare_links(&w);
    let command = command_of("ms-gamebar");
    let command_key = command.split('|').next().unwrap().to_string();
    // shell\open\command exists with no default value: reg.exe prints "(value not set)" for it.
    let run = w.io.run();
    run(
        "reg.exe",
        &["add".to_string(), command_key, "/f".to_string()],
        None,
    )
    .await;
    game_bar.apply().await;
    game_bar.restore().await;
    assert!(!reg_has(&w, &command));
    assert!(!w
        .registry
        .lock()
        .values()
        .any(|v| v.data == RegData::Text("(value not set)".to_string())));
}

#[tokio::test]
async fn puts_back_what_it_added_to_a_key_that_existed_and_the_command_with_its_own_type() {
    let Setup { w, game_bar, .. } = setup(Some(0), Some(0));
    let original = RegValue {
        r#type: "REG_EXPAND_SZ".to_string(),
        data: RegData::Text("%SystemRoot%\\other.exe %1".to_string()),
    };
    reg_set(&w, &command_of("ms-gamebar"), original.clone());
    game_bar.apply().await;
    assert_eq!(
        reg_data(&w, &value_of("ms-gamebar", "url protocol")),
        text("")
    );
    assert_eq!(
        reg_data(&w, &value_of("ms-gamebar", "(default)")),
        text("URL:ms-gamebar")
    );
    game_bar.restore().await;
    assert_eq!(reg_get(&w, &command_of("ms-gamebar")), Some(original));
    assert!(!reg_has(&w, &value_of("ms-gamebar", "url protocol")));
    assert!(!reg_has(&w, &value_of("ms-gamebar", "(default)")));
    assert!(!reg_has(&w, &value_of("ms-gamebar", "noopenwith")));
}

#[tokio::test]
async fn cleans_up_an_apply_that_stopped_before_the_command_was_written() {
    let Setup { w, store, .. } = setup(Some(0), Some(0));
    bare_links(&w);
    let failing = override_with(
        failing_run(
            &w,
            |args| args[0] == "add" && args[1].to_lowercase().ends_with("\\command"),
            access_denied(),
        ),
        &store,
    );
    assert_eq!(failing.apply().await.state, OverrideStatusState::Error);
    assert!(reg_has(&w, &value_of("ms-gamebar", "noopenwith")));
    let game_bar = override_with(w.io.run(), &store);
    game_bar.restore().await;
    assert!(!reg_has(&w, &value_of("ms-gamebar", "noopenwith")));
    assert_eq!(
        reg_data(&w, &value_of("ms-gamebar", "url protocol")),
        text("")
    );
}

#[tokio::test]
async fn never_records_a_link_it_could_not_read_reg_exe_timed_out_and_changes_nothing_for_it() {
    let Setup { w, store, .. } = setup(Some(0), Some(0));
    bare_links(&w);
    let game_bar = override_with(
        failing_run(
            &w,
            |args| args[0] == "query" && args[1].to_lowercase().contains("ms-gamebar"),
            CommandResult {
                code: None,
                stdout: String::new(),
                stderr: String::new(),
            },
        ),
        &store,
    );
    assert_eq!(game_bar.apply().await.state, OverrideStatusState::Error);
    let record = store.read().await.unwrap();
    assert!(!record
        .game_bar
        .and_then(|g| g.links)
        .is_some_and(|links| links.contains_key("ms-gamebar")));
    assert!(!reg_has(&w, &command_of("ms-gamebar")));
}

#[tokio::test]
async fn leaves_a_link_someone_pointed_elsewhere_since() {
    let Setup { w, game_bar, .. } = setup(Some(0), Some(0));
    bare_links(&w);
    game_bar.apply().await;
    reg_set(&w, &command_of("ms-gamebar"), sz("C:\\new.exe"));
    game_bar.restore().await;
    assert_eq!(reg_data(&w, &command_of("ms-gamebar")), text("C:\\new.exe"));
}

#[tokio::test]
async fn turns_both_off_and_puts_them_back_absent_values_removed_again() {
    let Setup { w, game_bar, store } = setup(Some(1), None);
    assert_eq!(game_bar.apply().await, state(OverrideStatusState::Applied));
    assert_eq!(reg_data(&w, NEXUS), Some(RegData::Number(0)));
    assert_eq!(reg_data(&w, CHORD), Some(RegData::Number(0)));
    assert_eq!(
        store.read().await.unwrap().game_bar.map(|g| g.values),
        Some(values(&[
            ("UseNexusForGameBarEnabled", Some(1)),
            ("GamepadNexusChordEnabled", None),
        ]))
    );
    assert_eq!(game_bar.apply().await, state(OverrideStatusState::Applied));

    assert_eq!(game_bar.restore().await, state(OverrideStatusState::Off));
    assert_eq!(reg_data(&w, NEXUS), Some(RegData::Number(1)));
    assert!(!reg_has(&w, CHORD));
    assert_eq!(store.read().await.unwrap().game_bar, None);
}

#[tokio::test]
async fn records_only_what_it_changed() {
    let Setup {
        game_bar, store, ..
    } = setup(Some(0), Some(1));
    game_bar.apply().await;
    assert_eq!(
        store.read().await.unwrap().game_bar.map(|g| g.values),
        Some(values(&[("GamepadNexusChordEnabled", Some(1))]))
    );
}

#[tokio::test]
async fn keeps_the_first_originals_when_windows_turned_one_back_on() {
    let Setup { w, game_bar, store } = setup(Some(1), Some(1));
    game_bar.apply().await;
    reg_set(&w, NEXUS, dword(1));
    game_bar.apply().await;
    assert_eq!(
        store.read().await.unwrap().game_bar.map(|g| g.values),
        Some(values(&[
            ("UseNexusForGameBarEnabled", Some(1)),
            ("GamepadNexusChordEnabled", Some(1)),
        ]))
    );
    assert_eq!(reg_data(&w, NEXUS), Some(RegData::Number(0)));
}

#[tokio::test]
async fn leaves_a_value_the_user_changed_since() {
    let Setup { w, game_bar, .. } = setup(Some(1), Some(1));
    game_bar.apply().await;
    reg_set(&w, CHORD, dword(5));
    game_bar.restore().await;
    assert_eq!(reg_data(&w, NEXUS), Some(RegData::Number(1)));
    assert_eq!(reg_data(&w, CHORD), Some(RegData::Number(5)));
}

#[tokio::test]
async fn reports_a_failing_reg_exe_as_an_error() {
    let Setup { w, store, .. } = setup(Some(1), Some(1));
    let game_bar = override_with(
        failing_run(&w, |args| args[0] == "add", access_denied()),
        &store,
    );
    let status = game_bar.apply().await;
    assert_eq!(
        status,
        OverrideStatus {
            state: OverrideStatusState::Error,
            message: Some("reg add failed: ERROR: Access is denied.".to_string()),
        }
    );
}
