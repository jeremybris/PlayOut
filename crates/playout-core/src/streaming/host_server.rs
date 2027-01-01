//! PlayOut's host service: a small JSON API over HTTPS that paired PlayOut computers use for the library, art, ROM
//! downloads and to start a stream. Only /v1/info and /v1/pair answer without a token; everything else needs the
//! bearer token the client got when it paired. The server knows nothing about games or pairing itself: the streaming
//! service supplies `auth` and the handlers, so this file stays about HTTP, limits and errors.
//!
//! PORT-NOTE: Node's `https` server is hyper (HTTP/1.1) over tokio-rustls here. Its limits are kept: Node's per-socket
//! idle timeout, `keepAliveTimeout`, `headersTimeout`, `requestTimeout` and connection caps are in `host_server/
//! connection.rs`. Three details differ, none of which a PlayOut client meets: a request with more than 50 headers is
//! refused (Node dropped the extra ones), a request that is not HTTP gets hyper's bare 400 before the connection closes
//! (Node's `clientError` listener closed it without one), and `requestTimeout` is exact (Node looked every 30 s).

use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value;

use super::emulation_sync::types::{
    js_number, EmulationCommit, EmulationDelete, EmulationManifest,
};
use super::emulation_sync::SyncRefused;
use super::library_tabs_sync::MAX_TABS_DOC_BYTES;
use super::tls::HostCertificate;
use crate::logger::Logger;

mod body;
mod connection;
mod routes;

pub use body::discard_limit;

/// A paired client, as `auth` resolves it from a bearer token.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ClientRecord {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HostInfo {
    pub id: String,
    pub name: String,
    pub version: String,
    pub fingerprint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_ip: Option<String>,
}

/// Why a pairing was refused. `IsHost`: the caller is this PC's own host (the library goes host to client only, never
/// both ways).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PairError {
    #[serde(rename = "wrong-pin")]
    WrongPin,
    #[serde(rename = "expired")]
    Expired,
    #[serde(rename = "locked")]
    Locked,
    #[serde(rename = "not-pairing")]
    NotPairing,
    #[serde(rename = "is-host")]
    IsHost,
}

impl PairError {
    pub fn as_str(&self) -> &'static str {
        match self {
            PairError::WrongPin => "wrong-pin",
            PairError::Expired => "expired",
            PairError::Locked => "locked",
            PairError::NotPairing => "not-pairing",
            PairError::IsHost => "is-host",
        }
    }
}

impl FromStr for PairError {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        [
            PairError::WrongPin,
            PairError::Expired,
            PairError::Locked,
            PairError::NotPairing,
            PairError::IsHost,
        ]
        .into_iter()
        .find(|error| error.as_str() == text)
        .ok_or_else(|| anyhow::anyhow!("unknown pairing error: {text}"))
    }
}

/// What a PC that wants to pair sent (TS: the inline type of `HostHandlers.pair`'s request).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PairRequest {
    pub client_id: String,
    pub client_name: String,
    pub proof: String,
    pub address: String,
}

/// TS: `{ ok: true, ... } | { ok: false, error }`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairResult {
    Ok {
        host_id: String,
        host_name: String,
        token: String,
        external_ip: Option<String>,
    },
    Failed {
        error: PairError,
    },
}

fn js_number_or_none<S: Serializer>(value: &Option<f64>, serializer: S) -> Result<S::Ok, S::Error> {
    match value {
        Some(value) => js_number(value, serializer),
        None => serializer.serialize_none(),
    }
}

/// One file of a game's ROM set (TS: the inline type of `RomFileList.files`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RomFile {
    /// Relative to the host's ROM root, forward slashes.
    pub path: String,
    pub size: u64,
    /// Set on files that change in place (a PS3 game's updates): the client replaces a copy of another time.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "js_number_or_none"
    )]
    pub mtime_ms: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RomFileList {
    pub files: Vec<RomFile>,
    pub total_bytes: u64,
}

/// Why a stream could not be prepared.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PrepareError {
    #[serde(rename = "busy")]
    Busy,
    #[serde(rename = "not-installed")]
    NotInstalled,
    #[serde(rename = "sunshine")]
    Sunshine,
}

