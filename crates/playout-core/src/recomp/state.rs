// The recompilations manifest, <root>/.playout/recomps.json: what is installed (and the user's choices for each
// install), the preferred recompilation per game title and the cloud folder chosen by older versions (its save copies
// are adopted once into the Emulation folder). Writes are serialized through one queue and land atomically (temp file
// + rename); a missing or damaged file reads as empty (a damaged one is kept aside as recomps.json.bad).

use std::ffi::OsString;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf, MAIN_SEPARATOR};
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use futures::future::BoxFuture;
use futures::FutureExt;
use indexmap::{IndexMap, IndexSet};
use playout_shared::recomp::{
    GameFileSource, InstalledRecomp, InstalledRecompVerified, RecompCloudConflict,
    RecompCloudState, RecompExeChosen, RecompExeIdentified, RecompExeIdentifiedBy,
    RecompGameFileChoice, RecompImportLauncher, RecompImportedFrom, RecompSaveSource,
};
use playout_shared::translate_vars;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::favorites::favorites_file::without_lone_surrogates;
use crate::i18n::t_main;
use crate::services::held_files::{held_entry_valid, valid_hold_id, HeldEntry};
use crate::util::fs::{is_missing, rename_retry, RenameRetryOptions};
use crate::util::paths::resolve;

