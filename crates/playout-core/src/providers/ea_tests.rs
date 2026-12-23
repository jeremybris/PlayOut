//! Port of `src/main/providers/ea.test.ts`.
//!
//! The tests whose expectations are Windows paths built with the platform's `join` / `basename` / `dirname` (as
//! Node's `path` did) are compiled on Windows only.
#![cfg_attr(not(windows), allow(unused_imports, dead_code))]

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::{FutureExt, StreamExt};
use indexmap::{IndexMap, IndexSet};
use serde_json::{json, Value};

use playout_shared::defaults::default_settings;
use playout_shared::types::{LaunchSpec, MediaKind, SourceId, TrackingSpec};

use crate::logger::{create_logger, Logger};
use crate::system::registry::RegistryHive;
use crate::system::uninstall::UninstallEntry;
use crate::util::fs::{WalkEntry, WalkOptions};

use super::ea::{
    build_scanned_game, candidates_from_mfst, candidates_from_uninstall_entries, ea_provider,
    evaluate_candidate, is_mfst_installed, merge_candidates, parse_installer_data, parse_mfst,
    pick_launcher, pick_title, resolve_launcher_path, split_parameters, CandidateDeps, EaCandidate,
    EaCandidateSource, EaGameInput, InstallerData, InstallerLauncher, MfstInfo, MfstScanDeps,
    PathCheck, RegistryLookup,
};
use super::types::ScanContext;

fn silent() -> Logger {
    Logger::silent()
}

/// A fake file system for evaluate_candidate: directories, text files and plain existing files.
#[derive(Default)]
struct FakeFs {
    dirs: Vec<String>,
    texts: Vec<(String, String)>,
    files: Vec<String>,
    exe: Option<String>,
}

fn fake_fs(input: FakeFs) -> CandidateDeps {
    let dirs: Arc<HashSet<String>> = Arc::new(input.dirs.into_iter().collect());
    let texts: Arc<HashMap<String, String>> = Arc::new(input.texts.into_iter().collect());
    let files: Arc<HashSet<String>> = Arc::new(
        input
            .files
            .into_iter()
            .chain(texts.keys().cloned())
            .collect(),
    );
    let exe = input.exe;
    CandidateDeps {
        is_directory: Arc::new(move |p: String| {
            let dirs = dirs.clone();
            async move { dirs.contains(&p) }.boxed()
        }),
        is_file: Arc::new(move |p: String| {
            let files = files.clone();
            async move { files.contains(&p) }.boxed()
        }),
        read_text: Arc::new(move |p: String| {
            let texts = texts.clone();
            async move { texts.get(&p).cloned() }.boxed()
        }),
        resolve_launcher: Arc::new(move |_file_path: String, _install_dir: String| {
            let exe = exe.clone();
            async move { exe }.boxed()
        }),
    }
}

/// An Uninstall entry with the given fields over the test's defaults (`entry({ ... })`).
fn entry(partial: Value) -> UninstallEntry {
    let mut full = json!({
        "keyName": "key",
        "hive": "HKLM",
        "view": "x86",
        "displayName": "",
        "installLocation": "",
        "uninstallString": "",
        "publisher": "",
        "displayIcon": "",
        "displayVersion": ""
    });
    if let (Some(full), Some(partial)) = (full.as_object_mut(), partial.as_object()) {
        for (key, value) in partial {
            full.insert(key.clone(), value.clone());
        }
    }
    serde_json::from_value(full).expect("an uninstall entry")
}

fn sources(list: &[EaCandidateSource]) -> IndexSet<EaCandidateSource> {
    list.iter().copied().collect()
}