impl PrepareError {
    pub fn as_str(&self) -> &'static str {
        match self {
            PrepareError::Busy => "busy",
            PrepareError::NotInstalled => "not-installed",
            PrepareError::Sunshine => "sunshine",
        }
    }
}

impl FromStr for PrepareError {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        [
            PrepareError::Busy,
            PrepareError::NotInstalled,
            PrepareError::Sunshine,
        ]
        .into_iter()
        .find(|error| error.as_str() == text)
        .ok_or_else(|| anyhow::anyhow!("unknown stream error: {text}"))
    }
}

/// TS: `{ ok: true, ... } | { ok: false, error, message }`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrepareResult {
    Ok {
        sunshine_port: u16,
        /// Why a stream to the caller's network may fail (the host's stream ports are not forwarded).
        warning: Option<String>,
    },
    Failed {
        error: PrepareError,
        message: String,
    },
}

/// A launch failure (TS: the inline type of `StreamStatus.lastError`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct StreamLastError {
    pub game_id: String,
    pub message: String,
}

/// What the host knows about the caller's last stream start. `last_error` is a launch failure from the last couple of
/// minutes (the game could not start when Sunshine ran it); it is reported once, reading it clears it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct StreamStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<StreamLastError>,
}

/// Media for one game: bytes in memory or a file on disk. `mime` (TS: `type`) defaults from the file extension.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaResult {
    Data { data: Vec<u8>, mime: String },
    File { file: PathBuf, mime: Option<String> },
}

/// Who is calling: the paired client and the address it connected from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RequestContext {
    pub client: ClientRecord,
    pub address: String,
}

/// Whether this host's library scan is still running (TS: the inline `{ running }`).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ScanStatus {
    pub running: bool,
}

/// What the client of [`HostHandlers::rom_files`] takes besides the ROMs (TS: the inline options type).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RomFilesOptions {
    /// The client takes a PS3 game's PS3 HDD files ('PS3 HDD/...', sent with `?with=ps3-hdd` by PlayOut 0.1.109 and
    /// later); an older client is not sent them, as it would store them where its RPCS3 never looks.
    pub ps3_hdd: bool,
    /// The client takes a game's texture packs ('Texture Packs/...', `?with=textures`, PlayOut 0.1.134 and later); an
    /// older client would put them inside its ROM folder, so it is not sent them either.
    pub textures: bool,
    /// The client takes a Switch / Xbox 360 game's updates and DLC ('Updates and DLC/Switch/...',
    /// `?with=updates-dlc`, PlayOut 0.9.98 and later); an older client would put them inside its ROM folder too.
    pub updates_dlc: bool,
    /// The client lists the PS3 games installed in its PS3 HDD (`?with=ps3-installed`, PlayOut 0.9.141 and later): it can
    /// take a whole one. An older client would download it and never show it.
    pub ps3_installed: bool,
}

/// The answer of [`HostHandlers::review_scores`].
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ReviewScoresAnswer {
    pub taken: i64,
    pub now: i64,
}

/// The answer of [`HostHandlers::steam_achievements`].
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SteamAchievementsAnswer {
    pub reads: Vec<Value>,
    /// The stamp to ask after next time.
    pub up_to: i64,
    /// Sent as null when there is none.
    pub steam_id64: Option<String>,
    pub taken: i64,
    pub now: i64,
}

/// The answer of [`HostHandlers::library_tabs`].
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LibraryTabsAnswer {
    pub doc: Value,
    pub now: i64,
}

/// The answer of [`HostHandlers::favorites`].
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FavoritesAnswer {
    pub entries: Vec<Value>,
    pub now: i64,
}

/// The answer of [`HostHandlers::playtime`].
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PlaytimeAnswer {
    pub took: i64,
    pub sessions: Vec<Value>,
    pub next: Value,
    pub more: bool,
    pub now: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recent: Option<Vec<Value>>,
}

/// The answer of [`HostHandlers::moonlight_pair`].
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MoonlightPairAnswer {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// A piece of a file a client uploads (TS: the inline type of `HostHandlers.emulationUpload`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EmulationUpload {
    pub id: String,
    pub offset: u64,
    pub total: u64,
    pub data: Vec<u8>,
}

/// The handlers TS declared optional (`igdbLogin?`): a host without one answers its route 404, as a PlayOut from
/// before that route does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OptionalHandler {
    IgdbLogin,
    ReviewScores,
    SteamAchievements,
    LibraryTabs,
    Favorites,
    Playtime,
    Achievements,
}

