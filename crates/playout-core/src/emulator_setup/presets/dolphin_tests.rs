use std::path::{Path, PathBuf};

use super::dolphin::{apply_presets, is_default_pad_section, GC_PAD_LINES};
use super::keys::ini_value;
use super::test_support::context;
use super::types::PresetContext;
use crate::emulator_setup::ini::read_ini_section;

struct T {
    _tmp: tempfile::TempDir,
    dir: PathBuf,
    e: PathBuf,
    cfg: PathBuf,
}

fn setup() -> T {
    let tmp = tempfile::Builder::new()
        .prefix("playout-dolphin-")
        .tempdir()
        .unwrap();
    let dir = tmp.path().to_path_buf();
    let e = dir.join("Dolphin");
    let cfg = e.join("User").join("Config");
    T {
        _tmp: tmp,
        dir,
        e,
        cfg,
    }
}

impl T {
    fn ctx(&self, first_time: bool) -> PresetContext {
        context(&self.e, &self.dir.join("Data"), first_time)
    }
}

fn text(p: &Path) -> String {
    std::fs::read_to_string(p).unwrap()
}

async fn section(file: &Path, name: &str) -> Option<Vec<String>> {
    read_ini_section(file, name, None).await.unwrap()
}

fn iv(lines: &Option<Vec<String>>, key: &str) -> Option<String> {
    ini_value(lines.as_deref(), key)
}

fn some(value: &str) -> Option<String> {
    Some(value.to_string())
}

fn lines(items: &[&str]) -> Vec<String> {
    items.iter().map(|l| l.to_string()).collect()
}

#[tokio::test]
async fn writes_fullscreen_analytics_four_xinput_gc_pads_ports_2_4_and_four_wii_remotes_on_a_fresh_install(
) {
    let t = setup();
    std::fs::create_dir_all(&t.cfg).unwrap();
    std::fs::write(t.cfg.join("Dolphin.ini"), "[General]\r\nISOPaths = 2\r\n").unwrap();
    apply_presets(&t.ctx(true)).await.unwrap();

    let dolphin = t.cfg.join("Dolphin.ini");
    assert_eq!(
        iv(&section(&dolphin, "General").await, "ISOPaths"),
        some("2")
    );
    assert_eq!(
        iv(&section(&dolphin, "Display").await, "Fullscreen"),
        some("True")
    );
    assert_eq!(
        iv(&section(&dolphin, "Analytics").await, "PermissionAsked"),
        some("True")
    );
    assert_eq!(iv(&section(&dolphin, "Analytics").await, "Enabled"), None);
    let core = section(&dolphin, "Core").await;
    assert_eq!(iv(&core, "SIDevice0"), None);
    for n in [1, 2, 3] {
        assert_eq!(iv(&core, &format!("SIDevice{n}")), some("6"));
    }

    let gc = t.cfg.join("GCPadNew.ini");
    for n in [0, 1, 2, 3] {
        let s = section(&gc, &format!("GCPad{}", n + 1)).await;
        let mut expected = vec![format!("Device = XInput/{n}/Gamepad")];
        expected.extend(GC_PAD_LINES.iter().map(|l| l.to_string()));
        assert_eq!(s, Some(expected));
    }
    assert!(text(&gc).contains("Buttons/B = `Button X`\r\n"));
    let wii = t.cfg.join("WiimoteNew.ini");
    for n in [0, 1, 2, 3] {
        let s = section(&wii, &format!("Wiimote{}", n + 1)).await;
        assert_eq!(iv(&s, "Device"), Some(format!("XInput/{n}/Gamepad")));
        assert_eq!(iv(&s, "Extension"), some("Nunchuk"));
        assert_eq!(iv(&s, "Source"), None);
        assert_eq!(iv(&s, "Classic/Buttons/A"), some("`Button B`"));
    }
}

#[tokio::test]
async fn is_idempotent() {
    let t = setup();
    apply_presets(&t.ctx(true)).await.unwrap();
    let all = |t: &T| -> Vec<String> {
        ["Dolphin.ini", "GCPadNew.ini", "WiimoteNew.ini"]
            .iter()
            .map(|f| text(&t.cfg.join(f)))
            .collect()
    };
    let before = all(&t);
    apply_presets(&t.ctx(true)).await.unwrap();
    apply_presets(&t.ctx(false)).await.unwrap();
    assert_eq!(all(&t), before);
}

#[tokio::test]
async fn sets_fullscreen_only_the_first_time_and_never_over_an_existing_value() {
    let t = setup();
    apply_presets(&t.ctx(false)).await.unwrap();
    let dolphin = t.cfg.join("Dolphin.ini");
    assert_eq!(iv(&section(&dolphin, "Display").await, "Fullscreen"), None);
    assert_eq!(
        iv(&section(&dolphin, "Analytics").await, "PermissionAsked"),
        some("True")
    );

    std::fs::write(&dolphin, "[Display]\r\nFullscreen = False\r\n").unwrap();
    apply_presets(&t.ctx(true)).await.unwrap();
    assert_eq!(
        iv(&section(&dolphin, "Display").await, "Fullscreen"),
        some("False")
    );
}

