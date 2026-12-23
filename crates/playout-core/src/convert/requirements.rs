//! What some conversions need from the user (their own keys, their emulators), found the way an ES-DE / EmuDeck setup
//! keeps them: keys in the Emulation folder's `bios` subfolders (the Switch emulators' `keys` folders, as EmuDeck
//! lays them out), emulators where PlayOut already finds them (Settings › Emulators). Nothing is downloaded or made up.

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use futures::future::BoxFuture;
use regex::Regex;

use playout_shared::convert::{ConvertMissing, ConvertNeed};

use crate::i18n::t_main;
use crate::util::paths::lexical_normalize;

/// Where each key is looked for, relative to the Emulation folder; the first is where PlayOut asks for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyPlaces {
    pub switch_keys: &'static [&'static str],
    pub wii_key: &'static [&'static str],
    pub ps3_key: &'static [&'static str],
}

/// Where each key is looked for, relative to the Emulation folder; the first is where PlayOut asks for it.
pub const KEY_PLACES: KeyPlaces = KeyPlaces {
    switch_keys: &[
        "bios/switch/prod.keys",
        "bios/ryujinx/keys/prod.keys",
        "bios/yuzu/keys/prod.keys",
        "bios/eden/keys/prod.keys",
        "bios/citron/keys/prod.keys",
        "bios/prod.keys",
    ],
    wii_key: &[
        "bios/wii/common-key.bin",
        "bios/wii/common-key.txt",
        "bios/dolphin/common-key.bin",
        "bios/dolphin/common-key.txt",
    ],
    ps3_key: &[
        "bios/ps3/pkg-key.txt",
        "bios/ps3/pkg-key.bin",
        "bios/rpcs3/pkg-key.txt",
        "bios/rpcs3/pkg-key.bin",
    ],
};

/// The tools and keys a run passes to the converter (only what was found).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConvertTools {
    pub switch_keys: Option<PathBuf>,
    /// 32 hex characters.
    pub wii_key: Option<String>,
    pub dolphin_tool: Option<PathBuf>,
    pub rpcs3: Option<PathBuf>,
    /// 32 hex characters.
    pub ps3_key: Option<String>,
}

fn place(emulation_dir: &Path, relative: &str) -> PathBuf {
    let mut path = emulation_dir.to_path_buf();
    for part in relative.split('/') {
        path.push(part);
    }
    // `join` normalizes: the place is shown to the user.
    lexical_normalize(path)
}

async fn is_file(path: &Path) -> bool {
    tokio::fs::metadata(path)
        .await
        .map(|s| s.is_file())
        .unwrap_or(false)
}

static SPACED_KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)((?:[0-9a-f]{2}[ :-]){15}[0-9a-f]{2})").expect("a valid pattern")
});

/// `/(?<![0-9a-f])(?:0x)?([0-9a-f]{32})(?![0-9a-f])/i`: 32 hex characters in a row, no more, with or without `0x`.
fn plain_key(text: &str) -> Option<&str> {
    let b = text.as_bytes();
    let run = |from: usize| -> bool {
        from + 32 <= b.len()
            && b[from..from + 32].iter().all(u8::is_ascii_hexdigit)
            && !b.get(from + 32).is_some_and(u8::is_ascii_hexdigit)
    };
    for at in 0..b.len() {
        if at > 0 && b[at - 1].is_ascii_hexdigit() {
            continue;
        }
        if b[at] == b'0'
            && b.get(at + 1).is_some_and(|c| c.eq_ignore_ascii_case(&b'x'))
            && run(at + 2)
        {
            return Some(&text[at + 2..at + 34]);
        }
        if run(at) {
            return Some(&text[at..at + 32]);
        }
    }
    None
}

/// A 16-byte key, from a file of exactly 16 bytes or 32 hex characters (spaces, colons, dashes or 0x allowed).
pub fn read_hex_key(data: &[u8]) -> Option<String> {
    if data.len() == 16 {
        return Some(hex::encode(data));
    }
    if data.len() > 4096 {
        return None;
    }
    let all = String::from_utf8_lossy(data);
    for line in all.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        // `line.split(/#|;|\/\//)[0]`: what comes before a comment.
        let end = [line.find('#'), line.find(';'), line.find("//")]
            .into_iter()
            .flatten()
            .min()
            .unwrap_or(line.len());
        let text = &line[..end];
        let found = plain_key(text).or_else(|| {
            SPACED_KEY
                .captures(text)
                .and_then(|m| m.get(1))
                .map(|m| m.as_str())
        });
        if let Some(found) = found {
            return Some(
                found
                    .chars()
                    .filter(char::is_ascii_hexdigit)
                    .collect::<String>()
                    .to_lowercase(),
            );
        }
    }
    None
}

async fn first_file(emulation_dir: &Path, places: &[&str]) -> Option<PathBuf> {
    for relative in places {
        let path = place(emulation_dir, relative);
        if is_file(&path).await {
            return Some(path);
        }
    }
    None
}

async fn first_key(emulation_dir: &Path, places: &[&str]) -> Option<String> {
    for relative in places {
        let path = place(emulation_dir, relative);
        if !is_file(&path).await {
            continue;
        }
        let data = tokio::fs::read(&path).await.unwrap_or_default();
        if let Some(key) = read_hex_key(&data) {
            return Some(key);
        }
    }
    None
}

