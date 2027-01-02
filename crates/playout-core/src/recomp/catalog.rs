//! The recompilation catalog: decomp-buddy's repository list (finds.json + plans.json, tanookistudios.com) is the
//! base, RecompLauncher's pc-catalog.json (recomplauncher.com) enriches it (curated names, blurbs, tags, art, sizes,
//! how the game files are provided, which version of a game is recommended) and adds the projects decomp-buddy does
//! not list. Both are fetched at runtime through the conditional-GET cache and boiled down here to the Windows
//! releases PlayOut can download: plans.json is ~16 MB, so only what a RecompEntry needs is kept.

use std::collections::HashMap;
use std::path::Path;
use std::sync::LazyLock;

use chrono::{DateTime, Utc};
use indexmap::{IndexMap, IndexSet};
use playout_shared::recomp::{
    AddedRecomp, CloudRecomp, GameFileAccepts, GameFileHash, GameFileHashAlgo, GameFileHow,
    GameFileNeed, GameFileNeedKind, RecompCatalogFetchedAt, RecompCompleteness, RecompEntry,
    RecompEntryRl, RecompHost, RecompRepoRefusal, RecompSource, RecompTag, RecompTagKind,
    RecompTitle,
};
use playout_shared::translate_vars;
use regex::Regex;
use serde_json::{Map, Value};
use unicode_normalization::UnicodeNormalization;

use super::assets::{is_side_piece, not_for_windows};
use super::consoles::{origin_display_name, system_id_for_console};
use super::http_cache::{cache_key, cached_fetch, CachedFetchDeps, CachedFetchOptions};
use super::match_::{sequel_form, system_group};
use super::titles::{normalize_game_title, title_key_of, without_brackets, without_version_word};
use crate::achievements::gog::js::{js_date_parse, to_iso_string};
use crate::convert::god::locale_compare;
use crate::favorites::favorites_file::without_lone_surrogates;
use crate::i18n::t_main;
use crate::util::text::js_trim;

pub const FINDS_URL: &str = "https://tanookistudios.com/decomp-buddy/finds.json";
pub const PLANS_URL: &str = "https://tanookistudios.com/decomp-buddy/plans.json";
pub const RL_CATALOG_URL: &str = "https://recomplauncher.com/pc-catalog.json";

/// Catalogs are re-read from the hosts at most once a day (a Refresh revalidates at once).
const CATALOG_MAX_AGE_MS: i64 = 24 * 60 * 60 * 1000;
/// plans.json is ~16 MB: give a slow connection more than the cache's default minute.
const CATALOG_TIMEOUT_MS: i64 = 5 * 60 * 1000;

#[derive(Debug, Clone, PartialEq)]
pub struct RecompCatalog {
    pub entries: IndexMap<String, RecompEntry>,
    pub titles: IndexMap<String, RecompTitle>,
    /// "host:owner/repo" lowercase -> entry ids (several for a multi-game repo).
    pub by_repo: IndexMap<String, Vec<String>>,
    /// RecompLauncher's app id (its pc-catalog id, the folder name in its library) -> entry ids. Absent in catalogs
    /// made by hand (tests).
    pub by_rl: Option<IndexMap<String, Vec<String>>>,
    pub fetched_at: RecompCatalogFetchedAt,
    /// Sources that could not be reached (a cached copy, or nothing, in use).
    pub offline: Vec<String>,
}

type Host = RecompHost;
type Completeness = RecompCompleteness;

/// A static regex (the pattern is a literal of this file).
fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a valid regex literal")
}

/// JS `text.length`: UTF-16 code units.
fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

// --- the other recomp modules, as this file uses them ------------------------------------------------------------

/// A console text read as a PlayOut system (consoles.rs `system_id_for_console`).
#[derive(Debug, Clone, PartialEq)]
struct ConsoleSystem {
    system_id: String,
    console: String,
}

fn console_system(text: &str) -> Option<ConsoleSystem> {
    system_id_for_console(text).map(|s| ConsoleSystem {
        system_id: s.system_id.to_string(),
        console: s.console.to_string(),
    })
}

fn display_name(system_id: &str) -> String {
    origin_display_name(system_id).to_string()
}

fn group_of(system_id: &str) -> String {
    system_group(system_id).to_string()
}

fn norm(title: &str) -> String {
    normalize_game_title(title).to_string()
}

fn no_brackets(title: &str) -> Option<String> {
    without_brackets(title).map(|t| t.to_string())
}

/// match_.rs `sequel_form`: "Base N: Subtitle" (`number` set) or "Base: Subtitle" (`number` None).
struct Sequel {
    base: String,
    subtitle: String,
    number: Option<f64>,
}

fn sequel_of(title: &str) -> Option<Sequel> {
    sequel_form(title).map(|f| Sequel {
        base: f.base.to_string(),
        subtitle: f.subtitle.to_string(),
        number: f.number.map(|n| n as f64),
    })
}

// --- defensive readers (the catalogs are someone else's JSON) ----------------------------------------------------

type Obj = Map<String, Value>;

static NULL: Value = Value::Null;

fn obj(v: &Value) -> Option<&Obj> {
    v.as_object()
}

/// `o?.key`: the value, or null when the object or the key is missing.
fn field<'a>(o: Option<&'a Obj>, key: &str) -> &'a Value {
    o.and_then(|o| o.get(key)).unwrap_or(&NULL)
}

fn arr(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or(&[])
}

fn str_of(v: &Value) -> Option<&str> {
    let t = js_trim(v.as_str()?);
    (!t.is_empty()).then_some(t)
}

fn string_of(v: &Value) -> Option<String> {
    str_of(v).map(str::to_string)
}

fn num(v: &Value) -> Option<f64> {
    v.as_f64().filter(|n| n.is_finite() && *n >= 0.0)
}

/// PORT-NOTE: counts and byte sizes are `u64` in the shared types; a catalog number with a fraction (never seen) is
/// rounded where the TypeScript kept it as it was.
fn whole(v: &Value) -> Option<u64> {
    num(v).map(|n| n.round() as u64)
}

fn strings(v: &Value) -> Vec<String> {
    arr(v).iter().filter_map(string_of).collect()
}

/// `v === true`.
fn is_true(v: &Value) -> bool {
    matches!(v, Value::Bool(true))
}

/// JS truthiness of a JSON value.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// JS `String(v ?? '')` of a JSON value.
fn js_string(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        Value::Array(list) => list.iter().map(js_string).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".to_string(),
    }
}

// --- small helpers -----------------------------------------------------------------------------------------------

static NOT_SLUG: LazyLock<Regex> = LazyLock::new(|| re(r"[^a-z0-9]+"));

/// NFKD without the combining accents (U+0300..U+036F), lower case.
fn plain_lower(text: &str) -> String {
    text.nfkd()
        .filter(|c| !('\u{0300}'..='\u{036F}').contains(c))
        .collect::<String>()
        .to_lowercase()
}

/// "Pokémon SoulSilver" → "pokemon-soulsilver" (the "#slug" of a game in a multi-game repo).
pub fn slug_of(title: &str) -> String {
    NOT_SLUG
        .replace_all(&plain_lower(title), "-")
        .trim_matches('-')
        .to_string()
}

static SIZE_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^\s*([0-9.,]+)\s*(b|bytes|kb|kib|mb|mib|gb|gib|tb|tib)\s*$"));

/// "28 MB" / "1.2 GB" / "900 KB" → bytes (RecompLauncher's sizes are rounded display text).
pub fn parse_size(text: &Value) -> Option<u64> {
    if text.is_number() {
        return whole(text);
    }
    let text = js_string(text);
    let m = SIZE_RE.captures(&text)?;
    let n: f64 = m[1].replacen(',', ".", 1).parse().ok()?;
    if !n.is_finite() || n < 0.0 {
        return None;
    }
    let unit = m[2].to_lowercase();
    let pow = if unit.starts_with('k') {
        1
    } else if unit.starts_with('m') {
        2
    } else if unit.starts_with('g') {
        3
    } else if unit.starts_with('t') {
        4
    } else {
        0
    };
    Some((n * 1024f64.powi(pow)).round() as u64)
}

/// A repository reference read by [`parse_repo_ref`]: its host and "owner/repo" path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoRef {
    pub host: Host,
    pub repo: String,
}

static URL_SCHEME: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^https?://(?:www\.)?"));
static HOST_PREFIX: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^([a-z]+):(.+)$"));
static CODEBERG_SERVER: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^codeberg\.org/(.+)$"));
static GIT_SUFFIX: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\.git$"));
static REPO_PART_BAD: LazyLock<Regex> = LazyLock::new(|| re(r"[\s?#]"));

/// `text` without `prefix` when it starts with it, whatever the case (the prefixes are ASCII).
fn strip_prefix_ci<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &text[prefix.len()..])
}

/// A repo reference ("owner/repo", "gitlab:group/repo", "forgejo:codeberg.org/o/r") → host + path; None =
/// unsupported.
pub fn parse_repo_ref(reference: &str, host_field: Option<&str>) -> Option<RepoRef> {
    let mut host = host_field
        .map(str::to_lowercase)
        .unwrap_or_else(|| "github".to_string());
    let mut repo = URL_SCHEME.replace(js_trim(reference), "").into_owned();
    let prefixed = HOST_PREFIX
        .captures(&repo)
        .map(|m| (m[1].to_lowercase(), m[2].to_string()));
    if let Some((prefix, rest)) = prefixed {
        host = prefix;
        repo = rest;
    } else if let Some(rest) = strip_prefix_ci(&repo, "github.com/") {
        host = "github".to_string();
        repo = rest.to_string();
    } else if let Some(rest) = strip_prefix_ci(&repo, "gitlab.com/") {
        host = "gitlab".to_string();
        repo = rest.to_string();
    } else if let Some(rest) = strip_prefix_ci(&repo, "codeberg.org/") {
        host = "codeberg".to_string();
        repo = rest.to_string();
    }
    if host == "forgejo" {
        // RecompLauncher's "forgejo:<server>/<owner>/<repo>": only Codeberg's server is supported.
        let rest = CODEBERG_SERVER.captures(&repo)?[1].to_string();
        host = "codeberg".to_string();
        repo = rest;
    }
    let repo = GIT_SUFFIX
        .replace(&repo, "")
        .trim_end_matches('/')
        .to_string();
    let host = match host.as_str() {
        "github" => Host::Github,
        "gitlab" => Host::Gitlab,
        "codeberg" => Host::Codeberg,
        _ => return None,
    };
    let parts: Vec<&str> = repo.split('/').collect();
    if parts.len() < 2
        || parts
            .iter()
            .any(|p| p.is_empty() || *p == "." || *p == ".." || REPO_PART_BAD.is_match(p))
    {
        return None;
    }
    if host != Host::Gitlab && parts.len() != 2 {
        return None;
    }
    Some(RepoRef { host, repo })
}

/// "host:owner/repo" lower case: the key of a repository (RecompCatalog.by_repo), and an added recompilation's id.
pub fn repo_key(host: Host, repo: &str) -> String {
    format!("{}:{}", host.as_str(), repo).to_lowercase()
}

pub fn repo_url_of(host: Host, repo: &str) -> String {
    let base = match host {
        Host::Github => "https://github.com",
        Host::Gitlab => "https://gitlab.com",
        Host::Codeberg => "https://codeberg.org",
    };
    format!("{base}/{repo}")
}

static INSTALLER_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)(?:setup|install(?:er)?)[^/]*\.(?:exe|msi)$|\.msi$"));
static EXE_NAME: LazyLock<Regex> = LazyLock::new(|| re(r#"(?i)^[^<>:"|?*]+\.(?:exe|bat|cmd)$"#));

/// Whether a slash-separated relative path goes through "..".
fn has_parent_part(rel: &str) -> bool {
    rel.split('/').any(|p| p == "..")
}

/// A program to start, as the catalogs give it: a relative path or bare name of an .exe/.bat/.cmd, never prose.
fn clean_exe(v: &Value) -> Option<String> {
    let s = str_of(v)?;
    if utf16_len(s) > 200 || !EXE_NAME.is_match(s) {
        return None;
    }
    if s.split(char::is_whitespace)
        .filter(|w| !w.is_empty())
        .count()
        > 6
    {
        return None;
    }
    let rel = s.replace('\\', "/");
    let rel = rel.strip_prefix("./").unwrap_or(&rel);
    if rel.starts_with('/') || has_parent_part(rel) {
        return None;
    }
    Some(rel.to_string())
}

static DIGITS: LazyLock<Regex> = LazyLock::new(|| re(r"[0-9]+"));

/// Numeric parts of a version tag ("v1.2.10-beta3" → [1, 2, 10, 3]), for choosing the newer of two catalog tags.
fn version_parts(tag: &str) -> Vec<f64> {
    DIGITS
        .find_iter(tag)
        .map(|m| m.as_str().parse::<f64>().unwrap_or(f64::INFINITY))
        .collect()
}

/// A tag without its leading "v", lower case.
fn bare_tag(tag: &str) -> String {
    let rest = match tag.chars().next() {
        Some('v' | 'V') => &tag[1..],
        _ => tag,
    };
    rest.to_lowercase()
}

/// >0 when `a` is the newer tag, <0 when `b` is, 0 when equal or not comparable.
fn compare_tags(a: &str, b: &str) -> f64 {
    let na = bare_tag(a);
    let nb = bare_tag(b);
    if na == nb {
        return 0.0;
    }
    let pa = version_parts(&na);
    let pb = version_parts(&nb);
    if pa.is_empty() || pb.is_empty() {
        return 0.0;
    }
    for i in 0..pa.len().max(pb.len()) {
        let d = pa.get(i).copied().unwrap_or(0.0) - pb.get(i).copied().unwrap_or(0.0);
        // A NaN difference (two parts too long to tell apart) is "no difference", as in JS (`if (d)`).
        if d != 0.0 && !d.is_nan() {
            return d;
        }
    }
    0.0
}

fn same_tag(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) if !a.is_empty() && !b.is_empty() => bare_tag(a) == bare_tag(b),
        _ => false,
    }
}

