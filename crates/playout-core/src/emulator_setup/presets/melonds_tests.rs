use std::path::PathBuf;

use super::melonds::{apply_presets, joystick_unmapped, MELONDS_JOYSTICK};
use super::test_support::context;
use super::types::PresetContext;

struct T {
    _tmp: tempfile::TempDir,
    dir: PathBuf,
    e: PathBuf,
    toml: PathBuf,
}

fn setup() -> T {
    let tmp = tempfile::Builder::new()
        .prefix("playout-melonds-")
        .tempdir()
        .unwrap();
    let dir = tmp.path().to_path_buf();
    let e = dir.join("melonDS");
    let toml = e.join("melonDS.toml");
    T {
        _tmp: tmp,
        dir,
        e,
        toml,
    }
}

impl T {
    fn ctx(&self, first_time: bool) -> PresetContext {
        context(&self.e, &self.dir.join("Data"), first_time)
    }

    fn text(&self) -> String {
        std::fs::read_to_string(&self.toml).unwrap()
    }

    fn write(&self, text: &str) {
        std::fs::create_dir_all(&self.e).unwrap();
        std::fs::write(&self.toml, text).unwrap();
    }
}

#[test]
fn computes_the_combined_hat_stick_values() {
    assert_eq!(MELONDS_JOYSTICK["Up"], 17891585);
    assert_eq!(MELONDS_JOYSTICK["Down"], 16843012);
    assert_eq!(MELONDS_JOYSTICK["Left"], 1114376);
    assert_eq!(MELONDS_JOYSTICK["Right"], 65794);
}

#[tokio::test]
async fn merges_joystick_id_and_the_joystick_table_as_integers_into_the_paths_playout_wrote() {
    let t = setup();
    t.write(
        "[Instance0]\nSaveFilePath = \"D:/saves\"\n\n[DS]\nBIOS9Path = \"D:/bios/bios9.bin\"\n",
    );
    apply_presets(&t.ctx(true)).await.unwrap();
    assert_eq!(
        t.text(),
        [
            "[Instance0]",
            "SaveFilePath = \"D:/saves\"",
            "JoystickID = 0",
            "",
            "[DS]",
            "BIOS9Path = \"D:/bios/bios9.bin\"",
            "",
            "[Instance0.Joystick]",
            "A = 1",
            "B = 0",
            "X = 3",
            "Y = 2",
            "L = 4",
            "R = 5",
            "Select = 6",
            "Start = 7",
            "Up = 17891585",
            "Down = 16843012",
            "Left = 1114376",
            "Right = 65794",
            "",
        ]
        .join("\n")
    );
}

#[tokio::test]
async fn is_idempotent_and_creates_the_file_when_missing() {
    let t = setup();
    apply_presets(&t.ctx(true)).await.unwrap();
    let before = t.text();
    assert!(before.contains("[Instance0.Joystick]"));
    apply_presets(&t.ctx(false)).await.unwrap();
    assert_eq!(t.text(), before);
}

#[tokio::test]
async fn replaces_melondss_all_minus_1_table_but_keeps_hotkeys_and_an_existing_joystick_id() {
    let t = setup();
    let mut lines: Vec<String> = vec![
        "[Instance0]".into(),
        "JoystickID = 2".into(),
        "".into(),
        "[Instance0.Joystick]".into(),
    ];
    lines.extend(MELONDS_JOYSTICK.keys().map(|k| format!("{k} = -1")));
    lines.push("HK_Lid = -1".into());
    lines.push("".into());
    t.write(&lines.join("\r\n"));
    apply_presets(&t.ctx(true)).await.unwrap();
    let text = t.text();
    assert!(text.contains("JoystickID = 2\r\n"));
    assert!(!text.contains("JoystickID = 0"));
    assert!(text.contains("A = 1\r\n"));
    assert!(text.contains("Up = 17891585\r\n"));
    assert!(text.contains("HK_Lid = -1\r\n"));
    assert_eq!(text.lines().filter(|l| l.starts_with("A = ")).count(), 1);
}

#[tokio::test]
async fn keeps_a_joystick_mapping_the_user_made() {
    let t = setup();
    let mine = "[Instance0.Joystick]\nA = 0\nB = -1\n";
    t.write(mine);
    apply_presets(&t.ctx(true)).await.unwrap();
    assert_eq!(t.text(), mine);
    let lines: Vec<String> = mine.split('\n').map(str::to_string).collect();
    assert!(!joystick_unmapped(&lines));
}
