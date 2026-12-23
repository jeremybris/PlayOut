// Recompilations: native PC ports (static recompilations, decompilations) of console and old PC games, listed by
// decomp-buddy (tanookistudios.com) and RecompLauncher (recomplauncher.com), downloaded from their GitHub (or GitLab)
// releases into <exeDir>/Recompilations and launched from a game's page (the UP button left of Play). Shared between
// main (playout-core recomp/) and the UI (the Recompilation page, Settings › Recompilations).

use indexmap::IndexMap;
use serde::de::Error as _;
use serde::ser::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

/// A string-literal union: an enum whose variants serialize as the original strings, with `as_str()`, `Display` and
/// `FromStr`.
macro_rules! string_enum {
    (
        $(#[$meta:meta])*
        pub enum $name:ident {
            $( $(#[$vmeta:meta])* $variant:ident => $text:literal ),+ $(,)?
        }
    ) => {
        $(#[$meta])*
        #[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum $name {
            $( $(#[$vmeta])* #[serde(rename = $text)] $variant ),+
        }

        impl $name {
            pub fn as_str(&self) -> &'static str {
                match self {
                    $( Self::$variant => $text ),+
                }
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl std::str::FromStr for $name {
            type Err = String;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                match s {
                    $( $text => Ok(Self::$variant), )+
                    other => Err(format!(concat!("unknown ", stringify!($name), ": {}"), other)),
                }
            }
        }
    };
}

string_enum! {
    /// `RecompTag.kind`: 'feature' = from the catalog (Widescreen, Mods, ...); the others are computed by PlayOut.
    pub enum RecompTagKind {
        Feature => "feature",
        Status => "status",
        Setup => "setup",
        Warning => "warning",
    }
}

/// A tag shown on a recompilation (RecompLauncher's curated tags, plus PlayOut's own computed ones).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompTag {
    pub label: String,
    /// 'feature' = from the catalog (Widescreen, Mods, ...); the others are computed by PlayOut.
    pub kind: RecompTagKind,
}

string_enum! {
    /// How a recompilation gets the user's own game files (ROM, disc image, game folder).
    pub enum GameFileHow {
        /// The recomp asks for them itself (its own menu / first-start picker); PlayOut only explains what to pick.
        #[allow(non_camel_case_types)]
        Self_ => "self",
        /// PlayOut copies the file into a folder of the install (`folder`, relative to the install).
        Folder => "folder",
        /// PlayOut passes the file on the command line (`flag`, e.g. "--rom"; empty flag = as a bare argument).
        Flag => "flag",
        /// PlayOut sets an environment variable (`env`) to the file.
        Env => "env",
        /// Nothing needed.
        None => "none",
    }
}

string_enum! {
    /// `GameFileNeed.kind`.
    pub enum GameFileNeedKind {
        Game => "game",
        Bios => "bios",
        Dlc => "dlc",
        Update => "update",
        Other => "other",
    }
}

string_enum! {
    /// `GameFileNeed.accepts`: 'file', 'folder' or both.
    pub enum GameFileAccepts {
        File => "file",
        Folder => "folder",
        Either => "either",
    }
}

string_enum! {
    /// The algorithm of a known good dump's hash (`GameFileNeed.hashes[].algo`).
    pub enum GameFileHashAlgo {
        Sha1 => "sha1",
        Md5 => "md5",
        Crc32 => "crc32",
        Sha256 => "sha256",
    }
}

/// A known good dump (`GameFileNeed.hashes[]`): lowercase hex, by algorithm.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GameFileHash {
    pub algo: GameFileHashAlgo,
    pub value: String,
}

/// One thing a recompilation asks for before it can run.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GameFileNeed {
    /// Stable id within the recomp ('game', 'bios', 'update', ...; or the catalog input's id).
    pub id: String,
    pub label: String,
    /// What to pick, in words ("Your Majora's Mask ROM: the North American N64 version").
    pub description: String,
    pub kind: GameFileNeedKind,
    pub how: GameFileHow,
    /// 'file', 'folder' or both.
    pub accepts: GameFileAccepts,
    /// Extensions accepted (lowercase, with dot), empty = any.
    pub formats: Vec<String>,
    /// how 'folder': the folder (relative to the install) the file is copied into.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    /// how 'folder': the file name it must have there (else the picked file's own name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
    /// how 'folder' with a folder picked: its files go straight into `folder` ("game/default.xex"), not into a
    /// subfolder named after the picked folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub into_folder: Option<bool>,
    /// how 'flag': the command-line flag (may be '' for a bare argument).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flag: Option<String>,
    /// how 'env': the environment variable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
    pub optional: bool,
    /// Known good dumps: lowercase hex, by algorithm.
    pub hashes: Vec<GameFileHash>,
    /// Expected region ("USA", "Europe", ...), when the catalog says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    /// Expected serial (PS1/PS2 "SLUS-01013"), when the catalog says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial: Option<String>,
}

string_enum! {
    /// Where a game file in use came from: picked by the user, or found in the library.
    pub enum GameFileSource {
        Picked => "picked",
        Library => "library",
    }
}

string_enum! {
    /// 'match' = a known hash matched; 'mismatch' = hashes are known and none matched; 'unverified' = nothing to
    /// check.
    pub enum GameFileVerified {
        Match => "match",
        Mismatch => "mismatch",
        Unverified => "unverified",
    }
}

/// A need with what PlayOut found / the user picked for it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GameFileState {
    /// The need itself (the TS interface extends GameFileNeed: its fields sit beside these in the JSON).
    #[serde(flatten)]
    pub need: GameFileNeed,
    /// The file or folder in use (picked by the user, or found in the library).
    pub path: Option<String>,
    /// Where `path` came from.
    pub source: Option<GameFileSource>,
    /// 'match' = a known hash matched; 'mismatch' = hashes are known and none matched; 'unverified' = nothing to check.
    pub verified: Option<GameFileVerified>,
    /// Whether this need is satisfied enough to start (optional needs, and 'self' needs, are always ready).
    pub ready: bool,
}

string_enum! {
    /// Where a recompilation's repository is hosted.
    pub enum RecompHost {
        Github => "github",
        Gitlab => "gitlab",
        Codeberg => "codeberg",
    }
}

string_enum! {
    /// Playable / partial / work in progress, from decomp-buddy's facts.
    pub enum RecompCompleteness {
        Playable => "playable",
        Mostly => "mostly",
        Partial => "partial",
        Wip => "wip",
    }
}

string_enum! {
    /// Which catalog lists a recompilation: decomp-buddy and RecompLauncher; 'playout' = added by someone in
    /// PlayOut's browser and approved (the metadata cloud's all.json); 'user' = added on this PC (RecompBrowser's
    /// Add, not approved yet).
    pub enum RecompSource {
        DecompBuddy => "decomp-buddy",
        Recomplauncher => "recomplauncher",
        Playout => "playout",
        User => "user",
    }
}

/// `RecompEntry.rl`: the public catalog's facts about the game's Xbox 360 user data.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompEntryRl {
    /// The app's id in that catalog.
    pub id: String,
    /// The game's title id (8 hex digits, upper case).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_id: Option<String>,
    /// The folder template its unlock file is under ({game} = the install folder).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub achievements_folder: Option<String>,
}

