// Box art for ROM games without any account or API key: the libretro thumbnail collection, which names its images
// after No-Intro / Redump game names, the names ROM files usually carry. It is read from its home on GitHub
// (github.com/libretro-thumbnails, one repository per system), then from the project's own server
// (thumbnails.libretro.com). Pure URL building; box_art.rs downloads through the image cache.

use std::str::FromStr;
use std::sync::LazyLock;

use indexmap::{IndexMap, IndexSet};
use regex::{Captures, Regex};

use crate::js::encode_uri_component;

fn re(pattern: &str) -> Regex {
    // Only ever called with the patterns of this file.
    Regex::new(pattern).expect("a valid pattern")
}

/// File name without its last extension ("Game (USA).sfc" -> "Game (USA)").
fn stem_of(name: &str) -> &str {
    match name.rfind('.') {
        None | Some(0) => name,
        Some(dot) => &name[..dot],
    }
}

static EXTENSION: LazyLock<Regex> = LazyLock::new(|| re(r"\.[^./\\]+$"));
static TAG: LazyLock<Regex> = LazyLock::new(|| re(r"\s*[(\[]([^()\[\]]*)[)\]]"));
static SPACES: LazyLock<Regex> = LazyLock::new(|| re(r"\s+"));
static TRAILING_DASH: LazyLock<Regex> = LazyLock::new(|| re(r"\s+[-–—]+$"));
static TRAILING_ARTICLE: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^(.*),\s*(The|A|An)$"));

/// "Super Mario World (USA) [!]" -> ('Super Mario World', ['USA', '!']).
fn clean_rom_title(file_name: &str, strip_extension: bool) -> (String, Vec<String>) {
    let mut name = file_name.to_string();
    if strip_extension {
        name = EXTENSION.replace(&name, "").to_string();
    }
    let mut tags: Vec<String> = Vec::new();
    name = TAG
        .replace_all(&name, |m: &Captures<'_>| {
            let t = m[1].trim();
            if !t.is_empty() {
                tags.push(t.to_string());
            }
            ""
        })
        .to_string();
    name = SPACES
        .replace_all(&name.replace('_', " "), " ")
        .trim()
        .to_string();
    name = TRAILING_DASH.replace(&name, "").to_string();
    if let Some(m) = TRAILING_ARTICLE.captures(&name) {
        name = format!("{} {}", &m[2], &m[1]);
    }
    let title = if name.is_empty() {
        file_name.to_string()
    } else {
        name
    };
    (title, tags)
}

/// ES-DE system id -> the name of that system in the libretro thumbnail collection.
pub static LIBRETRO_SYSTEMS: LazyLock<IndexMap<&'static str, &'static str>> = LazyLock::new(|| {
    IndexMap::from([
        ("3do", "The 3DO Company - 3DO"),
        ("amiga", "Commodore - Amiga"),
        ("amigacd32", "Commodore - CD32"),
        ("amstradcpc", "Amstrad - CPC"),
        ("atari2600", "Atari - 2600"),
        ("atari5200", "Atari - 5200"),
        ("atari7800", "Atari - 7800"),
        ("atarijaguar", "Atari - Jaguar"),
        ("atarilynx", "Atari - Lynx"),
        ("atarist", "Atari - ST"),
        ("c64", "Commodore - 64"),
        ("colecovision", "Coleco - ColecoVision"),
        ("dos", "DOS"),
        ("dreamcast", "Sega - Dreamcast"),
        ("famicom", "Nintendo - Nintendo Entertainment System"),
        ("fds", "Nintendo - Family Computer Disk System"),
        ("gamegear", "Sega - Game Gear"),
        ("gb", "Nintendo - Game Boy"),
        ("gba", "Nintendo - Game Boy Advance"),
        ("gbc", "Nintendo - Game Boy Color"),
        ("gc", "Nintendo - GameCube"),
        ("genesis", "Sega - Mega Drive - Genesis"),
        ("intellivision", "Mattel - Intellivision"),
        ("mark3", "Sega - Master System - Mark III"),
        ("mastersystem", "Sega - Master System - Mark III"),
        ("megacd", "Sega - Mega-CD - Sega CD"),
        ("megacdjp", "Sega - Mega-CD - Sega CD"),
        ("megadrive", "Sega - Mega Drive - Genesis"),
        ("megadrivejp", "Sega - Mega Drive - Genesis"),
        ("msx", "Microsoft - MSX"),
        ("msx1", "Microsoft - MSX"),
        ("msx2", "Microsoft - MSX2"),
        ("n3ds", "Nintendo - Nintendo 3DS"),
        ("n64", "Nintendo - Nintendo 64"),
        ("n64dd", "Nintendo - Nintendo 64DD"),
        ("nds", "Nintendo - Nintendo DS"),
        ("neogeocd", "SNK - Neo Geo CD"),
        ("neogeocdjp", "SNK - Neo Geo CD"),
        ("nes", "Nintendo - Nintendo Entertainment System"),
        ("ngp", "SNK - Neo Geo Pocket"),
        ("ngpc", "SNK - Neo Geo Pocket Color"),
        ("odyssey2", "Magnavox - Odyssey2"),
        ("pcengine", "NEC - PC Engine - TurboGrafx 16"),
        ("pcenginecd", "NEC - PC Engine CD - TurboGrafx-CD"),
        ("pcfx", "NEC - PC-FX"),
        ("pokemini", "Nintendo - Pokemon Mini"),
        ("ps2", "Sony - PlayStation 2"),
        ("ps3", "Sony - PlayStation 3"),
        ("psp", "Sony - PlayStation Portable"),
        ("psvita", "Sony - PlayStation Vita"),
        ("psx", "Sony - PlayStation"),
        ("satellaview", "Nintendo - Satellaview"),
        ("saturn", "Sega - Saturn"),
        ("saturnjp", "Sega - Saturn"),
        ("scummvm", "ScummVM"),
        ("sega32x", "Sega - 32X"),
        ("sega32xjp", "Sega - 32X"),
        ("sega32xna", "Sega - 32X"),
        ("segacd", "Sega - Mega-CD - Sega CD"),
        ("sfc", "Nintendo - Super Nintendo Entertainment System"),
        ("sg-1000", "Sega - SG-1000"),
        ("snes", "Nintendo - Super Nintendo Entertainment System"),
        ("snesna", "Nintendo - Super Nintendo Entertainment System"),
        ("sufami", "Nintendo - Sufami Turbo"),
        ("supergrafx", "NEC - PC Engine SuperGrafx"),
        ("tg16", "NEC - PC Engine - TurboGrafx 16"),
        ("tg-cd", "NEC - PC Engine CD - TurboGrafx-CD"),
        ("vectrex", "GCE - Vectrex"),
        ("virtualboy", "Nintendo - Virtual Boy"),
        ("wii", "Nintendo - Wii"),
        ("wiiu", "Nintendo - Wii U"),
        ("wonderswan", "Bandai - WonderSwan"),
        ("wonderswancolor", "Bandai - WonderSwan Color"),
        ("xbox", "Microsoft - Xbox"),
        ("zxspectrum", "Sinclair - ZX Spectrum"),
    ])
});

