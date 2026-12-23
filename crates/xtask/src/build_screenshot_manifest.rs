//! `cargo xtask build-screenshot-manifest <outDir> [folderId]` (the port of
//! scripts/build-screenshot-manifest.mjs).
//!
//! Builds steam-screenshots.json for PlayOut's Drive screenshot mirror (playout_core::scrapers::screenshot_mirror):
//! lists the public folder's steam_<appId> game folders and their steam-thumb-<key>.jpg files, reads each game's
//! screenshot list from Steam's store, and writes the lists with the Drive file of each thumbnail. Upload the
//! result to the root of the Drive folder (replacing the old one). A re-run resumes from <outDir>/state.json and
//! picks up game folders uploaded since; delete state.json to start over.

use std::collections::VecDeque;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use indexmap::IndexMap;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha1::{Digest, Sha1};

use crate::js::{js_string, js_trim, js_truthy, stringify};

/// The public Drive folder of the mirror.
pub const DEFAULT_FOLDER: &str = "17I39D1VSUFZ2SK_8271tjcG6_BL_ekGk";
const UA: &str = "PlayOut manifest builder";
/// How many game folders are listed at a time.
const WORKERS: usize = 6;

/// One entry of a Drive folder listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub id: String,
    pub name: String,
}

/// One screenshot of a game: Steam's thumbnail and full-size addresses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shot {
    pub thumbnail: String,
    pub full: String,
}

/// What a run has found so far (`<outDir>/state.json`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct State {
    /// The steam_<appId> folders of the Drive folder.
    pub folders: Option<Vec<Entry>>,
    /// Folder name -> thumbnail key -> Drive file id.
    #[serde(default)]
    pub files: IndexMap<String, IndexMap<String, String>>,
    /// App id -> the game's screenshots on Steam.
    #[serde(default)]
    pub details: IndexMap<String, Vec<Shot>>,
}

/// The answer to a GET: the status and, for a 2xx answer, the body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub status: u16,
    pub body: String,
}

/// One GET, without retries: `Err` for a failure of the request itself.
pub type Fetch =
    Arc<dyn Fn(String) -> Pin<Box<dyn Future<Output = Result<Answer>> + Send>> + Send + Sync>;

/// Whether `key` is an array index for JavaScript ("0", "620"; not "007"): such keys come first in an object, in
/// ascending order.
fn array_index(key: &str) -> Option<u32> {
    if key.is_empty()
        || (key.len() > 1 && key.starts_with('0'))
        || !key.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    key.parse::<u32>().ok().filter(|n| *n != u32::MAX)
}

/// The keys of a JavaScript object in its own order: the array-index keys ascending, then the others as inserted.
fn js_key_order<'a>(keys: impl Iterator<Item = &'a String>) -> Vec<&'a String> {
    let keys: Vec<&String> = keys.collect();
    let mut indexes: Vec<(u32, &String)> = keys
        .iter()
        .filter_map(|k| array_index(k).map(|n| (n, *k)))
        .collect();
    indexes.sort_by_key(|(n, _)| *n);
    indexes
        .into_iter()
        .map(|(_, k)| k)
        .chain(keys.iter().copied().filter(|k| array_index(k).is_none()))
        .collect()
}

/// `JSON.stringify(state)`.
fn state_text(state: &State) -> String {
    let mut files = Map::new();
    for name in js_key_order(state.files.keys()) {
        let thumbs = &state.files[name];
        let mut map = Map::new();
        for key in js_key_order(thumbs.keys()) {
            map.insert(key.clone(), json!(thumbs[key]));
        }
        files.insert(name.clone(), Value::Object(map));
    }
    let mut details = Map::new();
    for app_id in js_key_order(state.details.keys()) {
        details.insert(app_id.clone(), json!(state.details[app_id]));
    }
    let mut out = Map::new();
    out.insert("folders".into(), json!(state.folders));
    out.insert("files".into(), Value::Object(files));
    out.insert("details".into(), Value::Object(details));
    stringify(&Value::Object(out), 0)
}

/// The five entities Drive's listing escapes, decoded in the original's order.
pub fn decode(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
}

