// ES-DE's scraped media as a local art source (docs/ARCHITECTURE.md §4.6 "Art pipeline", research §13.5):
// `<ES-DE home>\downloaded_media\<system>\{covers,3dboxes,marquees,fanart,screenshots,titlescreens}\<romname>.<ext>`
// plus the `<image>` / `<thumbnail>` / `<marquee>` paths of `gamelists\<system>\gamelist.xml`. One readdir per
// media folder per system, never a stat per ROM; keyed by `romSystemId` + `romName`.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use futures::future::{BoxFuture, FutureExt, Shared};
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::types::{ArtKind, Game, Settings};
use quick_xml::events::Event;
use quick_xml::Reader;

use super::{extname, local_candidate, sniff_local, KeyedMemo, Memo};
use crate::emulation::esde_import::parse_esde_settings;
use crate::logger::Logger;
use crate::scrapers::types::{ArtCandidate, ArtCandidates, ArtIds, ArtSourceId, LocalArtSource};
use crate::util::fs::{is_directory, list_dir, read_text_if_exists};
use crate::util::paths::{known_folders, lexical_normalize};
use crate::util::text::js_trim;

const SOURCE_ID: ArtSourceId = ArtSourceId::EsdeMedia;
const IMAGE_EXTENSIONS: [&str; 4] = [".png", ".jpg", ".jpeg", ".webp"];

/// ES-DE media folders per kind, best first. Screenshots double as the hero fallback (16:9, accepted as `fallback`).
fn media_folders(kind: ArtKind) -> &'static [&'static str] {
    match kind {
        ArtKind::Cover => &["covers", "3dboxes"],
        ArtKind::Logo => &["marquees"],
        ArtKind::Hero => &["fanart", "screenshots"],
        ArtKind::Screenshot => &["screenshots", "titlescreens"],
        _ => &[],
    }
}

/// gamelist.xml elements per kind, best first.
fn gamelist_tags(kind: ArtKind) -> &'static [&'static str] {
    match kind {
        ArtKind::Cover => &["thumbnail", "image"],
        ArtKind::Logo => &["marquee"],
        ArtKind::Hero => &["fanart", "image"],
        ArtKind::Screenshot => &["image"],
        _ => &[],
    }
}

#[derive(Clone, Default)]
pub struct EsdeMediaOptions {
    /// Override the ES-DE home (tests); default `settings.library.esdeHome` or `%USERPROFILE%\ES-DE`.
    pub esde_home: Option<PathBuf>,
    pub log: Option<Logger>,
}

struct EsdeIndex {
    esde_home: PathBuf,
    media_dir: PathBuf,
}

/// The media of one gamelist entry: tag -> absolute media path.
pub type GamelistMedia = IndexMap<String, PathBuf>;

// ---------------------------------------------------------------------------
// gamelist.xml, read as fast-xml-parser read it (attributes ignored, values kept as trimmed text)
// ---------------------------------------------------------------------------

/// What fast-xml-parser made of an element: its trimmed text when it holds no element, else its child elements.
enum XmlValue {
    Text(String),
    Object(XmlObject),
}

/// Child elements by tag name, in document order; a name used more than once holds every one (an array in TS).
type XmlObject = IndexMap<String, Vec<XmlValue>>;

/// The entities fast-xml-parser replaces by default, in its order (`&amp;` last); anything else stays as written.
fn decode_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_string();
    }
    text.replace("&apos;", "'")
        .replace("&gt;", ">")
        .replace("&lt;", "<")
        .replace("&quot;", "\"")
        .replace("&amp;", "&")
}

/// fast-xml-parser's `maxNestedTags`: a deeper document is refused.
const MAX_NESTED_TAGS: usize = 100;

struct OpenElement {
    name: String,
    text: String,
    children: XmlObject,
}

impl OpenElement {
    fn close(self) -> (String, XmlValue) {
        let value = if self.children.is_empty() {
            XmlValue::Text(js_trim(&self.text).to_string())
        } else {
            XmlValue::Object(self.children)
        };
        (self.name, value)
    }
}

fn add_element(stack: &mut [OpenElement], root: &mut XmlObject, name: String, value: XmlValue) {
    let children = match stack.last_mut() {
        Some(parent) => &mut parent.children,
        None => root,
    };
    children.entry(name).or_default().push(value);
}

