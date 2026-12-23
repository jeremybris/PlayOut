use std::path::PathBuf;

use super::azahar::{apply_presets, has_controller_mapping, AZAHAR_BINDINGS};
use super::keys::ini_value;
use super::test_support::context;
use super::types::PresetContext;
use crate::emulator_setup::ini::read_ini_section;

struct T {
    _tmp: tempfile::TempDir,
    dir: PathBuf,
    e: PathBuf,
    ini: PathBuf,
}

fn setup() -> T {
    let tmp = tempfile::Builder::new()
        .prefix("playout-azahar-")
        .tempdir()
        .unwrap();
    let dir = tmp.path().to_path_buf();
    let e = dir.join("Azahar");
    let ini = e.join("user").join("config").join("qt-config.ini");
    T {
        _tmp: tmp,
        dir,
        e,
        ini,
    }
}

impl T {
    fn ctx(&self, first_time: bool) -> PresetContext {
        context(&self.e, &self.dir.join("Data"), first_time)
    }

    async fn section(&self, name: &str) -> Option<Vec<String>> {
        read_ini_section(&self.ini, name, None).await.unwrap()
    }

    fn text(&self) -> String {
        std::fs::read_to_string(&self.ini).unwrap()
    }

    fn write(&self, text: &str) {
        std::fs::create_dir_all(self.e.join("user").join("config")).unwrap();
        std::fs::write(&self.ini, text).unwrap();
    }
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
async fn writes_fullscreen_the_update_check_switch_and_an_sdl_all_controllers_profile_on_a_fresh_install(
) {
    let t = setup();
    apply_presets(&t.ctx(true)).await.unwrap();
    let ui = t.section("UI").await;
    assert_eq!(iv(&ui, "fullscreen\\default"), some("false"));
    assert_eq!(iv(&ui, "fullscreen"), some("true"));
    let misc = t.section("Miscellaneous").await;
    assert_eq!(iv(&misc, "check_for_update_on_start"), some("false"));

    let c = t.section("Controls").await;
    assert_eq!(iv(&c, "profile"), some("0"));
    assert_eq!(iv(&c, "profiles\\size"), some("1"));
    assert_eq!(iv(&c, "profiles\\1\\name"), some("Default"));
    assert_eq!(iv(&c, "profiles\\1\\input_maptype"), some("0"));
    assert_eq!(
        iv(&c, "profiles\\1\\button_a"),
        some("\"api:controller,button:1,engine:sdl,guid:0,maptype:all,port:0\"")
    );
    assert_eq!(iv(&c, "profiles\\1\\button_zr\\default"), some("false"));
    assert_eq!(
        iv(&c, "profiles\\1\\button_zr"),
        some("\"api:controller,axis:5,direction:+,engine:sdl,guid:0,maptype:all,port:0,threshold:0.500000\"")
    );
    assert_eq!(
        iv(&c, "profiles\\1\\c_stick"),
        some("\"api:controller,axis_x:2,axis_y:3,deadzone:0.100000,engine:sdl,guid:0,maptype:all,port:0\"")
    );
    assert_eq!(iv(&c, "profiles\\1\\button_debug"), None);
    assert!(t.text().contains("\r\n"));
}

#[tokio::test]
async fn is_idempotent() {
    let t = setup();
    apply_presets(&t.ctx(true)).await.unwrap();
    let before = t.text();
    apply_presets(&t.ctx(true)).await.unwrap();
    apply_presets(&t.ctx(false)).await.unwrap();
    assert_eq!(t.text(), before);
}

#[tokio::test]
async fn leaves_fullscreen_alone_after_the_first_time_and_keeps_an_explicit_choice() {
    let t = setup();
    apply_presets(&t.ctx(false)).await.unwrap();
    assert_eq!(iv(&t.section("UI").await, "fullscreen"), None);

    t.write("[UI]\r\nfullscreen\\default=false\r\nfullscreen=false\r\n");
    apply_presets(&t.ctx(true)).await.unwrap();
    assert_eq!(iv(&t.section("UI").await, "fullscreen"), some("false"));

    t.write("[UI]\r\nfullscreen\\default=true\r\nfullscreen=false\r\n");
    apply_presets(&t.ctx(true)).await.unwrap();
    let ui = t.section("UI").await;
    assert_eq!(iv(&ui, "fullscreen\\default"), some("false"));
    assert_eq!(iv(&ui, "fullscreen"), some("true"));
}

#[tokio::test]
async fn replaces_azahars_default_keyboard_profile_1_and_keeps_the_selected_profile_and_other_profiles(
) {
    let t = setup();
    t.write(
        &[
            "[Controls]",
            "profile\\default=false",
            "profile=0",
            "profiles\\1\\button_a\\default=true",
            "profiles\\1\\button_a=\"code:65,engine:keyboard\"",
            "profiles\\1\\circle_pad\\default=true",
            "profiles\\1\\circle_pad=\"down:code$016777237$1engine$0keyboard,engine:analog_from_button\"",
            "profiles\\1\\name\\default=false",
            "profiles\\1\\name=Mine",
            "profiles\\2\\name=Other",
            "profiles\\size=2",
            "",
            "[Miscellaneous]",
            "check_for_update_on_start\\default=true",
            "check_for_update_on_start=true",
            "",
        ]
        .join("\r\n"),
    );
    apply_presets(&t.ctx(false)).await.unwrap();
    let c = t.section("Controls").await;
    assert_eq!(iv(&c, "profile"), some("0"));
    assert_eq!(iv(&c, "profiles\\size"), some("2"));
    assert_eq!(iv(&c, "profiles\\1\\name"), some("Mine"));
    assert_eq!(iv(&c, "profiles\\2\\name"), some("Other"));
    assert_eq!(iv(&c, "profiles\\1\\button_a\\default"), some("false"));
    assert_eq!(
        iv(&c, "profiles\\1\\button_a"),
        Some(AZAHAR_BINDINGS["button_a"].clone())
    );
    assert_eq!(
        iv(
            &t.section("Miscellaneous").await,
            "check_for_update_on_start"
        ),
        some("true")
    );
}

#[tokio::test]
async fn keeps_a_controller_mapping_the_user_made() {
    let t = setup();
    let mine = "profiles\\1\\button_a=\"button:1,engine:sdl,guid:abc,port:0\"";
    t.write(&format!(
        "[Controls]\r\nprofiles\\1\\button_a\\default=false\r\n{mine}\r\nprofiles\\size=1\r\n"
    ));
    apply_presets(&t.ctx(true)).await.unwrap();
    let c = t.section("Controls").await;
    assert!(c.as_ref().unwrap().contains(&mine.to_string()));
    assert_eq!(iv(&c, "profiles\\1\\button_b"), None);
}

#[tokio::test]
async fn keeps_a_keyboard_layout_the_user_customised_in_profile_1() {
    let t = setup();
    let mine = "profiles\\1\\button_a=\"code:90,engine:keyboard\"";
    t.write(
        &[
            "[Controls]",
            "profiles\\1\\button_a\\default=false",
            mine,
            "profiles\\1\\button_b\\default=true",
            "profiles\\1\\button_b=\"code:83,engine:keyboard\"",
            "profiles\\size=1",
            "",
        ]
        .join("\r\n"),
    );
    apply_presets(&t.ctx(true)).await.unwrap();
    let c = t.section("Controls").await;
    assert!(c.as_ref().unwrap().contains(&mine.to_string()));
    assert_eq!(
        iv(&c, "profiles\\1\\button_b"),
        some("\"code:83,engine:keyboard\"")
    );
    assert_eq!(iv(&c, "profiles\\1\\input_maptype"), None);
}

#[tokio::test]
async fn leaves_profile_1_alone_while_another_profile_is_selected() {
    let t = setup();
    t.write(
        &[
            "[Controls]",
            "profile\\default=false",
            "profile=1",
            "profiles\\1\\button_a\\default=true",
            "profiles\\1\\button_a=\"code:65,engine:keyboard\"",
            "profiles\\2\\name=Other",
            "profiles\\size=2",
            "",
        ]
        .join("\r\n"),
    );
    apply_presets(&t.ctx(true)).await.unwrap();
    let c = t.section("Controls").await;
    assert_eq!(iv(&c, "profile"), some("1"));
    assert_eq!(iv(&c, "profiles\\1\\button_a\\default"), some("true"));
    assert_eq!(
        iv(&c, "profiles\\1\\button_a"),
        some("\"code:65,engine:keyboard\"")
    );
    assert_eq!(iv(&c, "profiles\\1\\button_b"), None);
}

#[test]
fn treats_profile_1_as_unmapped_only_when_every_binding_is_absent_empty_or_flagged_default() {
    let with = |extra: &[&str]| {
        let mut all = lines(&["profiles\\size=1"]);
        all.extend(lines(extra));
        all
    };
    assert!(!has_controller_mapping(Some(&with(&[]))));
    assert!(!has_controller_mapping(Some(&with(&[
        "profiles\\1\\button_a="
    ]))));
    assert!(!has_controller_mapping(Some(&with(&[
        "profiles\\1\\button_a\\default=true",
        "profiles\\1\\button_a=\"code:65,engine:keyboard\"",
    ]))));
    assert!(has_controller_mapping(Some(&with(&[
        "profiles\\1\\button_a=\"code:90,engine:keyboard\""
    ]))));
    assert!(has_controller_mapping(Some(&with(&[
        "profiles\\1\\circle_pad\\default=false",
        "profiles\\1\\circle_pad=\"engine:analog_from_button,up:code$090\"",
    ]))));
}

#[test]
fn treats_a_profile_array_without_size_as_unmapped() {
    assert!(!has_controller_mapping(None));
    assert!(!has_controller_mapping(Some(&lines(&[
        "profiles\\1\\button_a=\"engine:sdl\""
    ]))));
    assert!(has_controller_mapping(Some(&lines(&[
        "profiles\\size=1",
        "profiles\\1\\button_a=\"engine:sdl\""
    ]))));
}
