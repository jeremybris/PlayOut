//! service.test.ts: "catalog and matching", "installs and updates", "settings" and "achievements".

use std::sync::Arc;

use parking_lot::Mutex;
use playout_shared::recomp::{RecompEntryRl, RecompImportLauncher, RecompImportedFrom};
use serde_json::json;

use super::*;
use crate::recomp::state::create_recomp_state;

// --- recomp service: catalog and matching ------------------------------------------------------------------------

#[tokio::test]
async fn matches_a_game_not_in_the_library_a_hosts_with_the_catalogs_once_they_are_loaded() {
    let env = Env::new();
    let h = harness(&env, Opts::default());
    let host_only = make_game(json!({ "id": "remote:host-1:rom:n64:x" }));
    assert_eq!(h.service.recomp_for_game(&host_only), None);
    h.service.refresh_recomp_catalog().await.unwrap();
    let info = h.service.recomp_for_game(&host_only).unwrap();
    assert_matches(&info, json!({ "titleKey": key(), "count": 2 }));
    assert_eq!(
        h.service
            .recomp_for_game(&make_game(json!({ "title": "Not A Recompiled Game" }))),
        Some(None)
    );
}

#[tokio::test]
async fn matches_the_library_to_the_catalog_and_writes_metadata_recomp() {
    let env = Env::new();
    let h = harness(&env, Opts::default());
    let status = h.service.refresh_recomp_catalog().await.unwrap();
    assert_matches(
        &status,
        json!({ "entries": 3, "titles": 2, "matchedGames": 1, "offline": ["recomplauncher"] }),
    );
    assert_matches(
        &h.recomp(),
        json!({ "titleKey": key(), "count": 2, "installed": [], "preferred": ZELDA }),
    );
    assert!(h
        .events()
        .iter()
        .any(|e| e.name().as_str() == "library:changed"));
}

#[tokio::test]
async fn skips_games_streamed_from_another_pc() {
    let env = Env::new();
    let h = harness(
        &env,
        with_game(json!({ "remote": {
            "hostId": "h",
            "hostName": "Host",
            "hostGameId": "rom:n64:mm",
            "streamable": true,
            "downloadable": true
        } })),
    );
    h.service.refresh_recomp_catalog().await.unwrap();
    assert_eq!(h.recomp(), None);
}

#[tokio::test]
async fn lists_the_game_recomps_with_library_files_picked_for_the_game_need() {
    let env = Env::new();
    let h = harness(&env, Opts::default());
    let view = h.service.get_game_recomps(&h.game_id).await.unwrap();
    let view = view.expect("recompilations");
    let ids: Vec<&str> = view.entries.iter().map(|e| e.id.as_str()).collect();
    assert_eq!(ids, [ZELDA, OTHER]);
    assert_eq!(view.preferred, ZELDA);
    assert_eq!(view.library_files, [s(&h.rom)]);
    assert_matches(
        &view.game_files[ZELDA][0],
        json!({ "id": "game", "path": s(&h.rom), "source": "library", "ready": true }),
    );
}

#[tokio::test]
async fn returns_null_for_a_game_without_recompilations() {
    let env = Env::new();
    let h = harness(&env, with_game(json!({ "title": "Some Other Game" })));
    assert_eq!(h.service.get_game_recomps(&h.game_id).await.unwrap(), None);
}

#[tokio::test]
async fn remembers_the_preferred_version_per_title() {
    let env = Env::new();
    let h = harness(&env, Opts::default());
    let set = h.service.set_preferred_recomp(&h.game_id, OTHER).await;
    set.unwrap();
    assert_eq!(h.recomp().unwrap().preferred, OTHER);
    assert_contains(
        &err_of(h.service.set_preferred_recomp(&h.game_id, SETUP).await),
        "not a recompilation",
    );
}

// --- recomp service: installs and updates ------------------------------------------------------------------------

/// `checkRecompUpdates()` as pairs.
async fn updates(h: &Harness) -> Vec<(String, String)> {
    let found = h.service.check_recomp_updates().await.unwrap();
    found.into_iter().collect()
}

fn update(tag: &str) -> Vec<(String, String)> {
    vec![(ZELDA.to_string(), tag.to_string())]
}