/// A string-literal union of this file: an enum that serializes as the original strings, with `as_str()` and `FromStr`.
macro_rules! state_enum {
    ($(#[$meta:meta])* $vis:vis enum $name:ident { $($(#[$vmeta:meta])* $variant:ident => $text:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        $vis enum $name {
            $($(#[$vmeta])* $variant),+
        }

        impl $name {
            /// Every value, in the original's order.
            pub const ALL: &'static [$name] = &[$($name::$variant),+];

            /// The original string.
            pub fn as_str(&self) -> &'static str {
                match self {
                    $($name::$variant => $text),+
                }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl FromStr for $name {
            type Err = anyhow::Error;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                match value {
                    $($text => Ok($name::$variant),)+
                    other => Err(anyhow!(concat!("unknown ", stringify!($name), ": {}"), other)),
                }
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(self.as_str())
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let text = String::deserialize(deserializer)?;
                text.parse().map_err(serde::de::Error::custom)
            }
        }
    };
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompManifest {
    /// Always 1.
    pub version: u32,
    pub installed: IndexMap<String, InstalledRecomp>,
    /// Title key ("n64:legend of zelda majoras mask") -> the recompilation the user chose.
    pub preferred: IndexMap<String, String>,
    /// Recompilations the user favourited in the recompilations browser (their ids). A recompilation's own library card
    /// (Add to library) shows it as a favourite, and favouriting that card changes this.
    pub favorites: Vec<String>,
    /// The cloud-synced folder older PlayOut versions copied saves into (None = none was chosen). Kept read-only: a
    /// recompilation's copy there is adopted once when its copy in the Emulation folder does not exist yet.
    pub cloud_dir: Option<String>,
    /// The save copies moved to the Emulation folder: every record was switched on once and its last-synced hash
    /// forgotten (it described the old cloud copy). False in manifests from older versions.
    pub saves_migrated: bool,
    /// The Emulation folder the stored last-synced hashes refer to. When the Emulation folder changes (Settings ›
    /// Library), every last-synced hash is forgotten: a copy already in the new folder that differs from the saves is
    /// a conflict for the user, never a silent copy back over them.
    pub saves_root: Option<String>,
    /// The "Delete the original disc image?" questions (image_offer.rs), by "<recompId>|<image path, normalized>":
    /// waiting for an answer, kept (never asked again) or deleted (moved to the Recycle Bin). Kept apart from
    /// `installed` so an uninstall and reinstall does not ask again.
    pub image_offers: IndexMap<String, RecompImageOfferRecord>,
    /// Game folders PlayOut itself unpacked for a setup program that takes the game unpacked (game_folder.rs), by their
    /// path normalized: only these are ever offered for deletion ("Delete the unpacked game folder"). `state` is the
    /// folder's own answer: 'unpacked' (not answered yet), 'kept' (Keep it, or only the disc image was deleted in a
    /// question that offered it) or 'deleted' (moved to the Recycle Bin). A new unpack into it starts again at
    /// 'unpacked'.
    pub unpacked_folders: IndexMap<String, RecompUnpackedFolderRecord>,
    /// Disc images (and unpacked game folders) a Delete answer moved aside while the recompilation is started to check
    /// it runs without them (services/held_files.rs), by hold id. Written before anything moves, so a file is never
    /// lost: an item left here at start (PlayOut closed during the test) is asked about again.
    pub held_images: IndexMap<String, RecompHeldRecord>,
}

state_enum! {
    /// `RecompHeldRecord.state`: 'holding': being moved aside; 'testing': moved, the test runs; else the verdict
    /// (RecompHeldImage.state), kept until the player answers.
    pub enum RecompHeldRecordState {
        Holding => "holding",
        Testing => "testing",
        Crashed => "crashed",
        NotTested => "not-tested",
        Passed => "passed",
    }
}

/// One item moved aside for a test run (RecompManifest.held_images).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompHeldRecord {
    pub hold_id: String,
    pub recomp_id: String,
    pub game_id: String,
    /// The question it answered (its key in image_offers): Restore remembers that image as kept.
    pub offer_key: String,
    /// The disc image (the card's own file) moved aside; None when only the folder was.
    pub image: Option<String>,
    /// The unpacked game folder moved aside; None when only the image was.
    pub folder: Option<String>,
    /// Every file or folder moved aside (or about to be), in the order they moved.
    pub entries: Vec<HeldEntry>,
    /// When it was moved aside (ISO).
    pub at: String,
    /// 'holding': being moved aside; 'testing': moved, the test runs; else the verdict (RecompHeldImage.state), kept
    /// until the player answers.
    pub state: RecompHeldRecordState,
    pub reason: Option<String>,
    pub decided_at: Option<String>,
}

state_enum! {
    /// `RecompImageOfferRecord.state`.
    pub enum RecompImageOfferRecordState {
        Pending => "pending",
        Kept => "kept",
        Deleted => "deleted",
    }
}

/// One delete question as the manifest keeps it: about a disc image (`image`), the unpacked game folder (`folder`), or
/// both. `state` is the question's and the image's own answer (a folder-only question's: the folder's).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompImageOfferRecord {
    pub state: RecompImageOfferRecordState,
    pub recomp_id: String,
    pub game_id: String,
    /// The image's path when it was asked; None in a question about the unpacked game folder only.
    pub image: Option<String>,
    /// The unpacked game folder the question also offers (RecompUnpackedFolderRecord.folder), if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    /// When it was asked (ISO).
    pub at: String,
}

state_enum! {
    /// `RecompUnpackedFolderRecord.state`.
    pub enum RecompUnpackedFolderRecordState {
        Unpacked => "unpacked",
        Kept => "kept",
        Deleted => "deleted",
    }
}

/// A game folder PlayOut unpacked for a setup program (RecompManifest.unpacked_folders).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompUnpackedFolderRecord {
    pub folder: String,
    pub recomp_id: String,
    /// The library game whose disc image was unpacked.
    pub game_id: String,
    /// When PlayOut unpacked it (ISO).
    pub at: String,
    pub state: RecompUnpackedFolderRecordState,
}

/// A change to the manifest in its boxed form (what `RecompState::update_boxed` takes): it mutates the copy it gets
/// and may await; an `Err` writes nothing. Build one with [`recomp_update_fn`], or call `update` / `update_async` on a
/// `dyn RecompState`, which box a closure for you.
pub type RecompUpdateFn<'f> =
    Box<dyn for<'a> FnOnce(&'a mut RecompManifest) -> BoxFuture<'a, Result<()>> + Send + 'f>;

/// Box a change that awaits: `recomp_update_fn(|m| Box::pin(async move { ...; Ok(()) }))`.
pub fn recomp_update_fn<'f, F>(f: F) -> RecompUpdateFn<'f>
where
    F: for<'a> FnOnce(&'a mut RecompManifest) -> BoxFuture<'a, Result<()>> + Send + 'f,
{
    Box::new(f)
}