const INSTALLER_DATA: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<DiPManifest version="4.0">
  <buildMetaData>
    <gameVersion version="1.0.0.1"/>
    <requirements osMinVersion="6.0" osReqs64Bit="1"/>
  </buildMetaData>
  <contentIDs>
    <contentID>1013894</contentID>
    <contentID>1018201</contentID>
  </contentIDs>
  <gameTitles>
    <gameTitle locale="de_DE">Battlefield 4™ (DE)</gameTitle>
    <gameTitle locale="en_US">Battlefield 4™</gameTitle>
  </gameTitles>
  <runtime>
    <launcher uid="trial">
      <name locale="en_US">Battlefield 4 Trial</name>
      <filePath>[HKEY_LOCAL_MACHINE\SOFTWARE\EA Games\Battlefield 4\Install Dir]bf4_trial.exe</filePath>
      <parameters></parameters>
      <executeElevated>0</executeElevated>
      <requires64BitOS>1</requires64BitOS>
      <trial>1</trial>
    </launcher>
    <launcher uid="x86">
      <name locale="en_US">Battlefield 4 (32-bit)</name>
      <filePath>[HKEY_LOCAL_MACHINE\SOFTWARE\EA Games\Battlefield 4\Install Dir]bf4_x86.exe</filePath>
      <parameters>-x86</parameters>
      <executeElevated>0</executeElevated>
      <requires64BitOS>0</requires64BitOS>
      <trial>0</trial>
    </launcher>
    <launcher uid="x64">
      <name locale="en_US">Battlefield 4</name>
      <filePath>[HKEY_LOCAL_MACHINE\SOFTWARE\EA Games\Battlefield 4\Install Dir]bf4.exe</filePath>
      <parameters>-dataPath "C:\Data Path" -fullscreen</parameters>
      <executeElevated>0</executeElevated>
      <requires64BitOS>1</requires64BitOS>
      <trial>0</trial>
    </launcher>
  </runtime>
</DiPManifest>"#;

fn titles(pairs: &[(&str, &str)]) -> IndexMap<String, String> {
    pairs
        .iter()
        .map(|(locale, title)| (locale.to_string(), title.to_string()))
        .collect()
}

// --- installerdata.xml ----------------------------------------------------------------------------------------

#[test]
fn extracts_content_ids_titles_and_launchers() {
    let data = parse_installer_data(INSTALLER_DATA).expect("a DiPManifest");
    assert_eq!(data.content_ids, vec!["1013894", "1018201"]);
    assert_eq!(
        data.titles,
        titles(&[
            ("de_DE", "Battlefield 4™ (DE)"),
            ("en_US", "Battlefield 4™")
        ])
    );
    assert_eq!(pick_title(&data.titles).as_deref(), Some("Battlefield 4™"));
    assert_eq!(data.launchers.len(), 3);
    assert_eq!(
        data.launchers[2],
        InstallerLauncher {
            file_path:
                "[HKEY_LOCAL_MACHINE\\SOFTWARE\\EA Games\\Battlefield 4\\Install Dir]bf4.exe".into(),
            parameters: "-dataPath \"C:\\Data Path\" -fullscreen".into(),
            trial: false,
            requires64_bit_os: true,
            execute_elevated: false,
            name: Some("Battlefield 4".into()),
        }
    );
}

#[test]
fn prefers_the_first_non_trial_64_bit_launcher() {
    let data = parse_installer_data(INSTALLER_DATA).expect("a DiPManifest");
    let name = |launchers: &[InstallerLauncher]| {
        pick_launcher(launchers).and_then(|launcher| launcher.name.clone())
    };
    assert_eq!(name(&data.launchers).as_deref(), Some("Battlefield 4"));
    assert_eq!(
        name(&data.launchers[..2]).as_deref(),
        Some("Battlefield 4 (32-bit)")
    );
    assert_eq!(
        name(&data.launchers[..1]).as_deref(),
        Some("Battlefield 4 Trial")
    );
    assert!(pick_launcher(&[]).is_none());
}

