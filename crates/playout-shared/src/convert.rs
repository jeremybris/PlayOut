//! Settings › Convert: the conversions PlayOut offers, per platform. Each pair is two formats with a direction; the
//! arrow flips it. The work is done by Game Format Converter (a separate GPL program PlayOut downloads on first use,
//! main/convert): a direction is the converter's `--to` targets run in order (two for a conversion it has no direct
//! route for, through a temporary file). Whether one file can take a direction is decided by the converter itself
//! (it reads the file), so a pair here only says what the platform's files usually allow. Some directions PlayOut runs
//! itself instead (`builtIn`): PS4 packages, and every Xbox / Xbox 360 direction (its Xbox image helper).

use std::collections::HashSet;
use std::fmt;
use std::str::FromStr;
use std::sync::LazyLock;

use indexmap::IndexMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use crate::i18n::Translate;
use crate::types::{Game, SystemDefinition};

/// A string-literal union: an enum that serializes as the original strings, with `as_str()` and `FromStr`.
macro_rules! string_enum {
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
                    other => Err(anyhow::anyhow!(concat!("unknown ", stringify!($name), ": {}"), other)),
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
                let value = String::deserialize(deserializer)?;
                value.parse().map_err(serde::de::Error::custom)
            }
        }
    };
}

string_enum! {
    /// The notes a direction can show under its pair. The text is in the language files
    /// (settingsConvert.notes.<id>), so a direction names a note by id; convert_tests checks that every id used here
    /// has an English text.
    pub enum ConvertNoteId {
        SingleTrack => "singleTrack",
        IsoUnchecked => "isoUnchecked",
        Popstarter => "popstarter",
        PlaylistPbp => "playlistPbp",
        CdOnlyBin => "cdOnlyBin",
        Cso2RealPsp => "cso2RealPsp",
        EncryptedDiscs => "encryptedDiscs",
        Ps3PackageWithUpdates => "ps3PackageWithUpdates",
        PsnFolderToPackage => "psnFolderToPackage",
        SplitImage => "splitImage",
        Ps4Package => "ps4Package",
        Ps5Package => "ps5Package",
        GdromChd => "gdromChd",
        WudUnchecked => "wudUnchecked",
        XboxTrim => "xboxTrim",
        WindowsNames => "windowsNames",
        XboxChd => "xboxChd",
        X360Xiso => "x360Xiso",
        ZarXenia => "zarXenia",
        ZarToIso => "zarToIso",
        GodPackage => "godPackage",
        N64ByteOrder => "n64ByteOrder",
        SnesHeaderOffSfc => "snesHeaderOffSfc",
        SnesHeaderOnFlash => "snesHeaderOnFlash",
        InterleavedToPlain => "interleavedToPlain",
        PlainToInterleaved => "plainToInterleaved",
        HeaderOff => "headerOff",
        HeaderOn => "headerOn",
        TrimPadding => "trimPadding",
        PadToFull => "padToFull",
        SwitchMerge => "switchMerge",
        SwitchSplit => "switchSplit",
        Experimental => "experimental",
        DecryptedForEmulators => "decryptedForEmulators",
        DecryptedOnly => "decryptedOnly",
    }
}

/// A direction's note in the caller's language. The key is built from the id (a typed union, so no other value
/// reaches it); convert_tests checks every id has its text in English.
pub fn convert_note_text(note: ConvertNoteId, t: &Translate) -> String {
    t(&format!("settingsConvert.notes.{}", note.as_str()), None)
}

/// A file name without its extension, less the ".xiso" a trimmed Xbox image keeps in front of it: "Halo (USA).xiso"
/// (of "Halo (USA).xiso.iso", what Trim Games and Convert make of "Halo (USA).iso") -> "Halo (USA)". Titles, matching
/// and metadata keys go by the game's name, never by the format its file is in.
pub fn without_xiso_suffix(stem: &str) -> String {
    const SUFFIX: &str = ".xiso";
    let cut = stem.len().saturating_sub(SUFFIX.len());
    // The suffix is ASCII: when the tail matches it, `cut` is a character boundary.
    let stripped = match stem.get(cut..) {
        Some(tail) if tail.eq_ignore_ascii_case(SUFFIX) => &stem[..cut],
        _ => stem,
    };
    if stripped.is_empty() {
        stem.to_string()
    } else {
        stripped.to_string()
    }
}

/// A format a pair converts from or to.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ConvertFormat {
    pub label: String,
    /// File extensions picked for it (lowercase, with the dot); empty for a folder format.
    pub exts: Vec<String>,
    /// The format is a folder (a game folder, an unpacked package): folders are picked instead of files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<bool>,
}

impl ConvertFormat {
    /// The format is a folder.
    pub fn is_folder(&self) -> bool {
        self.folder == Some(true)
    }
}

string_enum! {
    /// What a direction needs that is not part of PlayOut or the converter (the user's own keys, their emulator).
    pub enum ConvertNeed {
        /// Switch: prod.keys, for packages that carry a ticket (packages without one convert without it).
        SwitchKeys => "switchKeys",
        /// Wii: the Wii common key, or Dolphin (its DolphinTool).
        WiiKey => "wiiKey",
        /// PS3 packages unpacked: RPCS3, or the user's package key.
        Ps3Unpack => "ps3Unpack",
        /// PS3 packages made: the user's package key.
        Ps3PackKey => "ps3PackKey",
    }
}

