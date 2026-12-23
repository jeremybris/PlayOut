//! PORT-NOTE: `renderToStaticMarkup` on a mocked store is the component's first render on the real one here: the
//! rendered text is read before any effect ran.

#[allow(dead_code)]
#[path = "../components/console_icon_tests/page.rs"]
mod page;

use playout_shared::overlay::PowerChoice;
use playout_shared::overlay_extras::{
    AutoHdrStatus, CpuBoostStatus, FrameLimitStatus, OverlayExtrasStatus, PerfOverlayLevel,
    PerfOverlayStatus, RtssStatus, RtssStatusState, SyncRefreshStatus,
};

use self::page::{page_test, Page};
use super::extras_tiles::ExtrasTiles;
use super::overlay_store::OVERLAY_STORE;
use dioxus::prelude::*;

fn status(rtss_tiles: bool, osd_tile: bool) -> OverlayExtrasStatus {
    OverlayExtrasStatus {
        rtss: RtssStatus {
            state: RtssStatusState::Running,
            version: Some("7.3.7".into()),
        },
        rtss_tiles,
        osd_tile,
        frame_limit: FrameLimitStatus {
            available: true,
            reason: None,
            fps: 60,
            chosen: 60,
            options: vec![0, 60],
            exe: Some("Game.exe".into()),
            game_id: None,
        },
        sync: SyncRefreshStatus {
            enabled: false,
            available: true,
            reason: None,
            hz: Some(60),
        },
        perf_overlay: PerfOverlayStatus {
            level: PerfOverlayLevel::Off,
            available: true,
            reason: None,
            drawing: false,
        },
        auto_hdr: AutoHdrStatus {
            enabled: Some(true),
            hdr_on: Some(true),
            available: true,
            reason: None,
            note: "Applies to games started next".into(),
        },
        cpu_boost: CpuBoostStatus {
            enabled: true,
            available: true,
            reason: None,
            profile: Some(PowerChoice::Balanced),
            overridden: false,
        },
        clash: None,
    }
}

fn html(extras: Option<OverlayExtrasStatus>, extras_unavailable: bool) -> String {
    let mut page = Page::new(|| {
        rsx! {
            ExtrasTiles {}
        }
    });
    page.run(|| {
        OVERLAY_STORE.set_state(|s| {
            s.open = false;
            s.intel = None;
            s.extras = extras;
            s.extras_unavailable = extras_unavailable;
        });
    });
    page.render();
    page.host().text()
}

#[test]
fn says_the_settings_could_not_be_read_instead_of_checking_forever() {
    page_test(async {
        assert!(html(None, false).contains("Checking the game settings"));
        assert!(html(None, true).contains("Could not read the game settings"));
    });
}

#[test]
fn hides_the_riva_tuner_tiles_until_the_in_game_check_passed() {
    page_test(async {
        let out = html(Some(status(false, false)), false);
        assert!(!out.contains("Frame rate limit"));
        assert!(!out.contains("Sync FPS"));
        assert!(!out.contains("Performance overlay"));
        assert!(out.contains("Auto HDR"));
        assert!(out.contains("CPU boost"));
        // The performance overlay passed its check first: it shows alone.
        let out = html(Some(status(false, true)), false);
        assert!(!out.contains("Frame rate limit"));
        assert!(!out.contains("Sync FPS"));
        assert!(out.contains("Performance overlay"));
        let out = html(Some(status(true, true)), false);
        assert!(out.contains("Frame rate limit"));
        assert!(out.contains("Performance overlay"));
    });
}