/// Parse a document into its top-level elements, as leniently as fast-xml-parser did: closing tags are not matched
/// by name, elements still open at the end are closed there and one closing tag too many does no harm at the end of
/// the document. A tag that is cut off is an error, and so is an element after that extra closing tag.
fn parse_xml(xml: &str) -> anyhow::Result<XmlObject> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().check_end_names = false;
    reader.config_mut().allow_unmatched_ends = true;
    let mut root = XmlObject::new();
    let mut stack: Vec<OpenElement> = Vec::new();
    // The document itself was closed by a closing tag that had no opening tag.
    let mut closed = false;
    loop {
        match reader.read_event()? {
            Event::Start(_) | Event::Empty(_) if closed => {
                anyhow::bail!("An element after a closing tag that has no opening tag.")
            }
            Event::Start(start) => {
                if stack.len() > MAX_NESTED_TAGS {
                    anyhow::bail!("Maximum nested tags exceeded");
                }
                stack.push(OpenElement {
                    name: String::from_utf8_lossy(start.name().as_ref()).into_owned(),
                    text: String::new(),
                    children: XmlObject::new(),
                });
            }
            Event::Empty(empty) => {
                let name = String::from_utf8_lossy(empty.name().as_ref()).into_owned();
                add_element(&mut stack, &mut root, name, XmlValue::Text(String::new()));
            }
            Event::End(_) => {
                let Some(open) = stack.pop() else {
                    closed = true;
                    continue;
                };
                let (name, value) = open.close();
                add_element(&mut stack, &mut root, name, value);
            }
            Event::Text(text) => {
                if let Some(open) = stack.last_mut() {
                    open.text
                        .push_str(&decode_entities(&String::from_utf8_lossy(&text)));
                }
            }
            Event::CData(data) => {
                if let Some(open) = stack.last_mut() {
                    open.text.push_str(&String::from_utf8_lossy(&data));
                }
            }
            Event::Eof => break,
            // The declaration, comments, processing instructions and a DOCTYPE carry nothing a gamelist needs.
            _ => {}
        }
    }
    while let Some(open) = stack.pop() {
        let (name, value) = open.close();
        add_element(&mut stack, &mut root, name, value);
    }
    Ok(root)
}

/// `object[key]` when it is one non-empty text value (`typeof value === 'string' && value`): a name used more than
/// once is an array in TS and an element with children an object, neither of which the reader takes.
fn text_of<'a>(object: &'a XmlObject, key: &str) -> Option<&'a str> {
    match object.get(key)?.as_slice() {
        [XmlValue::Text(text)] if !text.is_empty() => Some(text),
        _ => None,
    }
}

/// Node's `path.basename` of a path whose separators are all '/'.
fn basename(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(i) => &trimmed[i + 1..],
        None => trimmed,
    }
}

/// ROM base name without its extension, lower-cased: the key both the media folders and the gamelist use.
pub fn rom_key(name: &str) -> String {
    let name = name.replace('\\', "/");
    let base = basename(&name);
    let stem = match base.rfind('.') {
        Some(dot) if dot > 0 => &base[..dot],
        _ => base,
    };
    stem.to_lowercase()
}

/// `<game>` entries of a gamelist -> ROM key -> tag -> absolute media path. Exported for tests.
pub fn parse_gamelist_media(xml: &str, system_dir: &Path) -> HashMap<String, GamelistMedia> {
    let mut out: HashMap<String, GamelistMedia> = HashMap::new();
    let Ok(doc) = parse_xml(xml.strip_prefix('\u{FEFF}').unwrap_or(xml)) else {
        return out;
    };
    // `doc.gameList?.game ?? []`: one `gameList` element that holds elements.
    let games = match doc.get("gameList").map(Vec::as_slice) {
        Some([XmlValue::Object(list)]) => list.get("game").map(Vec::as_slice).unwrap_or(&[]),
        _ => &[],
    };
    for entry in games {
        let XmlValue::Object(entry) = entry else {
            continue;
        };
        let Some(path) = text_of(entry, "path") else {
            continue;
        };
        let mut media = GamelistMedia::new();
        for tag in ["image", "thumbnail", "marquee", "fanart"] {
            let Some(value) = text_of(entry, tag) else {
                continue;
            };
            let as_path = Path::new(value);
            // Node's `isAbsolute` also takes a path that only starts at a root ("\media\x.png") on Windows.
            let resolved = if as_path.is_absolute() || as_path.has_root() {
                lexical_normalize(as_path)
            } else {
                lexical_normalize(system_dir.join(value.strip_prefix("./").unwrap_or(value)))
            };
            media.insert(tag.to_string(), resolved);
        }
        if !media.is_empty() {
            out.insert(rom_key(path), media);
        }
    }
    out
}

