//! Links into Windows' own Settings app (port of `src/main/system/windows-settings.ts`).

use std::sync::Arc;

use futures::future::BoxFuture;
use playout_shared::types::WindowsSettingsPage;

use crate::host::host;

/// Windows Settings deep links (ms-settings: URI scheme). The research reports give no page table, so these are
/// the documented Windows 11 page names. Controllers have no page of their own: "Bluetooth & devices > Devices"
/// is where Windows 11 lists and configures them.
pub const SETTINGS_URIS: [(WindowsSettingsPage, &str); 6] = [
    (WindowsSettingsPage::Bluetooth, "ms-settings:bluetooth"),
    (WindowsSettingsPage::Wifi, "ms-settings:network-wifi"),
    (WindowsSettingsPage::Sound, "ms-settings:sound"),
    (WindowsSettingsPage::Display, "ms-settings:display"),
    (WindowsSettingsPage::Power, "ms-settings:powersleep"),
    (WindowsSettingsPage::Gamepad, "ms-settings:connecteddevices"),
];

/// Fails when the page has no link (none of today's: a page added to the type without a row in the table).
pub fn settings_uri(page: WindowsSettingsPage) -> anyhow::Result<&'static str> {
    SETTINGS_URIS
        .iter()
        .find(|(known, _)| *known == page)
        .map(|(_, uri)| *uri)
        .ok_or_else(|| anyhow::anyhow!("Unknown Windows Settings page: {}", page.as_str()))
}

/// Opens an address in its default program.
pub type OpenExternal = Arc<dyn Fn(&str) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>;

/// `open`: `None` is the host's `open_external`.
pub async fn open_windows_settings(
    page: WindowsSettingsPage,
    open: Option<&OpenExternal>,
) -> anyhow::Result<()> {
    let uri = settings_uri(page)?;
    match open {
        Some(open) => open(uri).await,
        None => host().open_external(uri).await,
    }
}
