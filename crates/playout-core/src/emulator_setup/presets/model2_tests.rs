use std::path::PathBuf;

use indexmap::IndexMap;

use super::model2::{apply_presets, SYSTEM_ROOT_FOR_TESTS};
use super::test_support::Fx;
use super::types::{PresetContext, PresetDeferredError};
use crate::emulator_setup::ini::{read_ini_section, set_ini_values, IniStyle, SetIniValuesOptions};
use crate::emulator_setup::service_tests::capture_logs;

// PORT-NOTE: the TypeScript tests set `process.env.SystemRoot`; the environment is shared by the tests of the whole
// crate, which run at the same time, so the folder goes through model2.rs's per-thread seam instead.

/// An excerpt of the shipped 1.1a EMULATOR.INI.
fn shipped() -> String {
    [
        "[RomDirs]",
        "Dir1=roms",
        "",
        "[Renderer]",
        "FullScreenWidth=640",
        "FullScreenHeight=480",
        ";These options are configured from menus so don't touch",
        "FullMode=0\t",
        "AutoFull=0",
        "",
        "[Input]",
        "XInput=0\t\t\t;Enable support for Xbox360 compatible devices",
        "UseRawInput=0",
        "",
    ]
    .join("\r\n")
}

struct T {
    fx: Fx,
    ini: PathBuf,
}

/// Puts the per-thread SystemRoot back when the test ends.
struct RootGuard;

impl Drop for RootGuard {
    fn drop(&mut self) {
        SYSTEM_ROOT_FOR_TESTS.with(|r| *r.borrow_mut() = None);
    }
}

async fn setup() -> (T, RootGuard) {
    let fx = Fx::new("model2").await;
    let ini = fx.ctx(true).emu_dir.join("EMULATOR.INI");
    std::fs::create_dir_all(fx.dir().join("emu")).unwrap();
    std::fs::write(&ini, shipped()).unwrap();
    let windows = fx.dir().join("Windows");
    SYSTEM_ROOT_FOR_TESTS.with(|r| *r.borrow_mut() = Some(windows));
    (T { fx, ini }, RootGuard)
}

impl T {
    async fn section(&self, name: &str) -> Option<Vec<String>> {
        read_ini_section(&self.ini, name, None).await.unwrap()
    }

    fn text(&self) -> String {
        std::fs::read_to_string(&self.ini).unwrap()
    }

    fn install_direct_x(&self) {
        let dir = self.fx.dir().join("Windows").join("SysWOW64");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("xinput1_3.dll"), "").unwrap();
    }
}

fn lines(items: &[&str]) -> Option<Vec<String>> {
    Some(items.iter().map(|l| l.to_string()).collect())
}

fn is_deferred(result: &anyhow::Result<()>) -> bool {
    result
        .as_ref()
        .err()
        .is_some_and(|err| err.downcast_ref::<PresetDeferredError>().is_some())
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// `buffer.toString('latin1')`.
fn latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|b| *b as char).collect()
}

#[tokio::test]
async fn turns_on_autofull_and_xinput_when_the_directx_runtime_is_there() {
    let (t, _root) = setup().await;
    t.install_direct_x();
    apply_presets(&t.fx.ctx(true)).await.unwrap();
    assert_eq!(
        t.section("Renderer").await,
        lines(&[
            "FullScreenWidth=640",
            "FullScreenHeight=480",
            ";These options are configured from menus so don't touch",
            "FullMode=0\t",
            "AutoFull=1"
        ])
    );
    assert_eq!(
        t.section("Input").await,
        lines(&["XInput=1", "UseRawInput=0"])
    );
    assert_eq!(t.section("RomDirs").await, lines(&["Dir1=roms"]));
    t.fx.cleanup().await;
}