/// One recompilation project (one repo, or one game inside a multi-game repo).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompEntry {
    /// Stable id: "<host>:<owner>/<repo>" lowercased (host github|gitlab|codeberg), + "#<slug>" for a game in a
    /// multi-game repo.
    pub id: String,
    /// Display name of the project ("Zelda 64: Recompiled").
    pub name: String,
    /// The original game's name ("The Legend of Zelda: Majora's Mask").
    pub game: String,
    /// PlayOut system id (ES-DE folder name: 'n64', 'psx', 'xbox360', ...) of the original, or 'pc' for a PC original.
    pub system_id: String,
    /// Original console as display text ("Nintendo 64").
    pub console: String,
    /// Other names the original game has on its console, when a catalog gives one: another region's title ("Harry
    /// Potter and the Sorcerer's Stone" for "... Philosopher's Stone"), a longer or shorter official one. Library
    /// games are matched under these as well (main recomp/match_.rs); never for PC originals.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other_names: Option<Vec<String>>,
    pub host: RecompHost,
    /// "owner/repo" (GitLab: may contain more slashes).
    pub repo: String,
    /// The project page (https://github.com/owner/repo).
    pub repo_url: String,
    pub author: String,
    /// One line ("Majora's Mask as a native PC game: widescreen, high frame rates, mods and modern controls.").
    pub blurb: String,
    /// Longer text from the developer / catalog (Markdown), may be ''.
    pub description: String,
    pub features: Vec<String>,
    pub tags: Vec<RecompTag>,
    /// Newest known release tag (from the catalogs; the live check may find a newer one).
    pub latest_tag: Option<String>,
    /// When that release came out (ISO date), if known.
    pub released: Option<String>,
    /// When it first appeared on either catalog (ISO time), if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added_at: Option<String>,
    /// When its project last put out a release, as far as the catalogs know (ISO time).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    /// Download size in bytes, if known.
    pub download_bytes: Option<u64>,
    /// GitHub stars (RecompLauncher's count; decomp-buddy has none).
    pub stars: Option<u64>,
    pub downloads: Option<u64>,
    pub license: Option<String>,
    /// Playable / partial / work in progress, from decomp-buddy's facts.
    pub completeness: Option<RecompCompleteness>,
    /// RecompLauncher marks one version of a game as recommended.
    pub recommended: bool,
    /// Windows release asset: exact name, or a pattern with * wildcards.
    pub asset_pattern: Option<String>,
    /// Program to start, relative to the install (may be a bare file name to search for).
    pub exe: Option<String>,
    /// The download is an installer to run (setup.exe / .msi), not a portable archive.
    pub installer: bool,
    /// Checksum of the catalog's virus-scanned download (decomp-buddy), for `latest_tag`'s asset.
    pub scanned_sha256: Option<String>,
    /// The exact file name `scanned_sha256` is the checksum of (asset_pattern may be a wildcard pattern). Absent in
    /// older catalogs: then only an exact (non-wildcard) asset_pattern names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scanned_asset: Option<String>,
    pub needs: Vec<GameFileNeed>,
    /// Plain-language notes on setup ("Pick your USA ROM once; the first start builds the game from it.").
    pub setup_notes: Vec<String>,
    /// Documented save folders (Windows), as templates: %APPDATA%, %LOCALAPPDATA%, {install}, ...
    pub save_paths: Vec<String>,
    /// Icon / cover / hero art (RecompLauncher), when known.
    pub icon_url: Option<String>,
    pub cover_url: Option<String>,
    pub hero_url: Option<String>,
    pub archived: bool,
    /// Which catalogs list it: decomp-buddy and RecompLauncher; 'playout' = added by someone in PlayOut's browser and
    /// approved (the metadata cloud's all.json); 'user' = added on this PC (RecompBrowser's Add, not approved yet).
    pub sources: Vec<RecompSource>,
    /// The public catalog's facts (the `sources` entry 'recomplauncher') about the game's Xbox 360 user data (a
    /// single-game app only): `title_id` the game's title id (8 hex digits, upper case), `achievements_folder` the
    /// folder template its unlock file is under ({game} = the install folder). `id` is the app's id in that catalog.
    /// Absent when the catalog gives neither.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rl: Option<RecompEntryRl>,
}

/// Whether PlayOut can read the achievements of a recompilation (recomp/achievements): an Xbox 360 one built on
/// ReXGlue, which keeps its own unlock file, known by the title id or user data folder the catalog gives.
pub fn recomp_achievements_supported(entry: Option<&RecompEntry>) -> bool {
    let Some(entry) = entry else {
        return false;
    };
    let given = |text: &Option<String>| text.as_deref().is_some_and(|t| !t.is_empty());
    entry.system_id == "xbox360"
        && entry
            .rl
            .as_ref()
            .is_some_and(|rl| given(&rl.title_id) || given(&rl.achievements_folder))
}

/// Whether a recompilation is listed only because someone added it (this PC's Add, or PlayOut's list): no catalog
/// virus-scanned its download, so its install is never called verified beyond GitHub's own checksum.
pub fn is_unscanned_recomp(sources: &[RecompSource]) -> bool {
    !sources.is_empty()
        && sources
            .iter()
            .all(|s| matches!(s, RecompSource::User | RecompSource::Playout))
}

/// Several recompilations of the same game, shown as one entry.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompTitle {
    /// "<systemId>:<normalized game name>".
    pub key: String,
    pub game: String,
    pub system_id: String,
    pub console: String,
    /// Its members' other names for the game (RecompEntry.other_names) that differ from `game`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aliases: Option<Vec<String>>,
    /// Member entry ids, recommended first.
    pub entries: Vec<String>,
}

