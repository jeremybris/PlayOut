// Which PlayOut system a recompilation's original game came from. decomp-buddy's plans spell consoles in free text
// written by an AI ("Sony PlayStation", "PlayStation 1", "PC (MS-DOS)", "Capcom CP System II (arcade)", over 200
// spellings), RecompLauncher uses short origin codes (n64, x360, ps1, ...). Both map onto PlayOut's ES-DE system ids
// (resources/systems/systems.json) so a ROM game's platformId can be compared with a recompilation's systemId.

use std::sync::LazyLock;

use regex::Regex;

use crate::util::text::js_trim;

/// RecompLauncher `origin` codes. 'other' (and anything unknown) has no system.
const ORIGIN_CODES: &[(&str, &str)] = &[
    ("n64", "n64"),
    ("x360", "xbox360"),
    ("xbox", "xbox"),
    ("xone", "xboxone"),
    ("ps1", "psx"),
    ("psx", "psx"),
    ("ps2", "ps2"),
    ("ps3", "ps3"),
    ("ps4", "ps4"),
    ("ps5", "ps5"),
    ("psp", "psp"),
    ("vita", "psvita"),
    ("gc", "gc"),
    ("ngc", "gc"),
    ("wii", "wii"),
    ("wiiu", "wiiu"),
    ("snes", "snes"),
    ("sfc", "snes"),
    ("nes", "nes"),
    ("fds", "fds"),
    ("gba", "gba"),
    ("gb", "gb"),
    ("gbc", "gbc"),
    ("ds", "nds"),
    ("nds", "nds"),
    ("3ds", "n3ds"),
    ("n3ds", "n3ds"),
    ("vb", "virtualboy"),
    ("dc", "dreamcast"),
    ("saturn", "saturn"),
    ("genesis", "genesis"),
    ("megadrive", "genesis"),
    ("md", "genesis"),
    ("s32x", "sega32x"),
    ("segacd", "segacd"),
    ("sms", "mastersystem"),
    ("gg", "gamegear"),
    ("switch", "switch"),
    ("switch2", "switch2"),
    ("arcade", "arcade"),
    ("cdi", "cdimono1"),
    ("amiga", "amiga"),
    ("c64", "c64"),
    ("dos", "dos"),
    ("pc", "pc"),
    ("windows", "pc"),
    ("mac", "macintosh"),
    ("3do", "3do"),
];

/// Display names of the systems recompilations come from (short, the way players say them).
const DISPLAY_NAMES: &[(&str, &str)] = &[
    ("n64", "Nintendo 64"),
    ("xbox360", "Xbox 360"),
    ("xbox", "Xbox"),
    ("xboxone", "Xbox One"),
    ("psx", "PlayStation"),
    ("ps2", "PlayStation 2"),
    ("ps3", "PlayStation 3"),
    ("ps4", "PlayStation 4"),
    ("ps5", "PlayStation 5"),
    ("psp", "PSP"),
    ("psvita", "PlayStation Vita"),
    ("gc", "GameCube"),
    ("wii", "Wii"),
    ("wiiu", "Wii U"),
    ("snes", "Super Nintendo"),
    ("nes", "NES"),
    ("fds", "Famicom Disk System"),
    ("gba", "Game Boy Advance"),
    ("gb", "Game Boy"),
    ("gbc", "Game Boy Color"),
    ("nds", "Nintendo DS"),
    ("n3ds", "Nintendo 3DS"),
    ("virtualboy", "Virtual Boy"),
    ("dreamcast", "Dreamcast"),
    ("saturn", "Saturn"),
    ("genesis", "Genesis / Mega Drive"),
    ("sega32x", "32X"),
    ("segacd", "Sega CD"),
    ("mastersystem", "Master System"),
    ("gamegear", "Game Gear"),
    ("switch", "Nintendo Switch"),
    ("switch2", "Nintendo Switch 2"),
    ("arcade", "Arcade"),
    ("cps1", "Capcom CPS-1 (arcade)"),
    ("cps2", "Capcom CPS-2 (arcade)"),
    ("cps3", "Capcom CPS-3 (arcade)"),
    ("neogeo", "Neo Geo"),
    ("model2", "Sega Model 2 (arcade)"),
    ("model3", "Sega Model 3 (arcade)"),
    ("naomi", "Sega NAOMI (arcade)"),
    ("naomi2", "Sega NAOMI 2 (arcade)"),
    ("stv", "Sega ST-V (arcade)"),
    ("triforce", "Triforce (arcade)"),
    ("cdimono1", "CD-i"),
    ("amiga", "Amiga"),
    ("amigacd32", "Amiga CD32"),
    ("c64", "Commodore 64"),
    ("apple2", "Apple II"),
    ("macintosh", "Macintosh"),
    ("atari2600", "Atari 2600"),
    ("atari800", "Atari 8-bit"),
    ("atarist", "Atari ST"),
    ("atarilynx", "Atari Lynx"),
    ("zxspectrum", "ZX Spectrum"),
    ("bbcmicro", "BBC Micro"),
    ("msx", "MSX"),
    ("pc98", "PC-98"),
    ("x68000", "X68000"),
    ("fmtowns", "FM Towns"),
    ("ngage", "N-Gage"),
    ("j2me", "Java phone"),
    ("flash", "Adobe Flash"),
    ("pico8", "PICO-8"),
    ("3do", "3DO"),
    ("dos", "MS-DOS"),
    ("pc", "PC"),
    ("other", "Other"),
];

