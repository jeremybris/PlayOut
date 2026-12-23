//! EA app / Origin provider (port of `src/main/providers/ea.ts`).

use std::collections::HashSet;
use std::path::{Path, MAIN_SEPARATOR};
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use futures::{FutureExt, StreamExt};
use indexmap::{IndexMap, IndexSet};
use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use playout_shared::platforms::STORE_PLATFORMS;
use playout_shared::types::{
    ClientInfo, LaunchSpec, MediaKind, Platform, ScannedGame, SourceId, StoreSourceId, TrackingSpec,
};

use crate::logger::{create_logger, Logger};
use crate::system::registry::{registry_value, RegistryHive, RegistryValueOptions, RegistryView};
use crate::system::uninstall::{read_uninstall_entries, UninstallEntry};
use crate::util::fs::{
    is_directory, is_file, list_dir, read_text_if_exists, walk, WalkEntry, WalkOptions,
};
use crate::util::ids::hash_short;
use crate::util::paths::{known_folders, lexical_normalize, normalize_path};
use crate::util::text::{display_icon_path, js_trim, remove_trademarks};

use super::types::{GameProvider, ScanContext};

/// The module's logger. PORT-NOTE: its one use in TS was the `detectClient failed` warning, which cannot happen
/// here (see [`EaProvider::detect_client`]); kept for the scope's name.
#[allow(dead_code)]
static LOG: LazyLock<Logger> = LazyLock::new(|| create_logger("providers:ea"));