pub struct FindToolsDeps {
    pub emulation_dir: PathBuf,
    /// Resolved emulator executables by PlayOut emulator id ('RPCS3', 'DOLPHIN').
    pub emulator_path: Arc<dyn Fn(&str) -> BoxFuture<'static, Option<PathBuf>> + Send + Sync>,
}

/// Every key and tool the given needs could use, as far as they are on this PC.
pub async fn find_tools(needs: &[ConvertNeed], deps: &FindToolsDeps) -> ConvertTools {
    let mut tools = ConvertTools::default();
    let dir = deps.emulation_dir.as_path();
    if needs.contains(&ConvertNeed::SwitchKeys) {
        tools.switch_keys = first_file(dir, KEY_PLACES.switch_keys).await;
    }
    if needs.contains(&ConvertNeed::WiiKey) {
        tools.wii_key = first_key(dir, KEY_PLACES.wii_key).await;
        let dolphin = (deps.emulator_path)("DOLPHIN").await;
        if let Some(dolphin) = dolphin.filter(|p| !p.as_os_str().is_empty()) {
            let tool = lexical_normalize(
                dolphin
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_default()
                    .join("DolphinTool.exe"),
            );
            if is_file(&tool).await {
                tools.dolphin_tool = Some(tool);
            }
        }
    }
    if needs.contains(&ConvertNeed::Ps3Unpack) {
        let rpcs3 = (deps.emulator_path)("RPCS3").await;
        if let Some(rpcs3) = rpcs3.filter(|p| !p.as_os_str().is_empty()) {
            if is_file(&rpcs3).await {
                tools.rpcs3 = Some(rpcs3);
            }
        }
    }
    if needs.contains(&ConvertNeed::Ps3Unpack) || needs.contains(&ConvertNeed::Ps3PackKey) {
        tools.ps3_key = first_key(dir, KEY_PLACES.ps3_key).await;
    }
    tools
}

/// Where PlayOut asks for what a need lacks (an absolute path in the Emulation folder).
pub fn need_place(need: ConvertNeed, emulation_dir: &Path) -> PathBuf {
    let places = match need {
        ConvertNeed::SwitchKeys => KEY_PLACES.switch_keys,
        ConvertNeed::WiiKey => KEY_PLACES.wii_key,
        _ => KEY_PLACES.ps3_key,
    };
    place(emulation_dir, places[0])
}

fn has_path(path: &Option<PathBuf>) -> bool {
    path.as_ref().is_some_and(|p| !p.as_os_str().is_empty())
}

fn has_key(key: &Option<String>) -> bool {
    key.as_ref().is_some_and(|k| !k.is_empty())
}

/// What the needs lack on this PC, each with where to put it.
pub fn missing_for(
    needs: &[ConvertNeed],
    tools: &ConvertTools,
    emulation_dir: &Path,
) -> Vec<ConvertMissing> {
    let mut out = Vec::new();
    let at = |relative: &str| -> String {
        place(emulation_dir, relative)
            .to_string_lossy()
            .into_owned()
    };
    if needs.contains(&ConvertNeed::SwitchKeys) && !has_path(&tools.switch_keys) {
        out.push(ConvertMissing {
            need: ConvertNeed::SwitchKeys,
            message: t_main("mainConvert.needs.switchKeys", None),
            place: at(KEY_PLACES.switch_keys[0]),
            blocking: false,
        });
    }
    if needs.contains(&ConvertNeed::WiiKey)
        && !has_key(&tools.wii_key)
        && !has_path(&tools.dolphin_tool)
    {
        out.push(ConvertMissing {
            need: ConvertNeed::WiiKey,
            message: t_main("mainConvert.needs.wiiKey", None),
            place: at(KEY_PLACES.wii_key[0]),
            blocking: true,
        });
    }
    if needs.contains(&ConvertNeed::Ps3Unpack)
        && !has_path(&tools.rpcs3)
        && !has_key(&tools.ps3_key)
    {
        out.push(ConvertMissing {
            need: ConvertNeed::Ps3Unpack,
            message: t_main("mainConvert.needs.ps3Unpack", None),
            place: at(KEY_PLACES.ps3_key[0]),
            blocking: true,
        });
    }
    if needs.contains(&ConvertNeed::Ps3PackKey) && !has_key(&tools.ps3_key) {
        out.push(ConvertMissing {
            need: ConvertNeed::Ps3PackKey,
            message: t_main("mainConvert.needs.ps3PackKey", None),
            place: at(KEY_PLACES.ps3_key[0]),
            blocking: true,
        });
    }
    out
}

/// The converter's command-line options for the tools found.
pub fn tool_args(tools: &ConvertTools) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    let text = |path: &PathBuf| path.to_string_lossy().into_owned();
    if has_path(&tools.switch_keys) {
        args.push("--switch-keys".into());
        args.extend(tools.switch_keys.as_ref().map(text));
    }
    if has_key(&tools.wii_key) {
        args.push("--wii-key".into());
        args.extend(tools.wii_key.clone());
    }
    if has_path(&tools.dolphin_tool) {
        args.push("--dolphintool".into());
        args.extend(tools.dolphin_tool.as_ref().map(text));
    }
    if has_path(&tools.rpcs3) {
        args.push("--rpcs3".into());
        args.extend(tools.rpcs3.as_ref().map(text));
    }
    if has_key(&tools.ps3_key) {
        args.push("--pkg-key".into());
        args.extend(tools.ps3_key.clone());
    }
    args
}