string_enum! {
    /// `InstalledRecomp.verified`: whether the download's sha256 matched a published checksum.
    pub enum InstalledRecompVerified {
        Scanned => "scanned",
        Github => "github",
        Unverified => "unverified",
    }
}

string_enum! {
    /// `InstalledRecomp.exe_chosen`.
    pub enum RecompExeChosen {
        /// The user chose `exe` on the Recompilation page.
        User => "user",
        /// PlayOut's own pick, and the player accepted it (pressed Automatic, or it has started the game).
        Confirmed => "confirmed",
    }
}

string_enum! {
    /// `InstalledRecomp.exe_identified.by`: 'player' when the player picked or confirmed the program, 'auto' when
    /// PlayOut identified it on its own.
    pub enum RecompExeIdentifiedBy {
        Player => "player",
        Auto => "auto",
    }
}

/// `InstalledRecomp.exe_identified`: the program that starts the game as it was identified.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompExeIdentified {
    /// Its full path (normalized).
    pub exe: String,
    pub by: RecompExeIdentifiedBy,
    /// Successful starts of that same program; starts again at 1 when the program changes.
    pub starts: u32,
}

/// One game-file choice of an installed recompilation (`InstalledRecomp.game_files`, by need id).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompGameFileChoice {
    pub path: String,
    pub source: GameFileSource,
}

string_enum! {
    /// Where an installed recompilation's `save_paths` came from.
    pub enum RecompSaveSource {
        User => "user",
        Catalog => "catalog",
        Developer => "developer",
        Detected => "detected",
        Install => "install",
    }
}

/// An installed recompilation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct InstalledRecomp {
    pub id: String,
    /// Install folder.
    pub dir: String,
    pub tag: String,
    /// When the installed release was published (tells a rolling tag published again from the installed build).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_at: Option<String>,
    pub asset: String,
    /// Bytes of the downloaded file.
    pub download_bytes: u64,
    /// Bytes on disk (install folder), measured after install/update and on demand.
    pub disk_bytes: Option<u64>,
    /// sha256 of the download, and whether it matched a published checksum.
    pub sha256: String,
    pub verified: InstalledRecompVerified,
    /// The program started: relative to `dir`, or (only when the user chose it, `exe_chosen`) a full path outside it
    /// (a setup-program port whose game lands elsewhere).
    pub exe: Option<String>,
    /// 'user': the user chose `exe` on the Recompilation page. 'confirmed': PlayOut's own pick, and the player accepted
    /// it (pressed Automatic, or it has started the game), so UP never asks which program to start. Absent: PlayOut's
    /// own pick, not confirmed yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exe_chosen: Option<RecompExeChosen>,
    /// With `exe_chosen`: PlayOut's own pick (relative to `dir`), which "Automatic" goes back to. `Some(None)`, a
    /// JSON `null`: PlayOut found no program; `None`, no field: the pick is not known.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::types::deserialize_some"
    )]
    pub auto_exe: Option<Option<String>>,
    /// The program that starts the game as it was identified, for the "Delete the original disc image?" question
    /// (main recomp/image_offer.rs): `exe` its full path (normalized), `by` 'player' when the player picked or
    /// confirmed it, 'auto' when PlayOut identified it on its own. Either way the question comes after
    /// STARTS_BEFORE_IMAGE_ASK successful starts of that same program; `starts` counts them and starts again at 1 when
    /// the program changes). Absent: not identified yet (records from older PlayOut versions).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exe_identified: Option<RecompExeIdentified>,
    /// Successful starts still to come before the "Delete the original disc image?" question may be asked: set when
    /// the game's original arrives in the library after the recompilation was installed without it (a download from a
    /// paired PC), so the question waits for STARTS_BEFORE_IMAGE_ASK starts with the original's files. Absent or 0:
    /// the usual rule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_ask_after: Option<u32>,
    pub installed_at: String,
    pub updated_at: String,
    /// Files the release shipped (relative, lowercase '/' keys), to tell them from the user's files on update.
    pub release_files: Vec<String>,
    pub auto_update: bool,
    /// Game-file choices, by need id.
    pub game_files: IndexMap<String, RecompGameFileChoice>,
    /// Save folders in use (templates); empty = detect.
    pub save_paths: Vec<String>,
    /// Where `save_paths` came from.
    pub save_source: Option<RecompSaveSource>,
    /// Save folders "Find automatically" found but did not use (several candidates, or folders besides the ones in
    /// use), as templates, for the user to add. Absent in records from older PlayOut versions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub save_suggestions: Option<Vec<String>>,
    /// The name of this recompilation's copy folder in <Emulation>/Recompilations Saves, chosen once and kept (so a
    /// renamed project, or a catalog not loaded, never moves the copy). Absent until the first copy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub save_copy_folder: Option<String>,
    /// The copy an older PlayOut kept in the chosen cloud folder was looked for (adopted or not): never again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_copy_adopted: Option<bool>,
    /// Copying the saves to and from the Emulation folder (the field name is kept from the cloud-folder era).
    pub cloud: RecompCloudState,
    /// The previous tag, for going back.
    pub prev_tag: Option<String>,
    /// The release the user chose to keep (one older than the newest, picked under Change version). While set,
    /// automatic updates, Update all and the update notice skip it; choosing the newest release, Back to latest or
    /// uninstalling clears it. None (absent in records from older PlayOut versions) = follows the newest release.
    // Written as null, as every record the TypeScript version saves has the key.
    #[serde(default)]
    pub pinned_tag: Option<String>,
    /// Installed by another launcher (Quiver Launcher, RecompLauncher, Decomp Buddy) and moved here by Settings ›
    /// Recompilations › Import. Absent: installed by PlayOut. Cleared by PlayOut's first update of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imported: Option<RecompImportedFrom>,
}

/// `RecompCloudState.conflict`: both sides changed, the user picks.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompCloudConflict {
    pub local_at: String,
    pub cloud_at: String,
    pub cloud_device: String,
    /// This PC synced the saves before and they are gone from it: Restore from the Emulation folder ('cloud') or
    /// Start fresh ('local').
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gone: Option<bool>,
}