#[derive(
    serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash, Default,
)]
pub enum ThumbnailKind {
    #[default]
    #[serde(rename = "Named_Boxarts")]
    NamedBoxarts,
    #[serde(rename = "Named_Snaps")]
    NamedSnaps,
}

impl ThumbnailKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            ThumbnailKind::NamedBoxarts => "Named_Boxarts",
            ThumbnailKind::NamedSnaps => "Named_Snaps",
        }
    }
}

impl FromStr for ThumbnailKind {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "Named_Boxarts" => Ok(ThumbnailKind::NamedBoxarts),
            "Named_Snaps" => Ok(ThumbnailKind::NamedSnaps),
            other => Err(anyhow::anyhow!("unknown ThumbnailKind: {other}")),
        }
    }
}

/// The repository replaces the characters a file name cannot hold on every system with an underscore.
pub fn thumbnail_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if matches!(
                c,
                '&' | '*' | '/' | ':' | '`' | '<' | '>' | '?' | '\\' | '|' | '"'
            ) {
                '_'
            } else {
                c
            }
        })
        .collect()
}

const REGIONS: [&str; 6] = [
    "USA",
    "World",
    "USA, Europe",
    "Europe",
    "Japan",
    "Japan, USA",
];

static DISC_TAG: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\s*\((Disc|Disk|CD|Side)\s*[^)]*\)"));
static FIRST_TAG: LazyLock<Regex> = LazyLock::new(|| re(r"^[^(\[]*\([^)]*\)"));

/// The names to try for a ROM file, most likely first: the file's own name ("Game (USA) (Rev 1)"), the name with its
/// first tag only ("Game (USA)"), then, for a file with no region tag, the cleaned title with the common regions.
pub fn thumbnail_names(file_name: &str, is_directory: Option<bool>) -> Vec<String> {
    let stem = if is_directory.unwrap_or(false) {
        file_name
    } else {
        stem_of(file_name)
    };
    // "Game (USA) (Disc 1)" and a ".m3u" of the same game share the art of "Game (USA)".
    let without_disc = DISC_TAG.replace_all(stem, "").trim().to_string();
    let (title, tags) = clean_rom_title(stem, false);
    let mut names: Vec<String> = vec![stem.to_string(), without_disc];
    if let Some(first_tag) = FIRST_TAG.find(stem) {
        names.push(first_tag.as_str().trim().to_string());
    }
    let first_part = |text: &str| text.split(',').next().unwrap_or("").to_string();
    let has_region = tags.iter().any(|t| {
        REGIONS
            .iter()
            .any(|r| first_part(t).trim() == first_part(r))
    });
    if !has_region {
        for region in REGIONS {
            names.push(format!("{title} ({region})"));
        }
    }
    let unique: IndexSet<String> = names
        .iter()
        .map(|n| n.trim().to_string())
        .filter(|n| !n.is_empty())
        .collect();
    unique.into_iter().collect()
}

