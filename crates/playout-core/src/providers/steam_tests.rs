// Port of src/main/providers/steam.test.ts.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::defaults::default_settings;
use playout_shared::types::{LaunchSpec, MediaKind, ScannedGame, SourceId, TrackingSpec};
use serde_json::json;

use super::steam::{
    find_library_cache_art, is_fully_installed, non_game_reason, normalize_steam_title,
    order_account_candidates, parse_app_manifest, parse_hidden_collection, parse_library_folders,
    parse_local_config, parse_login_users, parse_steam_vdf, scan_steam_libraries, scan_steam_root,
    steam_provider, unescape_vdf, SteamAppManifest, SteamAppStats, SteamLocalMedia,
    SteamScanOptions,
};
use super::types::{ScanContext, ScanProgress};
use crate::logger::{create_logger, Logger};
use crate::util::fs::is_directory;
use crate::util::vdf::{VdfObject, VdfValue};

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

/// Build an appmanifest_*.acf text in Steam's own layout.
fn acf(fields: &[(&str, &str)], extra: &str) -> String {
    let lines: Vec<String> = fields
        .iter()
        .map(|(k, v)| format!("\t\"{k}\"\t\t\"{v}\""))
        .collect();
    format!("\"AppState\"\n{{\n{}\n{extra}}}\n", lines.join("\n"))
}

fn mafia_acf() -> String {
    acf(
        &[
            ("appid", "1030840"),
            ("Universe", "1"),
            ("LauncherPath", r"C:\\Program Files (x86)\\Steam\\steam.exe"),
            ("name", "Mafia: Definitive Edition"),
            ("StateFlags", "4"),
            ("installdir", "Mafia Definitive Edition"),
            ("lastupdated", "1784575104"),
            ("LastPlayed", "1785354716"),
            ("SizeOnDisk", "38908493197"),
            ("buildid", "16502642"),
            ("LastOwner", "76561198000000101"),
        ],
        "\t\"InstalledDepots\"\n\t{\n\t\t\"1030841\"\n\t\t{\n\t\t\t\"manifest\"\t\t\"2886022585972111903\"\n\t\t\t\"size\"\t\t\"38908493117\"\n\t\t}\n\t}\n\t\"UserConfig\"\n\t{\n\t\t\"language\"\t\t\"english\"\n\t}\n",
    )
}

/// The fixture is written with `\t` for a tab, as in the TS template.
fn tabs(text: &str) -> String {
    text.replace("\\t", "\t")
}

const LOCALCONFIG_TEMPLATE: &str = r#""UserLocalConfigStore"
{
\t"Broadcast"
\t{
\t\t"Permissions"\t\t"0"
\t}
\t"Software"
\t{
\t\t"Valve"
\t\t{
\t\t\t"Steam"
\t\t\t{
\t\t\t\t"apps"
\t\t\t\t{
\t\t\t\t\t"7"
\t\t\t\t\t{
\t\t\t\t\t\t"cloud"
\t\t\t\t\t\t{
\t\t\t\t\t\t\t"last_sync_state"\t\t"synchronized"
\t\t\t\t\t\t}
\t\t\t\t\t}
\t\t\t\t\t"294100"
\t\t\t\t\t{
\t\t\t\t\t\t"LastPlayed"\t\t"1791856007"
\t\t\t\t\t\t"Playtime"\t\t"10625"
\t\t\t\t\t\t"294100_eula_1"\t\t"1"
\t\t\t\t\t\t"cloud"
\t\t\t\t\t\t{
\t\t\t\t\t\t\t"last_sync_state"\t\t"synchronized"
\t\t\t\t\t\t}
\t\t\t\t\t\t"autocloud"
\t\t\t\t\t\t{
\t\t\t\t\t\t\t"lastlaunch"\t\t"1791854250"
\t\t\t\t\t\t\t"lastexit"\t\t"1791855995"
\t\t\t\t\t\t}
\t\t\t\t\t\t"BadgeData"\t\t"20000000828"
\t\t\t\t\t\t"PlaytimeDisconnected"\t\t"88"
\t\t\t\t\t}
\t\t\t\t\t"620"
\t\t\t\t\t{
\t\t\t\t\t\t"LastPlayed"\t\t"1777548408"
\t\t\t\t\t\t"Playtime"\t\t"1108"
\t\t\t\t\t}
\t\t\t\t\t"70_123456"
\t\t\t\t\t{
\t\t\t\t\t\t"LastPlayed"\t\t"1600000000"
\t\t\t\t\t\t"Playtime"\t\t"5"
\t\t\t\t\t}
\t\t\t\t\t"2185060"
\t\t\t\t\t{
\t\t\t\t\t\t"LaunchOptions"\t\t"-windowed \"quoted arg\""
\t\t\t\t\t}
\t\t\t\t}
\t\t\t\t"LastPlayedTimesSyncTime"\t\t"1793300000"
\t\t\t\t"PlayerLevel"\t\t"12"
\t\t\t}
\t\t}
\t}
\t"apps"
\t{
\t\t"620"
\t\t{
\t\t\t"UseSteamControllerConfig"\t\t"2"
\t\t\t"SteamControllerRumble"\t\t"-1"
\t\t}
\t\t"999999"
\t\t{
\t\t\t"Playtime"\t\t"42"
\t\t}
\t}
}
"#;

fn localconfig() -> String {
    tabs(LOCALCONFIG_TEMPLATE)
}

struct LoginUser<'a> {
    id: &'a str,
    name: &'a str,
    fields: &'a [(&'a str, &'a str)],
}