#[test]
fn handles_a_single_content_id_and_rejects_other_documents() {
    let data = parse_installer_data(
        "<DiPManifest><contentIDs><contentID>OFB-EAST:109552409</contentID></contentIDs><gameTitles><gameTitle locale=\"en_US\">Titanfall</gameTitle></gameTitles></DiPManifest>",
    );
    assert_eq!(
        data,
        Some(InstallerData {
            content_ids: vec!["OFB-EAST:109552409".into()],
            titles: titles(&[("en_US", "Titanfall")]),
            launchers: vec![],
        })
    );
    assert_eq!(parse_installer_data("<html><body/></html>"), None);
    assert_eq!(parse_installer_data("not xml <<<"), None);
}

/// fast-xml-parser replaced the entities it knew and left the others as written, text by text.
#[test]
fn an_unknown_entity_leaves_the_known_ones_of_the_text_decoded() {
    let title = |text: &str| {
        parse_installer_data(&format!(
            "<DiPManifest><gameTitles><gameTitle locale=\"en_US\">{text}</gameTitle></gameTitles></DiPManifest>"
        ))
        .and_then(|data| pick_title(&data.titles))
    };
    assert_eq!(
        title("Command &amp; Conquer").as_deref(),
        Some("Command & Conquer")
    );
    assert_eq!(
        title("Command &amp; Conquer&nbsp;4").as_deref(),
        Some("Command & Conquer&nbsp;4")
    );
    assert_eq!(
        title("Dungeons & Dragons &lt;Demo&gt;").as_deref(),
        Some("Dungeons & Dragons <Demo>")
    );
}

#[cfg(windows)]
#[tokio::test]
async fn resolves_registry_style_launcher_paths_through_the_registry_then_the_install_dir() {
    let lookup: RegistryLookup = Arc::new(|hive: RegistryHive, path: String, name: String| {
        async move {
            (hive == RegistryHive::Hklm
                && path == "SOFTWARE\\EA Games\\Battlefield 4"
                && name == "Install Dir")
                .then(|| "D:\\Games\\BF4".to_string())
        }
        .boxed()
    });
    let exists: PathCheck = Arc::new(|p: String| {
        async move {
            [
                "D:\\Games\\BF4\\bf4.exe",
                "C:\\Install\\bf4_x86.exe",
                "C:\\Install\\Game\\Bin\\TS4_x64.exe",
            ]
            .contains(&p.as_str())
        }
        .boxed()
    });
    let resolve = |file_path: &'static str| {
        let lookup = lookup.clone();
        let exists = exists.clone();
        async move { resolve_launcher_path(file_path, "C:\\Install", Some(lookup), Some(exists)).await }
    };
    assert_eq!(
        resolve("[HKEY_LOCAL_MACHINE\\SOFTWARE\\EA Games\\Battlefield 4\\Install Dir]bf4.exe")
            .await
            .as_deref(),
        Some("D:\\Games\\BF4\\bf4.exe")
    );
    assert_eq!(
        resolve(
            "[HKEY_LOCAL_MACHINE\\SOFTWARE\\WOW6432Node\\EA Games\\Battlefield 4\\Install Dir]bf4_x86.exe"
        )
        .await
        .as_deref(),
        Some("C:\\Install\\bf4_x86.exe")
    );
    assert_eq!(
        resolve("Game\\Bin\\TS4_x64.exe").await.as_deref(),
        Some("C:\\Install\\Game\\Bin\\TS4_x64.exe")
    );
    assert_eq!(resolve("https://www.ea.com/play").await, None);
    assert_eq!(resolve("missing.exe").await, None);
}

#[test]
fn splits_launcher_parameters_like_a_shell() {
    assert_eq!(
        split_parameters("-dataPath \"C:\\Data Path\" -fullscreen"),
        vec!["-dataPath", "C:\\Data Path", "-fullscreen"]
    );
    assert_eq!(split_parameters(""), Vec::<String>::new());
}

// --- Origin *.mfst --------------------------------------------------------------------------------------------