/// The image URLs to try for a ROM, or none when the system has no thumbnails folder.
pub fn thumbnail_urls(
    system_id: &str,
    file_name: &str,
    kind: Option<ThumbnailKind>,
    is_directory: Option<bool>,
) -> Vec<String> {
    let Some(system) = LIBRETRO_SYSTEMS.get(system_id) else {
        return Vec::new();
    };
    let kind = kind.unwrap_or_default().as_str();
    let names: Vec<String> = thumbnail_names(file_name, is_directory)
        .iter()
        .map(|n| encode_uri_component(&thumbnail_name(n)))
        .collect();
    let repository = encode_uri_component(&system.replace(' ', "_"));
    let mut urls: Vec<String> = names
        .iter()
        .map(|name| {
            format!("https://raw.githubusercontent.com/libretro-thumbnails/{repository}/master/{kind}/{name}.png")
        })
        .collect();
    urls.push(format!(
        "https://thumbnails.libretro.com/{}/{kind}/{}.png",
        encode_uri_component(system),
        // PORT-NOTE: there is always a first name (a file without a region tag gets the region names); JavaScript
        // would have written "undefined" otherwise, kept for the sake of an identical URL.
        names.first().map(String::as_str).unwrap_or("undefined")
    ));
    urls
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rom_titles_lose_their_tags_and_get_their_article_back() {
        assert_eq!(
            clean_rom_title("Super Mario World (USA) [!].sfc", true),
            (
                "Super Mario World".to_string(),
                vec!["USA".to_string(), "!".to_string()]
            )
        );
        assert_eq!(
            clean_rom_title("Legend of Zelda, The (Europe) (Rev 1)", false),
            (
                "The Legend of Zelda".to_string(),
                vec!["Europe".to_string(), "Rev 1".to_string()]
            )
        );
        assert_eq!(
            clean_rom_title("Some_Game_-_ (Japan)", false).0,
            "Some Game"
        );
        // Nothing left of the name: the file name itself.
        assert_eq!(clean_rom_title("(USA)", false).0, "(USA)");
    }

    #[test]
    fn a_file_with_a_region_is_tried_under_its_own_names_only() {
        assert_eq!(
            thumbnail_names("Final Fantasy VII (USA) (Disc 1).chd", None),
            [
                "Final Fantasy VII (USA) (Disc 1)",
                "Final Fantasy VII (USA)"
            ]
        );
        assert_eq!(
            thumbnail_names("Metroid Fusion (USA, Europe) (Rev 1).gba", None),
            [
                "Metroid Fusion (USA, Europe) (Rev 1)",
                "Metroid Fusion (USA, Europe)"
            ]
        );
    }

    #[test]
    fn a_file_without_a_region_is_tried_with_the_common_ones() {
        assert_eq!(
            thumbnail_names("Chrono Trigger.sfc", None),
            [
                "Chrono Trigger",
                "Chrono Trigger (USA)",
                "Chrono Trigger (World)",
                "Chrono Trigger (USA, Europe)",
                "Chrono Trigger (Europe)",
                "Chrono Trigger (Japan)",
                "Chrono Trigger (Japan, USA)"
            ]
        );
        // A folder keeps its dots.
        assert_eq!(thumbnail_names("Game v1.2", Some(true))[0], "Game v1.2");
        assert_eq!(thumbnail_names("Game v1.2", None)[0], "Game v1");
    }

    #[test]
    fn urls_name_the_repository_then_the_project_s_server() {
        let urls = thumbnail_urls("snes", "Super Mario World (USA).sfc", None, None);
        assert_eq!(
            urls,
            [
                "https://raw.githubusercontent.com/libretro-thumbnails/Nintendo_-_Super_Nintendo_Entertainment_System/master/Named_Boxarts/Super%20Mario%20World%20(USA).png",
                "https://thumbnails.libretro.com/Nintendo%20-%20Super%20Nintendo%20Entertainment%20System/Named_Boxarts/Super%20Mario%20World%20(USA).png"
            ]
        );
        let snaps = thumbnail_urls(
            "psx",
            "Ratchet & Clank: Up Your Arsenal (USA).chd",
            Some(ThumbnailKind::NamedSnaps),
            None,
        );
        assert_eq!(
            snaps[0],
            "https://raw.githubusercontent.com/libretro-thumbnails/Sony_-_PlayStation/master/Named_Snaps/Ratchet%20_%20Clank_%20Up%20Your%20Arsenal%20(USA).png"
        );
        assert!(thumbnail_urls("android", "Game.apk", None, None).is_empty());
    }

    #[test]
    fn the_names_a_file_name_cannot_hold_are_underscored() {
        assert_eq!(
            thumbnail_name(r#"A&B*C/D:E`F<G>H?I\J|K"L"#),
            "A_B_C_D_E_F_G_H_I_J_K_L"
        );
        assert_eq!(LIBRETRO_SYSTEMS.len(), 75);
        assert_eq!(
            "Named_Snaps".parse::<ThumbnailKind>().unwrap(),
            ThumbnailKind::NamedSnaps
        );
    }
}
