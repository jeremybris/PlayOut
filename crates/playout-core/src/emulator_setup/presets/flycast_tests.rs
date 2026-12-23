use std::path::PathBuf;

use super::flycast::apply_presets;
use super::test_support::Fx;
use crate::emulator_setup::ini::read_ini_section;

struct T {
    fx: Fx,
    cfg: PathBuf,
}

async fn setup() -> T {
    let fx = Fx::new("flycast").await;
    let cfg = fx.dir().join("emu").join("emu.cfg");
    std::fs::create_dir_all(fx.dir().join("emu")).unwrap();
    T { fx, cfg }
}

impl T {
    async fn section(&self, name: &str) -> Option<Vec<String>> {
        read_ini_section(&self.cfg, name, None).await.unwrap()
    }

    fn text(&self) -> String {
        std::fs::read_to_string(&self.cfg).unwrap()
    }
}

fn lines(items: &[&str]) -> Option<Vec<String>> {
    Some(items.iter().map(|l| l.to_string()).collect())
}

#[tokio::test]
async fn turns_on_fullscreen_and_plugs_controllers_into_ports_b_d() {
    let t = setup().await;
    std::fs::write(&t.cfg, "[config]\r\nDreamcast.SavePath = D:\\saves\r\n").unwrap();
    apply_presets(&t.fx.ctx(true)).await.unwrap();
    assert_eq!(
        t.section("config").await,
        lines(&["Dreamcast.SavePath = D:\\saves"])
    );
    assert_eq!(t.section("window").await, lines(&["fullscreen = yes"]));
    assert_eq!(
        t.section("input").await,
        lines(&["device2 = 0", "device3 = 0", "device4 = 0"])
    );
    t.fx.cleanup().await;
}

#[tokio::test]
async fn replaces_the_saved_default_none_the_first_time_and_keeps_user_choices_later() {
    let t = setup().await;
    let saved = [
        "[input]",
        "device1 = 0",
        "device2 = 10",
        "device2.1 = 10",
        "device3 = 1",
        "device4 = 10",
        "",
        "[window]",
        "fullscreen = no",
        "",
    ]
    .join("\r\n");
    std::fs::write(&t.cfg, &saved).unwrap();
    apply_presets(&t.fx.ctx(false)).await.unwrap();
    assert_eq!(t.text(), saved);
    apply_presets(&t.fx.ctx(true)).await.unwrap();
    assert_eq!(
        t.section("input").await,
        lines(&[
            "device1 = 0",
            "device2 = 0",
            "device2.1 = 10",
            "device3 = 1",
            "device4 = 0"
        ])
    );
    assert_eq!(t.section("window").await, lines(&["fullscreen = yes"]));
    t.fx.cleanup().await;
}

#[tokio::test]
async fn is_idempotent() {
    let t = setup().await;
    apply_presets(&t.fx.ctx(true)).await.unwrap();
    let once = t.text();
    apply_presets(&t.fx.ctx(true)).await.unwrap();
    apply_presets(&t.fx.ctx(false)).await.unwrap();
    assert_eq!(t.text(), once);
    t.fx.cleanup().await;
}
