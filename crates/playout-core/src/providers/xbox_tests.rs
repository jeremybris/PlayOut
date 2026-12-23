// Port of src/main/providers/xbox.test.ts.

use std::path::PathBuf;
use std::sync::Arc;

use playout_shared::defaults::default_settings;
use playout_shared::types::{LaunchSpec, MediaKind, ScannedGame, SourceId, TrackingSpec};
use serde_json::{json, Value};

use super::types::ScanContext;
use super::xbox::{
    build_scanned_game, clean_title, is_game_package, map_packages, parse_microsoft_game_config,
    title_for, xbox_launch_options, xbox_provider, AppxPackageRecord, MicrosoftGameConfig,
};
use crate::logger::create_logger;

const CONKER_FULL_NAME: &str =
    "Xbox360BackwardCompatibil.PrimaryConkerLiveReloade_2608.3123.1.0_x64__ksqcvrsvwz2jp";
const CONKER_LOGO: &str = "C:\\Program Files\\WindowsApps\\Xbox360BackwardCompatibil.PrimaryConkerLiveReloade_2608.3123.1.0_x64__ksqcvrsvwz2jp\\Logo.png";

/// A record from its JSON form, with `patch` laid over it (`{ ...RECORD, ...patch }`).
fn record(base: Value, patch: Value) -> AppxPackageRecord {
    let mut base = base;
    if let (Some(base), Some(patch)) = (base.as_object_mut(), patch.as_object()) {
        for (key, value) in patch {
            base.insert(key.clone(), value.clone());
        }
    }
    serde_json::from_value(base).expect("a package record")
}

/// As produced by the enumeration script on the development machine (Xbox 360 backward-compatibility title).
fn conker_json() -> Value {
    json!({
        "name": "Xbox360BackwardCompatibil.PrimaryConkerLiveReloade",
        "packageFamilyName": "Xbox360BackwardCompatibil.PrimaryConkerLiveReloade_ksqcvrsvwz2jp",
        "packageFullName": CONKER_FULL_NAME,
        "publisher": "CN=92ADE8CC-2A9A-4DF3-9BAF-18AF498CAA12",
        "publisherId": "ksqcvrsvwz2jp",
        "version": "2608.3123.1.0",
        "installLocation": "C:\\Program Files\\WindowsApps\\Xbox360BackwardCompatibil.PrimaryConkerLiveReloade_2608.3123.1.0_x64__ksqcvrsvwz2jp",
        "signatureKind": "Store",
        "hasGameConfig": true,
        "gameConfigDisplayName": "Conker: Live and Reloaded",
        "gameConfigExecutable": "EmuMenu\\EmuMenu.exe",
        "titleId": "27028FBB",
        "storeId": "BVFB8CBS75R6",
        "displayName": "Conker: Live and Reloaded",
        "publisherDisplayName": "Gaming Platform Team",
        "appId": "App",
        "appDisplayName": null,
        "protocols": ["ms-xbl-27028fbb"],
        "logos": [
            CONKER_LOGO,
            "C:\\Program Files\\WindowsApps\\Xbox360BackwardCompatibil.PrimaryConkerLiveReloade_2608.3123.1.0_x64__ksqcvrsvwz2jp\\SmallLogo.png"
        ],
        "error": null
    })
}

fn conker_with(patch: Value) -> AppxPackageRecord {
    record(conker_json(), patch)
}

fn conker() -> AppxPackageRecord {
    conker_with(json!({}))
}

const UWP_INSTALL_LOCATION: &str =
    "C:\\Program Files\\WindowsApps\\Microsoft.MinecraftUWP_1.21.0.0_x64__8wekyb3d8bbwe";
const UWP_LOGO: &str = "C:\\Program Files\\WindowsApps\\Microsoft.MinecraftUWP_1.21.0.0_x64__8wekyb3d8bbwe\\Assets\\Logo.scale-200.png";

fn uwp_game_with(patch: Value) -> AppxPackageRecord {
    record(
        json!({
            "name": "Microsoft.MinecraftUWP",
            "packageFamilyName": "Microsoft.MinecraftUWP_8wekyb3d8bbwe",
            "packageFullName": "Microsoft.MinecraftUWP_1.21.0.0_x64__8wekyb3d8bbwe",
            "publisher": "CN=Microsoft Corporation",
            "installLocation": UWP_INSTALL_LOCATION,
            "signatureKind": "Store",
            "hasGameConfig": false,
            "displayName": "Minecraft for Windows 10",
            "appId": "Game",
            "protocols": "ms-xbl-38f61c1f",
            "logos": UWP_LOGO
        }),
        patch,
    )
}

fn uwp_game() -> AppxPackageRecord {
    uwp_game_with(json!({}))
}

