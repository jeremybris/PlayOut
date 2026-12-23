use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use playout_shared::types::MetadataCandidate;
use regex::Regex;
use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;

use super::hltb::{normalize_title, strip_edition, title_similarity};
use crate::util::text::js_trim;

/// A name search's result is only taken when its title scores at least this against the game's (candidateScore).
/// "Rugrats: Search for Reptar" scores about 0.8 against the ROM's "Nickelodeon Rugrats - Search for Reptar";
/// "Nickelodeon GUTS" about 0.3.
pub const MIN_CANDIDATE_SIMILARITY: f64 = 0.6;
/// Results within this of the best one count as just as good: the source's own order then decides.
const NEAR_TIE: f64 = 0.05;
/// The game's subtitle ("- Legend") has none of its words in the result: another game of the series.
const SUBTITLE_PENALTY: f64 = 0.2;
/// The source left the sequel number out of a title whose whole subtitle it has.
const DROPPED_NUMBER_PENALTY: f64 = 0.1;

/// Licensor and brand names that ROM sets (No-Intro, Redump) put in front of a title and the sources' own names often
/// leave out ("Nickelodeon Rugrats - Search for Reptar" is "Rugrats: Search for Reptar"). Only dropped to search again
/// and to compare; a result is still checked against the title.
static BRAND_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:nickelodeon|disney(?:'s)?(?:\s*[•·-]?\s*pixar(?:'s)?)?|pixar(?:'s)?|marvel(?:'s)?|dc comics|tom clancy's|sid meier's|clive barker's|american mcgee's|cartoon network|dreamworks(?:'s)?|warner bros\.?|looney tunes)\s+",
    )
    .expect("BRAND_PREFIX_RE")
});

/// A remaster or remake is its own game for art and text ("Shrek 2 Remastered" is not the 2004 "Shrek 2"): unlike an
/// edition ("Special Edition", "GOTY"), the marker must be on both titles or on neither.
static REMAKE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(?:remaster(?:ed)?|remake|reforged)\b").expect("REMAKE_RE"));

/// ": " or the ROM sets' " - " between a title and its subtitle.
static SUBTITLE_SPLIT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s*:\s+|\s+[-–—]\s+").expect("SUBTITLE_SPLIT_RE"));
static SUBTITLE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:\s*:\s+|\s+[-–—]\s+)([^\n\r\u{2028}\u{2029}]+)$").expect("SUBTITLE_RE")
});
static DASH_SEPARATOR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s+[-–—]\s+").expect("DASH_SEPARATOR_RE"));
static SPACES_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").expect("SPACES_RE"));
static TRAILING_VERSION_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s+version$").expect("TRAILING_VERSION_RE"));

fn is_remake(title: &str) -> bool {
    REMAKE_RE.is_match(&normalize_title(title))
}

/// Words of a subtitle too common to tell games apart.
const STOPWORDS: &[&str] = &[
    "the", "of", "and", "a", "an", "in", "on", "to", "for", "edition", "version",
];

fn roman(word: &str) -> Option<&'static str> {
    Some(match word {
        "ii" => "2",
        "iii" => "3",
        "iv" => "4",
        "v" => "5",
        "vi" => "6",
        "vii" => "7",
        "viii" => "8",
        "ix" => "9",
        "x" => "10",
        _ => return None,
    })
}

/// The title without a licensor or brand in front of it; None when it has none.
pub fn without_brand(title: &str) -> Option<String> {
    let replaced = BRAND_PREFIX_RE.replace(title, "");
    let stripped = js_trim(&replaced);
    if !stripped.is_empty() && stripped != js_trim(title) {
        Some(stripped.to_string())
    } else {
        None
    }
}

/// The part before a subtitle (": " or the ROM sets' " - "); None without a subtitle.
fn head_of(title: &str) -> Option<String> {
    let head = js_trim(SUBTITLE_SPLIT_RE.split(title).next()?);
    if !head.is_empty() && head != js_trim(title) {
        Some(head.to_string())
    } else {
        None
    }
}