/// What a synchronous change may return: nothing (TS `void`) or a `Result` (TS: a throw writes nothing).
pub trait RecompUpdateOutcome {
    fn into_update_result(self) -> Result<()>;
}

impl RecompUpdateOutcome for () {
    fn into_update_result(self) -> Result<()> {
        Ok(())
    }
}

impl RecompUpdateOutcome for Result<()> {
    fn into_update_result(self) -> Result<()> {
        self
    }
}

/// The manifest of one recompilations root. A trait because callers (and tests) put their own in front of the real one.
///
/// PORT-NOTE: the TS `update(fn)` takes a closure that may or may not be async. The object-safe trait method,
/// `update_boxed`, takes the boxed form (an implementer writes `read` and `update_boxed`); `dyn RecompState` has
/// inherent `update` (a plain closure returning `()` or `Result<()>`, as nearly every caller passes) and
/// `update_async` (a closure returning a boxed future) on top of it, so `state.update(|m| { ... }).await` reads as in
/// TS on an `Arc<dyn RecompState>` / `&dyn RecompState`. (The trait method cannot also be named `update`: on a
/// trait object the two would be ambiguous.)
#[async_trait]
pub trait RecompState: Send + Sync {
    /// The manifest (a copy; waits for writes in flight).
    async fn read(&self) -> Result<RecompManifest>;
    /// Change the manifest: `f` mutates the copy it gets; it is written when `f` resolves (an error writes nothing).
    async fn update_boxed<'f>(&self, f: RecompUpdateFn<'f>) -> Result<RecompManifest>;
}

impl<'s> dyn RecompState + 's {
    /// Change the manifest: `f` mutates the copy it gets; it is written when `f` returns (an `Err` writes nothing).
    pub async fn update<F, R>(&self, f: F) -> Result<RecompManifest>
    where
        F: FnOnce(&mut RecompManifest) -> R + Send,
        R: RecompUpdateOutcome,
    {
        let boxed = recomp_update_fn(move |m| {
            let outcome = f(m).into_update_result();
            futures::future::ready(outcome).boxed()
        });
        self.update_boxed(boxed).await
    }

    /// `update` with a change that awaits: `state.update_async(|m| Box::pin(async move { ...; Ok(()) })).await`.
    pub async fn update_async<F>(&self, f: F) -> Result<RecompManifest>
    where
        F: for<'a> FnOnce(&'a mut RecompManifest) -> BoxFuture<'a, Result<()>> + Send,
    {
        self.update_boxed(recomp_update_fn(f)).await
    }
}

pub fn empty_manifest() -> RecompManifest {
    RecompManifest {
        version: 1,
        installed: IndexMap::new(),
        preferred: IndexMap::new(),
        favorites: Vec::new(),
        cloud_dir: None,
        saves_migrated: false,
        saves_root: None,
        image_offers: IndexMap::new(),
        unpacked_folders: IndexMap::new(),
        held_images: IndexMap::new(),
    }
}

/// A new install's save-copy state: on (saves are copied to the Emulation folder unless the user turns it off).
pub fn default_cloud_state() -> RecompCloudState {
    RecompCloudState {
        enabled: true,
        synced_hash: None,
        local_hash: None,
        synced_at: None,
        pending: false,
        error: None,
        conflict: None,
        fresh_start: None,
    }
}

/// <root>/.playout: PlayOut's own files beside the installs.
pub fn recomp_playout_dir(root: impl AsRef<Path>) -> PathBuf {
    root.as_ref().join(".playout")
}

pub fn recomp_manifest_path(root: impl AsRef<Path>) -> PathBuf {
    recomp_playout_dir(root).join("recomps.json")
}

/// Where player-file backups of one recompilation go (before updates and uninstalls).
pub fn recomp_backups_dir(root: impl AsRef<Path>, safe_id: &str) -> PathBuf {
    recomp_playout_dir(root).join("backups").join(safe_id)
}

type Json = Map<String, Value>;

/// `new Date(0).toISOString()`: the time given to records that have none.
const EPOCH_ISO: &str = "1970-01-01T00:00:00.000Z";

fn object(v: Option<&Value>) -> Option<&Json> {
    v.and_then(Value::as_object)
}

fn str_of(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str).map(str::to_string)
}