string_enum! {
    /// A conversion PlayOut does itself, without Game Format Converter (ConvertDirection.builtIn).
    pub enum ConvertBuiltIn {
        Ps4pkg => "ps4pkg",
        Ps5pkg => "ps5pkg",
        Xbox => "xbox",
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ConvertDirection {
    /// Game Format Converter `--to` targets, run in order (each takes the previous one's result). A step may name
    /// alternatives, `a|b`: the next is tried when the converter says the file cannot become the one before (a CD
    /// with several tracks becomes `cue_single` where a one-track CD becomes `cue`).
    pub steps: Vec<String>,
    /// The converter does not check this result: the original is kept (not sent to the Recycle Bin).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unverified: Option<bool>,
    /// The picked files go to the converter together, so it combines a game with its updates and extra content (PS3
    /// packages, Switch packages) instead of converting each alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub together: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needs: Option<Vec<ConvertNeed>>,
    /// PlayOut does this conversion itself, without Game Format Converter (nothing is downloaded): `ps4pkg` unpacks a
    /// fake PS4 package into a game folder (main/convert/ps4-pkg), `steps` then unused; `ps5pkg` unpacks a fake PS5
    /// package into a game folder with PlayOut's PS5 package helper (resources\ps5pkg, on PS5PKGTool's extraction;
    /// ps5pkg-helper/), `steps` unused; `xbox` runs PlayOut's Xbox image helper (resources\xbox, on the XISOSharp and
    /// CHDSharp libraries; main/convert/xbox-helper), `steps[0]` naming its command (an XboxCommand).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub built_in: Option<ConvertBuiltIn>,
    /// The result has the original's extension (a DS ROM trimmed, a PC Engine ROM without its header): the converter
    /// names it "Game (trimmed).nds" beside the original, and once the original is in the Recycle Bin it takes the
    /// original's name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_name: Option<bool>,
    /// The picked folder holds an Xbox 360 Games on Demand package (an extension-less file with its .data folder
    /// beside it): each such package in it is converted (convert-service godPackagesIn).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub god_package: Option<bool>,
    /// Shown under the pair while this direction is chosen (its text: convert_note_text).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<ConvertNoteId>,
}

// The table's builders (the original spread an `extra` object into the direction).
impl ConvertDirection {
    fn with_note(mut self, note: ConvertNoteId) -> Self {
        self.note = Some(note);
        self
    }

    fn with_unverified(mut self) -> Self {
        self.unverified = Some(true);
        self
    }

    fn with_together(mut self) -> Self {
        self.together = Some(true);
        self
    }

    fn with_needs(mut self, needs: &[ConvertNeed]) -> Self {
        self.needs = Some(needs.to_vec());
        self
    }

    fn with_built_in(mut self, built_in: ConvertBuiltIn) -> Self {
        self.built_in = Some(built_in);
        self
    }

    fn with_keep_name(mut self) -> Self {
        self.keep_name = Some(true);
        self
    }

    fn with_god_package(mut self) -> Self {
        self.god_package = Some(true);
        self
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ConvertPair {
    pub id: String,
    pub left: ConvertFormat,
    pub right: ConvertFormat,
    /// Left to right.
    pub forward: ConvertDirection,
    /// Right to left; absent: the conversion only goes one way (the arrow does not flip).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backward: Option<ConvertDirection>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ConvertPlatform {
    /// ES-DE system id (the ROM folder's name), or an id of its own for a platform PlayOut does not emulate.
    pub id: String,
    pub label: String,
    /// Its maker, for its badge while the system list is not at hand (its system's own manufacturer comes first).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manufacturer: Option<String>,
    pub pairs: Vec<ConvertPair>,
}

string_enum! {
    /// The Xbox image helper's conversion commands (xbox-helper/README.md).
    pub enum XboxCommand {
        Trim => "trim",
        Extract => "extract",
        Pack => "pack",
        Zar => "zar",
        Chd => "chd",
        Toiso => "toiso",
    }
}

fn f(label: &str, exts: &[&str]) -> ConvertFormat {
    ConvertFormat {
        label: label.to_string(),
        exts: exts.iter().map(|e| e.to_string()).collect(),
        folder: None,
    }
}

fn folder(label: &str) -> ConvertFormat {
    ConvertFormat {
        label: label.to_string(),
        exts: Vec::new(),
        folder: Some(true),
    }
}

fn to(step: &str) -> ConvertDirection {
    to_steps(&[step])
}

fn to_steps(steps: &[&str]) -> ConvertDirection {
    ConvertDirection {
        steps: steps.iter().map(|s| s.to_string()).collect(),
        ..ConvertDirection::default()
    }
}

/// A direction run by PlayOut's Xbox image helper: every result is checked file by file before the original goes.
fn xbox(command: XboxCommand, note: Option<ConvertNoteId>) -> ConvertDirection {
    let direction = to(command.as_str()).with_built_in(ConvertBuiltIn::Xbox);
    match note {
        Some(note) => direction.with_note(note),
        None => direction,
    }
}

fn pair(
    id: &str,
    left: ConvertFormat,
    right: ConvertFormat,
    forward: ConvertDirection,
    backward: Option<ConvertDirection>,
) -> ConvertPair {
    ConvertPair {
        id: id.to_string(),
        left,
        right,
        forward,
        backward,
    }
}

fn platform(
    id: &str,
    label: &str,
    manufacturer: Option<&str>,
    pairs: Vec<ConvertPair>,
) -> ConvertPlatform {
    ConvertPlatform {
        id: id.to_string(),
        label: label.to_string(),
        manufacturer: manufacturer.map(str::to_string),
        pairs,
    }
}

fn cue() -> ConvertFormat {
    f("CUE/BIN", &[".cue"])
}
fn chd() -> ConvertFormat {
    f("CHD", &[".chd"])
}
fn iso() -> ConvertFormat {
    f("ISO", &[".iso"])
}
fn pbp() -> ConvertFormat {
    f("PBP", &[".pbp"])
}
fn ecm() -> ConvertFormat {
    f("ECM", &[".ecm"])
}
fn cso() -> ConvertFormat {
    f("CSO", &[".cso"])
}
fn zso() -> ConvertFormat {
    f("ZSO", &[".zso"])
}
/// Other CD images the converter reads (Alcohol 120%, Nero, CloneCD, cdrdao).
fn cd_images() -> ConvertFormat {
    f("MDS/NRG/CCD/TOC", &[".mds", ".nrg", ".ccd", ".toc"])
}
/// Nintendo 64's usual byte order (big-endian).
fn z64() -> ConvertFormat {
    f("Z64 (big-endian)", &[".z64"])
}
const N64_NOTE: ConvertNoteId = ConvertNoteId::N64ByteOrder;
/// CHD to CUE/BIN: `cue` for a one-track CD, `cue_single` (one BIN) for a CD with audio tracks.
const TO_CUE: &str = "cue|cue_single";

/// CUE/BIN ↔ CHD and CUE/BIN ↔ ECM: what every CD system shares.
fn cd_pairs(prefix: &str) -> Vec<ConvertPair> {
    vec![
        pair(
            &format!("{prefix}-cue-chd"),
            cue(),
            chd(),
            to("chd"),
            Some(to(TO_CUE)),
        ),
        pair(
            &format!("{prefix}-cue-ecm"),
            cue(),
            ecm(),
            to("ecm").with_note(ConvertNoteId::SingleTrack),
            Some(to("cue")),
        ),
        pair(
            &format!("{prefix}-img-chd"),
            cd_images(),
            chd(),
            to("chd"),
            None,
        ),
        pair(
            &format!("{prefix}-img-cue"),
            cd_images(),
            cue(),
            to("cue"),
            None,
        ),
    ]
}

/// ISO ↔ the GameCube and Wii formats.
fn dolphin_pairs(prefix: &str, wii: bool) -> Vec<ConvertPair> {
    let needs: Option<Vec<ConvertNeed>> = if wii {
        Some(vec![ConvertNeed::WiiKey])
    } else {
        None
    };
    let make = |id: &str, right: ConvertFormat, target: &str, keyed: bool| -> ConvertPair {
        let forward = match (&needs, keyed) {
            (Some(needs), true) => to(target).with_needs(needs),
            _ => to(target),
        };
        pair(
            &format!("{prefix}-iso-{id}"),
            f("ISO", &[".iso", ".gcm"]),
            right,
            forward,
            Some(
                to("iso")
                    .with_unverified()
                    .with_note(ConvertNoteId::IsoUnchecked),
            ),
        )
    };
    let mut pairs = vec![
        make("rvz", f("RVZ", &[".rvz"]), "rvz", true),
        make("wia", f("WIA", &[".wia"]), "wia", true),
    ];
    if wii {
        pairs.push(make("wbfs", f("WBFS", &[".wbfs"]), "wbfs", true));
    }
    pairs.push(make("gcz", f("GCZ", &[".gcz"]), "gcz", false));
    pairs.push(make("ciso", f("CISO", &[".ciso"]), "ciso", false));
    pairs
}

/// `a.localeCompare(b, 'en', { numeric: true })`, the order of the platform labels.
pub(crate) use crate::collation::locale_compare_en_numeric as locale_compare_numeric;

/// The platforms, in alphabetical order (as Settings › Convert lists them).
pub static CONVERT_PLATFORMS: LazyLock<Vec<ConvertPlatform>> = LazyLock::new(|| {
    use ConvertNoteId as Note;
    let mut platforms = vec![
        platform("psx", "PlayStation", None, {
            let mut pairs = cd_pairs("psx");
            pairs.extend([
                pair("psx-cue-pbp", cue(), pbp(), to("pbp"), Some(to("cue"))),
                pair("psx-chd-pbp", chd(), pbp(), to("pbp"), Some(to("chd"))),
                pair("psx-iso-pbp", iso(), pbp(), to("pbp"), None),
                pair(
                    "psx-cue-vcd",
                    cue(),
                    f("VCD (POPStarter)", &[".vcd"]),
                    to("vcd").with_note(Note::Popstarter),
                    Some(to("cue")),
                ),
                pair(
                    "psx-m3u-pbp",
                    f("M3U (multi-disc CHD)", &[".m3u"]),
                    pbp(),
                    to("pbp").with_note(Note::PlaylistPbp),
                    None,
                ),
            ]);
            pairs
        }),
        platform(
            "ps2",
            "PlayStation 2",
            None,
            vec![
                pair("ps2-iso-chd", iso(), chd(), to("chd"), Some(to("iso"))),
                pair(
                    "ps2-iso-bin",
                    iso(),
                    cue(),
                    to_steps(&["chd", TO_CUE]).with_note(Note::CdOnlyBin),
                    Some(to("iso")),
                ),
                pair("ps2-cue-chd", cue(), chd(), to("chd"), Some(to(TO_CUE))),
                pair("ps2-iso-cso", iso(), cso(), to("cso"), Some(to("iso"))),
                pair("ps2-iso-zso", iso(), zso(), to("zso"), Some(to("iso"))),
                pair("ps2-cso-chd", cso(), chd(), to("chd"), Some(to("cso"))),
                pair("ps2-zso-chd", zso(), chd(), to("chd"), Some(to("zso"))),
            ],
        ),
        platform(
            "psp",
            "PlayStation Portable",
            None,
            vec![
                pair("psp-iso-cso", iso(), cso(), to("cso"), Some(to("iso"))),
                pair("psp-iso-zso", iso(), zso(), to("zso"), Some(to("iso"))),
                pair(
                    "psp-iso-cso2",
                    iso(),
                    f("CSO v2", &[".cso"]),
                    to("cso2").with_note(Note::Cso2RealPsp),
                    Some(to("iso")),
                ),
                pair("psp-iso-chd", iso(), chd(), to("chd"), Some(to("iso"))),
                pair("psp-cso-chd", cso(), chd(), to("chd"), Some(to("cso"))),
                pair("psp-zso-chd", zso(), chd(), to("chd"), Some(to("zso"))),
            ],
        ),
        platform(
            "ps3",
            "PlayStation 3",
            None,
            vec![
                pair(
                    "ps3-folder-iso",
                    folder("JB Folder"),
                    iso(),
                    to("iso"),
                    Some(to("folder").with_note(Note::EncryptedDiscs)),
                ),
                pair(
                    "ps3-pkg-folder",
                    f("PKG", &[".pkg"]),
                    folder("Unpacked"),
                    to("folder")
                        .with_needs(&[ConvertNeed::Ps3Unpack])
                        .with_together()
                        .with_note(Note::Ps3PackageWithUpdates),
                    Some(
                        to("pkg")
                            .with_needs(&[ConvertNeed::Ps3PackKey])
                            .with_note(Note::PsnFolderToPackage),
                    ),
                ),
                pair("ps3-iso-chd", iso(), chd(), to("chd"), Some(to("iso"))),
                pair(
                    "ps3-split-iso",
                    f("Split ISO (.iso.0)", &[".0", ".66600"]),
                    iso(),
                    to("iso").with_note(Note::SplitImage),
                    None,
                ),
                pair(
                    "ps3-split-chd",
                    f("Split ISO (.iso.0)", &[".0", ".66600"]),
                    chd(),
                    to("chd"),
                    None,
                ),
            ],
        ),
        platform(
            "ps4",
            "PlayStation 4",
            None,
            vec![pair(
                "ps4-pkg-folder",
                f("PKG", &[".pkg"]),
                folder("Game Folder"),
                to("folder")
                    .with_built_in(ConvertBuiltIn::Ps4pkg)
                    .with_unverified()
                    .with_note(Note::Ps4Package),
                None,
            )],
        ),
        platform(
            "ps5",
            "PlayStation 5",
            None,
            vec![pair(
                "ps5-pkg-folder",
                f("PKG", &[".pkg"]),
                folder("Game Folder"),
                to("folder")
                    .with_built_in(ConvertBuiltIn::Ps5pkg)
                    .with_unverified()
                    .with_note(Note::Ps5Package),
                None,
            )],
        ),
        platform(
            "dreamcast",
            "Dreamcast",
            None,
            vec![
                pair(
                    "dc-gdi-chd",
                    f("GDI", &[".gdi"]),
                    chd(),
                    to("chd"),
                    Some(to("gdi")),
                ),
                pair(
                    "dc-cdi-chd",
                    f("CDI", &[".cdi"]),
                    chd(),
                    to("chd"),
                    Some(to("cdi")),
                ),
                pair(
                    "dc-cdi-cue",
                    f("CDI", &[".cdi"]),
                    cue(),
                    to("cue"),
                    Some(to("cdi")),
                ),
                pair(
                    "dc-cue-chd",
                    cue(),
                    chd(),
                    to("chd"),
                    Some(to(TO_CUE).with_note(Note::GdromChd)),
                ),
            ],
        ),
        platform("saturn", "Saturn", None, cd_pairs("saturn")),
        platform("segacd", "Sega CD / Mega-CD", None, cd_pairs("segacd")),
        platform("pcenginecd", "PC Engine CD", None, cd_pairs("pcenginecd")),
        platform("neogeocd", "Neo Geo CD", None, cd_pairs("neogeocd")),
        platform("3do", "3DO", None, cd_pairs("3do")),
        platform("cdimono1", "Philips CD-i", None, cd_pairs("cdimono1")),
        platform("pcfx", "PC-FX", None, cd_pairs("pcfx")),
        platform("amigacd32", "Amiga CD32", None, cd_pairs("amigacd32")),
        platform("gc", "GameCube", None, dolphin_pairs("gc", false)),
        platform("wii", "Wii", None, dolphin_pairs("wii", true)),
        platform(
            "wiiu",
            "Wii U",
            None,
            vec![pair(
                "wiiu-wud-wux",
                f("WUD", &[".wud"]),
                f("WUX", &[".wux"]),
                to("wux"),
                Some(to("wud").with_unverified().with_note(Note::WudUnchecked)),
            )],
        ),
        platform(
            "xbox",
            "Xbox",
            None,
            vec![
                pair(
                    "xbox-iso-xiso",
                    f("ISO (full dump)", &[".iso"]),
                    f("XISO (trimmed)", &[".iso"]),
                    xbox(XboxCommand::Trim, Some(Note::XboxTrim)),
                    None,
                ),
                pair(
                    "xbox-iso-folder",
                    iso(),
                    folder("Game Folder"),
                    xbox(XboxCommand::Extract, Some(Note::WindowsNames)),
                    Some(xbox(XboxCommand::Pack, None)),
                ),
                pair(
                    "xbox-iso-chd",
                    iso(),
                    chd(),
                    xbox(XboxCommand::Chd, Some(Note::XboxChd)),
                    Some(xbox(XboxCommand::Toiso, None)),
                ),
            ],
        ),
        platform(
            "xbox360",
            "Xbox 360",
            None,
            vec![
                pair(
                    "x360-iso-xiso",
                    f("ISO (full dump)", &[".iso"]),
                    f("XISO (trimmed)", &[".iso"]),
                    xbox(XboxCommand::Trim, Some(Note::X360Xiso)),
                    None,
                ),
                pair(
                    "x360-iso-zar",
                    iso(),
                    f("ZAR", &[".zar"]),
                    xbox(XboxCommand::Zar, Some(Note::ZarXenia)),
                    Some(xbox(XboxCommand::Toiso, Some(Note::ZarToIso))),
                ),
                pair(
                    "x360-iso-folder",
                    iso(),
                    folder("Game Folder"),
                    xbox(XboxCommand::Extract, Some(Note::WindowsNames)),
                    Some(xbox(XboxCommand::Pack, None)),
                ),
                pair(
                    "x360-folder-zar",
                    folder("Game Folder"),
                    f("ZAR", &[".zar"]),
                    xbox(XboxCommand::Zar, None),
                    Some(xbox(XboxCommand::Extract, None)),
                ),
                pair(
                    "x360-god-iso",
                    folder("Games on Demand"),
                    iso(),
                    to("god_iso")
                        .with_god_package()
                        .with_unverified()
                        .with_note(Note::GodPackage),
                    None,
                ),
                pair(
                    "x360-iso-chd",
                    iso(),
                    chd(),
                    xbox(XboxCommand::Chd, Some(Note::XboxChd)),
                    Some(xbox(XboxCommand::Toiso, None)),
                ),
            ],
        ),
        platform(
            "n64",
            "Nintendo 64",
            None,
            vec![
                pair(
                    "n64-z64-v64",
                    z64(),
                    f("V64 (byte-swapped)", &[".v64"]),
                    to("n64_v64").with_note(N64_NOTE),
                    Some(to("n64_z64").with_note(N64_NOTE)),
                ),
                pair(
                    "n64-z64-n64",
                    z64(),
                    f("N64 (little-endian)", &[".n64"]),
                    to("n64_n64").with_note(N64_NOTE),
                    Some(to("n64_z64").with_note(N64_NOTE)),
                ),
            ],
        ),
        platform(
            "snes",
            "Super Nintendo",
            None,
            vec![pair(
                "snes-smc-sfc",
                f("SMC (copier header)", &[".smc", ".swc", ".fig"]),
                f("SFC", &[".sfc"]),
                to("snes_strip").with_note(Note::SnesHeaderOffSfc),
                Some(to("snes_add").with_note(Note::SnesHeaderOnFlash)),
            )],
        ),
        platform(
            "megadrive",
            "Mega Drive / Genesis",
            Some("Sega"),
            vec![pair(
                "md-smd-md",
                f("SMD (interleaved)", &[".smd"]),
                f("MD", &[".md", ".gen", ".bin"]),
                to("md_normal").with_note(Note::InterleavedToPlain),
                Some(to("md_smd").with_note(Note::PlainToInterleaved)),
            )],
        ),
        platform(
            "pcengine",
            "PC Engine / TurboGrafx-16",
            Some("NEC"),
            vec![pair(
                "pce-header",
                f("PCE (copier header)", &[".pce", ".sgx"]),
                f("PCE", &[".pce", ".sgx"]),
                to("pce_strip").with_keep_name().with_note(Note::HeaderOff),
                Some(to("pce_add").with_keep_name().with_note(Note::HeaderOn)),
            )],
        ),
        platform(
            "nds",
            "Nintendo DS",
            None,
            vec![pair(
                "nds-full-trimmed",
                f("NDS (full size)", &[".nds", ".dsi"]),
                f("NDS (trimmed)", &[".nds", ".dsi"]),
                to("nds_trim").with_keep_name().with_note(Note::TrimPadding),
                Some(to("nds_untrim").with_keep_name().with_note(Note::PadToFull)),
            )],
        ),
        platform(
            "switch",
            "Nintendo Switch",
            None,
            vec![
                pair(
                    "switch-nsp-xci",
                    f("NSP", &[".nsp"]),
                    f("XCI", &[".xci"]),
                    to("xci")
                        .with_needs(&[ConvertNeed::SwitchKeys])
                        .with_together()
                        .with_note(Note::SwitchMerge),
                    Some(to("nsp")),
                ),
                pair(
                    "switch-nsp-split",
                    f("NSP (bundle)", &[".nsp", ".xci"]),
                    f("Separate NSPs", &[".nsp"]),
                    to("split").with_together().with_note(Note::SwitchSplit),
                    None,
                ),
            ],
        ),
        platform(
            "switch2",
            "Nintendo Switch 2",
            Some("Nintendo"),
            vec![pair(
                "switch2-folder-nup",
                folder("Game Folder"),
                f("NUP", &[".nup"]),
                to("nup").with_note(Note::Experimental),
                Some(to("folder")),
            )],
        ),
        platform(
            "n3ds",
            "Nintendo 3DS",
            None,
            vec![
                pair(
                    "3ds-cci-zcci",
                    f("3DS", &[".3ds", ".cci"]),
                    f("ZCCI", &[".zcci"]),
                    to("z3ds"),
                    Some(to("unz3ds")),
                ),
                pair(
                    "3ds-cxi-zcxi",
                    f("CXI", &[".cxi"]),
                    f("ZCXI", &[".zcxi"]),
                    to("z3ds"),
                    Some(to("unz3ds")),
                ),
                pair(
                    "3ds-3dsx-z3dsx",
                    f("3DSX", &[".3dsx"]),
                    f("Z3DSX", &[".z3dsx"]),
                    to("z3ds"),
                    Some(to("unz3ds")),
                ),
                pair(
                    "3ds-cci-cia",
                    f("3DS", &[".3ds", ".cci"]),
                    f("CIA", &[".cia"]),
                    to("cia").with_note(Note::DecryptedForEmulators),
                    Some(to("cci").with_note(Note::DecryptedOnly)),
                ),
            ],
        ),
    ];
    // Array.prototype.sort is stable, and so is sort_by.
    platforms.sort_by(|a, b| locale_compare_numeric(&a.label, &b.label));
    platforms
});

pub fn convert_platform(id: &str) -> Option<&'static ConvertPlatform> {
    CONVERT_PLATFORMS.iter().find(|p| p.id == id)
}

pub fn convert_pair(platform_id: &str, pair_id: &str) -> Option<&'static ConvertPair> {
    convert_platform(platform_id)?
        .pairs
        .iter()
        .find(|p| p.id == pair_id)
}

/// The formats a direction goes from and to (direction_formats's result).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DirectionFormats<'a> {
    pub from: &'a ConvertFormat,
    pub to: &'a ConvertFormat,
    pub direction: &'a ConvertDirection,
}

/// The formats a direction goes from and to.
pub fn direction_formats(pair: &ConvertPair, reversed: bool) -> Option<DirectionFormats<'_>> {
    if !reversed {
        return Some(DirectionFormats {
            from: &pair.left,
            to: &pair.right,
            direction: &pair.forward,
        });
    }
    pair.backward.as_ref().map(|backward| DirectionFormats {
        from: &pair.right,
        to: &pair.left,
        direction: backward,
    })
}