fn login_users(users: &[LoginUser<'_>]) -> String {
    let blocks: Vec<String> = users
        .iter()
        .map(|u| {
            let mut entries: Vec<(&str, &str)> =
                vec![("AccountName", u.name), ("PersonaName", u.name)];
            entries.extend_from_slice(u.fields);
            let lines: Vec<String> = entries
                .iter()
                .map(|(k, v)| format!("\t\t\"{k}\"\t\t\"{v}\""))
                .collect();
            format!("\t\"{}\"\n\t{{\n{}\n\t}}", u.id, lines.join("\n"))
        })
        .collect();
    format!("\"users\"\n{{\n{}\n}}\n", blocks.join("\n"))
}

fn scan_context_with(progress: ScanProgress, log: Logger) -> ScanContext {
    ScanContext {
        settings: default_settings(),
        log,
        resources_dir: PathBuf::new(),
        progress,
    }
}

fn scan_context() -> ScanContext {
    scan_context_with(
        Arc::new(|_found: usize, _message: Option<&str>| {}),
        Logger::silent(),
    )
}

/// Escape a Windows path for a VDF string value.
fn vdf_path(p: &Path) -> String {
    text(p).replace('\\', "\\\\")
}

fn text(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

fn write_file(path: impl AsRef<Path>, content: &str) {
    let path = path.as_ref();
    std::fs::create_dir_all(path.parent().expect("a parent folder")).expect("a folder");
    std::fs::write(path, content).expect("a file");
}

fn mkdirs(path: impl AsRef<Path>) {
    std::fs::create_dir_all(path).expect("a folder");
}

/// `fs.utimes(dir, time, time)` on a folder.
fn set_dir_mtime(dir: &Path, time: std::time::SystemTime) {
    let mut options = std::fs::OpenOptions::new();
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_BACKUP_SEMANTICS: what opening a folder takes.
        options.write(true).custom_flags(0x0200_0000);
    }
    #[cfg(not(windows))]
    {
        options.read(true);
    }
    options
        .open(dir)
        .and_then(|folder| folder.set_modified(time))
        .expect("the folder's time");
}

fn days_since_epoch(days: u64) -> std::time::SystemTime {
    std::time::UNIX_EPOCH + std::time::Duration::from_secs(days * 86_400)
}

fn temp_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("playout-steam-")
        .tempdir()
        .expect("a temp dir")
}

fn media(entries: &[(MediaKind, PathBuf)]) -> SteamLocalMedia {
    entries
        .iter()
        .map(|(kind, path)| (*kind, text(path)))
        .collect()
}

/// `new Date(seconds * 1000).toISOString()`.
fn iso(seconds: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp(seconds, 0)
        .expect("a date")
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Collects the warnings logged on this thread (the TS test replaced `ctx.log.warn` with a mock).
struct WarnCapture {
    lines: Arc<Mutex<Vec<String>>>,
}

struct TextVisitor(String);

impl tracing::field::Visit for TextVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        let _ = write!(self.0, "{}={value:?} ", field.name());
    }
}

