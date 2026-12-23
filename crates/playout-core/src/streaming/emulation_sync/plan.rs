//! The two-way merge of one client's Emulation folder with its host's: a three-way comparison of each file on this PC
//! (`local`), on the host (`remote`) and as both had it after the last sync with that host (`base`, by hash). A side
//! "changed" a file when its hash differs from the base (absent counts: created or deleted).
//!
//! - Changed on one side only: the change goes to the other (a copy, or a deletion).
//! - Changed on both to the same content: nothing to move.
//! - Changed on both differently: the newer copy wins (modified times, the host's put on this PC's clock) and the
//!   other side's copy is backed up before it is replaced. A deletion never beats a change: the changed copy is kept.
//! - No base (first sync, or a folder that moved): every file counts as changed, so the folders are merged and files
//!   both have with different contents go to the newer.
//! - Files written in the last moments (an emulator still saving) or unreadable right now wait for a later pass.

use std::collections::HashSet;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use super::rules::at_or_under;
use super::scan::SyncFile;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BaseEntry {
    pub path: String,
    pub hash: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SyncAction {
    Download {
        key: String,
        remote: SyncFile,
        backup_local: bool,
        local: Option<SyncFile>,
    },
    Upload {
        key: String,
        local: SyncFile,
        expect: Option<String>,
        backup_remote: bool,
    },
    DeleteLocal {
        key: String,
        local: SyncFile,
    },
    DeleteRemote {
        key: String,
        remote: SyncFile,
    },
    /// Both sides already agree: only the base is brought up to date (`entry` None: gone on both).
    Record {
        key: String,
        entry: Option<BaseEntry>,
    },
}

impl SyncAction {
    /// The file's sync key.
    pub fn key(&self) -> &str {
        match self {
            SyncAction::Download { key, .. }
            | SyncAction::Upload { key, .. }
            | SyncAction::DeleteLocal { key, .. }
            | SyncAction::DeleteRemote { key, .. }
            | SyncAction::Record { key, .. } => key,
        }
    }
}

pub struct PlanInput<'a> {
    pub local: &'a IndexMap<String, SyncFile>,
    pub remote: &'a IndexMap<String, SyncFile>,
    pub base: &'a IndexMap<String, BaseEntry>,
    /// Keys to leave alone this pass on either side (unreadable, or written moments ago).
    pub hold: &'a HashSet<String>,
    /// Folders (keys) to leave alone with everything under them: links on either PC, and folders the host leaves out
    /// that this PC does not (its ROM folder): what is not listed there was not deleted.
    pub hold_under: &'a [String],
    /// host clock − this PC's clock, in ms: a host time minus this is the same moment on this PC's clock.
    pub skew_ms: f64,
}

pub fn plan_sync(input: &PlanInput<'_>) -> Vec<SyncAction> {
    let held = |key: &str| {
        input.hold.contains(key)
            || input
                .hold_under
                .iter()
                .any(|folder| at_or_under(key, folder))
    };
    let unique: HashSet<&String> = input
        .local
        .keys()
        .chain(input.remote.keys())
        .chain(input.base.keys())
        .collect();
    let mut keys: Vec<&String> = unique.into_iter().collect();
    // JavaScript's order: by UTF-16 code unit.
    keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));

    let mut actions = Vec::new();
    for key in keys {
        if held(key) {
            continue;
        }
        let l = input.local.get(key);
        let r = input.remote.get(key);
        let base_hash = input.base.get(key).map(|b| &b.hash);
        let local_changed = l.map(|f| &f.hash) != base_hash;
        let remote_changed = r.map(|f| &f.hash) != base_hash;
        if !local_changed && !remote_changed {
            continue;
        }
        let key = key.clone();
        actions.push(match (l, r) {
            (None, None) => SyncAction::Record { key, entry: None },
            (Some(l), Some(r)) if l.hash == r.hash => SyncAction::Record {
                key,
                entry: Some(BaseEntry {
                    path: l.path.clone(),
                    hash: l.hash.clone(),
                }),
            },
            // Changed here only.
            (Some(l), r) if !remote_changed => SyncAction::Upload {
                key,
                local: l.clone(),
                expect: r.map(|r| r.hash.clone()),
                backup_remote: false,
            },
            (None, Some(r)) if !remote_changed => SyncAction::DeleteRemote {
                key,
                remote: r.clone(),
            },
            // Changed on the host only.
            (l, Some(r)) if !local_changed => SyncAction::Download {
                key,
                remote: r.clone(),
                backup_local: false,
                local: l.cloned(),
            },
            (Some(l), None) if !local_changed => SyncAction::DeleteLocal {
                key,
                local: l.clone(),
            },
            // Both changed, differently.
            (Some(l), None) => SyncAction::Upload {
                key,
                local: l.clone(),
                expect: None,
                backup_remote: false,
            },
            (None, Some(r)) => SyncAction::Download {
                key,
                remote: r.clone(),
                backup_local: false,
                local: None,
            },
            // A tie goes to the host: every client then settles on the same copy.
            (Some(l), Some(r)) if l.mtime_ms > r.mtime_ms - input.skew_ms => SyncAction::Upload {
                key,
                local: l.clone(),
                expect: Some(r.hash.clone()),
                backup_remote: true,
            },
            (Some(l), Some(r)) => SyncAction::Download {
                key,
                remote: r.clone(),
                backup_local: true,
                local: Some(l.clone()),
            },
        });
    }
    actions
}

pub struct HeldKeysOptions<'a> {
    pub local: &'a IndexMap<String, SyncFile>,
    pub remote: &'a IndexMap<String, SyncFile>,
    pub local_now: f64,
    pub remote_now: f64,
    pub settle_ms: f64,
    pub unsettled: Vec<String>,
}

/// Keys to hold this pass: files either side wrote within `settle_ms` of its own clock (still being saved), and the
/// ones either side could not read.
pub fn held_keys(options: HeldKeysOptions<'_>) -> HashSet<String> {
    let mut hold: HashSet<String> = options.unsettled.into_iter().collect();
    // A time far in the future (another PC's clock, an archive's dates) is not 'being written': only near now holds.
    for (files, now) in [
        (options.local, options.local_now),
        (options.remote, options.remote_now),
    ] {
        for (key, file) in files {
            if (now - file.mtime_ms).abs() < options.settle_ms {
                hold.insert(key.clone());
            }
        }
    }
    hold
}
