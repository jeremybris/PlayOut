// Which file of a release is the Windows build of a recompilation. Releases ship one file per system and processor
// (Zelda64Recompiled-v1.2.2-Windows.zip beside -Linux-X64.zip, -macOS.zip, a .pdb ...), named differently from one
// project to the next and sometimes from one release to the next. In turn: the catalog's name pattern, the name of
// the file installed before (followed across versions), then a score of what each file's name says (system,
// processor, kind of file). The approach follows RecompLauncher's asset scoring and decomp-buddy's version
// following; the code is PlayOut's own.

use std::collections::HashSet;
use std::sync::LazyLock;

use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};

use crate::convert::god::locale_compare;

/// A release file as GitHub (and the GitLab / Forgejo mappings) describe it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ReleaseAsset {
    pub name: String,
    pub size: u64,
    pub browser_download_url: String,
    /// GitHub's "sha256:<hex>", when published.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
}

/// What the picking reads of a release file (the TS functions are generic over `A extends ReleaseAsset`): its name
/// and its size. Implemented by [`ReleaseAsset`]; a richer file record implements it to be picked as itself.
pub trait ReleaseAssetLike: Clone {
    fn name(&self) -> &str;
    fn size(&self) -> u64;
}

impl ReleaseAssetLike for ReleaseAsset {
    fn name(&self) -> &str {
        &self.name
    }
    fn size(&self) -> u64 {
        self.size
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct AssetHint {
    /// The catalog's Windows file: an exact name, or a pattern with * / ? wildcards.
    pub pattern: Option<String>,
    /// The file installed before (an update follows it into the new release).
    pub previous_name: Option<String>,
    /// The release that file came from.
    pub previous_tag: Option<String>,
    /// The release being picked from.
    pub tag: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PickedAsset<A = ReleaseAsset> {
    pub asset: A,
    /// A setup program / Windows Installer package to run, not a portable archive.
    pub installer: bool,
}

// The `i` patterns ignore case for ASCII only (`(?i-u:...)`), as a JS `/i` without `u` does: Unicode folding would also
// take "ſ" (U+017F) for an "s".
fn re(pattern: &str) -> Regex {
    // Only ever called with the constant patterns of this file.
    Regex::new(pattern).expect("constant pattern")
}

static INSTALLER_NAME: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i-u:setup|install(er)?)[^/\\]*(?i-u:\.(exe|msi))$"));
static MSI_ENDING: LazyLock<Regex> = LazyLock::new(|| re(r"(?i-u:\.msi)$"));

/// A setup program or Windows Installer package (left for the user to run, never run silently).
pub fn is_installer_name(name: &str) -> bool {
    INSTALLER_NAME.is_match(name) || MSI_ENDING.is_match(name)
}

/// `*` matches any run of characters, `?` one; case-insensitive.
pub fn wildcard_match(pattern: &str, name: &str) -> bool {
    let mut source = String::with_capacity(pattern.len() + 8);
    source.push('^');
    let mut buf = [0u8; 4];
    for c in pattern.chars() {
        match c {
            '*' => source.push_str(".*"),
            '?' => source.push('.'),
            _ => source.push_str(&regex::escape(c.encode_utf8(&mut buf))),
        }
    }
    source.push('$');
    RegexBuilder::new(&source)
        .case_insensitive(true)
        .dot_matches_new_line(true)
        .build()
        .map(|re| re.is_match(name))
        // A pattern too long to compile matches nothing (the TS `new RegExp` takes any length).
        .unwrap_or(false)
}

static X86_64: LazyLock<Regex> = LazyLock::new(|| re(r"x86[_-]64"));
static NOT_A_WORD: LazyLock<Regex> = LazyLock::new(|| re(r"[^a-z0-9]+"));

/// The words of a file name, lowercase: "Zelda64Recompiled-v1.2.2-Linux-X64.zip" -> zelda64recompiled, v1, 2, 2,
/// linux, x64, zip. "x86_64" / "x86-64" are one word (x64), not "x86" (32-bit) and "64".
fn words(name: &str) -> Vec<String> {
    let lower = name.to_lowercase();
    let lower = X86_64.replace_all(&lower, "x64");
    NOT_A_WORD
        .split(&lower)
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

const WINDOWS_WORDS: &[&str] = &[
    "windows", "win", "win64", "win32", "win10", "win11", "msvc", "pc",
];
const OTHER_OS_WORDS: &[&str] = &[
    // Linux
    "linux",
    "appimage",
    "ubuntu",
    "debian",
    "fedora",
    "steamdeck",
    "deck",
    "flatpak",
    // macOS
    "macos",
    "mac",
    "osx",
    "darwin",
    "apple",
    "dmg",
    "universal",
];
const ARM_WORDS: &[&str] = &["arm64", "aarch64", "arm", "armv7", "arm32"];
const X64_WORDS: &[&str] = &["x64", "amd64", "win64", "64bit"];

/// Words after the version that mark a console or phone build (a game's own name may contain "Wii", "Xbox").
const PLATFORM_WORDS: &[&str] = &[
    "switch",
    "switch2",
    "nx",
    "nsp",
    "xci",
    "nro",
    "android",
    "apk",
    "aab",
    "ios",
    "ipa",
    "ps3",
    "ps4",
    "ps5",
    "vita",
    "psp",
    "3ds",
    "wiiu",
    "wii",
    "xbox",
    "vpk",
    "web",
    "wasm",
    "emscripten",
];
const PLATFORM_ENDINGS: &[&str] = &[
    ".apk", ".ipa", ".nsp", ".xci", ".nro", ".vpk", ".pkg", ".deb", ".rpm",
];

/// Compilers, SDKs and libraries some releases mirror for building the game (never the game).
const DEPENDENCY_PREFIXES: &[&str] = &[
    "llvm-mingw",
    "mingw-w64",
    "msys2-",
    "w64devkit",
    "vulkansdk",
    "vulkan-sdk",
    "fidelityfx-sdk",
    "dxsdk",
    "winlibs-",
    "sdl2-devel",
    "sdl3-devel",
];

/// Pieces that come beside a game (its server, editor, tools): picked only when nothing else is there.
const SIDE_WORDS: &[&str] = &[
    "server",
    "dedicated",
    "srv",
    "editor",
    "tools",
    "toolkit",
    "sdk",
    "modkit",
    "devkit",
];

/// Words that say a file is not the game's build (not_a_build).
const NOT_A_BUILD_WORDS: &[&str] = &[
    "symbols",
    "pdb",
    "debug",
    "dbg",
    "source",
    "sources",
    "src",
    "devel",
    "toolchain",
];

fn any_word_in(words: &[String], set: &[&str]) -> bool {
    words.iter().any(|x| set.contains(&x.as_str()))
}

static CAMEL_CASE: LazyLock<Regex> = LazyLock::new(|| re(r"([a-z0-9])([A-Z])"));

/// A piece that comes beside a game, not the game: its server ("ProjectAvalanche-server-windows-x64.zip"), an editor
/// ("fm-editor-1.0-windows.zip", "KarMapEditor-1.3-windows-x64.zip", a save editor), tools or an SDK. A catalog can name
/// one by mistake as the Windows file; PlayOut takes the game instead whenever the release has one.
pub fn is_side_piece(name: &str) -> bool {
    // CamelCase parts are words of their own here ("KarMapEditor": kar, map, editor).
    any_word_in(
        &words(&CAMEL_CASE.replace_all(name, "${1}-${2}")),
        SIDE_WORDS,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileKind {
    Zip,
    SevenZ,
    Exe,
    Msi,
}

/// The kind of a file PlayOut can install on Windows, by its ending: zip and 7z archives (zip by PlayOut's reader,
/// 7z by 7-Zip), programs and installer packages. RAR and tarballs are left out: PlayOut cannot unpack them.
fn kind_of(name: &str) -> Option<FileKind> {
    let n = name.to_lowercase();
    if n.ends_with(".zip") {
        Some(FileKind::Zip)
    } else if n.ends_with(".7z") {
        Some(FileKind::SevenZ)
    } else if n.ends_with(".exe") {
        Some(FileKind::Exe)
    } else if n.ends_with(".msi") {
        Some(FileKind::Msi)
    } else {
        None
    }
}

static NOT_A_BUILD_ENDING: LazyLock<Regex> =
    LazyLock::new(|| re(r"\.(sha256|sha512|sha1|md5|sig|asc|pdb|txt|json|sum)$"));

/// Debug symbols, sources, checksums, signatures and build dependencies: never the game.
pub fn not_a_build(name: &str) -> bool {
    let n = name.to_lowercase();
    if NOT_A_BUILD_ENDING.is_match(&n) {
        return true;
    }
    if any_word_in(&words(name), NOT_A_BUILD_WORDS) {
        return true;
    }
    DEPENDENCY_PREFIXES.iter().any(|p| n.starts_with(p))
}

/// Built for an ARM processor only (PlayOut runs on x64 Windows).
fn arm_only(name: &str) -> bool {
    let w = words(name);
    any_word_in(&w, ARM_WORDS) && !any_word_in(&w, X64_WORDS)
}

/// Its name says another system and not Windows.
fn other_os(name: &str) -> bool {
    let w = words(name);
    any_word_in(&w, OTHER_OS_WORDS) && !any_word_in(&w, WINDOWS_WORDS)
}

static VERSION_IN_NAME: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?:^|[^a-z0-9])v?[0-9]+(?:\.[0-9]+)+|(?:^|[^a-z0-9])v[0-9]+"));

/// A console or phone build: by its ending, or by a platform word after the version number.
fn for_other_platform(name: &str) -> bool {
    let n = name.to_lowercase();
    if PLATFORM_ENDINGS.iter().any(|e| n.ends_with(e)) {
        return true;
    }
    let Some(version) = VERSION_IN_NAME.find(&n) else {
        return false;
    };
    any_word_in(&words(&n[version.end()..]), PLATFORM_WORDS)
}

/// How good a Windows x64 build `name` looks (higher is better), or None when it is not one at all. Every usable
/// file scores above zero, so a lone "Game-Setup.exe" with no system in its name still counts.
pub fn score_windows_asset(name: &str) -> Option<i32> {
    let kind = kind_of(name)?;
    if not_a_build(name) || arm_only(name) || other_os(name) || for_other_platform(name) {
        return None;
    }
    let w = words(name);
    let mut score = 1000;
    if any_word_in(&w, WINDOWS_WORDS) {
        score += 50;
    }
    if any_word_in(&w, X64_WORDS) {
        score += 20;
    }
    if any_word_in(&w, &["setup", "installer", "install"]) {
        score -= 15;
    }
    if is_side_piece(name) {
        score -= 60;
    }
    score += match kind {
        FileKind::Zip => 12,
        FileKind::SevenZ => 10,
        FileKind::Exe => 6,
        FileKind::Msi => 2,
    };
    Some(score)
}

/// Usable as a Windows build at all (the pattern stage only drops what can never run here).
fn usable(name: &str) -> bool {
    kind_of(name).is_some() && !not_a_build(name) && !arm_only(name) && !for_other_platform(name)
}

static OTHER_OS_PACKAGE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i-u:\.(?:appimage|dmg|flatpak|snap|deb|rpm))$"));

/// JS `String.prototype.trim`: white space and line terminators, U+FEFF among them.
fn js_trim(s: &str) -> &str {
    s.trim_matches(|c: char| {
        matches!(
            c,
            '\u{9}'..='\u{d}'
                | ' '
                | '\u{a0}'
                | '\u{1680}'
                | '\u{2000}'..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
        )
    })
}

/// A file name (or a catalog's wildcard pattern) that can never be a Windows x64 build: a phone or console package
/// (.apk, .ipa, ...), a Linux or macOS package (.AppImage, .dmg, .deb, ...) or an ARM-only build. Archives that merely
/// name another system ("-universal.zip") are not ruled out here.
pub fn not_for_windows(name: &str) -> bool {
    OTHER_OS_PACKAGE.is_match(js_trim(name)) || arm_only(name) || for_other_platform(name)
}

/// Separators made one: GitHub turns spaces into dots, and projects switch between . - _ across releases.
fn same_separators(s: &str) -> String {
    s.chars()
        .map(|c| if matches!(c, '.' | '_' | ' ') { '-' } else { c })
        .collect()
}

static DIGITS_OR_NOT: LazyLock<Regex> = LazyLock::new(|| re(r"(?s)[0-9]+|[^0-9]+"));

/// Two names alike but for their numbers: each digit run of one is a digit run of the other.
fn same_shape(a: &str, b: &str) -> bool {
    let a = a.to_lowercase();
    let b = b.to_lowercase();
    let x: Vec<&str> = DIGITS_OR_NOT.find_iter(&a).map(|m| m.as_str()).collect();
    let y: Vec<&str> = DIGITS_OR_NOT.find_iter(&b).map(|m| m.as_str()).collect();
    let starts_with_digit = |s: &str| s.as_bytes().first().is_some_and(u8::is_ascii_digit);
    x.len() == y.len()
        && x.iter().zip(&y).all(|(p, q)| {
            let digits = starts_with_digit(p);
            digits == starts_with_digit(q) && (digits || p == q)
        })
}

/// The files the catalog's pattern means in this release: a wildcard match; else the same with separators made one;
/// else (an exact name with numbers in it, written for another release) the same name with other numbers.
fn by_pattern<'a, A: ReleaseAssetLike>(assets: &[&'a A], pattern: &str) -> Vec<&'a A> {
    let exact: Vec<&A> = assets
        .iter()
        .copied()
        .filter(|a| wildcard_match(pattern, a.name()))
        .collect();
    if !exact.is_empty() {
        return exact;
    }
    let loose_pattern = same_separators(pattern);
    let loose: Vec<&A> = assets
        .iter()
        .copied()
        .filter(|a| wildcard_match(&loose_pattern, &same_separators(a.name())))
        .collect();
    if !loose.is_empty()
        || pattern.contains(['*', '?'])
        || !pattern.bytes().any(|b| b.is_ascii_digit())
    {
        return loose;
    }
    assets
        .iter()
        .copied()
        .filter(|a| same_shape(pattern, a.name()))
        .collect()
}