#[tokio::test]
async fn replaces_dolphins_keyboard_default_sections_but_keeps_the_users_own_mapping() {
    let t = setup();
    std::fs::create_dir_all(&t.cfg).unwrap();
    let gc = t.cfg.join("GCPadNew.ini");
    std::fs::write(
        &gc,
        [
            "[GCPad1]",
            "Device = DInput/0/Keyboard Mouse",
            "Buttons/A = `X`",
            "Buttons/B = `Z`",
            "Buttons/X = `C`",
            "Buttons/Y = `S`",
            "Buttons/Z = `D`",
            "Buttons/Start = `RETURN`",
            "Main Stick/Up = `UP`",
            "Main Stick/Down = `DOWN`",
            "Main Stick/Left = `LEFT`",
            "Main Stick/Right = `RIGHT`",
            "C-Stick/Up = `I`",
            "C-Stick/Down = `K`",
            "C-Stick/Left = `J`",
            "C-Stick/Right = `L`",
            "Triggers/L = `Q`",
            "Triggers/R = `W`",
            "D-Pad/Up = `T`",
            "D-Pad/Down = `G`",
            "D-Pad/Left = `F`",
            "D-Pad/Right = `H`",
            "[GCPad2]",
            "Device = SDL/0/DualSense Wireless Controller",
            "Buttons/A = `Button S`",
            "[GCPad3]",
            "Device = DInput/0/Keyboard Mouse",
            "Buttons/A = `P`",
            "[GCPad4]",
            "Device = DInput/0/Keyboard Mouse",
            "",
        ]
        .join("\r\n"),
    )
    .unwrap();
    let wii = t.cfg.join("WiimoteNew.ini");
    std::fs::write(
        &wii,
        "[Wiimote1]\r\nDevice = DInput/0/Keyboard Mouse\r\nSource = 2\r\nExtension = Classic\r\n",
    )
    .unwrap();
    apply_presets(&t.ctx(true)).await.unwrap();

    assert_eq!(
        iv(&section(&gc, "GCPad1").await, "Device"),
        some("XInput/0/Gamepad")
    );
    assert_eq!(
        section(&gc, "GCPad2").await,
        Some(lines(&[
            "Device = SDL/0/DualSense Wireless Controller",
            "Buttons/A = `Button S`"
        ]))
    );
    assert_eq!(iv(&section(&gc, "GCPad3").await, "Buttons/A"), some("`P`"));
    assert_eq!(
        iv(&section(&gc, "GCPad4").await, "Device"),
        some("XInput/3/Gamepad")
    );
    let core = section(&t.cfg.join("Dolphin.ini"), "Core").await;
    assert_eq!(iv(&core, "SIDevice1"), None);
    assert_eq!(iv(&core, "SIDevice2"), None);
    assert_eq!(iv(&core, "SIDevice3"), some("6"));

    let w1 = section(&wii, "Wiimote1").await;
    assert_eq!(iv(&w1, "Device"), some("XInput/0/Gamepad"));
    assert_eq!(iv(&w1, "Source"), some("2"));
    assert_eq!(iv(&w1, "Extension"), some("Classic"));
}

#[tokio::test]
async fn does_not_switch_on_a_gc_port_the_user_already_set() {
    let t = setup();
    std::fs::create_dir_all(&t.cfg).unwrap();
    std::fs::write(t.cfg.join("Dolphin.ini"), "[Core]\r\nSIDevice2 = 12\r\n").unwrap();
    apply_presets(&t.ctx(true)).await.unwrap();
    let core = section(&t.cfg.join("Dolphin.ini"), "Core").await;
    assert_eq!(iv(&core, "SIDevice2"), some("12"));
    assert_eq!(iv(&core, "SIDevice1"), some("6"));
}

#[test]
fn recognises_default_pad_sections() {
    let d: &[(&str, &str)] = &[("Buttons/A", "X"), ("Buttons/B", "Z")];
    assert!(is_default_pad_section(None, d));
    assert!(is_default_pad_section(Some(&[]), d));
    assert!(is_default_pad_section(
        Some(&lines(&["Buttons/A = `X`", "Buttons/B = `Z`"])),
        d
    ));
    assert!(!is_default_pad_section(
        Some(&lines(&["Buttons/A = `X`"])),
        d
    ));
    assert!(!is_default_pad_section(
        Some(&lines(&["Device = XInput/0/Gamepad"])),
        d
    ));
}