/// Node's `path.join`: the parts are appended (a part is never taken as a new root) and the whole normalized.
fn join(parts: &[&str]) -> String {
    let joined = parts
        .iter()
        .filter(|part| !part.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join(&MAIN_SEPARATOR.to_string());
    lexical_normalize(Path::new(&joined))
        .to_string_lossy()
        .into_owned()
}

/// Node's `path.dirname`.
fn dirname(path: &str) -> String {
    match Path::new(path).parent() {
        Some(parent) if parent.as_os_str().is_empty() => ".".to_string(),
        Some(parent) => parent.to_string_lossy().into_owned(),
        None => path.to_string(),
    }
}

/// Node's `path.basename`.
fn basename(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Node's `path.extname`: from the last dot of the file name ('' when it has none, or only a leading one).
fn extname(path: &str) -> String {
    Path::new(path)
        .extension()
        .map(|ext| format!(".{}", ext.to_string_lossy()))
        .unwrap_or_default()
}

/// `/^[a-z]:\\/i.test(path)`.
fn is_drive_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\'
}

// ---------------------------------------------------------------------------
// Client (Playnite Origin.cs / Jeshibu EaApp.cs: HKLM\SOFTWARE\WOW6432Node\Origin OriginPath|ClientPath,
// then the EA Desktop keys)
// ---------------------------------------------------------------------------

async fn find_client_exe() -> Option<String> {
    let lookups: [(&str, &str); 4] = [
        ("SOFTWARE\\Origin", "OriginPath"),
        ("SOFTWARE\\Origin", "ClientPath"),
        ("SOFTWARE\\Electronic Arts\\EA Desktop", "DesktopAppPath"),
        ("SOFTWARE\\Electronic Arts\\EA Desktop", "ClientPath"),
    ];
    for (path, name) in lookups {
        let value = registry_value(
            RegistryHive::Hklm,
            path,
            name,
            Some(RegistryValueOptions {
                view: Some(RegistryView::X86),
            }),
        )
        .await;
        if let Some(value) = value.filter(|value| !value.is_empty()) {
            if is_file(&value).await {
                return Some(value);
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Origin LocalContent *.mfst (URL-query text next to the game's download state)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MfstInfo {
    pub offer_id: Option<String>,
    pub install_path: Option<String>,
    /// Origin's download state, e.g. kReadyToStart (installed) or kTransferring.
    pub state: Option<String>,
}

static MFST_EXTENSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\.mfst$").expect("mfst extension regex"));
static TRAILING_DIGITS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(.*?)([0-9]+)$").expect("trailing digits regex"));

/// Parse an Origin manifest: `?currentstate=kReadyToStart&dipinstallpath=C%3A%5C...&id=OFB-EAST%3A109552409&...`.
/// The file name is the offer id without its colon (OFB-EAST109552409.mfst, Origin.OFR.50.0001234.mfst).
pub fn parse_mfst(text: &str, file_name: Option<&str>) -> MfstInfo {
    let trimmed = js_trim(text);
    let body = trimmed.strip_prefix('?').unwrap_or(trimmed);
    // URLSearchParams itself drops one leading '?'.
    let body = body.strip_prefix('?').unwrap_or(body);
    let pairs: Vec<(String, String)> = url::form_urlencoded::parse(body.as_bytes())
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    let get = |name: &str| -> Option<&str> {
        pairs
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    };
    let mut offer_id = get("id")
        .map(js_trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    if offer_id.is_none() {
        if let Some(file_name) = file_name.filter(|name| !name.is_empty()) {
            let base = basename(file_name);
            let stem = MFST_EXTENSION.replace(&base, "").into_owned();
            let derived = if stem.starts_with("Origin") {
                stem
            } else {
                TRAILING_DIGITS.replace(&stem, "${1}:${2}").into_owned()
            };
            offer_id = Some(derived);
        }
    }
    let raw_path = get("dipinstallpath").map(js_trim).filter(|p| !p.is_empty());
    MfstInfo {
        offer_id,
        install_path: raw_path.map(|raw| clean_dir(raw)),
        state: get("currentstate").map(str::to_string),
    }
}

/// Origin writes `<offer>.mfst` the moment a download starts (currentstate kTransferring / kPaused / kEnqueued /
/// kInstalling / kPostTransfer / kPendingEula ...) and only reaches kReadyToStart once the files are complete. Only
/// the completed states count as an install; a manifest without a currentstate is accepted so that manifests from
/// other client versions are not dropped on that field alone.
const MFST_INSTALLED_STATES: [&str; 3] = ["kReadyToStart", "kCompleted", "kInstalled"];

pub fn is_mfst_installed(state: Option<&str>) -> bool {
    match state {
        None | Some("") => true,
        Some(state) => MFST_INSTALLED_STATES.contains(&state),
    }
}

// ---------------------------------------------------------------------------
// __Installer\installerdata.xml (DiPManifest)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct InstallerLauncher {
    /// `[HKEY_LOCAL_MACHINE\...\Install Dir]Game\Bin\game.exe`, a relative path, an absolute path or a URL.
    pub file_path: String,
    pub parameters: String,
    pub trial: bool,
    #[serde(rename = "requires64BitOS")]
    pub requires64_bit_os: bool,
    pub execute_elevated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct InstallerData {
    pub content_ids: Vec<String>,
    /// Locale ('en_US') -> title.
    pub titles: IndexMap<String, String>,
    pub launchers: Vec<InstallerLauncher>,
}

/// One XML element as the TS read it out of fast-xml-parser's object: its attributes (`@_name`), its child elements
/// in document order, and its text (`#text`).
///
/// PORT-NOTE: fast-xml-parser built a plain object per element (a repeated tag, or one of ARRAY_TAGS = contentID,
/// gameTitle, launcher, name, became an array); quick-xml gives events, so the document is gathered into this tree
/// and [`XmlNode::prop`] answers what the property access on that object would have: nothing, a string, an object
/// or an array. Character references (`&#233;`) are decoded here; fast-xml-parser left them as written.
#[derive(Debug, Default)]
struct XmlNode {
    attrs: Vec<(String, String)>,
    children: Vec<(String, XmlNode)>,
    text: String,
}

/// What `object[tagName]` was for a tag that is not one of ARRAY_TAGS.
enum XmlProp<'a> {
    /// `undefined`: no such element.
    Missing,
    /// A string: one element with neither attributes nor child elements.
    Text,
    /// An object: one element with attributes or child elements.
    Object(&'a XmlNode),
    /// An array: the tag is repeated.
    Array,
}

impl XmlNode {
    fn from_start(start: &BytesStart<'_>) -> (String, XmlNode) {
        let name = String::from_utf8_lossy(start.name().as_ref()).into_owned();
        let mut node = XmlNode::default();
        for attr in start.attributes().with_checks(false).flatten() {
            let key = String::from_utf8_lossy(attr.key.as_ref()).into_owned();
            let value = decode_entities(&String::from_utf8_lossy(&attr.value));
            node.attrs.push((key, value));
        }
        (name, node)
    }

    /// `typeof value === 'object'` for the value fast-xml-parser gave this element.
    fn is_object(&self) -> bool {
        !self.attrs.is_empty() || !self.children.is_empty()
    }

    fn named<'a>(&'a self, name: &str) -> Vec<&'a XmlNode> {
        self.children
            .iter()
            .filter(|(child, _)| child == name)
            .map(|(_, node)| node)
            .collect()
    }

    fn prop(&self, name: &str) -> XmlProp<'_> {
        match self.named(name).as_slice() {
            [] => XmlProp::Missing,
            [node] if node.is_object() => XmlProp::Object(node),
            [_] => XmlProp::Text,
            _ => XmlProp::Array,
        }
    }

    /// The element `(object[name] as XmlNode | undefined)` whose own properties the TS went on to read: the one
    /// element of that name (a repeated tag is an array, which has none of them).
    fn sole(&self, name: &str) -> Option<&XmlNode> {
        match self.named(name).as_slice() {
            [node] => Some(node),
            _ => None,
        }
    }

    /// `textOf(value)` of this element.
    fn text_of(&self) -> String {
        js_trim(&self.text).to_string()
    }

    /// `textOf(object[name])` for a tag that is not one of ARRAY_TAGS ('' for a missing or repeated one).
    fn sole_text(&self, name: &str) -> String {
        self.sole(name).map(XmlNode::text_of).unwrap_or_default()
    }

    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

/// The entities of a text or an attribute value. quick-xml gives up on the whole text over one it does not know
/// (`&nbsp;`, a bare `&`); fast-xml-parser replaced the five of XML and left the rest as written, so that is what
/// such a text gets here (`&amp;` last, as there).
fn decode_entities(raw: &str) -> String {
    match quick_xml::escape::unescape(raw) {
        Ok(text) => text.into_owned(),
        Err(_) => raw
            .replace("&apos;", "'")
            .replace("&gt;", ">")
            .replace("&lt;", "<")
            .replace("&quot;", "\"")
            .replace("&amp;", "&"),
    }
}

/// The document as a tree (its top-level elements are the children of the node returned); `None` when it is not
/// XML the reader can follow.
fn parse_xml(xml: &str) -> Option<XmlNode> {
    let mut reader = Reader::from_str(xml);
    // fast-xml-parser does not validate: a closing tag closes the element that is open, whatever its name.
    reader.config_mut().check_end_names = false;
    let mut stack: Vec<(String, XmlNode)> = vec![(String::new(), XmlNode::default())];
    let close = |stack: &mut Vec<(String, XmlNode)>| {
        if stack.len() > 1 {
            if let Some((name, node)) = stack.pop() {
                if let Some((_, parent)) = stack.last_mut() {
                    parent.children.push((name, node));
                }
            }
        }
    };
    loop {
        match reader.read_event() {
            Ok(Event::Start(start)) => stack.push(XmlNode::from_start(&start)),
            Ok(Event::Empty(start)) => {
                let child = XmlNode::from_start(&start);
                if let Some((_, parent)) = stack.last_mut() {
                    parent.children.push(child);
                }
            }
            Ok(Event::End(_)) => close(&mut stack),
            Ok(Event::Text(text)) => {
                let value = decode_entities(&String::from_utf8_lossy(&text));
                if let Some((_, node)) = stack.last_mut() {
                    node.text.push_str(&value);
                }
            }
            Ok(Event::CData(data)) => {
                let value = String::from_utf8_lossy(&data.into_inner()).into_owned();
                if let Some((_, node)) = stack.last_mut() {
                    node.text.push_str(&value);
                }
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(_) => return None,
        }
    }
    // Elements still open at the end of the text are closed there.
    while stack.len() > 1 {
        close(&mut stack);
    }
    stack.pop().map(|(_, root)| root)
}

/// `flag(object[name])`: '1' or 'true'.
fn flag(node: &XmlNode, name: &str) -> bool {
    let text = node.sole_text(name).to_lowercase();
    text == "1" || text == "true"
}

/// The texts of the `name` elements (one of ARRAY_TAGS) by their `locale` attribute ('default' without one).
fn localized(parent: Option<&XmlNode>, name: &str) -> IndexMap<String, String> {
    let mut out = IndexMap::new();
    for node in parent.into_iter().flat_map(|parent| parent.named(name)) {
        let text = node.text_of();
        if text.is_empty() {
            continue;
        }
        let locale = node.attr("locale").map(js_trim).unwrap_or_default();
        let key = if locale.is_empty() { "default" } else { locale };
        out.insert(key.to_string(), text);
    }
    out
}

/// Parse installerdata.xml. Returns `None` when the document is not a DiPManifest.
pub fn parse_installer_data(xml: &str) -> Option<InstallerData> {
    let doc = parse_xml(xml)?;
    // `doc.DiPManifest ?? doc.dipManifest`.
    let manifest = match doc.prop("DiPManifest") {
        XmlProp::Missing => doc.prop("dipManifest"),
        found => found,
    };
    let manifest = match manifest {
        XmlProp::Missing | XmlProp::Text => return None,
        // Several root elements of that name: an array, which has none of the properties read below.
        XmlProp::Array => {
            return Some(InstallerData {
                content_ids: Vec::new(),
                titles: IndexMap::new(),
                launchers: Vec::new(),
            })
        }
        XmlProp::Object(manifest) => manifest,
    };
    let mut content_ids: Vec<String> = Vec::new();
    for id in manifest
        .sole("contentIDs")
        .into_iter()
        .flat_map(|ids| ids.named("contentID"))
    {
        let text = id.text_of();
        if !text.is_empty() && !content_ids.contains(&text) {
            content_ids.push(text);
        }
    }
    let titles = localized(manifest.sole("gameTitles"), "gameTitle");
    let mut launchers: Vec<InstallerLauncher> = Vec::new();
    for node in manifest
        .sole("runtime")
        .into_iter()
        .flat_map(|runtime| runtime.named("launcher"))
    {
        if !node.is_object() {
            continue;
        }
        let file_path = node.sole_text("filePath");
        if file_path.is_empty() {
            continue;
        }
        let names = localized(Some(node), "name");
        launchers.push(InstallerLauncher {
            file_path,
            parameters: node.sole_text("parameters"),
            trial: flag(node, "trial"),
            requires64_bit_os: flag(node, "requires64BitOS"),
            execute_elevated: flag(node, "executeElevated"),
            name: names
                .get("en_US")
                .or_else(|| names.values().next())
                .cloned(),
        });
    }
    Some(InstallerData {
        content_ids,
        titles,
        launchers,
    })
}

/// Playnite: the first non-trial launcher, preferring one that requires a 64-bit OS.
pub fn pick_launcher(launchers: &[InstallerLauncher]) -> Option<&InstallerLauncher> {
    let real: Vec<&InstallerLauncher> = launchers.iter().filter(|l| !l.trial).collect();
    real.iter()
        .find(|l| l.requires64_bit_os)
        .or_else(|| real.first())
        .copied()
        .or_else(|| launchers.first())
}

pub fn pick_title(titles: &IndexMap<String, String>) -> Option<String> {
    titles
        .get("en_US")
        .or_else(|| titles.get("en_GB"))
        .or_else(|| titles.get("default"))
        .or_else(|| titles.values().next())
        .cloned()
}

static REGISTRY_PATH_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\[([^\\\]]+)\\(.+)\\([^\\\]]*)\](.*)$").expect("registry path regex")
});
static URL_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^[a-z][a-z0-9+.-]*://").expect("url regex"));
static WOW6432_PREFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^SOFTWARE\\WOW6432Node\\").expect("wow6432 regex"));

/// The HIVES table: the hive a launcher path names (upper-cased).
fn hive_by_name(name: &str) -> Option<RegistryHive> {
    match name {
        "HKEY_LOCAL_MACHINE" | "HKLM" => Some(RegistryHive::Hklm),
        "HKEY_CURRENT_USER" | "HKCU" => Some(RegistryHive::Hkcu),
        _ => None,
    }
}

/// `(hive, path, value_name)` -> the registry value, `None` when the key or value is missing.
pub type RegistryLookup =
    Arc<dyn Fn(RegistryHive, String, String) -> BoxFuture<'static, Option<String>> + Send + Sync>;

/// Whether a path is there (a file or a folder, as the seam's field says).
pub type PathCheck = Arc<dyn Fn(String) -> BoxFuture<'static, bool> + Send + Sync>;

/// The text of a file, `None` when it cannot be read.
pub type ReadText = Arc<dyn Fn(String) -> BoxFuture<'static, Option<String>> + Send + Sync>;

/// `(file_path, install_dir)` -> the launcher's executable.
pub type ResolveLauncher =
    Arc<dyn Fn(String, String) -> BoxFuture<'static, Option<String>> + Send + Sync>;

/// `walk(root, options)` of util/fs.rs, as a stream.
pub type WalkDir = Arc<dyn Fn(String, WalkOptions) -> BoxStream<'static, WalkEntry> + Send + Sync>;

async fn default_registry_lookup(
    hive: RegistryHive,
    path: String,
    value_name: String,
) -> Option<String> {
    // Playnite tries the 64-bit view first, then the 32-bit one.
    let x64 = registry_value(
        hive,
        &path,
        &value_name,
        Some(RegistryValueOptions {
            view: Some(RegistryView::X64),
        }),
    )
    .await;
    if x64.is_some() {
        return x64;
    }
    registry_value(
        hive,
        &path,
        &value_name,
        Some(RegistryValueOptions {
            view: Some(RegistryView::X86),
        }),
    )
    .await
}

fn is_file_check() -> PathCheck {
    Arc::new(|path: String| async move { is_file(&path).await }.boxed())
}

fn is_directory_check() -> PathCheck {
    Arc::new(|path: String| async move { is_directory(&path).await }.boxed())
}

fn read_text_default() -> ReadText {
    Arc::new(|path: String| async move { read_text_if_exists(&path).await }.boxed())
}

/// Resolve a launcher filePath to an absolute executable: `[HKEY...\Value]relative` through the registry (the value
/// holds the game's install dir), else relative to the install directory. Returns `None` for URLs and missing files.
/// `lookup` defaults to the registry (64-bit view, then 32-bit), `exists` to "is a file".
pub async fn resolve_launcher_path(
    file_path: &str,
    install_dir: &str,
    lookup: Option<RegistryLookup>,
    exists: Option<PathCheck>,
) -> Option<String> {
    if URL_REGEX.is_match(file_path) {
        return None;
    }
    let mut candidates: Vec<String> = Vec::new();
    if let Some(captures) = REGISTRY_PATH_REGEX.captures(file_path) {
        let group = |index: usize| captures.get(index).map_or("", |m| m.as_str());
        let (hive_name, key_path, value_name, relative) = (group(1), group(2), group(3), group(4));
        if let Some(hive) = hive_by_name(&hive_name.to_uppercase()) {
            let key = WOW6432_PREFIX.replace(key_path, "SOFTWARE\\").into_owned();
            let base = match &lookup {
                Some(lookup) => lookup(hive, key, value_name.to_string()).await,
                None => default_registry_lookup(hive, key, value_name.to_string()).await,
            };
            if let Some(base) = base.filter(|base| !base.is_empty()) {
                candidates.push(join(&[&base, relative]));
            }
        }
        candidates.push(join(&[install_dir, relative]));
    } else if is_drive_path(file_path) || file_path.starts_with("\\\\") {
        candidates.push(file_path.to_string());
    } else {
        candidates.push(join(&[install_dir, file_path]));
    }
    for candidate in candidates {
        let found = match &exists {
            Some(exists) => exists(candidate.clone()).await,
            None => is_file(&candidate).await,
        };
        if found {
            return Some(candidate);
        }
    }
    None
}

static PARAMETER_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""([^"]*)"|([^\s\x{FEFF}]+)"#).expect("parameter regex"));

pub fn split_parameters(parameters: &str) -> Vec<String> {
    PARAMETER_REGEX
        .captures_iter(parameters)
        .filter_map(|captures| captures.get(1).or_else(|| captures.get(2)))
        .map(|m| m.as_str().to_string())
        .collect()
}

// ---------------------------------------------------------------------------
// Candidate install directories
// ---------------------------------------------------------------------------

/// Where a candidate folder was seen.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum EaCandidateSource {
    #[serde(rename = "uninstall")]
    Uninstall,
    #[serde(rename = "mfst")]
    Mfst,
    #[serde(rename = "root")]
    Root,
}

impl EaCandidateSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            EaCandidateSource::Uninstall => "uninstall",
            EaCandidateSource::Mfst => "mfst",
            EaCandidateSource::Root => "root",
        }
    }
}