fn plain_app() -> AppxPackageRecord {
    record(
        json!({
            "name": "Microsoft.WindowsCalculator",
            "packageFamilyName": "Microsoft.WindowsCalculator_8wekyb3d8bbwe",
            "packageFullName": "Microsoft.WindowsCalculator_11.0_x64__8wekyb3d8bbwe",
            "publisher": "CN=Microsoft Corporation",
            "installLocation": "C:\\Program Files\\WindowsApps\\Microsoft.WindowsCalculator_11.0_x64__8wekyb3d8bbwe",
            "signatureKind": "Store",
            "hasGameConfig": false,
            "displayName": "Calculator",
            "appId": "App",
            "protocols": ["calculator"],
            "logos": []
        }),
        json!({}),
    )
}

// describe('game classification')

#[test]
fn accepts_microsoftgame_config_packages_and_xbox_live_protocol_handlers_rejects_platform_apps() {
    assert!(is_game_package(&conker()));
    assert!(is_game_package(&uwp_game()));
    assert!(!is_game_package(&plain_app()));
    assert!(!is_game_package(&uwp_game_with(json!({
        "name": "Microsoft.GamingApp",
        "packageFamilyName": "Microsoft.GamingApp_8wekyb3d8bbwe"
    }))));
    assert!(!is_game_package(&conker_with(
        json!({ "hasGameConfig": false, "protocols": null })
    )));
}

// describe('titles')

#[test]
fn cleans_playnite_style_suffixes_and_trademarks() {
    assert_eq!(clean_title("Forza Horizon 5 (PC)"), "Forza Horizon 5");
    assert_eq!(clean_title("Minecraft for Windows 10"), "Minecraft");
    assert_eq!(clean_title("Gears of War 4 - Windows 10"), "Gears of War 4");
    assert_eq!(clean_title("Fuzion Frenzy®"), "Fuzion Frenzy");
    assert_eq!(clean_title("Halo Infinite (Windows)"), "Halo Infinite");
}

#[test]
fn falls_through_unresolved_ms_resource_names() {
    assert_eq!(title_for(&conker()), "Conker: Live and Reloaded");
    assert_eq!(
        title_for(&conker_with(
            json!({ "displayName": "ms-resource:AppName" })
        )),
        "Conker: Live and Reloaded"
    );
    assert_eq!(
        title_for(&conker_with(json!({
            "displayName": null,
            "gameConfigDisplayName": null,
            "appDisplayName": "From App"
        }))),
        "From App"
    );
    assert_eq!(
        title_for(&conker_with(json!({
            "displayName": null,
            "gameConfigDisplayName": "",
            "appDisplayName": "ms-resource:DisplayName"
        }))),
        "PrimaryConkerLiveReloade"
    );
}

// describe('scanned games')

#[test]
fn maps_a_package_record_to_a_uwp_launch_with_the_package_logo_as_icon() {
    let game = build_scanned_game(
        &conker_with(json!({
            "realInstallLocation": "C:\\XboxGames\\Conker- Live and Reloaded\\Content"
        })),
        Some("C:\\XboxGames\\Conker- Live and Reloaded\\Content\\EmuMenu\\EmuMenu.exe"),
    );
    let expected: ScannedGame = serde_json::from_value(json!({
        "source": "xbox",
        "externalId": "Xbox360BackwardCompatibil.PrimaryConkerLiveReloade_ksqcvrsvwz2jp",
        "platformId": "xbox-pc",
        "title": "Conker: Live and Reloaded",
        "installDir": "C:\\XboxGames\\Conker- Live and Reloaded\\Content",
        "exePath": "C:\\XboxGames\\Conker- Live and Reloaded\\Content\\EmuMenu\\EmuMenu.exe",
        "launch": {
            "kind": "uwp",
            "aumid": "Xbox360BackwardCompatibil.PrimaryConkerLiveReloade_ksqcvrsvwz2jp!App"
        },
        "tracking": {
            "mode": "uwp",
            "packageFamilyName": "Xbox360BackwardCompatibil.PrimaryConkerLiveReloade_ksqcvrsvwz2jp"
        },
        "extra": {
            "packageFullName": CONKER_FULL_NAME,
            "appId": "App",
            "titleId": "27028FBB",
            "storeId": "BVFB8CBS75R6",
            "publisherDisplayName": "Gaming Platform Team"
        },
        "localMedia": { "icon": CONKER_LOGO }
    }))
    .expect("the expected game");
    assert_eq!(game, expected);
}

#[test]
fn handles_powershell_single_value_unrolling_and_filters_non_games() {
    let games = map_packages(&[conker(), uwp_game(), plain_app(), conker()]);
    assert_eq!(
        games.iter().map(|g| g.title.as_str()).collect::<Vec<_>>(),
        vec!["Conker: Live and Reloaded", "Minecraft"]
    );
    assert_eq!(
        games[1].launch,
        LaunchSpec::Uwp {
            aumid: "Microsoft.MinecraftUWP_8wekyb3d8bbwe!Game".to_string()
        }
    );
    assert_eq!(
        games[1]
            .local_media
            .as_ref()
            .map(|media| media.iter().collect::<Vec<_>>()),
        Some(vec![(&MediaKind::Icon, &UWP_LOGO.to_string())])
    );
    assert_eq!(games[1].install_dir.as_deref(), Some(UWP_INSTALL_LOCATION));
}

