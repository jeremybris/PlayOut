use std::path::PathBuf;

use super::ppsspp::{apply_presets, menu_pause, PAUSE_CHORD};
use super::test_support::Fx;
use super::types::PresetDeferredError;
use crate::emulator_setup::ini::read_ini_section;

struct T {
    fx: Fx,
    ini: PathBuf,
    controls: PathBuf,
}

async fn setup() -> T {
    let fx = Fx::new("ppsspp").await;
    let system = fx
        .ctx(true)
        .emu_dir
        .join("memstick")
        .join("PSP")
        .join("SYSTEM");
    std::fs::create_dir_all(&system).unwrap();
    T {
        fx,
        ini: system.join("ppsspp.ini"),
        controls: system.join("controls.ini"),
    }
}

impl T {
    async fn section(&self, name: &str) -> Option<Vec<String>> {
        read_ini_section(&self.ini, name, None).await.unwrap()
    }
}

fn lines(items: &[&str]) -> Option<Vec<String>> {
    Some(items.iter().map(|l| l.to_string()).collect())
}

fn read(path: &PathBuf) -> String {
    std::fs::read_to_string(path).unwrap()
}

/// The [ControlMapping] lines of a controls.ini PPSSPP 1.20.4 wrote (from the installed one).
fn controls() -> String {
    [
        "[ControlMapping]",
        "Start = 1-62,20-108,10-197",
        "Select = 1-50,20-109,10-196",
        "Pause = 1-111,20-4034,20-3,20-4046,10-109,10-104,10-4034",
        "Pause (no menu) = 1-138",
        "",
    ]
    .join("\r\n")
}

#[tokio::test]
async fn sets_fullscreen_the_first_time_merging_into_the_existing_ini_then_waits_for_controls_ini()
{
    let t = setup().await;
    std::fs::write(
        &t.ini,
        "[General]\r\nCurrentDirectory = D:/psp\r\n[Graphics]\r\nFullScreen = False\r\nVSync = True\r\n",
    )
    .unwrap();
    // PPSSPP writes controls.ini when it first closes: until then the menu step is retried at the next launch.
    let err = apply_presets(&t.fx.ctx(true)).await.unwrap_err();
    assert!(err.downcast_ref::<PresetDeferredError>().is_some());
    assert_eq!(
        t.section("General").await,
        lines(&["CurrentDirectory = D:/psp"])
    );
    assert_eq!(
        t.section("Graphics").await,
        lines(&["FullScreen = True", "VSync = True"])
    );
    assert!(!t.controls.exists());
    t.fx.cleanup().await;
}

#[tokio::test]
async fn never_creates_controls_ini_and_leaves_fullscreen_alone_later() {
    let t = setup().await;
    std::fs::write(&t.ini, "[Graphics]\r\nFullScreen = False\r\n").unwrap();
    apply_presets(&t.fx.ctx(false)).await.unwrap();
    assert_eq!(read(&t.ini), "[Graphics]\r\nFullScreen = False\r\n");
    assert!(!t.controls.exists());
    t.fx.cleanup().await;
}

#[tokio::test]
async fn opens_the_pause_screen_on_start_select_instead_of_guide_in_the_file_ppsspp_wrote_once() {
    let t = setup().await;
    std::fs::write(&t.controls, controls()).unwrap();
    // An install from presets version 1: the deferred-free rerun with firstTime false.
    apply_presets(&t.fx.ctx_from(false, 1)).await.unwrap();
    let text = read(&t.controls);
    assert_eq!(
        text,
        controls().replacen(
            "Pause = 1-111,20-4034,20-3,20-4046,10-109,10-104,10-4034",
            &format!("Pause = 1-111,20-4034,20-4046,10-109,10-104,10-4034,{PAUSE_CHORD}"),
            1
        )
    );
    // Every other mapping, and "Pause (no menu)", stay.
    assert!(text.contains("Start = 1-62,20-108,10-197"));
    assert!(text.contains("Pause (no menu) = 1-138"));
    apply_presets(&t.fx.ctx_from(false, 1)).await.unwrap();
    assert_eq!(read(&t.controls), text);
    t.fx.cleanup().await;
}

#[tokio::test]
async fn leaves_a_pause_mapping_the_user_changed() {
    let t = setup().await;
    let own = controls().replacen("20-4034,20-3,", "20-4034,", 1);
    std::fs::write(&t.controls, &own).unwrap();
    apply_presets(&t.fx.ctx_from(false, 1)).await.unwrap();
    assert_eq!(read(&t.controls), own);
    assert_eq!(menu_pause("1-111"), None);
    t.fx.cleanup().await;
}
