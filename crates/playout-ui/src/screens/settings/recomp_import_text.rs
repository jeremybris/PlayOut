//! Words and choices for Settings › Recompilations › Import (recomp_import_dialog.rs), kept pure so they are tested
//! without rendering. The port of recompImportText.ts.

use indexmap::IndexMap;
use playout_shared::recomp::{
    RecompImportChoice, RecompImportItem, RecompImportMatch, RecompImportPhase,
    RecompImportProgress,
};
use playout_shared::translate_vars;
use unicode_normalization::UnicodeNormalization;

use crate::i18n::{t, tv};
use crate::lib::format::format_bytes;

/// The choice that leaves a folder where it is.
pub const SKIP: &str = "__skip__";
/// The dropdown's "Choose another…": opens the search of the whole catalog.
pub const CHOOSE_OTHER: &str = "__other__";
/// The most search results shown at once.
pub const SEARCH_LIMIT: usize = 30;

/// `RecompImportScan['catalog'][number]`.
type CatalogItem = RecompImportChoice;

/// What [`search_import_catalog`] found.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ImportSearch {
    pub results: Vec<RecompImportChoice>,
    /// There were more than are listed.
    pub more: bool,
}

/// Any case, accents ignored.
fn fold(text: &str) -> String {
    text.nfkd()
        .filter(|c| !matches!(c, '\u{0300}'..='\u{036f}'))
        .collect::<String>()
        .to_lowercase()
}

/// The catalog's recompilations whose name, game or console holds every word typed (any case, accents ignored), the
/// row's own choices (`exclude`) left out; at most SEARCH_LIMIT, with whether there were more.
pub fn search_import_catalog(
    catalog: &[CatalogItem],
    query: &str,
    exclude: &[String],
) -> ImportSearch {
    let query = fold(query);
    let words: Vec<&str> = query.split_whitespace().collect();
    if words.is_empty() {
        return ImportSearch::default();
    }
    let mut hits = catalog.iter().filter(|c| {
        if exclude.contains(&c.id) {
            return false;
        }
        let text = fold(&format!("{} {} {}", c.name, c.game, c.console));
        words.iter().all(|word| text.contains(word))
    });
    let results: Vec<CatalogItem> = hits.by_ref().take(SEARCH_LIMIT).cloned().collect();
    ImportSearch {
        results,
        more: hits.next().is_some(),
    }
}

/// Why the item cannot be imported at all, when there is a reason.
fn blocked(item: &RecompImportItem) -> Option<&str> {
    item.blocked.as_deref().filter(|why| !why.is_empty())
}

/// A row's choice when the list opens: the recompilation PlayOut is sure of (its project's repository or RecompLauncher's
/// id for it, one recompilation, not installed, nothing in its way); anything else starts at Skip for the user to pick.
pub fn import_start_choice(item: &RecompImportItem) -> String {
    let sure = !matches!(
        item.match_,
        RecompImportMatch::Title | RecompImportMatch::None
    );
    item.recomp_id
        .as_ref()
        .filter(|id| {
            blocked(item).is_none()
                && sure
                && item
                    .choices
                    .iter()
                    .find(|c| c.id == **id)
                    .is_some_and(|choice| !choice.installed && !choice.target_taken)
        })
        .cloned()
        .unwrap_or_else(|| SKIP.to_string())
}

/// What [`import_row_state`] answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportRowState {
    pub ok: bool,
    pub message: Option<String>,
}

fn installed_already(choice: &CatalogItem) -> String {
    tv(
        "settingsRecomp.import.installedAlready",
        translate_vars! { "name" => &choice.name },
    )
}

fn target_taken(choice: &CatalogItem) -> String {
    tv(
        "settingsRecomp.import.targetTaken",
        translate_vars! { "path" => &choice.target },
    )
}

/// Whether a row will be imported with this choice (`pick`; `picks` are all rows' by folder), and the line that says why
/// (not) or where it goes.
pub fn import_row_state(
    item: &RecompImportItem,
    pick: &str,
    picks: &IndexMap<String, String>,
    catalog: &[CatalogItem],
) -> ImportRowState {
    let refused = |message: String| ImportRowState {
        ok: false,
        message: Some(message),
    };
    if let Some(why) = blocked(item) {
        return refused(why.to_string());
    }
    if pick == SKIP {
        let only = item.choices.first();
        return refused(match (item.match_, only) {
            (RecompImportMatch::None, _) => t("settingsRecomp.import.matchNone"),
            (RecompImportMatch::Title, _) => tv(
                "settingsRecomp.import.matchTitle",
                translate_vars! { "name" => only.map_or("", |c| c.name.as_str()) },
            ),
            _ if item.choices.len() > 1 => t("settingsRecomp.import.matchMany"),
            (_, Some(only)) if only.installed => installed_already(only),
            (_, Some(only)) if only.target_taken => target_taken(only),
            _ => t("settingsRecomp.import.skipped"),
        });
    }
    if pick == CHOOSE_OTHER {
        return ImportRowState {
            ok: false,
            message: None,
        };
    }
    // One of the row's own choices, else any recompilation of the catalog (picked by search): the same checks.
    let choice = item.choices.iter().chain(catalog).find(|c| c.id == pick);
    if let Some(choice) = choice {
        if choice.installed {
            return refused(installed_already(choice));
        }
        if choice.target_taken {
            return refused(target_taken(choice));
        }
    }
    let twice = picks
        .iter()
        .any(|(folder, id)| *folder != item.folder && id == pick);
    if twice {
        return refused(t("settingsRecomp.import.chosenTwice"));
    }
    ImportRowState {
        ok: true,
        message: Some(match choice {
            Some(choice) => tv(
                "settingsRecomp.import.moveTo",
                translate_vars! { "path" => &choice.target },
            ),
            None => t("settingsRecomp.import.moveToRoot"),
        }),
    }
}

/// What the move of one folder is doing.
pub fn import_phase_text(p: &RecompImportProgress) -> String {
    match p.phase {
        RecompImportPhase::Checking => t("settingsRecomp.import.phase.checking"),
        RecompImportPhase::Copying => tv(
            "settingsRecomp.import.phase.copying",
            translate_vars! {
                "done" => format_bytes(p.bytes_done as i64),
                "total" => format_bytes(p.bytes_total.unwrap_or(0) as i64),
            },
        ),
        RecompImportPhase::Verifying => t("settingsRecomp.import.phase.verifying"),
        RecompImportPhase::Switching => t("settingsRecomp.import.phase.switching"),
        RecompImportPhase::Cleaning => t("settingsRecomp.import.phase.cleaning"),
        RecompImportPhase::Done => t("settingsRecomp.import.phase.done"),
        RecompImportPhase::Moving => t("settingsRecomp.import.phase.moving"),
    }
}