#[tokio::test]
async fn installs_the_newest_release_saves_the_record_and_marks_the_game() {
    let env = Env::new();
    let h = harness(&env, Opts::default());
    install_and_wait(&h, ZELDA).await;
    assert_eq!(
        h.installs(),
        [Install {
            id: ZELDA.to_string(),
            tag: "v2.0.0".to_string(),
            previous: None
        }]
    );
    let view = h.service.get_game_recomps(&h.game_id).await.unwrap();
    assert_eq!(view.unwrap().installed[ZELDA].tag, "v2.0.0");
    assert_eq!(h.recomp().unwrap().installed, [ZELDA]);
    let settings = h.service.get_recomp_settings().await.unwrap();
    assert_eq!(settings.root, s(&h.root));
    assert_eq!(settings.rows.len(), 1);
    let row = &settings.rows[0];
    assert_eq!(row.entry.id, ZELDA);
    assert_eq!(row.game_ids, [h.game_id.as_str()]);
    assert_eq!(
        serde_json::to_value(&row.alternatives).unwrap(),
        json!([{ "id": OTHER, "name": "MM Port", "installed": false }])
    );
}

#[tokio::test]
async fn installs_a_chosen_release_then_finds_and_applies_the_update() {
    let env = Env::new();
    let h = harness(&env, Opts::default());
    install_tag(&h, ZELDA, Some("v1.0.0")).await;
    assert_eq!(h.install_tags(), ["v1.0.0"]);
    assert_eq!(updates(&h).await, update("v2.0.0"));
    assert_eq!(h.row().await.update.as_deref(), Some("v2.0.0"));
    h.service.update_all_recomps().await.unwrap();
    until_eq(2, || async { h.installs().len() }).await;
    until_eq("v2.0.0".to_string(), || async {
        h.row().await.installed.tag
    })
    .await;
    assert_eq!(h.installs()[1].previous.as_ref().unwrap().tag, "v1.0.0");
    assert_eq!(updates(&h).await, vec![]);
}

#[tokio::test]
async fn an_import_whose_version_is_unknown_is_offered_the_newest_release_and_its_update_installs_it(
) {
    let env = Env::new();
    let root = env.root();
    let dir = root.join("Zelda 64 Recompiled (imported)");
    write(dir.join(ZELDA_EXE), "MZ");
    let mut record = installed_record(ZELDA, &dir, "V3");
    record.asset = String::new();
    record.download_bytes = 0;
    record.verified = InstalledRecompVerified::Unverified;
    record.release_files = Vec::new();
    record.imported = Some(RecompImportedFrom {
        from: RecompImportLauncher::Quiver,
        at: "2026-11-27T00:00:00Z".to_string(),
        from_dir: "C:\\Quiver Launcher\\apps\\Zelda".to_string(),
        version_known: false,
    });
    create_recomp_state(&root)
        .update(move |m| {
            m.saves_migrated = true;
            m.installed.insert(ZELDA.to_string(), record);
        })
        .await
        .unwrap();
    let h = harness(&env, Opts::default());
    assert_eq!(updates(&h).await, update("v2.0.0"));
    // Not in Update all (it may be that release already): its own Update installs it.
    h.service.update_all_recomps().await.unwrap();
    sleep_ms(50).await;
    assert_eq!(h.installs().len(), 0);
    h.service.update_recomp(ZELDA).await.unwrap();
    until_eq(1, || async { h.installs().len() }).await;
    assert_matches(
        &h.installs()[0],
        json!({ "tag": "v2.0.0", "previous": { "tag": "V3" } }),
    );
    until_eq("v2.0.0".to_string(), || async {
        h.row().await.installed.tag
    })
    .await;
    // Installed by PlayOut now: no longer an unknown version.
    assert_eq!(h.row().await.installed.imported, None);
    assert_eq!(updates(&h).await, vec![]);
}

#[tokio::test]
async fn updates_a_rolling_tag_published_again_with_another_build() {
    let env = Env::new();
    let releases = Arc::new(Mutex::new(vec![release("nightly", "2026-10-01T00:00:00Z")]));
    let h = harness(
        &env,
        Opts {
            releases: Some(releases.clone()),
            ..Opts::default()
        },
    );
    install_and_wait(&h, ZELDA).await;
    assert_eq!(updates(&h).await, vec![]);
    // The same tag, deleted and created again: another file under the same name.
    let mut again = release("nightly", "2026-11-01T00:00:00Z");
    again.assets[0].size = 2000;
    releases.lock()[0] = again;
    assert_eq!(updates(&h).await, update("nightly"));
    h.service.update_all_recomps().await.unwrap();
    until_eq(2, || async { h.installs().len() }).await;
    assert_matches(
        &h.installs()[1],
        json!({ "tag": "nightly", "previous": { "tag": "nightly" } }),
    );
}