impl std::str::FromStr for EaCandidateSource {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "uninstall" => Ok(EaCandidateSource::Uninstall),
            "mfst" => Ok(EaCandidateSource::Mfst),
            "root" => Ok(EaCandidateSource::Root),
            other => Err(anyhow::anyhow!("unknown EA candidate source: {other}")),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EaCandidate {
    pub dir: String,
    /// Title from the Uninstall entry (trademarks removed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uninstall_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offer_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mfst_state: Option<String>,
    pub sources: IndexSet<EaCandidateSource>,
}

impl EaCandidate {
    /// A candidate with only its folder and where it was seen.
    pub fn new(dir: impl Into<String>, sources: &[EaCandidateSource]) -> Self {
        EaCandidate {
            dir: dir.into(),
            uninstall_title: None,
            display_icon: None,
            offer_id: None,
            mfst_state: None,
            sources: sources.iter().copied().collect(),
        }
    }
}

static EA_PUBLISHER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)electronic arts").expect("publisher regex"));

fn clean_dir(path: &str) -> String {
    path.replace('/', "\\").trim_end_matches('\\').to_string()
}

/// A JS string's `length` (UTF-16 code units).
fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// Uninstall entries published by Electronic Arts, one candidate per install directory (DLC rows share the game's).
pub fn candidates_from_uninstall_entries(entries: &[UninstallEntry]) -> Vec<EaCandidate> {
    let mut by_dir: IndexMap<String, EaCandidate> = IndexMap::new();
    for entry in entries {
        let location = js_trim(&entry.install_location);
        if !EA_PUBLISHER.is_match(&entry.publisher) || location.is_empty() {
            continue;
        }
        let dir = clean_dir(location);
        if !is_drive_path(&dir) {
            continue;
        }
        let key = normalize_path(&dir);
        let title = Some(remove_trademarks(&entry.display_name)).filter(|title| !title.is_empty());
        let icon = Some(display_icon_path(&entry.display_icon)).filter(|icon| !icon.is_empty());
        let Some(existing) = by_dir.get_mut(&key) else {
            by_dir.insert(
                key,
                EaCandidate {
                    dir,
                    uninstall_title: title,
                    display_icon: icon,
                    offer_id: None,
                    mfst_state: None,
                    sources: IndexSet::from([EaCandidateSource::Uninstall]),
                },
            );
            continue;
        };
        // Expansion rows carry longer names ("The Sims 3 Pets"); the base game has the shortest one.
        if let Some(title) = title {
            let shorter = existing
                .uninstall_title
                .as_deref()
                .filter(|current| !current.is_empty())
                .is_none_or(|current| utf16_len(&title) < utf16_len(current));
            if shorter {
                existing.uninstall_title = Some(title);
                if icon.is_some() {
                    existing.display_icon = icon;
                }
            }
        }
    }
    by_dir.into_values().collect()
}