/// A "*" wildcard asset pattern (RecompLauncher) tested against an exact asset name.
fn pattern_matches(pattern: &str, name: &str) -> bool {
    let body = pattern
        .split('*')
        .map(regex::escape)
        .collect::<Vec<_>>()
        .join(".*");
    Regex::new(&format!("(?i)^{body}$")).is_ok_and(|re| re.is_match(name))
}

fn completeness_of(text: &str) -> Option<Completeness> {
    match text {
        "playable" => Some(Completeness::Playable),
        "mostly" => Some(Completeness::Mostly),
        "partial" => Some(Completeness::Partial),
        "wip" => Some(Completeness::Wip),
        _ => None,
    }
}

// The words are read in PlayOut's language when a catalog is built, not when this module loads.
fn completeness_tag(completeness: Completeness) -> String {
    t_main(
        match completeness {
            Completeness::Playable => "mainRecomp.tags.playable",
            Completeness::Mostly => "mainRecomp.tags.mostly",
            Completeness::Partial => "mainRecomp.tags.partial",
            Completeness::Wip => "mainRecomp.tags.wip",
        },
        None,
    )
}

/// decomp-buddy's facts.features keys, as feature lines when RecompLauncher has none.
fn db_feature(key: &str) -> Option<String> {
    let key = match key {
        "fps60" => "mainRecomp.features.fps60",
        "widescreen" => "mainRecomp.features.widescreen",
        "hd" => "mainRecomp.features.hd",
        "mods" => "mainRecomp.features.mods",
        "online" => "mainRecomp.features.online",
        "coop" => "mainRecomp.features.coop",
        "raytracing" => "mainRecomp.features.raytracing",
        _ => return None,
    };
    Some(t_main(key, None)).filter(|line| !line.is_empty())
}

// --- game-file needs ---------------------------------------------------------------------------------------------

/// A need before it has its id (`Omit<GameFileNeed, 'id'>`: `id` stays empty until [`with_ids`]).
type NeedDraft = GameFileNeed;

fn need_kind_of(text: &str) -> Option<GameFileNeedKind> {
    match text {
        "game" => Some(GameFileNeedKind::Game),
        "bios" => Some(GameFileNeedKind::Bios),
        "dlc" => Some(GameFileNeedKind::Dlc),
        "update" => Some(GameFileNeedKind::Update),
        "other" => Some(GameFileNeedKind::Other),
        _ => None,
    }
}

/// A hash algorithm PlayOut checks, with the length of its hex text.
fn hash_algo_of(text: &str) -> Option<(GameFileHashAlgo, usize)> {
    match text {
        "sha1" => Some((GameFileHashAlgo::Sha1, 40)),
        "md5" => Some((GameFileHashAlgo::Md5, 32)),
        "crc32" => Some((GameFileHashAlgo::Crc32, 8)),
        "sha256" => Some((GameFileHashAlgo::Sha256, 64)),
        _ => None,
    }
}

/// decomp-buddy's accepted_formats sometimes lists "folder" next to the extensions.
static FOLDER_WORDS: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^\.?(?:folder|directory|dir|extracted)$"));
static EXTENSION: LazyLock<Regex> = LazyLock::new(|| re(r"^\.[a-z0-9]{1,8}$"));
static HEX: LazyLock<Regex> = LazyLock::new(|| re(r"^[0-9a-f]+$"));
static SHA256_HEX: LazyLock<Regex> = LazyLock::new(|| re(r"^[0-9a-f]{64}$"));

fn clean_formats(v: &Value) -> Vec<String> {
    let mut out: IndexSet<String> = IndexSet::new();
    for f in strings(v) {
        if FOLDER_WORDS.is_match(&f) {
            continue;
        }
        let ext = if f.starts_with('.') {
            f.to_lowercase()
        } else {
            format!(".{f}").to_lowercase()
        };
        if EXTENSION.is_match(&ext) {
            out.insert(ext);
        }
    }
    out.into_iter().collect()
}

/// (algorithm, value) pairs as the catalogs give them → the known good dumps PlayOut can check.
fn clean_hash_pairs<'a>(
    pairs: impl Iterator<Item = (Option<&'a str>, Option<&'a str>)>,
) -> Vec<GameFileHash> {
    let mut out: Vec<GameFileHash> = Vec::new();
    for (algo, value) in pairs {
        let (Some(algo), Some(value)) = (algo, value) else {
            continue;
        };
        let value = value.to_lowercase();
        let Some((algo, length)) = hash_algo_of(&algo.to_lowercase()) else {
            continue;
        };
        if !HEX.is_match(&value) || value.len() != length {
            continue;
        }
        if !out.iter().any(|x| x.algo == algo && x.value == value) {
            out.push(GameFileHash { algo, value });
        }
    }
    out
}

fn clean_hashes(v: &Value) -> Vec<GameFileHash> {
    clean_hash_pairs(arr(v).iter().map(|h| {
        let o = obj(h);
        (str_of(field(o, "algo")), str_of(field(o, "value")))
    }))
}

static FLAG_IN_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    // The JS pattern ends with a look-ahead; consuming the character instead finds the same flag (the flag's own
    // characters are never one of the closing ones, so a shorter flag cannot match either).
    re(r#"(?i)(?:^|[\s`'"(])(--[a-z][a-z0-9_-]*)(?:[\s=`'")]|$)"#)
});

/// A command-line flag the notes name ("pass it with --rom <path>"); double-dash flags only, to stay safe.
fn flag_from_text(texts: &[Option<&str>]) -> String {
    for t in texts.iter().flatten() {
        if let Some(m) = FLAG_IN_TEXT.captures(t) {
            return m[1].to_string();
        }
    }
    String::new()
}

static OPTIONAL_WORD: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)(?-u:\b)optional(?-u:\b)"));

fn looks_optional(texts: &[&str]) -> bool {
    texts.iter().any(|t| OPTIONAL_WORD.is_match(t))
}

static GAME_FILES_NAME: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^game files$"));
static DRIVE_PREFIX: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^[a-z]:"));
static LEADING_DOT_SLASHES: LazyLock<Regex> = LazyLock::new(|| re(r"^\./+"));
static FOLDER_IN_TEXT: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)(?-u:\b)(folder|directory|extracted)(?-u:\b)"));
static ANY_REGION: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^(?:any|all|none|n/a|unknown|region[- ]free)$"));

/// A folder of the install as the catalogs name it: slashes, no leading "./", no trailing slash, "." when empty.
fn relative_folder(text: &str) -> String {
    let slashed = text.replace('\\', "/");
    let rel = LEADING_DOT_SLASHES
        .replace(&slashed, "")
        .trim_end_matches('/')
        .to_string();
    if rel.is_empty() {
        ".".to_string()
    } else {
        rel
    }
}

/// Whether a relative folder leaves the install (absolute, on a drive, or through "..").
fn leaves_install(rel: &str) -> bool {
    rel.starts_with('/') || DRIVE_PREFIX.is_match(rel) || has_parent_part(rel)
}

/// One decomp-buddy plan `game_files[]` item → a need (without its id).
fn need_from_plan(raw: &Value) -> Option<NeedDraft> {
    let f = Some(obj(raw)?);
    let label =
        string_of(field(f, "label")).unwrap_or_else(|| t_main("mainRecomp.files.gameFiles", None));
    let description = string_of(field(f, "description")).unwrap_or_default();
    let notes = str_of(field(f, "notes"));
    let kind = str_of(field(f, "kind"))
        .and_then(|k| need_kind_of(&k.to_lowercase()))
        .unwrap_or(GameFileNeedKind::Other);
    let formats = clean_formats(field(f, "accepted_formats"));
    let provided = str_of(field(f, "how_provided"));
    let drop_into = str_of(field(f, "drop_into"));
    let mut how = GameFileHow::Self_;
    let mut folder: Option<String> = None;
    let mut flag: Option<String> = None;
    if provided == Some("folder") {
        // "Game Files" is decomp-buddy's name for the recomp's own picker, not a folder.
        if let Some(drop_into) = drop_into.filter(|d| !GAME_FILES_NAME.is_match(d)) {
            let rel = relative_folder(drop_into);
            if !leaves_install(&rel) {
                how = GameFileHow::Folder;
                folder = Some(rel);
            }
        }
    } else if provided == Some("command_line") {
        how = GameFileHow::Flag;
        flag = Some(flag_from_text(&[
            notes,
            Some(description.as_str()).filter(|d| !d.is_empty()),
        ]));
    }
    let text = format!("{label} {description}");
    let folder_listed = strings(field(f, "accepted_formats"))
        .iter()
        .any(|x| FOLDER_WORDS.is_match(x));
    let accepts = if folder_listed {
        if formats.is_empty() {
            GameFileAccepts::Folder
        } else {
            GameFileAccepts::Either
        }
    } else if formats.is_empty() && FOLDER_IN_TEXT.is_match(&text) {
        GameFileAccepts::Either
    } else {
        GameFileAccepts::File
    };
    let optional = kind == GameFileNeedKind::Dlc || looks_optional(&[&label, &description]);
    let file_name = str_of(field(f, "expected_filename"))
        .filter(|name| !name.contains(['\\', '/']))
        .map(str::to_string);
    let region = str_of(field(f, "expected_region"))
        .filter(|region| !ANY_REGION.is_match(region))
        .map(str::to_string);
    Some(GameFileNeed {
        id: String::new(),
        description: if !description.is_empty() {
            description
        } else {
            notes.map(str::to_string).unwrap_or_else(|| label.clone())
        },
        label,
        kind,
        how,
        accepts,
        formats,
        folder,
        file_name,
        into_folder: None,
        flag,
        env: None,
        optional,
        hashes: clean_hashes(field(f, "expected_hashes")),
        region,
        serial: string_of(field(f, "expected_serial")),
    })
}

/// N64 header region letters RecompLauncher uses ("E" = USA, "P" = Europe, "J" = Japan).
fn n64_region(letter: char) -> Option<&'static str> {
    match letter {
        'E' => Some("USA"),
        'P' => Some("Europe"),
        'J' => Some("Japan"),
        'U' => Some("Australia"),
        _ => None,
    }
}

fn rl_region(region: Option<&str>, system_id: Option<&str>) -> Option<String> {
    let region = region?;
    if utf16_len(region) > 3 {
        return Some(region.to_string());
    }
    if system_id == Some("n64") {
        let names: Option<Vec<&str>> = region.chars().map(n64_region).collect();
        return names.map(|names| names.join(" or "));
    }
    None
}

static FOLDER_WORD: LazyLock<Regex> = LazyLock::new(|| re(r"(?-u:\b)folder(?-u:\b)"));
static FILE_WORD: LazyLock<Regex> = LazyLock::new(|| re(r"(?-u:\b)(file|iso|image)(?-u:\b)"));
static ISO_WORD: LazyLock<Regex> = LazyLock::new(|| re(r"(?-u:\b)iso(?-u:\b)"));
static OPTIONAL_FIRST: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^\s*optional(?-u:\b)"));