#[test]
fn parses_the_install_path_offer_id_and_state() {
    let text = "?currentstate=kReadyToStart&ddinitialdownload=0&dipinstallpath=C%3A%5CProgram%20Files%20%28x86%29%5COrigin%20Games%5CTitanfall%5C&id=OFB-EAST%3A109552409&previousstate=kCompleted";
    assert_eq!(
        parse_mfst(text, Some("OFB-EAST109552409.mfst")),
        MfstInfo {
            offer_id: Some("OFB-EAST:109552409".into()),
            install_path: Some("C:\\Program Files (x86)\\Origin Games\\Titanfall".into()),
            state: Some("kReadyToStart".into()),
        }
    );
}

#[test]
fn derives_the_offer_id_from_the_file_name_when_the_text_lacks_it() {
    assert_eq!(
        parse_mfst(
            "?currentstate=kPaused&dipinstallpath=D%3A%5CGames%5CApex",
            Some("Origin.OFR.50.0002694.mfst")
        ),
        MfstInfo {
            offer_id: Some("Origin.OFR.50.0002694".into()),
            install_path: Some("D:\\Games\\Apex".into()),
            state: Some("kPaused".into()),
        }
    );
    assert_eq!(
        parse_mfst(
            "?dipinstallpath=D%3A%5CGames%5CBF",
            Some("OFB-EAST55409.mfst")
        )
        .offer_id
        .as_deref(),
        Some("OFB-EAST:55409")
    );
    assert_eq!(parse_mfst("", None).install_path, None);
}

#[test]
fn treats_only_completed_download_states_as_installed() {
    assert!(is_mfst_installed(Some("kReadyToStart")));
    assert!(is_mfst_installed(Some("kCompleted")));
    // `null` and `undefined` are both "no state".
    assert!(is_mfst_installed(None));
    assert!(!is_mfst_installed(Some("kPaused")));
    assert!(!is_mfst_installed(Some("kTransferring")));
    assert!(!is_mfst_installed(Some("kEnqueued")));
    assert!(!is_mfst_installed(Some("kInstalling")));
}

#[tokio::test]
async fn does_not_turn_a_paused_or_in_flight_download_into_a_candidate() {
    let root = "C:\\ProgramData\\Origin\\LocalContent";
    let manifests: Arc<IndexMap<String, String>> = Arc::new(IndexMap::from([
        (
            format!("{root}\\Titanfall\\OFB-EAST109552409.mfst"),
            "?currentstate=kReadyToStart&dipinstallpath=C%3A%5COrigin%20Games%5CTitanfall%5C&id=OFB-EAST%3A109552409".to_string(),
        ),
        (
            format!("{root}\\Apex\\Origin.OFR.50.0002694.mfst"),
            "?currentstate=kPaused&dipinstallpath=D%3A%5CGames%5CApex&id=Origin.OFR.50.0002694".to_string(),
        ),
        (
            format!("{root}\\BF2042\\Origin.OFR.50.0004000.mfst"),
            "?currentstate=kTransferring&dipinstallpath=D%3A%5CGames%5CBF2042&id=Origin.OFR.50.0004000".to_string(),
        ),
        (
            format!("{root}\\Legacy\\OFB-EAST55409.mfst"),
            "?dipinstallpath=D%3A%5CGames%5CBF".to_string(),
        ),
    ]));
    let walked = manifests.clone();
    let read = manifests.clone();
    let candidates = candidates_from_mfst(
        &silent(),
        Some(MfstScanDeps {
            root: Some(root.to_string()),
            is_directory: Some(Arc::new(move |p: String| async move { p == root }.boxed())),
            walk: Some(Arc::new(move |_root: String, _options: WalkOptions| {
                let entries: Vec<WalkEntry> = walked
                    .keys()
                    .map(|path| WalkEntry {
                        path: PathBuf::from(path),
                        name: path.rsplit('\\').next().unwrap_or_default().to_string(),
                        depth: 1,
                        is_directory: false,
                    })
                    .collect();
                futures::stream::iter(entries).boxed()
            })),
            read_text: Some(Arc::new(move |p: String| {
                let read = read.clone();
                async move { read.get(&p).cloned() }.boxed()
            })),
        }),
    )
    .await;
    let mut dirs: Vec<&str> = candidates.iter().map(|c| c.dir.as_str()).collect();
    dirs.sort();
    assert_eq!(dirs, vec!["C:\\Origin Games\\Titanfall", "D:\\Games\\BF"]);
    assert_eq!(
        candidates
            .iter()
            .find(|c| c.offer_id.as_deref() == Some("OFB-EAST:109552409"))
            .and_then(|c| c.mfst_state.as_deref()),
        Some("kReadyToStart")
    );
    assert!(candidates
        .iter()
        .all(|c| c.sources.contains(&EaCandidateSource::Mfst)));
}

