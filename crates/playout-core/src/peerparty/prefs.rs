//! PlayOut runs its own copy of PeerParty in portable mode: a `peerparty-data` folder beside peerparty.exe (in
//! PlayOut's data folder) holds its ui.json, identities, saves and hook files instead of %LOCALAPPDATA%\peerparty. In
//! that ui.json PlayOut turns PeerParty's Home (Guide) button hotkey off, so the controller's Home button keeps
//! opening PlayOut's overlay; every other setting the player made in PeerParty stays as it is.
//!
//! Port of `src/main/peerparty/prefs.ts`.

use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::logger::Logger;

pub const DATA_DIR_NAME: &str = "peerparty-data";
const UI_JSON: &str = "ui.json";

/// The text without a leading byte order mark (character 0xFEFF), which a JSON parser refuses.
fn without_bom(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

/// The object under `key`, made (in place of anything that is not an object) when it is not one.
fn object_at<'a>(parent: &'a mut Map<String, Value>, key: &str) -> &'a mut Map<String, Value> {
    let slot = parent
        .entry(key.to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !slot.is_object() {
        *slot = Value::Object(Map::new());
    }
    match slot {
        Value::Object(map) => map,
        // Unreachable: the slot was made an object just above.
        _ => unreachable!("the slot holds an object"),
    }
}

/// Makes the portable data folder and turns PeerParty's Home button hotkey off in its ui.json. Call it only while no
/// PeerParty of ours runs (PeerParty writes ui.json under its own lock). A missing ui.json is written with only that
/// setting and no `ui_version`, which PeerParty reads as an older, already set-up file and fills in its defaults. A
/// ui.json that cannot be read as an object is left alone (PeerParty keeps its own copy of a bad file). Returns
/// whether ui.json was written.
pub async fn ensure_portable_prefs(
    data_dir: impl AsRef<Path>,
    log: &Logger,
) -> anyhow::Result<bool> {
    let data_dir = data_dir.as_ref();
    tokio::fs::create_dir_all(data_dir).await?;
    let file = data_dir.join(UI_JSON);
    let text = match tokio::fs::read(&file).await {
        // `readFile(file, 'utf8')`: bytes that are not UTF-8 become U+FFFD, never an error.
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(err) => {
            if !crate::util::fs::is_missing(&err) {
                log.warn(format!(
                    "PeerParty: {} could not be read: {err}",
                    file.display()
                ));
                return Ok(false);
            }
            write_atomically(
                &file,
                &json!({ "prefs": { "hotkeys": { "guide": false } } }),
            )
            .await?;
            return Ok(true);
        }
    };
    let mut value: Value = match serde_json::from_str(without_bom(&text)) {
        Ok(value) => value,
        Err(_) => {
            log.warn(format!(
                "PeerParty: {} is not valid JSON; left as it is",
                file.display()
            ));
            return Ok(false);
        }
    };
    let Value::Object(root) = &mut value else {
        log.warn(format!(
            "PeerParty: {} is not a settings object; left as it is",
            file.display()
        ));
        return Ok(false);
    };
    let prefs = object_at(root, "prefs");
    let hotkeys = object_at(prefs, "hotkeys");
    if hotkeys.get("guide") == Some(&Value::Bool(false)) {
        return Ok(false);
    }
    hotkeys.insert("guide".to_string(), Value::Bool(false));
    write_atomically(&file, &value).await?;
    Ok(true)
}

/// `<file>.playout-<pid>.tmp`.
fn tmp_path(file: &Path) -> PathBuf {
    let mut name = file.as_os_str().to_os_string();
    name.push(format!(".playout-{}.tmp", std::process::id()));
    PathBuf::from(name)
}

// PORT-NOTE: written with serde_json's pretty printer, the same layout as `JSON.stringify(value, null, 2)`. One
// difference: a whole number PeerParty wrote with a fraction (`1.0`) keeps it, where JavaScript wrote `1`; PeerParty
// (serde_json itself) reads both alike.
async fn write_atomically(file: &Path, value: &Value) -> anyhow::Result<()> {
    let tmp = tmp_path(file);
    let written: anyhow::Result<()> = async {
        let text = serde_json::to_string_pretty(value)?;
        tokio::fs::write(&tmp, text).await?;
        tokio::fs::rename(&tmp, file).await?;
        Ok(())
    }
    .await;
    if written.is_err() {
        // `rm(tmp, { force: true })`: a missing file is no error, any other one is ignored.
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    written
}
