use std::path::PathBuf;

use super::duckstation::{apply_presets, seed_settings, KEYBOARD_PAD1};
use super::test_support::Fx;

struct T {
    fx: Fx,
    file: PathBuf,
}

async fn setup() -> T {
    let fx = Fx::new("duckstation").await;
    std::fs::create_dir_all(fx.dir().join("emu")).unwrap();
    std::fs::write(fx.dir().join("emu").join("portable.txt"), "").unwrap();
    let file = fx.dir().join("emu").join("settings.ini");
    T { fx, file }
}

impl T {
    fn read(&self) -> String {
        std::fs::read_to_string(&self.file).unwrap()
    }

    fn write(&self, text: &str) {
        std::fs::write(&self.file, text).unwrap();
    }
}

/// A settings.ini as DuckStation writes it after its own first run (keys sorted, CRLF, defaults).
fn duckstation_default(pad1_extra: &[&str], pad2: &[&str]) -> String {
    let mut pad1: Vec<String> = vec!["Type = AnalogController".to_string()];
    pad1.extend(KEYBOARD_PAD1.iter().map(|(k, v)| format!("{k} = {v}")));
    // `Array.prototype.sort()`: by UTF-16 code units, which is byte order for these ASCII lines.
    pad1.sort();
    let mut lines: Vec<String> = [
        "[Main]",
        "SettingsVersion = 3",
        "SetupWizardIncomplete = false",
        "StartFullscreen = false",
        "ConfirmPowerOff = true",
        "",
        "[InputSources]",
        "SDL = true",
        "XInput = false",
        "",
        "[Pad1]",
    ]
    .iter()
    .map(|l| l.to_string())
    .collect();
    lines.extend(pad1);
    lines.extend(pad1_extra.iter().map(|l| l.to_string()));
    lines.push(String::new());
    lines.push("[Pad2]".to_string());
    lines.extend(pad2.iter().map(|l| l.to_string()));
    lines.extend(
        ["", "[Hotkeys]", "TogglePause = Keyboard/Space", ""]
            .iter()
            .map(|l| l.to_string()),
    );
    lines.join("\r\n")
}

fn default_ini() -> String {
    duckstation_default(&[], &["Type = None"])
}

/// `expect(text).not.toMatch(/(^|[^\r])\n/)`: every line break is CRLF.
fn has_bare_lf(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes
        .iter()
        .enumerate()
        .any(|(i, b)| *b == b'\n' && (i == 0 || bytes[i - 1] != b'\r'))
}

#[tokio::test]
async fn writes_the_complete_seed_when_settings_ini_is_missing_and_is_idempotent() {
    let t = setup().await;
    apply_presets(&t.fx.ctx(true)).await.unwrap();
    let text = t.read();
    assert_eq!(text, seed_settings(true));
    assert!(text.contains("[Main]\nSetupWizardIncomplete = false\nStartFullscreen = true\n"));
    assert!(text.contains("Up = Keyboard/UpArrow\nUp = SDL-0/DPadUp\n"));
    assert!(text.contains("Cross = Keyboard/K\nCross = SDL-0/A\n"));
    assert!(text.contains("Analog = SDL-0/Guide\n"));
    assert!(text.contains("[Pad2]\nType = AnalogController\nUp = SDL-1/DPadUp\n"));
    assert!(text.contains("SmallMotor = SDL-1/SmallMotor\n"));
    assert!(text.contains("[Pad3]\nType = None\n"));
    assert!(text.contains("[Hotkeys]\nFastForward = Keyboard/Tab\n"));
    assert!(!text.contains("Up = Keyboard/UpArrow\nUp = SDL-0/DPadUp\nUp"));
    assert_eq!(t.fx.run_calls(), 0);

    apply_presets(&t.fx.ctx(false)).await.unwrap();
    assert_eq!(t.read(), text);
    t.fx.cleanup().await;
}

#[tokio::test]
async fn leaves_start_fullscreen_out_of_the_seed_when_it_is_not_the_first_time_setup() {
    let t = setup().await;
    apply_presets(&t.fx.ctx(false)).await.unwrap();
    let text = t.read();
    assert!(!text.contains("StartFullscreen ="));
    assert!(text.contains("SetupWizardIncomplete = false"));
    // Big Picture and its Start + Select menu are part of every seed.
    assert!(text.contains("StartFullscreenUI = true"));
    assert!(text
        .contains("OpenPauseMenu = Keyboard/Escape\nOpenPauseMenu = SDL-0/Back & SDL-0/Start\n"));
    t.fx.cleanup().await;
}

#[tokio::test]
async fn merges_into_a_default_settings_ini_duckstation_already_wrote() {
    let t = setup().await;
    t.write(&default_ini());
    apply_presets(&t.fx.ctx(true)).await.unwrap();
    let text = t.read();
    assert!(text.contains("StartFullscreen = true\r\n"));
    assert!(text.contains("ConfirmPowerOff = true\r\n"));
    assert!(text.contains("Up = Keyboard/UpArrow\r\nUp = SDL-0/DPadUp\r\n"));
    assert!(text.contains("LargeMotor = SDL-0/LargeMotor\r\n"));
    assert!(text.contains("[Pad2]\r\nType = AnalogController\r\nUp = SDL-1/DPadUp\r\n"));
    assert!(text.contains("[Hotkeys]\r\nTogglePause = Keyboard/Space\r\n"));
    assert!(!has_bare_lf(&text));
    // The keyboard bindings are all kept.
    for (k, v) in KEYBOARD_PAD1.iter() {
        assert!(text.contains(&format!("{k} = {v}\r\n")));
    }

    apply_presets(&t.fx.ctx(false)).await.unwrap();
    assert_eq!(t.read(), text);

    // The user turns fullscreen off: a later (not first-time) run keeps it off.
    t.write(&text.replacen("StartFullscreen = true", "StartFullscreen = false", 1));
    apply_presets(&t.fx.ctx(false)).await.unwrap();
    assert!(t.read().contains("StartFullscreen = false"));
    t.fx.cleanup().await;
}

