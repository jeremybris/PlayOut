//! The routes: which handler answers what, and in which shape.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use hyper::body::Incoming;
use hyper::header::{
    HeaderMap, HeaderValue, ACCEPT_RANGES, AUTHORIZATION, CACHE_CONTROL, CONNECTION,
    CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, RANGE,
};
use hyper::{Method, Request, Response, StatusCode};
use regex::Regex;
use serde::Serialize;
use serde_json::{json, Map, Value};
use tokio::time::Instant;
use url::Url;

use super::body::{http_error, AnswerBody, HttpError, RequestBody};
use super::connection::{Connection, Server, HEADERS_TIMEOUT};
use super::{
    ClientRecord, EmulationUpload, HostHandlers, MediaKindParam, MediaResult, OptionalHandler,
    PairRequest, PairResult, PrepareResult, RequestContext, RomFilesOptions, MAX_TABS_BODY_BYTES,
};
use crate::achievements::gog::js::js_number;
use crate::streaming::emulation_sync::types::{
    EmulationCommit, EmulationDelete, UPLOAD_CHUNK_BYTES,
};
use crate::streaming::emulation_sync::SyncRefused;
use crate::streaming::favorites_sync::MAX_FAVORITES_BODY_BYTES;
use crate::streaming::igdb_login_sync::MAX_IGDB_LOGIN_BODY_BYTES;
use crate::streaming::pairing::is_moonlight_pin;
use crate::streaming::playtime_sync::MAX_PLAYTIME_BODY_BYTES;
use crate::streaming::review_scores_sync::MAX_REVIEW_SCORES_BODY_BYTES;
use crate::streaming::steam_achievements_sync::MAX_STEAM_ACHIEVEMENTS_BODY_BYTES;
use crate::util::text::js_trim;

type Answer = Response<AnswerBody>;

const OCTET_STREAM: &str = "application/octet-stream";
/// JavaScript's `Number.MAX_SAFE_INTEGER`.
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
/// Stands for a number that is no count (negative, a fraction, not a number).
///
/// PORT-NOTE: TS handed such a number on, and emulation_sync refused it after its other checks (the sync turned off, a
/// bad id). A count is a `u64` here; this one is past every limit and matches no file, so the same refusal comes from
/// the same place.
const NO_COUNT: u64 = u64::MAX;

static MEDIA_KIND: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(cover|hero|logo|icon|screenshot[0-9])$").expect("MEDIA_KIND is a valid pattern")
});
static BEARER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^Bearer ([A-Za-z0-9_-]{16,128})$").expect("BEARER is a valid pattern")
});
static BYTE_RANGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^bytes=([0-9]+)-([0-9]*)$").expect("BYTE_RANGE is a valid pattern")
});

/// The type of a media file, by its extension.
fn mime_of(file: &Path) -> &'static str {
    let ext = file
        .extension()
        .map(|ext| ext.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        _ => OCTET_STREAM,
    }
}