/// RecompLauncher `boot.files` (one object, sometimes a list) → needs. None = it says nothing; empty = nothing
/// needed.
fn needs_from_rl(raw: &Value, game: &str, system_id: Option<&str>) -> Option<Vec<NeedDraft>> {
    let items: Vec<&Obj> = match raw {
        Value::Array(list) => list.iter().filter_map(obj).collect(),
        other => obj(other).into_iter().collect(),
    };
    if items.is_empty() {
        return None;
    }
    let your_copy = || {
        t_main(
            "mainRecomp.files.yourCopy",
            Some(&translate_vars! { "game" => game }),
        )
    };
    let mut out: Vec<NeedDraft> = Vec::new();
    for f in items {
        let f = Some(f);
        let how_raw = str_of(field(f, "how"))
            .map(str::to_lowercase)
            .unwrap_or_else(|| "unknown".to_string());
        if how_raw == "none" {
            continue;
        }
        let what = string_of(field(f, "what")).unwrap_or_else(your_copy);
        let flag_raw: Option<String> = field(f, "flag").as_str().map(|s| js_trim(s).to_string());
        let env = str_of(field(f, "env"));
        let folder_raw = str_of(field(f, "folder"));
        let flag_given = flag_raw.as_deref().is_some_and(|flag| !flag.is_empty());
        let how = if how_raw == "folder" && folder_raw.is_some() {
            GameFileHow::Folder
        } else if how_raw == "flag" && flag_raw.is_some() {
            GameFileHow::Flag
        } else if how_raw == "env" && env.is_some() {
            GameFileHow::Env
        } else if how_raw == "unknown" && flag_given {
            GameFileHow::Flag
        } else if how_raw == "unknown" && env.is_some() {
            GameFileHow::Env
        } else {
            // 'self', 'setup' (the game's own setup asks), unknown
            GameFileHow::Self_
        };
        let accepts_text = str_of(field(f, "accepts"))
            .map(str::to_lowercase)
            .unwrap_or_else(|| "file".to_string());
        let folder_ok = FOLDER_WORD.is_match(&accepts_text);
        let file_ok = FILE_WORD.is_match(&accepts_text);
        // A disc image the recomp wants extracted ("extract": "xdvdfs" / "iso9660"): PlayOut does not extract
        // images, so only the extracted folder is taken (a raw .iso copied in would not be found).
        let extract = str_of(field(f, "extract"));
        let accepts = if extract.is_some() && folder_ok {
            GameFileAccepts::Folder
        } else if folder_ok && file_ok {
            GameFileAccepts::Either
        } else if folder_ok {
            GameFileAccepts::Folder
        } else {
            GameFileAccepts::File
        };
        let formats = if accepts != GameFileAccepts::Folder && ISO_WORD.is_match(&accepts_text) {
            vec![".iso".to_string()]
        } else {
            Vec::new()
        };
        let optional = OPTIONAL_FIRST.is_match(&what);
        let description = match extract {
            Some(tool) if accepts == GameFileAccepts::Folder && file_ok => t_main(
                "mainRecomp.files.extractFirst",
                Some(&translate_vars! { "what" => what.as_str(), "tool" => tool }),
            ),
            _ => what,
        };
        let sha256_values: Vec<&str> = match field(f, "sha256") {
            Value::Array(list) => list.iter().filter_map(str_of).collect(),
            other => str_of(other).into_iter().collect(),
        };
        let mut need = GameFileNeed {
            id: String::new(),
            label: your_copy(),
            description,
            kind: if str_of(field(f, "role")) == Some("update") {
                GameFileNeedKind::Update
            } else {
                GameFileNeedKind::Game
            },
            how,
            accepts,
            formats,
            folder: None,
            file_name: None,
            into_folder: None,
            flag: None,
            env: None,
            optional,
            hashes: clean_hash_pairs(
                sha256_values
                    .into_iter()
                    .map(|value| (Some("sha256"), Some(value))),
            ),
            region: None,
            serial: None,
        };
        if let (GameFileHow::Folder, Some(folder_raw)) = (how, folder_raw) {
            let rel = relative_folder(folder_raw);
            if leaves_install(&rel) {
                need.how = GameFileHow::Self_;
            } else {
                need.folder = Some(rel);
            }
        }
        if need.how == GameFileHow::Flag {
            need.flag = Some(flag_raw.clone().unwrap_or_default());
        }
        if need.how == GameFileHow::Env {
            if let Some(env) = env {
                need.env = Some(env.to_string());
            }
        }
        let contains = strings(field(f, "contains"));
        if accepts == GameFileAccepts::File {
            if let Some(first) = contains.first().filter(|c| !c.contains(['\\', '/'])) {
                need.file_name = Some(first.clone());
            }
        }
        // The folder's own files ("default.xex", a .cue) belong straight in `folder`, not in a subfolder named
        // after the picked one.
        if need.how == GameFileHow::Folder
            && accepts == GameFileAccepts::Folder
            && (!contains.is_empty() || extract.is_some())
        {
            need.into_folder = Some(true);
        }
        need.region = rl_region(str_of(field(f, "region")), system_id);
        out.push(need);
    }
    Some(out)
}

/// Gives needs stable ids: the first of each kind is the kind ("game", "bios"), later ones "game-2", ...
fn with_ids(needs: Vec<NeedDraft>) -> Vec<GameFileNeed> {
    let mut seen: HashMap<GameFileNeedKind, u32> = HashMap::new();
    needs
        .into_iter()
        .map(|mut n| {
            let count = seen.entry(n.kind).or_insert(0);
            *count += 1;
            n.id = if *count == 1 {
                n.kind.as_str().to_string()
            } else {
                format!("{}-{}", n.kind.as_str(), count)
            };
            n
        })
        .collect()
}

/// Whether an optional text is missing or empty (JS `!text`).
fn blank(text: &Option<String>) -> bool {
    text.as_deref().map_or(true, str::is_empty)
}

/// Both catalogs' needs → one list. RecompLauncher's `boot.files` is curated, so it decides how the main game copy
/// is provided (or that nothing is needed); decomp-buddy keeps its hashes, serial and formats on that game need,
/// and adds the BIOS / DLC / update needs RecompLauncher does not describe.
fn merge_needs(db: &[NeedDraft], rl: Option<&[NeedDraft]>) -> Vec<GameFileNeed> {
    let Some(rl) = rl else {
        return with_ids(db.to_vec());
    };
    if rl.is_empty() {
        return Vec::new();
    }
    let db_game = db.iter().find(|n| n.kind == GameFileNeedKind::Game);
    let mut merged: Vec<NeedDraft> = rl
        .iter()
        .map(|n| {
            let Some(db_game) = db_game.filter(|_| n.kind == GameFileNeedKind::Game) else {
                return n.clone();
            };
            let mut m = n.clone();
            m.label = db_game.label.clone();
            if m.hashes.is_empty() {
                m.hashes = db_game.hashes.clone();
            }
            if !db_game.formats.is_empty() && m.accepts != GameFileAccepts::Folder {
                m.formats = db_game.formats.clone();
            }
            if blank(&m.region) && !blank(&db_game.region) {
                m.region = db_game.region.clone();
            }
            if !blank(&db_game.serial) {
                m.serial = db_game.serial.clone();
            }
            if blank(&m.file_name)
                && !blank(&db_game.file_name)
                && m.how == GameFileHow::Folder
                && m.into_folder != Some(true)
            {
                m.file_name = db_game.file_name.clone();
            }
            m
        })
        .collect();
    merged.extend(
        db.iter()
            .filter(|n| n.kind != GameFileNeedKind::Game)
            .cloned(),
    );
    with_ids(merged)
}

// --- intermediate records ----------------------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct DbPart {
    game: String,
    console_text: String,
    tag: Option<String>,
    asset: Option<String>,
    exe: Option<String>,
    sha256: Option<String>,
    size: Option<u64>,
    needs: Vec<NeedDraft>,
    notes: Vec<String>,
    save_paths: Vec<String>,
    completeness: Option<Completeness>,
    archived: bool,
    license: Option<String>,
    features: Vec<String>,
}

/// RecompLauncher's virus-scanned Windows file of an app.
#[derive(Debug, Clone)]
struct ScannedFile {
    name: String,
    sha256: String,
}

#[derive(Debug, Clone)]
struct RlPart {
    rl_id: String,
    name: Option<String>,
    game: Option<String>,
    origin: Option<String>,
    /// The game's name in RecompLauncher's game database record of the app (`about`, from IGDB), with the system
    /// groups of the platforms that record lists. It can name the game by another region's title than `game` does.
    about_name: Option<String>,
    about_groups: Vec<String>,
    blurb: Option<String>,
    description: Option<String>,
    features: Vec<String>,
    tags: Vec<String>,
    stars: Option<u64>,
    downloads: Option<u64>,
    released: Option<String>,
    /// When RecompLauncher added it to its list (ISO date or time).
    added: Option<String>,
    size: Option<u64>,
    icon: Option<String>,
    cover: Option<String>,
    hero: Option<String>,
    license: Option<String>,
    author: Option<String>,
    asset_pattern: Option<String>,
    tag: Option<String>,
    scanned_windows: Option<ScannedFile>,
    exe: Option<String>,
    needs: Option<Vec<NeedDraft>>,
    player_note: Option<String>,
    needs_text: Option<String>,
    installer: bool,
    archived: bool,
    windows: bool,
    /// The game's Xbox 360 title id (8 hex digits, upper case) and its user data folder template, for one-game apps.
    title_id: Option<String>,
    achievements_folder: Option<String>,
}

impl RlPart {
    fn game_text(&self) -> RlGameText<'_> {
        RlGameText {
            game: self.game.as_deref(),
            name: self.name.as_deref(),
            blurb: self.blurb.as_deref(),
            description: self.description.as_deref(),
        }
    }
}

/// Repo-level RecompLauncher facts (`Pick<RlPart, 'stars' | 'downloads' | 'license' | 'author' | 'archived'>`).
#[derive(Debug, Clone)]
struct RlRepoFacts {
    stars: Option<u64>,
    downloads: Option<u64>,
    license: Option<String>,
    author: Option<String>,
    archived: bool,
}

impl RlRepoFacts {
    fn of(part: &RlPart) -> Self {
        RlRepoFacts {
            stars: part.stars,
            downloads: part.downloads,
            license: part.license.clone(),
            author: part.author.clone(),
            archived: part.archived,
        }
    }
}

/// decomp-buddy's finds.json record of a repository.
#[derive(Debug, Clone)]
struct Finds {
    /// "Owner/Repo" as the project spells it (plans.json keys are lowercase).
    repo: String,
    title: Option<String>,
    console: Option<String>,
    notes: Option<String>,
    boxart: Option<String>,
    /// When decomp-buddy added it to its list, and when its project last released (ISO times).
    added_at: Option<String>,
    updated_at: Option<String>,
}

#[derive(Debug, Clone)]
struct Draft {
    id: String,
    host: Host,
    repo: String,
    /// One game of a multi-game repo (RecompLauncher's per-app fields then only apply when matched to this game).
    multi: bool,
    db: Option<DbPart>,
    finds: Option<Finds>,
    rl: Option<RlPart>,
    /// Repo-level RecompLauncher facts for a multi-game repo it lists as one app.
    rl_repo: Option<RlRepoFacts>,
    rl_ids: Vec<String>,
}

static HTTP_URL: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^https?://"));

fn http_url(v: &Value) -> Option<String> {
    str_of(v)
        .filter(|s| HTTP_URL.is_match(s))
        .map(str::to_string)
}

/// `Date.UTC(2021, 0, 1)`.
const LIST_DATES_START_MS: i64 = 1_609_459_200_000;

/// A catalog date as an ISO time, or None. Dates before the catalogs existed are placeholders (RecompLauncher files
/// apps it could not date under 2020-01-01), not real "added" or "updated" dates.
pub fn list_date(v: &Value) -> Option<String> {
    let at = js_date_parse(str_of(v)?)?;
    (at.timestamp_millis() >= LIST_DATES_START_MS).then(|| to_iso_string(&at))
}

/// Any parseable date as an ISO time (release dates may be old), or None.
fn iso_date(text: Option<&str>) -> Option<String> {
    let text = js_trim(text?);
    if text.is_empty() {
        return None;
    }
    js_date_parse(text).map(|at| to_iso_string(&at))
}

/// The earliest / latest of some ISO times (missing ones skipped).
fn earliest(xs: &[Option<&str>]) -> Option<String> {
    xs.iter()
        .flatten()
        .filter(|x| !x.is_empty())
        .min()
        .map(|x| x.to_string())
}
fn latest(xs: &[Option<&str>]) -> Option<String> {
    xs.iter()
        .flatten()
        .filter(|x| !x.is_empty())
        .max()
        .map(|x| x.to_string())
}

// --- reading the two catalogs ------------------------------------------------------------------------------------

fn read_finds(finds: Option<&Value>) -> IndexMap<String, Finds> {
    let mut out: IndexMap<String, Finds> = IndexMap::new();
    for g in arr(field(finds.and_then(obj), "games")) {
        let Some(o) = obj(g) else {
            continue;
        };
        let o = Some(o);
        let Some(reference) = str_of(field(o, "repo")) else {
            continue;
        };
        let Some(parsed) = parse_repo_ref(reference, None) else {
            continue;
        };
        out.insert(
            repo_key(parsed.host, &parsed.repo),
            Finds {
                repo: parsed.repo,
                title: string_of(field(o, "title")),
                console: string_of(field(o, "console")),
                notes: string_of(field(o, "notes")),
                boxart: http_url(field(o, "boxartUrl")),
                added_at: list_date(field(o, "addedAt")),
                updated_at: iso_date(str_of(field(o, "updatedAt"))),
            },
        );
    }
    out
}

static PLAYOUT_STEP: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)(?-u:\b)(download|extract|unzip|unpack|decompress)(?-u:\b)"));
static START_STEP: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^(run|launch|start|open|double[- ]click)(?-u:\b)"));