/// The subtitle after ": " or " - "; None without one.
fn subtitle_of(title: &str) -> Option<String> {
    let captures = SUBTITLE_RE.captures(title)?;
    let subtitle = js_trim(captures.get(1)?.as_str());
    if subtitle.is_empty() {
        None
    } else {
        Some(subtitle.to_string())
    }
}

/// Names to search for, best first: the title as given, then (only if that finds no convincing result) the title
/// without a licensor or brand in front, its ROM-set " - " separators read as ": ", then the part before its subtitle.
pub fn search_variants_for(name: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |v: Option<&str>| {
        let Some(v) = v else {
            return;
        };
        let collapsed = SPACES_RE.replace_all(v, " ");
        let t = js_trim(&collapsed);
        if t.is_empty() {
            return;
        }
        // A form that reads the same once punctuation is gone is the same search.
        let normalized = normalize_title(t);
        if !normalized.is_empty() && !out.iter().any(|x| normalize_title(x) == normalized) {
            out.push(t.to_string());
        }
    };
    push(Some(name));
    let colon = DASH_SEPARATOR_RE.replace_all(name, ": ").into_owned();
    push(Some(&colon));
    push(without_brand(&colon).as_deref());
    let unbranded = without_brand(name);
    push(head_of(unbranded.as_deref().unwrap_or(name)).as_deref());
    out
}

