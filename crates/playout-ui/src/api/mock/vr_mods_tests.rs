//! Port of vrMods.test.ts.
//!
//! PORT-NOTE: the localStorage stub and the silenced console of the original have nothing to replace here: every
//! `ui_test` window starts from its own state, and the log goes to `tracing`.

use std::sync::Arc;

use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::api::PlayOutApi;
use playout_shared::types::PlayOutEvent;
use playout_shared::vr_mods::{InstalledVrModVerified, VrModProgress, VrModProgressPhase};

use super::vr_mods::{EDGE_VR, FF16_VR, PINBALL_QUEST, TOWNFALL_NEXUS, VR_DOWNLOAD_MS};
use super::{create_mock_api, MockOptions};
use crate::rt;
use crate::testing::{advance, settle, ui_test};

fn mock_api() -> Arc<dyn PlayOutApi> {
    create_mock_api(MockOptions {
        search: Some(String::new()),
    })
}

/// Every 'vr-mods:progress' of the mod `id` from now on.
fn record_progress(api: &Arc<dyn PlayOutApi>, id: &'static str) -> Arc<Mutex<Vec<VrModProgress>>> {
    let seen: Arc<Mutex<Vec<VrModProgress>>> = Arc::default();
    let list = Arc::clone(&seen);
    let _stays_subscribed = api.on(Arc::new(move |event: &PlayOutEvent| {
        if let PlayOutEvent::VrModsProgress(p) = event {
            if p.id == id {
                list.lock().push(p.clone());
            }
        }
    }));
    seen
}

fn phases(seen: &Mutex<Vec<VrModProgress>>) -> Vec<VrModProgressPhase> {
    seen.lock().iter().map(|p| p.phase).collect()
}

#[test]
fn lists_github_quest_only_and_nexus_mods_with_final_fantasy_16_vr_downloaded_one_release_behind() {
    ui_test(async {
        let api = mock_api();
        let view = api.get_vr_mods().await.unwrap();
        assert!(view.root.ends_with("VR Mods"));
        for id in [FF16_VR, EDGE_VR, PINBALL_QUEST, TOWNFALL_NEXUS] {
            assert!(view.mods.iter().any(|m| m.id == id), "{id} is listed");
        }
        let townfall = view.mods.iter().find(|m| m.id == TOWNFALL_NEXUS).unwrap();
        assert_eq!(townfall.github, None);
        assert_eq!(view.installed[FF16_VR].tag, "v0.8.0");
        assert_eq!(
            view.updates,
            IndexMap::from([(FF16_VR.to_string(), "v0.9.0".to_string())])
        );
    });
}

#[test]
fn downloads_a_github_mod_through_the_real_phases_and_refuses_non_github_ones() {
    ui_test(async {
        let api = mock_api();
        let seen = record_progress(&api, EDGE_VR);
        let changed = Arc::new(Mutex::new(0));
        let count = Arc::clone(&changed);
        let _stays_subscribed = api.on(Arc::new(move |event: &PlayOutEvent| {
            if matches!(event, PlayOutEvent::VrModsChanged(_)) {
                *count.lock() += 1;
            }
        }));
        api.download_vr_mod(EDGE_VR, None).await.unwrap();
        advance(VR_DOWNLOAD_MS + 100).await;
        let phases = phases(&seen);
        assert_eq!(phases.first(), Some(&VrModProgressPhase::Queued));
        for phase in [
            VrModProgressPhase::Checking,
            VrModProgressPhase::Downloading,
            VrModProgressPhase::Verifying,
            VrModProgressPhase::Extracting,
            VrModProgressPhase::Installing,
        ] {
            assert!(phases.contains(&phase), "{phase} was reported");
        }
        assert_eq!(phases.last(), Some(&VrModProgressPhase::Done));
        assert_eq!(*changed.lock(), 1);
        let view = api.get_vr_mods().await.unwrap();
        assert_eq!(
            view.installed[EDGE_VR].verified,
            InstalledVrModVerified::Github
        );
        let refused = api.download_vr_mod(TOWNFALL_NEXUS, None).await.unwrap_err();
        assert!(refused.message().contains("not on GitHub"));
    });
}

#[test]
fn updates_checks_for_updates_and_removes() {
    ui_test(async {
        let api = mock_api();
        api.update_vr_mod(FF16_VR).await.unwrap();
        advance(VR_DOWNLOAD_MS + 100).await;
        let view = api.get_vr_mods().await.unwrap();
        assert_eq!(view.installed[FF16_VR].tag, "v0.9.0");
        assert!(api.check_vr_mod_updates().await.unwrap().is_empty());

        let seen = record_progress(&api, FF16_VR);
        let removed = Arc::new(Mutex::new(None));
        rt::spawn_detached({
            let api = Arc::clone(&api);
            let removed = Arc::clone(&removed);
            async move {
                let result = api.remove_vr_mod(FF16_VR).await;
                *removed.lock() = Some(result);
            }
        });
        settle().await;
        // Busy while its folder is deleted: no download of it starts meanwhile.
        let refused = api.update_vr_mod(FF16_VR).await.unwrap_err();
        assert!(refused.message().contains("being removed"));
        let refused = api.download_vr_mod(FF16_VR, None).await.unwrap_err();
        assert!(refused.message().contains("being removed"));
        advance(500).await;
        assert_eq!(removed.lock().take(), Some(Ok(())));
        assert_eq!(
            phases(&seen),
            [VrModProgressPhase::Removing, VrModProgressPhase::Done]
        );
        assert!(api.get_vr_mods().await.unwrap().installed.is_empty());
    });
}

#[test]
fn fails_a_quest_only_mod_with_no_download() {
    ui_test(async {
        let api = mock_api();
        let seen = record_progress(&api, PINBALL_QUEST);
        api.download_vr_mod(PINBALL_QUEST, None).await.unwrap();
        advance(VR_DOWNLOAD_MS).await;
        assert_eq!(phases(&seen).last(), Some(&VrModProgressPhase::Failed));
    });
}
