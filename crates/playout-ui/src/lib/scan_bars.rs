//! The bars of the bottom progress stack (components/scan_bars.rs), made from what each background pass reports. The
//! port of lib/scanBars.ts.

use icu_locale_core::Locale;
use playout_shared::translate_vars;
use playout_shared::types::{
    ArtProgress, ArtProgressStage, EmulatorSetupProgress, EmulatorSetupProgressStage, HltbProgress,
    HltbProgressSource, PlayersProgress, PlayersProgressStage, Ps3UpdateProgress,
    Ps3UpdateProgressPhase, RatingsProgress, RatingsProgressStage, ScreenshotsProgress,
};

use crate::i18n::{t, tv};
use crate::lib::format::intl::{js_round, system_locale};

/// One bar of the bottom progress stack (components/scan_bars.rs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanBar {
    pub key: &'static str,
    /// The bar's accessible name.
    pub name: String,
    pub label: String,
    pub done: i64,
    pub total: i64,
    pub paused: bool,
}

/// How far the install-size scan is (the library store's `size_scan`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SizeScan {
    pub done: i64,
    pub total: i64,
    pub paused: bool,
    pub current: Option<String>,
}

/// How a language writes a whole number in groups of digits.
#[derive(Clone, Copy)]
struct Grouping {
    separator: char,
    /// How many digits the last group has, and the ones before it (India: 12,34,567).
    last: usize,
    others: usize,
    /// How many digits have to be left of the last group (Spanish writes 1234 but 12.345).
    minimum: usize,
    zero: char,
}

impl Grouping {
    const fn by(separator: char) -> Self {
        Self {
            separator,
            last: 3,
            others: 3,
            minimum: 1,
            zero: '0',
        }
    }

    /// Four digits stay together.
    const fn from_five(separator: char) -> Self {
        Self {
            minimum: 2,
            ..Self::by(separator)
        }
    }

    const fn digits(self, zero: char) -> Self {
        Self { zero, ..self }
    }

    const fn indian(self) -> Self {
        Self { others: 2, ..self }
    }
}

const COMMA: Grouping = Grouping::by(',');
const POINT: Grouping = Grouping::by('.');
const SPACE: Grouping = Grouping::by('\u{a0}');
const NARROW_SPACE: Grouping = Grouping::by('\u{202f}');
const APOSTROPHE: Grouping = Grouping::by('\'');
const PERSIAN: Grouping = Grouping::by('\u{66c}').digits('\u{6f0}');
const ARABIC: Grouping = Grouping::by('\u{66c}').digits('\u{660}');

/// The languages, and the scripts and regions of one, that do not write numbers as English does.
// PORT-NOTE: `toLocaleString()` used the CLDR tables inside Chromium. This is what those of Node's ICU answer for every
// language and region they have, and for every culture Windows has; the ones left out write "1,234,567".
#[rustfmt::skip]
const GROUPINGS: &[(Grouping, &str)] = &[
    (COMMA, "es-419 es-BR es-BZ es-CU es-DO es-GT es-HN es-MX es-NI es-PA es-PE es-PR es-PZ es-SV es-US kk-CN \
        ks-Deva ku-IQ sd-Deva sd-IN ta-MY ta-SG"),
    (POINT, "ar-DZ ar-LY ar-MA ar-TN ast az eu bs ca da de dsb nl el en-AT en-BE en-DD en-DE en-DK en-ES en-ID en-IT \
        en-NL en-PL en-RO en-SI es-AR es-BO es-CL es-CO es-EC es-PY es-UY es-VE fo fr-LU fr-MA fy fur gl hr hsb is id \
        jv jgo kl kgp rw kkj ku ku-Arab lo lb lij ln lu mk ms-BN ms-ID mgh ro mua nds nnh pms pt qu-BO rn sg sc sr scn seh su \
        sw-CD sw-ZR tr vi vmw wo yrl"),
    (SPACE, "af agq ba bas blo br bua cs cv de-AT dje dua dyo en-CZ en-EE en-FI en-HU en-LT en-LV en-NO en-PT en-SE \
        en-SK en-UA en-ZA es-CR ewo ff fi fr-CA kab kk kea khq ky ksf ksh lt mfe nb nmg nn no oc os pt-AO prg ru sah \
        se ses shi sk smn sv szl tt tg tk twq tyv tzm uk uz xh yav zgh"),
    (Grouping::from_five('\u{a0}'), "sq hy be bg et ka hu ie lv pl pt-CH pt-CV pt-GQ pt-GW pt-LU pt-MO pt-MZ pt-PT \
        pt-ST pt-TL pt-TP ru-UA"),
    (NARROW_SPACE, "en-FR en-FX en-GE eo fr rm vec"),
    (APOSTROPHE, "de-CH de-LI en-CH fr-CH gsw lmo tn wae"),
    (Grouping::from_five('.'), "es ia it sl"),
    (Grouping::from_five('\''), "it-CH"),
    (COMMA.indian(), "brx en-IN kok gu hi kxv ml or pa ta te xnr"),
    (PERSIAN, "fa ks lrc mzn pa-Arab pa-PK ps ur-IN uz-AF uz-Arab"),
    (ARABIC, "ar-BH ar-DJ ar-EG ar-ER ar-IL ar-IQ ar-JO ar-KM ar-KW ar-LB ar-MR ar-NT ar-OM ar-PS ar-QA ar-SA ar-SD \
        ar-SO ar-SS ar-SY ar-TD ar-YD ar-YE ars ckb sd"),
    (COMMA.digits('\u{966}'), "bgc bho raj"),
    (COMMA.digits('\u{966}').indian(), "sa mr ne"),
    (COMMA.digits('\u{9e6}').indian(), "as bn"),
    (COMMA.digits('\u{9e6}'), "mni"),
    (COMMA.digits('\u{f20}').indian(), "dz"),
    (COMMA.digits('\u{1040}'), "my"),
    (COMMA.digits('\u{11136}').indian(), "ccp"),
    (Grouping { minimum: 3, ..COMMA }, "ee"),
    (Grouping::by('\u{60c}').digits('\u{7c0}'), "nqo"),
    (Grouping::by('\u{2e41}').digits('\u{1e950}'), "ff-Adlm"),
    (COMMA.digits('\u{1c50}'), "sat"),
    (Grouping { last: 2, others: 2, ..SPACE }, "tok"),
];