pub fn merge_candidates(lists: &[Vec<EaCandidate>]) -> Vec<EaCandidate> {
    let mut by_dir: IndexMap<String, EaCandidate> = IndexMap::new();
    for list in lists {
        for c in list {
            let key = normalize_path(&c.dir);
            let Some(existing) = by_dir.get_mut(&key) else {
                by_dir.insert(key, c.clone());
                continue;
            };
            if existing.uninstall_title.is_none() {
                existing.uninstall_title = c.uninstall_title.clone();
            }
            if existing.display_icon.is_none() {
                existing.display_icon = c.display_icon.clone();
            }
            if existing.offer_id.is_none() {
                existing.offer_id = c.offer_id.clone();
            }
            if existing.mfst_state.is_none() {
                existing.mfst_state = c.mfst_state.clone();
            }
            existing.sources.extend(c.sources.iter().copied());
        }
    }
    by_dir.into_values().collect()
}

/// File-system access used by the mfst walk; injectable for tests. Every field left `None` is the real thing
/// (the TS took a `Partial<MfstScanDeps>`).
#[derive(Clone, Default)]
pub struct MfstScanDeps {
    /// `%ProgramData%\Origin\LocalContent` by default.
    pub root: Option<String>,
    pub is_directory: Option<PathCheck>,
    pub walk: Option<WalkDir>,
    pub read_text: Option<ReadText>,
}

