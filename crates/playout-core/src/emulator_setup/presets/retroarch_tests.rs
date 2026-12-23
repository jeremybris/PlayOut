use std::path::PathBuf;

use super::retroarch::apply_presets;
use super::test_support::Fx;

struct T {
    fx: Fx,
    cfg: PathBuf,
}

async fn setup() -> T {
    let fx = Fx::new("retroarch").await;
    let cfg = fx.ctx(true).emu_dir.join("retroarch.cfg");
    std::fs::create_dir_all(fx.dir().join("emu")).unwrap();
    T { fx, cfg }
}

fn read(path: &PathBuf) -> String {
    std::fs::read_to_string(path).unwrap()
}

#[tokio::test]
async fn turns_on_fullscreen_and_writes_the_pad_defaults_into_a_partial_cfg() {
    let t = setup().await;
    std::fs::write(&t.cfg, "system_directory = \"D:\\bios\"\r\n").unwrap();
    apply_presets(&t.fx.ctx(true)).await.unwrap();
    assert_eq!(
        read(&t.cfg),
        [
            "system_directory = \"D:\\bios\"",
            "video_fullscreen = \"true\"",
            "input_joypad_driver = \"xinput\"",
            "input_autodetect_enable = \"true\"",
            "input_menu_toggle_gamepad_combo = \"4\"",
            "input_menu_toggle_btn = \"99\"",
            "quit_on_close_content = \"2\"",
            "",
        ]
        .join("\r\n")
    );
    t.fx.cleanup().await;
}

#[tokio::test]
async fn keeps_a_driver_the_user_picked_and_a_later_fullscreen_choice() {
    let t = setup().await;
    let saved = [
        "video_fullscreen = \"false\"",
        "input_joypad_driver = \"dinput\"",
        "input_autodetect_enable = \"false\"",
        "input_menu_toggle_gamepad_combo = \"2\"",
        "input_menu_toggle_btn = \"10\"",
        "quit_on_close_content = \"1\"",
        "",
    ]
    .join("\r\n");
    std::fs::write(&t.cfg, &saved).unwrap();
    apply_presets(&t.fx.ctx(false)).await.unwrap();
    assert_eq!(read(&t.cfg), saved);
    // A menu combo, menu button and close behaviour the user picked stay even on the Big Picture run.
    apply_presets(&t.fx.ctx(true)).await.unwrap();
    assert_eq!(read(&t.cfg), saved.replacen("\"false\"", "\"true\"", 1));
    t.fx.cleanup().await;
}

#[tokio::test]
async fn moves_the_quick_menu_to_start_select_on_an_install_from_presets_version_1_once() {
    let t = setup().await;
    // What RetroArch writes out itself: every key present, at its default.
    let saved = [
        "video_fullscreen = \"true\"",
        "input_joypad_driver = \"xinput\"",
        "input_autodetect_enable = \"true\"",
        "input_menu_toggle_btn = \"nul\"",
        "input_menu_toggle_gamepad_combo = \"0\"",
        "input_quit_gamepad_combo = \"0\"",
        "quit_on_close_content = \"0\"",
        "",
    ]
    .join("\r\n");
    std::fs::write(&t.cfg, &saved).unwrap();
    apply_presets(&t.fx.ctx_from(false, 1)).await.unwrap();
    let text = read(&t.cfg);
    assert!(text.contains("input_menu_toggle_gamepad_combo = \"4\""));
    assert!(text.contains("input_menu_toggle_btn = \"99\""));
    assert!(text.contains("quit_on_close_content = \"2\""));
    // The quit combo stays off: Start + Select is the menu, never a quit.
    assert!(text.contains("input_quit_gamepad_combo = \"0\""));
    // Version 2 already applied: a user who set the combo back to none keeps it.
    std::fs::write(&t.cfg, &saved).unwrap();
    apply_presets(&t.fx.ctx_from(false, 2)).await.unwrap();
    assert_eq!(read(&t.cfg), saved);
    t.fx.cleanup().await;
}

#[tokio::test]
async fn takes_guide_off_the_menu_in_the_shipped_xinput_pad_profiles_once_keeping_every_other_line()
{
    let t = setup().await;
    let dir = t.fx.dir().join("emu").join("autoconfig").join("xinput");
    std::fs::create_dir_all(&dir).unwrap();
    let profile = [
        "input_driver = \"xinput\"",
        "input_device = \"Xbox 360 Wireless Controller\"",
        "input_start_btn = \"4\"",
        "input_menu_toggle_btn = \"10\"",
        "input_menu_toggle_btn_label = \"Guide\"",
        "",
    ]
    .join("\r\n");
    let other = "input_device = \"Pad\"\r\ninput_menu_toggle_btn = \"8\"\r\n";
    let xbox = dir.join("Xbox 360 Wireless Controller.cfg");
    std::fs::write(&xbox, &profile).unwrap();
    std::fs::write(dir.join("Pad.cfg"), other).unwrap();
    apply_presets(&t.fx.ctx_from(false, 1)).await.unwrap();
    assert_eq!(
        read(&xbox),
        profile.replacen(
            "input_menu_toggle_btn = \"10\"",
            "input_menu_toggle_btn = \"nul\"",
            1
        )
    );
    // A menu button that is not Guide stays.
    assert_eq!(read(&dir.join("Pad.cfg")), other);
    // Not again after version 2 (RetroArch's "Update Controller Profiles" may bring Guide back; the user's call).
    std::fs::write(&xbox, &profile).unwrap();
    apply_presets(&t.fx.ctx_from(false, 2)).await.unwrap();
    assert_eq!(read(&xbox), profile);
    t.fx.cleanup().await;
}

#[tokio::test]
async fn is_idempotent() {
    let t = setup().await;
    apply_presets(&t.fx.ctx(true)).await.unwrap();
    let once = read(&t.cfg);
    apply_presets(&t.fx.ctx(true)).await.unwrap();
    assert_eq!(read(&t.cfg), once);
    t.fx.cleanup().await;
}