#[tokio::test]
async fn leaves_xinput_off_without_xinput1_3_dll_and_defers_then_turns_it_on_at_a_later_run() {
    let (t, _root) = setup().await;
    let (log, logs) = capture_logs();
    let ctx = PresetContext {
        log,
        ..t.fx.ctx(true)
    };
    assert!(is_deferred(&apply_presets(&ctx).await));
    assert!(t
        .section("Renderer")
        .await
        .unwrap()
        .contains(&"AutoFull=1".to_string()));
    assert_eq!(
        t.section("Input").await,
        lines(&[
            "XInput=0\t\t\t;Enable support for Xbox360 compatible devices",
            "UseRawInput=0"
        ])
    );
    assert!(logs.any(tracing::Level::WARN));

    // Still missing at the next launch: deferred again, nothing changes.
    assert!(is_deferred(&apply_presets(&t.fx.ctx(false)).await));

    // The DirectX runtime is installed later; the user turned fullscreen off meanwhile.
    t.install_direct_x();
    let mut values: IndexMap<String, String> = IndexMap::new();
    values.insert("AutoFull".into(), "0".into());
    set_ini_values(
        &t.ini,
        "Renderer",
        &values,
        Some(SetIniValuesOptions {
            style: Some(IniStyle::Tight),
            ..Default::default()
        }),
    )
    .await
    .unwrap();
    apply_presets(&t.fx.ctx(false)).await.unwrap();
    assert_eq!(
        t.section("Input").await,
        lines(&["XInput=1", "UseRawInput=0"])
    );
    assert!(t
        .section("Renderer")
        .await
        .unwrap()
        .contains(&"AutoFull=0".to_string()));
    t.fx.cleanup().await;
}

#[tokio::test]
async fn after_the_first_time_leaves_fullscreen_and_a_non_shipped_xinput_alone_and_never_creates_the_ini(
) {
    let (t, _root) = setup().await;
    t.install_direct_x();
    let custom = shipped().replacen("XInput=0\t\t\t;", "XInput=2\t\t\t;", 1);
    std::fs::write(&t.ini, &custom).unwrap();
    apply_presets(&t.fx.ctx(false)).await.unwrap();
    assert_eq!(t.text(), custom);

    // A file without the key gets none after the first time.
    let no_key = shipped().replacen(
        "XInput=0\t\t\t;Enable support for Xbox360 compatible devices\r\n",
        "",
        1,
    );
    std::fs::write(&t.ini, &no_key).unwrap();
    apply_presets(&t.fx.ctx(false)).await.unwrap();
    assert_eq!(t.text(), no_key);

    let other = Fx::new("model2-empty").await;
    let (log, logs) = capture_logs();
    let later = PresetContext {
        log,
        ..other.ctx(false)
    };
    apply_presets(&later).await.unwrap();
    assert!(!logs.any(tracing::Level::WARN));
    apply_presets(&other.ctx(true)).await.unwrap();
    assert!(!other.dir().join("emu").join("EMULATOR.INI").exists());
    other.cleanup().await;
    t.fx.cleanup().await;
}

#[tokio::test]
async fn keeps_the_ansi_bytes_of_emulator_ini() {
    let (t, _root) = setup().await;
    t.install_direct_x();
    // Windows-1252 'é' (0xE9) in a comment, as a localized EMULATOR.INI could have it.
    let ansi: Vec<u8> = shipped()
        .replacen("[RomDirs]", "[RomDirs]\r\n;Dir2=C:/Jeux/\u{e9}t\u{e9}", 1)
        .chars()
        .map(|c| c as u32 as u8)
        .collect();
    std::fs::write(&t.ini, ansi).unwrap();
    apply_presets(&t.fx.ctx(true)).await.unwrap();
    let bytes = std::fs::read(&t.ini).unwrap();
    assert!(contains_bytes(&bytes, &[0x2f, 0xe9, 0x74, 0xe9]));
    assert!(!contains_bytes(&bytes, &[0xef, 0xbf, 0xbd]));
    assert!(latin1(&bytes).contains("AutoFull=1"));
    assert!(latin1(&bytes).contains("XInput=1"));
    t.fx.cleanup().await;
}