// Not in the TS file: what fast-xml-parser 5.11.2, which the TS read the config with, answers for these texts.

/// The names of the config's executables; None when the text is not read at all.
fn config_names(xml: &str) -> Option<Vec<String>> {
    parse_microsoft_game_config(xml)
        .map(|config| config.executables.into_iter().map(|e| e.name).collect())
}

fn config_with(executable: &str) -> String {
    format!("<Game><ExecutableList>{executable}</ExecutableList></Game>")
}

#[test]
fn reads_config_attributes_as_fast_xml_parser_does() {
    let name = |value: &str| {
        config_names(&config_with(&format!(
            r#"<Executable Name="{value}" Id="1"/>"#
        )))
    };
    let one = |text: &str| Some(vec![text.to_string()]);
    assert_eq!(name("a&amp;b&lt;&quot;&apos;&gt;"), one("a&b<\"'>"));
    // An unknown entity or a bare '&' stays, and the others are still read.
    assert_eq!(name("a&reg;&amp;b"), one("a&reg;&b"));
    assert_eq!(name("a & b &amp; c"), one("a & b & c"));
    assert_eq!(name("a &amp"), one("a &amp"));
    assert_eq!(name("&amp;lt;"), one("&lt;"));
    // The last of a repeated attribute.
    assert_eq!(
        config_names(&config_with(r#"<Executable Name="a" Name="b" Id="1"/>"#)),
        one("b")
    );
}

#[test]
fn reads_a_config_with_wrong_extra_or_missing_closing_tags() {
    let one = Some(vec!["a".to_string()]);
    let exe = r#"<Executable Name="a" Id="1"/>"#;
    assert_eq!(
        config_names(&config_with(r#"<Executable Name="a" Id="1"></Foo>"#)),
        one
    );
    assert_eq!(config_names(&format!("{}</Game>", config_with(exe))), one);
    assert_eq!(config_names(&format!("<Game><ExecutableList>{exe}")), one);
    // Two roots are a list, which has no executables; text alone is no config.
    let twice = config_with(exe).repeat(2);
    assert_eq!(
        parse_microsoft_game_config(&twice),
        Some(MicrosoftGameConfig::default())
    );
    assert_eq!(parse_microsoft_game_config("<Game>hi</Game>"), None);
    assert_eq!(parse_microsoft_game_config("<Game/>"), None);
}

#[cfg(windows)]
#[test]
fn keeps_an_executable_that_starts_with_a_separator_under_the_install_folder() {
    let record = conker_with(json!({
        "realInstallLocation": "C:\\XboxGames\\Conker\\Content",
        "apps": [
            { "id": "App", "displayName": "Conker" },
            { "id": "Tool", "displayName": null, "executable": "/bin/tool.exe" }
        ]
    }));
    let found = xbox_launch_options(&record, None);
    assert_eq!(found.options.len(), 1);
    assert_eq!(found.options[0].name, "tool");
    assert_eq!(
        found.options[0].exe_path.as_deref(),
        Some("C:\\XboxGames\\Conker\\Content\\bin\\tool.exe")
    );
}

// describe('xbox integration (this machine)')

#[tokio::test]
async fn detects_the_xbox_app_and_enumerates_packaged_games_without_throwing() {
    let provider = xbox_provider();
    let client = provider.detect_client().await.expect("a detection");
    eprintln!("[xbox] client: {client:?}");
    if !client.installed {
        eprintln!("[xbox] neither the Xbox app nor the Microsoft Store is installed; scan skipped");
        return;
    }
    let started = std::time::Instant::now();
    let games = provider
        .scan_installed(&ScanContext {
            settings: default_settings(),
            log: create_logger("xbox-test"),
            resources_dir: PathBuf::from("resources").join("systems"),
            progress: Arc::new(|_found: usize, _message: Option<&str>| {}),
        })
        .await
        .expect("a scan");
    eprintln!(
        "[xbox] {} game(s) in {} ms: {}",
        games.len(),
        started.elapsed().as_millis(),
        games
            .iter()
            .map(|g| format!(
                "{} [{}] {} icon={}",
                g.title,
                g.external_id,
                g.install_dir.as_deref().unwrap_or(""),
                g.local_media
                    .as_ref()
                    .and_then(|media| media.get(&MediaKind::Icon))
                    .map_or("-", String::as_str)
            ))
            .collect::<Vec<_>>()
            .join("; ")
    );
    for g in &games {
        assert_eq!(g.source, SourceId::Xbox);
        assert!(matches!(g.launch, LaunchSpec::Uwp { .. }));
        assert_eq!(
            g.tracking,
            TrackingSpec::Uwp {
                package_family_name: g.external_id.clone()
            }
        );
        assert!(!g.title.to_lowercase().starts_with("ms-resource"));
    }
}
