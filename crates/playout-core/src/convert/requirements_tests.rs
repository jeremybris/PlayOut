use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::future::BoxFuture;
use futures::FutureExt;

use playout_shared::convert::ConvertNeed;

use super::requirements::{
    find_tools, missing_for, read_hex_key, tool_args, ConvertTools, FindToolsDeps,
};

fn temp() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("playout-emulation-")
        .tempdir()
        .unwrap()
}

fn put(dir: &Path, relative: &str, data: impl AsRef<[u8]>) -> PathBuf {
    let mut path = dir.to_path_buf();
    for part in relative.split('/') {
        path.push(part);
    }
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, data).unwrap();
    path
}

const KEY: &str = "00112233445566778899aabbccddeeff";

type EmulatorPath = Arc<dyn Fn(&str) -> BoxFuture<'static, Option<PathBuf>> + Send + Sync>;

fn none() -> EmulatorPath {
    Arc::new(|_id: &str| async { None::<PathBuf> }.boxed())
}

// --- keys and tools for Convert ---

#[test]
fn reads_a_key_from_16_bytes_or_from_hex_text_in_its_usual_spellings() {
    assert_eq!(
        read_hex_key(&hex::decode(KEY).unwrap()),
        Some(KEY.to_string())
    );
    assert_eq!(
        read_hex_key(format!("# my key\ncommon = 0x{}\n", KEY.to_uppercase()).as_bytes()),
        Some(KEY.to_string())
    );
    assert_eq!(
        read_hex_key(b"00:11:22:33:44:55:66:77:88:99:aa:bb:cc:dd:ee:ff"),
        Some(KEY.to_string())
    );
    assert_eq!(read_hex_key(b"not a key"), None);
}

#[tokio::test]
async fn finds_the_switch_keys_in_an_emulators_keys_folder_as_emudeck_keeps_them() {
    let tmp = temp();
    let dir = tmp.path();
    let keys = put(dir, "bios/ryujinx/keys/prod.keys", "header_key = 00");
    assert_eq!(
        find_tools(
            &[ConvertNeed::SwitchKeys],
            &FindToolsDeps {
                emulation_dir: dir.to_path_buf(),
                emulator_path: none(),
            }
        )
        .await,
        ConvertTools {
            switch_keys: Some(keys),
            ..ConvertTools::default()
        }
    );
}

#[tokio::test]
async fn takes_dolphintool_beside_the_dolphin_playout_found_and_rpcs3_for_ps3_packages() {
    let tmp = temp();
    let dir = tmp.path();
    let dolphin = put(dir, "emu/Dolphin.exe", "");
    let tool = put(dir, "emu/DolphinTool.exe", "");
    let rpcs3 = put(dir, "emu/rpcs3.exe", "");
    let emulator_path: EmulatorPath = {
        let (dolphin, rpcs3) = (dolphin.clone(), rpcs3.clone());
        Arc::new(move |id: &str| {
            let found = match id {
                "DOLPHIN" => Some(dolphin.clone()),
                "RPCS3" => Some(rpcs3.clone()),
                _ => None,
            };
            async move { found }.boxed()
        })
    };
    assert_eq!(
        find_tools(
            &[ConvertNeed::WiiKey, ConvertNeed::Ps3Unpack],
            &FindToolsDeps {
                emulation_dir: dir.to_path_buf(),
                emulator_path,
            }
        )
        .await,
        ConvertTools {
            dolphin_tool: Some(tool),
            rpcs3: Some(rpcs3),
            ..ConvertTools::default()
        }
    );
}

#[test]
fn says_what_is_missing_and_exactly_where_it_goes_blocking_only_what_cannot_run_without_it() {
    let tmp = temp();
    let dir = tmp.path();
    let missing = missing_for(
        &[
            ConvertNeed::SwitchKeys,
            ConvertNeed::WiiKey,
            ConvertNeed::Ps3PackKey,
        ],
        &ConvertTools::default(),
        dir,
    );
    assert_eq!(
        missing
            .iter()
            .map(|m| (m.need, m.blocking))
            .collect::<Vec<_>>(),
        vec![
            (ConvertNeed::SwitchKeys, false),
            (ConvertNeed::WiiKey, true),
            (ConvertNeed::Ps3PackKey, true),
        ]
    );
    assert_eq!(
        missing[0].place,
        dir.join("bios")
            .join("switch")
            .join("prod.keys")
            .to_string_lossy()
    );
    assert_eq!(
        missing[2].place,
        dir.join("bios")
            .join("ps3")
            .join("pkg-key.txt")
            .to_string_lossy()
    );
    // A PS3 package unpacks with RPCS3 or the key, so either one is enough.
    assert_eq!(
        missing_for(
            &[ConvertNeed::Ps3Unpack],
            &ConvertTools {
                rpcs3: Some(PathBuf::from("x")),
                ..ConvertTools::default()
            },
            dir
        ),
        vec![]
    );
}

#[tokio::test]
async fn passes_the_found_keys_and_tools_to_the_converter() {
    let tmp = temp();
    let dir = tmp.path();
    put(dir, "bios/ps3/pkg-key.txt", KEY);
    let tools = find_tools(
        &[ConvertNeed::Ps3PackKey],
        &FindToolsDeps {
            emulation_dir: dir.to_path_buf(),
            emulator_path: none(),
        },
    )
    .await;
    assert_eq!(tool_args(&tools), vec!["--pkg-key", KEY]);
}