/// A string that is there and not empty (JS truthiness of `str(v)`).
fn text_of(v: Option<&Value>) -> Option<String> {
    str_of(v).filter(|s| !s.is_empty())
}

fn strings(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn is_true(v: Option<&Value>) -> bool {
    v.and_then(Value::as_bool) == Some(true)
}

/// A finite number that is not negative, else 0.
// PORT-NOTE: the Rust records hold whole numbers (bytes, starts), so a fraction a hand-edited file may carry is cut.
fn count(v: Option<&Value>) -> u64 {
    let Some(n) = v.and_then(Value::as_number) else {
        return 0;
    };
    if let Some(u) = n.as_u64() {
        return u;
    }
    match n.as_f64() {
        Some(f) if f.is_finite() && f >= 0.0 => f as u64,
        _ => 0,
    }
}

fn normalize_cloud(v: Option<&Value>) -> RecompCloudState {
    let Some(v) = object(v) else {
        return default_cloud_state();
    };
    let conflict = object(v.get("conflict")).map(|c| RecompCloudConflict {
        local_at: str_of(c.get("localAt")).unwrap_or_default(),
        cloud_at: str_of(c.get("cloudAt")).unwrap_or_default(),
        cloud_device: str_of(c.get("cloudDevice")).unwrap_or_default(),
        gone: is_true(c.get("gone")).then_some(true),
    });
    RecompCloudState {
        // A stored state keeps its switch (an older manifest's "off" is switched on once by the migration in
        // service.rs).
        enabled: is_true(v.get("enabled")),
        synced_hash: str_of(v.get("syncedHash")),
        local_hash: str_of(v.get("localHash")),
        synced_at: str_of(v.get("syncedAt")),
        pending: is_true(v.get("pending")),
        error: str_of(v.get("error")),
        conflict,
        fresh_start: is_true(v.get("freshStart")).then_some(true),
    }
}

/// A stored exeIdentified, or None when it is not one.
fn identified(v: Option<&Value>) -> Option<RecompExeIdentified> {
    let v = object(v)?;
    let exe = text_of(v.get("exe"))?;
    let by = v
        .get("by")
        .and_then(Value::as_str)
        .and_then(|by| by.parse::<RecompExeIdentifiedBy>().ok())?;
    Some(RecompExeIdentified {
        exe,
        by,
        starts: u32::try_from(count(v.get("starts"))).unwrap_or(u32::MAX),
    })
}

/// One installed record with every field present (a file from an older PlayOut, or hand-edited). None = unusable.
fn normalize_installed(id: &str, v: &Value) -> Option<InstalledRecomp> {
    let v = v.as_object()?;
    let dir = text_of(v.get("dir"))?;
    let tag = str_of(v.get("tag"))?;
    let mut game_files: IndexMap<String, RecompGameFileChoice> = IndexMap::new();
    if let Some(files) = object(v.get("gameFiles")) {
        for (need, choice) in files {
            let Some(choice) = choice.as_object() else {
                continue;
            };
            if let Some(path) = text_of(choice.get("path")) {
                let source = if choice.get("source").and_then(Value::as_str) == Some("library") {
                    GameFileSource::Library
                } else {
                    GameFileSource::Picked
                };
                game_files.insert(need.clone(), RecompGameFileChoice { path, source });
            }
        }
    }
    let verified = match v.get("verified").and_then(Value::as_str) {
        Some("scanned") => InstalledRecompVerified::Scanned,
        Some("github") => InstalledRecompVerified::Github,
        _ => InstalledRecompVerified::Unverified,
    };
    let exe = str_of(v.get("exe"));
    // The user's own program choice (absent in manifests from older versions: PlayOut's pick).
    let (exe_chosen, auto_exe) = match v.get("exeChosen").and_then(Value::as_str) {
        Some("user") if exe.as_deref().is_some_and(|e| !e.is_empty()) => {
            (Some(RecompExeChosen::User), Some(str_of(v.get("autoExe"))))
        }
        Some("confirmed") => (Some(RecompExeChosen::Confirmed), None),
        _ => (None, None),
    };
    // Starts still to come before the disc image question (the original arrived late): kept while it counts down.
    let image_ask_after = v
        .get("imageAskAfter")
        .and_then(Value::as_f64)
        .filter(|n| n.fract() == 0.0 && *n > 0.0 && *n <= 10.0)
        .map(|n| n as u32);
    let installed_at = str_of(v.get("installedAt"));
    Some(InstalledRecomp {
        id: id.to_string(),
        dir,
        tag,
        published_at: text_of(v.get("publishedAt")),
        asset: str_of(v.get("asset")).unwrap_or_default(),
        download_bytes: count(v.get("downloadBytes")),
        disk_bytes: v
            .get("diskBytes")
            .filter(|n| n.is_number())
            .map(|n| count(Some(n))),
        sha256: str_of(v.get("sha256")).unwrap_or_default(),
        verified,
        exe,
        exe_chosen,
        auto_exe,
        exe_identified: identified(v.get("exeIdentified")),
        image_ask_after,
        updated_at: str_of(v.get("updatedAt"))
            .or_else(|| installed_at.clone())
            .unwrap_or_else(|| EPOCH_ISO.to_string()),
        installed_at: installed_at.unwrap_or_else(|| EPOCH_ISO.to_string()),
        release_files: strings(v.get("releaseFiles")),
        auto_update: is_true(v.get("autoUpdate")),
        game_files,
        save_paths: strings(v.get("savePaths")),
        save_source: v
            .get("saveSource")
            .and_then(Value::as_str)
            .and_then(|s| s.parse::<RecompSaveSource>().ok()),
        save_suggestions: v
            .get("saveSuggestions")
            .filter(|s| s.is_array())
            .map(|s| strings(Some(s))),
        save_copy_folder: text_of(v.get("saveCopyFolder")),
        old_copy_adopted: is_true(v.get("oldCopyAdopted")).then_some(true),
        cloud: normalize_cloud(v.get("cloud")),
        prev_tag: str_of(v.get("prevTag")),
        // Absent in records from older PlayOut versions: follows the newest release.
        pinned_tag: str_of(v.get("pinnedTag")),
        imported: imported_of(v.get("imported")),
    })
}

/// A stored InstalledRecomp.imported, or None when it is not one.
fn imported_of(v: Option<&Value>) -> Option<RecompImportedFrom> {
    let v = object(v)?;
    let from = v
        .get("from")
        .and_then(Value::as_str)
        .and_then(|from| from.parse::<RecompImportLauncher>().ok())?;
    Some(RecompImportedFrom {
        from,
        at: str_of(v.get("at")).unwrap_or_else(|| EPOCH_ISO.to_string()),
        from_dir: str_of(v.get("fromDir")).unwrap_or_default(),
        version_known: is_true(v.get("versionKnown")),
    })
}

/// The `state` of a stored record, when it is one of the enum's strings.
fn state_of<T: FromStr>(v: &Json) -> Option<T> {
    v.get("state")
        .and_then(Value::as_str)
        .and_then(|state| state.parse::<T>().ok())
}

/// A parsed manifest made whole; fails when it is not a manifest at all.
pub fn parse_recomp_manifest(text: &str) -> Result<RecompManifest> {
    // PORT-NOTE: JSON.parse takes half a surrogate pair (a path or title cut in the middle of an emoji); serde_json
    // refuses the whole text, and a manifest that cannot be read counts as damaged. It is read as U+FFFD.
    let data: Value = serde_json::from_str(text)
        .or_else(|err| serde_json::from_str(&without_lone_surrogates(text)).map_err(|_| err))?;
    let Some(data) = data.as_object() else {
        return Err(anyhow!("not a recompilations manifest"));
    };
    let mut m = empty_manifest();
    if let Some(installed) = object(data.get("installed")) {
        for (id, v) in installed {
            if let Some(rec) = normalize_installed(id, v) {
                m.installed.insert(id.clone(), rec);
            }
        }
    }
    if let Some(preferred) = object(data.get("preferred")) {
        for (key, id) in preferred {
            if let Some(id) = id.as_str() {
                m.preferred.insert(key.clone(), id.to_string());
            }
        }
    }
    if let Some(favorites) = data.get("favorites").and_then(Value::as_array) {
        let unique: IndexSet<String> = favorites
            .iter()
            .filter_map(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .collect();
        m.favorites = unique.into_iter().collect();
    }
    m.cloud_dir = str_of(data.get("cloudDir"));
    m.saves_migrated = is_true(data.get("savesMigrated"));
    m.saves_root = str_of(data.get("savesRoot"));
    if let Some(offers) = object(data.get("imageOffers")) {
        for (key, v) in offers {
            let Some(v) = v.as_object() else { continue };
            let Some(state) = state_of::<RecompImageOfferRecordState>(v) else {
                continue;
            };
            let (Some(recomp_id), Some(game_id)) =
                (text_of(v.get("recompId")), text_of(v.get("gameId")))
            else {
                continue;
            };
            let image = str_of(v.get("image"));
            let folder = text_of(v.get("folder"));
            if image.as_deref().is_none_or(str::is_empty) && folder.is_none() {
                continue;
            }
            m.image_offers.insert(
                key.clone(),
                RecompImageOfferRecord {
                    state,
                    recomp_id,
                    game_id,
                    image,
                    folder,
                    at: str_of(v.get("at")).unwrap_or_else(|| EPOCH_ISO.to_string()),
                },
            );
        }
    }
    if let Some(folders) = object(data.get("unpackedFolders")) {
        for (key, v) in folders {
            let Some(v) = v.as_object() else { continue };
            let Some(state) = state_of::<RecompUnpackedFolderRecordState>(v) else {
                continue;
            };
            let (Some(folder), Some(recomp_id), Some(game_id)) = (
                text_of(v.get("folder")),
                text_of(v.get("recompId")),
                text_of(v.get("gameId")),
            ) else {
                continue;
            };
            m.unpacked_folders.insert(
                key.clone(),
                RecompUnpackedFolderRecord {
                    folder,
                    recomp_id,
                    game_id,
                    at: str_of(v.get("at")).unwrap_or_else(|| EPOCH_ISO.to_string()),
                    state,
                },
            );
        }
    }
    if let Some(held_images) = object(data.get("heldImages")) {
        for (hold_id, v) in held_images {
            let Some(v) = v.as_object() else { continue };
            if !valid_hold_id(hold_id) {
                continue;
            }
            let Some(state) = state_of::<RecompHeldRecordState>(v) else {
                continue;
            };
            let (Some(recomp_id), Some(game_id), Some(stored)) = (
                text_of(v.get("recompId")),
                text_of(v.get("gameId")),
                v.get("entries").and_then(Value::as_array),
            ) else {
                continue;
            };
            // Only entries PlayOut itself made for this hold (held_files.rs held_entry_valid): nothing else is ever
            // moved.
            let mut entries: Vec<HeldEntry> = Vec::new();
            for e in stored {
                let Some(e) = e.as_object() else { continue };
                let (Some(original), Some(held)) =
                    (text_of(e.get("original")), text_of(e.get("held")))
                else {
                    continue;
                };
                let entry = HeldEntry { original, held };
                if held_entry_valid(&entry, hold_id) {
                    entries.push(entry);
                }
            }
            m.held_images.insert(
                hold_id.clone(),
                RecompHeldRecord {
                    hold_id: hold_id.clone(),
                    recomp_id,
                    game_id,
                    offer_key: str_of(v.get("offerKey")).unwrap_or_default(),
                    image: str_of(v.get("image")),
                    folder: str_of(v.get("folder")),
                    entries,
                    at: str_of(v.get("at")).unwrap_or_else(|| EPOCH_ISO.to_string()),
                    state,
                    reason: str_of(v.get("reason")),
                    decided_at: str_of(v.get("decidedAt")),
                },
            );
        }
    }
    Ok(m)
}

/// Retries of a manifest read that fails with something other than "not found".
const READ_RETRIES: u32 = 4;

/// Reads the manifest file as text (`fs.readFile(file, 'utf8')`).
pub type ReadManifestFn =
    Arc<dyn Fn(PathBuf) -> BoxFuture<'static, io::Result<String>> + Send + Sync>;

/// Seams of [`create_recomp_state_with`] (the TS tests spy on `fs.readFile`).
#[derive(Clone, Default)]
pub struct RecompStateOptions {
    /// Default: the file's bytes read as UTF-8 (invalid sequences replaced, as Node does).
    pub read_file: Option<ReadManifestFn>,
}

impl fmt::Debug for RecompStateOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RecompStateOptions")
            .field("read_file", &self.read_file.as_ref().map(|_| "<fn>"))
            .finish()
    }
}