fn lookup(table: &[(&'static str, &'static str)], key: &str) -> Option<&'static str> {
    table.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
}

/// One free-text rule: the pattern, the system id (`None` = a platform PlayOut has no system for), and what must
/// not follow the match.
struct Rule {
    re: Regex,
    system_id: Option<&'static str>,
    /// PORT-NOTE: the one JS look-ahead (`\bnintendo switch\b(?! ?2)`), which the `regex` crate has no syntax for:
    /// a match followed by this pattern is not a match, and the search goes on after it.
    not_followed_by: Option<Regex>,
}

/// A JS pattern as a `regex` one: JS's `\b` (without the `u` flag) is the ASCII word boundary.
fn js_regex(pattern: &str) -> Regex {
    Regex::new(&pattern.replace(r"\b", r"(?-u:\b)")).expect("static regex")
}

fn rule(pattern: &str, system_id: Option<&'static str>) -> Rule {
    Rule {
        re: js_regex(pattern),
        system_id,
        not_followed_by: None,
    }
}

/// Free-text rules: [pattern, system id (None = a platform PlayOut has no system for, e.g. phones)]. The rule matching
/// EARLIEST in the text wins ("Commodore Amiga / PC (MS-DOS)" is an Amiga game, "PC (Windows) / Sony PlayStation" a PC
/// one); on a tie the rule listed first wins, so the specific spellings come before the general ones.
static RULES: LazyLock<Vec<Rule>> = LazyLock::new(|| {
    vec![
        // Phones and other platforms without a system: before "windows" / "pc" so "Windows Mobile" is not a PC game.
        rule(r"\bwindows (?:mobile|phone|ce)\b|\bpocket pc\b", None),
        rule(
            r"\b(?:android|ios|iphone|ipad|ipod|j2me|java me|java mobile|brew|i-mode|mobile phone|mobile)\b",
            None,
        ),
        rule(r"\braspberry pi\b|\bplaystation vita\b|\bps ?vita\b", None),
        // Microsoft
        rule(r"\bxbox ?360\b|\bx360\b|\bxbla\b", Some("xbox360")),
        rule(r"\bxbox one\b", Some("xboxone")),
        rule(r"\bxbox\b", Some("xbox")),
        // Sony
        rule(r"\bplaystation ?portable\b|\bpsp\b", Some("psp")),
        rule(r"\bplaystation ?5\b|\bps5\b", Some("ps5")),
        rule(r"\bplaystation ?4\b|\bps4\b", Some("ps4")),
        rule(r"\bplaystation ?3\b|\bps3\b", Some("ps3")),
        rule(r"\bplaystation ?2\b|\bps2\b", Some("ps2")),
        rule(
            r"\bplaystation(?: ?1)?\b|\bps1\b|\bpsx\b|\bpsone\b",
            Some("psx"),
        ),
        // Nintendo
        rule(r"\bnintendo 64\b|\bn64\b", Some("n64")),
        rule(r"\bgame ?boy advance\b|\bgba\b", Some("gba")),
        rule(r"\bgame ?boy colou?r\b|\bgbc\b", Some("gbc")),
        rule(r"\bgame ?boy\b", Some("gb")),
        rule(r"\bvirtual ?boy\b", Some("virtualboy")),
        rule(r"\b(?:nintendo )?3ds\b", Some("n3ds")),
        rule(r"\bnintendo ds\b|\bnds\b", Some("nds")),
        rule(r"\bswitch ?2\b", Some("switch2")),
        Rule {
            re: js_regex(r"\bnintendo switch\b"),
            system_id: Some("switch"),
            not_followed_by: Some(js_regex(r"^ ?2")),
        },
        rule(r"\bwii ?u\b", Some("wiiu")),
        rule(r"\bwii\b", Some("wii")),
        rule(r"\bgame ?cube\b|\bngc\b", Some("gc")),
        rule(r"\bfamicom disk system\b", Some("fds")),
        rule(
            r"\bsuper nintendo\b|\bsnes\b|\bsuper famicom\b|\bsfc\b",
            Some("snes"),
        ),
        rule(
            r"\bnintendo entertainment system\b|\bfamicom\b|\bnes\b",
            Some("nes"),
        ),
        // Arcade boards with their own ES-DE system, then arcade in general (before Sega/Atari/PC: "Sega OutRun
        // arcade").
        rule(r"\bcp ?system ?iii\b|\bcps-?3\b", Some("cps3")),
        rule(r"\bcp ?system ?ii\b|\bcps-?2\b", Some("cps2")),
        rule(r"\bcp ?system(?: ?i)?\b|\bcps-?1\b", Some("cps1")),
        rule(r"\bneo ?geo\b", Some("neogeo")),
        rule(r"\bmodel ?3\b", Some("model3")),
        rule(r"\bmodel ?2[abc]?\b", Some("model2")),
        rule(r"\bnaomi ?2\b", Some("naomi2")),
        rule(r"\bnaomi\b", Some("naomi")),
        rule(r"\bst-v\b|\btitan\b", Some("stv")),
        rule(r"\btriforce\b", Some("triforce")),
        rule(r"\barcade\b", Some("arcade")),
        // Sega
        rule(r"\bdreamcast\b", Some("dreamcast")),
        rule(r"\bsaturn\b", Some("saturn")),
        rule(r"\b32x\b", Some("sega32x")),
        rule(r"\bsega cd\b|\bmega-?cd\b", Some("segacd")),
        rule(r"\bmega ?drive\b|\bgenesis\b", Some("genesis")),
        rule(r"\bmaster system\b", Some("mastersystem")),
        rule(r"\bgame ?gear\b", Some("gamegear")),
        // Others
        rule(r"\bcd-?i\b", Some("cdimono1")),
        rule(r"\b3do\b", Some("3do")),
        rule(r"\bamiga cd32\b|\bcd32\b", Some("amigacd32")),
        rule(r"\bamiga\b", Some("amiga")),
        rule(r"\bcommodore 64\b|\bc64\b", Some("c64")),
        rule(r"\bapple ii\b|\bapple 2\b", Some("apple2")),
        rule(
            r"\bmacintosh\b|\bmac ?os\b|^mac\b|\bmac \(",
            Some("macintosh"),
        ),
        rule(r"\batari 2600\b", Some("atari2600")),
        rule(r"\batari 8-bit\b|\batari 800\b", Some("atari800")),
        rule(r"\batari st\b", Some("atarist")),
        rule(r"\batari lynx\b|\blynx\b", Some("atarilynx")),
        rule(r"\bzx spectrum\b", Some("zxspectrum")),
        rule(r"\bbbc micro\b", Some("bbcmicro")),
        rule(r"\bmsx\b", Some("msx")),
        rule(r"\bpc-98[0-9]*\b|\bpc-9801\b", Some("pc98")),
        rule(r"\bx68000\b", Some("x68000")),
        rule(r"\bfm towns\b", Some("fmtowns")),
        rule(r"\bn-gage\b", Some("ngage")),
        rule(r"\bpico-8\b", Some("pico8")),
        rule(r"\badobe flash\b|^flash\b", Some("flash")),
        // PCs: DOS before Windows ("PC (MS-DOS / Windows)" and "IBM PC (CGA)" are DOS games).
        rule(
            r"\b(?:ibm )?pc \((?:ms-)?dos\b|\bibm pc\b|\bpc dos\b|\bms-?dos\b|\bdos\b",
            Some("dos"),
        ),
        rule(
            r"\bwindows\b|\bpc\b|\bpersonal computer\b|\bsteam\b",
            Some("pc"),
        ),
    ]
});