fn grouping_of(locale: &str) -> Grouping {
    let find = |tag: &str| {
        GROUPINGS
            .iter()
            .find(|(_, tags)| tags.split(' ').any(|known| known == tag))
            .map(|(grouping, _)| *grouping)
    };
    let Ok(locale) = locale.replace('_', "-").parse::<Locale>() else {
        return COMMA;
    };
    let language = locale.id.language.to_string();
    let script = locale.id.script;
    let region = locale.id.region;
    script
        .and_then(|script| find(&format!("{language}-{script}")))
        .or_else(|| region.and_then(|region| find(&format!("{language}-{region}"))))
        .or_else(|| find(&language))
        .unwrap_or(COMMA)
}

/// A whole number as `locale` writes it: `value.toLocaleString(locale)`.
pub(super) fn whole_number(value: i64, locale: &str) -> String {
    let grouping = grouping_of(locale);
    let digits = value.unsigned_abs().to_string();
    let count = digits.len();
    let grouped = count >= grouping.last + grouping.minimum;
    let mut out = String::new();
    if value < 0 {
        out.push('-');
    }
    for (i, digit) in digits.bytes().enumerate() {
        let left = count - i;
        let starts_group = left == grouping.last
            || (left > grouping.last && (left - grouping.last).is_multiple_of(grouping.others));
        if grouped && i > 0 && starts_group {
            out.push(grouping.separator);
        }
        let digit = u32::from(digit - b'0');
        out.extend(char::from_u32(u32::from(grouping.zero) + digit));
    }
    out
}

/// `value.toLocaleString()`: as the system's language writes it.
fn number(value: i64) -> String {
    whole_number(value, system_locale())
}

/// "12 of 340": how far a pass is.
fn count_text(done: i64, total: i64) -> String {
    tv(
        "lib.scanBars.count",
        translate_vars! { "done" => number(done.min(total)), "total" => number(total) },
    )
}

/// A text that is there: an empty one counts as none.
fn given(text: &Option<String>) -> Option<&str> {
    text.as_deref().filter(|text| !text.is_empty())
}

/// A bar's label with the game it is at now, when there is one ("… · 12 of 340 · Halo").
fn with_current(label: String, current: &Option<String>) -> String {
    match given(current) {
        Some(current) => format!("{label} · {current}"),
        None => label,
    }
}

/// The install-size scan's bar (installed folders measured, other games looked up; ARCHITECTURE.md §4.11).
pub fn size_scan_bar(scan: &SizeScan) -> Option<ScanBar> {
    let SizeScan {
        done,
        total,
        paused,
        current,
    } = scan;
    let (done, total, paused) = (*done, *total, *paused);
    if total <= 0 {
        return None;
    }
    let count = count_text(done, total);
    let label = if paused {
        tv(
            "lib.scanBars.sizes.paused",
            translate_vars! { "left" => number(total) },
        )
    } else if let Some(current) = given(current) {
        tv(
            "lib.scanBars.sizes.measuring",
            translate_vars! { "count" => count, "current" => current },
        )
    } else {
        tv(
            "lib.scanBars.sizes.checking",
            translate_vars! { "count" => count },
        )
    };
    Some(ScanBar {
        key: "sizes",
        name: t("lib.scanBars.sizes.name"),
        label,
        done,
        total,
        paused,
    })
}

