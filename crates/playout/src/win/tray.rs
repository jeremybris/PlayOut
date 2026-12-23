//! `Tray` and its `Menu`: the icon next to the clock, on the UI thread.

use std::path::Path;
use std::sync::Arc;

use anyhow::Context;
use playout_core::host::{HostEvent, TrayId, TrayMenuItem};
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSMICON};

use super::shared::Shared;

/// The icon's pixels, at the size Windows draws tray icons in. Read on the caller's thread, so an unreadable picture
/// is its error.
pub struct TrayPicture {
    rgba: Vec<u8>,
    size: u32,
}

impl TrayPicture {
    pub fn read(path: &Path) -> anyhow::Result<Self> {
        let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        let picture = image::load_from_memory_with_format(&bytes, image::ImageFormat::Png)
            .with_context(|| format!("decoding {}", path.display()))?;
        // SAFETY: no preconditions.
        let size = unsafe { GetSystemMetrics(SM_CXSMICON) }.clamp(16, 64) as u32;
        let scaled = picture.resize_exact(size, size, image::imageops::FilterType::Lanczos3);
        Ok(Self {
            rgba: scaled.to_rgba8().into_raw(),
            size,
        })
    }
}

fn menu_of(tray: TrayId, items: &[TrayMenuItem]) -> anyhow::Result<Menu> {
    let menu = Menu::new();
    for item in items {
        match item {
            TrayMenuItem::Item { id, label } => {
                // Which icon's menu it is goes with the entry: the event names the entry only.
                let id = MenuId::new(format!("{}:{id}", tray.0));
                // `&` marks a mnemonic in a native menu; Electron's labels escape nothing either.
                menu.append(&MenuItem::with_id(id, label, true, None))?;
            }
            TrayMenuItem::Separator => menu.append(&PredefinedMenuItem::separator())?,
        }
    }
    Ok(menu)
}

pub fn create(
    tray: TrayId,
    picture: TrayPicture,
    tooltip: &str,
    items: &[TrayMenuItem],
) -> anyhow::Result<TrayIcon> {
    let icon = Icon::from_rgba(picture.rgba, picture.size, picture.size)?;
    Ok(TrayIconBuilder::new()
        .with_id(tray.0.to_string())
        .with_icon(icon)
        .with_tooltip(tooltip)
        .with_menu(Box::new(menu_of(tray, items)?))
        // The left button is "show PlayOut" (`TrayClick`); the right one opens the menu.
        .with_menu_on_left_click(false)
        .build()?)
}

pub fn set_menu(icon: &TrayIcon, tray: TrayId, items: &[TrayMenuItem]) -> anyhow::Result<()> {
    icon.set_menu(Some(Box::new(menu_of(tray, items)?)));
    Ok(())
}

/// Report clicks as host events. Before Dioxus starts: the first handler set is the one that stays, and Dioxus sets
/// its own.
pub fn listen(shared: &Arc<Shared>) {
    let clicks = shared.clone();
    TrayIconEvent::set_event_handler(Some(move |event| {
        if let TrayIconEvent::Click {
            id,
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        } = event
        {
            if let Ok(tray) = id.0.parse() {
                let shared = clicks.clone();
                clicks.post(move |_| {
                    shared
                        .state
                        .emit(HostEvent::TrayClick { tray: TrayId(tray) });
                });
            }
        }
    }));
    let chosen = shared.clone();
    MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
        let Some((tray, id)) = event.id.0.split_once(':') else {
            return;
        };
        if let Ok(tray) = tray.parse() {
            let (shared, id) = (chosen.clone(), id.to_string());
            chosen.post(move |_| {
                shared.state.emit(HostEvent::TrayMenuClick {
                    tray: TrayId(tray),
                    id,
                });
            });
        }
    }));
}
