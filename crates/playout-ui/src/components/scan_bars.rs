use dioxus::prelude::*;

use crate::dom::NodeRef;
use crate::lib::scan_bars::{
    art_scan_bar, emulator_setup_bar, hltb_scan_bar, host_sync_bar, players_scan_bar,
    ps3_update_bar, ratings_scan_bar, screenshots_scan_bar, size_scan_bar, ScanBar,
};
use crate::react::{cleanup, use_effect_with};
use crate::state::library::use_library_store;
use crate::state::ps3_updates::use_ps3_update_store;

/// The background passes' progress along the bottom edge of the window, one thin bar each, stacked: the game art
/// downloads, the install-size scan, the review scores, the HowLongToBeat times, the Steam screenshots, LaunchBox's
/// player counts, the PS3 updates and the emulator setup. While any shows, the Library's bottom band and the button
/// hints move up by their height (--scan-bar-h on <html>), so they cover nothing.
#[component]
pub fn ScanBars() -> Element {
    let size_scan = use_library_store(|s| s.size_scan.clone());
    let ratings_scan = use_library_store(|s| s.ratings_scan.clone());
    let hltb_scan = use_library_store(|s| s.hltb_scan.clone());
    let screenshots_scan = use_library_store(|s| s.screenshots_scan.clone());
    let players_scan = use_library_store(|s| s.players_scan.clone());
    let art_scan = use_library_store(|s| s.art_scan.clone());
    let host_sync = use_library_store(|s| s.host_sync.clone());
    let emulator_setup = use_library_store(|s| s.emulator_setup.clone());
    let ps3_update = use_ps3_update_store(|s| s.current.clone());
    let bars: Vec<ScanBar> = [
        emulator_setup_bar(&emulator_setup),
        ps3_update_bar(ps3_update.as_ref()),
        art_scan_bar(&art_scan),
        host_sync_bar(&host_sync),
        size_scan_bar(&size_scan),
        ratings_scan_bar(&ratings_scan),
        hltb_scan_bar(&hltb_scan),
        screenshots_scan_bar(&screenshots_scan),
        players_scan_bar(&players_scan),
    ]
    .into_iter()
    .flatten()
    .collect();
    let count = bars.len();
    use_effect_with(count, |count| {
        let root = NodeRef::html();
        if *count > 0 {
            root.set_style(
                "--scan-bar-h",
                &format!("calc({count} * var(--scan-bar-size))"),
            );
        } else {
            root.remove_style("--scan-bar-h");
        }
        cleanup(move || root.remove_style("--scan-bar-h"))
    });
    if count == 0 {
        return rsx! {};
    }
    rsx! {
        div { class: "scan-bars",
            for bar in bars {
                ScanBarRow { key: "{bar.key}", bar: bar.clone() }
            }
        }
    }
}

/// One bar: the body of the original's `bars.map(..)`.
#[component]
fn ScanBarRow(bar: ScanBar) -> Element {
    let (done, total) = (bar.done as f64, bar.total as f64);
    let percent = ((done / total) * 100.0).max(0.0).min(100.0);
    let now = done.min(total);
    rsx! {
        div {
            class: if bar.paused { "size-scan size-scan--paused" } else { "size-scan" },
            role: "progressbar",
            aria_label: "{bar.name}",
            "aria-valuemin": "0",
            "aria-valuemax": "{total}",
            "aria-valuenow": "{now}",
            "aria-valuetext": "{bar.label}",
            style: "--p: {percent};",
            span { class: "size-scan__fill", aria_hidden: "true" }
            span { class: "size-scan__label", "{bar.label}" }
        }
    }
}