#[tokio::test]
async fn does_not_touch_controllers_the_user_changed_but_still_sets_fullscreen() {
    let t = setup().await;
    let original = default_ini().replacen("Cross = Keyboard/K", "Cross = Keyboard/Z", 1);
    t.write(&original);
    apply_presets(&t.fx.ctx(true)).await.unwrap();
    let text = t.read();
    // The pads stay as the user set them; fullscreen, Big Picture and the menu hotkey are still set.
    assert!(text.contains("Cross = Keyboard/Z\r\n"));
    assert!(!text.contains("SDL-0/A"));
    assert!(text.contains("StartFullscreen = true\r\n"));
    assert!(text.contains("StartFullscreenUI = true\r\n"));
    assert!(text.contains("OpenPauseMenu = SDL-0/Back & SDL-0/Start\r\n"));
    t.fx.cleanup().await;
}

#[tokio::test]
async fn turns_on_big_picture_and_the_start_select_menu_on_an_install_from_presets_version_1_once()
{
    let t = setup().await;
    t.write(&default_ini());
    apply_presets(&t.fx.ctx_from(false, 1)).await.unwrap();
    let text = t.read();
    assert!(text.contains("StartFullscreenUI = true\r\n"));
    // No OpenPauseMenu line yet in this [Hotkeys]: the pad binding is added at the end of the section.
    assert!(text.contains(
        "[Hotkeys]\r\nTogglePause = Keyboard/Space\r\nOpenPauseMenu = SDL-0/Back & SDL-0/Start\r\n"
    ));
    assert!(!text.contains("StartFullscreen = true"));
    apply_presets(&t.fx.ctx_from(false, 1)).await.unwrap();
    assert_eq!(t.read(), text);
    // A pad binding the user gave the menu stays, and so does Big Picture turned off after version 2.
    let own = text
        .replacen(
            "OpenPauseMenu = SDL-0/Back & SDL-0/Start",
            "OpenPauseMenu = SDL-0/Guide",
            1,
        )
        .replacen("StartFullscreenUI = true", "StartFullscreenUI = false", 1);
    t.write(&own);
    apply_presets(&t.fx.ctx_from(false, 1)).await.unwrap();
    assert_eq!(
        t.read(),
        own.replacen("StartFullscreenUI = false", "StartFullscreenUI = true", 1)
    );
    t.write(&own);
    apply_presets(&t.fx.ctx_from(false, 2)).await.unwrap();
    assert_eq!(t.read(), own);
    t.fx.cleanup().await;
}

#[tokio::test]
async fn does_not_touch_a_pad_already_bound_to_a_controller() {
    let t = setup().await;
    let original = duckstation_default(&["Cross = SDL-030000005e040000/A"], &["Type = None"]);
    t.write(&original);
    apply_presets(&t.fx.ctx(false)).await.unwrap();
    assert_eq!(t.read(), original);
    t.fx.cleanup().await;
}

#[tokio::test]
async fn does_not_bind_pads_when_the_sdl_source_is_off() {
    let t = setup().await;
    let original = default_ini().replacen("SDL = true", "SDL = false", 1);
    t.write(&original);
    apply_presets(&t.fx.ctx(false)).await.unwrap();
    assert_eq!(t.read(), original);
    t.fx.cleanup().await;
}

#[tokio::test]
async fn binds_port_1_only_when_port_2_is_in_use() {
    let t = setup().await;
    t.write(&duckstation_default(
        &[],
        &["Type = DigitalController", "Cross = Keyboard/Numpad2"],
    ));
    apply_presets(&t.fx.ctx(false)).await.unwrap();
    let text = t.read();
    assert!(text.contains("Cross = Keyboard/K\r\nCross = SDL-0/A\r\n"));
    assert!(text.contains("[Pad2]\r\nType = DigitalController\r\nCross = Keyboard/Numpad2\r\n"));
    assert!(!text.contains("SDL-1"));
    t.fx.cleanup().await;
}

#[tokio::test]
async fn clears_the_setup_wizard_only_when_it_would_block_the_launch() {
    let t = setup().await;
    // A very old file with neither key: DuckStation would run the wizard.
    t.write("[Main]\r\nConfirmPowerOff = true\r\n");
    apply_presets(&t.fx.ctx(false)).await.unwrap();
    assert!(t.read().contains("SetupWizardIncomplete = false"));

    // An unfinished wizard is cleared on the first-time setup only.
    let unfinished = default_ini().replacen(
        "SetupWizardIncomplete = false",
        "SetupWizardIncomplete = true",
        1,
    );
    t.write(&unfinished);
    apply_presets(&t.fx.ctx(false)).await.unwrap();
    assert!(t.read().contains("SetupWizardIncomplete = true"));
    apply_presets(&t.fx.ctx(true)).await.unwrap();
    assert!(t.read().contains("SetupWizardIncomplete = false"));
    t.fx.cleanup().await;
}