#[tokio::test]
async fn reports_a_release_that_does_not_exist_as_a_failed_install() {
    let env = Env::new();
    let h = harness(&env, Opts::default());
    install_tag(&h, ZELDA, Some("v9")).await;
    assert_matches(
        &h.progress().last(),
        json!({ "id": ZELDA, "phase": "failed" }),
    );
    assert_eq!(h.installs().len(), 0);
}

#[tokio::test]
async fn refuses_a_second_install_of_the_same_recompilation_while_one_is_queued() {
    let env = Env::new();
    let h = harness(&env, Opts::default());
    h.service.install_recomp(ZELDA, None).await.unwrap();
    assert_contains(
        &err_of(h.service.install_recomp(ZELDA, None).await),
        "already installing",
    );
}

#[tokio::test]
async fn uninstalls_and_unmarks_the_game() {
    let env = Env::new();
    let h = harness(&env, Opts::default());
    install_and_wait(&h, ZELDA).await;
    h.service.uninstall_recomp(ZELDA).await.unwrap();
    assert_eq!(h.uninstalls(), [ZELDA]);
    assert_eq!(h.recomp().unwrap().installed, Vec::<String>::new());
    assert_eq!(h.rows().await, vec![]);
}

#[tokio::test]
async fn maps_releases_for_the_updates_list() {
    let env = Env::new();
    let h = harness(&env, Opts::default());
    let list = h.service.get_recomp_releases(ZELDA).await.unwrap();
    // Main marks the newest and which choices pin, so the screens label and warn as it acts.
    let asset = json!({ "name": "Zelda64Recompiled-Windows.zip" });
    assert_matches(
        &list,
        json!([
            { "tag": "v2.0.0", "asset": asset, "newest": true, "pins": false },
            { "tag": "v1.0.0", "asset": asset, "newest": false, "pins": true }
        ]),
    );
    let readme = h.service.get_recomp_readme(ZELDA).await.unwrap();
    assert_eq!(readme, "# Readme");
}

// --- recomp service: settings ------------------------------------------------------------------------------------

#[tokio::test]
async fn stores_user_save_folders_as_templates_and_detects_again_on_request() {
    let env = Env::new();
    let h = harness(&env, Opts::default());
    install_and_wait(&h, ZELDA).await;
    let saves = h.folders.app_data.join("Zelda64Recompiled").join("saves");
    mkdir(&saves);
    let saves = s(saves);
    let set = |paths: Option<Vec<String>>| {
        let service = h.service.clone();
        async move { service.set_recomp_save_paths(ZELDA, paths.as_deref()).await }
    };
    assert_eq!(
        set(Some(vec![saves.clone()])).await.unwrap(),
        [saves.clone()]
    );
    let row = h.row().await;
    assert_matches(&row.installed, json!({ "saveSource": "user" }));
    assert_ne!(row.installed.save_paths[0], saves);
    assert_eq!(row.resolved_save_paths, [saves]);
    // A folder too broad to sync is left out.
    let broad = Some(vec![s(&h.folders.app_data)]);
    assert_eq!(set(broad).await.unwrap(), Vec::<String>::new());
    assert_eq!(set(None).await.unwrap(), Vec::<String>::new());
    assert_eq!(h.row().await.installed.save_source, None);
}

#[tokio::test]
async fn needs_an_install_before_game_files_can_be_picked_then_stores_the_pick() {
    let env = Env::new();
    let h = harness(&env, Opts::default());
    let set = |path: Option<String>| {
        let (service, game) = (h.service.clone(), h.game_id.clone());
        async move {
            let path = path.as_deref();
            service
                .set_recomp_game_file(&game, ZELDA, "game", path)
                .await
        }
    };
    assert_contains(&err_of(set(Some(s(&h.rom))).await), "Install");
    install_and_wait(&h, ZELDA).await;
    let other = env.tmp().join("roms").join("other.z64");
    write(&other, "x");
    let states = set(Some(s(&other))).await.unwrap();
    assert_matches(
        &states[0],
        json!({ "path": s(&other), "source": "picked", "ready": true }),
    );
    let cleared = set(None).await.unwrap();
    assert_matches(
        &cleared[0],
        json!({ "path": s(&h.rom), "source": "library" }),
    );
}