/// The entries of a Drive "embedded folder view" page.
pub fn parse(html: &str) -> Vec<Entry> {
    let re = Regex::new(r#"id="entry-([A-Za-z0-9_-]+)"[\s\S]*?class="flip-entry-title">([^<]+)<"#)
        .expect("constant regex");
    re.captures_iter(html)
        .map(|m| Entry {
            id: m[1].to_string(),
            name: decode(js_trim(&m[2])),
        })
        .collect()
}

/// The key of a thumbnail: the first 16 characters of the base64url SHA-1 of its address without the query, in
/// lower case (the name of its file in the Drive folder: steam-thumb-<key>.jpg).
pub fn key(thumb: &str) -> String {
    let address = thumb.split('?').next().unwrap_or(thumb).to_lowercase();
    let digest = Sha1::digest(address.as_bytes());
    let mut text = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
    text.truncate(16);
    text
}

/// The real [`Fetch`]: a GET with PlayOut's user agent.
pub fn http_fetch() -> Result<Fetch> {
    let client = reqwest::Client::builder()
        // As Node's fetch.
        .no_proxy()
        .user_agent(UA)
        .build()?;
    Ok(Arc::new(move |url: String| {
        let client = client.clone();
        Box::pin(async move {
            let res = client.get(&url).send().await?;
            let status = res.status().as_u16();
            let body = if res.status().is_success() {
                res.text().await?
            } else {
                String::new()
            };
            Ok(Answer { status, body })
        })
    }))
}

/// A GET that waits and tries again (up to `tries` more times) when the server is busy (429, 5xx) or the request
/// fails; any other refusal is an answer with an empty body.
async fn text(fetch: &Fetch, url: &str, tries: u32) -> Result<Answer> {
    let mut i: u32 = 0;
    loop {
        let result = match fetch(url.to_string()).await {
            Ok(answer) if answer.status == 429 || answer.status >= 500 => {
                Err(anyhow!("status {}", answer.status))
            }
            Ok(answer) if !(200..300).contains(&answer.status) => {
                return Ok(Answer {
                    status: answer.status,
                    body: String::new(),
                })
            }
            other => other,
        };
        match result {
            Ok(answer) => return Ok(answer),
            Err(e) => {
                if i >= tries {
                    return Err(e);
                }
                let factor = if e.to_string().contains("429") { 12 } else { 1 };
                tokio::time::sleep(Duration::from_millis(5000 * u64::from(i + 1) * factor)).await;
            }
        }
        i += 1;
    }
}

async fn listing(fetch: &Fetch, id: &str) -> Result<Vec<Entry>> {
    let url = format!("https://drive.google.com/embeddedfolderview?id={id}");
    Ok(parse(&text(fetch, &url, 5).await?.body))
}

fn save_state(file: &Path, state: &Mutex<State>) -> Result<()> {
    let text = {
        let guard = state.lock().map_err(|_| anyhow!("the state is poisoned"))?;
        state_text(&guard)
    };
    std::fs::write(file, text).with_context(|| format!("cannot write {}", file.display()))
}

/// The screenshots of one game from Steam's `appdetails` answer.
fn shots_of(body: &str, app_id: &str) -> Result<Vec<Shot>> {
    // Not JSON (an error page): no screenshots for this game.
    let parsed: Option<Value> = serde_json::from_str(body).ok();
    let j = parsed.as_ref().and_then(|v| v.get(app_id));
    let list = j
        .filter(|j| js_truthy(Some(j)) && js_truthy(j.get("success")) && js_truthy(j.get("data")))
        .and_then(|j| j.get("data"))
        .and_then(|data| data.get("screenshots"))
        .filter(|s| js_truthy(Some(s)));
    let Some(list) = list else {
        return Ok(Vec::new());
    };
    let Some(items) = list.as_array() else {
        bail!("Steam's screenshots of {app_id} are not a list");
    };
    let first_truthy = |s: &Value, keys: &[&str]| -> String {
        keys.iter()
            .map(|k| s.get(*k))
            .find(|v| js_truthy(*v))
            .map(js_string)
            .unwrap_or_default()
    };
    Ok(items
        .iter()
        .map(|s| {
            let thumbnail = js_trim(&first_truthy(s, &["path_thumbnail", "path_full"])).to_string();
            let full = if js_truthy(s.get("path_full")) {
                js_string(s.get("path_full"))
            } else {
                thumbnail.clone()
            };
            Shot {
                full: js_trim(&full).to_string(),
                thumbnail,
            }
        })
        .filter(|s| !s.thumbnail.is_empty())
        .collect())
}

/// What a run did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    pub games: usize,
    pub matched: usize,
    /// Drive files without a current Steam screenshot.
    pub unmatched: i64,
    pub manifest: PathBuf,
}