async fn read_text(file: PathBuf) -> io::Result<String> {
    let bytes = tokio::fs::read(&file).await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// `<path><suffix>` (the path's own bytes kept, whatever they are).
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name: OsString = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

/// The manifest of one root on disk.
struct FileRecompState {
    root: PathBuf,
    file: PathBuf,
    read_file: ReadManifestFn,
    /// The manifest as last read or written. Its lock is the queue: every read and write runs after the previous one
    /// (tokio's mutex hands the lock out in the order it was asked for).
    current: Arc<tokio::sync::Mutex<Option<RecompManifest>>>,
}

impl FileRecompState {
    async fn load(&self, current: &mut Option<RecompManifest>) -> Result<RecompManifest> {
        if let Some(m) = current.as_ref() {
            return Ok(m.clone());
        }
        // Missing (first run): start empty. Any other read error (a lock by antivirus or a sync client, permissions,
        // an online-only placeholder) is retried a few times, then returned — never taken for an empty manifest,
        // which the next write would put over every install record. Nothing is cached, so the next call tries again.
        let mut text: Option<String> = None;
        let mut i: u32 = 0;
        loop {
            match (self.read_file)(self.file.clone()).await {
                Ok(read) => {
                    text = Some(read);
                    break;
                }
                Err(err) => {
                    if is_missing(&err) {
                        break;
                    }
                    if i >= READ_RETRIES {
                        let message = t_main(
                            "mainRecomp.listUnreadable",
                            Some(&translate_vars! {
                                "file" => self.file.to_string_lossy().into_owned(),
                                "error" => err.to_string(),
                            }),
                        );
                        return Err(anyhow::Error::new(err).context(message));
                    }
                    tokio::time::sleep(Duration::from_millis(150 * u64::from(i + 1))).await;
                }
            }
            i += 1;
        }
        let Some(text) = text else {
            return Ok(current.insert(empty_manifest()).clone());
        };
        match parse_recomp_manifest(&text) {
            Ok(m) => Ok(current.insert(m).clone()),
            Err(_) => {
                // Damaged: kept aside for a person to look at, and the next write starts a fresh file.
                let _ = rename_retry(
                    &self.file,
                    with_suffix(&self.file, ".bad"),
                    RenameRetryOptions::default(),
                )
                .await;
                Ok(current.insert(empty_manifest()).clone())
            }
        }
    }
}

async fn write_manifest(root: &Path, file: &Path, m: &RecompManifest) -> Result<()> {
    tokio::fs::create_dir_all(recomp_playout_dir(root)).await?;
    let tmp = with_suffix(file, &format!(".{}.tmp", std::process::id()));
    // JSON.stringify(m, null, 2).
    tokio::fs::write(&tmp, serde_json::to_string_pretty(m)?).await?;
    rename_retry(&tmp, file, RenameRetryOptions::default()).await?;
    Ok(())
}

#[async_trait]
impl RecompState for FileRecompState {
    async fn read(&self) -> Result<RecompManifest> {
        let mut current = self.current.lock().await;
        self.load(&mut current).await
    }

    async fn update_boxed<'f>(&self, f: RecompUpdateFn<'f>) -> Result<RecompManifest> {
        let mut current = self.current.clone().lock_owned().await;
        let mut draft = self.load(&mut current).await?;
        f(&mut draft).await?;
        // A task of its own, holding the queue's lock: a write that began always finishes, as a JS promise does. If the
        // caller is dropped halfway, the kept manifest would otherwise fall behind the file (the next write undoing
        // this one), and the next write could share the temp file with this one.
        let (root, file) = (self.root.clone(), self.file.clone());
        crate::main_process::spawn_awaited(async move {
            write_manifest(&root, &file, &draft).await?;
            *current = Some(draft.clone());
            Ok::<RecompManifest, anyhow::Error>(draft)
        })
        .await?
    }
}