/// Node's `path.dirname`.
fn dirname(path: &Path) -> PathBuf {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        Some(_) => PathBuf::from("."),
        // A root (or nothing at all) is its own dirname.
        None if path.as_os_str().is_empty() => PathBuf::from("."),
        None => path.to_path_buf(),
    }
}

/// `%ESPATH%` in any case, replaced by `home`.
fn replace_espath(value: &str, home: &str) -> String {
    const TOKEN: &str = "%espath%";
    let lower = value.to_ascii_lowercase();
    let mut out = String::with_capacity(value.len());
    let mut at = 0;
    while let Some(found) = lower[at..].find(TOKEN) {
        out.push_str(&value[at..at + found]);
        out.push_str(home);
        at += found + TOKEN.len();
    }
    out.push_str(&value[at..]);
    out
}

fn expand_esde_path(value: &str, esde_home: &Path) -> PathBuf {
    let home = dirname(esde_home).to_string_lossy().into_owned();
    // /^~(?=[\\/]|$)/
    let expanded = match value.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with(['\\', '/']) => format!("{home}{rest}"),
        _ => value.to_string(),
    };
    lexical_normalize(replace_espath(&expanded, &home))
}

// ---------------------------------------------------------------------------
// Source
// ---------------------------------------------------------------------------

/// ROM key -> absolute path.
type Folder = Arc<HashMap<String, PathBuf>>;
type Gamelist = Arc<HashMap<String, GamelistMedia>>;

pub struct EsdeMediaSource {
    options: EsdeMediaOptions,
    index: Memo<Option<Arc<EsdeIndex>>>,
    /// `<mediaDir>\<system>\<folder>` -> ROM key -> absolute path.
    folders: KeyedMemo<PathBuf, Folder>,
    /// system -> gamelist media.
    gamelists: KeyedMemo<String, Gamelist>,
    last_settings: Mutex<Option<Arc<Settings>>>,
}

pub fn create_esde_media_source(options: Option<EsdeMediaOptions>) -> EsdeMediaSource {
    EsdeMediaSource {
        options: options.unwrap_or_default(),
        index: Memo::new(),
        folders: KeyedMemo::new(),
        gamelists: KeyedMemo::new(),
        last_settings: Mutex::new(None),
    }
}

async fn build_index(options: EsdeMediaOptions, settings: Arc<Settings>) -> Option<Arc<EsdeIndex>> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(home) = options
        .esde_home
        .as_ref()
        .filter(|home| !home.as_os_str().is_empty())
    {
        candidates.push(home.clone());
    } else {
        let configured = settings
            .library
            .esde_home
            .as_deref()
            .filter(|configured| !configured.is_empty());
        if let Some(configured) = configured {
            candidates.push(PathBuf::from(configured));
            candidates.push(Path::new(configured).join("ES-DE"));
        }
        candidates.push(known_folders().user_profile.join("ES-DE"));
    }
    let mut homes: Vec<PathBuf> = Vec::new();
    for candidate in candidates {
        let home = lexical_normalize(candidate);
        if !homes.contains(&home) {
            homes.push(home);
        }
    }
    for home in homes {
        let has_media = is_directory(home.join("downloaded_media")).await;
        let has_gamelists = is_directory(home.join("gamelists")).await;
        if !has_media && !has_gamelists {
            continue;
        }
        let parsed = parse_esde_settings(
            &read_text_if_exists(home.join("settings").join("es_settings.xml"))
                .await
                .unwrap_or_default(),
        );
        let media_dir = match parsed
            .media_directory
            .as_deref()
            .filter(|dir| !dir.is_empty())
        {
            Some(dir) => expand_esde_path(dir, &home),
            None => home.join("downloaded_media"),
        };
        if let Some(log) = &options.log {
            log.info(format!(
                "esde-media: using {} (media: {})",
                home.display(),
                media_dir.display()
            ));
        }
        return Some(Arc::new(EsdeIndex {
            esde_home: home,
            media_dir,
        }));
    }
    None
}

async fn build_folder(dir: PathBuf) -> Folder {
    let mut map: HashMap<String, PathBuf> = HashMap::new();
    for e in list_dir(&dir).await {
        if !e.is_file() || !IMAGE_EXTENSIONS.contains(&extname(&e.name).to_lowercase().as_str()) {
            continue;
        }
        map.entry(rom_key(&e.name))
            .or_insert_with(|| dir.join(&e.name));
    }
    Arc::new(map)
}

async fn build_gamelist(esde_home: PathBuf, system: String) -> Gamelist {
    let file = esde_home
        .join("gamelists")
        .join(&system)
        .join("gamelist.xml");
    Arc::new(match read_text_if_exists(&file).await {
        Some(xml) => parse_gamelist_media(&xml, &dirname(&file)),
        None => HashMap::new(),
    })
}