// --- candidate folders ----------------------------------------------------------------------------------------

#[test]
fn collapses_dlc_rows_onto_the_base_game_and_strips_trademarks() {
    let rows = vec![
        entry(json!({
            "keyName": "{C05D8CDB}_The Sims 3 Pets",
            "displayName": "The Sims™ 3 Pets",
            "installLocation": "C:\\Program Files\\EA Games\\The Sims 3\\",
            "publisher": "Electronic Arts Inc.",
            "displayIcon": "\"C:\\Program Files\\EA Games\\The Sims 3\\EP05\\Sims3EP05.ico\""
        })),
        entry(json!({
            "keyName": "{C05D8CDB}",
            "displayName": "The Sims™ 3",
            "installLocation": "C:\\Program Files\\EA Games\\The Sims 3\\",
            "publisher": "Electronic Arts Inc.",
            "displayIcon": "\"C:\\Program Files\\EA Games\\The Sims 3\\Game\\Bin\\Sims3Launcher.exe\""
        })),
        entry(json!({
            "keyName": "{0843d159}",
            "displayName": "EA app",
            "installLocation": "",
            "publisher": "Electronic Arts"
        })),
        entry(json!({
            "keyName": "Steam App 620",
            "displayName": "Portal 2",
            "installLocation": "C:\\Steam\\steamapps\\common\\Portal 2",
            "publisher": "Valve"
        })),
    ];
    let candidates = candidates_from_uninstall_entries(&rows);
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].dir, "C:\\Program Files\\EA Games\\The Sims 3");
    assert_eq!(candidates[0].uninstall_title.as_deref(), Some("The Sims 3"));
    assert_eq!(
        candidates[0].display_icon.as_deref(),
        Some("C:\\Program Files\\EA Games\\The Sims 3\\Game\\Bin\\Sims3Launcher.exe")
    );
    assert_eq!(
        candidates[0].sources.iter().copied().collect::<Vec<_>>(),
        vec![EaCandidateSource::Uninstall]
    );
}

#[test]
fn merges_sources_by_normalized_directory() {
    let merged = merge_candidates(&[
        vec![EaCandidate {
            uninstall_title: Some("Apex Legends".into()),
            ..EaCandidate::new("C:\\Games\\Apex", &[EaCandidateSource::Uninstall])
        }],
        vec![EaCandidate {
            offer_id: Some("Origin.OFR.50.0002694".into()),
            mfst_state: Some("kReadyToStart".into()),
            ..EaCandidate::new("c:/games/apex/", &[EaCandidateSource::Mfst])
        }],
        vec![
            EaCandidate::new("C:\\Games\\Apex", &[EaCandidateSource::Root]),
            EaCandidate::new("C:\\Games\\Other", &[EaCandidateSource::Root]),
        ],
    ]);
    assert_eq!(merged.len(), 2);
    assert_eq!(merged[0].dir, "C:\\Games\\Apex");
    assert_eq!(merged[0].uninstall_title.as_deref(), Some("Apex Legends"));
    assert_eq!(merged[0].offer_id.as_deref(), Some("Origin.OFR.50.0002694"));
    let mut seen: Vec<&str> = merged[0].sources.iter().map(|s| s.as_str()).collect();
    seen.sort();
    assert_eq!(seen, vec!["mfst", "root", "uninstall"]);
}