static NUMBER_RUNS: LazyLock<Regex> = LazyLock::new(|| re(r"[0-9]+([._-][0-9]+)*"));

/// The TS first pass of looseName, `/(?<![0-9a-z])g?(?=[0-9a-f]*\d)(?=[0-9a-f]*[a-f])[0-9a-f]{7,40}(?![0-9a-z])/g`
/// replaced by '#': a commit id (7 to 40 hex digits with both a digit and a letter among them, "g" before it or not)
/// standing as a word of its own. Written by hand: the `regex` crate has no look-around.
fn commit_ids_made_hash(lower: &str) -> String {
    let chars: Vec<char> = lower.chars().collect();
    let is_word = |c: char| c.is_ascii_digit() || c.is_ascii_lowercase();
    let is_hex = |c: char| c.is_ascii_digit() || ('a'..='f').contains(&c);
    // The end of a commit id whose hex digits start at `from`, or None.
    let id_end = |from: usize| -> Option<usize> {
        let mut end = from;
        while end < chars.len() && is_hex(chars[end]) {
            end += 1;
        }
        let run = &chars[from..end];
        // A longer run fails for good: every shorter match would be followed by a hex digit.
        if !(7..=40).contains(&run.len()) {
            return None;
        }
        if !run.iter().any(char::is_ascii_digit) || !run.iter().any(|c| ('a'..='f').contains(c)) {
            return None;
        }
        if end < chars.len() && is_word(chars[end]) {
            return None;
        }
        Some(end)
    };
    let mut out = String::with_capacity(lower.len());
    let mut i = 0;
    while i < chars.len() {
        if i == 0 || !is_word(chars[i - 1]) {
            // "g?" is greedy: with the g first; without it the run would start at 'g', not a hex digit.
            let end = if chars[i] == 'g' {
                id_end(i + 1)
            } else {
                id_end(i)
            };
            if let Some(end) = end {
                out.push('#');
                i = end;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// A name with its version numbers and commit ids made '#' (for comparing names across releases).
fn loose_name(name: &str) -> String {
    let ids_out = commit_ids_made_hash(&name.to_lowercase());
    NUMBER_RUNS.replace_all(&ids_out, "#").into_owned()
}

static VERSION_SHAPED: LazyLock<Regex> = LazyLock::new(|| re(r"^[0-9][0-9A-Za-z.+_-]*$"));

/// The only one of `hits`, or None when there are none or several.
fn one<A>(hits: Vec<&A>) -> Option<&A> {
    if hits.len() == 1 {
        Some(hits[0])
    } else {
        None
    }
}

fn follow_asset_ref<'a, A: ReleaseAssetLike>(
    old_name: &str,
    old_tag: Option<&str>,
    assets: &[&'a A],
) -> Option<&'a A> {
    let old_lower = old_name.to_lowercase();
    let exact = assets
        .iter()
        .copied()
        .find(|a| a.name() == old_name)
        .or_else(|| {
            assets
                .iter()
                .copied()
                .find(|a| a.name().to_lowercase() == old_lower)
        });
    if exact.is_some() {
        return exact;
    }
    let bare = old_tag
        .unwrap_or("")
        .trim_start_matches(|c: char| !c.is_ascii_digit());
    if !bare.is_empty() {
        if let Some(at) = old_name.find(bare) {
            let pre = &old_name[..at];
            let post = &old_name[at + bare.len()..];
            let hit = one(assets
                .iter()
                .copied()
                .filter(|a| {
                    let name = a.name();
                    name.len() > pre.len() + post.len()
                        && name.starts_with(pre)
                        && name.ends_with(post)
                        && VERSION_SHAPED.is_match(&name[pre.len()..name.len() - post.len()])
                })
                .collect());
            if hit.is_some() {
                return hit;
            }
        }
    }
    let want = loose_name(old_name);
    let loose = one(assets
        .iter()
        .copied()
        .filter(|a| loose_name(a.name()) == want)
        .collect());
    if loose.is_some() {
        return loose;
    }
    let ends = |n: &str| -> Option<String> {
        let lower = n.to_lowercase();
        let p: Vec<&str> = lower.split('-').collect();
        if p.len() >= 3 {
            Some(format!("{}|{}", p[0], p[p.len() - 1]))
        } else {
            None
        }
    };
    let want_ends = ends(old_name)?;
    one(assets
        .iter()
        .copied()
        .filter(|a| ends(a.name()).as_deref() == Some(want_ends.as_str()))
        .collect())
}

/// The file of a newer release that is what `old_name` (from release `old_tag`) was: the same name; else the old name
/// with the old version swapped for another version-shaped string; else the same name but for its numbers and commit
/// ids; else (codename releases, "SoH-Ackbar-Delta-Win64.zip" -> "SoH-Blair-Alfa-Win64.zip") the same first and last
/// '-' part. Every guess counts only when exactly one file fits.
pub fn follow_asset<A: ReleaseAssetLike>(
    old_name: &str,
    old_tag: Option<&str>,
    assets: &[A],
) -> Option<A> {
    let refs: Vec<&A> = assets.iter().collect();
    follow_asset_ref(old_name, old_tag, &refs).cloned()
}

static VERSION_WORD: LazyLock<Regex> = LazyLock::new(|| re(r"^v?[0-9]+$"));

/// Of equally good files, the one whose name shares the most (non-number) words with `before`. `list` is never empty.
fn most_like<'a, A: ReleaseAssetLike>(list: &[&'a A], before: Option<&str>) -> &'a A {
    let before = before.unwrap_or("");
    if before.is_empty() || list.len() == 1 {
        return list[0];
    }
    let had: HashSet<String> = words(before)
        .into_iter()
        .filter(|w| !VERSION_WORD.is_match(w))
        .collect();
    let mut best = list[0];
    let mut best_count: i64 = -1;
    for a in list.iter().copied() {
        let count = words(a.name()).iter().filter(|w| had.contains(*w)).count() as i64;
        if count > best_count {
            best = a;
            best_count = count;
        }
    }
    best
}