/// One Windows game of a plan → its decomp-buddy part, or None when there is no prebuilt download.
fn db_part_of(plan: &Obj, game: &Obj) -> Option<DbPart> {
    let plan = Some(plan);
    let game = Some(game);
    let build = Some(obj(field(game, "build"))?);
    if str_of(field(build, "method")) != Some("release") {
        return None;
    }
    let mut asset = string_of(field(build, "release_asset"));
    let mut tag = string_of(field(build, "release_tag")).or_else(|| string_of(field(plan, "tag")));
    let scanned = obj(field(build, "scanned"));
    let mut sha256 = str_of(field(scanned, "sha256")).map(str::to_lowercase);
    let mut size = whole(field(scanned, "size"));
    if str_of(field(build, "gone")).is_some() {
        // The scanned file was taken down; a newer release decomp-buddy saw (not yet scanned) can stand in.
        let next = obj(field(build, "next"));
        asset = string_of(field(next, "release_asset"));
        tag = string_of(field(next, "release_tag"));
        sha256 = None;
        size = None;
    }
    let (Some(asset), Some(tag)) = (asset, tag) else {
        return None;
    };
    // decomp-buddy files some Android APKs and Linux AppImages under its Windows target: nothing to install here.
    if not_for_windows(&asset) {
        return None;
    }
    let sha256 = sha256.filter(|sha| SHA256_HEX.is_match(sha));
    let facts = obj(field(plan, "facts"));
    let completeness_raw = str_of(field(facts, "completeness"));
    let mut save_paths: Vec<String> = Vec::new();
    for s in arr(field(facts, "save_paths")) {
        let o = obj(s);
        let platform = str_of(field(o, "platform")).map(str::to_lowercase);
        let Some(path) = str_of(field(o, "path")) else {
            continue;
        };
        if matches!(platform.as_deref(), Some("windows" | "any"))
            && utf16_len(path) <= 260
            && !save_paths.iter().any(|p| p == path)
        {
            save_paths.push(path.to_string());
        }
    }
    // PORT-NOTE: the TypeScript looked the keys up in a plain object, so a key named like an Object.prototype
    // member ("constructor") put a function among the feature lines; only the seven known keys count here.
    let features: Vec<String> = obj(field(facts, "features"))
        .map(|features| features.keys().filter_map(|k| db_feature(k)).collect())
        .unwrap_or_default();
    let needs: Vec<NeedDraft> = arr(field(game, "game_files"))
        .iter()
        .filter_map(need_from_plan)
        .collect();
    // First-run steps PlayOut does itself (download, extract, start the program) are left out.
    let mut notes: Vec<String> = strings(field(game, "first_run"))
        .into_iter()
        .filter(|s| !PLAYOUT_STEP.is_match(s) && !START_STEP.is_match(s))
        .collect();
    notes.extend(strings(field(game, "notes")));
    Some(DbPart {
        game: string_of(field(game, "game_title")).unwrap_or_default(),
        console_text: string_of(field(game, "console")).unwrap_or_default(),
        tag: Some(tag),
        asset: Some(asset),
        exe: clean_exe(field(build, "executable")),
        sha256,
        size,
        needs,
        notes,
        save_paths,
        completeness: completeness_raw.and_then(|c| completeness_of(&c.to_lowercase())),
        archived: is_true(field(obj(field(facts, "health")), "archived")),
        license: string_of(field(obj(field(plan, "trust")), "license")),
        features,
    })
}

fn is_taken_down(plan: &Obj) -> bool {
    let facts = obj(field(Some(plan), "facts"));
    is_true(field(obj(field(facts, "health")), "dmca")) || truthy(field(facts, "takedown"))
}

static HEX_PREFIX: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^0x"));
static TITLE_ID: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^[0-9a-f]{8}$"));

/// An Xbox 360 title id as 8 upper-case hex digits, else None.
fn title_id_of(v: &Value) -> Option<String> {
    let s = HEX_PREFIX.replace(str_of(v)?, "");
    TITLE_ID.is_match(&s).then(|| s.to_uppercase())
}

/// A folder template from the catalog (a short path, one line), else None.
fn folder_template(v: &Value) -> Option<String> {
    str_of(v)
        .filter(|s| utf16_len(s) <= 260 && !s.contains(['\r', '\n']))
        .map(str::to_string)
}

/// `a ?? b` of two JSON values (null and missing are the same here).
fn or_value<'a>(a: &'a Value, b: &'a Value) -> &'a Value {
    if a.is_null() {
        b
    } else {
        a
    }
}

fn rl_part_of(app: &Obj, game: Option<&str>, art: Option<&Obj>, system_id: Option<&str>) -> RlPart {
    let app = Some(app);
    let boot = obj(field(app, "boot"));
    let assets = obj(field(app, "assets"));
    let files_win = obj(field(obj(field(app, "files")), "windows"));
    let win_name = str_of(field(files_win, "name"));
    let win_sha = str_of(field(files_win, "sha256")).map(str::to_lowercase);
    let windows_asset = str_of(field(assets, "windows")).filter(|name| !not_for_windows(name));
    let systems: Vec<String> = strings(field(app, "systems"))
        .iter()
        .map(|s| s.to_lowercase())
        .collect();
    let installer_boot = obj(field(boot, "installer"));
    let game_name: String = game
        .map(str::to_string)
        .or_else(|| string_of(field(app, "game")))
        .unwrap_or_default();
    // The app's database record describes the app as a whole: not one game of a multi-game app (`game` given).
    let about = if game.is_none() {
        obj(field(app, "about"))
    } else {
        None
    };
    // Older catalogs put the title id and folder in an `achievements` object.
    let achievements_info = obj(field(app, "achievements"));
    let scanned_windows = match (win_name, win_sha) {
        (Some(name), Some(sha256))
            if SHA256_HEX.is_match(&sha256) && str_of(field(files_win, "scan")) != Some("red") =>
        {
            Some(ScannedFile {
                name: name.to_string(),
                sha256,
            })
        }
        _ => None,
    };
    RlPart {
        rl_id: string_of(field(app, "id")).unwrap_or_default(),
        name: string_of(field(app, "name")),
        game: Some(game_name.clone()).filter(|g| !g.is_empty()),
        origin: string_of(field(app, "origin")),
        about_name: string_of(field(about, "name")),
        about_groups: strings(field(about, "platforms"))
            .iter()
            .filter_map(|p| console_system(p).map(|sys| group_of(&sys.system_id)))
            .collect(),
        blurb: string_of(field(app, "blurb")),
        description: string_of(field(app, "description")),
        features: strings(field(app, "features")),
        tags: strings(field(app, "tags")),
        stars: whole(field(app, "stars")),
        downloads: whole(field(app, "downloads")),
        released: string_of(field(app, "released")),
        added: list_date(field(app, "added")),
        size: parse_size(field(app, "size")),
        icon: http_url(field(art, "icon")).or_else(|| http_url(field(app, "icon"))),
        cover: http_url(field(art, "cover")).or_else(|| http_url(field(app, "cover"))),
        hero: http_url(field(art, "hero")).or_else(|| http_url(field(app, "hero"))),
        license: string_of(field(app, "license")),
        author: string_of(field(app, "author")),
        asset_pattern: windows_asset.map(str::to_string),
        tag: string_of(field(app, "tag")),
        scanned_windows,
        exe: clean_exe(field(boot, "start"))
            .or_else(|| clean_exe(field(installer_boot, "then_start"))),
        needs: boot
            .and_then(|boot| needs_from_rl(field(Some(boot), "files"), &game_name, system_id)),
        player_note: string_of(field(boot, "player_note")),
        needs_text: string_of(field(app, "needs")),
        installer: is_true(field(app, "installer"))
            || str_of(field(boot, "kind")) == Some("installer"),
        archived: is_true(field(app, "archived")),
        windows: systems.iter().any(|s| s == "windows")
            && windows_asset.is_some()
            && !is_true(field(app, "soon")),
        // The app's own (one game): a game of a multi-game app has its own title.
        title_id: if game.is_none() {
            title_id_of(or_value(
                field(app, "title_id"),
                field(achievements_info, "title_id"),
            ))
        } else {
            None
        },
        achievements_folder: if game.is_none() {
            folder_template(or_value(
                field(app, "achievements_folder"),
                field(achievements_info, "folder"),
            ))
        } else {
            None
        },
    }
}

// --- the build ---------------------------------------------------------------------------------------------------

/// The title an entry's recompilations are grouped under: its system's matching group (a DOS and a Windows port of
/// one game are one PC title, every arcade board one arcade title, as the library matcher sees them) and the game's
/// name without a trailing "Version" ("Pokémon Platinum Version" is "Pokemon Platinum").
pub fn entry_title_key(system_id: &str, game: &str) -> String {
    let name = without_version_word(game)
        .map(|t| t.to_string())
        .unwrap_or_else(|| game.to_string());
    title_key_of(&group_of(system_id), &name).to_string()
}

static CONSOLE_NOTE: LazyLock<Regex> = LazyLock::new(|| re(r"\s*[(\[]([^)\]]*)[)\]]\s*$"));
static DEMO_WORD: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)(?-u:\b)demo(?-u:\b)"));

/// A name without trailing bracketed console notes ("GoldenEye 007 (XBLA)" -> "GoldenEye 007"); years, demos stay.
fn without_console_note(name: &str) -> String {
    let mut t = js_trim(name).to_string();
    loop {
        let cut = CONSOLE_NOTE.captures(&t).and_then(|m| {
            let start = m.get(0).map_or(0, |whole| whole.start());
            let inner = &m[1];
            (start != 0 && !DEMO_WORD.is_match(inner) && console_system(inner).is_some())
                .then_some(start)
        });
        match cut {
            Some(start) => t = js_trim(&t[..start]).to_string(),
            None => return t,
        }
    }
}

/// `withoutConsoleNote(name) || name`.
fn bare_name(name: &str) -> String {
    let bare = without_console_note(name);
    if bare.is_empty() {
        name.to_string()
    } else {
        bare
    }
}

/// Other names of an entry's game (RecompEntry.other_names): the name RecompLauncher's game database gives the app,
/// when it is a different one and that record is of a game on the entry's own console. So a recompilation listed
/// under its European name ("Harry Potter and the Philosopher's Stone", Xbox) is also found by the American disc
/// ("... Sorcerer's Stone"). Not for PC originals (a shorter PC name is another game: "Prey (2006)" is not "Prey"),
/// nor for one game of a multi-game repository (the record is the app's).
fn other_names_of(d: &Draft, game: &str, system_id: &str) -> Vec<String> {
    let Some(rl) = d.rl.as_ref() else {
        return Vec::new();
    };
    let Some(about_name) = rl.about_name.as_deref().filter(|n| !n.is_empty()) else {
        return Vec::new();
    };
    if d.multi || system_id == "other" {
        return Vec::new();
    }
    let group = group_of(system_id);
    if group == "pc" || !rl.about_groups.contains(&group) {
        return Vec::new();
    }
    // RecompLauncher itself must place the app on that console (a mod of a later port of the game is not the
    // original).
    let origin = rl
        .origin
        .as_deref()
        .filter(|o| !o.is_empty())
        .and_then(console_system);
    if !origin.is_some_and(|origin| group_of(&origin.system_id) == group) {
        return Vec::new();
    }
    let name = bare_name(about_name);
    let normalized = norm(&name);
    if !normalized.is_empty() && normalized != norm(&bare_name(game)) {
        vec![name]
    } else {
        Vec::new()
    }
}

/// The other sequel-number spelling of an entry's game that the catalogs themselves give this one recompilation:
/// RAC-RS 2 is "Ratchet & Clank 2: Going Commando" in RecompLauncher and plans.json and "Ratchet & Clank: Going
/// Commando (RAC-RS 2)" in decomp-buddy's finds. One project named both ways is the proof that "Base N: Subtitle" and
/// "Base: Subtitle" are one game here (a series can share a subtitle: "SOCOM: U.S. Navy SEALs" and "SOCOM II: U.S.
/// Navy SEALs" are two games), so only such a pair counts (match_.rs `sequel_form`: same base and subtitle, one side
/// numbered). Console games only, never one game of a multi-game repository (finds' title is the repository's).
fn sequel_spellings_of(d: &Draft, game: &str, system_id: &str) -> Vec<String> {
    if d.multi || system_id == "other" || group_of(system_id) == "pc" {
        return Vec::new();
    }
    let Some(own) = sequel_of(&bare_name(game)) else {
        return Vec::new();
    };
    let mut out: Vec<String> = Vec::new();
    let candidates = [
        d.rl.as_ref().and_then(|rl| rl.game.as_deref()),
        d.db.as_ref().map(|db| db.game.as_str()),
        d.finds.as_ref().and_then(|finds| finds.title.as_deref()),
    ];
    for raw in candidates
        .into_iter()
        .flatten()
        .filter(|raw| !raw.is_empty())
    {
        let Some(form) = sequel_of(raw) else {
            continue;
        };
        if form.base != own.base || form.subtitle != own.subtitle {
            continue;
        }
        if form.number.is_none() == own.number.is_none() {
            continue;
        }
        let name = no_brackets(raw).unwrap_or_else(|| js_trim(raw).to_string());
        if !out.iter().any(|n| norm(n) == norm(&name)) {
            out.push(name);
        }
    }
    out
}

/// The words (3+ letters or digits, lowercase, accents dropped) of a text.
fn word_set(text: &str) -> IndexSet<String> {
    NOT_SLUG
        .split(&plain_lower(text))
        .filter(|w| w.len() >= 3 && *w != "the" && *w != "and")
        .map(str::to_string)
        .collect()
}

