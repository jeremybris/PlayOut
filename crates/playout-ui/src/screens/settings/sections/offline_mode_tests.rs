//! The port of OfflineMode.test.tsx.
//!
//! Settings › Library › Offline Mode: the toggle (Windows and Linux only), what it warns about, and the state of its
//! PeerParty download while it is on, with Try again after a failure.

mod api;
#[allow(dead_code)]
#[path = "../../../components/console_icon_tests/page.rs"]
mod page;

use std::cell::RefCell;
use std::sync::{Arc, LazyLock};

use dioxus::prelude::*;
use playout_shared::defaults::default_settings;
use playout_shared::host_platform::{host_caps, HostCaps, HostPlatform};
use playout_shared::peerparty::{OfflineModeStatus, PeerPartyProgress, PeerPartyProgressPhase};
use playout_shared::types::{LibrarySettingsPatch, PlayOutEvent, Settings, SettingsPatch};

use self::api::SpyApi;
use self::page::{page_test, El, Page};
use super::library::{LibrarySection, HOST};
use crate::api_ctx::provide_api;
use crate::input::focus::{does_focusable_exist, init_focus};
use crate::store::Shared;
use crate::window_local::WindowLocal;

/// The patches the section asked for.
static PATCHES: WindowLocal<RefCell<Vec<SettingsPatch>>> =
    WindowLocal::new(|| RefCell::new(Vec::new()));

fn windows() -> &'static HostCaps {
    static CAPS: LazyLock<HostCaps> = LazyLock::new(|| host_caps(HostPlatform::Windows));
    &CAPS
}

fn android() -> &'static HostCaps {
    static CAPS: LazyLock<HostCaps> = LazyLock::new(|| host_caps(HostPlatform::Android));
    &CAPS
}

fn status() -> OfflineModeStatus {
    OfflineModeStatus {
        installed: false,
        name: None,
        commit: None,
        checked_at: None,
        progress: None,
        error: None,
    }
}

fn ready() -> OfflineModeStatus {
    OfflineModeStatus {
        installed: true,
        name: Some("PeerParty Nightly (111f72c)".to_string()),
        ..status()
    }
}

/// A window with Settings › Library in it.
struct Opened {
    page: Page,
    api: Arc<SpyApi>,
}

impl Opened {
    /// `render(on)`, with what main answers about Offline Mode's PeerParty, on `caps`' system.
    async fn on_host(caps: fn() -> &'static HostCaps, on: bool, status: OfflineModeStatus) -> Self {
        let api = Arc::new(SpyApi::new(status));
        let mut settings: Settings = default_settings();
        settings.library.offline_mode = on;
        let settings = Shared::new(settings);
        let mut page = Page::new(move || {
            rsx! {
                LibrarySection {
                    settings: settings.clone(),
                    patch: |patch: SettingsPatch| PATCHES.with_mut(|patches| patches.push(patch)),
                }
            }
        });
        page.run(|| {
            provide_api(api.clone());
            init_focus();
            HOST.set(caps);
        });
        page.render();
        page.settle().await;
        Self { page, api }
    }

    async fn new(on: bool, status: OfflineModeStatus) -> Self {
        Self::on_host(windows, on, status).await
    }

    /// `el.textContent`.
    fn text(&self) -> String {
        self.page.host().text()
    }

    fn offline_switch(&self) -> Option<El> {
        self.page.host().first(|el| {
            el.attr("role") == Some("switch")
                && el
                    .attr("aria-label")
                    .is_some_and(|label| label.contains("Offline Mode"))
        })
    }

    #[track_caller]
    fn assert_shows(&self, part: &str) {
        let text = self.text();
        assert!(text.contains(part), "{part:?} is not in {text:?}");
    }

    #[track_caller]
    fn assert_shows_no(&self, part: &str) {
        let text = self.text();
        assert!(!text.contains(part), "{part:?} is in {text:?}");
    }
}

#[test]
fn is_off_by_default_warns_about_anti_cheat_and_cloud_saves_and_the_switch_writes_the_setting() {
    page_test(async {
        assert!(!default_settings().library.offline_mode);
        let mut opened = Opened::new(false, status()).await;
        let switch = opened.offline_switch().expect("the switch");
        assert_eq!(switch.attr("aria-checked"), Some("false"));
        opened.assert_shows("anti-cheat");
        opened.assert_shows("Cloud saves may not sync");
        opened.assert_shows("internet play off");
        assert!(opened
            .page
            .run(|| does_focusable_exist("settings:library:offlineMode")));
        opened.page.click(Some(switch)).await;
        assert_eq!(
            opened.page.run(|| PATCHES.cloned()),
            [SettingsPatch {
                library: Some(LibrarySettingsPatch {
                    offline_mode: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            }]
        );
    });
}

#[test]
fn is_not_offered_on_android() {
    page_test(async {
        let opened = Opened::on_host(android, false, status()).await;
        assert!(opened.offline_switch().is_none());
        opened.assert_shows_no("Offline Mode");
    });
}

#[test]
fn says_when_its_peerparty_is_ready_and_shows_the_download_progress() {
    page_test(async {
        let mut opened = Opened::new(true, ready()).await;
        opened.assert_shows("Ready: PeerParty Nightly (111f72c)");
        opened.page.run(|| {
            opened
                .api
                .emit(PlayOutEvent::PeerpartyOffline(OfflineModeStatus {
                    progress: Some(PeerPartyProgress {
                        game_id: None,
                        mode: None,
                        phase: PeerPartyProgressPhase::Downloading,
                        percent: Some(42.0),
                        bytes_done: None,
                        bytes_total: None,
                        message: None,
                    }),
                    ..status()
                }));
        });
        opened.page.settle().await;
        opened.assert_shows("Downloading PeerParty… 42%");
    });
}

#[test]
fn shows_a_failed_download_with_try_again() {
    page_test(async {
        let failed = OfflineModeStatus {
            error: Some("HTTP 503".to_string()),
            ..status()
        };
        let mut opened = Opened::new(true, failed).await;
        opened.assert_shows("Download failed: HTTP 503");
        let retry = opened
            .page
            .host()
            .first(|el| el.tag == "button" && el.text().contains("Try again"));
        assert!(retry.is_some());
        opened.page.click(retry).await;
        assert_eq!(*opened.api.refreshed.lock(), 1);
        opened.assert_shows("Ready: PP");
    });
}

#[test]
fn says_a_build_not_downloaded_yet_downloads_in_the_background_not_only_at_the_first_play() {
    page_test(async {
        let opened = Opened::new(true, status()).await;
        opened.assert_shows("isn’t downloaded yet. It downloads in the background");
        opened.assert_shows_no("when you first play");
    });
}

#[test]
fn shows_no_status_line_while_off() {
    page_test(async {
        let opened = Opened::new(false, ready()).await;
        opened.assert_shows_no("Ready:");
    });
}
