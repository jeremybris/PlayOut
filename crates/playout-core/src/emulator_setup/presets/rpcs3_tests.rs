use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::FutureExt;

use super::rpcs3::{apply_presets, rpcs3_input_config};
use super::types::{HiddenProcess, PresetContext};
use crate::emulator_setup::types::RunnerResult;
use crate::logger::Logger;

struct T {
    _tmp: tempfile::TempDir,
    dir: PathBuf,
    e: PathBuf,
}

fn setup() -> T {
    let tmp = tempfile::Builder::new()
        .prefix("playout-rpcs3-")
        .tempdir()
        .unwrap();
    let dir = tmp.path().to_path_buf();
    let e = dir.join("RPCS3");
    std::fs::create_dir_all(e.join("config")).unwrap();
    T { _tmp: tmp, dir, e }
}

impl T {
    /// `ctx(firstTime = true, previous?)`.
    fn ctx(&self, first_time: bool, previous: Option<u32>) -> PresetContext {
        PresetContext {
            emu_dir: self.e.clone(),
            data_dir: self.dir.join("Emulation"),
            run: Arc::new(|_file, _args, _options| {
                async {
                    Ok(RunnerResult {
                        code: Some(1),
                        stdout: String::new(),
                        stderr: String::new(),
                    })
                }
                .boxed()
            }),
            log: Logger::silent(),
            first_time,
            previous_version: previous.or(if first_time { None } else { Some(3) }),
            start_hidden: Arc::new(|_file, _args, _options| -> Box<dyn HiddenProcess> {
                panic!("never started")
            }),
        }
    }

    fn default_yml(&self) -> PathBuf {
        self.e
            .join("config")
            .join("input_configs")
            .join("global")
            .join("Default.yml")
    }

    fn settings_ini(&self) -> PathBuf {
        self.e.join("GuiConfigs").join("CurrentSettings.ini")
    }

    fn config_yml(&self) -> PathBuf {
        self.e.join("config").join("config.yml")
    }
}

fn text(p: &Path) -> String {
    std::fs::read_to_string(p).unwrap()
}

#[tokio::test]
async fn writes_xinput_pad_1_4_for_players_1_4_with_quoted_devices_and_the_home_menu_on_start_select(
) {
    let t = setup();
    apply_presets(&t.ctx(true, None)).await.unwrap();
    let yml = text(&t.default_yml());
    assert_eq!(yml, rpcs3_input_config());
    assert!(yml.contains(
        "Player 1 Input:\n  Handler: XInput\n  Device: \"XInput Pad #1\"\n  Config:\n    PS Button: Start&Back\n"
    ));
    assert!(yml.contains(
        "Player 4 Input:\n  Handler: XInput\n  Device: \"XInput Pad #4\"\n  Config:\n    PS Button: Start&Back\n"
    ));
    assert!(!yml.contains("Player 5"));
    assert!(!yml.contains('\r'));
}

#[tokio::test]
async fn never_replaces_an_existing_pad_configuration() {
    let t = setup();
    std::fs::create_dir_all(t.default_yml().parent().unwrap()).unwrap();
    std::fs::write(t.default_yml(), "Player 1 Input:\n  Handler: DualSense\n").unwrap();
    apply_presets(&t.ctx(true, None)).await.unwrap();
    assert_eq!(
        text(&t.default_yml()),
        "Player 1 Input:\n  Handler: DualSense\n"
    );
}

#[tokio::test]
async fn moves_the_home_menu_off_guide_on_an_install_from_presets_version_1_once() {
    let t = setup();
    std::fs::create_dir_all(t.default_yml().parent().unwrap()).unwrap();
    // The file version 1 wrote is upgraded as a whole.
    let legacy = rpcs3_input_config().replace("  Config:\n    PS Button: Start&Back\n", "");
    std::fs::write(t.default_yml(), legacy).unwrap();
    apply_presets(&t.ctx(false, Some(1))).await.unwrap();
    assert_eq!(text(&t.default_yml()), rpcs3_input_config());

    // One the Pad Settings dialog wrote: only a PS button still at RPCS3's default changes, in any order.
    let dialog = concat!(
        "Player 1 Input:\r\n  Handler: XInput\r\n  Device: XInput Pad #1\r\n  Config:\r\n    Start: Start\r\n    PS Button: Back&Start,Guide\r\n",
        "Player 2 Input:\r\n  Handler: XInput\r\n  Config:\r\n    PS Button: LS&RS\r\n"
    );
    std::fs::write(t.default_yml(), dialog).unwrap();
    apply_presets(&t.ctx(false, Some(1))).await.unwrap();
    assert_eq!(
        text(&t.default_yml()),
        dialog.replacen("PS Button: Back&Start,Guide", "PS Button: Start&Back", 1)
    );
    // Version 2 already applied: a PS button set back to Guide stays.
    std::fs::write(t.default_yml(), dialog).unwrap();
    apply_presets(&t.ctx(false, Some(2))).await.unwrap();
    assert_eq!(text(&t.default_yml()), dialog);
}

