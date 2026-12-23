//! Words for Settings › Recompilations (recompilations.rs), kept pure so they are tested without rendering. Each line is
//! a whole sentence in settingsRecomp.text.* (plurals by count), looked up when asked, so it follows the language.

use chrono::{DateTime, Utc};
use icu_decimal::input::Decimal;
use icu_decimal::DecimalFormatter;
use icu_list::options::{ListFormatterOptions, ListLength};
use icu_list::ListFormatter;
use icu_locale_core::Locale;
use playout_shared::recomp::{
    InstalledRecompVerified, RecompCatalogStatus, RecompCloudState, RecompProgress,
    RecompProgressPhase, RecompRow, RecompSaveSource,
};
use playout_shared::translate_vars;

use crate::components::select_field::SelectOption;
use crate::i18n::{current_language, t, tv};
use crate::lib::format::{days_since, format_bytes, format_date, DateStyle};

/// The text when there is some: an empty one counts as missing, as it was falsy in the original.
fn given(text: Option<&str>) -> Option<&str> {
    text.filter(|text| !text.is_empty())
}

/// `formatBytes(bytes)` of a size the shared types hold.
fn size_text(bytes: u64) -> String {
    format_bytes(i64::try_from(bytes).unwrap_or(i64::MAX))
}

/// The section's lead: how big the catalog is and how many library games have a recompilation.
pub fn catalog_lead(catalog: &RecompCatalogStatus) -> String {
    if catalog.entries == 0 {
        return if catalog.offline.is_empty() {
            t("settingsRecomp.text.catalogNotLoaded")
        } else {
            t("settingsRecomp.text.catalogOffline")
        };
    }
    let games = catalog.matched_games;
    // Two counts in one sentence: the recompilations pick the sentence's plural, the games a phrase of their own.
    let games = if games > 0 {
        tv(
            "settingsRecomp.text.games",
            translate_vars! { "count" => games },
        )
    } else {
        t("settingsRecomp.text.noGames")
    };
    tv(
        "settingsRecomp.text.catalogLead",
        translate_vars! { "count" => catalog.entries, "games" => games },
    )
}

/// `SOURCE_NAMES`: the catalogs' display names.
const SOURCE_NAMES: &[(&str, &str)] = &[
    ("decomp-buddy", "decomp-buddy"),
    ("recomplauncher", "RecompLauncher"),
];

/// A catalog's display name ('recomplauncher' -> 'RecompLauncher').
pub fn catalog_source_name(source: &str) -> String {
    SOURCE_NAMES
        .iter()
        .find(|(id, _)| *id == source)
        .map_or(source, |(_, name)| name)
        .to_string()
}

/// "A and B" in the language shown (`Intl.ListFormat`: CLDR knows each language's word for "and").
fn list_text(items: &[String]) -> String {
    let formatter = current_language()
        .parse::<Locale>()
        .ok()
        .and_then(|locale| {
            let options = ListFormatterOptions::default().with_length(ListLength::Wide);
            ListFormatter::try_new_and((&locale).into(), options).ok()
        });
    match formatter {
        Some(formatter) => formatter.format(items.iter()).to_string(),
        None => items.join(", "),
    }
}

/// `value.toLocaleString(currentLanguage())`: a whole number grouped as the language shown writes it.
fn number_text(value: u32) -> String {
    current_language()
        .parse::<Locale>()
        .ok()
        .and_then(|locale| DecimalFormatter::try_new((&locale).into(), Default::default()).ok())
        .map_or_else(
            || value.to_string(),
            |formatter| formatter.format(&Decimal::from(value)).to_string(),
        )
}

/// The browser row's description: how many there are, how many are new.
pub fn browse_text(entries: u32, fresh: u32) -> String {
    let base = if entries > 0 {
        tv(
            "settingsRecomp.text.browse",
            translate_vars! { "count" => number_text(entries) },
        )
    } else {
        t("settingsRecomp.text.browseEmpty")
    };
    if fresh > 0 {
        tv(
            "settingsRecomp.text.browseFresh",
            translate_vars! { "text" => base, "count" => fresh },
        )
    } else {
        base
    }
}