// --- scanned games --------------------------------------------------------------------------------------------

fn candidate() -> EaCandidate {
    EaCandidate {
        dir: "C:\\Games\\Battlefield 4".into(),
        uninstall_title: Some("Battlefield 4".into()),
        display_icon: Some("C:\\Games\\Battlefield 4\\bf4.ico".into()),
        offer_id: None,
        mfst_state: None,
        sources: sources(&[EaCandidateSource::Uninstall]),
    }
}

fn extra(pairs: Value) -> Option<IndexMap<String, Value>> {
    serde_json::from_value(pairs).ok()
}

fn icon(path: &str) -> Option<IndexMap<MediaKind, String>> {
    Some(IndexMap::from([(MediaKind::Icon, path.to_string())]))
}

#[test]
fn launches_through_origin2_game_launch_when_a_content_id_is_known() {
    let game = build_scanned_game(EaGameInput {
        candidate: candidate(),
        installer_data: parse_installer_data(INSTALLER_DATA),
        exe_path: Some("C:\\Games\\Battlefield 4\\bf4.exe".into()),
        launcher_parameters: String::new(),
        icon_path: Some("C:\\Games\\Battlefield 4\\bf4.ico".into()),
    });
    assert_eq!(game.external_id, "1013894");
    assert_eq!(game.title, "Battlefield 4");
    assert_eq!(
        game.launch,
        LaunchSpec::Uri {
            uri: "origin2://game/launch?offerIds=1013894".into()
        }
    );
    assert_eq!(
        game.tracking,
        TrackingSpec::InstallDir {
            install_dir: "C:\\Games\\Battlefield 4".into()
        }
    );
    assert_eq!(
        game.exe_path.as_deref(),
        Some("C:\\Games\\Battlefield 4\\bf4.exe")
    );
    assert_eq!(game.local_media, icon("C:\\Games\\Battlefield 4\\bf4.ico"));
    // Every content id of the install, so the account import recognises the record under the edition's id too.
    assert_eq!(
        game.extra,
        extra(json!({
            "hasInstallerManifest": true,
            "contentId": "1013894",
            "contentIds": "1013894;1018201"
        }))
    );
}

#[test]
fn uses_the_mfst_offer_id_and_keeps_it_in_extra() {
    let game = build_scanned_game(EaGameInput {
        candidate: EaCandidate {
            offer_id: Some("OFB-EAST:109552409".into()),
            ..candidate()
        },
        installer_data: None,
        exe_path: None,
        launcher_parameters: String::new(),
        icon_path: None,
    });
    assert_eq!(game.external_id, "OFB-EAST:109552409");
    assert_eq!(
        game.launch,
        LaunchSpec::Uri {
            uri: "origin2://game/launch?offerIds=OFB-EAST:109552409".into()
        }
    );
    assert_eq!(
        game.extra,
        extra(json!({
            "hasInstallerManifest": false,
            "contentId": "OFB-EAST:109552409",
            "eaOfferId": "OFB-EAST:109552409"
        }))
    );
}