/// `decodeURIComponent`; None where it throws (a stray `%`, bytes that are not UTF-8).
fn decode_uri_component(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%' {
            let digit = |i: usize| char::from(*bytes.get(i)?).to_digit(16);
            out.push((digit(at + 1)? * 16 + digit(at + 2)?) as u8);
            at += 3;
        } else {
            out.push(bytes[at]);
            at += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// A trimmed text of at most `max` characters; None for anything else, an empty one too.
fn text_of(value: Option<&Value>, max: usize) -> Option<String> {
    let text = js_trim(value?.as_str()?);
    (!text.is_empty() && text.encode_utf16().count() <= max).then(|| text.to_string())
}

/// The first `name` of the query (`url.searchParams.get(name)`).
fn query_param(url: &Url, name: &str) -> Option<String> {
    url.query_pairs()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

/// A whole number a count can be, else [`NO_COUNT`].
fn count_of(n: f64) -> u64 {
    if n.fract() == 0.0 && (0.0..=MAX_SAFE_INTEGER).contains(&n) {
        n as u64
    } else {
        NO_COUNT
    }
}

/// A count in the query: `Number(...)` of it (missing or blank is 0), [`NO_COUNT`] when that is no count.
fn query_count(url: &Url, name: &str) -> u64 {
    count_of(js_number(&Value::from(
        query_param(url, name).unwrap_or_default(),
    )))
}

fn header(text: &str) -> anyhow::Result<HeaderValue> {
    Ok(HeaderValue::from_str(text)?)
}

fn status(code: u16) -> StatusCode {
    StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
}

fn send_json<T: Serialize + ?Sized>(
    connection: &Arc<Connection>,
    code: u16,
    body: &T,
) -> anyhow::Result<Answer> {
    let text = serde_json::to_vec(body)?;
    let length = text.len();
    let mut answer = Response::new(AnswerBody::bytes(text, connection));
    *answer.status_mut() = status(code);
    let headers = answer.headers_mut();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    headers.insert(CONTENT_LENGTH, HeaderValue::from(length));
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(answer)
}

/// `{ "error": code }`, with a message when it says more than the code.
fn send_error(
    connection: &Arc<Connection>,
    code: u16,
    error: &str,
    message: Option<&str>,
) -> Answer {
    let mut body = Map::new();
    body.insert("error".to_string(), Value::from(error));
    if let Some(message) = message {
        body.insert("message".to_string(), Value::from(message));
    }
    send_json(connection, code, &body)
        .unwrap_or_else(|_| Response::new(AnswerBody::bytes("", connection)))
}

/// One request, while it is answered.
struct Call<'a> {
    server: &'a Arc<Server>,
    connection: &'a Arc<Connection>,
    headers: &'a HeaderMap,
    body: &'a mut RequestBody,
}

impl Server {
    /// Answer one request. The work runs in a task of its own: a caller that hangs up does not stop a handler halfway
    /// (as in Node, where the handler never notices).
    pub async fn answer(
        self: Arc<Self>,
        request: Request<Incoming>,
        connection: Arc<Connection>,
    ) -> io::Result<Answer> {
        connection.request_started();
        let deadline = Instant::now() + HEADERS_TIMEOUT;
        let work = {
            let connection = connection.clone();
            crate::main_process::spawn_awaited(async move {
                self.on_request(request, deadline, connection).await
            })
        };
        match work.await {
            Ok(answer) => Ok(answer),
            // A handler that panicked took its answer with it.
            Err(_) => Ok(send_error(&connection, 500, "internal", None)),
        }
    }

    async fn on_request(
        self: Arc<Self>,
        request: Request<Incoming>,
        deadline: Instant,
        connection: Arc<Connection>,
    ) -> Answer {
        let (head, incoming) = request.into_parts();
        let mut body = RequestBody::new(incoming, &head.headers, deadline, connection.clone());
        let target = head.uri.to_string();
        let call = Call {
            server: &self,
            connection: &connection,
            headers: &head.headers,
            body: &mut body,
        };
        // Boxed: the routes make a large future.
        let err = match Box::pin(call.handle(&head.method, &target)).await {
            Ok(answer) => {
                body.drain();
                return answer;
            }
            Err(err) => err,
        };
        let log = &self.deps.log;
        if let Some(refused) = err.downcast_ref::<HttpError>() {
            if refused.status >= 500 {
                log.warn(format!("{} {target}: {refused}", head.method));
            }
            let mut answer = send_error(&connection, refused.status, refused.code, None);
            if refused.closes {
                // The rest of the body it was just refused for is not read: dropping it closes that side.
                answer
                    .headers_mut()
                    .insert(CONNECTION, HeaderValue::from_static("close"));
                drop(body);
            } else {
                body.drain();
            }
            return answer;
        }
        // Reading the rest of a refused upload lets the answer reach the client.
        body.drain();
        if let Some(refused) = err.downcast_ref::<SyncRefused>() {
            let message = Some(refused.message.as_str())
                .filter(|message| !message.is_empty() && *message != refused.code);
            return send_error(&connection, refused.status, &refused.code, message);
        }
        let path = target.split('?').next().unwrap_or_default();
        log.error_with(
            format!("{} {path} failed:", head.method),
            format!("{err:#}"),
        );
        send_error(&connection, 500, "internal", None)
    }
}

impl Call<'_> {
    fn json<T: Serialize + ?Sized>(&self, code: u16, body: &T) -> anyhow::Result<Answer> {
        send_json(self.connection, code, body)
    }

    /// The caller's `body`, for a handler this host has.
    async fn body_for(
        &mut self,
        handlers: &Arc<dyn HostHandlers>,
        handler: OptionalHandler,
        max: usize,
    ) -> anyhow::Result<Value> {
        if !handlers.has(handler) {
            return Err(http_error(404, "not-found"));
        }
        self.body.read_json(Some(max)).await
    }

    /// The answer of a handler that may refuse the caller (None).
    fn json_or_refused<T: Serialize>(
        &self,
        answer: Option<T>,
        refusal: &'static str,
    ) -> anyhow::Result<Answer> {
        match answer {
            Some(answer) => self.json(200, &answer),
            None => Err(http_error(403, refusal)),
        }
    }

    fn authenticate(&self) -> anyhow::Result<ClientRecord> {
        self.headers
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| BEARER.captures(value))
            .and_then(|found| (self.server.deps.auth)(&found[1]))
            .ok_or_else(|| http_error(401, "unauthorized"))
    }

    async fn handle(mut self, method: &Method, target: &str) -> anyhow::Result<Answer> {
        let handlers = self.server.deps.handlers.clone();
        let handlers = &handlers;
        let log = &self.server.deps.log;
        let address = self.connection.address.clone();
        let url = Url::parse("https://host")?.join(target)?;
        let parts = url
            .path()
            .split('/')
            .filter(|part| !part.is_empty())
            .map(|part| decode_uri_component(part).ok_or_else(|| http_error(400, "bad-path")))
            .collect::<anyhow::Result<Vec<String>>>()?;
        if parts.first().map(String::as_str) != Some("v1") {
            return Err(http_error(404, "not-found"));
        }
        let route: Vec<&str> = parts[1..].iter().map(String::as_str).collect();
        let method = method.as_str();

        match (method, route.as_slice()) {
            ("GET", ["info"]) => return self.json(200, &handlers.info()),
            ("POST", ["pair"]) => return self.pair(handlers, address).await,
            _ => {}
        }

        let client = self.authenticate()?;
        let ctx = RequestContext { client, address };
        let ctx = &ctx;

        match (method, route.as_slice()) {
            // `now`: this host's clock, so a client can date the games' last played on its own (an older client ignores
            // it).
            ("GET", ["library"]) => {
                let games = handlers.library(ctx).await?;
                self.json(200, &json!({ "games": games, "now": self.server.now() }))
            }
            ("POST", ["scan"]) => {
                handlers.scan(ctx).await?;
                self.json(202, &handlers.scan_status(ctx).await?)
            }
            ("GET", ["scan"]) => self.json(200, &handlers.scan_status(ctx).await?),
            ("GET", ["media", game_id, kind]) => self.media(handlers, ctx, game_id, kind).await,
            ("GET", ["rom", game_id, "files"]) => {
                let with = query_param(&url, "with").unwrap_or_default();
                let takes = |what: &str| with.split(',').any(|item| item == what);
                let options = RomFilesOptions {
                    ps3_hdd: takes("ps3-hdd"),
                    textures: takes("textures"),
                    updates_dlc: takes("updates-dlc"),
                    ps3_installed: takes("ps3-installed"),
                };
                match handlers.rom_files(ctx, game_id, options).await? {
                    Some(list) => self.json(200, &list),
                    None => Err(http_error(404, "not-found")),
                }
            }
            ("GET", ["rom", game_id, "file"]) => {
                let path = query_param(&url, "path").filter(|path| !path.is_empty());
                let path = path.ok_or_else(|| http_error(400, "bad-request"))?;
                match handlers.rom_file(ctx, game_id, &path).await? {
                    Some(file) => self.send_file(file, OCTET_STREAM, Some(&ctx.client)).await,
                    None => Err(http_error(404, "not-found")),
                }
            }
            ("GET", ["logins"]) => match handlers.logins(ctx)? {
                Some(logins) => self.json(200, &json!({ "logins": logins })),
                None => Err(http_error(403, "logins-off")),
            },
            ("POST", ["logins", "igdb"]) => {
                let body = self
                    .body_for(
                        handlers,
                        OptionalHandler::IgdbLogin,
                        MAX_IGDB_LOGIN_BODY_BYTES,
                    )
                    .await?;
                self.json_or_refused(handlers.igdb_login(ctx, &body).await?, "logins-off")
            }
            ("POST", ["review-scores"]) => {
                let body = self
                    .body_for(
                        handlers,
                        OptionalHandler::ReviewScores,
                        MAX_REVIEW_SCORES_BODY_BYTES,
                    )
                    .await?;
                self.json_or_refused(handlers.review_scores(ctx, &body)?, "review-scores-off")
            }
            ("POST", ["steam-achievements"]) => {
                let body = self
                    .body_for(
                        handlers,
                        OptionalHandler::SteamAchievements,
                        MAX_STEAM_ACHIEVEMENTS_BODY_BYTES,
                    )
                    .await?;
                self.json_or_refused(
                    handlers.steam_achievements(ctx, &body).await?,
                    "steam-achievements-off",
                )
            }
            ("POST", ["library-tabs"]) => {
                let body = self
                    .body_for(handlers, OptionalHandler::LibraryTabs, MAX_TABS_BODY_BYTES)
                    .await?;
                self.json_or_refused(handlers.library_tabs(ctx, &body)?, "tabs-sync-off")
            }
            ("POST", ["favorites"]) => {
                let body = self
                    .body_for(
                        handlers,
                        OptionalHandler::Favorites,
                        MAX_FAVORITES_BODY_BYTES,
                    )
                    .await?;
                self.json_or_refused(handlers.favorites(ctx, &body)?, "favorites-sync-off")
            }
            ("POST", ["playtime"]) => {
                let body = self
                    .body_for(handlers, OptionalHandler::Playtime, MAX_PLAYTIME_BODY_BYTES)
                    .await?;
                self.json_or_refused(handlers.playtime(ctx, &body)?, "playtime-sync-off")
            }
            ("GET", ["achievements", game_id]) => {
                if !handlers.has(OptionalHandler::Achievements) {
                    return Err(http_error(404, "not-found"));
                }
                let info = handlers.achievements(ctx, game_id).await?;
                self.json(200, &json!({ "info": info }))
            }
            ("GET", ["stream", "status"]) => self.json(200, &handlers.stream_status(ctx).await?),
            ("POST", ["stream", what]) => {
                let body = self.body.read_json(None).await?;
                match *what {
                    "prepare" => self.prepare_stream(handlers, ctx, &body).await,
                    "stop" => {
                        handlers.stop_stream(ctx).await?;
                        self.json(200, &json!({}))
                    }
                    _ => Err(http_error(404, "not-found")),
                }
            }
            ("POST", ["moonlight", "pair"]) => {
                let body = self.body.read_json(None).await?;
                let pin = match body.get("pin") {
                    None => None,
                    some => Some(
                        text_of(some, 16)
                            .filter(|pin| is_moonlight_pin(pin))
                            .ok_or_else(|| http_error(400, "bad-request"))?,
                    ),
                };
                self.json(200, &handlers.moonlight_pair(ctx, pin.as_deref()).await?)
            }
            (_, ["emulation", what]) => self.emulation(handlers, ctx, method, what, &url).await,
            ("POST", ["unpair"]) => {
                self.body.read_json(None).await?;
                handlers.unpair(ctx).await?;
                log.info(format!(
                    "{} ({}) unpaired itself",
                    ctx.client.name, ctx.address
                ));
                self.json(200, &json!({}))
            }
            _ => Err(http_error(404, "not-found")),
        }
    }

    async fn pair(
        &mut self,
        handlers: &Arc<dyn HostHandlers>,
        address: String,
    ) -> anyhow::Result<Answer> {
        let log = &self.server.deps.log;
        let body = self.body.read_json(None).await?;
        let text = |name: &str| text_of(body.get(name), 128);
        let (Some(client_id), Some(client_name), Some(proof)) =
            (text("clientId"), text("clientName"), text("proof"))
        else {
            return Err(http_error(400, "bad-request"));
        };
        let result = handlers
            .pair(PairRequest {
                client_id,
                client_name: client_name.clone(),
                proof,
                address: address.clone(),
            })
            .await?;
        match result {
            PairResult::Failed { error } => {
                log.warn(format!(
                    "pairing refused for {client_name} ({address}): {}",
                    error.as_str()
                ));
                self.json(403, &json!({ "error": error }))
            }
            PairResult::Ok {
                host_id,
                host_name,
                token,
                external_ip,
            } => {
                log.info(format!("paired with {client_name} ({address})"));
                let mut answer = json!({
                    "hostId": host_id,
                    "hostName": host_name,
                    "token": token,
                });
                if let Some(external_ip) = external_ip {
                    answer["externalIp"] = Value::from(external_ip);
                }
                self.json(200, &answer)
            }
        }
    }

    async fn media(
        &self,
        handlers: &Arc<dyn HostHandlers>,
        ctx: &RequestContext,
        game_id: &str,
        kind: &str,
    ) -> anyhow::Result<Answer> {
        let not_found = || http_error(404, "not-found");
        if !MEDIA_KIND.is_match(kind) {
            return Err(not_found());
        }
        let kind: MediaKindParam = kind.parse().map_err(|_| not_found())?;
        let media = handlers.media(ctx, game_id, kind).await?;
        match media.ok_or_else(not_found)? {
            MediaResult::Data { data, mime } => {
                let mime = header(&mime)?;
                let length = data.len();
                let mut answer = Response::new(AnswerBody::bytes(data, self.connection));
                let headers = answer.headers_mut();
                headers.insert(CONTENT_TYPE, mime);
                headers.insert(CONTENT_LENGTH, HeaderValue::from(length));
                headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
                Ok(answer)
            }
            MediaResult::File { file, mime } => {
                let mime = mime.unwrap_or_else(|| mime_of(&file).to_string());
                self.send_file(file, &mime, None).await
            }
        }
    }

    async fn prepare_stream(
        &self,
        handlers: &Arc<dyn HostHandlers>,
        ctx: &RequestContext,
        body: &Value,
    ) -> anyhow::Result<Answer> {
        let game_id =
            text_of(body.get("gameId"), 512).ok_or_else(|| http_error(400, "bad-request"))?;
        match handlers.prepare_stream(ctx, &game_id).await? {
            PrepareResult::Failed { error, message } => {
                self.json(409, &json!({ "error": error, "message": message }))
            }
            PrepareResult::Ok {
                sunshine_port,
                warning,
            } => {
                let mut answer = json!({ "app": "PlayOut", "sunshinePort": sunshine_port });
                if let Some(warning) = warning.filter(|warning| !warning.is_empty()) {
                    answer["warning"] = Value::from(warning);
                }
                self.json(200, &answer)
            }
        }
    }

    /// The Emulation folder sync's routes (emulation_sync/).
    async fn emulation(
        &mut self,
        handlers: &Arc<dyn HostHandlers>,
        ctx: &RequestContext,
        method: &str,
        what: &str,
        url: &Url,
    ) -> anyhow::Result<Answer> {
        let bad_request = || http_error(400, "bad-request");
        match (method, what) {
            ("GET", "manifest") => {
                self.connection.allow_slow_answer();
                self.json(200, &handlers.emulation_manifest(ctx).await?)
            }
            ("GET", "file") => {
                let path = query_param(url, "path")
                    .filter(|path| !path.is_empty())
                    .ok_or_else(bad_request)?;
                match handlers.emulation_file(ctx, &path).await? {
                    Some(file) => self.send_file(file, OCTET_STREAM, Some(&ctx.client)).await,
                    None => Err(http_error(404, "not-found")),
                }
            }
            ("PUT", "upload") => {
                let id = query_param(url, "id").unwrap_or_default();
                let data = self.body.read(UPLOAD_CHUNK_BYTES).await?;
                let offset = query_count(url, "offset");
                let total = query_count(url, "total");
                handlers
                    .emulation_upload(
                        ctx,
                        EmulationUpload {
                            id,
                            offset,
                            total,
                            data,
                        },
                    )
                    .await?;
                self.json(200, &json!({}))
            }
            ("POST", "commit") => {
                let body = self.body.read_json(None).await?;
                // The host checks the whole uploaded file before taking it.
                self.connection.allow_slow_answer();
                let commit = commit_of(&body).ok_or_else(bad_request)?;
                handlers.emulation_commit(ctx, commit).await?;
                self.json(200, &json!({}))
            }
            ("POST", "delete") => {
                let body = self.body.read_json(None).await?;
                self.connection.allow_slow_answer();
                let path = text_of(body.get("path"), 1024).ok_or_else(bad_request)?;
                let expect = text_of(body.get("expect"), 64).ok_or_else(bad_request)?;
                handlers
                    .emulation_delete(ctx, EmulationDelete { path, expect })
                    .await?;
                self.json(200, &json!({}))
            }
            _ => Err(http_error(404, "not-found")),
        }
    }

    /// A file, or the part of it the caller asks for. `limit_client`: the client whose downloads it counts among.
    async fn send_file(
        &self,
        file: PathBuf,
        mime: &str,
        limit_client: Option<&ClientRecord>,
    ) -> anyhow::Result<Answer> {
        let mime = header(mime)?;
        let size = match tokio::fs::metadata(&file).await {
            Ok(meta) if meta.is_file() => meta.len(),
            _ => return Err(http_error(404, "not-found")),
        };
        let mut start = 0;
        let mut length = size;
        let mut content_range = None;
        if let Some(range) = self.headers.get(RANGE).filter(|range| !range.is_empty()) {
            let found = range
                .to_str()
                .ok()
                .and_then(|range| BYTE_RANGE.captures(js_trim(range)))
                .ok_or_else(|| http_error(416, "bad-range"))?;
            // A number too large for u64 is past the end of any file.
            let first: u64 = found[1].parse().unwrap_or(u64::MAX);
            let last = match &found[2] {
                "" => u64::MAX,
                last => last.parse().unwrap_or(u64::MAX),
            }
            .min(size.saturating_sub(1));
            if first >= size || last < first {
                let mut answer = Response::new(AnswerBody::bytes(
                    r#"{"error":"bad-range"}"#,
                    self.connection,
                ));
                *answer.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
                let headers = answer.headers_mut();
                headers.insert(CONTENT_RANGE, header(&format!("bytes */{size}"))?);
                headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
                return Ok(answer);
            }
            start = first;
            length = last - first + 1;
            content_range = Some(header(&format!("bytes {first}-{last}/{size}"))?);
        }
        let send = match limit_client {
            Some(client) => Some(self.server.start_send(&client.id, file.clone())?),
            None => None,
        };
        let mut answer =
            Response::new(AnswerBody::file(file, start, length, send, self.connection));
        if content_range.is_some() {
            *answer.status_mut() = StatusCode::PARTIAL_CONTENT;
        }
        let headers = answer.headers_mut();
        headers.insert(CONTENT_TYPE, mime);
        headers.insert(CONTENT_LENGTH, HeaderValue::from(length));
        headers.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        if let Some(content_range) = content_range {
            headers.insert(CONTENT_RANGE, content_range);
        }
        Ok(answer)
    }
}