/// The manifest of `root` with serialized, atomic writes.
pub fn create_recomp_state(root: impl AsRef<Path>) -> Arc<dyn RecompState> {
    create_recomp_state_with(root, RecompStateOptions::default())
}

/// [`create_recomp_state`] with its seams.
pub fn create_recomp_state_with(
    root: impl AsRef<Path>,
    options: RecompStateOptions,
) -> Arc<dyn RecompState> {
    let root = root.as_ref().to_path_buf();
    Arc::new(FileRecompState {
        file: recomp_manifest_path(&root),
        root,
        read_file: options
            .read_file
            .unwrap_or_else(|| Arc::new(|file| read_text(file).boxed())),
        current: Arc::new(tokio::sync::Mutex::new(None)),
    })
}

/// %ProgramFiles%, %ProgramW6432% and %ProgramFiles(x86)% (the ones that are set).
fn default_program_files_dirs() -> Vec<PathBuf> {
    ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"]
        .iter()
        .filter_map(std::env::var_os)
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .collect()
}

/// True when `dir` is one of `parents` or inside one (case-insensitive: Windows paths).
fn is_under(dir: &Path, parents: &[PathBuf]) -> bool {
    let child = resolve(dir).to_string_lossy().to_lowercase();
    parents.iter().any(|p| {
        let parent = resolve(p).to_string_lossy().to_lowercase();
        let parent = parent.trim_end_matches(['\\', '/']);
        child == parent || child.starts_with(&format!("{parent}{MAIN_SEPARATOR}"))
    })
}