impl EsdeMediaSource {
    fn remember(&self, settings: &Settings) -> Arc<Settings> {
        let settings = Arc::new(settings.clone());
        *self.last_settings.lock() = Some(Arc::clone(&settings));
        settings
    }

    fn index_memo(
        &self,
        settings: Arc<Settings>,
    ) -> Shared<BoxFuture<'static, Option<Arc<EsdeIndex>>>> {
        self.index
            .get_or_init(|| build_index(self.options.clone(), settings).boxed())
    }

    fn folder(&self, dir: PathBuf) -> Shared<BoxFuture<'static, Folder>> {
        self.folders
            .get_or_init(dir.clone(), || build_folder(dir).boxed())
    }

    fn gamelist(&self, esde_home: &Path, system: &str) -> Shared<BoxFuture<'static, Gamelist>> {
        self.gamelists.get_or_init(system.to_string(), || {
            build_gamelist(esde_home.to_path_buf(), system.to_string()).boxed()
        })
    }

    async fn candidate(&self, path: &Path, kind: ArtKind) -> Option<ArtCandidate> {
        let info = sniff_local(path, kind).await?;
        Some(local_candidate(kind, SOURCE_ID, path, &info))
    }
}

#[async_trait]
impl LocalArtSource for EsdeMediaSource {
    fn id(&self) -> ArtSourceId {
        SOURCE_ID
    }

    async fn is_available(&self, settings: &Settings) -> anyhow::Result<bool> {
        let settings = self.remember(settings);
        Ok(self.index_memo(settings).await.is_some())
    }

    async fn index(&self, settings: &Settings) -> anyhow::Result<()> {
        let settings = self.remember(settings);
        self.index_memo(settings).await;
        Ok(())
    }

    fn reset(&self) {
        self.index.clear();
        self.folders.clear();
        self.gamelists.clear();
    }

    async fn lookup(
        &self,
        _game: &Game,
        ids: &ArtIds,
        kinds: &[ArtKind],
    ) -> anyhow::Result<ArtCandidates> {
        let mut out = ArtCandidates::default();
        let system = ids.rom_system_id.as_deref().filter(|s| !s.is_empty());
        let rom_name = ids.rom_name.as_deref().filter(|s| !s.is_empty());
        let last_settings = self.last_settings.lock().clone();
        let (Some(system), Some(rom_name), Some(last_settings)) = (system, rom_name, last_settings)
        else {
            return Ok(out);
        };
        let Some(idx) = self.index_memo(last_settings).await else {
            return Ok(out);
        };
        // `romName` is already the base name without its extension (`art-ids.ts`); `romKey` would strip everything
        // after the last dot of "Super Mario Bros. (World)" and miss every name with an abbreviation in it.
        let key = rom_name.to_lowercase();
        let rel_dir = ids.rom_rel_dir.as_deref().filter(|s| !s.is_empty());
        for &kind in kinds {
            if kind == ArtKind::Icon {
                continue;
            }
            let mut paths: Vec<PathBuf> = Vec::new();
            for name in media_folders(kind) {
                // ES-DE keeps a sub-folder's media in the same sub-folder; the top level is the fallback.
                let top = idx.media_dir.join(system).join(name);
                let mut dirs: Vec<PathBuf> = Vec::new();
                if let Some(rel_dir) = rel_dir {
                    let mut sub = top.clone();
                    for part in rel_dir.split('/') {
                        sub.push(part);
                    }
                    // `join` normalizes: a sub-path that leads nowhere else is the top level itself.
                    dirs.push(lexical_normalize(sub));
                }
                dirs.push(top);
                for dir in dirs {
                    let folder = self.folder(dir).await;
                    if let Some(path) = folder.get(&key) {
                        paths.push(path.clone());
                        break;
                    }
                }
            }
            let gamelist = self.gamelist(&idx.esde_home, system).await;
            let listed = gamelist.get(&key);
            for tag in gamelist_tags(kind) {
                if let Some(path) = listed.and_then(|media| media.get(*tag)) {
                    if !paths.contains(path) {
                        paths.push(path.clone());
                    }
                }
            }
            let mut found: Vec<ArtCandidate> = Vec::new();
            for path in &paths {
                if let Some(c) = self.candidate(path, kind).await {
                    found.push(c);
                }
                if !found.is_empty() && kind != ArtKind::Screenshot {
                    break;
                }
            }
            if !found.is_empty() {
                out.insert(kind, found);
            }
        }
        Ok(out)
    }
}