/// The body of POST /v1/emulation/commit; None when a field is not what it should be.
fn commit_of(body: &Value) -> Option<EmulationCommit> {
    let expect = match body.get("expect") {
        Some(Value::Null) => None,
        expect => Some(text_of(expect, 64)?),
    };
    let size = body
        .get("size")?
        .as_f64()
        .filter(|size| size.fract() == 0.0 && size.abs() <= MAX_SAFE_INTEGER)?;
    Some(EmulationCommit {
        id: text_of(body.get("id"), 64)?,
        path: text_of(body.get("path"), 1024)?,
        hash: text_of(body.get("hash"), 64)?,
        // A negative one passes here, and matches no upload (409 `incomplete`).
        size: count_of(size),
        mtime_ms: body
            .get("mtimeMs")?
            .as_f64()
            .filter(|mtime| mtime.is_finite())?,
        expect,
        backup: (body.get("backup") == Some(&Value::Bool(true))).then_some(true),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_count_in_the_query_is_read_as_number_reads_it() {
        let count = |query: &str| {
            let url = Url::parse(&format!("https://host/v1/emulation/upload?{query}")).unwrap();
            query_count(&url, "offset")
        };
        assert_eq!(count(""), 0);
        assert_eq!(count("offset="), 0);
        assert_eq!(count("offset=524288"), 524_288);
        assert_eq!(count("offset=%201e3%20"), 1000);
        assert_eq!(count("offset=0x10"), 16);
        for bad in ["-1", "1.5", "abc", "inf", "Infinity", "9007199254740992"] {
            assert_eq!(count(&format!("offset={bad}")), NO_COUNT, "{bad}");
        }
    }

    #[test]
    fn a_commit_of_a_negative_size_is_left_to_the_sync_and_one_that_is_no_whole_number_refused() {
        let commit = |size: Value| {
            commit_of(&json!({
                "id": "u1", "path": "a/b", "hash": "h", "size": size, "mtimeMs": 1.5, "expect": null,
            }))
        };
        assert_eq!(commit(json!(12)).unwrap().size, 12);
        assert_eq!(commit(json!(-1)).unwrap().size, NO_COUNT);
        assert!(commit(json!(1.5)).is_none());
        assert!(commit(json!("12")).is_none());
        assert!(commit(json!(9_007_199_254_740_992_i64)).is_none());
        // `expect` must be there: null says that the host has no such file.
        assert!(commit_of(&json!({
            "id": "u1", "path": "a/b", "hash": "h", "size": 1, "mtimeMs": 1,
        }))
        .is_none());
    }
}