/// The save copy of one recompilation in <Emulation folder>/Recompilations Saves/<name>/ (it reaches other PCs through
/// PlayOut's Emulation folder sync, or a cloud app when the Emulation folder is in a synced place). "cloud" in the
/// names means that copy's side; the names are kept from when the copy lived in a cloud folder.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompCloudState {
    /// Copy the saves before and after play (on by default; the user can turn it off per recompilation).
    pub enabled: bool,
    /// Hash of the saves when last synced (both sides equal then).
    pub synced_hash: Option<String>,
    /// Hash of the local saves when last read.
    pub local_hash: Option<String>,
    pub synced_at: Option<String>,
    /// A sync waiting to be retried (a copy failed, the Emulation folder could not be reached).
    pub pending: bool,
    /// Last problem, shown in the tab.
    pub error: Option<String>,
    /// Set when both sides changed: the user picks; nothing is overwritten meanwhile. `gone`: this PC synced the saves
    /// before and they are gone from it: Restore from the Emulation folder ('cloud') or Start fresh ('local').
    pub conflict: Option<RecompCloudConflict>,
    /// The user chose Start fresh for saves gone from this PC: no saves here is not copied back over, and this PC's
    /// next saves replace the copy (cleared once both sides are the same again).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fresh_start: Option<bool>,
}

/// `RecompRelease.asset`: the Windows file PlayOut would download.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompReleaseAsset {
    pub name: String,
    pub size: u64,
    pub sha256: Option<String>,
}

/// A release of a recompilation, for the Updates list.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompRelease {
    pub tag: String,
    pub name: String,
    pub published_at: Option<String>,
    pub prerelease: bool,
    /// Markdown notes.
    pub notes: String,
    pub url: String,
    /// The Windows file PlayOut would download, if any.
    pub asset: Option<RecompReleaseAsset>,
    /// Set by get_recomp_releases (main decides, as its update check and pins do): the project's newest release with a
    /// Windows download (by version, test builds left out), and whether choosing this one under Change version pins
    /// it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub newest: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pins: Option<bool>,
}

/// What PlayOut knows about one game's recompilations (the Recompilation page).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GameRecomps {
    pub game_id: String,
    pub title: RecompTitle,
    pub entries: Vec<RecompEntry>,
    pub installed: IndexMap<String, InstalledRecomp>,
    /// The user's chosen version (else the recommended / first one).
    pub preferred: String,
    /// Update available per installed entry id (the newer tag).
    pub updates: IndexMap<String, String>,
    /// Game-file state for the preferred (or asked) entry.
    pub game_files: IndexMap<String, Vec<GameFileState>>,
    /// Game files PlayOut found in the library for this game (ROM path), offered for the needs.
    pub library_files: Vec<String>,
    /// This game's own disc image, when an installed recompilation of it no longer needs it (the Recompilation page's
    /// "Delete the original disc image…"): `recomp_id` the recompilation, `file_name` the image, `kept` the player
    /// answered Keep it before. Absent / None: nothing to offer (no disc image, a recompilation still reads it at
    /// every start, or it is already in the Recycle Bin). `file_name` None: the image is gone (or must stay) but the
    /// game folder PlayOut unpacked for the recompilation's setup program (`folder`) may go.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_image: Option<RecompOriginalImage>,
}

/// What an installed recompilation lets the player delete of its game (the Recompilation page's and Settings ›
/// Recompilations' "Delete…"): `file_name` the game's disc image it no longer reads (None: it must stay or is gone),
/// `kept` the player answered Keep it before, `folder` the game folder PlayOut unpacked for its setup program that it
/// no longer uses.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompOriginalImage {
    pub recomp_id: String,
    pub file_name: Option<String>,
    pub kept: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<RecompUnpackedFolder>,
}

/// A game folder PlayOut unpacked from the player's disc image for a setup program that takes the game unpacked
/// (main recomp/game_folder.rs), which the recompilation no longer uses: it may go to the Recycle Bin.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompUnpackedFolder {
    /// Its full path ("C:\Users\me\Games\Burnout Revenge\game").
    pub path: String,
    /// Its size; None when it could not be read.
    pub total_bytes: Option<u64>,
    /// The player answered Keep it (or deleted only the disc image) before.
    pub kept: bool,
}

string_enum! {
    /// What a delete question's answer moves to the Recycle Bin: the disc image, the unpacked game folder, or both.
    pub enum RecompDeleteChoice {
        Delete => "delete",
        DeleteFolder => "delete-folder",
        DeleteBoth => "delete-both",
    }
}

/// A "Delete the original disc image?" question (main recomp/image_offer.rs): the recompilation `recomp_id` of the
/// library game `game_id` is ready and no longer reads its disc image, so the player may move the image to the Recycle
/// Bin (the card stays and starts the recompilation). It may also (or only) offer the game folder PlayOut unpacked for
/// the recompilation's setup program (`folder`), chosen from the Delete dropdown.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompImageOffer {
    /// "<recompId>|<image path, normalized>": one question per recompilation and image; a question about the unpacked
    /// folder only: "<recompId>|folder|<folder path, normalized>".
    pub key: String,
    pub recomp_id: String,
    /// The recompilation's name ("Xerenge").
    pub recomp_name: String,
    pub game_id: String,
    /// The game's title as shown.
    pub game_title: String,
    /// The image's own file name ("Burnout Revenge (USA).iso"); None in a question about the unpacked folder only.
    pub file_name: Option<String>,
    /// Every file that would go (a .cue's tracks, an .m3u's discs), by name, the image first ([] without an image).
    pub files: Vec<String>,
    /// Their size together; None when it could not be read.
    pub total_bytes: Option<u64>,
    /// The unpacked game folder that may go too (or instead); None when there is none to offer.
    pub folder: Option<RecompUnpackedFolder>,
    /// When it was asked first (ISO).
    pub at: String,
}

string_enum! {
    /// `RecompHeldImage.state`.
    pub enum RecompHeldState {
        /// The recompilation is starting or being watched now.
        Testing => "testing",
        /// It did not start, or closed right after it started: it may need the image (Restore is suggested).
        Crashed => "crashed",
        /// It was not started for a reason unrelated to the image (already running, a save conflict, which program to
        /// start…): the files stay aside until the player picks Restore, Test again or Delete anyway.
        NotTested => "not-tested",
        /// It ran, but the files could not go to the Recycle Bin (`reason` says why).
        Passed => "passed",
        /// PlayOut closed (or stopped) during the test: asked again at every start until answered.
        Interrupted => "interrupted",
    }
}