/// A normalised title's trailing "version" (Pokémon's) dropped, its roman numerals read as numbers.
fn plain_words(normalized: &str) -> String {
    TRAILING_VERSION_RE
        .replace(normalized, "")
        .split(' ')
        .map(|w| roman(w).unwrap_or(w))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Normalised for comparing: edition words and a trailing "version" (Pokémon's) go, roman numerals read as numbers.
fn comparable(title: &str) -> String {
    plain_words(&strip_edition(&normalize_title(title)))
}

/// As comparable, but with its edition words kept: "Limited Edition" is not the game itself.
fn literal(title: &str) -> String {
    plain_words(&normalize_title(title))
}

/// The sequel numbers of a normalised title ("donkey kong country 3" -> ["3"]); years are not sequel numbers.
fn numbers_of(normalized: &str) -> String {
    let mut numbers: Vec<&str> = normalized
        .split(' ')
        .filter(|w| (1..=2).contains(&w.len()) && w.bytes().all(|b| b.is_ascii_digit()))
        .collect();
    numbers.sort_unstable();
    numbers.join(" ")
}

/// Dice coefficient of character bigrams, spaces removed ("BrainDead 13" is "Brain Dead 13").
fn compact_dice(a: &str, b: &str) -> f64 {
    // UTF-16 units, as JS strings are indexed.
    let units = |s: &str| -> Vec<u16> { SPACES_RE.replace_all(s, "").encode_utf16().collect() };
    let x = units(a);
    let y = units(b);
    if x.len() < 2 || y.len() < 2 {
        return if x == y { 1.0 } else { 0.0 };
    }
    let mut grams: HashMap<(u16, u16), i64> = HashMap::new();
    for pair in x.windows(2) {
        *grams.entry((pair[0], pair[1])).or_insert(0) += 1;
    }
    let mut shared = 0_i64;
    for pair in y.windows(2) {
        if let Some(n) = grams.get_mut(&(pair[0], pair[1])) {
            if *n > 0 {
                shared += 1;
                *n -= 1;
            }
        }
    }
    (2 * shared) as f64 / ((x.len() - 1) + (y.len() - 1)) as f64
}

/// One form of the game's title against one form of the result's: similarity less the series penalties.
fn form_score(wanted: &str, wanted_subtitle: Option<&str>, target: &str) -> f64 {
    if wanted.is_empty() || target.is_empty() {
        return 0.0;
    }
    let subtitle = wanted_subtitle.map(comparable).unwrap_or_default();
    let words: Vec<&str> = if wanted_subtitle.is_some_and(|s| !s.is_empty()) {
        subtitle
            .split(' ')
            .filter(|w| w.encode_utf16().count() >= 3 && !STOPWORDS.contains(w))
            .collect()
    } else {
        Vec::new()
    };
    let have: HashSet<&str> = target.split(' ').collect();
    let mut score = title_similarity(wanted, target).max(compact_dice(wanted, target) - 0.05);
    // A sequel number (2, 3, VII) on one side only, or another number: another game of the series, never this one. The
    // one exception: a source that leaves the number out of a title whose whole subtitle it has ("The Lion King II -
    // Simba's Mighty Adventure" is "The Lion King: Simba's Mighty Adventure").
    let target_numbers = numbers_of(target);
    if numbers_of(wanted) != target_numbers {
        let subtitle_names_it = words.len() >= 2 && words.iter().all(|w| have.contains(w));
        if !target_numbers.is_empty() || !subtitle_names_it {
            return 0.0;
        }
        score -= DROPPED_NUMBER_PENALTY;
    }
    if !words.is_empty() && !words.iter().any(|w| have.contains(w)) {
        score -= SUBTITLE_PENALTY;
    }
    score
}

/// How close a result's title is to the game's: the best of the game's title with and without a brand in front,
/// against the result's title with and without its subtitle ("Donkey Kong Country 3: Dixie Kong's Double Trouble!" is
/// "Donkey Kong Country 3"), none for another sequel number, less a penalty for a missing subtitle.
pub fn candidate_score(wanted: &str, candidate_title: &str) -> f64 {
    score_of(wanted, candidate_title).score
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct TitleScore {
    score: f64,
    /// The result's whole title is the game's, edition words aside ("X - Limited Edition" for "X").
    exact: bool,
    /// The result's whole title is the game's with nothing left out: the game's own record, not an edition of it.
    own: bool,
}

const NO_SCORE: TitleScore = TitleScore {
    score: 0.0,
    exact: false,
    own: false,
};

/// The title and, when it has a brand in front, the title without it; an empty title is left out.
fn with_and_without_brand(title: &str) -> Vec<String> {
    let mut out = Vec::with_capacity(2);
    if !title.is_empty() {
        out.push(title.to_string());
    }
    if let Some(unbranded) = without_brand(title) {
        out.push(unbranded);
    }
    out
}

/// candidateScore, and whether the best form was the result's whole title (`exact`: same words), not its head or
/// subtitle: between results about as close, the one that is the game's title word for word wins; and whether it is
/// that with its edition words too (`own`): a source lists "X" and "X - Limited Edition" as two records, and a game
/// called "X" is the first.
fn score_of(wanted: &str, candidate_title: &str) -> TitleScore {
    if is_remake(wanted) != is_remake(candidate_title) {
        return NO_SCORE;
    }
    let wanted_unbranded = without_brand(wanted);
    let wanted_subtitle = subtitle_of(wanted_unbranded.as_deref().unwrap_or(wanted));
    let wanted_titles = with_and_without_brand(wanted);
    let wanted_forms: Vec<String> = wanted_titles.iter().map(|t| comparable(t)).collect();
    // The result with and without a brand in front ("Disney's Aladdin" is "Aladdin"), each whole, without its subtitle
    // ("Donkey Kong Country 3: Dixie Kong's..." is "Donkey Kong Country 3") and as its subtitle alone ("The Elder Scrolls
    // V: Skyrim" is "Skyrim", the number belonging to the franchise in front).
    let candidate_titles = with_and_without_brand(candidate_title);
    let mut targets: Vec<(String, f64)> = Vec::new();
    for title in &candidate_titles {
        targets.push((comparable(title), 0.0));
        if let Some(head) = head_of(title) {
            targets.push((comparable(&head), 0.02));
        }
        if let Some(subtitle) = subtitle_of(title) {
            targets.push((comparable(&subtitle), 0.05));
        }
    }
    let wanted_own: Vec<String> = wanted_titles.iter().map(|t| literal(t)).collect();
    let own = candidate_titles.iter().any(|title| {
        let own_form = literal(title);
        !own_form.is_empty() && wanted_own.contains(&own_form)
    });
    let mut best = 0.0_f64;
    let mut exact = false;
    for form in &wanted_forms {
        for (target, cost) in &targets {
            let whole = *cost == 0.0;
            // Against the result's head or subtitle, the game's own subtitle is not asked for (the game may have none).
            let subtitle = if whole {
                wanted_subtitle.as_deref()
            } else {
                None
            };
            let score = form_score(form, subtitle, target) - cost;
            if score > best {
                best = score;
            }
            // Two titles with nothing to compare (all Japanese, Cyrillic...) are not thereby the same title.
            if whole && !form.is_empty() && form == target {
                exact = true;
            }
        }
    }
    TitleScore {
        score: best,
        exact,
        own: own && exact,
    }
}

/// `titleMatch`'s answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TitleMatch {
    pub exact: bool,
    pub own: bool,
}

/// A source's title against a game's: whether it is the game's word for word, edition words aside (`exact`: "X -
/// Limited Edition" for "X"), and whether it is that with nothing left out (`own`: the game's own record).
pub fn title_match(wanted: &str, title: &str) -> TitleMatch {
    let TitleScore { exact, own, .. } = score_of(wanted, title);
    TitleMatch { exact, own }
}

/// `title.normalize('NFKC').trim().toLowerCase()`.
fn plain_lower(title: &str) -> String {
    let normalized: String = title.nfkc().collect();
    js_trim(&normalized).to_lowercase()
}

/// The key two results share when this matching takes them for the same title ("SSX", "SSX®", "S.S.X"): the words
/// pickCandidate compares, else the plain lower-case title (for a title with nothing to compare).
pub fn same_title_key(title: &str) -> String {
    let key = comparable(title);
    if key.is_empty() {
        plain_lower(title)
    } else {
        key
    }
}

/// A candidate's release year, when it has one.
pub fn candidate_year(candidate: &MetadataCandidate) -> Option<i64> {
    let date = candidate.release_date.as_deref()?;
    let year = date.as_bytes().get(..4)?;
    if !year.iter().all(|b| b.is_ascii_digit()) {
        return None;
    }
    date[..4].parse().ok()
}

/// How many years apart a game and a source's game of the same title may be released and still be taken for each other
/// by year: a port or a regional release comes a year or two after the original.
pub const YEAR_MATCH_WINDOW: i64 = 2;

/// `candidate` was released within YEAR_MATCH_WINDOW of `year` (false when it has no year).
pub fn within_year(candidate: &MetadataCandidate, year: i64) -> bool {
    candidate_year(candidate).is_some_and(|y| (y - year).abs() <= YEAR_MATCH_WINDOW)
}

/// One result with what its title scored (the pools of pickCandidate).
#[derive(Clone, Copy)]
struct Scored<'a> {
    candidate: &'a MetadataCandidate,
    score: f64,
    exact: bool,
    own: bool,
}

/// Of equally good matches, one released near `year` (the game's own year, from its other sources): several games share
/// a title ("SSX" of 2000 and its 2012 reboot), and the source's first is often the older one. The source's first stays
/// unless it is not within YEAR_MATCH_WINDOW of `year` and another is (then the closest of those): a port whose year is
/// far from every candidate (a 1999 handheld port of a 1989 game with a 2008 reboot) keeps the source's choice.
/// `same_title` (the pool is of results with the game's very title): when the first is dated years away and no dated
/// result fits, the first one without a date is taken; a date known to be wrong loses to an unknown one (SteamGridDB
/// has no date for many of its newer games: "SSX" of 2000, dated, before the 2012 game, undated).
fn closest_in_year<'a>(
    pool: &[Scored<'a>],
    year: Option<i64>,
    era: Option<ConsoleYears>,
    same_title: bool,
) -> Option<Scored<'a>> {
    let first = pool.first().copied();
    let year = match year {
        Some(year) if year != 0 => year,
        _ => {
            return match (first, era) {
                (Some(_), Some(era)) => Some(first_in_era(pool, era, same_title)),
                _ => first,
            };
        }
    };
    let first = first?;
    if within_year(first.candidate, year) {
        return Some(first);
    }
    let mut best: Option<Scored<'a>> = None;
    let mut best_distance = i64::MAX;
    for entry in pool {
        let Some(entry_year) = candidate_year(entry.candidate) else {
            continue;
        };
        let distance = (entry_year - year).abs();
        if distance > YEAR_MATCH_WINDOW {
            continue;
        }
        if distance < best_distance {
            best = Some(*entry);
            best_distance = distance;
        }
    }
    if best.is_some() {
        return best;
    }
    let first_dated = candidate_year(first.candidate).is_some();
    let undated = if same_title && first_dated {
        first_undated(pool)
    } else {
        None
    };
    Some(undated.unwrap_or(first))
}

