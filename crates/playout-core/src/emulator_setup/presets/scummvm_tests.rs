use std::path::PathBuf;

use super::scummvm::apply_presets;
use super::test_support::Fx;
use crate::emulator_setup::ini::read_ini_section;

struct T {
    fx: Fx,
    ini: PathBuf,
}

async fn setup() -> T {
    let fx = Fx::new("scummvm").await;
    let ini = fx.ctx(true).emu_dir.join("scummvm.ini");
    std::fs::create_dir_all(fx.dir().join("emu")).unwrap();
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

#[tokio::test]
async fn turns_on_fullscreen_and_suppresses_the_update_dialog() {
    let t = setup().await;
    std::fs::write(
        &t.ini,
        "[scummvm]\r\nsavepath=D:\\saves\r\n\r\n[monkey]\r\nfullscreen=false\r\n",
    )
    .unwrap();
    apply_presets(&t.fx.ctx(true)).await.unwrap();
    assert_eq!(
        t.section("scummvm").await,
        lines(&[
            "savepath=D:\\saves",
            "fullscreen=true",
            "updates_check=0",
            "joystick_num=0"
        ])
    );
    assert_eq!(t.section("monkey").await, lines(&["fullscreen=false"]));
    t.fx.cleanup().await;
}

#[tokio::test]
async fn keeps_the_update_answer_the_joystick_choice_and_a_later_fullscreen_choice() {
    let t = setup().await;
    let saved = "[scummvm]\r\nfullscreen=false\r\nupdates_check=604800\r\njoystick_num=-1\r\n";
    std::fs::write(&t.ini, saved).unwrap();
    apply_presets(&t.fx.ctx(false)).await.unwrap();
    assert_eq!(t.text(), saved);
    apply_presets(&t.fx.ctx(true)).await.unwrap();
    assert_eq!(
        t.text(),
        saved.replacen("fullscreen=false", "fullscreen=true", 1)
    );
    t.fx.cleanup().await;
}
