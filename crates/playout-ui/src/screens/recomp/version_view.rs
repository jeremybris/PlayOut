//! Words and rules for managing the version of an installed recompilation (version_manager.rs: the Version row and its
//! release list, shared by the Recompilation page and Settings › Recompilations), kept pure so they are tested without
//! rendering.

use std::fmt;
use std::str::FromStr;

use playout_shared::recomp::{InstalledRecomp, RecompRelease, RecompRow, RecompRowRelease};
use playout_shared::translate_vars;

use crate::i18n::{t, tv};
use crate::lib::format::intl::js_trim;
use crate::lib::format::{format_date, DateStyle};

/// Tags compared as the hosts write them loosely ("v1.2" and "1.2", any case).
pub fn same_recomp_tag(a: &str, b: &str) -> bool {
    let norm = |tag: &str| -> String {
        let tag = js_trim(tag).to_lowercase();
        // `/^v(?=\d)/`: the v goes only when a digit follows it.
        match tag.strip_prefix('v') {
            Some(rest) if rest.starts_with(|c: char| c.is_ascii_digit()) => rest.to_string(),
            _ => tag,
        }
    };
    norm(a) == norm(b)
}

/// Imported from another launcher at a version PlayOut could not find among the releases (the core's version_unknown):
/// its tag, if any, is the other launcher's word for it, and its date the day of the import.
pub fn installed_version_unknown(installed: &InstalledRecomp) -> bool {
    installed
        .imported
        .as_ref()
        .is_some_and(|imported| !imported.version_known)
}

/// The version in use in words: its tag, or (an import PlayOut could not check) what is known of it.
pub fn installed_tag_text(installed: &InstalledRecomp) -> String {
    if !installed_version_unknown(installed) {
        return installed.tag.clone();
    }
    if installed.tag.is_empty() {
        t("recomp.version.unknown")
    } else {
        tv(
            "recomp.version.notChecked",
            translate_vars! { "tag" => &installed.tag },
        )
    }
}

/// Which chip the Version row shows (an id: [`version_chip_text`] words it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VersionChip {
    Latest,
    OlderVersion,
    PreRelease,
    VersionUnknown,
}

impl VersionChip {
    pub const fn as_str(self) -> &'static str {
        match self {
            VersionChip::Latest => "Latest",
            VersionChip::OlderVersion => "Older version",
            VersionChip::PreRelease => "Pre-release",
            VersionChip::VersionUnknown => "Version unknown",
        }
    }
}

impl fmt::Display for VersionChip {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for VersionChip {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "Latest" => Ok(VersionChip::Latest),
            "Older version" => Ok(VersionChip::OlderVersion),
            "Pre-release" => Ok(VersionChip::PreRelease),
            "Version unknown" => Ok(VersionChip::VersionUnknown),
            other => Err(anyhow::anyhow!("unknown version chip: {other}")),
        }
    }
}

/// The Version row's chip in the current language.
pub fn version_chip_text(chip: VersionChip) -> String {
    match chip {
        VersionChip::Latest => t("recomp.version.latest"),
        VersionChip::OlderVersion => t("recomp.version.older"),
        VersionChip::PreRelease => t("recomp.version.prerelease"),
        VersionChip::VersionUnknown => t("recomp.version.unknownChip"),
    }
}

/// What [`version_chip`] reads of a recompilation (`Pick<RecompRow, 'update' | 'release'>` with its installed record).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VersionChipRow<'a> {
    pub installed: &'a InstalledRecomp,
    /// The update waiting for it.
    pub update: Option<&'a str>,
    /// What the last release check knew of the version in use; None before one.
    pub release: Option<&'a RecompRowRelease>,
}

impl<'a> From<&'a RecompRow> for VersionChipRow<'a> {
    fn from(row: &'a RecompRow) -> Self {
        VersionChipRow {
            installed: &row.installed,
            update: row.update.as_deref(),
            release: row.release.as_ref(),
        }
    }
}

/// The Version row's chip: an older version (kept by choice, or with an update waiting), a pre-release, the latest
/// (the last release check saw no newer one); None before a release check.
pub fn version_chip(row: VersionChipRow<'_>) -> Option<VersionChip> {
    let pinned = given(row.installed.pinned_tag.as_deref()).is_some();
    if !pinned && installed_version_unknown(row.installed) {
        return Some(VersionChip::VersionUnknown);
    }
    if pinned || given(row.update).is_some() {
        return Some(VersionChip::OlderVersion);
    }
    let release = row.release?;
    if release.prerelease {
        return Some(VersionChip::PreRelease);
    }
    given(release.latest.as_deref())
        .filter(|latest| same_recomp_tag(latest, &row.installed.tag))
        .map(|_| VersionChip::Latest)
}