/// True when `dir` can be made and written (a small file is written and deleted).
async fn writable(dir: &Path) -> bool {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let probe = dir.join(format!(
        ".playout-write-test-{}-{}",
        std::process::id(),
        now
    ));
    let tried: io::Result<()> = async {
        tokio::fs::create_dir_all(dir).await?;
        tokio::fs::write(&probe, "ok").await?;
        Ok(())
    }
    .await;
    // `fs.rm(probe, { force: true })`: a probe that is not there is fine; one that cannot be removed is not writable.
    let removed = match tokio::fs::remove_file(&probe).await {
        Ok(()) => true,
        Err(err) => is_missing(&err),
    };
    tried.is_ok() && removed
}

/// The two places recompilations can live: next to PlayOut.exe, else in the settings folder.
pub fn recomp_root_candidates(
    exe_dir: impl AsRef<Path>,
    user_data: impl AsRef<Path>,
) -> [PathBuf; 2] {
    [
        exe_dir.as_ref().join("Recompilations"),
        user_data.as_ref().join("Recompilations"),
    ]
}

async fn has_installs(root: &Path) -> bool {
    match read_text(recomp_manifest_path(root)).await {
        Ok(text) => parse_recomp_manifest(&text).is_ok_and(|m| !m.installed.is_empty()),
        Err(_) => false,
    }
}