/// "Updated today", "Updated 3 days ago", "Updated on 11/2/2026": whole sentences, no lower-cased fragments.
fn updated_text(iso: &str, now: Option<DateTime<Utc>>) -> String {
    match days_since(Some(iso), now) {
        None => t("settingsRecomp.text.neverUpdated"),
        Some(days) if days <= 0 => t("settingsRecomp.text.updatedToday"),
        Some(1) => t("settingsRecomp.text.updatedYesterday"),
        Some(days) if days < 7 => tv(
            "settingsRecomp.text.updatedDaysAgo",
            translate_vars! { "count" => days },
        ),
        Some(_) => tv(
            "settingsRecomp.text.updatedOn",
            translate_vars! { "date" => format_date(Some(iso), Some(DateStyle::Short), None) },
        ),
    }
}

/// When the catalogs were fetched ("Updated today"), and which could not be reached. `now`: the clock's when left out.
pub fn catalog_fetched(catalog: &RecompCatalogStatus, now: Option<DateTime<Utc>>) -> String {
    let fetched_at = &catalog.fetched_at;
    let newest = [&fetched_at.decomp_buddy, &fetched_at.recomplauncher]
        .into_iter()
        .filter_map(|time| given(time.as_deref()))
        .max();
    let mut parts = vec![match newest {
        Some(newest) => updated_text(newest, now),
        None => t("settingsRecomp.text.neverUpdated"),
    }];
    if !catalog.offline.is_empty() {
        let sources: Vec<String> = catalog
            .offline
            .iter()
            .map(|source| catalog_source_name(source))
            .collect();
        parts.push(tv(
            "settingsRecomp.text.sourcesOffline",
            translate_vars! { "sources" => list_text(&sources) },
        ));
    }
    parts.join(" · ")
}

/// The phase of an install / update in words, with the percentage while downloading.
pub fn progress_text(p: &RecompProgress) -> String {
    match p.phase {
        RecompProgressPhase::Queued => t("settingsRecomp.progress.queued"),
        RecompProgressPhase::Checking => t("settingsRecomp.progress.checking"),
        RecompProgressPhase::Downloading => {
            let percent = p.progress.map(|progress| (progress * 100.0).floor());
            let size = p.total.filter(|total| *total > 0).map(size_text);
            match (percent, size) {
                (Some(percent), Some(size)) => tv(
                    "settingsRecomp.progress.downloadingPercentOf",
                    translate_vars! { "percent" => percent, "size" => size },
                ),
                (Some(percent), None) => tv(
                    "settingsRecomp.progress.downloadingPercent",
                    translate_vars! { "percent" => percent },
                ),
                (None, Some(size)) => tv(
                    "settingsRecomp.progress.downloadingOf",
                    translate_vars! { "size" => size },
                ),
                (None, None) => t("settingsRecomp.progress.downloading"),
            }
        }
        RecompProgressPhase::Verifying => t("settingsRecomp.progress.verifying"),
        RecompProgressPhase::Extracting => t("settingsRecomp.progress.extracting"),
        RecompProgressPhase::Installing => t("settingsRecomp.progress.installing"),
        RecompProgressPhase::Done => p
            .message
            .clone()
            .unwrap_or_else(|| t("settingsRecomp.progress.done")),
        RecompProgressPhase::Failed => match given(p.message.as_deref()) {
            Some(message) => tv(
                "settingsRecomp.progress.failedWhy",
                translate_vars! { "error" => message },
            ),
            None => t("settingsRecomp.progress.failed"),
        },
    }
}

/// The row's second line: game name, version and size on disk.
pub fn row_detail(row: &RecompRow, game_name: Option<&str>) -> String {
    let installed = &row.installed;
    let mut parts: Vec<String> = Vec::new();
    if let Some(name) = given(game_name) {
        parts.push(name.to_string());
    }
    let version_known = installed
        .imported
        .as_ref()
        .is_none_or(|imported| imported.version_known);
    // Imported from another launcher at a version PlayOut could not find among the releases.
    parts.push(if version_known {
        installed.tag.clone()
    } else if installed.tag.is_empty() {
        t("settingsRecomp.text.versionUnknown")
    } else {
        tv(
            "settingsRecomp.text.importedTag",
            translate_vars! { "tag" => &installed.tag },
        )
    });
    if let Some(bytes) = installed.disk_bytes {
        parts.push(tv(
            "settingsRecomp.text.onDisk",
            translate_vars! { "size" => size_text(bytes) },
        ));
    }
    if installed.verified == InstalledRecompVerified::Unverified {
        parts.push(t("settingsRecomp.text.notVerified"));
    }
    parts.join(" · ")
}