/// The Version row's value: the tag in use and when it was published (else installed). An import PlayOut could not
/// check: what is known of its version, without a date (the import's own day says nothing of the release).
pub fn version_text(installed: &InstalledRecomp) -> String {
    if installed_version_unknown(installed) {
        return installed_tag_text(installed);
    }
    let at = installed
        .published_at
        .as_deref()
        .unwrap_or(&installed.updated_at);
    let date = format_date(Some(at), Some(DateStyle::Medium), None);
    if date.is_empty() {
        installed.tag.clone()
    } else {
        format!("{} · {date}", installed.tag)
    }
}

/// The Version row's description: what Change version does, or that the version is kept.
pub fn version_desc(installed: &InstalledRecomp) -> String {
    match given(installed.pinned_tag.as_deref()) {
        Some(pinned) => tv(
            "recomp.version.pinnedDesc",
            translate_vars! { "tag" => pinned },
        ),
        None => t("recomp.version.desc"),
    }
}

/// The newest release with a Windows download, as the core marks it (RecompRelease.newest: by version, test builds
/// left out, the same rule as its update check), never guessed from the list's order.
pub fn newest_installable(releases: &[RecompRelease]) -> Option<&RecompRelease> {
    releases.iter().find(|r| r.newest == Some(true))
}

/// What a release list says of the version in use (as the core's release check reports it for Settings): whether it is
/// a pre-release, and the newest release with a Windows download.
pub fn release_info(releases: &[RecompRelease], tag: &str) -> RecompRowRelease {
    RecompRowRelease {
        prerelease: releases
            .iter()
            .find(|r| same_recomp_tag(&r.tag, tag))
            .is_some_and(|r| r.prerelease),
        latest: newest_installable(releases).map(|r| r.tag.clone()),
    }
}

/// Whether choosing `release` keeps the recompilation there (the core's pin_for, as RecompRelease.pins carries it).
pub fn would_pin(release: &RecompRelease) -> bool {
    release.pins == Some(true)
}

#[derive(Debug, Clone, PartialEq)]
pub struct VersionItem {
    pub release: RecompRelease,
    pub in_use: bool,
    /// Why it cannot be chosen (no Windows download), else None.
    pub unavailable: Option<String>,
}

/// The release list: the project's releases newest first (the host's order), the one in use marked (none when the
/// recompilation is not installed).
pub fn version_items(
    releases: &[RecompRelease],
    installed: Option<&InstalledRecomp>,
) -> Vec<VersionItem> {
    releases
        .iter()
        .map(|release| VersionItem {
            in_use: installed.is_some_and(|i| same_recomp_tag(&release.tag, &i.tag)),
            unavailable: release
                .asset
                .is_none()
                .then(|| t("recomp.version.noWindowsDownload")),
            release: release.clone(),
        })
        .collect()
}

/// Where focus goes when "Show all" (which then goes away) is pressed, best first (focus names for the screen's
/// focus_key): the first newly shown release's action (only when it has one: not in use, a Windows download), its
/// notes (only when it has some), else Change version.
pub fn show_all_focus(items: &[VersionItem], shown: usize) -> Vec<String> {
    let mut names = Vec::new();
    if let Some(next) = items.get(shown) {
        let tag = &next.release.tag;
        if !next.in_use && next.unavailable.is_none() {
            names.push(format!("version:{tag}:use"));
        }
        if !js_trim(&next.release.notes).is_empty() {
            names.push(format!("version:{tag}:notes"));
        }
    }
    names.push("versions".to_string());
    names
}

/// The release list's button: installed, another version of it; not installed yet, that release.
pub fn version_action_label(installed: bool) -> String {
    if installed {
        t("recomp.version.useThis")
    } else {
        t("recomp.releaseLabel.install")
    }
}

/// What [`switch_confirm`] asks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitchConfirm {
    pub title: String,
    pub message: String,
}

/// The confirmation before switching versions.
pub fn switch_confirm(name: &str, release: &RecompRelease) -> SwitchConfirm {
    SwitchConfirm {
        title: tv(
            "recomp.version.switchTitle",
            translate_vars! { "name" => name, "tag" => &release.tag },
        ),
        message: if would_pin(release) {
            tv(
                "recomp.version.switchPinned",
                translate_vars! { "tag" => &release.tag },
            )
        } else {
            t("recomp.version.switchKept")
        },
    }
}

/// The text when there is some: an empty one counts as missing, as it was falsy in the original.
fn given(text: Option<&str>) -> Option<&str> {
    text.filter(|text| !text.is_empty())
}