/// A disc image (and/or unpacked game folder) a Delete answer moved aside — into a hidden ".playout-held" folder beside
/// it — while PlayOut starts the recompilation to check it runs without it (main recomp/service.rs, held_files.rs):
/// - 'testing': the recompilation is starting or being watched now;
/// - 'crashed': it did not start, or closed right after it started: it may need the image (Restore is suggested);
/// - 'not-tested': it was not started for a reason unrelated to the image (already running, a save conflict, which
///   program to start…): the files stay aside until the player picks Restore, Test again or Delete anyway;
/// - 'passed': it ran, but the files could not go to the Recycle Bin (`reason` says why);
/// - 'interrupted': PlayOut closed (or stopped) during the test: asked again at every start until answered.
///
/// Nothing waits forever unanswered and nothing is moved to the Recycle Bin without a passed test or Delete anyway.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompHeldImage {
    pub hold_id: String,
    pub recomp_id: String,
    /// The recompilation's name ("Xerenge").
    pub recomp_name: String,
    pub game_id: String,
    pub game_title: String,
    /// The image's own file name; None when only the unpacked game folder was moved aside.
    pub file_name: Option<String>,
    /// Every item moved aside, by name, the image first.
    pub files: Vec<String>,
    /// The unpacked game folder moved aside too (its full path), if any.
    pub folder: Option<String>,
    pub state: RecompHeldState,
    /// What happened, in words ("it closed 3 s after it started (exit code 3221225477)"); None while testing.
    pub reason: Option<String>,
    /// When it was moved aside (ISO).
    pub at: String,
    /// When the test's verdict came (ISO): a new verdict asks again even after Not now.
    pub decided_at: Option<String>,
}

string_enum! {
    /// The answer to a held image's question: put it back, move it to the Recycle Bin, or start the test again.
    pub enum RecompHeldAnswer {
        Restore => "restore",
        Delete => "delete",
        Retry => "retry",
    }
}

/// Successful starts of the same program before PlayOut asks about the disc image (the user asked: after the third).
pub const STARTS_BEFORE_IMAGE_ASK: u32 = 3;

/// `RecompRow.release`: what the last release check knew of the version in use.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompRowRelease {
    /// Whether the version in use is a pre-release.
    pub prerelease: bool,
    /// The newest release with a Windows download (None = none found).
    pub latest: Option<String>,
}

/// `RecompRow.alternatives[]`: another recompilation of the same game (for swapping).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompAlternative {
    pub id: String,
    pub name: String,
    pub installed: bool,
}

/// `RecompRow.original_image`: a RecompOriginalImage with the matched game it belongs to.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompRowOriginalImage {
    #[serde(flatten)]
    pub image: RecompOriginalImage,
    pub game_id: String,
}

/// One row of Settings › Recompilations.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompRow {
    pub entry: RecompEntry,
    pub installed: InstalledRecomp,
    /// Library games it is matched to (for the name/art).
    pub game_ids: Vec<String>,
    pub update: Option<String>,
    /// What the last release check knew of the version in use (None = not checked yet): whether it is a pre-release,
    /// and the newest release with a Windows download (None = none found).
    pub release: Option<RecompRowRelease>,
    /// Other recompilations of the same game (for swapping).
    pub alternatives: Vec<RecompAlternative>,
    /// Save folders resolved to real paths.
    pub resolved_save_paths: Vec<String>,
    /// Where the copies of its saves live: <Emulation folder>/Recompilations Saves/<name>.
    pub saves_dir: String,
    /// Folders "Find automatically" suggests adding (real paths).
    pub save_suggestions: Vec<String>,
    /// What of its game may go to the Recycle Bin (the same "Delete…" as on the Recompilation page of the matched game
    /// `game_id`): absent / None when nothing may.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_image: Option<RecompRowOriginalImage>,
}

/// One recompilation's saves (the Saves section of the Recompilation page).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompSaves {
    /// The save folders in use, as templates ({local}/Zelda64Recompiled/saves).
    pub templates: Vec<String>,
    /// The same folders on this PC (index-aligned with `templates`).
    pub resolved: Vec<String>,
    pub source: Option<RecompSaveSource>,
    /// Folders "Find automatically" suggests adding (real paths).
    pub suggestions: Vec<String>,
    /// Where the copies of its saves live: <Emulation folder>/Recompilations Saves/<name>.
    pub saves_dir: String,
    pub cloud: RecompCloudState,
}