#[tokio::test]
async fn leaves_pads_alone_when_another_global_profile_is_active_and_writes_default_when_it_is_default(
) {
    let t = setup();
    let active =
        t.e.join("config")
            .join("input_configs")
            .join("active_input_configurations.yml");
    std::fs::create_dir_all(active.parent().unwrap()).unwrap();
    std::fs::write(&active, "Active Configurations:\n  global: \"Mine\"\n").unwrap();
    apply_presets(&t.ctx(true, None)).await.unwrap();
    assert!(!t.default_yml().exists());

    std::fs::write(&active, "Active Configurations:\n  global: Default\n").unwrap();
    apply_presets(&t.ctx(true, None)).await.unwrap();
    assert_eq!(text(&t.default_yml()), rpcs3_input_config());
}

#[tokio::test]
async fn creates_config_yml_with_big_picture_alone_rpcs3_fills_in_every_other_default_and_only_once(
) {
    let t = setup();
    let yml = t.config_yml();
    apply_presets(&t.ctx(true, None)).await.unwrap();
    assert_eq!(
        text(&yml),
        "Miscellaneous:\n  Start Big Picture Mode on boot: true\n"
    );
    // Not on a later run: a config.yml the user never opened stays absent.
    std::fs::remove_file(&yml).unwrap();
    apply_presets(&t.ctx(false, None)).await.unwrap();
    assert!(!yml.exists());
}

#[tokio::test]
async fn turns_fullscreen_on_in_an_existing_config_yml_only_the_first_time_keeping_every_other_line(
) {
    let t = setup();
    let yml = t.config_yml();
    let original = "Core:\r\n  PPU Decoder: Recompiler (LLVM)\r\nMiscellaneous:\r\n  Automatically start games after boot: true\r\n  Start games in fullscreen mode: false\r\n  Show trophy popups: true\r\n";
    std::fs::write(&yml, original).unwrap();
    apply_presets(&t.ctx(false, None)).await.unwrap();
    assert_eq!(text(&yml), original);
    let expected = original
        .replacen("fullscreen mode: false", "fullscreen mode: true", 1)
        .replacen(
            "Miscellaneous:\r\n",
            "Miscellaneous:\r\n  Start Big Picture Mode on boot: true\r\n",
            1,
        );
    apply_presets(&t.ctx(true, None)).await.unwrap();
    assert_eq!(text(&yml), expected);
    apply_presets(&t.ctx(true, None)).await.unwrap();
    assert_eq!(text(&yml), expected);
}

#[tokio::test]
async fn switches_an_existing_big_picture_setting_on_or_adds_the_miscellaneous_section() {
    let t = setup();
    let yml = t.config_yml();
    std::fs::write(
        &yml,
        "Miscellaneous:\n    Start Big Picture Mode on boot: false\n    Show trophy popups: true\n",
    )
    .unwrap();
    apply_presets(&t.ctx(false, Some(1))).await.unwrap();
    assert_eq!(
        text(&yml),
        "Miscellaneous:\n    Start Big Picture Mode on boot: true\n    Show trophy popups: true\n"
    );
    std::fs::write(&yml, "Core:\n  PPU Decoder: Interpreter (static)\n").unwrap();
    apply_presets(&t.ctx(false, Some(1))).await.unwrap();
    assert_eq!(
        text(&yml),
        "Core:\n  PPU Decoder: Interpreter (static)\nMiscellaneous:\n  Start Big Picture Mode on boot: true\n"
    );
}

#[tokio::test]
async fn switches_the_welcome_dialog_off_merging_into_the_gui_settings() {
    let t = setup();
    apply_presets(&t.ctx(true, None)).await.unwrap();
    assert_eq!(
        text(&t.settings_ini()),
        "[main_window]\r\ninfoBoxEnabledWelcome=false\r\n"
    );

    std::fs::write(
        t.settings_ini(),
        "[Meta]\r\ncurrentStylesheet=Darker Style by TheMitoSan\r\n\r\n[main_window]\r\ninfoBoxEnabledWelcome=true\r\ngeometry=@ByteArray(x)\r\n",
    )
    .unwrap();
    apply_presets(&t.ctx(false, None)).await.unwrap();
    apply_presets(&t.ctx(false, None)).await.unwrap();
    assert_eq!(
        text(&t.settings_ini()),
        "[Meta]\r\ncurrentStylesheet=Darker Style by TheMitoSan\r\n\r\n[main_window]\r\ninfoBoxEnabledWelcome=false\r\ngeometry=@ByteArray(x)\r\n"
    );
}
