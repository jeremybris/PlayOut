// Port of src/main/system/windows-settings.test.ts.

use std::sync::Arc;

use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::types::WindowsSettingsPage;
use regex::Regex;

use super::windows_settings::{open_windows_settings, settings_uri, OpenExternal, SETTINGS_URIS};
use crate::host::testing::FakeHost;

// describe('windows settings links')

#[test]
fn maps_every_page_to_an_ms_settings_uri() {
    let shape = Regex::new("^ms-settings:[a-z-]+$").unwrap();
    for (page, uri) in SETTINGS_URIS {
        assert!(shape.is_match(uri), "{uri}");
        assert_eq!(settings_uri(page).unwrap(), uri);
    }
    assert_eq!(
        settings_uri(WindowsSettingsPage::Bluetooth).unwrap(),
        "ms-settings:bluetooth"
    );
    assert_eq!(
        settings_uri(WindowsSettingsPage::Wifi).unwrap(),
        "ms-settings:network-wifi"
    );
    // PORT-NOTE: the TS also passed 'nope' and expected an error; such a page cannot be made here. What a name from
    // outside goes through refuses it.
    assert!("nope".parse::<WindowsSettingsPage>().is_err());
}

#[tokio::test]
async fn opens_the_page_through_the_injected_opener() {
    let opened: Arc<Mutex<Vec<String>>> = Arc::default();
    let open: OpenExternal = {
        let opened = opened.clone();
        Arc::new(move |uri: &str| {
            opened.lock().push(uri.to_string());
            async { Ok(()) }.boxed()
        })
    };
    open_windows_settings(WindowsSettingsPage::Sound, Some(&open))
        .await
        .unwrap();
    assert_eq!(*opened.lock(), ["ms-settings:sound"]);
}

// PORT-NOTE: added. Without an opener the link goes to the host.
#[tokio::test]
async fn opens_the_page_through_the_host_by_default() {
    let host = FakeHost::new();
    let _guard = host.install();
    open_windows_settings(WindowsSettingsPage::Display, None)
        .await
        .unwrap();
    assert!(
        host.calls()
            .iter()
            .any(|call| call.contains("ms-settings:display")),
        "{:?}",
        host.calls()
    );
}