/// The best-scoring of `list` (ties: the one most like the file installed before, then the largest, as the full game
/// usually is, then by name).
fn best<'a, A: ReleaseAssetLike>(list: &[&'a A], hint: &AssetHint) -> Option<&'a A> {
    let scored: Vec<(&A, i32)> = list
        .iter()
        .copied()
        .filter_map(|a| score_windows_asset(a.name()).map(|s| (a, s)))
        .collect();
    let top = scored.iter().map(|(_, s)| *s).max()?;
    let mut tied: Vec<&A> = scored
        .into_iter()
        .filter(|(_, s)| *s == top)
        .map(|(a, _)| a)
        .collect();
    tied.sort_by(|x, y| {
        y.size()
            .cmp(&x.size())
            .then_with(|| locale_compare(x.name(), y.name()))
    });
    Some(most_like(
        &tied,
        hint.previous_name.as_deref().or(hint.pattern.as_deref()),
    ))
}

fn without_side_pieces<'a, A: ReleaseAssetLike>(assets: &[&'a A]) -> Vec<&'a A> {
    assets
        .iter()
        .copied()
        .filter(|a| !is_side_piece(a.name()))
        .collect()
}

/// The release's own game build when `name` is a side piece (its server, an editor ...) and the release has one.
fn game_instead<'a, A: ReleaseAssetLike>(
    name: &str,
    assets: &[&'a A],
    hint: &AssetHint,
) -> Option<&'a A> {
    if !is_side_piece(name) {
        return None;
    }
    best(&without_side_pieces(assets), hint)
}