fn not_offered() -> anyhow::Error {
    SyncRefused::new(404, "not-found", None).into()
}

/// What the host service asks of PlayOut. An error a handler returns is answered 500 `internal` and logged, except a
/// [`SyncRefused`], whose `status` and `code` are the answer.
#[async_trait]
pub trait HostHandlers: Send + Sync {
    /// Whether this host has an [`OptionalHandler`]; without it the route is a 404 and its request is not read. The
    /// default bodies of those handlers refuse the same way.
    fn has(&self, _handler: OptionalHandler) -> bool {
        true
    }

    fn info(&self) -> HostInfo;

    async fn pair(&self, request: PairRequest) -> anyhow::Result<PairResult>;

    /// The games this host offers (HostGame from remote_library.rs); passed through as JSON.
    async fn library(&self, ctx: &RequestContext) -> anyhow::Result<Vec<Value>>;

    /// Rescan this host's library for the caller (its Scan); answers at once, the scan runs on.
    async fn scan(&self, ctx: &RequestContext) -> anyhow::Result<()>;

    async fn scan_status(&self, ctx: &RequestContext) -> anyhow::Result<ScanStatus>;

    async fn media(
        &self,
        ctx: &RequestContext,
        game_id: &str,
        kind: MediaKindParam,
    ) -> anyhow::Result<Option<MediaResult>>;

    async fn rom_files(
        &self,
        ctx: &RequestContext,
        game_id: &str,
        options: RomFilesOptions,
    ) -> anyhow::Result<Option<RomFileList>>;

    /// Absolute path of one file of the game's ROM set, or None when `path` is not one of its files.
    async fn rom_file(
        &self,
        ctx: &RequestContext,
        game_id: &str,
        path: &str,
    ) -> anyhow::Result<Option<PathBuf>>;

    async fn prepare_stream(
        &self,
        ctx: &RequestContext,
        game_id: &str,
    ) -> anyhow::Result<PrepareResult>;

    async fn stop_stream(&self, ctx: &RequestContext) -> anyhow::Result<()>;

    /// The caller's recent launch failure, if any; reading it clears it.
    async fn stream_status(&self, ctx: &RequestContext) -> anyhow::Result<StreamStatus>;

    /// This PC's metadata and RetroAchievements logins for the paired caller (host_logins.rs); None while sharing them
    /// is off (Settings › Streaming) or for a PC that is this PC's own host.
    fn logins(&self, ctx: &RequestContext) -> anyhow::Result<Option<Value>>;

    /// The IGDB login sync (igdb_login_sync.rs): `body` is the caller's
    /// `{ clientId, clientSecret, changedAt, works, now }` (unchecked; always an object, as every `body` here); the
    /// answer is this PC's IGDB login after taking the caller's when it won, with this PC's clock. None while sharing
    /// logins is off here, or for a PC that is this PC's own host.
    async fn igdb_login(
        &self,
        _ctx: &RequestContext,
        _body: &Value,
    ) -> anyhow::Result<Option<Value>> {
        Err(not_offered())
    }

    /// The IGDB review scores sync (review_scores_sync.rs): `body` is the caller's `{ scores, now }` (unchecked: IGDB
    /// scores of games this PC offers, by their offered ids); this PC fills the games that have no score. The answer:
    /// how many were taken, and this PC's clock. None for a PC that is this PC's own host.
    fn review_scores(
        &self,
        _ctx: &RequestContext,
        _body: &Value,
    ) -> anyhow::Result<Option<ReviewScoresAnswer>> {
        Err(not_offered())
    }

    /// The Steam achievements scan's answers (steam_achievements_sync.rs): `body` is the caller's
    /// `{ reads, since, steamId64, now }` (unchecked); this PC takes the newer ones and answers with its own written
    /// after `since` (a stamp of its own, its last answer's `up_to`), the stamp to ask after next time, its SteamID64,
    /// how many it took and its clock. None for a PC that is this PC's own host.
    async fn steam_achievements(
        &self,
        _ctx: &RequestContext,
        _body: &Value,
    ) -> anyhow::Result<Option<SteamAchievementsAnswer>> {
        Err(not_offered())
    }

