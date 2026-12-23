use std::path::PathBuf;

use super::mgba::{apply_presets, MGBA_PAD_LINES, MGBA_PAD_SECTIONS};
use super::test_support::Fx;
use crate::emulator_setup::ini::read_ini_section;

struct T {
    fx: Fx,
    ini: PathBuf,
}

async fn setup() -> T {
    let fx = Fx::new("mgba").await;
    let ini = fx.ctx(true).emu_dir.join("config.ini");
    T { fx, ini }
}

impl T {
    async fn section(&self, name: &str) -> Option<Vec<String>> {
        read_ini_section(&self.ini, name, None).await.unwrap()
    }

    fn text(&self) -> String {
        std::fs::read_to_string(&self.ini).unwrap()
    }
}

fn lines(items: &[&str]) -> Option<Vec<String>> {
    Some(items.iter().map(|l| l.to_string()).collect())
}

/// `/[^\r]\n/`: a line feed that does not follow a carriage return (nor start the text).
fn has_lone_lf(text: &str) -> bool {
    let bytes = text.as_bytes();
    (1..bytes.len()).any(|i| bytes[i] == b'\n' && bytes[i - 1] != b'\r')
}

#[tokio::test]
async fn turns_on_fullscreen_and_writes_the_pad_sections_into_a_fresh_config() {
    let t = setup().await;
    apply_presets(&t.fx.ctx(true)).await.unwrap();
    assert_eq!(t.section("ports.qt").await, lines(&["fullscreen=1"]));
    for s in MGBA_PAD_SECTIONS {
        assert_eq!(t.section(s).await, lines(&MGBA_PAD_LINES));
    }
    assert!(t
        .section("gba.input-profile.XInput Controller #4")
        .await
        .is_some());
    t.fx.cleanup().await;
}

#[tokio::test]
async fn merges_into_an_existing_config_and_keeps_a_mapping_the_user_made() {
    let t = setup().await;
    std::fs::create_dir_all(t.fx.dir().join("emu")).unwrap();
    let original = [
        "[ports.qt]",
        "savegamePath=D:\\saves",
        "fullscreen=0",
        "",
        "[gba.input.SDLB]",
        "keyA=3",
        "",
        "[gba.input.QT_K]",
        "keyA=88",
        "",
    ]
    .join("\r\n");
    std::fs::write(&t.ini, original).unwrap();
    apply_presets(&t.fx.ctx(true)).await.unwrap();
    assert_eq!(
        t.section("ports.qt").await,
        lines(&["savegamePath=D:\\saves", "fullscreen=1"])
    );
    assert_eq!(t.section("gba.input.SDLB").await, lines(&["keyA=3"]));
    assert_eq!(t.section("gba.input.QT_K").await, lines(&["keyA=88"]));
    assert_eq!(
        t.section("gba.input-profile.XInput Controller #1").await,
        lines(&MGBA_PAD_LINES)
    );
    assert!(!has_lone_lf(&t.text()));
    t.fx.cleanup().await;
}

#[tokio::test]
async fn leaves_fullscreen_alone_after_the_first_time_and_is_idempotent() {
    let t = setup().await;
    apply_presets(&t.fx.ctx(true)).await.unwrap();
    std::fs::write(&t.ini, t.text().replacen("fullscreen=1", "fullscreen=0", 1)).unwrap();
    let before = t.text();
    apply_presets(&t.fx.ctx(false)).await.unwrap();
    apply_presets(&t.fx.ctx(false)).await.unwrap();
    assert_eq!(t.text(), before);
    t.fx.cleanup().await;
}