/// The first result of the pool that has no release date.
fn first_undated<'a>(pool: &[Scored<'a>]) -> Option<Scored<'a>> {
    pool.iter()
        .find(|entry| candidate_year(entry.candidate).is_none())
        .copied()
}

/// The years a console had new games: its first, and its last when that is over.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConsoleYears {
    pub from: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<i64>,
}

/// A game is taken for one of a console's when it came out at most this long before or after the console's years.
const ERA_SLACK: i64 = 1;

fn in_era(year: i64, era: ConsoleYears) -> bool {
    year >= era.from - ERA_SLACK && era.to.is_none_or(|to| year <= to + ERA_SLACK)
}

/// Of equally good matches for a game whose year is not known (yet): the source's first, unless that one came out
/// outside the years of the console the game is on, or has no date, and another came out within them (the source's
/// first of those). "SSX" in a PlayStation 3 folder is the 2012 game, not the one of 2000.
/// A pool with none in the console's years (a late port) keeps the source's choice, unless (`same_title`: the pool is
/// of results with the game's very title) that choice is dated outside them and another has no date: then the first
/// undated one, as a date known to be wrong loses to an unknown one. A pool whose first result is within the console's
/// years keeps it too: when two games of one title both came out in a console's years (the PlayStation 2 had new games
/// until 2013, so "SSX" of 2012 counts as one of its), the years cannot tell them apart; only the game's own year can
/// (the text sources', by which the match is made again: metadata_service `rematchByYear`).
///
/// The pool is never empty (the caller checked its first result).
fn first_in_era<'a>(pool: &[Scored<'a>], era: ConsoleYears, same_title: bool) -> Scored<'a> {
    let first = pool[0];
    let year = candidate_year(first.candidate);
    if year.is_some_and(|y| in_era(y, era)) {
        return first;
    }
    let within = pool
        .iter()
        .find(|entry| candidate_year(entry.candidate).is_some_and(|y| in_era(y, era)))
        .copied();
    if let Some(within) = within {
        return within;
    }
    let undated = if same_title && year.is_some() {
        first_undated(pool)
    } else {
        None
    };
    undated.unwrap_or(first)
}