    /// The Library tabs sync (library_tabs_sync.rs): `body` is the caller's `{ doc, now }` (unchecked); the answer is
    /// this PC's copy after taking the caller's when newer, with this PC's clock. None while the sync is off here, or
    /// for a PC that is this PC's own host.
    fn library_tabs(
        &self,
        _ctx: &RequestContext,
        _body: &Value,
    ) -> anyhow::Result<Option<LibraryTabsAnswer>> {
        Err(not_offered())
    }

    /// The favourites sync (favorites_sync.rs): `body` is the caller's `{ entries, now }` (unchecked: its proposed
    /// favourites by this PC's offered ids); the answer is every favourite (or changed) game this PC offers after
    /// taking the caller's newer ones, with this PC's clock. None while the sync is off here, or for a PC that is this
    /// PC's own host.
    fn favorites(
        &self,
        _ctx: &RequestContext,
        _body: &Value,
    ) -> anyhow::Result<Option<FavoritesAnswer>> {
        Err(not_offered())
    }

    /// The play time sync (playtime_sync.rs): `body` is the caller's `{ sessions, games, after, recent, now }`
    /// (unchecked: its sessions of games this PC offers, and which of this PC's sessions it asks for). The answer: how
    /// many of the caller's sessions were new here, a page of this PC's sessions of those games after the cursor, the
    /// next cursor, whether more are left, and this PC's clock; to a caller that sent `recent` (recency_relay.rs), the
    /// other PCs' last played of the store games this PC does not offer that it names (`want`, and those in `recent`).
    /// None while the sync is off here, or for a PC that is this PC's own host.
    fn playtime(
        &self,
        _ctx: &RequestContext,
        _body: &Value,
    ) -> anyhow::Result<Option<PlaytimeAnswer>> {
        Err(not_offered())
    }

    /// A game's achievements list as this PC's achievements service has it (AchievementsInfo, host_achievements.rs),
    /// by its offered id: for a client showing the game as a host-only one. None when there is none (no such offered
    /// game, no account, no achievements) or for a PC that is this PC's own host.
    async fn achievements(
        &self,
        _ctx: &RequestContext,
        _game_id: &str,
    ) -> anyhow::Result<Option<Value>> {
        Err(not_offered())
    }

    /// Approve the caller's Moonlight pairing on Sunshine (may wait up to 90 s).
    async fn moonlight_pair(
        &self,
        ctx: &RequestContext,
        pin: Option<&str>,
    ) -> anyhow::Result<MoonlightPairAnswer>;

    async fn unpair(&self, ctx: &RequestContext) -> anyhow::Result<()>;

    /// The Emulation folder sync (emulation_sync/). Its handlers refuse with a [`SyncRefused`] (sync turned off, a
    /// game running, the file changed meanwhile).
    async fn emulation_manifest(&self, ctx: &RequestContext) -> anyhow::Result<EmulationManifest>;

    /// Absolute path of a file of the Emulation folder the caller may download, or None.
    async fn emulation_file(
        &self,
        ctx: &RequestContext,
        path: &str,
    ) -> anyhow::Result<Option<PathBuf>>;

    async fn emulation_upload(
        &self,
        ctx: &RequestContext,
        upload: EmulationUpload,
    ) -> anyhow::Result<()>;

    async fn emulation_commit(
        &self,
        ctx: &RequestContext,
        commit: EmulationCommit,
    ) -> anyhow::Result<()>;

    async fn emulation_delete(
        &self,
        ctx: &RequestContext,
        request: EmulationDelete,
    ) -> anyhow::Result<()>;
}

/// `'cover' | 'hero' | 'logo' | 'icon' | 'screenshot<number>'`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MediaKindParam {
    Cover,
    Hero,
    Logo,
    Icon,
    Screenshot(u32),
}

impl std::fmt::Display for MediaKindParam {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MediaKindParam::Cover => f.write_str("cover"),
            MediaKindParam::Hero => f.write_str("hero"),
            MediaKindParam::Logo => f.write_str("logo"),
            MediaKindParam::Icon => f.write_str("icon"),
            MediaKindParam::Screenshot(n) => write!(f, "screenshot{n}"),
        }
    }
}