/// `RecompCatalogStatus.fetched_at`: when the catalogs were last fetched (ISO), per source.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RecompCatalogFetchedAt {
    #[serde(rename = "decomp-buddy")]
    pub decomp_buddy: Option<String>,
    pub recomplauncher: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompCatalogStatus {
    /// When the catalogs were last fetched (ISO), per source.
    pub fetched_at: RecompCatalogFetchedAt,
    /// Entries usable on Windows.
    pub entries: u32,
    pub titles: u32,
    /// Library games with at least one recompilation.
    pub matched_games: u32,
    /// Recompilations a catalog check turned up in the last two weeks (the browser marks them new).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_entries: Option<u32>,
    /// A source could not be reached (cached copy in use).
    pub offline: Vec<String>,
    pub refreshing: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompSettingsView {
    pub catalog: RecompCatalogStatus,
    /// Where recompilations are installed.
    pub root: String,
    /// <Emulation folder>/Recompilations Saves: where the copies of every recompilation's saves live.
    pub saves_dir: String,
    pub rows: Vec<RecompRow>,
    /// Installs/updates running or queued.
    pub busy: Vec<RecompProgress>,
}

string_enum! {
    /// `RecompProgress.phase`.
    pub enum RecompProgressPhase {
        Queued => "queued",
        Checking => "checking",
        Downloading => "downloading",
        Verifying => "verifying",
        Extracting => "extracting",
        Installing => "installing",
        Done => "done",
        Failed => "failed",
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompProgress {
    pub id: String,
    pub phase: RecompProgressPhase,
    /// 0..1 while downloading.
    pub progress: Option<f64>,
    pub bytes: Option<u64>,
    pub total: Option<u64>,
    pub message: Option<String>,
    /// A download that could not be verified installs with this warning.
    pub warning: Option<String>,
}

/// One program (.exe) found in an install folder (the Recompilation page's Program picker).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompExecutable {
    /// As it would be stored: relative to the install folder (or the full path, for one outside it).
    pub path: String,
    /// Full path.
    pub full: String,
    /// Why it is probably not the game ("Uninstaller", "Crash reporter", "Setup program", ...); None = could be the
    /// game. Such programs are listed last, never left out.
    pub note: Option<String>,
    /// The program Play starts now.
    pub current: bool,
    /// PlayOut's own pick (what "Automatic" goes back to).
    pub auto: bool,
}

string_enum! {
    /// Who chose the program a recompilation starts: 'user' (on the Recompilation page), 'developer' (the release's
    /// recomplauncher.json names it) or 'auto' (PlayOut picked it from the files).
    pub enum RecompExecutableSource {
        User => "user",
        Developer => "developer",
        Auto => "auto",
    }
}

/// The program a recompilation starts, and the ones it could start instead (the Recompilation page).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompExecutables {
    pub id: String,
    /// The install folder.
    pub dir: String,
    /// The program started (as stored: relative to `dir`, or a full path outside it); None = none was found.
    pub current: Option<String>,
    /// Its full path.
    pub current_full: Option<String>,
    /// Who chose it: 'user' (on the Recompilation page), 'developer' (the release's recomplauncher.json names it) or
    /// 'auto' (PlayOut picked it from the files).
    pub source: RecompExecutableSource,
    /// PlayOut's own pick ("Automatic"), relative to `dir`.
    pub auto: Option<String>,
    /// The current program is outside the install folder.
    pub outside: bool,
    /// The chosen program is no longer there.
    pub missing: bool,
    /// Programs in the install folder, the most likely game first (programs that are not the game last).
    pub candidates: Vec<RecompExecutable>,
    /// More programs were found than are listed.
    pub truncated: bool,
}

string_enum! {
    /// Why UP started nothing, when the reason comes with a message only.
    pub enum RecompLaunchFailure {
        NotInstalled => "not-installed",
        Running => "running",
        Failed => "failed",
    }
}

/// The result of pressing UP when the recomp is installed.
///
/// On the wire it is the original's union on `ok` and `reason`: `{ ok: true, warning? }`,
/// `{ ok: false, reason: 'needs-files', needs }`, `{ ok: false, reason: 'save-conflict', conflict }`,
/// `{ ok: false, reason: 'choose-exe', recompId, executables }` and
/// `{ ok: false, reason: 'not-installed' | 'running' | 'failed', message }`.
#[derive(Debug, Clone, PartialEq)]
pub enum RecompLaunchResult {
    /// Started. `warning`: started, but something before it failed (a setup program's game could not be unpacked for
    /// it), in words for the player.
    Ok { warning: Option<String> },
    /// Game files are needed first: the page opens on them.
    NeedsFiles { needs: Vec<GameFileState> },
    /// The saves on this PC and their copy in the Emulation folder both changed: the user picks which to keep.
    SaveConflict { conflict: RecompCloudConflict },
    /// Which program starts the game is unclear (nobody chose it, the developer does not name it and several programs
    /// in the folder could be the game): nothing was started; the player picks one of `executables` (saved as theirs
    /// with set_recomp_executable) and UP starts again.
    ChooseExe {
        recomp_id: String,
        executables: RecompExecutables,
    },
    /// Not installed, already running, or the start failed: `message` says it in words.
    Failed {
        reason: RecompLaunchFailure,
        message: String,
    },
}

impl RecompLaunchResult {
    /// The original's `ok`.
    pub fn ok(&self) -> bool {
        matches!(self, Self::Ok { .. })
    }

    /// The original's `reason` (None when started).
    pub fn reason(&self) -> Option<&'static str> {
        match self {
            Self::Ok { .. } => None,
            Self::NeedsFiles { .. } => Some("needs-files"),
            Self::SaveConflict { .. } => Some("save-conflict"),
            Self::ChooseExe { .. } => Some("choose-exe"),
            Self::Failed { reason, .. } => Some(reason.as_str()),
        }
    }
}

impl Serialize for RecompLaunchResult {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let value = |v: Result<Value, serde_json::Error>| v.map_err(S::Error::custom);
        let mut map = Map::new();
        map.insert("ok".into(), Value::Bool(self.ok()));
        if let Some(reason) = self.reason() {
            map.insert("reason".into(), Value::String(reason.to_string()));
        }
        match self {
            Self::Ok { warning } => {
                if let Some(warning) = warning {
                    map.insert("warning".into(), Value::String(warning.clone()));
                }
            }
            Self::NeedsFiles { needs } => {
                map.insert("needs".into(), value(serde_json::to_value(needs))?);
            }
            Self::SaveConflict { conflict } => {
                map.insert("conflict".into(), value(serde_json::to_value(conflict))?);
            }
            Self::ChooseExe {
                recomp_id,
                executables,
            } => {
                map.insert("recompId".into(), Value::String(recomp_id.clone()));
                map.insert(
                    "executables".into(),
                    value(serde_json::to_value(executables))?,
                );
            }
            Self::Failed { message, .. } => {
                map.insert("message".into(), Value::String(message.clone()));
            }
        }
        map.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for RecompLaunchResult {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut map = Map::deserialize(deserializer)?;
        let ok = map
            .get("ok")
            .and_then(Value::as_bool)
            .ok_or_else(|| D::Error::missing_field("ok"))?;
        let mut take =
            |key: &'static str| map.remove(key).ok_or_else(|| D::Error::missing_field(key));
        if ok {
            let warning = match take("warning") {
                Ok(Value::String(warning)) => Some(warning),
                _ => None,
            };
            return Ok(Self::Ok { warning });
        }
        let reason = take("reason")?;
        let reason = reason
            .as_str()
            .ok_or_else(|| D::Error::custom("reason is not a string"))?;
        match reason {
            "needs-files" => Ok(Self::NeedsFiles {
                needs: serde_json::from_value(take("needs")?).map_err(D::Error::custom)?,
            }),
            "save-conflict" => Ok(Self::SaveConflict {
                conflict: serde_json::from_value(take("conflict")?).map_err(D::Error::custom)?,
            }),
            "choose-exe" => Ok(Self::ChooseExe {
                recomp_id: serde_json::from_value(take("recompId")?).map_err(D::Error::custom)?,
                executables: serde_json::from_value(take("executables")?)
                    .map_err(D::Error::custom)?,
            }),
            other => Ok(Self::Failed {
                reason: other.parse().map_err(D::Error::custom)?,
                message: serde_json::from_value(take("message")?).map_err(D::Error::custom)?,
            }),
        }
    }
}

/// Folder (in the Emulation folder) PlayOut keeps the copies of recompilation saves in.
pub const RECOMP_SAVES_FOLDER: &str = "Recompilations Saves";

/// Folder (in the cloud folder users chose before the copies moved to the Emulation folder) recompilation saves were
/// copied into; each recompilation's copy there is adopted once.
pub const OLD_RECOMP_CLOUD_FOLDER: &str = "PlayOut Recomp Saves";

string_enum! {
    /// How the recompilation browser sorts.
    pub enum RecompBrowseSort {
        Added => "added",
        Updated => "updated",
        Stars => "stars",
    }
}