/// What is known of the console a game was found on (its ROM folder), for choosing among same-titled results.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConsoleHint {
    /// The source's own id of the console: results the source lists on it go before those it does not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform_id: Option<i64>,
    /// The console's years: used while the game's own year is not known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub era: Option<ConsoleYears>,
}

/// The source lists the result on this console.
fn listed_on(candidate: &MetadataCandidate, platform_id: i64) -> bool {
    candidate
        .platform_ids
        .as_ref()
        .is_some_and(|ids| ids.contains(&platform_id))
}

/// The console's id, when one is given (JS: a truthy `platformId`).
fn platform_of(platform_id: Option<i64>) -> Option<i64> {
    platform_id.filter(|id| *id != 0)
}

/// Of equally good matches, those the source lists on the game's console, when it lists any of them there.
fn on_console<'a>(pool: Vec<Scored<'a>>, platform_id: Option<i64>) -> Vec<Scored<'a>> {
    let Some(platform_id) = platform_of(platform_id) else {
        return pool;
    };
    let on: Vec<Scored<'a>> = pool
        .iter()
        .filter(|entry| listed_on(entry.candidate, platform_id))
        .copied()
        .collect();
    if on.is_empty() {
        pool
    } else {
        on
    }
}

/// Of the results that are the game's title word for word (`exact`, editions included): the game's own records, or all
/// of them when the game's year or console speaks for an edition and against every own record. A ROM named "Metro 2033"
/// whose year is 2014 is "Metro 2033 Redux" (2014), not the game of 2010; "Okami" in a Switch folder is "Okami HD".
/// Where they do not decide (the same date and console, or nothing known), the game's own record is it.
fn own_or_editions<'a>(
    exact: Vec<Scored<'a>>,
    year: Option<i64>,
    on: ConsoleHint,
) -> Vec<Scored<'a>> {
    let own: Vec<Scored<'a>> = exact.iter().filter(|s| s.own).copied().collect();
    let editions: Vec<Scored<'a>> = exact.iter().filter(|s| !s.own).copied().collect();
    if own.is_empty() || editions.is_empty() {
        return exact;
    }
    let platform_id = platform_of(on.platform_id);
    let listed = |s: &Scored<'a>| platform_id.is_some_and(|id| listed_on(s.candidate, id));
    if !own.iter().any(listed) && editions.iter().any(listed) {
        return exact;
    }
    if let Some(year) = year.filter(|y| *y != 0) {
        let near = |s: &Scored<'a>| within_year(s.candidate, year);
        return if !own.iter().any(near) && editions.iter().any(near) {
            exact
        } else {
            own
        };
    }
    let Some(era) = on.era else {
        return own;
    };
    let dated = |s: &Scored<'a>, within: bool| {
        candidate_year(s.candidate).is_some_and(|y| in_era(y, era) == within)
    };
    // An own record without a date is not spoken against.
    if own.iter().all(|s| dated(s, false)) && editions.iter().any(|s| dated(s, true)) {
        exact
    } else {
        own
    }
}