impl FromStr for MediaKindParam {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text {
            "cover" => return Ok(MediaKindParam::Cover),
            "hero" => return Ok(MediaKindParam::Hero),
            "logo" => return Ok(MediaKindParam::Logo),
            "icon" => return Ok(MediaKindParam::Icon),
            _ => {}
        }
        text.strip_prefix("screenshot")
            .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|n| n.parse().ok())
            .map(MediaKindParam::Screenshot)
            .ok_or_else(|| anyhow::anyhow!("unknown media kind: {text}"))
    }
}

/// The certificate the service shows and its key, PEM (TS: the inline type of `HostServerDeps.tls`).
#[derive(Clone, Default, PartialEq, Eq)]
pub struct HostServerDepsTls {
    pub key: String,
    pub cert: String,
}

impl From<HostCertificate> for HostServerDepsTls {
    fn from(certificate: HostCertificate) -> Self {
        HostServerDepsTls {
            key: certificate.key,
            cert: certificate.cert,
        }
    }
}

impl From<&HostCertificate> for HostServerDepsTls {
    fn from(certificate: &HostCertificate) -> Self {
        HostServerDepsTls {
            key: certificate.key.clone(),
            cert: certificate.cert.clone(),
        }
    }
}

#[derive(Clone)]
pub struct HostServerDeps {
    pub tls: HostServerDepsTls,
    /// 0 picks a free port (tests); `port()` then reports the real one after listen().
    pub port: u16,
    /// Address to listen on (default all interfaces).
    pub host: Option<String>,
    pub log: Logger,
    /// The client a bearer token belongs to.
    pub auth: Arc<dyn Fn(&str) -> Option<ClientRecord> + Send + Sync>,
    pub handlers: Arc<dyn HostHandlers>,
    /// Clock (ms), for tests.
    pub now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
}

#[async_trait]
pub trait HostServer: Send + Sync {
    /// A port that cannot be taken is an error with the `std::io::Error` in its chain
    /// (`err.downcast_ref::<std::io::Error>()`, kind `AddrInUse`).
    async fn listen(&self) -> anyhow::Result<()>;

    async fn close(&self);

    fn port(&self) -> u16;

    /// Files a client is downloading (ROMs, Emulation folder files), as served: open now, or sent within
    /// RECENT_SEND_MS (a game's files come one request after another, and a download may pause between them).
    fn files_being_sent(&self) -> Vec<PathBuf> {
        Vec::new()
    }
}

pub const MAX_BODY_BYTES: usize = 64 * 1024;
/// A file sent this recently still counts as being sent (files_being_sent): the rest of its set may follow.
pub const RECENT_SEND_MS: i64 = 15 * 60_000;
/// POST /v1/library-tabs: a Library tabs copy (MAX_TABS_DOC_BYTES) and its envelope.
const MAX_TABS_BODY_BYTES: usize = MAX_TABS_DOC_BYTES + 4096;
pub const MAX_FILE_STREAMS_PER_CLIENT: usize = 4;
/// Files a client's game download fetches at once: one stream short of the limit, so Emulation sync (which shares it)
/// still gets a turn while a texture pack's small files come in.
pub const ROM_DOWNLOAD_STREAMS: usize = MAX_FILE_STREAMS_PER_CLIENT - 1;
/// Connection caps. With UPnP on, the port is open to the internet and every connection costs an RSA handshake and
/// memory before anyone has shown a token. A few paired clients with four downloads each plus JSON calls stay far below
/// these.
pub const MAX_CONNECTIONS: usize = 64;
pub const MAX_CONNECTIONS_PER_ADDRESS: usize = 16;
/// How much of a body over its cap is still read (and thrown away) before the refusal is sent. A 413 sent while the
/// caller is still writing its body closes the connection under it, and the caller then sees a broken connection
/// (ECONNRESET) instead of the refusal, depending on timing. Reading the rest first lets the 413 arrive. Bounded: a few
/// times the cap, never more than DISCARD_MAX_BYTES; a body longer than that is refused without being read to its end,
/// and the connection is closed with the answer (that caller may see the broken connection instead of the refusal).
pub const DISCARD_MAX_BYTES: usize = 8 * 1024 * 1024;

pub fn create_host_server(deps: HostServerDeps) -> Arc<dyn HostServer> {
    Arc::new(connection::HttpsHostServer::new(deps))
}
