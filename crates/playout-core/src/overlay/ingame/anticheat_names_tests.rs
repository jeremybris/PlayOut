//! The injector's anti-cheat names (ingame-helper/common/anticheat_names.json, compiled into PlayOutIngame64.exe) must
//! cover every anti-cheat program PlayOut itself knows (overlay_logic.rs ANTI_CHEAT), so the helper never injects into
//! a game PlayOut would have refused to pause.

use std::path::Path;

use serde::Deserialize;

use crate::overlay::overlay_logic::ANTI_CHEAT;

#[derive(Deserialize)]
struct Names {
    drivers: Vec<String>,
    modules: Vec<String>,
    processes: Vec<String>,
}

/// The lists, from where this workspace keeps the original's ingame-helper/common/anticheat_names.json.
fn names() -> Names {
    let file = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../xtask/assets/ingame-helper/common/anticheat_names.json");
    let text = std::fs::read_to_string(&file)
        .unwrap_or_else(|err| panic!("reading {}: {err}", file.display()));
    serde_json::from_str(&text).expect("anticheat_names.json is JSON")
}

fn matches(patterns: &[String], name: &str) -> bool {
    patterns.iter().any(|p| match p.strip_suffix('*') {
        Some(prefix) => name.starts_with(prefix),
        None => name == p,
    })
}

#[test]
fn lists_every_anti_cheat_program_playout_knows() {
    let names = names();
    for image in ANTI_CHEAT.iter() {
        let image: &str = image.as_ref();
        assert!(matches(&names.processes, image), "{image}");
    }
}

#[test]
fn has_lower_case_names_and_common_kernel_drivers() {
    let names = names();
    for list in [&names.drivers, &names.modules, &names.processes] {
        for n in list {
            assert_eq!(n, &n.to_lowercase());
        }
    }
    for driver in ["easyanticheat.sys", "bedaisy.sys", "vgk.sys"] {
        assert!(matches(&names.drivers, driver), "{driver}");
    }
}