/// The review scores pass's bar (Game Mag Ratings for ROM games from one file, Steam's summaries in seconds, then IGDB
/// for the games without one).
pub fn ratings_scan_bar(scan: &RatingsProgress) -> Option<ScanBar> {
    let (done, total) = (scan.done, scan.total);
    if total <= 0 {
        return None;
    }
    let paused = scan.paused.unwrap_or(false);
    let at = |key: &str| tv(key, translate_vars! { "count" => count_text(done, total) });
    let label = if paused {
        let left = number((total - done).max(0));
        tv(
            "lib.scanBars.ratings.paused",
            translate_vars! { "left" => left },
        )
    } else {
        match scan.stage {
            RatingsProgressStage::Gmr => at("lib.scanBars.ratings.gmr"),
            RatingsProgressStage::Steam => at("lib.scanBars.ratings.steam"),
            RatingsProgressStage::Igdb => {
                with_current(at("lib.scanBars.ratings.igdb"), &scan.current)
            }
        }
    };
    Some(ScanBar {
        key: "ratings",
        name: t("lib.scanBars.ratings.name"),
        label,
        done,
        total,
        paused,
    })
}

/// The background HowLongToBeat pass's bar (one game a second: HLTB's pace). None for the H.L.T.B. sort's lookups
/// (`source` 'sort'): the Library's header shows those ("Looking up H.L.T.B. times… N left").
pub fn hltb_scan_bar(scan: &HltbProgress) -> Option<ScanBar> {
    let (done, total) = (scan.done, scan.total);
    if total <= 0 || scan.source == Some(HltbProgressSource::Sort) {
        return None;
    }
    Some(ScanBar {
        key: "hltb",
        name: t("lib.scanBars.hltb.name"),
        label: with_current(
            tv(
                "lib.scanBars.hltb.label",
                translate_vars! { "count" => count_text(done, total) },
            ),
            &scan.current,
        ),
        done,
        total,
        paused: false,
    })
}

/// The background download of Steam games' store screenshots (one game every couple of seconds: Steam's pace).
pub fn screenshots_scan_bar(scan: &ScreenshotsProgress) -> Option<ScanBar> {
    let (done, total) = (scan.done, scan.total);
    if total <= 0 {
        return None;
    }
    Some(ScanBar {
        key: "screenshots",
        name: t("lib.scanBars.screenshots.name"),
        label: with_current(
            tv(
                "lib.scanBars.screenshots.label",
                translate_vars! { "count" => count_text(done, total) },
            ),
            &scan.current,
        ),
        done,
        total,
        paused: false,
    })
}

/// Copying the paired hosts' metadata and art into this PC (several at once, at the connection's pace).
pub fn host_sync_bar(scan: &ScreenshotsProgress) -> Option<ScanBar> {
    let (done, total) = (scan.done, scan.total);
    if total <= 0 {
        return None;
    }
    Some(ScanBar {
        key: "host-sync",
        name: t("lib.scanBars.hostSync.name"),
        label: with_current(
            tv(
                "lib.scanBars.hostSync.label",
                translate_vars! { "count" => count_text(done, total) },
            ),
            &scan.current,
        ),
        done,
        total,
        paused: false,
    })
}

fn mb(bytes: i64) -> String {
    number(js_round(bytes as f64 / 1_000_000.0) as i64)
}

/// "120 of 700 MB": a download's progress.
fn mb_text(done: i64, total: i64) -> String {
    tv(
        "lib.scanBars.megabytes",
        translate_vars! { "done" => mb(done), "total" => mb(total) },
    )
}

/// LaunchBox's database being downloaded (MB of about 110), then read for its player counts.
pub fn players_scan_bar(scan: &PlayersProgress) -> Option<ScanBar> {
    let (done, total) = (scan.done, scan.total);
    if total <= 0 {
        return None;
    }
    let share = js_round(done as f64 / total as f64 * 100.0).clamp(0.0, 100.0) as i64;
    let label = match scan.stage {
        PlayersProgressStage::Download => tv(
            "lib.scanBars.players.downloading",
            translate_vars! { "size" => mb_text(done, total) },
        ),
        PlayersProgressStage::Reading => tv(
            "lib.scanBars.players.reading",
            translate_vars! { "percent" => share },
        ),
    };
    Some(ScanBar {
        key: "players",
        name: t("lib.scanBars.players.name"),
        label,
        done,
        total,
        paused: false,
    })
}