impl tracing::Subscriber for WarnCapture {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        if *event.metadata().level() == tracing::Level::WARN {
            let mut visitor = TextVisitor(String::new());
            event.record(&mut visitor);
            self.lines.lock().push(visitor.0);
        }
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

// ---------------------------------------------------------------------------
// Pure parsers
// ---------------------------------------------------------------------------

// describe('VDF helpers')

// @node-steam/vdf loops forever on an unterminated quoted value; the guard must turn that into an error.
#[test]
fn throws_instead_of_hanging_on_an_unterminated_quoted_value() {
    let unterminated = |text: &str| {
        let err = parse_steam_vdf(text).expect_err("an unterminated value");
        assert!(err.to_string().contains("unterminated"), "{err}");
    };
    unterminated("\"AppState\"\n{\n\t\"appid\"\t\t\"4000\"\n\t\"name\"\t\t\"Truncated");
    unterminated("\"a\"\n{\n\t\"b\"\t\t\"c\n");
    unterminated("\"a\"\n{\n\tb\t\t\"c");
    unterminated("\"a\"\n{\n\t\"b\"\t\t\"c\\\"");
}

#[test]
fn still_parses_well_formed_text_with_escaped_quotes_multi_line_values_and_comments() {
    let text = [
        "// comment with an \"odd\" quote count\"",
        "/* block \"comment",
        "still \"in\" comment */",
        "\"a\"",
        "{",
        "\t\"b\"\t\t\"say \\\"hi\\\"\"",
        "\t\"c\"\t\t\"multi",
        "line\"",
        "\t\"d\"\t\t\"C:\\\\Steam\\\\\"",
        "}",
        "",
    ]
    .join("\n");
    let mut inner = VdfObject::new();
    inner.insert("b".to_string(), VdfValue::from("say \\\"hi\\\""));
    inner.insert("c".to_string(), VdfValue::from("multi\nline"));
    inner.insert("d".to_string(), VdfValue::from("C:\\\\Steam\\\\"));
    let mut expected = VdfObject::new();
    expected.insert("a".to_string(), VdfValue::Object(inner));
    assert_eq!(parse_steam_vdf(&text).expect("well-formed text"), expected);
    assert_eq!(parse_steam_vdf("").expect("empty text"), VdfObject::new());
}

#[test]
fn unescapes_keyvalues_text_escapes_and_strips_trademark_symbols() {
    assert_eq!(
        unescape_vdf("C:\\\\Program Files (x86)\\\\Steam"),
        "C:\\Program Files (x86)\\Steam"
    );
    assert_eq!(unescape_vdf("say \\\"hi\\\"\\n"), "say \"hi\"\n");
    assert_eq!(unescape_vdf("Foo\\Bar"), "Foo\\Bar");
    assert_eq!(
        normalize_steam_title("Call of Duty®: Modern Warfare® III"),
        "Call of Duty: Modern Warfare III"
    );
    assert_eq!(
        normalize_steam_title("  The Sims™ 2   Legacy Collection "),
        "The Sims 2 Legacy Collection"
    );
}

// describe('parseLibraryFolders')

#[test]
fn reads_the_new_object_format_unescapes_paths_and_always_includes_the_steam_folder() {
    let text = tabs(
        r#""libraryfolders"
{
\t"0"
\t{
\t\t"path"\t\t"C:\\Program Files (x86)\\Steam"
\t\t"label"\t\t""
\t\t"contentid"\t\t"4321074267863743339"
\t\t"apps"
\t\t{
\t\t\t"2620"\t\t"954204780"
\t\t}
\t}
\t"1"
\t{
\t\t"path"\t\t"D:\\SteamLibrary"
\t}
\t"2"
\t{
\t\t"path"\t\t"E:\\"
\t}
\t"contentstatsid"\t\t"-123"
}
"#,
    );
    assert_eq!(
        parse_library_folders(&text, "c:\\program files (x86)\\steam").expect("the folders"),
        vec!["C:\\Program Files (x86)\\Steam", "D:\\SteamLibrary", "E:\\"]
    );
}

#[test]
fn reads_the_old_string_format_and_dedupes_case_insensitively() {
    let text = tabs(
        r#""LibraryFolders"
{
\t"TimeNextStatsReport"\t\t"1500000000"
\t"ContentStatsID"\t\t"123"
\t"1"\t\t"D:\\Games\\Steam"
\t"2"\t\t"d:/games/steam/"
}
"#,
    );
    assert_eq!(
        parse_library_folders(&text, "C:\\Steam").expect("the folders"),
        vec!["D:\\Games\\Steam", "C:\\Steam"]
    );
}

#[test]
fn falls_back_to_the_steam_folder_when_the_file_has_no_libraryfolders_block() {
    assert_eq!(
        parse_library_folders("\"something\"\n{\n}\n", "C:\\Steam").expect("the folders"),
        vec!["C:\\Steam"]
    );
}

// describe('parseAppManifest')

fn manifest(text: &str) -> Option<SteamAppManifest> {
    parse_app_manifest(text).expect("a manifest that parses")
}

#[test]
fn extracts_the_fields_playout_needs_from_a_real_world_manifest() {
    assert_eq!(
        manifest(&mafia_acf()),
        Some(SteamAppManifest {
            app_id: 1030840,
            name: "Mafia: Definitive Edition".to_string(),
            install_dir: "Mafia Definitive Edition".to_string(),
            state_flags: 4,
            last_played: 1785354716,
            size_on_disk: 38908493197,
            build_id: 16502642,
        })
    );
}

#[test]
fn cleans_trademark_symbols_falls_back_to_userconfig_name_and_tolerates_missing_fields() {
    let text = acf(
        &[
            ("appid", "3314070"),
            ("name", "The Sims™ 2 Legacy Collection"),
            ("StateFlags", "6"),
            ("installdir", "The Sims 2 Legacy Collection"),
        ],
        "",
    );
    let sims = manifest(&text).expect("a manifest");
    assert_eq!(sims.app_id, 3314070);
    assert_eq!(sims.name, "The Sims 2 Legacy Collection");
    assert_eq!(sims.state_flags, 6);
    assert_eq!(sims.last_played, 0);
    assert_eq!(sims.size_on_disk, 0);

    let fallback = acf(
        &[
            ("appid", "140"),
            ("StateFlags", "4"),
            ("installdir", "Hundred Forty"),
        ],
        "\t\"UserConfig\"\n\t{\n\t\t\"name\"\t\t\"140\"\n\t}\n",
    );
    let fallback = manifest(&fallback).expect("a manifest");
    assert_eq!(fallback.app_id, 140);
    assert_eq!(fallback.name, "140");
    assert_eq!(fallback.install_dir, "Hundred Forty");

    assert_eq!(
        manifest(&acf(&[("StateFlags", "4"), ("installdir", "NoId")], "")),
        None
    );
    assert_eq!(manifest("\"Other\"\n{\n\t\"appid\"\t\t\"1\"\n}\n"), None);
}

#[test]
fn throws_on_a_truncated_manifest_so_the_scanner_can_log_and_skip_it() {
    assert!(parse_app_manifest(
        "\"AppState\"\n{\n\t\"appid\"\t\t\"620\"\n\t\"name\"\t\t\"Portal 2\"\n"
    )
    .is_err());
    assert!(parse_app_manifest(
        "\"AppState\"\n{\n\t\"appid\"\t\t\"4000\"\n\t\"name\"\t\t\"Truncated"
    )
    .is_err());
}

// describe('manifest filtering')

#[test]
fn requires_the_fullyinstalled_bit_4_whatever_else_is_set() {
    assert!(is_fully_installed(4, None));
    assert!(is_fully_installed(6, None));
    assert!(is_fully_installed(68, None));
    assert!(is_fully_installed(1028, None));
    assert!(!is_fully_installed(1026, None));
    assert!(!is_fully_installed(2, None));
    assert!(!is_fully_installed(1, None));
    assert!(!is_fully_installed(0, None));
    assert!(!is_fully_installed(1048578, None));
    // Bit 4 with an installing bit and buildid 0 is a fresh install still downloading (StateFlags 1030 / 1542),
    // not an installed game; a pending update (6) or an update of an installed build is.
    assert!(!is_fully_installed(1030, Some(0)));
    assert!(!is_fully_installed(1542, Some(0)));
    assert!(is_fully_installed(1030, Some(777)));
    assert!(is_fully_installed(6, Some(0)));
    assert!(is_fully_installed(4, Some(0)));
    assert_eq!(manifest(&mafia_acf()).map(|m| m.build_id), Some(16502642));
}

#[test]
fn recognises_tools_runtimes_redistributables_servers_and_soundtracks() {
    assert!(non_game_reason(
        228980,
        "Steamworks Common Redistributables",
        "Steamworks Shared"
    )
    .is_some());
    assert!(non_game_reason(
        4099820,
        "Ubisoft Connect Services",
        "Ubisoft Connect Services"
    )
    .is_some());
    assert_eq!(
        non_game_reason(1, "Proton 10.0", "Proton 10.0"),
        Some("Proton compatibility tool")
    );
    assert_eq!(
        non_game_reason(10, "Proton - Experimental", "Proton - Experimental"),
        Some("Proton compatibility tool")
    );
    assert_eq!(
        non_game_reason(11, "", "Proton 11.0 (Beta)"),
        Some("Proton compatibility tool")
    );
    assert_eq!(
        non_game_reason(12, "", "Proton Hotfix"),
        Some("Proton compatibility tool")
    );
    assert_eq!(
        non_game_reason(
            2,
            "Steam Linux Runtime 3.0 (sniper)",
            "SteamLinuxRuntime_sniper"
        ),
        Some("Steam Linux Runtime")
    );
    assert_eq!(
        non_game_reason(3, "Valheim Dedicated Server", "Valheim dedicated server"),
        Some("dedicated server")
    );
    assert_eq!(
        non_game_reason(
            4,
            "Source SDK Base 2013 Multiplayer",
            "Source SDK Base 2013 Multiplayer"
        ),
        Some("development tool")
    );
    assert_eq!(
        non_game_reason(5, "Hades Original Soundtrack", "Hades OST"),
        Some("soundtrack")
    );
    assert_eq!(
        non_game_reason(6, "", "SteamLinuxRuntime_soldier"),
        Some("Steam Linux Runtime")
    );
}

#[test]
fn keeps_ordinary_games_including_ones_whose_names_contain_tool_like_words() {
    assert_eq!(non_game_reason(294100, "RimWorld", "RimWorld"), None);
    assert_eq!(non_game_reason(7, "Protonic Blast", "Protonic Blast"), None);
    assert_eq!(
        non_game_reason(295070, "Proton Pulse", "Proton Pulse"),
        None
    );
    assert_eq!(non_game_reason(13, "", "Proton Pulse"), None);
    assert_eq!(non_game_reason(8, "Server Tycoon", "Server Tycoon"), None);
    assert_eq!(
        non_game_reason(9, "Soundtrack Hero", "Soundtrack Hero"),
        None
    );
    assert_eq!(non_game_reason(3354750, "skate.", "Skate"), None);
}

// describe('parseHiddenCollection')

fn hidden_file(entry: serde_json::Value) -> String {
    json!([
        ["user-collections.other", { "value": "{}" }],
        ["user-collections.hidden", entry]
    ])
    .to_string()
}

fn hidden_value(collection: serde_json::Value) -> String {
    hidden_file(json!({ "value": collection.to_string() }))
}

#[test]
fn reads_added_minus_removed() {
    assert_eq!(
        parse_hidden_collection(&hidden_value(
            json!({ "id": "hidden", "added": [220, 280, 400], "removed": [280] })
        )),
        Some(HashSet::from([220, 400]))
    );
}

#[test]
fn reads_an_account_with_nothing_hidden_as_an_empty_set() {
    assert_eq!(parse_hidden_collection("[]"), Some(HashSet::new()));
    assert_eq!(
        parse_hidden_collection(&hidden_file(json!({ "is_deleted": true }))),
        Some(HashSet::new())
    );
    assert_eq!(
        parse_hidden_collection(&hidden_value(json!({ "added": [] }))),
        Some(HashSet::new())
    );
}

#[test]
fn answers_null_when_the_file_cannot_be_understood() {
    assert_eq!(parse_hidden_collection("[[\"user-collec"), None);
    assert_eq!(parse_hidden_collection("{}"), None);
    assert_eq!(
        parse_hidden_collection(&hidden_file(json!({ "value": "not json" }))),
        None
    );
    assert_eq!(
        parse_hidden_collection(&hidden_value(json!({ "removed": [1] }))),
        None
    );
}

// Not in the TS file: JSON.parse takes half a surrogate pair, serde_json does not.
#[test]
fn reads_the_hidden_collection_beside_a_name_with_half_a_surrogate_pair() {
    let text = r#"[["user-collections.other",{"value":"{}","name":"\ud83d"}],["user-collections.hidden",{"value":"{\"name\":\"\\ud83d\",\"added\":[220]}"}]]"#;
    assert_eq!(parse_hidden_collection(text), Some(HashSet::from([220])));
}

// describe('parseLocalConfig')

#[test]
fn reads_play_time_and_last_played_from_the_nested_apps_block_only() {
    let stats = parse_local_config(&localconfig()).expect("the config");
    assert_eq!(
        stats.get(&294100),
        Some(&SteamAppStats {
            playtime_minutes: Some(10713),
            last_played: Some(1791856007),
        })
    );
    assert_eq!(
        stats.get(&620),
        Some(&SteamAppStats {
            playtime_minutes: Some(1108),
            last_played: Some(1777548408),
        })
    );
    assert!(!stats.contains_key(&7));
    assert!(!stats.contains_key(&2185060));
    assert!(!stats.contains_key(&999999));
    let mut keys: Vec<i64> = stats.keys().copied().collect();
    keys.sort();
    assert_eq!(keys, vec![620, 294100]);
}

#[test]
fn returns_an_empty_map_for_a_config_without_the_steam_apps_block() {
    assert_eq!(
        parse_local_config("\"UserLocalConfigStore\"\n{\n\t\"apps\"\n\t{\n\t}\n}\n")
            .expect("the config")
            .len(),
        0
    );
}

// describe('login users')

fn users_fixture() -> String {
    login_users(&[
        LoginUser {
            id: "76561198000000101",
            name: "player_one",
            fields: &[
                ("RememberPassword", "1"),
                ("AutoLogin", "1"),
                ("timestamp", "1793300699"),
            ],
        },
        LoginUser {
            id: "76561198000000202",
            name: "player_two",
            fields: &[
                ("RememberPassword", "1"),
                ("AutoLogin", "0"),
                ("timestamp", "1788375528"),
            ],
        },
    ])
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

#[test]
fn converts_steamid64_keys_to_account_ids_exactly_beyond_double_precision() {
    let users = parse_login_users(&users_fixture()).expect("the users");
    assert_eq!(
        users
            .iter()
            .map(|u| u.account_id.as_str())
            .collect::<Vec<_>>(),
        vec!["39734373", "39734474"]
    );
    assert_eq!(users[0].steam_id64, "76561198000000101");
    assert_eq!(users[0].account_name, "player_one");
    assert!(!users[0].most_recent);
    assert!(users[0].auto_login);
    assert_eq!(users[0].timestamp, 1793300699);
}

#[test]
fn orders_candidates_mostrecent_autologinuser_autologin_timestamp_then_unknown_folders() {
    let users = parse_login_users(&users_fixture()).expect("the users");
    assert_eq!(
        order_account_candidates(&users, &strings(&["39734474", "39734373", "111"]), None),
        vec!["39734373", "39734474", "111"]
    );
    assert_eq!(
        order_account_candidates(&users, &[], Some("Player_Two")),
        vec!["39734474", "39734373"]
    );

    let with_most_recent = parse_login_users(&login_users(&[
        LoginUser {
            id: "76561198000000101",
            name: "player_one",
            fields: &[("AutoLogin", "1"), ("timestamp", "1793300699")],
        },
        LoginUser {
            id: "76561198000000202",
            name: "other",
            fields: &[("MostRecent", "1"), ("timestamp", "1")],
        },
    ]))
    .expect("the users");
    assert_eq!(
        order_account_candidates(&with_most_recent, &[], Some("player_one")),
        vec!["39734474", "39734373"]
    );
    assert_eq!(
        order_account_candidates(&[], &strings(&["39734474", "39734373"]), None),
        vec!["39734474", "39734373"]
    );
}

// ---------------------------------------------------------------------------
// File-system based tests on a fixture folder
// ---------------------------------------------------------------------------

// describe('findLibraryCacheArt')

#[tokio::test]
async fn reads_the_per_app_folder_layout_preferring_top_level_files_and_the_newest_hash_subfolder()
{
    let dir = temp_dir();
    let cache = dir.path().join("librarycache");
    let app = cache.join("620");
    write_file(app.join("library_600x900.jpg"), "cover");
    write_file(app.join("logo.png"), "logo");
    write_file(
        app.join("25a5a16b2423bf7487ac5340b5b0948cef48c5f8.jpg"),
        "icon",
    );
    write_file(app.join("library_hero_blur.jpg"), "blur");
    let older = app.join("a58588d857b8683f8065e55f97ab82ad8a945c51");
    let newer = app.join("faffc0f560786e2f05104a8d2fac837c6969bf13");
    write_file(older.join("library_hero.jpg"), "old hero");
    write_file(older.join("logo.png"), "old logo");
    write_file(newer.join("library_hero.jpg"), "new hero");
    write_file(newer.join("library_header.jpg"), "header");
    // 2025-01-01 and 2026-01-01.
    set_dir_mtime(&older, days_since_epoch(20_089));
    set_dir_mtime(&newer, days_since_epoch(20_454));

    assert_eq!(
        find_library_cache_art(&cache, 620).await,
        media(&[
            (MediaKind::Cover, app.join("library_600x900.jpg")),
            (MediaKind::Hero, newer.join("library_hero.jpg")),
            (MediaKind::Logo, app.join("logo.png")),
            (
                MediaKind::Icon,
                app.join("25a5a16b2423bf7487ac5340b5b0948cef48c5f8.jpg")
            ),
        ])
    );
}

#[tokio::test]
async fn uses_library_capsule_jpg_from_hash_subfolders_when_the_app_folder_has_no_top_level_cover()
{
    let dir = temp_dir();
    let cache = dir.path().join("librarycache");
    let app = cache.join("2111550");
    write_file(
        app.join("f1533e1805fd7af96b4ccd2775c75499a2761ec3.jpg"),
        "icon",
    );
    let cover = app
        .join("584b32a1a3e31fe238d689d7b4a897ae9fa8953d")
        .join("library_capsule.jpg");
    let hero = app
        .join("5ebb980bd87db4a46d3aca7a9d9ec5c4ec7f4692")
        .join("library_hero.jpg");
    let logo = app
        .join("ab0d8f66d1e0630ebb4b8d73beb02179a31beff1")
        .join("logo.png");
    write_file(&cover, "cover");
    write_file(&hero, "hero");
    write_file(&logo, "logo");
    assert_eq!(
        find_library_cache_art(&cache, 2111550).await,
        media(&[
            (MediaKind::Cover, cover),
            (MediaKind::Hero, hero),
            (MediaKind::Logo, logo),
            (
                MediaKind::Icon,
                app.join("f1533e1805fd7af96b4ccd2775c75499a2761ec3.jpg")
            ),
        ])
    );
}

#[tokio::test]
async fn reads_the_old_flat_layout_and_returns_nothing_when_there_is_no_art() {
    let dir = temp_dir();
    let cache = dir.path().join("librarycache");
    write_file(cache.join("440_library_600x900.jpg"), "cover");
    write_file(cache.join("440_library_hero.jpg"), "hero");
    write_file(cache.join("440_logo.png"), "logo");
    write_file(cache.join("440_icon.jpg"), "icon");
    write_file(cache.join("440_header.jpg"), "header");
    assert_eq!(
        find_library_cache_art(&cache, 440).await,
        media(&[
            (MediaKind::Cover, cache.join("440_library_600x900.jpg")),
            (MediaKind::Hero, cache.join("440_library_hero.jpg")),
            (MediaKind::Logo, cache.join("440_logo.png")),
            (MediaKind::Icon, cache.join("440_icon.jpg")),
        ])
    );
    assert_eq!(
        find_library_cache_art(&cache, 4400).await,
        SteamLocalMedia::new()
    );
    assert_eq!(
        find_library_cache_art(dir.path().join("missing"), 440).await,
        SteamLocalMedia::new()
    );
}

#[tokio::test]
async fn never_reports_a_kind_without_a_file_no_undefined_valued_keys() {
    let dir = temp_dir();
    let cache = dir.path().join("librarycache");
    let app = cache.join("2640");
    write_file(app.join("library_600x900.jpg"), "cover");
    write_file(app.join("header.jpg"), "header");
    write_file(
        app.join("e5fbc61fce98c303a9c49dc988163499b183f037")
            .join("library_hero_blur.jpg"),
        "blur",
    );
    let found = find_library_cache_art(&cache, 2640).await;
    assert_eq!(
        found,
        media(&[(MediaKind::Cover, app.join("library_600x900.jpg"))])
    );
    assert_eq!(found.len(), 1);
    assert!(found.values().all(|path| !path.is_empty()));
}

// describe('scanSteamRoot')

#[tokio::test]
async fn scans_every_library_filters_manifests_adds_play_time_and_local_art() {
    let dir = temp_dir();
    let root = dir.path().join("Steam");
    let lib2 = dir.path().join("SteamLibrary");
    let common = root.join("steamapps").join("common");
    let common2 = lib2.join("steamapps").join("common");
    write_file(root.join("steam.exe"), "exe");
    write_file(
        root.join("steamapps").join("libraryfolders.vdf"),
        &format!(
            "\"libraryfolders\"\n{{\n\t\"0\"\n\t{{\n\t\t\"path\"\t\t\"{}\"\n\t}}\n\t\"1\"\n\t{{\n\t\t\"path\"\t\t\"{}\"\n\t}}\n\t\"2\"\n\t{{\n\t\t\"path\"\t\t\"{}\"\n\t}}\n}}\n",
            vdf_path(&root),
            vdf_path(&lib2),
            vdf_path(&dir.path().join("Unplugged"))
        ),
    );
    let manifests: Vec<(&str, String)> = vec![
        (
            "appmanifest_620",
            acf(
                &[
                    ("appid", "620"),
                    ("name", "Portal 2"),
                    ("StateFlags", "4"),
                    ("installdir", "Portal 2"),
                    ("LastPlayed", "1600000000"),
                    ("SizeOnDisk", "12345"),
                ],
                "",
            ),
        ),
        (
            "appmanifest_2185060",
            acf(
                &[
                    ("appid", "2185060"),
                    ("name", "Two Point Museum™"),
                    ("StateFlags", "6"),
                    ("installdir", "Two Point Museum"),
                    ("LastPlayed", "1783255739"),
                ],
                "",
            ),
        ),
        (
            "appmanifest_1000",
            acf(
                &[
                    ("appid", "1000"),
                    ("name", "Downloading Game"),
                    ("StateFlags", "1026"),
                    ("installdir", "Downloading Game"),
                ],
                "",
            ),
        ),
        (
            "appmanifest_2000",
            acf(
                &[
                    ("appid", "2000"),
                    ("name", "Deleted Game"),
                    ("StateFlags", "4"),
                    ("installdir", "Deleted Game"),
                ],
                "",
            ),
        ),
        (
            "appmanifest_228980",
            acf(
                &[
                    ("appid", "228980"),
                    ("name", "Steamworks Common Redistributables"),
                    ("StateFlags", "4"),
                    ("installdir", "Steamworks Shared"),
                ],
                "",
            ),
        ),
        (
            "appmanifest_2805730",
            acf(
                &[
                    ("appid", "2805730"),
                    ("name", "Proton 9.0 (Beta)"),
                    ("StateFlags", "4"),
                    ("installdir", "Proton 9.0 (Beta)"),
                ],
                "",
            ),
        ),
        (
            "appmanifest_3000",
            acf(
                &[
                    ("appid", "3000"),
                    ("name", "Portal 2 Soundtrack"),
                    ("StateFlags", "4"),
                    ("installdir", "Portal 2 OST"),
                ],
                "",
            ),
        ),
        (
            "appmanifest_4000",
            "\"AppState\"\n{\n\t\"appid\"\t\t\"4000\"\n\t\"name\"\t\t\"Truncated".to_string(),
        ),
        (
            "appmanifest_5000",
            acf(
                &[
                    ("appid", "5000"),
                    ("StateFlags", "4"),
                    ("installdir", "Nameless"),
                ],
                "",
            ),
        ),
    ];
    for (name, text) in &manifests {
        write_file(root.join("steamapps").join(format!("{name}.acf")), text);
    }
    write_file(
        root.join("steamapps").join("appmanifest_6000.acf.tmp"),
        &acf(
            &[
                ("appid", "6000"),
                ("name", "Temp"),
                ("StateFlags", "4"),
                ("installdir", "Portal 2"),
            ],
            "",
        ),
    );
    write_file(root.join("steamapps").join("appmanifest_7000.acf"), "");
    for folder in [
        "Portal 2",
        "Two Point Museum",
        "Downloading Game",
        "Steamworks Shared",
        "Proton 9.0 (Beta)",
        "Nameless",
    ] {
        mkdirs(common.join(folder));
    }
    mkdirs(root.join("steamapps").join("music").join("Portal 2 OST"));

    write_file(
        lib2.join("steamapps").join("appmanifest_620.acf"),
        &acf(
            &[
                ("appid", "620"),
                ("name", "Portal 2 (duplicate)"),
                ("StateFlags", "4"),
                ("installdir", "Portal 2"),
            ],
            "",
        ),
    );
    write_file(
        lib2.join("steamapps").join("appmanifest_440.acf"),
        &acf(
            &[
                ("appid", "440"),
                ("name", "Team Fortress 2"),
                ("StateFlags", "4"),
                ("installdir", "Team Fortress 2"),
            ],
            "",
        ),
    );
    mkdirs(common2.join("Portal 2"));
    mkdirs(common2.join("Team Fortress 2"));

    write_file(
        root.join("config").join("loginusers.vdf"),
        &login_users(&[
            LoginUser {
                id: "76561198000000202",
                name: "other",
                fields: &[("AutoLogin", "1"), ("timestamp", "1793300699")],
            },
            LoginUser {
                id: "76561198000000101",
                name: "player_one",
                fields: &[("MostRecent", "1"), ("timestamp", "1700000000")],
            },
        ]),
    );
    let userdata = root.join("userdata");
    write_file(
        userdata
            .join("39734373")
            .join("config")
            .join("localconfig.vdf"),
        &localconfig(),
    );
    write_file(
        userdata
            .join("39734474")
            .join("config")
            .join("localconfig.vdf"),
        &localconfig().replace("\"Playtime\"\t\t\"1108\"", "\"Playtime\"\t\t\"1\""),
    );

    let cache = root.join("appcache").join("librarycache");
    write_file(cache.join("620").join("library_600x900.jpg"), "cover");
    write_file(cache.join("620").join("logo.png"), "logo");
    write_file(
        cache
            .join("620")
            .join("25a5a16b2423bf7487ac5340b5b0948cef48c5f8.jpg"),
        "icon",
    );
    write_file(
        cache
            .join("620")
            .join("a58588d857b8683f8065e55f97ab82ad8a945c51")
            .join("library_hero.jpg"),
        "hero",
    );
    write_file(cache.join("440_library_600x900.jpg"), "cover");
    write_file(cache.join("440_logo.png"), "logo");

    let progress: Arc<Mutex<Vec<(usize, Option<String>)>>> = Arc::new(Mutex::new(Vec::new()));
    let warnings: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let log = create_logger("steam-test");
    let _capture = tracing::subscriber::set_default(WarnCapture {
        lines: warnings.clone(),
    });
    let report: ScanProgress = {
        let progress = progress.clone();
        Arc::new(move |found: usize, message: Option<&str>| {
            progress.lock().push((found, message.map(str::to_string)))
        })
    };
    let games = scan_steam_root(
        &text(&root),
        &scan_context_with(report, log),
        SteamScanOptions {
            auto_login_user: Some("other".to_string()),
        },
    )
    .await;

    // Manifests are visited sorted by app id within a library; libraries in libraryfolders.vdf order.
    assert_eq!(
        games
            .iter()
            .map(|g| g.external_id.as_str())
            .collect::<Vec<_>>(),
        vec!["620", "5000", "2185060", "440"]
    );

    let portal_dir = text(&common.join("Portal 2"));
    let expected_portal: ScannedGame = serde_json::from_value(json!({
        "source": "steam",
        "externalId": "620",
        "platformId": "steam",
        "title": "Portal 2",
        "installDir": portal_dir,
        "launch": { "kind": "uri", "uri": "steam://rungameid/620" },
        "tracking": { "mode": "installDir", "installDir": portal_dir },
        "storePlaytimeMinutes": 1108,
        "lastPlayed": iso(1777548408),
        "localMedia": {
            "cover": text(&cache.join("620").join("library_600x900.jpg")),
            "hero": text(
                &cache
                    .join("620")
                    .join("a58588d857b8683f8065e55f97ab82ad8a945c51")
                    .join("library_hero.jpg")
            ),
            "logo": text(&cache.join("620").join("logo.png")),
            "icon": text(
                &cache
                    .join("620")
                    .join("25a5a16b2423bf7487ac5340b5b0948cef48c5f8.jpg")
            )
        },
        "metadata": { "links": { "store": "https://store.steampowered.com/app/620" } },
        "extra": { "steamAppId": 620, "sizeOnDisk": 12345 }
    }))
    .expect("the expected game");
    assert_eq!(games[0], expected_portal);

    let museum = &games[2];
    assert_eq!(museum.title, "Two Point Museum");
    assert_eq!(museum.store_playtime_minutes, None);
    assert_eq!(museum.last_played, Some(iso(1783255739)));
    assert_eq!(museum.local_media, None);
    // No SizeOnDisk in the manifest: 0 (unknown) is written so a stale size from an older scan is replaced.
    assert_eq!(
        museum.extra,
        Some(IndexMap::from([
            ("steamAppId".to_string(), json!(2185060)),
            ("sizeOnDisk".to_string(), json!(0)),
        ]))
    );

    assert_eq!(games[1].title, "Nameless");
    assert_eq!(games[1].last_played, None);

    let tf2 = &games[3];
    assert_eq!(
        tf2.install_dir,
        Some(text(&common2.join("Team Fortress 2")))
    );
    assert_eq!(
        tf2.local_media,
        Some(media(&[
            (MediaKind::Cover, cache.join("440_library_600x900.jpg")),
            (MediaKind::Logo, cache.join("440_logo.png")),
        ]))
    );

    // One warning per unparsable manifest (truncated 4000, empty 7000); everything else is skipped quietly.
    let warnings = warnings.lock().clone();
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(warnings[0].contains("appmanifest_4000.acf"), "{warnings:?}");
    assert!(warnings[1].contains("appmanifest_7000.acf"), "{warnings:?}");

    // Progress: start and end of each of the two existing libraries; the unplugged one is skipped.
    let (root, lib2) = (text(&root), text(&lib2));
    assert_eq!(
        *progress.lock(),
        vec![
            (0, Some(format!("Scanning {root}"))),
            (3, Some(format!("{root}: 3 games"))),
            (3, Some(format!("Scanning {lib2}"))),
            (4, Some(format!("{lib2}: 1 game"))),
        ]
    );
}

#[tokio::test]
async fn still_scans_when_libraryfolders_vdf_loginusers_vdf_and_the_art_cache_are_missing() {
    let dir = temp_dir();
    let root = dir.path().join("Steam");
    write_file(
        root.join("steamapps").join("appmanifest_620.acf"),
        &acf(
            &[
                ("appid", "620"),
                ("name", "Portal 2"),
                ("StateFlags", "4"),
                ("installdir", "Portal 2"),
            ],
            "",
        ),
    );
    mkdirs(root.join("steamapps").join("common").join("Portal 2"));
    let games = scan_steam_root(&text(&root), &scan_context(), SteamScanOptions::default()).await;
    assert_eq!(games.len(), 1);
    assert_eq!(games[0].title, "Portal 2");
    assert_eq!(games[0].store_playtime_minutes, None);
    assert_eq!(games[0].last_played, None);
    assert_eq!(games[0].local_media, None);
}

// describe('scanSteamLibraries: unreachable libraries')

#[tokio::test]
async fn reports_a_library_whose_folder_is_gone_unplugged_drive_and_not_one_that_merely_lost_its_steamapps(
) {
    let dir = temp_dir();
    let root = dir.path().join("Steam");
    let unplugged = dir.path().join("Unplugged").join("SteamLibrary");
    let emptied = dir.path().join("Emptied");
    write_file(root.join("steam.exe"), "exe");
    mkdirs(&emptied);
    write_file(
        root.join("steamapps").join("libraryfolders.vdf"),
        &format!(
            "\"libraryfolders\"\n{{\n\t\"0\"\n\t{{\n\t\t\"path\"\t\t\"{}\"\n\t}}\n\t\"1\"\n\t{{\n\t\t\"path\"\t\t\"{}\"\n\t}}\n\t\"2\"\n\t{{\n\t\t\"path\"\t\t\"{}\"\n\t}}\n}}\n",
            vdf_path(&root),
            vdf_path(&unplugged),
            vdf_path(&emptied)
        ),
    );
    write_file(
        root.join("steamapps").join("appmanifest_620.acf"),
        &acf(
            &[
                ("appid", "620"),
                ("name", "Portal 2"),
                ("StateFlags", "4"),
                ("installdir", "Portal 2"),
            ],
            "",
        ),
    );
    mkdirs(root.join("steamapps").join("common").join("Portal 2"));

    let result =
        scan_steam_libraries(&text(&root), &scan_context(), SteamScanOptions::default()).await;
    assert_eq!(
        result
            .games
            .iter()
            .map(|g| g.external_id.as_str())
            .collect::<Vec<_>>(),
        vec!["620"]
    );
    assert_eq!(result.unreachable_libraries, vec![text(&unplugged)]);
    // The plain form still answers the games alone.
    assert_eq!(
        scan_steam_root(&text(&root), &scan_context(), SteamScanOptions::default())
            .await
            .iter()
            .map(|g| g.external_id.as_str())
            .collect::<Vec<_>>(),
        vec!["620"]
    );
}

// ---------------------------------------------------------------------------
// Integration: the Steam client on this machine (skipped when absent)
// ---------------------------------------------------------------------------

// describe('steamProvider (integration)')

// Two one-shot PowerShell registry reads (20 s cap each inside read_registry_key) plus the scan.
#[tokio::test]
async fn detects_and_scans_the_locally_installed_steam_client() {
    let provider = steam_provider();
    let info = provider.detect_client().await.expect("a detection");
    if !info.installed {
        eprintln!("Steam is not installed on this machine");
        return;
    }
    let path = info.path.clone().expect("the client's folder");
    if cfg!(windows) {
        assert!(path.to_lowercase().ends_with("\\steam"), "{path}");
    }

    let found: Arc<Mutex<Vec<usize>>> = Arc::new(Mutex::new(Vec::new()));
    let report: ScanProgress = {
        let found = found.clone();
        Arc::new(move |n: usize, _message: Option<&str>| found.lock().push(n))
    };
    let games = provider
        .scan_installed(&scan_context_with(report, Logger::silent()))
        .await
        .expect("a scan");
    eprintln!(
        "steam: {} installed games from {path}; e.g. {}",
        games.len(),
        games
            .iter()
            .take(3)
            .map(|g| g.title.as_str())
            .collect::<Vec<_>>()
            .join(" | ")
    );

    assert!(!games.is_empty());
    let found = found.lock().clone();
    assert!(found.len() >= 2);
    assert_eq!(found.last().copied(), Some(games.len()));
    assert_eq!(
        games
            .iter()
            .map(|g| g.external_id.as_str())
            .collect::<HashSet<_>>()
            .len(),
        games.len()
    );
    for game in &games {
        assert_eq!(game.source, SourceId::Steam);
        assert!(!game.title.contains(['™', '®', '©']));
        assert_eq!(
            game.launch,
            LaunchSpec::Uri {
                uri: format!("steam://rungameid/{}", game.external_id)
            }
        );
        let install_dir = game.install_dir.clone().expect("an install folder");
        assert_eq!(
            game.tracking,
            TrackingSpec::InstallDir {
                install_dir: install_dir.clone()
            }
        );
        assert_eq!(
            game.extra
                .as_ref()
                .and_then(|extra| extra.get("steamAppId"))
                .and_then(serde_json::Value::as_i64),
            game.external_id.parse::<i64>().ok()
        );
        assert!(is_directory(&install_dir).await);
        for path in game.local_media.iter().flat_map(|media| media.values()) {
            assert!(std::fs::metadata(path).is_ok(), "{path}");
        }
    }
    assert!(!games.iter().any(|g| g.external_id == "228980"));
    let with_art = games
        .iter()
        .filter(|g| {
            g.local_media
                .as_ref()
                .is_some_and(|media| media.contains_key(&MediaKind::Cover))
        })
        .count();
    let with_playtime = games
        .iter()
        .filter(|g| g.store_playtime_minutes.is_some())
        .count();
    eprintln!("steam: {with_art} with a cached cover, {with_playtime} with store play time");
}