/// What RecompLauncher says of an app, as [`rl_game_contradicted`] reads it.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct RlGameText<'a> {
    pub game: Option<&'a str>,
    pub name: Option<&'a str>,
    pub blurb: Option<&'a str>,
    pub description: Option<&'a str>,
}

/// RecompLauncher's game for an app that is plainly another game: decomp-buddy names a different one that shares no
/// word with it, and RecompLauncher's own words about the app name decomp-buddy's game and no word of its own
/// ("NeoTS2", listed under "NEO Scavenger", is "A new, open, 64-bit engine for The Sims 2"). Decomp-buddy's game is
/// then the entry's. Never for two spellings of one game (they share a word, or read the same without spaces), when
/// the app's text speaks of its own game, nor when decomp-buddy's "game" is only the project's own name ("Golden
/// Balloon", a Diddy Kong Racing port).
pub fn rl_game_contradicted(rl: Option<RlGameText<'_>>, db_game: Option<&str>) -> bool {
    let Some(rl) = rl else {
        return false;
    };
    let (Some(rl_game), Some(db_game)) = (
        rl.game.filter(|g| !g.is_empty()),
        db_game.filter(|g| !g.is_empty()),
    ) else {
        return false;
    };
    let base = no_brackets(db_game).unwrap_or_else(|| db_game.to_string());
    let theirs = norm(&base);
    if utf16_len(&theirs) < 4 || theirs == norm(rl_game) {
        return false;
    }
    if rl
        .name
        .filter(|name| !name.is_empty())
        .is_some_and(|name| norm(name) == theirs)
    {
        return false;
    }
    let own = word_set(rl_game);
    let db_words = word_set(db_game);
    if own.is_empty() || own.iter().any(|w| db_words.contains(w)) {
        return false;
    }
    let text = format!(
        "{} {}",
        rl.blurb.unwrap_or(""),
        rl.description.unwrap_or("")
    );
    let text_words = word_set(&text);
    norm(&text).contains(&theirs) && !own.iter().any(|w| text_words.contains(w))
}

static NOTHING_NEEDED: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^(none|nothing)(?-u:\b)"));

fn finalize(d: &Draft) -> Option<RecompEntry> {
    let db = d.db.as_ref();
    let rl = d.rl.as_ref();
    let rl_repo: Option<RlRepoFacts> = d.rl_repo.clone().or_else(|| rl.map(RlRepoFacts::of));
    let finds = d.finds.as_ref();
    let repo_name = d.repo.rsplit('/').next().unwrap_or(&d.repo);
    let owner = d.repo.split('/').next().unwrap_or("");

    let rl_game: Option<&str> =
        if rl_game_contradicted(rl.map(RlPart::game_text), db.map(|db| db.game.as_str())) {
            None
        } else {
            rl.and_then(|rl| rl.game.as_deref())
        };
    // `(multi ? db.game ?? rl.game : rlGame ?? db.game) || finds.title || ''`: an empty decomp-buddy name is still
    // "given" to `??`.
    let first: Option<&str> = if d.multi {
        match db {
            Some(db) => Some(db.game.as_str()),
            None => rl.and_then(|rl| rl.game.as_deref()),
        }
    } else {
        rl_game.or(db.map(|db| db.game.as_str()))
    };
    let game = first
        .filter(|g| !g.is_empty())
        .or(finds.and_then(|f| f.title.as_deref()))
        .unwrap_or("");
    if game.is_empty() {
        return None;
    }
    let from_origin = rl
        .and_then(|rl| rl.origin.as_deref())
        .filter(|o| !o.is_empty())
        .and_then(console_system);
    let from_text = db
        .filter(|db| !db.console_text.is_empty())
        .and_then(|db| console_system(&db.console_text));
    let from_finds = finds
        .and_then(|f| f.console.as_deref())
        .filter(|c| !c.is_empty())
        .and_then(console_system);
    // RecompLauncher's console comes first, unless decomp-buddy knows better: of a Wii U game (RecompLauncher files those
    // under 'wii'), when both its lists name one other console that RecompLauncher's game record does not speak against,
    // and of one game of a collection (the origin is the whole app's). Not when decomp-buddy names the origin's console
    // too ("Sega Mega Drive / Genesis or MS-DOS").
    let other_group = |x: &ConsoleSystem| {
        from_origin
            .as_ref()
            .is_some_and(|origin| group_of(&origin.system_id) != group_of(&x.system_id))
    };
    let record =
        |x: &ConsoleSystem| rl.is_some_and(|rl| rl.about_groups.contains(&group_of(&x.system_id)));
    let record_keeps_origin =
        |other: &ConsoleSystem| from_origin.as_ref().is_some_and(record) && !record(other);
    let names_origin = db.zip(from_origin.as_ref()).is_some_and(|(db, origin)| {
        db.console_text
            .split(['/', ','])
            .flat_map(|part| part.split(" or "))
            .filter(|part| !part.to_lowercase().contains("decomp"))
            .filter_map(console_system)
            .any(|named| group_of(&named.system_id) == group_of(&origin.system_id))
    });
    let corrected = from_text
        .as_ref()
        .filter(|text| {
            d.multi
                || from_finds
                    .as_ref()
                    .is_some_and(|finds| group_of(&finds.system_id) == group_of(&text.system_id))
                    && !record_keeps_origin(text)
        })
        .or_else(|| {
            let origin = from_origin.as_ref().filter(|o| o.system_id == "wii");
            let wii_u = |x: &&ConsoleSystem| x.system_id == "wiiu";
            origin.and([&from_text, &from_finds].into_iter().flatten().find(wii_u))
        })
        .filter(|x| other_group(x) && !names_origin)
        .cloned();
    let mut sys = corrected
        .clone()
        .or_else(|| from_origin.clone())
        .or_else(|| from_text.clone())
        .or_else(|| from_finds.clone());
    // RecompLauncher's origin codes are coarse ('pc' for DOS games too, 'arcade' for every board): decomp-buddy's
    // text may name the exact system of that family ("PC (MS-DOS)", "Sega Model 3", "Neo Geo AES").
    if let Some(origin) = from_origin
        .as_ref()
        .filter(|o| corrected.is_none() && group_of(&o.system_id) == o.system_id)
    {
        let exact = [&from_text, &from_finds].into_iter().flatten().find(|x| {
            x.system_id != origin.system_id && group_of(&x.system_id) == origin.system_id
        });
        if let Some(exact) = exact {
            sys = Some(exact.clone());
        }
    }
    let system_id = sys
        .as_ref()
        .map(|s| s.system_id.clone())
        .unwrap_or_else(|| "other".to_string());
    let console_name = sys
        .map(|s| s.console)
        .or_else(|| db.map(|db| db.console_text.clone()))
        .or_else(|| finds.and_then(|f| f.console.clone()))
        .unwrap_or_else(|| display_name("other"));

    // The release to offer: the newer of the two catalogs' tags (equal or not comparable: decomp-buddy's, it was
    // virus-scanned). Its checksum and size only carry over with the catalog that described that exact file.
    // RecompLauncher sometimes names a side piece of the game as its Windows file (its server, a map editor, a mod
    // SDK: Project Avalanche's "-server-windows-x64.zip"). Then what it says of that file (name, size, checksum,
    // release, program, setup) is not the game's: decomp-buddy's is taken, or none (assets.rs scores the release's
    // files and passes over side pieces).
    let rl_asset = rl.and_then(|rl| rl.asset_pattern.as_deref());
    let rl_side = rl_asset.is_some_and(|pattern| is_side_piece(pattern));
    let rl_pattern: Option<&str> = if rl_side { None } else { rl_asset };
    let db_asset = db.and_then(|db| db.asset.as_deref());
    let db_tag = db.and_then(|db| db.tag.as_deref());
    let rl_tag = rl.and_then(|rl| rl.tag.as_deref());
    let db_asset_fits = db_asset
        .is_some_and(|asset| rl_pattern.map_or(true, |pattern| pattern_matches(pattern, asset)));
    // RecompLauncher's tag only counts for an app with a Windows build (its newest release may be Linux-only).
    let use_rl_tag = match (rl, rl_tag) {
        (Some(rl), Some(rl_tag)) => {
            rl.windows
                && !rl_side
                && db_tag.map_or(true, |db_tag| compare_tags(rl_tag, db_tag) > 0.0)
        }
        _ => false,
    };
    let latest_tag: Option<&str> = if use_rl_tag {
        rl_tag
    } else {
        db_tag.or(rl_tag)
    };
    let mut scanned_sha256: Option<String> = None;
    // The file that checksum is of: install.rs applies it to exactly that file, whatever the asset pattern.
    let mut scanned_asset: Option<String> = None;
    let mut download_bytes: Option<u64> = None;
    if let Some(db) = db.filter(|db| same_tag(latest_tag, db.tag.as_deref()) && db_asset_fits) {
        scanned_sha256 = db.sha256.clone();
        scanned_asset = if scanned_sha256.is_some() {
            db.asset.clone()
        } else {
            None
        };
        download_bytes = db.size;
    }
    if scanned_sha256.is_none() && !rl_side && same_tag(latest_tag, rl_tag) {
        if let Some(scanned) = rl.and_then(|rl| rl.scanned_windows.as_ref()) {
            let fits = rl_pattern.map_or(true, |pattern| pattern_matches(pattern, &scanned.name));
            if fits {
                scanned_sha256 = Some(scanned.sha256.clone());
                scanned_asset = Some(scanned.name.clone());
            }
        }
    }
    let download_bytes = download_bytes
        .or(if rl_side {
            None
        } else {
            rl.and_then(|rl| rl.size)
        })
        .or(db.and_then(|db| db.size));
    let asset_pattern: Option<String> = rl_pattern.or(db_asset).map(str::to_string);
    let installer = (!rl_side && rl.is_some_and(|rl| rl.installer))
        || db_asset.is_some_and(|asset| INSTALLER_RE.is_match(asset))
        || rl_pattern.is_some_and(|pattern| INSTALLER_RE.is_match(pattern));

    let needs = merge_needs(
        db.map(|db| db.needs.as_slice()).unwrap_or(&[]),
        if rl_side {
            None
        } else {
            rl.and_then(|rl| rl.needs.as_deref())
        },
    );
    let mut setup_notes: Vec<String> = Vec::new();
    let player_note = if rl_side {
        None
    } else {
        rl.and_then(|rl| rl.player_note.as_deref())
    };
    let db_notes = db.map(|db| db.notes.as_slice()).unwrap_or(&[]);
    for n in player_note
        .into_iter()
        .chain(db_notes.iter().map(String::as_str))
    {
        if !n.is_empty() && !setup_notes.iter().any(|s| s == n) && setup_notes.len() < 12 {
            setup_notes.push(n.to_string());
        }
    }
    if needs.is_empty() {
        if let Some(needs_text) = rl
            .and_then(|rl| rl.needs_text.as_deref())
            .filter(|text| !text.is_empty() && !NOTHING_NEEDED.is_match(text))
        {
            setup_notes.insert(0, needs_text.to_string());
        }
    }

    let completeness = db.and_then(|db| db.completeness);
    let archived =
        db.is_some_and(|db| db.archived) || rl_repo.as_ref().is_some_and(|facts| facts.archived);
    let mut tags: Vec<RecompTag> = Vec::new();
    let mut add_tag = |label: String, kind: RecompTagKind| {
        if !tags
            .iter()
            .any(|t| t.label.to_lowercase() == label.to_lowercase())
        {
            tags.push(RecompTag { label, kind });
        }
    };
    if let Some(completeness) = completeness {
        add_tag(completeness_tag(completeness), RecompTagKind::Status);
    }
    for t in rl.map(|rl| rl.tags.as_slice()).unwrap_or(&[]) {
        add_tag(t.clone(), RecompTagKind::Feature);
    }
    let required: Vec<&GameFileNeed> = needs
        .iter()
        .filter(|n| !n.optional && n.how != GameFileHow::None)
        .collect();
    if !required.is_empty() {
        add_tag(
            t_main("mainRecomp.tags.needsFiles", None),
            RecompTagKind::Setup,
        );
        if required.iter().all(|n| {
            matches!(
                n.how,
                GameFileHow::Folder | GameFileHow::Flag | GameFileHow::Env
            )
        }) {
            add_tag(
                t_main("mainRecomp.tags.easySetup", None),
                RecompTagKind::Setup,
            );
        }
    }
    if installer {
        add_tag(
            t_main("mainRecomp.tags.installer", None),
            RecompTagKind::Setup,
        );
    }
    if archived {
        add_tag(
            t_main("mainRecomp.tags.archived", None),
            RecompTagKind::Warning,
        );
    }

    let mut sources: Vec<RecompSource> = Vec::new();
    if db.is_some() {
        sources.push(RecompSource::DecompBuddy);
    }
    if rl.is_some() || d.rl_repo.is_some() {
        sources.push(RecompSource::Recomplauncher);
    }
    let mut other_names = other_names_of(d, game, &system_id);
    for n in sequel_spellings_of(d, game, &system_id) {
        if !other_names.iter().any(|o| norm(o) == norm(&n)) {
            other_names.push(n);
        }
    }

    let rl_released = rl.and_then(|rl| rl.released.as_deref());
    let updated_from_rl = if rl_side { None } else { iso_date(rl_released) };
    let rl_facts = rl.filter(|rl| !rl.rl_id.is_empty()).and_then(|rl| {
        let title_id = rl.title_id.clone().filter(|id| !id.is_empty());
        let achievements_folder = rl.achievements_folder.clone().filter(|f| !f.is_empty());
        (title_id.is_some() || achievements_folder.is_some()).then(|| RecompEntryRl {
            id: rl.rl_id.clone(),
            title_id,
            achievements_folder,
        })
    });

    Some(RecompEntry {
        id: d.id.clone(),
        name: rl
            .and_then(|rl| rl.name.clone())
            .unwrap_or_else(|| repo_name.to_string()),
        game: game.to_string(),
        system_id,
        console: console_name,
        other_names: (!other_names.is_empty()).then_some(other_names),
        host: d.host,
        repo: d.repo.clone(),
        repo_url: repo_url_of(d.host, &d.repo),
        author: rl_repo
            .as_ref()
            .and_then(|facts| facts.author.clone())
            .unwrap_or_else(|| owner.to_string()),
        blurb: rl
            .and_then(|rl| rl.blurb.clone())
            .or_else(|| finds.and_then(|f| f.notes.clone()))
            .unwrap_or_default(),
        description: rl.and_then(|rl| rl.description.clone()).unwrap_or_default(),
        features: match rl.filter(|rl| !rl.features.is_empty()) {
            Some(rl) => rl.features.clone(),
            None => db.map(|db| db.features.clone()).unwrap_or_default(),
        },
        tags,
        latest_tag: latest_tag.map(str::to_string),
        released: if rl.is_some() && same_tag(latest_tag, rl_tag) {
            rl_released.map(str::to_string)
        } else {
            None
        },
        // First seen on either list; last release either list knows of.
        added_at: earliest(&[
            rl.and_then(|rl| rl.added.as_deref()),
            finds.and_then(|f| f.added_at.as_deref()),
        ]),
        updated_at: latest(&[
            finds.and_then(|f| f.updated_at.as_deref()),
            updated_from_rl.as_deref(),
        ]),
        download_bytes,
        stars: rl_repo.as_ref().and_then(|facts| facts.stars),
        downloads: rl_repo.as_ref().and_then(|facts| facts.downloads),
        license: rl_repo
            .as_ref()
            .and_then(|facts| facts.license.clone())
            .or_else(|| db.and_then(|db| db.license.clone())),
        completeness,
        recommended: false,
        asset_pattern,
        exe: if rl_side {
            None
        } else {
            rl.and_then(|rl| rl.exe.clone())
        }
        .or_else(|| db.and_then(|db| db.exe.clone())),
        installer,
        scanned_sha256,
        scanned_asset,
        needs,
        setup_notes,
        save_paths: db.map(|db| db.save_paths.clone()).unwrap_or_default(),
        icon_url: rl.and_then(|rl| rl.icon.clone()),
        cover_url: rl
            .and_then(|rl| rl.cover.clone())
            .or_else(|| finds.and_then(|f| f.boxart.clone())),
        hero_url: rl.and_then(|rl| rl.hero.clone()),
        archived,
        sources,
        rl: rl_facts,
    })
}