#[cfg(windows)]
#[test]
fn runs_the_executable_when_there_is_no_content_id_else_opens_the_library() {
    let with_exe = build_scanned_game(EaGameInput {
        candidate: EaCandidate {
            display_icon: None,
            ..candidate()
        },
        installer_data: None,
        exe_path: Some("C:\\Games\\Battlefield 4\\bf4.exe".into()),
        launcher_parameters: "-fullscreen".into(),
        icon_path: None,
    });
    assert_eq!(
        with_exe.launch,
        LaunchSpec::Exec {
            file: "C:\\Games\\Battlefield 4\\bf4.exe".into(),
            args: vec!["-fullscreen".into()],
            cwd: Some("C:\\Games\\Battlefield 4".into()),
        }
    );
    let hash = with_exe
        .external_id
        .strip_prefix("path:")
        .expect("a path id");
    assert_eq!(hash.len(), 16);
    assert!(hash
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'));
    assert_eq!(with_exe.local_media, None);
    let bare = build_scanned_game(EaGameInput {
        candidate: EaCandidate::new("D:\\EA\\Thing", &[EaCandidateSource::Mfst]),
        installer_data: None,
        exe_path: None,
        launcher_parameters: String::new(),
        icon_path: None,
    });
    assert_eq!(
        bare.launch,
        LaunchSpec::Uri {
            uri: "origin2://library/open".into()
        }
    );
    assert_eq!(bare.title, "Thing");
}

#[test]
fn only_records_an_uninstall_icon_when_the_file_exists() {
    let no_icon = build_scanned_game(EaGameInput {
        candidate: candidate(),
        installer_data: None,
        exe_path: Some("C:\\Games\\Battlefield 4\\bf4.exe".into()),
        launcher_parameters: String::new(),
        icon_path: None,
    });
    assert_eq!(no_icon.local_media, None);
    let with_icon = build_scanned_game(EaGameInput {
        candidate: EaCandidate {
            display_icon: None,
            ..candidate()
        },
        installer_data: None,
        exe_path: Some("C:\\Games\\Battlefield 4\\bf4.exe".into()),
        launcher_parameters: String::new(),
        icon_path: Some("C:\\Games\\Battlefield 4\\bf4.ico".into()),
    });
    assert_eq!(
        with_icon.local_media,
        icon("C:\\Games\\Battlefield 4\\bf4.ico")
    );
}

// --- candidate evaluation -------------------------------------------------------------------------------------

const DIR: &str = "C:\\Games\\Battlefield 4";
const MANIFEST_PATH: &str = "C:\\Games\\Battlefield 4\\__Installer\\installerdata.xml";
const EXE: &str = "C:\\Games\\Battlefield 4\\bf4.exe";
const ICO: &str = "C:\\Games\\Battlefield 4\\bf4.ico";

fn with_manifest(exe: Option<&str>) -> CandidateDeps {
    fake_fs(FakeFs {
        dirs: vec![DIR.into()],
        texts: vec![(MANIFEST_PATH.into(), INSTALLER_DATA.into())],
        exe: exe.map(str::to_string),
        ..Default::default()
    })
}

fn folder_only() -> CandidateDeps {
    fake_fs(FakeFs {
        dirs: vec![DIR.into()],
        ..Default::default()
    })
}

#[cfg(windows)]
#[tokio::test]
async fn skips_an_mfst_only_folder_whose_launcher_exe_is_not_there_yet_download_in_progress() {
    let candidate = EaCandidate {
        offer_id: Some("OFB-EAST:1013894".into()),
        mfst_state: Some("kReadyToStart".into()),
        ..EaCandidate::new(DIR, &[EaCandidateSource::Mfst])
    };
    let log = silent();
    // Folder and manifest exist, exe does not: still downloading or left over after an uninstall.
    let partial = with_manifest(None);
    assert_eq!(
        evaluate_candidate(&candidate, &log, Some(&partial)).await,
        None
    );
    // Folder only, no installerdata.xml at all.
    assert_eq!(
        evaluate_candidate(&candidate, &log, Some(&folder_only())).await,
        None
    );
    // Missing folder.
    assert_eq!(
        evaluate_candidate(&candidate, &log, Some(&fake_fs(FakeFs::default()))).await,
        None
    );
    // Complete install: manifest plus a resolvable launcher.
    let complete = with_manifest(Some(EXE));
    let game = evaluate_candidate(&candidate, &log, Some(&complete))
        .await
        .expect("a game");
    assert_eq!(game.external_id, "1013894");
    assert_eq!(game.exe_path.as_deref(), Some(EXE));
    assert_eq!(
        game.launch,
        LaunchSpec::Uri {
            uri: "origin2://game/launch?offerIds=1013894".into()
        }
    );
}

#[cfg(windows)]
#[tokio::test]
async fn ignores_a_root_only_folder_without_a_manifest_and_keeps_one_with_a_manifest_and_exe() {
    let candidate = EaCandidate::new(DIR, &[EaCandidateSource::Root]);
    let log = silent();
    assert_eq!(
        evaluate_candidate(&candidate, &log, Some(&folder_only())).await,
        None
    );
    let complete = with_manifest(Some(EXE));
    assert_eq!(
        evaluate_candidate(&candidate, &log, Some(&complete))
            .await
            .map(|game| game.title)
            .as_deref(),
        Some("Battlefield 4")
    );
}

#[cfg(windows)]
#[tokio::test]
async fn accepts_an_uninstall_row_without_an_exe_and_checks_that_its_icon_exists() {
    let candidate = EaCandidate {
        uninstall_title: Some("Battlefield 4".into()),
        display_icon: Some(ICO.into()),
        ..EaCandidate::new(DIR, &[EaCandidateSource::Uninstall])
    };
    let log = silent();
    let icon_gone = evaluate_candidate(&candidate, &log, Some(&folder_only()))
        .await
        .expect("a game");
    assert_eq!(icon_gone.title, "Battlefield 4");
    assert_eq!(icon_gone.local_media, None);
    assert_eq!(
        icon_gone.launch,
        LaunchSpec::Uri {
            uri: "origin2://library/open".into()
        }
    );

    let icon_present = evaluate_candidate(
        &candidate,
        &log,
        Some(&fake_fs(FakeFs {
            dirs: vec![DIR.into()],
            files: vec![ICO.into()],
            ..Default::default()
        })),
    )
    .await
    .expect("a game");
    assert_eq!(icon_present.local_media, icon(ICO));

    // A DisplayIcon that is an executable doubles as the launch exe when the manifest has none.
    let exe_icon = evaluate_candidate(
        &EaCandidate {
            display_icon: Some(EXE.into()),
            ..candidate.clone()
        },
        &log,
        Some(&fake_fs(FakeFs {
            dirs: vec![DIR.into()],
            files: vec![EXE.into()],
            ..Default::default()
        })),
    )
    .await
    .expect("a game");
    assert_eq!(exe_icon.exe_path.as_deref(), Some(EXE));
    assert!(matches!(
        &exe_icon.launch,
        LaunchSpec::Exec { file, .. } if file == EXE
    ));
    assert_eq!(exe_icon.local_media, None);
}

// --- ea integration (this machine) ----------------------------------------------------------------------------

#[tokio::test]
async fn detects_the_client_and_scans_without_throwing() {
    let provider = ea_provider();
    let client = provider.detect_client().await.expect("a client answer");
    println!(
        "[ea] client: {}",
        serde_json::to_string(&client).unwrap_or_default()
    );
    if !client.installed {
        println!("[ea] EA app is not installed on this machine; scan skipped");
        return;
    }
    let resources: PathBuf = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("resources")
        .join("systems");
    let games = provider
        .scan_installed(&ScanContext {
            settings: default_settings(),
            log: create_logger("ea-test"),
            resources_dir: resources,
            progress: Arc::new(|_found: usize, _message: Option<&str>| {}),
        })
        .await
        .expect("a scan");
    println!(
        "[ea] {} game(s): {}",
        games.len(),
        games
            .iter()
            .map(|g| format!(
                "{} [{}] {} -> {}",
                g.title,
                g.external_id,
                g.install_dir.as_deref().unwrap_or_default(),
                serde_json::to_string(&g.launch).unwrap_or_default()
            ))
            .collect::<Vec<_>>()
            .join("; ")
    );
    for g in &games {
        assert_eq!(g.source, SourceId::Ea);
        assert!(!g.title.is_empty());
        assert!(g.install_dir.as_deref().is_some_and(|dir| !dir.is_empty()));
        assert!(matches!(g.tracking, TrackingSpec::InstallDir { .. }));
    }
}
