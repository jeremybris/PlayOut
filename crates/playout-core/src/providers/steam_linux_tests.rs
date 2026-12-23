// Port of src/main/providers/steam-linux.test.ts.

use std::path::Path;

use playout_shared::types::ClientInfo;

use super::steam::{detect_steam_linux, linux_steam_candidates, parse_steam_registry_vdf};
use crate::logger::Logger;

fn temp_home() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("playout-steam-linux-")
        .tempdir()
        .expect("a temp dir")
}

// describe('Steam on Linux')

#[test]
fn looks_in_the_native_flatpak_and_snap_locations() {
    let home = Path::new("/home/me");
    let candidates = linux_steam_candidates(home);
    assert_eq!(candidates[0], home.join(".steam").join("steam"));
    assert!(candidates.contains(&home.join(".local").join("share").join("Steam")));
    assert!(candidates.contains(
        &home
            .join(".var")
            .join("app")
            .join("com.valvesoftware.Steam")
            .join(".local")
            .join("share")
            .join("Steam")
    ));
    assert!(candidates.contains(
        &home
            .join("snap")
            .join("steam")
            .join("common")
            .join(".local")
            .join("share")
            .join("Steam")
    ));
}

#[test]
fn reads_autologinuser_from_registry_vdf() {
    let text = "\"Registry\"
{
	\"HKCU\"
	{
		\"Software\"
		{
			\"Valve\"
			{
				\"Steam\"
				{
					\"AutoLoginUser\"		\"gordon\"
					\"language\"		\"english\"
				}
			}
		}
	}
}";
    assert_eq!(parse_steam_registry_vdf(text).as_deref(), Some("gordon"));
    assert_eq!(parse_steam_registry_vdf("\"Registry\"\n{\n}"), None);
    assert_eq!(parse_steam_registry_vdf("not vdf {{{"), None);
}

#[tokio::test]
async fn detects_the_install_that_has_a_steamapps_folder() {
    let dir = temp_home();
    let home = dir.path().to_path_buf();
    assert_eq!(
        detect_steam_linux(Some(Logger::silent()), Some(home.clone()))
            .await
            .info,
        ClientInfo {
            installed: false,
            path: None,
            version: None,
        }
    );
    let root = home.join(".local").join("share").join("Steam");
    std::fs::create_dir_all(root.join("steamapps")).expect("the steamapps folder");
    std::fs::create_dir_all(home.join(".steam")).expect("the .steam folder");
    std::fs::write(
        home.join(".steam").join("registry.vdf"),
        "\"Registry\"\n{\n\t\"HKCU\"\n\t{\n\t\t\"Software\"\n\t\t{\n\t\t\t\"Valve\"\n\t\t\t{\n\t\t\t\t\"Steam\"\n\t\t\t\t{\n\t\t\t\t\t\"AutoLoginUser\"\t\t\"alyx\"\n\t\t\t\t}\n\t\t\t}\n\t\t}\n\t}\n}\n",
    )
    .expect("registry.vdf");
    let found = detect_steam_linux(Some(Logger::silent()), Some(home)).await;
    assert!(found.info.installed);
    let wanted = Path::new("share")
        .join("Steam")
        .to_string_lossy()
        .to_lowercase();
    assert!(
        found
            .root
            .as_deref()
            .is_some_and(|root| root.to_lowercase().contains(&wanted)),
        "{:?}",
        found.root
    );
    assert_eq!(found.auto_login_user.as_deref(), Some("alyx"));
}