/// The game art being downloaded (ARCHITECTURE.md §4.6 "Art progress"): one cover per game first, then each game's
/// remaining art (hero, logo, icon, screenshots) once the covers are in.
pub fn art_scan_bar(scan: &ArtProgress) -> Option<ScanBar> {
    let (done, total) = (scan.done, scan.total);
    if total <= 0 {
        return None;
    }
    let label = match scan.stage {
        ArtProgressStage::Cover => "lib.scanBars.art.covers",
        ArtProgressStage::Art => "lib.scanBars.art.other",
    };
    Some(ScanBar {
        key: "art",
        name: t("lib.scanBars.art.name"),
        label: tv(
            label,
            translate_vars! { "count" => count_text(done, total) },
        ),
        done,
        total,
        paused: false,
    })
}

/// A PS3 game's update being checked, downloaded or installed (the core's emulation/ps3_update_service).
pub fn ps3_update_bar(p: Option<&Ps3UpdateProgress>) -> Option<ScanBar> {
    let p = p?;
    let name = t("lib.scanBars.ps3.name");
    let title = p.title.as_str();
    let version = given(&p.version);
    if p.phase == Ps3UpdateProgressPhase::Downloading {
        if let Some(total) = p.total.filter(|total| *total != 0) {
            let bytes = p.bytes.unwrap_or(0);
            let size = mb_text(bytes.min(total), total);
            return Some(ScanBar {
                key: "ps3-update",
                name,
                label: match version {
                    Some(version) => tv(
                        "lib.scanBars.ps3.downloadingVersion",
                        translate_vars! { "title" => title, "version" => version, "size" => size },
                    ),
                    None => tv(
                        "lib.scanBars.ps3.downloading",
                        translate_vars! { "title" => title, "size" => size },
                    ),
                },
                done: bytes,
                total,
                paused: false,
            });
        }
    }
    let label = match (p.phase, version) {
        (Ps3UpdateProgressPhase::Installing, Some(version)) => tv(
            "lib.scanBars.ps3.installingVersion",
            translate_vars! { "title" => title, "version" => version },
        ),
        (Ps3UpdateProgressPhase::Installing, None) => tv(
            "lib.scanBars.ps3.installing",
            translate_vars! { "title" => title },
        ),
        _ => tv(
            "lib.scanBars.ps3.checking",
            translate_vars! { "title" => title },
        ),
    };
    Some(ScanBar {
        key: "ps3-update",
        name,
        label,
        done: 0,
        total: 1,
        paused: false,
    })
}

/// PlayOut's own emulators being set up (docs/emulator-setup.md): the Visual C++ / DirectX runtimes first, then the
/// downloads and unpacking (a few emulators at a time), then the BIOS links. The label is the step, then the parts
/// known of it (the emulators at work, the count, the MB, the files), joined by " · ".
pub fn emulator_setup_bar(scan: &EmulatorSetupProgress) -> Option<ScanBar> {
    let (done, total) = (scan.done, scan.total);
    if total <= 0 {
        return None;
    }
    let count = || Some(count_text(done, total));
    let names = || {
        let current = scan.current.as_ref()?;
        (!current.is_empty()).then(|| current.join(", "))
    };
    let bytes = || {
        let total = scan.bytes_total.filter(|total| *total > 0)?;
        Some(mb_text(scan.bytes_done.unwrap_or(0).min(total), total))
    };
    let files = || {
        let total = scan.files_total.filter(|total| *total > 0)?;
        let done = number(scan.files_done.unwrap_or(0).min(total));
        Some(tv(
            "lib.scanBars.emulators.files",
            translate_vars! { "done" => done, "total" => number(total) },
        ))
    };
    let step = |key: &str| Some(t(key));
    let parts = match scan.stage {
        Some(EmulatorSetupProgressStage::Runtimes) => {
            vec![step("lib.scanBars.emulators.runtimes"), bytes()]
        }
        Some(EmulatorSetupProgressStage::Bios) => {
            vec![step("lib.scanBars.emulators.bios"), count()]
        }
        Some(EmulatorSetupProgressStage::Updates) => vec![
            step("lib.scanBars.emulators.updating"),
            names(),
            count(),
            bytes(),
        ],
        Some(EmulatorSetupProgressStage::Emulators) | None => vec![
            step("lib.scanBars.emulators.settingUp"),
            names(),
            count(),
            bytes(),
            files(),
        ],
    };
    Some(ScanBar {
        key: "emulator-setup",
        name: if scan.stage == Some(EmulatorSetupProgressStage::Updates) {
            t("lib.scanBars.emulators.updatesName")
        } else {
            t("lib.scanBars.emulators.setupName")
        },
        label: parts.into_iter().flatten().collect::<Vec<_>>().join(" · "),
        done,
        total,
        paused: false,
    })
}