pub async fn candidates_from_mfst(logger: &Logger, deps: Option<MfstScanDeps>) -> Vec<EaCandidate> {
    let deps = deps.unwrap_or_default();
    let root = deps.root.unwrap_or_else(|| {
        known_folders()
            .program_data
            .join("Origin")
            .join("LocalContent")
            .to_string_lossy()
            .into_owned()
    });
    let dir_exists = deps.is_directory.unwrap_or_else(is_directory_check);
    let walk_dir: WalkDir = deps.walk.unwrap_or_else(|| {
        Arc::new(|root: String, options: WalkOptions| walk(root, options).into_stream().boxed())
    });
    let read_text = deps.read_text.unwrap_or_else(read_text_default);
    if !dir_exists(root.clone()).await {
        return Vec::new();
    }
    let mut out: Vec<EaCandidate> = Vec::new();
    let mut entries = walk_dir(
        root,
        WalkOptions {
            max_depth: Some(2),
            ..Default::default()
        },
    );
    while let Some(entry) = entries.next().await {
        if entry.is_directory || !entry.name.to_lowercase().ends_with(".mfst") {
            continue;
        }
        let path = entry.path.to_string_lossy().into_owned();
        let Some(text) = read_text(path.clone()).await else {
            logger.warn(format!("ea: cannot read {path}"));
            continue;
        };
        let info = parse_mfst(&text, Some(&entry.name));
        let Some(install_path) = info.install_path.filter(|p| !p.is_empty()) else {
            logger.debug(format!(
                "ea: {path} has no dipinstallpath (state {})",
                info.state.as_deref().unwrap_or("unknown")
            ));
            continue;
        };
        // A paused or in-flight download already has its folder and manifest; it is not an installed game.
        if !is_mfst_installed(info.state.as_deref()) {
            logger.debug(format!(
                "ea: {path} skipped, download state {}",
                info.state.as_deref().unwrap_or_default()
            ));
            continue;
        }
        out.push(EaCandidate {
            dir: install_path,
            uninstall_title: None,
            display_icon: None,
            offer_id: info.offer_id,
            mfst_state: info.state,
            sources: IndexSet::from([EaCandidateSource::Mfst]),
        });
    }
    out
}