#[tokio::test]
async fn turns_the_save_copy_off_and_on_per_recompilation() {
    let env = Env::new();
    let h = harness(&env, Opts::default());
    install_and_wait(&h, ZELDA).await;
    h.service.set_recomp_cloud(ZELDA, false).await.unwrap();
    assert!(!h.row().await.installed.cloud.enabled);
    h.service.set_recomp_cloud(ZELDA, true).await.unwrap();
    assert!(h.row().await.installed.cloud.enabled);
    h.service.set_recomp_auto_update(ZELDA, true).await.unwrap();
    assert!(h.row().await.installed.auto_update);
}

#[tokio::test]
async fn updates_recompilations_set_to_update_automatically_after_the_start_up_check() {
    let env = Env::new();
    let h = harness(&env, over(|d, _| d.start_delay_ms = Some(10)));
    install_tag(&h, ZELDA, Some("v1.0.0")).await;
    h.service.set_recomp_auto_update(ZELDA, true).await.unwrap();
    h.service.start();
    until_eq(vec!["v1.0.0".to_string(), "v2.0.0".to_string()], || async {
        h.install_tags()
    })
    .await;
}

// --- recomp service: achievements --------------------------------------------------------------------------------

/// The catalog with Zelda as an Xbox 360 recompilation the catalog gives a title id and user data folder for.
fn x360_catalog() -> RecompCatalog {
    let mut c = catalog_fixture();
    let zelda = c.entries.get_mut(ZELDA).unwrap();
    zelda.system_id = "xbox360".to_string();
    zelda.rl = Some(RecompEntryRl {
        id: "zelda-x360".to_string(),
        title_id: Some("4D5307E6".to_string()),
        achievements_folder: Some("{game}\\userdata".to_string()),
    });
    c
}

#[tokio::test]
async fn marks_the_installed_recompilations_playout_reads_achievements_of_and_says_where_to_read_them(
) {
    let env = Env::new();
    let after_played: Arc<Mutex<Vec<String>>> = Arc::default();
    let played = after_played.clone();
    let h = harness(
        &env,
        over(move |d, _| {
            d.load_catalog = Some(catalog_fn(x360_catalog));
            d.after_played = Some(Arc::new(move |id: &str| played.lock().push(id.to_string())));
        }),
    );
    h.service.refresh_recomp_catalog().await.unwrap();
    assert_eq!(h.recomp().unwrap().achievements, None);
    install_and_wait(&h, ZELDA).await;
    until_eq(Some(vec![ZELDA.to_string()]), || async {
        h.recomp().and_then(|r| r.achievements)
    })
    .await;
    let row = h.row().await;
    let source = h.service.achievement_source(ZELDA).await.expect("a source");
    assert_eq!(source.recomp_id, ZELDA);
    assert_eq!(source.title_id.as_deref(), Some("4D5307E6"));
    assert_eq!(source.folder.as_deref(), Some("{game}\\userdata"));
    assert_eq!(s(&source.install), row.installed.dir);
    assert_eq!(source.save_templates, Vec::<String>::new());
    assert_eq!(source.game_files, Vec::<PathBuf>::new());
    // Not installed, or no achievements PlayOut can read: nothing.
    assert!(h.service.achievement_source(OTHER).await.is_none());
    // A play session's end has its achievements read again.
    assert_eq!(h.launch().await, started_ok());
    h.child(0).emit_exit(Some(0), None);
    until_eq(vec![ZELDA.to_string()], || async {
        after_played.lock().clone()
    })
    .await;
}

#[tokio::test]
async fn leaves_recompilations_of_other_consoles_unmarked() {
    let env = Env::new();
    let h = harness(&env, Opts::default());
    install_and_wait(&h, ZELDA).await;
    until_eq(Some(vec![ZELDA.to_string()]), || async {
        h.recomp().map(|r| r.installed)
    })
    .await;
    assert_eq!(h.recomp().unwrap().achievements, None);
    assert!(h.service.achievement_source(ZELDA).await.is_none());
}