string_enum! {
    /// `RecompBrowseEntry.not_sent`: 'off' while sending is off (Suggest my edits; it is sent once that is on),
    /// 'refused' when the metadata cloud refused it.
    pub enum RecompNotSent {
        Off => "off",
        Refused => "refused",
    }
}

/// One recompilation in the browser (Settings › Recompilations › Browse).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompBrowseEntry {
    pub id: String,
    /// The project's name ("Ship of Harkinian").
    pub name: String,
    /// Its repository, "owner/repo" as the project spells it ("HarbourMasters/Shipwright").
    pub repo: String,
    /// The game it recompiles, as this project's catalog entry names it (a grouped title may use another name).
    pub game: String,
    pub author: String,
    pub blurb: String,
    pub tags: Vec<RecompTag>,
    pub stars: Option<u64>,
    pub added_at: Option<String>,
    pub updated_at: Option<String>,
    pub latest_tag: Option<String>,
    pub download_bytes: Option<u64>,
    pub recommended: bool,
    pub archived: bool,
    pub repo_url: String,
    pub installed: bool,
    /// Showed up in a catalog check since PlayOut first read the catalogs on this PC, within the last two weeks.
    pub is_new: bool,
    /// Favourited in the browser (RecompManifest.favorites).
    pub favorite: bool,
    /// Its own library card (Add to library), or None when it has none.
    pub library_game_id: Option<String>,
    /// Added in the browser on this PC (RecompBrowser's Add), not in a catalog or PlayOut's list yet: how far it got
    /// (AddedRecompState). Absent for every other recompilation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added: Option<AddedRecompState>,
    /// Added here and waiting for the owner's approval (queued or suggested).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub awaiting: Option<bool>,
    /// Added here and not sent for approval: 'off' while sending is off (Suggest my edits; it is sent once that is
    /// on), 'refused' when the metadata cloud refused it (`refused_reason` says why). Absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_sent: Option<RecompNotSent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused_reason: Option<String>,
    /// Listed only because someone added it (this PC, or PlayOut's list after the owner approved it): no catalog
    /// virus-scanned its download, only GitHub's checksum is checked. The browser warns before installing it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unscanned: Option<bool>,
}

string_enum! {
    /// How far a recompilation added in the browser got: 'local' only on this PC (sending is off, or it was refused),
    /// 'queued' waiting to be sent, 'suggested' a pull request waits for the owner, 'published' the owner put it in
    /// PlayOut's list (it reaches every PlayOut once all.json carries it).
    pub enum AddedRecompState {
        Local => "local",
        Queued => "queued",
        Suggested => "suggested",
        Published => "published",
    }
}

/// A recompilation the user added in the browser (userData/recomp-added.json).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AddedRecomp {
    /// "github:<owner>/<repo>" lower case, the repository's name as GitHub spells it now.
    pub id: String,
    /// "<owner>/<repo>" as GitHub spells it.
    pub repo: String,
    pub game: String,
    /// PlayOut system id of the original console, or 'other'.
    pub system_id: String,
    /// The repository's description (one line, plain text).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blurb: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stars: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork: Option<bool>,
    pub added_at: String,
    pub state: AddedRecompState,
    /// The suggestion's pull request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_url: Option<String>,
    /// Why the metadata cloud refused it (state 'local'); absent when it was not refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused: Option<String>,
}

/// How sending an add went (the metadata cloud's submit_recomp): its state, the pull request, why it was refused; or
/// state None when there is nothing to note (a flush sent it meanwhile and told its listeners, or it was withdrawn).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompSendResult {
    pub state: Option<AddedRecompState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused: Option<String>,
}

/// A recompilation in PlayOut's own list (the metadata cloud's all.json `recomps`): added by someone and approved.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CloudRecomp {
    pub id: String,
    pub repo: String,
    pub repo_url: String,
    pub game: String,
    pub system_id: String,
    pub blurb: String,
    pub added_at: Option<String>,
}

/// What adding a recompilation sends (RecompBrowser's Add): the repository and what the user says of it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompAddInput {
    /// The repository's id from check_recomp_repo ("github:<owner>/<repo>").
    pub id: String,
    pub game: String,
    pub system_id: String,
}

string_enum! {
    /// Why a repository cannot be added (check_recomp_repo): mainRecomp.add.<reason>.
    pub enum RecompRepoRefusal {
        NotGithub => "notGithub",
        BadUrl => "badUrl",
        NotFound => "notFound",
        NoReleases => "noReleases",
        NoWindows => "noWindows",
        AlreadyListed => "alreadyListed",
        RateLimited => "rateLimited",
        Failed => "failed",
    }
}

/// `RecompRepoCheck` (ok): the Windows download of the newest release.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompRepoAsset {
    pub name: String,
    pub size: u64,
}

/// `RecompRepoCheck` (ok): a console to choose from.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompRepoConsole {
    pub id: String,
    pub name: String,
}

/// A repository that can be added (`RecompRepoCheck` with `ok: true`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompRepoCheckOk {
    pub id: String,
    /// "owner/repo" as GitHub spells it.
    pub repo: String,
    pub repo_url: String,
    pub description: String,
    pub stars: Option<u64>,
    pub license: Option<String>,
    pub archived: bool,
    pub fork: bool,
    /// The newest release with a Windows download, and that download.
    pub tag: String,
    pub asset: RecompRepoAsset,
    /// The game, guessed from the repository's name and description (the user may change it).
    pub game: String,
    /// Consoles to choose from (PlayOut system ids, with their names), 'other' last.
    pub consoles: Vec<RecompRepoConsole>,
}

/// A repository that cannot be added (`RecompRepoCheck` with `ok: false`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompRepoCheckRefused {
    pub reason: RecompRepoRefusal,
    /// In words, for the dialog.
    pub message: String,
    /// alreadyListed: the recompilation in the browser (Show it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub existing_id: Option<String>,
}

/// The result of checking a repository before it is added. On the wire it is the original's union on `ok`: the
/// variant's fields beside `ok: true` / `ok: false`.
#[derive(Debug, Clone, PartialEq)]
pub enum RecompRepoCheck {
    Ok(RecompRepoCheckOk),
    Refused(RecompRepoCheckRefused),
}

impl RecompRepoCheck {
    /// The original's `ok`.
    pub fn ok(&self) -> bool {
        matches!(self, Self::Ok(_))
    }
}