/// Build `<out>/steam-screenshots.json` from the Drive folder `root_id`, resuming from `<out>/state.json`.
/// `generated_at`: the manifest's `generatedAt` (an ISO time).
pub async fn build(out: &Path, root_id: &str, fetch: Fetch, generated_at: &str) -> Result<Summary> {
    std::fs::create_dir_all(out).with_context(|| format!("cannot create {}", out.display()))?;
    let state_file = out.join("state.json");
    let state: State = if state_file.exists() {
        let text = std::fs::read_to_string(&state_file)
            .with_context(|| format!("cannot read {}", state_file.display()))?;
        serde_json::from_str(&text)
            .with_context(|| format!("{} is not a state file", state_file.display()))?
    } else {
        State::default()
    };
    let state = Arc::new(Mutex::new(state));
    let result = build_with_state(out, root_id, &fetch, generated_at, &state, &state_file).await;
    if result.is_err() {
        // What was found so far is kept for the next run.
        let _ = save_state(&state_file, &state);
    }
    result
}

async fn build_with_state(
    out: &Path,
    root_id: &str,
    fetch: &Fetch,
    generated_at: &str,
    state: &Arc<Mutex<State>>,
    state_file: &Path,
) -> Result<Summary> {
    let poisoned = || anyhow!("the state is poisoned");
    let game_folder = Regex::new(r"^steam_[0-9]+$").expect("constant regex");
    // Always read the root again: game folders may have been uploaded since the last run.
    let folders: Vec<Entry> = listing(fetch, root_id)
        .await?
        .into_iter()
        .filter(|f| game_folder.is_match(&f.name))
        .collect();
    state.lock().map_err(|_| poisoned())?.folders = Some(folders.clone());
    save_state(state_file, state)?;
    println!("folders {}", folders.len());

    // Drive files per folder (always re-listed unless already seen with thumbnails: uploads may still be
    // landing).
    let todo: VecDeque<Entry> = {
        let state = state.lock().map_err(|_| poisoned())?;
        folders
            .iter()
            .filter(|f| {
                !state
                    .files
                    .get(&f.name)
                    .is_some_and(|thumbs| !thumbs.is_empty())
            })
            .cloned()
            .collect()
    };
    let todo = Arc::new(Mutex::new(todo));
    let listed = Arc::new(Mutex::new(0usize));
    let thumb_name = Regex::new(r"^steam-thumb-([A-Za-z0-9_-]{16})\.jpg$").expect("constant regex");
    let mut workers = tokio::task::JoinSet::new();
    for _ in 0..WORKERS {
        let (todo, listed, state, fetch) =
            (todo.clone(), listed.clone(), state.clone(), fetch.clone());
        let (thumb_name, state_file) = (thumb_name.clone(), state_file.to_path_buf());
        workers.spawn(async move {
            loop {
                let next = todo
                    .lock()
                    .map_err(|_| anyhow!("the queue is poisoned"))?
                    .pop_front();
                let Some(f) = next else {
                    return Ok::<(), anyhow::Error>(());
                };
                let mut thumbs: IndexMap<String, String> = IndexMap::new();
                for e in listing(&fetch, &f.id).await? {
                    if let Some(m) = thumb_name.captures(&e.name) {
                        thumbs.insert(m[1].to_string(), e.id);
                    }
                }
                state
                    .lock()
                    .map_err(|_| anyhow!("the state is poisoned"))?
                    .files
                    .insert(f.name, thumbs);
                let n = {
                    let mut listed = listed
                        .lock()
                        .map_err(|_| anyhow!("the counter is poisoned"))?;
                    *listed += 1;
                    *listed
                };
                if n % 100 == 0 {
                    println!("listed {n}");
                    save_state(&state_file, &state)?;
                }
            }
        });
    }
    while let Some(joined) = workers.join_next().await {
        joined.context("a listing task stopped")??;
    }
    save_state(state_file, state)?;

    let with_thumbs: Vec<Entry> = {
        let state = state.lock().map_err(|_| poisoned())?;
        folders
            .iter()
            .filter(|f| {
                state
                    .files
                    .get(&f.name)
                    .is_some_and(|thumbs| !thumbs.is_empty())
            })
            .cloned()
            .collect()
    };
    println!("folders with thumbnails {}", with_thumbs.len());

    let mut d = 0usize;
    for f in &with_thumbs {
        // "steam_".len()
        let app_id = &f.name[6..];
        if state
            .lock()
            .map_err(|_| poisoned())?
            .details
            .contains_key(app_id)
        {
            continue;
        }
        let url = format!(
            "https://store.steampowered.com/api/appdetails?appids={app_id}&filters=screenshots"
        );
        let answer = text(fetch, &url, 5).await?;
        let shots = shots_of(&answer.body, app_id)?;
        state
            .lock()
            .map_err(|_| poisoned())?
            .details
            .insert(app_id.to_string(), shots);
        d += 1;
        if d % 25 == 0 {
            println!("details {d}");
            save_state(state_file, state)?;
        }
        tokio::time::sleep(Duration::from_millis(1600)).await;
    }
    save_state(state_file, state)?;

    let mut games: IndexMap<String, Value> = IndexMap::new();
    let mut matched = 0usize;
    let mut unmatched = 0i64;
    {
        let state = state.lock().map_err(|_| poisoned())?;
        let none = IndexMap::new();
        for f in &with_thumbs {
            let app_id = &f.name[6..];
            let files = state.files.get(&f.name).unwrap_or(&none);
            let mut with_drive = 0usize;
            let items: Vec<Value> = state
                .details
                .get(app_id)
                .map(Vec::as_slice)
                .unwrap_or(&[])
                .iter()
                .map(|s| {
                    let mut item = Map::new();
                    item.insert("thumbnail".into(), json!(s.thumbnail));
                    item.insert("full".into(), json!(s.full));
                    if let Some(id) = files.get(&key(&s.thumbnail)).filter(|id| !id.is_empty()) {
                        matched += 1;
                        with_drive += 1;
                        item.insert("drive".into(), json!(id));
                    }
                    Value::Object(item)
                })
                .collect();
            unmatched += files.len() as i64 - with_drive as i64;
            if with_drive > 0 {
                games.insert(app_id.to_string(), Value::Array(items));
            }
        }
    }
    let mut games_out = Map::new();
    for app_id in js_key_order(games.keys()) {
        games_out.insert(app_id.clone(), games[app_id].clone());
    }
    let mut manifest = Map::new();
    manifest.insert("version".into(), json!(1));
    manifest.insert("generatedAt".into(), json!(generated_at));
    manifest.insert("games".into(), Value::Object(games_out));
    let manifest_file = out.join("steam-screenshots.json");
    std::fs::write(&manifest_file, stringify(&Value::Object(manifest), 0))
        .with_context(|| format!("cannot write {}", manifest_file.display()))?;
    println!(
        "done: {} games, {matched} thumbnails matched, {unmatched} Drive files without a current Steam screenshot",
        games.len()
    );
    Ok(Summary {
        games: games.len(),
        matched,
        unmatched,
        manifest: manifest_file,
    })
}