/// A tiny union-find over title keys (RecompLauncher's `titles[]` join groups whose names differ).
#[derive(Default)]
struct KeyUnion {
    parent: HashMap<String, String>,
}

impl KeyUnion {
    fn find(&mut self, k: &str) -> String {
        let mut root = k.to_string();
        while let Some(p) = self.parent.get(&root).filter(|p| **p != root) {
            root = p.clone();
        }
        // Path compression: every key on the way points straight at the root.
        let mut at = k.to_string();
        while at != root {
            let next = self
                .parent
                .insert(at.clone(), root.clone())
                .unwrap_or_else(|| root.clone());
            at = next;
        }
        root
    }

    /// Joins `b`'s group into `a`'s (a's root stays the root).
    fn union(&mut self, a: &str, b: &str) {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra != rb {
            self.parent.insert(rb, ra);
        }
    }
}

fn key_of(e: &RecompEntry) -> String {
    entry_title_key(&e.system_id, &e.game)
}

/// A console entry's name read as a sequel spelling: where it sits ("group\nbase\nsubtitle") and its number.
fn console_form(e: &RecompEntry, name: &str) -> Option<(String, Option<f64>)> {
    let group = group_of(&e.system_id);
    if group == "pc" || e.system_id == "other" {
        return None;
    }
    let form = sequel_of(&bare_name(name))?;
    Some((
        format!("{group}\n{}\n{}", form.base, form.subtitle),
        form.number,
    ))
}

/// The numbered and the numberless titles of one base and subtitle.
#[derive(Default)]
struct SequelKeys {
    numbered: Vec<String>,
    plain: Vec<String>,
}

/// Join the titles of one console game the catalogs spell with and without its sequel number: RecompLauncher's
/// "Ratchet & Clank 2: Going Commando" (RAC-RS 2) and decomp-buddy's "Ratchet & Clank: Going Commando" (OpenRAC:
/// Commando). Only when a recompilation is itself listed under both spellings (its `other_names`, see
/// sequel_spellings_of): the shape of the names alone proves nothing, a series can share a subtitle ("Samurai
/// Warriors: Xtreme Legends" and "Samurai Warriors 2: Xtreme Legends" are two games). Then the numberless titles join
/// the titles of that one number (not another number's: "Base 3: X" stays its own), on the same system group. Never
/// when the proofs name two numbers, never for PC originals. The joined title keeps a RecompLauncher-named key when
/// there is one, else the numbered spelling's.
fn join_sequel_spellings(
    entries: &IndexMap<String, RecompEntry>,
    union: &mut KeyUnion,
    title_names: &[(String, String)],
) {
    // The numbers the catalogs prove for a base and subtitle (one recompilation named with and without it).
    let mut proven: IndexMap<String, Vec<f64>> = IndexMap::new();
    for e in entries.values() {
        let Some((own_at, own_number)) = console_form(e, &e.game) else {
            continue;
        };
        for other in e.other_names.as_deref().unwrap_or(&[]) {
            let Some((at, number)) = console_form(e, other) else {
                continue;
            };
            if at != own_at || number.is_none() == own_number.is_none() {
                continue;
            }
            let Some(n) = own_number.or(number) else {
                continue;
            };
            let set = proven.entry(own_at.clone()).or_default();
            if !set.contains(&n) {
                set.push(n);
            }
        }
    }
    if proven.is_empty() {
        return;
    }
    let mut forms: IndexMap<String, SequelKeys> = IndexMap::new();
    for e in entries.values() {
        let Some((at, number)) = console_form(e, &e.game) else {
            continue;
        };
        let Some(numbers) = proven.get(&at).filter(|numbers| numbers.len() == 1) else {
            continue;
        };
        if number.is_some_and(|n| !numbers.contains(&n)) {
            continue;
        }
        let f = forms.entry(at).or_default();
        let list = if number.is_none() {
            &mut f.plain
        } else {
            &mut f.numbered
        };
        let key = key_of(e);
        if !list.contains(&key) {
            list.push(key);
        }
    }
    let named: Vec<String> = title_names.iter().map(|(key, _)| union.find(key)).collect();
    for f in forms.values() {
        if f.plain.is_empty() || f.numbered.is_empty() {
            continue;
        }
        let keys: Vec<&String> = f.numbered.iter().chain(f.plain.iter()).collect();
        let mut root: Option<String> = None;
        for k in &keys {
            if named.contains(&union.find(k)) {
                root = Some((*k).clone());
                break;
            }
        }
        let root = root.unwrap_or_else(|| f.numbered[0].clone());
        for k in keys {
            union.union(&root, k);
        }
    }
}

/// What [`build_catalog`] is made from: the raw source documents, when they were fetched and which were offline.
#[derive(Debug, Clone)]
pub struct BuildCatalogOptions {
    pub finds: Option<Value>,
    pub plans: Option<Value>,
    pub rl: Option<Value>,
    pub fetched_at: RecompCatalogFetchedAt,
    pub offline: Vec<String>,
}

/// The drafts of a build, by id and by repository.
#[derive(Default)]
struct Drafts {
    by_id: IndexMap<String, Draft>,
    by_repo: IndexMap<String, Vec<String>>,
    /// RecompLauncher app id -> entry ids.
    rl_to_entries: IndexMap<String, Vec<String>>,
}

impl Drafts {
    fn add(&mut self, d: Draft) {
        let key = repo_key(d.host, &d.repo);
        self.by_repo.entry(key).or_default().push(d.id.clone());
        self.by_id.insert(d.id.clone(), d);
    }

    fn link(&mut self, rl_id: &str, entry_id: &str) {
        if rl_id.is_empty() {
            return;
        }
        let list = self.rl_to_entries.entry(rl_id.to_string()).or_default();
        if !list.iter().any(|id| id == entry_id) {
            list.push(entry_id.to_string());
        }
        if let Some(d) = self.by_id.get_mut(entry_id) {
            if !d.rl_ids.iter().any(|id| id == rl_id) {
                d.rl_ids.push(rl_id.to_string());
            }
        }
    }
}

/// The last part of "owner/repo", lower case.
fn repo_name_lower(repo: &str) -> String {
    repo.rsplit('/').next().unwrap_or("").to_lowercase()
}