impl Serialize for RecompRepoCheck {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let fields = match self {
            Self::Ok(check) => serde_json::to_value(check),
            Self::Refused(refused) => serde_json::to_value(refused),
        }
        .map_err(S::Error::custom)?;
        let mut map = Map::new();
        map.insert("ok".into(), Value::Bool(self.ok()));
        if let Value::Object(fields) = fields {
            map.extend(fields);
        }
        map.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for RecompRepoCheck {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut map = Map::deserialize(deserializer)?;
        let ok = map
            .remove("ok")
            .and_then(|ok| ok.as_bool())
            .ok_or_else(|| D::Error::missing_field("ok"))?;
        let fields = Value::Object(map);
        if ok {
            serde_json::from_value(fields)
                .map(Self::Ok)
                .map_err(D::Error::custom)
        } else {
            serde_json::from_value(fields)
                .map(Self::Refused)
                .map_err(D::Error::custom)
        }
    }
}

/// One game in the browser, with every recompilation of it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompBrowseTitle {
    pub key: String,
    pub game: String,
    pub system_id: String,
    pub console: String,
    pub cover_url: Option<String>,
    /// Recommended first, then by stars.
    pub entries: Vec<RecompBrowseEntry>,
    /// Library games of this title (opening one shows its Recompilation page).
    pub game_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompBrowseView {
    pub catalog: RecompCatalogStatus,
    pub titles: Vec<RecompBrowseTitle>,
    /// Recompilations marked new.
    pub new_count: u32,
}

// --- Import (Settings › Recompilations › Import: main recomp/import.rs, import_run.rs) -------------------------------

string_enum! {
    /// The other launchers whose installed recompilations PlayOut can take over.
    pub enum RecompImportLauncher {
        Quiver => "quiver",
        Recomplauncher => "recomplauncher",
        Decompbuddy => "decompbuddy",
        /// PlayOut itself: a folder of an earlier PlayOut found in the Recompilations folder (recomp/adopt.rs).
        Playout => "playout",
    }
}

/// What PlayOut knows of an imported install (InstalledRecomp.imported).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompImportedFrom {
    pub from: RecompImportLauncher,
    /// When it was imported (ISO).
    pub at: String,
    /// The folder it was moved from.
    pub from_dir: String,
    /// The version the other launcher installed is a release PlayOut found. False: unknown, so the update check offers
    /// the project's newest release (an update then installs it over the folder, the player's files kept).
    pub version_known: bool,
}

/// A recompilation an import row may become.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompImportChoice {
    pub id: String,
    pub name: String,
    pub game: String,
    pub console: String,
    /// Installed in PlayOut already: the row cannot be imported as this one.
    pub installed: bool,
    /// The folder it would be moved to (<Recompilations>\<name> (<id>)); `target_taken` when something is there.
    pub target: String,
    pub target_taken: bool,
}

string_enum! {
    /// How an import row's `recomp_id` was found: 'repo' (the other launcher's record names the project),
    /// 'launcher-id' (RecompLauncher's own id for it), 'title' (only by name: the user confirms it), 'none' (pick one
    /// or skip).
    pub enum RecompImportMatch {
        Repo => "repo",
        LauncherId => "launcher-id",
        Title => "title",
        None => "none",
    }
}

/// One app folder found in the folders the user picked.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompImportItem {
    /// The folder (full path): the row's key.
    pub folder: String,
    /// Its name (the folder's own name, or the other launcher's name for it).
    pub name: String,
    pub launcher: RecompImportLauncher,
    /// Bytes on disk (None when it could not be measured).
    pub bytes: Option<u64>,
    /// How `recomp_id` was found: 'repo' (the other launcher's record names the project), 'launcher-id'
    /// (RecompLauncher's own id for it), 'title' (only by name: the user confirms it), 'none' (pick one or skip).
    #[serde(rename = "match")]
    pub match_: RecompImportMatch,
    /// PlayOut's pick (None: none; with several choices the user picks).
    pub recomp_id: Option<String>,
    /// The recompilations it may be (the pick first); empty when nothing matched.
    pub choices: Vec<RecompImportChoice>,
    /// The version the other launcher recorded (None: unknown).
    pub version: Option<String>,
    /// Why it cannot be imported at all (a running program, a folder in the way …); None: it can.
    pub blocked: Option<String>,
    /// Things to know (only the setup program is there, the game image is kept elsewhere …).
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompImportScan {
    /// The folders the user picked.
    pub picked: Vec<String>,
    pub items: Vec<RecompImportItem>,
    /// Folders looked at that no supported launcher made (or that hold nothing installed).
    pub ignored: u32,
    /// Every recompilation of the catalog, for a row nothing matched (sorted by name), with whether it is installed
    /// already and whether something is in the way at its folder (as RecompImportChoice).
    // PORT-NOTE: the TypeScript spells this element type out inline; it is field for field RecompImportChoice (its
    // own comment says so), so that type is used.
    pub catalog: Vec<RecompImportChoice>,
}

/// One folder to import as one recompilation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompImportRequest {
    pub folder: String,
    pub recomp_id: String,
}

string_enum! {
    /// `RecompImportProgress.phase`.
    pub enum RecompImportPhase {
        Checking => "checking",
        Moving => "moving",
        Copying => "copying",
        Verifying => "verifying",
        Switching => "switching",
        Cleaning => "cleaning",
        Done => "done",
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompImportProgress {
    /// 1-based number of the folder being moved, of `total`.
    pub index: u32,
    pub total: u32,
    pub folder: String,
    pub name: String,
    pub phase: RecompImportPhase,
    pub bytes_done: u64,
    pub bytes_total: Option<u64>,
}

/// `RecompImportResult.imported[]`: one folder that became a recompilation of PlayOut's.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompImported {
    pub folder: String,
    pub recomp_id: String,
    pub name: String,
    pub dir: String,
    /// Moved by one rename (same drive) rather than copied.
    pub renamed: bool,
    /// Files left in the old folder (changed during the copy, or could not be removed).
    pub left_in_old: u32,
    /// Links inside the folder that still point at the old folder: they could not be made again (a file link needs
    /// Developer Mode or administrator rights).
    pub links_not_fixed: u32,
    pub version_known: bool,
}

/// `RecompImportResult.failed[]`: one folder that could not be imported.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompImportFailure {
    pub folder: String,
    pub recomp_id: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompImportResult {
    pub imported: Vec<RecompImported>,
    pub failed: Vec<RecompImportFailure>,
    /// Cancel was pressed: these were not started (nothing of them moved).
    pub not_started: Vec<String>,
}