/// `new Date().toISOString()`.
pub fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// The command's usage line.
pub const USAGE: &str = "usage: cargo xtask build-screenshot-manifest <outDir> [folderId]";

/// The command. `None`: the arguments were wrong (the caller prints [`USAGE`] and exits with 2).
pub async fn run(args: &[String]) -> Option<Result<Summary>> {
    let out = args.first().filter(|a| !a.is_empty())?;
    let root_id = args
        .get(1)
        .filter(|a| !a.is_empty())
        .map(String::as_str)
        .unwrap_or(DEFAULT_FOLDER);
    let fetch = match http_fetch() {
        Ok(fetch) => fetch,
        Err(e) => return Some(Err(e)),
    };
    Some(build(Path::new(out), root_id, fetch, &now_iso()).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(entries: &[(&str, &str)]) -> String {
        entries
            .iter()
            .map(|(id, name)| {
                format!(
                    "<div class=\"flip-entry\" id=\"entry-{id}\" tabindex=\"0\"><a href=\"x\">\n<div \
                     class=\"flip-entry-title\"> {name} </div></a></div>"
                )
            })
            .collect()
    }

    #[test]
    fn parse_reads_ids_and_decoded_names() {
        let html = page(&[
            ("abc-DEF_1", "steam_620"),
            ("x", "Tom &amp; Jerry &lt;3&gt; &quot;q&quot; &#39;s"),
        ]);
        assert_eq!(
            parse(&html),
            vec![
                Entry {
                    id: "abc-DEF_1".into(),
                    name: "steam_620".into()
                },
                Entry {
                    id: "x".into(),
                    name: "Tom & Jerry <3> \"q\" 's".into()
                },
            ]
        );
    }

    #[test]
    fn key_is_the_base64url_sha1_of_the_address_without_its_query_in_lower_case() {
        // node -e "console.log(crypto.createHash('sha1').update('https://a.example/x.jpg').digest('base64url').slice(0,16))"
        let expected = key("https://a.example/x.jpg");
        assert_eq!(expected, "YD4jf2tj23i2llJ_");
        assert_eq!(key("HTTPS://A.example/X.jpg?t=1"), expected);
        assert_ne!(key("https://a.example/y.jpg"), expected);
        assert!(expected
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'));
    }

    #[test]
    fn object_keys_follow_javascripts_order() {
        let keys = [
            "730".to_string(),
            "steam".to_string(),
            "620".to_string(),
            "007".to_string(),
            "10".to_string(),
        ];
        let ordered: Vec<&str> = js_key_order(keys.iter())
            .into_iter()
            .map(String::as_str)
            .collect();
        assert_eq!(ordered, vec!["10", "620", "730", "steam", "007"]);
    }

    #[test]
    fn shots_of_reads_steams_answer_and_ignores_an_error_page() {
        let body = r#"{"620":{"success":true,"data":{"screenshots":[
            {"id":0,"path_thumbnail":" https://t/1.jpg?t=1 ","path_full":"https://f/1.jpg"},
            {"id":1,"path_full":"https://f/2.jpg"},
            {"id":2}]}}}"#;
        assert_eq!(
            shots_of(body, "620").unwrap(),
            vec![
                Shot {
                    thumbnail: "https://t/1.jpg?t=1".into(),
                    full: "https://f/1.jpg".into()
                },
                Shot {
                    thumbnail: "https://f/2.jpg".into(),
                    full: "https://f/2.jpg".into()
                },
            ]
        );
        assert_eq!(shots_of("<html>busy</html>", "620").unwrap(), vec![]);
        assert_eq!(
            shots_of(r#"{"620":{"success":false}}"#, "620").unwrap(),
            vec![]
        );
        assert_eq!(
            shots_of(r#"{"620":{"success":true,"data":[]}}"#, "620").unwrap(),
            vec![]
        );
    }

    /// A Drive folder and a Steam store, served from memory; counts the requests.
    fn fake(thumb_key: String, requests: Arc<Mutex<Vec<String>>>) -> Fetch {
        Arc::new(move |url: String| {
            let (thumb_key, requests) = (thumb_key.clone(), requests.clone());
            Box::pin(async move {
                requests.lock().unwrap().push(url.clone());
                let ok = |body: String| Ok(Answer { status: 200, body });
                if url.ends_with("id=ROOT") {
                    return ok(page(&[
                        ("f620", "steam_620"),
                        ("f730", "steam_730"),
                        ("fx", "notes"),
                        ("f10", "steam_10"),
                    ]));
                }
                if url.ends_with("id=f620") {
                    return ok(page(&[
                        ("d1", &format!("steam-thumb-{thumb_key}.jpg")),
                        ("d2", "steam-thumb-AAAAAAAAAAAAAAAA.jpg"),
                        ("d3", "cover.jpg"),
                    ]));
                }
                if url.ends_with("id=f730") || url.ends_with("id=f10") {
                    return ok(String::new());
                }
                if url.contains("appids=620&") {
                    return ok(r#"{"620":{"success":true,"data":{"screenshots":[
                        {"path_thumbnail":"https://t/1.jpg?t=5","path_full":"https://f/1.jpg"},
                        {"path_thumbnail":"https://t/2.jpg","path_full":"https://f/2.jpg"}]}}}"#
                        .to_string());
                }
                Ok(Answer {
                    status: 404,
                    body: "gone".into(),
                })
            })
        })
    }

    #[tokio::test(start_paused = true)]
    async fn builds_the_manifest_and_resumes_from_the_state() {
        let dir = tempfile::tempdir().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let fetch = fake(key("https://t/1.jpg"), requests.clone());
        let summary = build(
            dir.path(),
            "ROOT",
            fetch.clone(),
            "2026-11-16T12:00:00.000Z",
        )
        .await
        .unwrap();
        assert_eq!(
            (summary.games, summary.matched, summary.unmatched),
            (1, 1, 1)
        );
        let manifest = std::fs::read_to_string(dir.path().join("steam-screenshots.json")).unwrap();
        assert_eq!(
            manifest,
            concat!(
                r#"{"version":1,"generatedAt":"2026-11-16T12:00:00.000Z","games":{"620":["#,
                r#"{"thumbnail":"https://t/1.jpg?t=5","full":"https://f/1.jpg","drive":"d1"},"#,
                r#"{"thumbnail":"https://t/2.jpg","full":"https://f/2.jpg"}]}}"#
            )
        );
        let state: State =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join("state.json")).unwrap())
                .unwrap();
        assert_eq!(state.folders.as_ref().map(Vec::len), Some(3));
        assert_eq!(state.files["steam_620"].len(), 2);
        assert!(state.files["steam_730"].is_empty());
        assert_eq!(state.details.keys().collect::<Vec<_>>(), vec!["620"]);

        // The second run lists the root and the folders without thumbnails again, and asks Steam nothing.
        requests.lock().unwrap().clear();
        build(dir.path(), "ROOT", fetch, "2026-11-17T00:00:00.000Z")
            .await
            .unwrap();
        let mut second = requests.lock().unwrap().clone();
        second.sort();
        assert_eq!(
            second,
            vec![
                "https://drive.google.com/embeddedfolderview?id=ROOT",
                "https://drive.google.com/embeddedfolderview?id=f10",
                "https://drive.google.com/embeddedfolderview?id=f730",
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_busy_server_is_asked_again_and_another_refusal_is_an_empty_answer() {
        let calls = Arc::new(Mutex::new(0u32));
        let counter = calls.clone();
        let fetch: Fetch = Arc::new(move |url: String| {
            let counter = counter.clone();
            Box::pin(async move {
                let n = {
                    let mut calls = counter.lock().unwrap();
                    *calls += 1;
                    *calls
                };
                if url.contains("missing") {
                    return Ok(Answer {
                        status: 403,
                        body: "no".into(),
                    });
                }
                if url.contains("down") {
                    return Ok(Answer {
                        status: 503,
                        body: String::new(),
                    });
                }
                Ok(if n < 3 {
                    Answer {
                        status: 429,
                        body: String::new(),
                    }
                } else {
                    Answer {
                        status: 200,
                        body: "ok".into(),
                    }
                })
            })
        });
        assert_eq!(
            text(&fetch, "https://x/busy", 5).await.unwrap(),
            Answer {
                status: 200,
                body: "ok".into()
            }
        );
        assert_eq!(*calls.lock().unwrap(), 3);
        assert_eq!(
            text(&fetch, "https://x/missing", 5).await.unwrap(),
            Answer {
                status: 403,
                body: String::new()
            }
        );
        // Six attempts in all (the first and five more), then the failure.
        *calls.lock().unwrap() = 0;
        let err = text(&fetch, "https://x/down", 5)
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(err, "status 503");
        assert_eq!(*calls.lock().unwrap(), 6);
    }
}