/// Options of [`resolve_recomp_root`].
#[derive(Debug, Clone, Default)]
pub struct ResolveRecompRootOptions {
    /// Default: %ProgramFiles%, %ProgramW6432% and %ProgramFiles(x86)%.
    pub program_files_dirs: Option<Vec<PathBuf>>,
}

/// Where recompilations are installed: <exeDir>/Recompilations when it can be written and is not under Program Files
/// (a run without elevation cannot write there), else <userData>/Recompilations. A root that already holds installs
/// wins, so moving PlayOut or a permissions change never hides what is installed.
pub async fn resolve_recomp_root(
    exe_dir: impl AsRef<Path>,
    user_data: impl AsRef<Path>,
    opts: ResolveRecompRootOptions,
) -> PathBuf {
    let [preferred, fallback] = recomp_root_candidates(exe_dir, user_data);
    let program_files = opts
        .program_files_dirs
        .unwrap_or_else(default_program_files_dirs);
    let use_preferred = !is_under(&preferred, &program_files);
    if use_preferred && has_installs(&preferred).await {
        return preferred;
    }
    if has_installs(&fallback).await {
        return fallback;
    }
    if use_preferred && writable(&preferred).await {
        return preferred;
    }
    let _ = tokio::fs::create_dir_all(&fallback).await;
    fallback
}
