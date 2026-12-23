use std::path::PathBuf;

use super::mame::apply_presets;
use super::test_support::Fx;

struct T {
    fx: Fx,
    ini: PathBuf,
}

async fn setup() -> T {
    let fx = Fx::new("mame").await;
    let ini = fx.dir().join("emu").join("mame.ini");
    std::fs::create_dir_all(fx.dir().join("emu")).unwrap();
    T { fx, ini }
}

impl T {
    fn text(&self) -> String {
        std::fs::read_to_string(&self.ini).unwrap()
    }
}

/// A mame.ini option line as MAME writes it (name padded to 26 columns).
fn opt(name: &str, value: &str) -> String {
    format!("{name:<26}{value}")
}

#[tokio::test]
async fn writes_window_0_and_the_joystick_defaults_into_a_partial_mame_ini() {
    let t = setup().await;
    std::fs::write(
        &t.ini,
        format!(
            "# CORE SEARCH PATH OPTIONS\r\n{}\r\n",
            opt("rompath", "roms")
        ),
    )
    .unwrap();
    apply_presets(&t.fx.ctx(true)).await.unwrap();
    assert_eq!(
        t.text(),
        [
            "# CORE SEARCH PATH OPTIONS".to_string(),
            opt("rompath", "roms"),
            opt("window", "0"),
            opt("joystick", "1"),
            opt("joystickprovider", "auto"),
            String::new(),
        ]
        .join("\r\n")
    );
    t.fx.cleanup().await;
}

#[tokio::test]
async fn keeps_existing_joystick_options_and_a_later_window_choice() {
    let t = setup().await;
    let created = [
        opt("window", "1"),
        opt("joystick", "0"),
        opt("joystickprovider", "dinput"),
        String::new(),
    ]
    .join("\r\n");
    std::fs::write(&t.ini, &created).unwrap();
    apply_presets(&t.fx.ctx(false)).await.unwrap();
    assert_eq!(t.text(), created);
    apply_presets(&t.fx.ctx(true)).await.unwrap();
    assert_eq!(
        t.text(),
        created.replacen(&opt("window", "1"), &opt("window", "0"), 1)
    );
    t.fx.cleanup().await;
}