/// A request to convert: the files (or folders) of one format, the platform's pair and its direction.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ConvertRequest {
    pub platform_id: String,
    pub pair_id: String,
    /// Right to left.
    pub reversed: bool,
    pub paths: Vec<String>,
}

/// A conversion direction without its files (`Omit<ConvertRequest, 'paths'>`): what `checkConvert` and
/// `chooseConvertPaths` take.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ConvertDirectionRequest {
    pub platform_id: String,
    pub pair_id: String,
    /// Right to left.
    pub reversed: bool,
}

impl ConvertDirectionRequest {
    /// The request to convert `paths` in this direction.
    pub fn with_paths(&self, paths: Vec<String>) -> ConvertRequest {
        ConvertRequest {
            platform_id: self.platform_id.clone(),
            pair_id: self.pair_id.clone(),
            reversed: self.reversed,
            paths,
        }
    }
}

impl From<&ConvertRequest> for ConvertDirectionRequest {
    fn from(request: &ConvertRequest) -> Self {
        ConvertDirectionRequest {
            platform_id: request.platform_id.clone(),
            pair_id: request.pair_id.clone(),
            reversed: request.reversed,
        }
    }
}

/// Something a direction needs that this PC lacks, and where it goes.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ConvertMissing {
    pub need: ConvertNeed,
    /// One sentence naming what is missing and why.
    pub message: String,
    /// Where to put it so it is found (an absolute path in the Emulation folder).
    pub place: String,
    /// Without it the conversion cannot run (false: only some files need it).
    pub blocking: bool,
}