/// Where `rule` first matches in `text` (`re.exec(text)?.index`).
fn first_match(rule: &Rule, text: &str) -> Option<usize> {
    let Some(not_followed_by) = &rule.not_followed_by else {
        return rule.re.find(text).map(|m| m.start());
    };
    let mut from = 0;
    while from <= text.len() {
        let m = rule.re.find_at(text, from)?;
        if !not_followed_by.is_match(&text[m.end()..]) {
            return Some(m.start());
        }
        // The next place a match could start (one character on, as a backtracking search would try).
        from = m.start() + text[m.start()..].chars().next().map_or(1, char::len_utf8);
    }
    None
}

/// The system of the rule matching earliest: `None` no rule matched, `Some(None)` a platform without a system.
fn earliest_rule(text: &str) -> Option<Option<&'static str>> {
    let mut best: Option<(usize, Option<&'static str>)> = None;
    for rule in RULES.iter() {
        if let Some(index) = first_match(rule, text) {
            if best.map_or(true, |(at, _)| index < at) {
                best = Some((index, rule.system_id));
            }
        }
    }
    best.map(|(_, system_id)| system_id)
}

/// What [`system_id_for_console`] gives: the system id and its display name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsoleSystem {
    pub system_id: String,
    pub console: String,
}

/// The PlayOut system id of a recompilation's original console: decomp-buddy's free text ("Sony PlayStation",
/// "IBM PC (MS-DOS)", "Microsoft Xbox 360") or a RecompLauncher origin code ("x360"). None when the console is unknown
/// ("Others", "Unknown", RecompLauncher's "other") or a platform PlayOut has no system for (phones).
///
/// PORT-NOTE: the TS also took `undefined` / `null` (as no text); a `&str` cannot be either, so a caller with an
/// optional text passes `""` for none.
pub fn system_id_for_console(text: &str) -> Option<ConsoleSystem> {
    let t = js_trim(text).to_lowercase();
    if t.is_empty() {
        return None;
    }
    let system_id = match lookup(ORIGIN_CODES, &t) {
        Some(code) => code,
        None => earliest_rule(&t)??,
    };
    Some(ConsoleSystem {
        system_id: system_id.to_string(),
        console: origin_display_name(system_id),
    })
}