/// The catalog from the raw source documents (any of them may be missing or malformed). Pure: no I/O.
pub fn build_catalog(input: BuildCatalogOptions) -> RecompCatalog {
    let mut drafts = Drafts::default();

    // 1. decomp-buddy: every Windows game with a prebuilt release, skipping taken-down repos.
    let finds_by_repo = read_finds(input.finds.as_ref());
    let plans = obj(field(input.plans.as_ref().and_then(obj), "plans"));
    for (key, raw_plan) in plans.into_iter().flatten() {
        let Some(plan) = obj(raw_plan).filter(|plan| !is_taken_down(plan)) else {
            continue;
        };
        let Some(reference) = parse_repo_ref(key, None) else {
            continue;
        };
        let windows = obj(field(obj(field(Some(plan), "targets")), "windows"));
        let games: Vec<&Obj> = arr(field(windows, "games"))
            .iter()
            .filter_map(obj)
            .collect();
        let multi = games.len() > 1;
        let base = repo_key(reference.host, &reference.repo);
        for g in games {
            let Some(db) = db_part_of(plan, g) else {
                continue;
            };
            let slug = slug_of(&db.game);
            let id = if multi {
                format!("{base}#{}", if slug.is_empty() { "game" } else { &slug })
            } else {
                base.clone()
            };
            if drafts.by_id.contains_key(&id) {
                continue;
            }
            let finds = finds_by_repo.get(&base);
            drafts.add(Draft {
                id,
                host: reference.host,
                repo: finds
                    .map(|f| f.repo.clone())
                    .unwrap_or_else(|| reference.repo.clone()),
                multi,
                db: Some(db),
                finds: finds.cloned(),
                rl: None,
                rl_repo: None,
                rl_ids: Vec::new(),
            });
        }
    }

    // Same-named repos, for projects that moved owner or host since one catalog last looked
    // ("2ship2harkinian/2ship2harkinian" → "harbourmasters/2ship2harkinian").
    let mut db_by_repo_name: IndexMap<String, Vec<String>> = IndexMap::new();
    for d in drafts.by_id.values() {
        db_by_repo_name
            .entry(repo_name_lower(&d.repo))
            .or_default()
            .push(d.id.clone());
    }

    // 2. RecompLauncher: enrich the matching decomp-buddy entries, add the projects only it lists.
    let rl_doc = input.rl.as_ref().and_then(obj);
    for raw_app in arr(field(rl_doc, "apps")) {
        let Some(app) = obj(raw_app) else {
            continue;
        };
        let app_fields = Some(app);
        let Some(rl_id) = str_of(field(app_fields, "id")) else {
            continue;
        };
        let Some(reference) = str_of(field(app_fields, "repo"))
            .and_then(|repo| parse_repo_ref(repo, str_of(field(app_fields, "host"))))
        else {
            continue;
        };
        let origin_sys: Option<String> = str_of(field(app_fields, "origin"))
            .and_then(console_system)
            .map(|sys| sys.system_id);
        let origin_sys = origin_sys.as_deref();
        let key = repo_key(reference.host, &reference.repo);
        let sub_games: Vec<(&Obj, &str)> = arr(field(app_fields, "games"))
            .iter()
            .filter_map(obj)
            .filter_map(|g| str_of(field(Some(g), "name")).map(|name| (g, name)))
            .collect();
        let existing: Vec<String> = drafts.by_repo.get(&key).cloned().unwrap_or_default();
        // RecompLauncher spells the repo the way the project does (better for display than plans.json's lowercase
        // key).
        for id in &existing {
            if let Some(d) = drafts.by_id.get_mut(id) {
                if repo_key(d.host, &d.repo) == key {
                    d.repo = reference.repo.clone();
                }
            }
        }

        if !existing.is_empty() {
            if existing.len() == 1 && sub_games.is_empty() {
                if let Some(d) = drafts.by_id.get_mut(&existing[0]) {
                    if d.rl.is_none() {
                        d.rl = Some(rl_part_of(app, None, None, origin_sys));
                    }
                }
                drafts.link(rl_id, &existing[0]);
                continue;
            }
            // A multi-game repo: per-game fields only where a game is matched by name, repo facts everywhere.
            let repo_facts = RlRepoFacts::of(&rl_part_of(app, None, None, origin_sys));
            let named: Vec<(&str, Option<&Obj>)> = if sub_games.is_empty() {
                vec![(str_of(field(app_fields, "game")).unwrap_or(""), None)]
            } else {
                sub_games
                    .iter()
                    .map(|(g, name)| (*name, Some(*g)))
                    .collect()
            };
            for id in &existing {
                let Some(d) = drafts.by_id.get_mut(id) else {
                    continue;
                };
                let normalized = norm(d.db.as_ref().map(|db| db.game.as_str()).unwrap_or(""));
                let hit = named
                    .iter()
                    .find(|(name, _)| !normalized.is_empty() && norm(name) == normalized);
                match hit {
                    Some((name, art)) if d.rl.is_none() => {
                        let mut part = rl_part_of(app, Some(*name), *art, origin_sys);
                        // The app's asset pattern, start program and game files are for the whole collection, not
                        // this game.
                        part.asset_pattern = None;
                        part.scanned_windows = None;
                        part.exe = None;
                        part.needs = None;
                        // ...and so are its tag and date: the collection's newest release may not carry this
                        // game's build.
                        part.tag = None;
                        part.released = None;
                        d.rl = Some(part);
                        drafts.link(rl_id, id);
                    }
                    _ => {
                        if d.rl.is_none() && d.rl_repo.is_none() {
                            d.rl_repo = Some(repo_facts.clone());
                        }
                    }
                }
            }
            continue;
        }

        // Not in decomp-buddy under this repo: the same project under its new owner/host?
        if sub_games.is_empty() {
            let name = repo_name_lower(&reference.repo);
            let key2: Option<String> = match (str_of(field(app_fields, "game")), origin_sys) {
                (Some(game), Some(origin_sys)) => Some(entry_title_key(origin_sys, game)),
                _ => None,
            };
            let candidates: Vec<String> = db_by_repo_name
                .get(&name)
                .map(Vec::as_slice)
                .unwrap_or(&[])
                .iter()
                .filter(|id| {
                    let Some(d) = drafts.by_id.get(*id) else {
                        return false;
                    };
                    let (Some(db), Some(key2)) = (d.db.as_ref(), key2.as_ref()) else {
                        return false;
                    };
                    if d.rl.is_some() || d.multi {
                        return false;
                    }
                    let sys = console_system(&db.console_text)
                        .map(|sys| sys.system_id)
                        .unwrap_or_else(|| "other".to_string());
                    entry_title_key(&sys, &db.game) == *key2
                })
                .cloned()
                .collect();
            if candidates.len() == 1 {
                if let Some(d) = drafts.by_id.get_mut(&candidates[0]) {
                    d.rl = Some(rl_part_of(app, None, None, origin_sys));
                }
                drafts.link(rl_id, &candidates[0]);
                // Later apps naming the old repo (RecompLauncher's "-2" duplicates) find the same entry.
                drafts.by_repo.insert(key, vec![candidates[0].clone()]);
                continue;
            }
        }

        // RecompLauncher only: needs a Windows download.
        let probe = rl_part_of(app, None, None, origin_sys);
        if !probe.windows {
            continue;
        }
        if !sub_games.is_empty() {
            for (g, name) in &sub_games {
                let slug = slug_of(name);
                let id = format!("{key}#{}", if slug.is_empty() { "game" } else { &slug });
                if drafts.by_id.contains_key(&id) {
                    drafts.link(rl_id, &id);
                    continue;
                }
                let part = rl_part_of(app, Some(*name), Some(*g), origin_sys);
                drafts.add(Draft {
                    id: id.clone(),
                    host: reference.host,
                    repo: reference.repo.clone(),
                    multi: true,
                    db: None,
                    finds: None,
                    rl: Some(part),
                    rl_repo: None,
                    rl_ids: Vec::new(),
                });
                drafts.link(rl_id, &id);
            }
        } else if drafts.by_id.contains_key(&key) {
            // A second app for the same repo (RecompLauncher's "-2" duplicates).
            drafts.link(rl_id, &key);
        } else {
            drafts.add(Draft {
                id: key.clone(),
                host: reference.host,
                repo: reference.repo.clone(),
                multi: false,
                db: None,
                finds: finds_by_repo.get(&key).cloned(),
                rl: Some(probe),
                rl_repo: None,
                rl_ids: Vec::new(),
            });
            drafts.link(rl_id, &key);
        }
    }

    // 3. Entries.
    let mut entries: IndexMap<String, RecompEntry> = IndexMap::new();
    let mut by_repo: IndexMap<String, Vec<String>> = IndexMap::new();
    for d in drafts.by_id.values() {
        let Some(e) = finalize(d) else {
            continue;
        };
        by_repo
            .entry(repo_key(e.host, &e.repo))
            .or_default()
            .push(e.id.clone());
        entries.insert(e.id.clone(), e);
    }

    // 4. Titles: same system + same normalized game name, joined further by RecompLauncher's groupings.
    let rl_to_entries = &drafts.rl_to_entries;
    let mut union = KeyUnion::default();
    let mut title_names: Vec<(String, String)> = Vec::new();
    let entries_of = |entries: &IndexMap<String, RecompEntry>, rl_id: &str| -> Vec<String> {
        rl_to_entries
            .get(rl_id)
            .map(Vec::as_slice)
            .unwrap_or(&[])
            .iter()
            .filter(|id| entries.contains_key(*id))
            .cloned()
            .collect()
    };
    for raw_title in arr(field(rl_doc, "titles")) {
        let Some(t) = obj(raw_title) else {
            continue;
        };
        let t = Some(t);
        let pick_id: Option<&str> = str_of(field(t, "pick"))
            .and_then(|pick| pick.strip_prefix("pc:"))
            .filter(|id| !id.is_empty());
        // A collection app (one RecompLauncher id, several games) cannot say which of its games is meant: such a
        // member only joins when its game is the title's game anyway, and never anchors the title or is recommended.
        // Members from another console (RecompLauncher groups the N64 and Xbox 360 Banjo-Tooie together) keep their
        // own title: they need that console's game files, and a game in the library is matched within its own
        // system.
        let pick_entries: Vec<String> = pick_id
            .map(|id| entries_of(&entries, id))
            .unwrap_or_default();
        let mut member_ids: IndexSet<String> = IndexSet::new();
        member_ids.extend(pick_id.map(str::to_string));
        member_ids.extend(strings(field(t, "pc")));
        let anchor_id: Option<String> = if pick_entries.len() == 1 {
            Some(pick_entries[0].clone())
        } else {
            member_ids
                .iter()
                .map(|id| entries_of(&entries, id))
                .find(|list| list.len() == 1)
                .map(|list| list[0].clone())
        };
        let Some(anchor_id) = anchor_id else {
            continue;
        };
        if pick_entries.len() == 1 {
            if let Some(e) = entries.get_mut(&pick_entries[0]) {
                e.recommended = true;
            }
        }
        let Some((anchor_key, anchor_group)) = entries
            .get(&anchor_id)
            .map(|anchor| (key_of(anchor), group_of(&anchor.system_id)))
        else {
            continue;
        };
        for rl_id in &member_ids {
            let list = entries_of(&entries, rl_id);
            for id in &list {
                let Some(m) = entries.get(id) else {
                    continue;
                };
                if group_of(&m.system_id) != anchor_group {
                    continue;
                }
                let member_key = key_of(m);
                if list.len() == 1 || member_key == anchor_key {
                    union.union(&anchor_key, &member_key);
                }
            }
        }
        if let Some(name) = str_of(field(t, "name")) {
            title_names.push((anchor_key, name.to_string()));
        }
    }
    join_sequel_spellings(&entries, &mut union, &title_names);
    let mut name_by_root: IndexMap<String, String> = IndexMap::new();
    for (key, name) in &title_names {
        let root = union.find(key);
        name_by_root.entry(root).or_insert_with(|| name.clone());
    }

    let mut groups: IndexMap<String, Vec<String>> = IndexMap::new();
    for e in entries.values() {
        let root = union.find(&key_of(e));
        groups.entry(root).or_default().push(e.id.clone());
    }
    let mut titles: IndexMap<String, RecompTitle> = IndexMap::new();
    for (key, mut member_ids) in groups {
        member_ids.sort_by(|a, b| {
            let (a, b) = (&entries[a], &entries[b]);
            b.recommended
                .cmp(&a.recommended)
                .then_with(|| b.stars.cmp(&a.stars))
                .then_with(|| b.downloads.cmp(&a.downloads))
                .then_with(|| locale_compare(&a.name, &b.name))
                .then_with(|| locale_compare(&a.id, &b.id))
        });
        // A title keeps one recommended version (two RecompLauncher titles may have been joined).
        for id in member_ids.iter().skip(1) {
            if let Some(m) = entries.get_mut(id) {
                m.recommended = false;
            }
        }
        let members: Vec<&RecompEntry> = member_ids.iter().map(|id| &entries[id]).collect();
        let lead = members[0];
        // Names sometimes carry a console note ("Mystical Ninja Starring Goemon (Nintendo 64)", "GoldenEye 007
        // (XBLA)").
        let named: Option<String> = name_by_root
            .get(&key)
            .filter(|name| !name.is_empty())
            .map(|name| without_console_note(name))
            .filter(|name| !name.is_empty());
        let same_system = members
            .iter()
            .copied()
            .find(|m| key_of(m) == key)
            .unwrap_or(lead);
        // DOS and Windows versions of a game, or several arcade boards, are one title of the group's system.
        let mixed = members.iter().any(|m| m.system_id != same_system.system_id);
        // `key.slice(0, key.indexOf(':'))`.
        let group_id: String = match key.find(':') {
            Some(at) => key[..at].to_string(),
            None => {
                let mut chars = key.chars();
                chars.next_back();
                chars.as_str().to_string()
            }
        };
        let title_game = named.unwrap_or_else(|| bare_name(&same_system.game));
        let mut aliases: Vec<String> = Vec::new();
        // Its members' other names, then (console titles) their own spellings of the game when the title is named
        // otherwise, so the library finds it under either ("Ratchet & Clank: Going Commando" in a title named
        // "Ratchet & Clank 2: Going Commando"). Not for PC originals: there a shorter name is another game.
        let member_names: Vec<String> = if group_id == "pc" {
            Vec::new()
        } else {
            members.iter().map(|m| bare_name(&m.game)).collect()
        };
        let other_names = members
            .iter()
            .flat_map(|m| m.other_names.as_deref().unwrap_or(&[]).iter().cloned());
        for name in other_names.chain(member_names) {
            let normalized = norm(&name);
            if normalized == norm(&title_game) {
                continue;
            }
            if !aliases.iter().any(|a| norm(a) == normalized) {
                aliases.push(name);
            }
        }
        let title = RecompTitle {
            key: key.clone(),
            game: title_game,
            system_id: if mixed {
                group_id.clone()
            } else {
                same_system.system_id.clone()
            },
            console: if mixed {
                display_name(&group_id)
            } else {
                same_system.console.clone()
            },
            aliases: (!aliases.is_empty()).then_some(aliases),
            entries: member_ids.clone(),
        };
        titles.insert(key, title);
    }

    let mut by_rl: IndexMap<String, Vec<String>> = IndexMap::new();
    for (rl_id, ids) in rl_to_entries {
        let there: Vec<String> = ids
            .iter()
            .filter(|id| entries.contains_key(*id))
            .cloned()
            .collect();
        if !there.is_empty() {
            by_rl.insert(rl_id.to_lowercase(), there);
        }
    }

    let offline: IndexSet<String> = input.offline.into_iter().collect();
    RecompCatalog {
        entries,
        titles,
        by_repo,
        by_rl: Some(by_rl),
        fetched_at: input.fetched_at,
        offline: offline.into_iter().collect(),
    }
}

// --- loading -----------------------------------------------------------------------------------------------------

struct Loaded {
    doc: Option<Value>,
    fetched_at: Option<i64>,
    offline: bool,
}

impl Loaded {
    fn nothing() -> Self {
        Loaded {
            doc: None,
            fetched_at: None,
            offline: true,
        }
    }
}

/// `JSON.parse` of a catalog.
///
/// PORT-NOTE: JSON.parse takes half a surrogate pair (a blurb cut in the middle of an emoji, written as "\ud83d");
/// serde_json refuses the whole document, which would lose a catalog over one character. No Rust string can hold
/// one, so it is read as U+FFFD.
fn parse_document(body: &str) -> serde_json::Result<Value> {
    serde_json::from_str(body)
        .or_else(|err| serde_json::from_str(&without_lone_surrogates(body)).map_err(|_| err))
}