string_enum! {
    pub enum ConvertItemState {
        Queued => "queued",
        Running => "running",
        Done => "done",
        Failed => "failed",
        Skipped => "skipped",
        Stopped => "stopped",
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ConvertItem {
    pub path: String,
    pub state: ConvertItemState,
    /// The converter's own words: the result ("→ Game.chd") or why it failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// What was made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    /// How far along the running item is, 0-1, when the work reports it (a PS4 package being unpacked).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<f64>,
}

/// The downloaded converter (ConvertStatus.tool).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ConvertTool {
    pub version: String,
}

/// The converter's download (ConvertStatus.downloading).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ConvertDownloading {
    /// 0-1 when the size is known.
    pub fraction: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ConvertStatus {
    /// The converter (Game Format Converter) is downloaded: its version, else null.
    pub tool: Option<ConvertTool>,
    /// Downloading the converter (first use), 0-1 when the size is known.
    pub downloading: Option<ConvertDownloading>,
    pub running: bool,
    pub items: Vec<ConvertItem>,
    /// The run's own failure (the converter could not be downloaded or started).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// One conversion a ROM game's own file can take (the game page's Play menu › Convert).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GameConversion {
    pub platform_id: String,
    pub pair_id: String,
    /// Right to left.
    pub reversed: bool,
    pub from: ConvertFormat,
    pub to: ConvertFormat,
    /// The file or folder that is converted: the ROM, or the game's folder (a PS4 dump, an unpacked game).
    pub path: String,
    /// The game's system plays the result (it lists the result's format; a folder result counts, the game file in it
    /// is found), so the game stays playable in the library afterwards. False for a result it does not play (an Xbox
    /// 360 ISO to CHD): the game then has no playable file, and the original is in the Recycle Bin.
    pub playable: bool,
}

/// What conversions_for_game needs to know of the game's system (a SystemDefinition).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GameConversionSystem {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform_key: Option<String>,
    pub extensions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir_extensions: Option<Vec<String>>,
}