/// The result of a search to use: one the source found by the game's own id (`byId`: a Steam app, a GOG product, a ROM
/// hash) as it is; else, of the results whose titles (or other names, `altTitles`) are close enough to the game's, among
/// those about as close as the closest: those that are the game's title word for word (of them, the game's own record
/// before an edition of it: "X" before "X - Limited Edition" for a game called "X", unless the year or the console
/// speaks for the edition, `own_or_editions`; else all of them), of those the ones the source lists on the game's
/// console (`on.platform_id`, when it lists any there), and of those the one released closest to `year` when the game's
/// year is known (else the first from the console's years, `on.era`, else the source's first; among results of the
/// game's very title, one dated years away, or outside the console's years, loses to one without a date when no dated
/// one fits); else none.
/// A title with nothing to compare (all Japanese, Cyrillic...) keeps the source's first result, as before.
pub fn pick_candidate(
    candidates: &[MetadataCandidate],
    wanted: &str,
    year: Option<i64>,
    on: Option<ConsoleHint>,
) -> Option<MetadataCandidate> {
    let on = on.unwrap_or_default();
    let first = candidates.first()?;
    if first.by_id == Some(true) {
        return Some(first.clone());
    }
    if comparable(wanted).is_empty() {
        let same = plain_lower(wanted);
        let exact: Vec<Scored<'_>> = candidates
            .iter()
            .filter(|c| plain_lower(&c.title) == same)
            .map(|candidate| Scored {
                candidate,
                score: 0.0,
                exact: false,
                own: false,
            })
            .collect();
        let picked = closest_in_year(&on_console(exact, on.platform_id), year, on.era, true);
        return Some(picked.map(|s| s.candidate).unwrap_or(first).clone());
    }
    let scored: Vec<Scored<'_>> = candidates
        .iter()
        .map(|candidate| {
            let mut best = NO_SCORE;
            let titles =
                std::iter::once(&candidate.title).chain(candidate.alt_titles.iter().flatten());
            for title in titles {
                let s = score_of(wanted, title);
                if s.score > best.score || (s.score == best.score && s.exact && !best.own) {
                    best = s;
                }
            }
            Scored {
                candidate,
                score: best.score,
                exact: best.exact,
                own: best.own,
            }
        })
        .collect();
    let best = scored
        .iter()
        .map(|s| s.score)
        .fold(f64::NEG_INFINITY, f64::max);
    if best < MIN_CANDIDATE_SIMILARITY - 1e-9 {
        return None;
    }
    let close: Vec<Scored<'_>> = scored
        .iter()
        .filter(|s| s.score >= best - NEAR_TIE)
        .copied()
        .collect();
    let exact: Vec<Scored<'_>> = close.iter().filter(|s| s.exact).copied().collect();
    let same_title = !exact.is_empty();
    let pool = if same_title {
        own_or_editions(exact, year, on)
    } else {
        close
    };
    closest_in_year(&on_console(pool, on.platform_id), year, on.era, same_title)
        .map(|s| s.candidate.clone())
}