async fn fetch_json(
    url: &str,
    deps: &CachedFetchDeps,
    force: bool,
    check: fn(&Value) -> bool,
) -> anyhow::Result<Loaded> {
    let mut with_timeout = deps.clone();
    if with_timeout.timeout_ms.is_none() {
        with_timeout.timeout_ms = Some(CATALOG_TIMEOUT_MS as _);
    }
    let fetched = cached_fetch(
        url,
        &with_timeout,
        CachedFetchOptions {
            max_age_ms: CATALOG_MAX_AGE_MS as _,
            force: Some(force),
            not_found_is_error: Some(true),
            ..Default::default()
        },
    )
    .await;
    match fetched {
        Ok(res) => {
            let (doc, problem) = match parse_document(&res.body) {
                Ok(doc) if check(&doc) => (Some(doc), None),
                Ok(_) => (None, Some("not the expected catalog shape".to_string())),
                Err(err) => (None, Some(format!("not valid JSON ({err})"))),
            };
            if let Some(problem) = problem {
                // Something else answered (a captive portal, an error page): forget it so the next load asks again
                // instead of trusting it for a day.
                deps.log.warn(format!("{url}: {problem}"));
                let meta = Path::new(&deps.dir).join(format!("{}.meta.json", cache_key(url)));
                let _ = tokio::fs::remove_file(meta).await;
                return Ok(Loaded::nothing());
            }
            Ok(Loaded {
                doc,
                fetched_at: Some(res.fetched_at as i64),
                offline: res.from.as_str() == "offline",
            })
        }
        Err(err) => {
            if deps
                .signal
                .as_ref()
                .is_some_and(|signal| signal.is_cancelled())
            {
                return Err(err.into());
            }
            deps.log.warn(format!("{url}: {err}"));
            Ok(Loaded::nothing())
        }
    }
}

fn iso(ms: Option<i64>) -> Option<String> {
    ms.and_then(DateTime::<Utc>::from_timestamp_millis)
        .map(|at| to_iso_string(&at))
}

/// What [`load_catalog`] works with (`CachedFetchDeps & { force?: boolean }`): the cache's own dependencies, and
/// whether to revalidate copies that are still fresh.
#[derive(Clone)]
pub struct LoadCatalogDeps {
    pub deps: CachedFetchDeps,
    pub force: Option<bool>,
}

/// Fetch (through the cache, at most daily; `force` revalidates) and build the catalog. A source that cannot be
/// reached with nothing cached is left out and named in `offline`, as is one whose cached copy stands in.
/// Fails only when the fetch was cancelled (`deps.signal`).
pub async fn load_catalog(deps: &LoadCatalogDeps) -> anyhow::Result<RecompCatalog> {
    let force = deps.force.unwrap_or(false);
    let deps = &deps.deps;
    let (finds, plans, rl) = tokio::try_join!(
        fetch_json(FINDS_URL, deps, force, |d| field(obj(d), "games")
            .is_array()),
        fetch_json(PLANS_URL, deps, force, |d| field(obj(d), "plans")
            .is_object()),
        fetch_json(RL_CATALOG_URL, deps, force, |d| field(obj(d), "apps")
            .is_array()),
    )?;
    let mut offline: Vec<String> = Vec::new();
    // decomp-buddy is usable with plans.json alone (finds.json only adds blurbs and box art).
    if plans.offline || finds.offline {
        offline.push("decomp-buddy".to_string());
    }
    if rl.offline {
        offline.push("recomplauncher".to_string());
    }
    let db_time = plans.fetched_at.map(|plans_at| match finds.fetched_at {
        Some(finds_at) => plans_at.min(finds_at),
        None => plans_at,
    });
    Ok(build_catalog(BuildCatalogOptions {
        finds: finds.doc,
        plans: plans.doc,
        rl: rl.doc,
        fetched_at: RecompCatalogFetchedAt {
            decomp_buddy: iso(db_time),
            recomplauncher: iso(rl.fetched_at),
        },
        offline,
    }))
}

// --- recompilations added in PlayOut (the browser's Add, and PlayOut's own list) ---------------------------------

/// A GitHub account name: letters, digits and single dashes inside, at most 39.
pub static GITHUB_OWNER_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"^[A-Za-z0-9](?:[A-Za-z0-9-]{0,38})$"));
/// A GitHub repository name.
pub static GITHUB_REPO_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^[A-Za-z0-9._-]{1,100}$"));

/// The repository a pasted link or name points at ([`parse_github_url`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubRepo {
    pub owner: String,
    pub repo: String,
}

static SSH_URL: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^git@([^:]+):(.+)$"));
static HAS_SCHEME: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^[a-z][a-z0-9+.-]*://"));
static LOOKS_LIKE_HOST: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^[^/]+\.[a-z]{2,}(?:[/:?#]|$)"));

/// JS `decodeURIComponent`: None where it throws (a "%" without two hex digits, or bytes that are not UTF-8).
fn decode_uri_component(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = text.get(i + 1..i + 3)?;
            if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// The GitHub repository a pasted link or name points at: a bare "owner/repo", "github.com/owner/repo" with or
/// without http(s):// and www., any page inside it (/tree/..., /releases/..., /blob/...), a ".git" ending, a query
/// or hash, and "git@github.com:owner/repo.git". Another host is 'notGithub'; anything else unreadable 'badUrl'.
///
/// PORT-NOTE: the TypeScript returned `{ owner, repo } | { error }`; here that is a `Result`.
pub fn parse_github_url(input: &str) -> Result<GithubRepo, RecompRepoRefusal> {
    let bad = RecompRepoRefusal::BadUrl;
    let text = js_trim(input);
    if text.is_empty()
        || utf16_len(text) > 2048
        || text.chars().any(crate::util::text::is_js_whitespace)
    {
        return Err(bad);
    }
    let path: String = if let Some(ssh) = SSH_URL.captures(text) {
        if ssh[1].to_lowercase() != "github.com" {
            return Err(RecompRepoRefusal::NotGithub);
        }
        ssh[2].to_string()
    } else {
        let has_scheme = HAS_SCHEME.is_match(text);
        if has_scheme || LOOKS_LIKE_HOST.is_match(text) {
            let parsed = if has_scheme {
                url::Url::parse(text)
            } else {
                url::Url::parse(&format!("https://{text}"))
            };
            let Ok(url) = parsed else {
                return Err(bad);
            };
            if url.scheme() != "https" && url.scheme() != "http" {
                return Err(bad);
            }
            let host = url.host_str().unwrap_or("").to_lowercase();
            if host != "github.com" && host != "www.github.com" {
                return Err(RecompRepoRefusal::NotGithub);
            }
            if !url.username().is_empty()
                || url.password().is_some_and(|password| !password.is_empty())
                || url.port().is_some()
            {
                return Err(bad);
            }
            url.path().to_string()
        } else {
            text.to_string()
        }
    };
    let parts: Vec<&str> = path
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    if parts.len() < 2 {
        return Err(bad);
    }
    let owner = parts[0];
    let Some(repo) = decode_uri_component(parts[1]) else {
        return Err(bad);
    };
    let repo = GIT_SUFFIX.replace(&repo, "").into_owned();
    if !GITHUB_OWNER_RE.is_match(owner)
        || !GITHUB_REPO_RE.is_match(&repo)
        || repo == "."
        || repo == ".."
    {
        return Err(bad);
    }
    Ok(GithubRepo {
        owner: owner.to_string(),
        repo,
    })
}

/// What is known of an added recompilation (an AddedRecomp of this PC, or a CloudRecomp of PlayOut's list).
struct ExtraInput<'a> {
    id: &'a str,
    repo: &'a str,
    game: &'a str,
    system_id: &'a str,
    blurb: Option<&'a str>,
    added_at: Option<&'a str>,
    stars: Option<u64>,
    license: Option<&'a str>,
    archived: bool,
}

/// An added recompilation (this PC's, or PlayOut's list) as a catalog entry: what is known of it, nothing invented.
fn extra_entry(x: ExtraInput<'_>, source: RecompSource) -> RecompEntry {
    // `const [owner = '', name = x.repo] = x.repo.split('/')`.
    let mut parts = x.repo.split('/');
    let owner = parts.next().unwrap_or("");
    let name = parts.next().unwrap_or(x.repo);
    let archived = x.archived;
    RecompEntry {
        id: x.id.to_string(),
        name: name.to_string(),
        game: x.game.to_string(),
        system_id: x.system_id.to_string(),
        console: display_name(x.system_id),
        other_names: None,
        host: Host::Github,
        repo: x.repo.to_string(),
        repo_url: repo_url_of(Host::Github, x.repo),
        author: owner.to_string(),
        blurb: x.blurb.unwrap_or("").to_string(),
        description: String::new(),
        features: Vec::new(),
        tags: if archived {
            vec![RecompTag {
                label: t_main("mainRecomp.tags.archived", None),
                kind: RecompTagKind::Warning,
            }]
        } else {
            Vec::new()
        },
        latest_tag: None,
        released: None,
        added_at: x.added_at.map(str::to_string),
        updated_at: None,
        download_bytes: None,
        stars: x.stars,
        downloads: None,
        license: x.license.map(str::to_string),
        completeness: None,
        recommended: false,
        asset_pattern: None,
        exe: None,
        installer: false,
        // Never scanned: an added recompilation's download is verified by GitHub's digest or installs unverified.
        scanned_sha256: None,
        scanned_asset: None,
        needs: Vec::new(),
        setup_notes: Vec::new(),
        save_paths: Vec::new(),
        icon_url: None,
        cover_url: None,
        hero_url: None,
        archived,
        sources: vec![source],
        rl: None,
    }
}

/// The recompilations added in PlayOut that [`with_extras`] lays into a catalog.
#[derive(Debug, Clone, Copy, Default)]
pub struct WithExtrasOptions<'a> {
    /// PlayOut's own list (the metadata cloud's all.json `recomps`).
    pub cloud: &'a [CloudRecomp],
    /// This PC's own adds.
    pub user: &'a [AddedRecomp],
}

/// The catalog with the recompilations added in PlayOut: PlayOut's own list (`cloud`, approved: 'playout') first,
/// then this PC's own adds (`user`). A repository a catalog (or the list before it) has already is left out: the
/// catalog's entry wins, the added one stays stored and shows again if the catalog drops it. Each joins the title of
/// its game when there is one, else gets a title of its own. Pure: `base` is not changed.
///
/// PORT-NOTE: without adds the TypeScript returned `base` itself; this returns a copy of it.
pub fn with_extras(base: &RecompCatalog, extras: WithExtrasOptions<'_>) -> RecompCatalog {
    if extras.cloud.is_empty() && extras.user.is_empty() {
        return base.clone();
    }
    let mut entries = base.entries.clone();
    let mut titles = base.titles.clone();
    let mut by_repo = base.by_repo.clone();
    // A title joined from several spellings (RecompLauncher's groupings, sequel numbers) is found under each
    // member's key.
    let mut joined: HashMap<String, String> = HashMap::new();
    for t in base.titles.values() {
        for id in &t.entries {
            let Some(member) = base.entries.get(id) else {
                continue;
            };
            let k = entry_title_key(&member.system_id, &member.game);
            if !k.is_empty()
                && k != t.key
                && !base.titles.contains_key(&k)
                && !joined.contains_key(&k)
            {
                joined.insert(k, t.key.clone());
            }
        }
    }
    let mut add = |e: RecompEntry| {
        let rk = repo_key(Host::Github, &e.repo);
        if by_repo.contains_key(&rk) || entries.contains_key(&e.id) {
            return;
        }
        by_repo.insert(rk, vec![e.id.clone()]);
        let own = entry_title_key(&e.system_id, &e.game);
        let key = joined.get(&own).cloned().unwrap_or(own);
        match titles.get_mut(&key) {
            Some(title) => title.entries.push(e.id.clone()),
            None => {
                titles.insert(
                    key.clone(),
                    RecompTitle {
                        key,
                        game: e.game.clone(),
                        system_id: e.system_id.clone(),
                        console: e.console.clone(),
                        aliases: None,
                        entries: vec![e.id.clone()],
                    },
                );
            }
        }
        entries.insert(e.id.clone(), e);
    };
    for c in extras.cloud {
        add(extra_entry(
            ExtraInput {
                id: &c.id,
                repo: &c.repo,
                game: &c.game,
                system_id: &c.system_id,
                blurb: Some(&c.blurb),
                added_at: c.added_at.as_deref(),
                stars: None,
                license: None,
                archived: false,
            },
            RecompSource::Playout,
        ));
    }
    for u in extras.user {
        add(extra_entry(
            ExtraInput {
                id: &u.id,
                repo: &u.repo,
                game: &u.game,
                system_id: &u.system_id,
                blurb: u.blurb.as_deref(),
                added_at: Some(&u.added_at),
                stars: u.stars,
                license: u.license.as_deref(),
                archived: u.archived.unwrap_or(false),
            },
            RecompSource::User,
        ));
    }
    RecompCatalog {
        entries,
        titles,
        by_repo,
        by_rl: base.by_rl.clone(),
        fetched_at: base.fetched_at.clone(),
        offline: base.offline.clone(),
    }
}