impl From<&SystemDefinition> for GameConversionSystem {
    fn from(system: &SystemDefinition) -> Self {
        GameConversionSystem {
            id: system.id.clone(),
            platform_key: Some(system.platform_key.clone()),
            extensions: system.extensions.clone(),
            dir_extensions: system.dir_extensions.clone(),
        }
    }
}

/// What conversions_for_game needs to know of the game (the original's inline parameter type: a Game or a
/// LibraryGame fits it).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GameConversionGame {
    pub source: String,
    pub platform_id: String,
    pub installed: bool,
    pub rom_path: Option<String>,
    /// The game's disc image went to the Recycle Bin for its recompilation (Game.romRemoved is set).
    pub rom_removed: bool,
    /// A paired host's game (Game.remote is set).
    pub remote: bool,
    /// Provider-specific extras (`gameFolder`, `directory`, `ps3Kind`, `ps3Hdd` are read).
    pub extra: Option<IndexMap<String, Value>>,
}

impl From<&Game> for GameConversionGame {
    fn from(game: &Game) -> Self {
        let extra = game.extra.clone();
        GameConversionGame {
            source: game.source.as_str().to_string(),
            platform_id: game.platform_id.clone(),
            installed: game.installed,
            rom_path: game.rom_path.clone(),
            rom_removed: game.rom_removed.is_some(),
            remote: game.remote.is_some(),
            extra,
        }
    }
}