/// Where the save folders in use came from.
pub fn save_source_text(source: Option<RecompSaveSource>, count: usize) -> String {
    if count == 0 {
        return t("settingsRecomp.text.saveSource.none");
    }
    match source {
        Some(RecompSaveSource::User) => t("settingsRecomp.text.saveSource.user"),
        Some(RecompSaveSource::Developer) => t("settingsRecomp.text.saveSource.developer"),
        Some(RecompSaveSource::Catalog) => t("settingsRecomp.text.saveSource.catalog"),
        Some(RecompSaveSource::Detected) => t("settingsRecomp.text.saveSource.detected"),
        Some(RecompSaveSource::Install) => t("settingsRecomp.text.saveSource.install"),
        None => String::new(),
    }
}

/// Whether a save folder can be removed. Not the only folder when it comes from the catalog or the recompilation's own
/// settings file: with none of the user's own left, PlayOut falls back to that same folder, so Remove would do nothing.
pub fn can_remove_save(source: Option<RecompSaveSource>, count: usize) -> bool {
    count > 1
        || !matches!(
            source,
            Some(RecompSaveSource::Catalog | RecompSaveSource::Developer)
        )
}

/// Why the one folder above has no Remove (None when it has), and how to stop syncing it.
pub fn kept_save_text(source: Option<RecompSaveSource>, count: usize) -> Option<String> {
    if count == 0 || can_remove_save(source, count) {
        return None;
    }
    Some(if source == Some(RecompSaveSource::Catalog) {
        t("settingsRecomp.text.keptByCatalog")
    } else {
        t("settingsRecomp.text.keptByDeveloper")
    })
}

/// "Copied yesterday." and the like: whole sentences per day, as in updated_text.
fn copied_text(iso: &str, now: Option<DateTime<Utc>>) -> String {
    match days_since(Some(iso), now) {
        None => t("settingsRecomp.text.cloud.idle"),
        Some(days) if days <= 0 => t("settingsRecomp.text.cloud.copiedToday"),
        Some(1) => t("settingsRecomp.text.cloud.copiedYesterday"),
        Some(days) if days < 7 => tv(
            "settingsRecomp.text.cloud.copiedDaysAgo",
            translate_vars! { "count" => days },
        ),
        Some(_) => tv(
            "settingsRecomp.text.cloud.copiedOn",
            translate_vars! { "date" => format_date(Some(iso), Some(DateStyle::Short), None) },
        ),
    }
}

/// The state of the copy of one recompilation's saves in the Emulation folder, in a sentence. `now`: the clock's when
/// left out.
pub fn cloud_status_text(cloud: &RecompCloudState, now: Option<DateTime<Utc>>) -> String {
    if !cloud.enabled {
        return t("settingsRecomp.text.cloud.off");
    }
    if let Some(conflict) = &cloud.conflict {
        let medium = |at: &str| format_date(Some(at), Some(DateStyle::Medium), None);
        let device = given(Some(&conflict.cloud_device))
            .map_or_else(|| t("settingsRecomp.text.cloud.anotherPc"), str::to_string);
        return tv(
            "settingsRecomp.text.cloud.conflict",
            translate_vars! {
                "localAt" => medium(&conflict.local_at),
                "device" => device,
                "cloudAt" => medium(&conflict.cloud_at),
            },
        );
    }
    if let Some(error) = given(cloud.error.as_deref()) {
        return if cloud.pending {
            tv(
                "settingsRecomp.text.cloud.waitingWhy",
                translate_vars! { "error" => error },
            )
        } else {
            error.to_string()
        };
    }
    if cloud.pending {
        return t("settingsRecomp.text.cloud.waiting");
    }
    match given(cloud.synced_at.as_deref()) {
        Some(synced_at) => copied_text(synced_at, now),
        None => t("settingsRecomp.text.cloud.idle"),
    }
}

/// The "Update all" button's label.
pub fn update_all_label(updates: usize) -> String {
    if updates > 0 {
        tv(
            "settingsRecomp.text.updateAllCount",
            translate_vars! { "count" => updates },
        )
    } else {
        t("settingsRecomp.text.updateAll")
    }
}

/// The options of the "Version in use" field: this one and its alternatives, with what is not installed marked.
pub fn version_options(row: &RecompRow) -> Vec<SelectOption> {
    let own = SelectOption::new(row.entry.id.clone(), &row.entry.name);
    let others = row.alternatives.iter().map(|a| {
        let label = if a.installed {
            a.name.clone()
        } else {
            tv(
                "settingsRecomp.text.installsIt",
                translate_vars! { "name" => &a.name },
            )
        };
        SelectOption::new(a.id.clone(), label)
    });
    std::iter::once(own).chain(others).collect()
}