/// A system id as text for the Recompilation page ("xbox360" → "Xbox 360").
pub fn origin_display_name(system_id: &str) -> String {
    if let Some(name) = lookup(DISPLAY_NAMES, system_id) {
        return name.to_string();
    }
    if system_id.is_empty() {
        return "Other".to_string();
    }
    if system_id.encode_utf16().count() <= 4 {
        return system_id.to_uppercase();
    }
    let mut chars = system_id.chars();
    let first = chars.next().map(|c| c.to_uppercase().collect::<String>());
    format!("{}{}", first.unwrap_or_default(), chars.as_str())
}

/// The consoles a recompilation added in the browser may name (RecompBrowser's Add, and PlayOut's list in the
/// metadata cloud): the systems this file has a name for, 'other' last. Each is a system of resources/systems or
/// 'other', so the relay (metadata-relay/src/platforms.ts) takes them all (consoles.test.ts checks it).
pub static RECOMP_CONSOLE_IDS: LazyLock<Vec<&'static str>> = LazyLock::new(|| {
    DISPLAY_NAMES
        .iter()
        .map(|(id, _)| *id)
        .filter(|id| *id != "other")
        .chain(std::iter::once("other"))
        .collect()
});

/// Whether `system_id` is one of RECOMP_CONSOLE_IDS.
pub fn is_recomp_console(system_id: &str) -> bool {
    RECOMP_CONSOLE_IDS.contains(&system_id)
}
