use indexmap::IndexMap;
use playout_shared::types::{GameLaunchUserData, LaunchOption, LaunchSpec};
use serde_json::json;

use super::launch_options::tidy_launch_draft;

fn added(name: &str, args: &[String]) -> LaunchOption {
    serde_json::from_value(json!({
        "id": "user:0123abcd-0000-4000-8000-000000000000",
        "name": name,
        "spec": { "kind": "exec", "file": "D:\\Games\\FNV\\FalloutNVLauncher.exe", "args": args },
        "isPlay": true,
        "source": "user"
    }))
    .expect("a launch option")
}

fn tidied_name(name: &str) -> String {
    let out = tidy_launch_draft(&GameLaunchUserData {
        added: Some(vec![added(name, &[])]),
        ..Default::default()
    });
    out.added.expect("the added program")[0].name.clone()
}

#[test]
fn gives_a_blank_or_spaces_only_added_program_the_exe_name_so_the_save_is_never_refused() {
    for name in ["", "   "] {
        assert_eq!(tidied_name(name), "FalloutNVLauncher");
    }
    assert_eq!(tidied_name("  Launcher "), "Launcher");
}

#[test]
fn cuts_arguments_to_what_a_save_accepts_50_of_500_characters_2000_for_a_line() {
    let many: Vec<String> = (0..70)
        .map(|i| {
            if i == 0 {
                "x".repeat(900)
            } else {
                format!("-a{i}")
            }
        })
        .collect();
    let out = tidy_launch_draft(&GameLaunchUserData {
        added: Some(vec![added("Mod", &many)]),
        args: Some(IndexMap::from([(
            "gog:aaaaaaaaaa".to_string(),
            "y".repeat(3000),
        )])),
        ..Default::default()
    });
    let added = out.added.expect("the added program");
    let LaunchSpec::Exec { args, .. } = &added[0].spec else {
        panic!("not an exec option: {:?}", added[0].spec);
    };
    assert_eq!(args.len(), 50);
    assert_eq!(args[0].len(), 500);
    assert_eq!(
        out.args.expect("the arguments")["gog:aaaaaaaaaa"].len(),
        2000
    );
}