/// Platforms whose ROM scan lists an unpacked game folder as one game (rom-scanner: a PS3 JB / PSN folder; an Xbox,
/// Xbox 360, PS4 or PS5 folder through its default.xbe, default.xex or eboot.bin). A folder made for any other system
/// is not a game there.
const FOLDER_GAME_PLATFORMS: [&str; 5] = ["ps3", "ps4", "ps5", "xbox", "xbox360"];

/// System ids of ES-DE's regional / alternative folders whose games convert as another platform's.
const CONVERT_ALIASES: [(&str, &str); 7] = [
    ("megacd", "segacd"),
    ("megacdjp", "segacd"),
    ("saturnjp", "saturn"),
    ("tg-cd", "pcenginecd"),
    ("neogeocdjp", "neogeocd"),
    ("genesis", "megadrive"),
    ("megadrivejp", "megadrive"),
];

fn convert_alias(system_id: &str) -> Option<&'static str> {
    CONVERT_ALIASES
        .iter()
        .find(|(from, _)| *from == system_id)
        .map(|(_, to)| *to)
}

/// A file name's last extension, lower case, with its dot ('' when it has none).
fn last_extension(path: &str) -> String {
    let name = path.rsplit(['\\', '/']).next().unwrap_or("");
    match name.rfind('.') {
        Some(dot) if dot > 0 => name[dot..].to_lowercase(),
        _ => String::new(),
    }
}