/// The Windows x64 build of a release, or None when it has none. In turn: the catalog's pattern (only files that can
/// run on Windows; the best of several), the file installed before followed into this release, then the best score
/// over every file.
pub fn pick_windows_asset<A: ReleaseAssetLike>(
    assets: &[A],
    hint: &AssetHint,
) -> Option<PickedAsset<A>> {
    let assets: Vec<&A> = assets.iter().collect();
    let done = |asset: Option<&A>| -> Option<PickedAsset<A>> {
        asset.map(|asset| PickedAsset {
            asset: asset.clone(),
            installer: is_installer_name(asset.name()),
        })
    };
    let pattern = hint.pattern.as_deref().map(js_trim).unwrap_or("");
    if !pattern.is_empty() {
        let named: Vec<&A> = by_pattern(&assets, pattern)
            .into_iter()
            .filter(|a| usable(a.name()))
            .collect();
        if !named.is_empty() {
            // Prefer what the scorer likes; a pattern naming a file whose name says another OS still wins over nothing.
            let picked = best(&named, hint)
                .unwrap_or_else(|| most_like(&named, hint.previous_name.as_deref()));
            // A catalog naming the game's server or editor by mistake: the game itself, when the release has it.
            return done(Some(
                game_instead(picked.name(), &assets, hint).unwrap_or(picked),
            ));
        }
    }
    if let Some(previous_name) = hint.previous_name.as_deref().filter(|n| !n.is_empty()) {
        let usable_files: Vec<&A> = assets
            .iter()
            .copied()
            .filter(|a| usable(a.name()))
            .collect();
        let followed = follow_asset_ref(previous_name, hint.previous_tag.as_deref(), &usable_files);
        if let Some(followed) = followed.filter(|f| score_windows_asset(f.name()).is_some()) {
            // A side piece installed before (from such a catalog) is not followed when the game is there.
            return done(Some(
                game_instead(followed.name(), &assets, hint).unwrap_or(followed),
            ));
        }
    }
    // The game before any side piece, however their names score.
    done(best(&without_side_pieces(&assets), hint).or_else(|| best(&assets, hint)))
}