async fn candidates_from_roots() -> Vec<EaCandidate> {
    let folders = known_folders();
    let roots = [
        folders.program_files.join("EA Games"),
        folders.program_files_x86.join("Origin Games"),
        folders.program_files.join("Origin Games"),
        folders.program_files_x86.join("EA Games"),
    ];
    let mut out = Vec::new();
    for root in roots {
        for entry in list_dir(&root).await {
            if entry.is_directory() {
                out.push(EaCandidate::new(
                    root.join(&entry.name).to_string_lossy().into_owned(),
                    &[EaCandidateSource::Root],
                ));
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// ScannedGame construction
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct EaGameInput {
    pub candidate: EaCandidate,
    pub installer_data: Option<InstallerData>,
    pub exe_path: Option<String>,
    pub launcher_parameters: String,
    /// Uninstall DisplayIcon (.ico/.png) whose existence scan() has verified.
    pub icon_path: Option<String>,
}

pub fn build_scanned_game(input: EaGameInput) -> ScannedGame {
    let EaGameInput {
        candidate,
        installer_data,
        exe_path,
        launcher_parameters,
        icon_path,
    } = input;
    let exe_path = exe_path.filter(|exe| !exe.is_empty());
    let content_id = installer_data
        .as_ref()
        .and_then(|data| data.content_ids.first().cloned())
        .or_else(|| candidate.offer_id.clone());
    let title = remove_trademarks(
        &installer_data
            .as_ref()
            .and_then(|data| pick_title(&data.titles))
            .or_else(|| candidate.uninstall_title.clone())
            .unwrap_or_else(|| basename(&candidate.dir)),
    );
    // `if (contentId)`: an empty id is no id.
    let known_id = content_id.as_deref().filter(|id| !id.is_empty());
    let launch = if let Some(id) = known_id {
        // Verified in Link2EA.exe (parseProtocolOrigin2 handles game/launch with offerIds); used by the Jeshibu addon.
        LaunchSpec::Uri {
            uri: format!("origin2://game/launch?offerIds={id}"),
        }
    } else if let Some(exe) = &exe_path {
        LaunchSpec::Exec {
            file: exe.clone(),
            args: split_parameters(&launcher_parameters),
            cwd: Some(dirname(exe)),
        }
    } else {
        LaunchSpec::Uri {
            uri: "origin2://library/open".to_string(),
        }
    };
    let mut extra: IndexMap<String, Value> = IndexMap::new();
    extra.insert(
        "hasInstallerManifest".into(),
        Value::from(installer_data.is_some()),
    );
    if let Some(id) = known_id {
        extra.insert("contentId".into(), Value::from(id));
    }
    // Every content id of the install (base game + editions), so the account import can recognise this record
    // under any of them (LibraryService.mergeOwned) instead of adding a second, greyed card.
    if let Some(data) = installer_data
        .as_ref()
        .filter(|data| !data.content_ids.is_empty())
    {
        extra.insert("contentIds".into(), Value::from(data.content_ids.join(";")));
    }
    if let Some(offer_id) = candidate.offer_id.as_deref().filter(|id| !id.is_empty()) {
        extra.insert("eaOfferId".into(), Value::from(offer_id));
    }
    let local_media = icon_path
        .filter(|icon| !icon.is_empty())
        .map(|icon| IndexMap::from([(MediaKind::Icon, icon)]));
    ScannedGame {
        source: SourceId::Ea,
        external_id: content_id
            .unwrap_or_else(|| format!("path:{}", hash_short(&normalize_path(&candidate.dir)))),
        platform_id: "ea".to_string(),
        title,
        install_dir: Some(candidate.dir.clone()),
        exe_path,
        rom_path: None,
        launch,
        tracking: TrackingSpec::InstallDir {
            install_dir: candidate.dir.clone(),
        },
        launch_options: None,
        launch_name: None,
        store_playtime_minutes: None,
        last_played: None,
        local_media,
        metadata: None,
        extra: Some(extra),
    }
}

/// File-system and registry access used when a candidate folder is examined; injectable for tests.
#[derive(Clone)]
pub struct CandidateDeps {
    pub is_directory: PathCheck,
    pub is_file: PathCheck,
    pub read_text: ReadText,
    pub resolve_launcher: ResolveLauncher,
}

impl Default for CandidateDeps {
    /// `defaultCandidateDeps`: the disk and the registry.
    fn default() -> Self {
        CandidateDeps {
            is_directory: is_directory_check(),
            is_file: is_file_check(),
            read_text: read_text_default(),
            resolve_launcher: Arc::new(|file_path: String, install_dir: String| {
                async move { resolve_launcher_path(&file_path, &install_dir, None, None).await }
                    .boxed()
            }),
        }
    }
}

const ICON_EXTENSIONS: [&str; 2] = [".ico", ".png"];

/// Examine one candidate folder and build its ScannedGame, or return `None` when the folder is not an installed EA
/// game: missing directory, no EA record at all, or (without an Uninstall row) no resolvable launcher executable.
/// `deps` defaults to the disk and the registry.
pub async fn evaluate_candidate(
    candidate: &EaCandidate,
    logger: &Logger,
    deps: Option<&CandidateDeps>,
) -> Option<ScannedGame> {
    let default_deps;
    let deps = match deps {
        Some(deps) => deps,
        None => {
            default_deps = CandidateDeps::default();
            &default_deps
        }
    };
    if !(deps.is_directory)(candidate.dir.clone()).await {
        logger.debug(format!(
            "ea: {} does not exist ({})",
            candidate.dir,
            candidate
                .sources
                .iter()
                .map(EaCandidateSource::as_str)
                .collect::<Vec<_>>()
                .join(",")
        ));
        return None;
    }
    let manifest_path = join(&[&candidate.dir, "__Installer", "installerdata.xml"]);
    let xml = (deps.read_text)(manifest_path.clone()).await;
    let installer_data = xml.as_deref().and_then(parse_installer_data);
    if xml.is_some() && installer_data.is_none() {
        logger.warn(format!("ea: {manifest_path} is not a DiPManifest"));
    }
    let has_uninstall = candidate.sources.contains(&EaCandidateSource::Uninstall);
    // A folder under EA Games without a manifest and without any EA record is not a known game.
    if installer_data.is_none()
        && !has_uninstall
        && !candidate.sources.contains(&EaCandidateSource::Mfst)
    {
        return None;
    }

    let launcher = installer_data
        .as_ref()
        .and_then(|data| pick_launcher(&data.launchers));
    let mut exe_path: Option<String> = None;
    if let Some(launcher) = launcher {
        exe_path = (deps.resolve_launcher)(launcher.file_path.clone(), candidate.dir.clone())
            .await
            .filter(|exe| !exe.is_empty());
    }
    let display_icon = candidate
        .display_icon
        .as_deref()
        .filter(|icon| !icon.is_empty());
    let icon_ext = display_icon
        .map(|icon| extname(icon).to_lowercase())
        .unwrap_or_default();
    if let Some(icon) = display_icon {
        if exe_path.is_none() && icon_ext == ".exe" && (deps.is_file)(icon.to_string()).await {
            exe_path = Some(icon.to_string());
        }
    }
    // An mfst alone is written as soon as a download starts and a leftover folder keeps its manifest after an
    // uninstall; without an Uninstall row apply the research rule "installed iff the resolved exe exists"
    // (docs/research/playnite-stores.md, EA app).
    if !has_uninstall && exe_path.is_none() {
        logger.debug(format!(
            "ea: {} has no resolvable launcher exe and no Uninstall row (mfst state {}), skipped",
            candidate.dir,
            candidate.mfst_state.as_deref().unwrap_or("unknown")
        ));
        return None;
    }
    // The Uninstall icon survives the removal of the expansion that registered it; only an existing file is usable.
    let mut icon_path: Option<String> = None;
    if let Some(icon) = display_icon {
        if ICON_EXTENSIONS.contains(&icon_ext.as_str()) && (deps.is_file)(icon.to_string()).await {
            icon_path = Some(icon.to_string());
        }
    }
    Some(build_scanned_game(EaGameInput {
        candidate: candidate.clone(),
        launcher_parameters: launcher
            .map(|launcher| launcher.parameters.clone())
            .unwrap_or_default(),
        installer_data,
        exe_path,
        icon_path,
    }))
}

async fn scan(ctx: &ScanContext) -> anyhow::Result<Vec<ScannedGame>> {
    let entries = read_uninstall_entries(Default::default()).await?;
    let (from_mfst, from_roots) = futures::join!(
        candidates_from_mfst(&ctx.log, None),
        candidates_from_roots()
    );
    let candidates = merge_candidates(&[
        candidates_from_uninstall_entries(&entries),
        from_mfst,
        from_roots,
    ]);
    ctx.log
        .debug(format!("ea: {} candidate folder(s)", candidates.len()));

    // PORT-NOTE: the TS wrapped each candidate in a try/catch that skipped it with a warning; evaluate_candidate
    // cannot fail here (an unreadable file is `None`), so there is nothing to catch.
    let mut games: Vec<ScannedGame> = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();
    for candidate in &candidates {
        let Some(game) = evaluate_candidate(candidate, &ctx.log, None).await else {
            continue;
        };
        if !seen_ids.insert(game.external_id.clone()) {
            continue;
        }
        (ctx.progress)(games.len() + 1, Some(&game.title));
        games.push(game);
    }
    ctx.log.info(format!(
        "ea: {} game(s) from {} candidate folder(s)",
        games.len(),
        candidates.len()
    ));
    Ok(games)
}

/// The EA provider (`eaProvider`); see [`ea_provider`] for the shared instance.
#[derive(Debug, Clone, Copy, Default)]
pub struct EaProvider;

#[async_trait]
impl GameProvider for EaProvider {
    fn id(&self) -> SourceId {
        SourceId::Ea
    }

    fn name(&self) -> String {
        "EA App".to_string()
    }

    fn platforms(&self) -> Vec<Platform> {
        STORE_PLATFORMS
            .get(&StoreSourceId::Ea)
            .cloned()
            .into_iter()
            .collect()
    }

    async fn detect_client(&self) -> anyhow::Result<ClientInfo> {
        // PORT-NOTE: the TS caught a failed registry read here and logged `detectClient failed`; the registry
        // helpers answer `None` instead of failing, so there is nothing to catch.
        Ok(match find_client_exe().await {
            Some(exe) => ClientInfo {
                installed: true,
                path: Some(exe),
                version: None,
            },
            None => ClientInfo::default(),
        })
    }

    async fn scan_installed(&self, ctx: &ScanContext) -> anyhow::Result<Vec<ScannedGame>> {
        match scan(ctx).await {
            Ok(games) => Ok(games),
            Err(err) => {
                ctx.log.error_with("ea: scan failed", &err);
                Ok(Vec::new())
            }
        }
    }
}

/// The one EA provider of the app (the TS `eaProvider` constant).
pub fn ea_provider() -> Arc<dyn GameProvider> {
    static PROVIDER: LazyLock<Arc<EaProvider>> = LazyLock::new(|| Arc::new(EaProvider));
    PROVIDER.clone()
}