/// `/\.xiso\.iso$/i`.
fn is_trimmed_image(path: &str) -> bool {
    const SUFFIX: &str = ".xiso.iso";
    path.len() >= SUFFIX.len()
        && path
            .get(path.len() - SUFFIX.len()..)
            .is_some_and(|tail| tail.eq_ignore_ascii_case(SUFFIX))
}

/// The conversions a ROM game's own file can take, for its page's Play menu:
/// - its platform's pairs only (an Xbox 360 game gets Xbox 360 conversions; Mega-CD, Japanese Saturn, TurboGrafx-CD
///   and Neo Geo CD JP games convert as Sega CD, Saturn, PC Engine CD and Neo Geo CD);
/// - in each direction whose "from" format is the game's (its file's extension; a folder format for a game that is a
///   folder: a PS4 dump, an unpacked game; a PS3 disc folder (PS3_GAME) and a PSN folder each only their own);
/// - every such direction, each saying whether the game's system plays its result (`playable`: convert-service moves
///   the game's record onto it, or onto the game file in an extracted folder);
/// - one entry per result format (PSP CSO and CSO v2 both read back to ISO: the first), and no trim for an image
///   already trimmed (`.xiso.iso`).
/// None without the system (not known yet), and for a game that is not a ROM on this PC (a host's game, one not
/// installed, one whose disc image went to the Recycle Bin for its recompilation).
pub fn conversions_for_game(
    game: &GameConversionGame,
    system: Option<&GameConversionSystem>,
) -> Vec<GameConversion> {
    let Some(system) = system else {
        return Vec::new();
    };
    let rom_path = match game.rom_path.as_deref() {
        Some(path) if !path.is_empty() => path,
        _ => return Vec::new(),
    };
    if game.source != "rom" || !game.installed || game.rom_removed || game.remote {
        return Vec::new();
    }
    let platform = convert_platform(&system.id)
        .or_else(|| convert_platform(convert_alias(&system.id).unwrap_or("")))
        .or_else(|| {
            system
                .platform_key
                .as_deref()
                .filter(|key| !key.is_empty())
                .and_then(convert_platform)
        });
    let Some(platform) = platform else {
        return Vec::new();
    };
    let listed: HashSet<String> = system
        .extensions
        .iter()
        .chain(system.dir_extensions.iter().flatten())
        .map(|e| e.to_lowercase())
        .collect();
    let extra = |key: &str| game.extra.as_ref().and_then(|extra| extra.get(key));
    // A game installed in RPCS3's hard drive: RPCS3 plays it from there, and only from there.
    if extra("ps3Hdd") == Some(&Value::Bool(true)) {
        return Vec::new();
    }
    let game_folder: Option<&str> = extra("gameFolder").and_then(Value::as_str);
    // `!!gameFolder`: an empty string does not make the game a folder (it is still the path, as `??` keeps it).
    let is_folder = game_folder.is_some_and(|folder| !folder.is_empty())
        || extra("directory") == Some(&Value::Bool(true));
    let ps3_kind = extra("ps3Kind").and_then(Value::as_str);
    let folder_games = [Some(system.id.as_str()), system.platform_key.as_deref()]
        .into_iter()
        .flatten()
        .any(|key| !key.is_empty() && FOLDER_GAME_PLATFORMS.contains(&key));
    let path = game_folder.unwrap_or(rom_path);
    let ext = if is_folder {
        String::new()
    } else {
        last_extension(rom_path)
    };
    let trimmed = is_trimmed_image(rom_path);
    let mut out: Vec<GameConversion> = Vec::new();
    for pair in &platform.pairs {
        for reversed in [false, true] {
            let Some(formats) = direction_formats(pair, reversed) else {
                continue;
            };
            let DirectionFormats {
                from,
                to,
                direction,
            } = formats;
            let skip = if is_folder {
                !from.is_folder()
            } else {
                from.is_folder() || !from.exts.contains(&ext)
            };
            if skip {
                continue;
            }
            // A PS3 folder is a disc (PS3_GAME: it becomes an ISO) or a PSN game (it becomes a package), never both.
            if pair.id == "ps3-folder-iso" && !reversed && ps3_kind != Some("disc") {
                continue;
            }
            if pair.id == "ps3-pkg-folder" && reversed && ps3_kind != Some("psn") {
                continue;
            }
            if trimmed
                && direction.built_in == Some(ConvertBuiltIn::Xbox)
                && direction.steps.first().map(String::as_str) == Some("trim")
            {
                continue;
            }
            // A Games on Demand package is not a library game (an Xbox 360 game folder is an extracted disc).
            if direction.god_package == Some(true) {
                continue;
            }
            let keeps_original = direction.unverified == Some(true)
                || direction.built_in == Some(ConvertBuiltIn::Ps4pkg)
                || direction.built_in == Some(ConvertBuiltIn::Ps5pkg);
            let playable = keeps_original
                || if to.is_folder() {
                    folder_games
                } else {
                    to.exts.iter().any(|e| listed.contains(e))
                };
            if out.iter().any(|c| c.to.label == to.label) {
                continue;
            }
            out.push(GameConversion {
                platform_id: platform.id.clone(),
                pair_id: pair.id.clone(),
                reversed,
                from: from.clone(),
                to: to.clone(),
                path: path.to_string(),
                playable,
            });
        }
    }
    out
}
