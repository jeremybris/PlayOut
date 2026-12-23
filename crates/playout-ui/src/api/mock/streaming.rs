//! Streaming in the mock (docs/ARCHITECTURE.md §4.13): this PC as a host (Sunshine download, port forwarding, PIN,
//! one paired laptop) and as a client paired with "Living Room PC", whose games include a host-only Steam game, a
//! host-only SNES ROM and Hades (which this PC has too). Pairing accepts the PIN 1234; a stream walks through
//! preparing -> connecting -> streaming -> ended; a ROM download ticks to done and adds the game to the library.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::api::{ApiError, ApiResult};
use playout_shared::library_game::{game_details, into_library_game, screen_remote_library};
use playout_shared::metadata_edit::{
    effective_game, metadata_layers, with_metadata_edit, MetadataEdit, MetadataEditField,
    MetadataLayers, METADATA_EDIT_FIELDS,
};
use playout_shared::recomp_play::recomp_only_key;
use playout_shared::types::{
    DiscoveredHost, EmulationSyncStatus, EmulationSyncStatusLast, EmulationSyncStatusState, Game,
    GameDetails, GameMetadata, GameMetadataAchievements, GameMetadataStatus, GameRecompInfo,
    GameUserData, LaunchSpec, LibraryChangedReason, LibraryGame, PairedComputer, PairedHost,
    PlayOutEvent, PlayOutEventName, PlaySession, RemoteGameInfo, RemoteLibrary,
    RomDownloadProgress, RomDownloadProgressState, ScreenRemoteLibrary, Settings, SourceId,
    StreamSession, StreamSessionState, StreamingClientStatus, StreamingHostStatus,
    StreamingHostStatusPairing, StreamingHostStatusPortForwarding,
    StreamingHostStatusPortForwardingState, StreamingHostStatusState, StreamingStatus,
    StreamingToolStatus, StreamingToolStatusState, TrackingSpec,
};
use rand::Rng;

use super::art::steam_art;
use super::data::{days_ago, sort_title, strings, ROMS_ROOT};
use super::emitter::MockEmitter;
use super::metadata_cloud::{iso_now, iso_time};
use super::{js_round, locale_compare, MockGames};
use crate::rt;

/// A function of the deps that gets a game or host id.
type WithId = Arc<dyn Fn(&str) + Send + Sync>;

pub struct StreamingMockDeps {
    pub emitter: MockEmitter,
    /// ?firststart=1: first_start_hosts offers the network's hosts.
    pub first_start: Option<bool>,
    /// A host-only game's recompilations, matched with this PC's catalog (mock recomp); None = none.
    pub recomp_for: Option<Arc<dyn Fn(&Game) -> Option<GameRecompInfo> + Send + Sync>>,
    pub settings: Arc<dyn Fn() -> Settings + Send + Sync>,
    /// This PC's games (the ROM download adds to it; Hades decides the "on both PCs" example).
    pub games: MockGames,
    /// Put a downloaded ROM game into the library (registers its platform, emits library:changed).
    pub add_game: Arc<dyn Fn(Game) + Send + Sync>,
    /// A ROM download stopped (done, failed or cancelled): the install queue starts the next game.
    pub download_ended: Option<WithId>,
    /// A host was unpaired: its ROM downloads waiting in the install queue leave it (as the core drops them).
    pub host_removed: Option<WithId>,
    /// The play time sync (the core's streaming playtime_sync): a host's play sessions of games both PCs have, for
    /// this PC to keep and count (each once, by id).
    pub take_sessions: Option<Arc<dyn Fn(&str, Vec<PlaySession>) + Send + Sync>>,
    /// `screen=empty`: nothing paired.
    pub empty: bool,
    /// `screen=settings-streaming`: the host is on and shows a PIN, so the capture has every part of the tab.
    pub showcase: bool,
}

/// The PIN the mock's hosts accept.
pub const MOCK_STREAMING_PIN: &str = "1234";
pub const MOCK_HOST_ID: &str = "host-living-room";
/// A ROM download takes this long in the mock.
pub const ROM_DOWNLOAD_MS: u64 = 4_000;
const TICK_MS: u64 = 250;
const PIN_TTL_MS: u64 = 5 * 60_000;
/// A mock stream ends by itself after this long (the "game" was closed on the host).
pub const STREAM_MS: u64 = 20_000;
const SUNSHINE_VERSION: &str = "v2026.914.233613";
const MOONLIGHT_VERSION: &str = "v6.2.0";
const EXTERNAL_IP: &str = "203.0.113.42";

struct MockHost {
    host: PairedHost,
    games: Vec<Game>,
}

/// A game a host offers, with the size of its ROM.
struct Offered {
    game: Game,
    size_bytes: Option<i64>,
}

/// A game of a host's own library: installed there, never played.
#[allow(clippy::too_many_arguments)]
fn host_game(
    id: &str,
    source: SourceId,
    external_id: &str,
    platform_id: &str,
    title: &str,
    added_days_ago: f64,
    metadata: GameMetadata,
    art: i64,
) -> Offered {
    Offered {
        game: Game {
            id: id.to_string(),
            source,
            external_id: external_id.to_string(),
            platform_id: platform_id.to_string(),
            title: title.to_string(),
            sort_title: sort_title(title),
            installed: true,
            owned: None,
            install_dir: None,
            exe_path: None,
            rom_path: None,
            rom_removed: None,
            launch: LaunchSpec::Uri { uri: String::new() },
            tracking: TrackingSpec::None,
            launch_options: None,
            launch_name: None,
            hidden: false,
            hidden_by_store: None,
            favorite: false,
            favorite_at: None,
            completed: None,
            playtime_minutes: 0,
            store_playtime_minutes: None,
            last_played: None,
            play_count: 0,
            added_at: days_ago(added_days_ago),
            metadata: GameMetadata {
                updated_at: Some(days_ago(3.0)),
                ..metadata
            },
            media: steam_art(art, None),
            metadata_status: GameMetadataStatus::Done,
            user: GameUserData::default(),
            extra: None,
            remote: None,
            install_size: None,
            unknown: Default::default(),
        },
        size_bytes: None,
    }
}

const MEGA_MAN_X_PATH: &str = "snes/Mega Man X (USA).sfc";
const MEGA_MAN_X_ID: &str = "rom:snes:TuI_4tTC6WjTPMtp";
/// The host-only Mega Man X as this PC lists it (`remote:<MOCK_HOST_ID>:<its id on the host>`): `?rom=1` downloads it.
pub const MOCK_HOST_ROM_ID: &str = "remote:host-living-room:rom:snes:TuI_4tTC6WjTPMtp";
const MEGA_MAN_X_BYTES: i64 = 1_572_864;

fn achievements(unlocked: i64, total: i64, updated_days_ago: f64) -> GameMetadataAchievements {
    GameMetadataAchievements {
        unlocked,
        total,
        updated_at: days_ago(updated_days_ago),
    }
}

/// What Living Room PC offers (as its own games; the client side turns them into `remote:` games).
fn living_room_games() -> Vec<Offered> {
    vec![
        host_game(
            "steam:1145350",
            SourceId::Steam,
            "1145350",
            "steam",
            "Hades II",
            20.0,
            GameMetadata {
                description: Some("Battle beyond the Underworld as Melinoë, the immortal Princess of the Underworld, using dark sorcery to take on the Titan of Time.".into()),
                short_description: Some(
                    "The sequel to the god-like rogue-like dungeon crawler.".into(),
                ),
                release_date: Some("2025-09-25".into()),
                developers: Some(strings(&["Supergiant Games"])),
                publishers: Some(strings(&["Supergiant Games"])),
                genres: Some(strings(&["Action", "Roguelike", "RPG"])),
                rating: Some(95.0),
                players: Some("1".into()),
                // The host's own counts (its Steam account): the client shows them and asks the host for the list.
                achievements: Some(achievements(23, 49, 1.0)),
                ..Default::default()
            },
            1145350,
        ),
        host_game(
            "steam:1145360",
            SourceId::Steam,
            "1145360",
            "steam",
            "Hades",
            200.0,
            GameMetadata {
                release_date: Some("2020-09-17".into()),
                genres: Some(strings(&["Action", "Roguelike", "RPG"])),
                ..Default::default()
            },
            1145360,
        ),
        Offered {
            size_bytes: Some(MEGA_MAN_X_BYTES),
            ..host_game(
                MEGA_MAN_X_ID,
                SourceId::Rom,
                MEGA_MAN_X_PATH,
                "snes",
                "Mega Man X",
                60.0,
                GameMetadata {
                    description: Some("X, a new kind of robot built by Dr. Light, takes on Sigma and his Mavericks in 2114. Wall-jumps, dashes and armour upgrades hidden across eight stages.".into()),
                    short_description: Some(
                        "Capcom's 16-bit reinvention of Mega Man.".into(),
                    ),
                    release_date: Some("1993-12-17".into()),
                    developers: Some(strings(&["Capcom"])),
                    publishers: Some(strings(&["Capcom"])),
                    genres: Some(strings(&["Action", "Platformer"])),
                    rating: Some(90.0),
                    players: Some("1".into()),
                    achievements: Some(achievements(12, 40, 2.0)),
                    ..Default::default()
                },
                // Art of the Steam collection that contains it: the mock has no ScreenScraper media.
                743890,
            )
        },
        // A host-only ROM with recompilations (Filters > Recompilations lists it, ready to download).
        Offered {
            size_bytes: Some(524_288),
            ..host_game(
                "rom:genesis:Sn1cH0stOnly00001",
                SourceId::Rom,
                "genesis/Sonic the Hedgehog (USA, Europe).md",
                "genesis",
                "Sonic the Hedgehog",
                90.0,
                GameMetadata {
                    release_date: Some("1991-06-23".into()),
                    genres: Some(strings(&["Platformer"])),
                    players: Some("1".into()),
                    ..Default::default()
                },
                71113,
            )
        },
    ]
}

fn office_games() -> Vec<Offered> {
    vec![host_game(
        "steam:1794680",
        SourceId::Steam,
        "1794680",
        "steam",
        "Vampire Survivors",
        10.0,
        GameMetadata {
            release_date: Some("2022-10-20".into()),
            genres: Some(strings(&["Action", "Roguelike"])),
            players: Some("1-4".into()),
            ..Default::default()
        },
        1794680,
    )]
}

struct NetworkHost {
    id: &'static str,
    name: &'static str,
    address: &'static str,
    games: fn() -> Vec<Offered>,
}

const LIVING_ROOM: NetworkHost = NetworkHost {
    id: MOCK_HOST_ID,
    name: "Living Room PC",
    address: "192.168.1.20",
    games: living_room_games,
};

/// Hosts "Find computers on this network" finds.
const NETWORK: &[NetworkHost] = &[
    LIVING_ROOM,
    NetworkHost {
        id: "host-office",
        name: "Office PC",
        address: "192.168.1.40",
        games: office_games,
    },
];

fn sunshine_running() -> StreamingToolStatus {
    StreamingToolStatus {
        version: Some(SUNSHINE_VERSION.to_string()),
        ..tool(StreamingToolStatusState::Running)
    }
}

fn tool(state: StreamingToolStatusState) -> StreamingToolStatus {
    StreamingToolStatus {
        state,
        version: None,
        percent: None,
        error: None,
    }
}

fn forwarding(
    state: StreamingHostStatusPortForwardingState,
    external_ip: Option<&str>,
) -> StreamingHostStatusPortForwarding {
    StreamingHostStatusPortForwarding {
        state,
        external_ip: external_ip.map(str::to_string),
        error: None,
    }
}

struct TrackedDownload {
    progress: RomDownloadProgress,
    timer: Option<rt::Timer>,
}

struct State {
    // --- this PC as host ---
    sunshine: StreamingToolStatus,
    host_state: StreamingHostStatusState,
    port_forwarding: StreamingHostStatusPortForwarding,
    pairing: Option<StreamingHostStatusPairing>,
    pairing_timer: Option<rt::Timer>,
    clients: Vec<PairedComputer>,
    host_run: u64,
    last_host_enabled: bool,
    // --- this PC as client ---
    hosts: IndexMap<String, MockHost>,
    /// ROM sizes, by host id and the host's game id.
    sizes: HashMap<(String, String), i64>,
    remote_updated_at: String,
    session: Option<StreamSession>,
    session_timer: Option<rt::Timer>,
    /// Bumped by every start and stop: a stream_game still waiting on a sleep sees it changed and goes no further, so
    /// a stream stopped while preparing or connecting stays stopped.
    stream_run: u64,
    downloads: IndexMap<String, TrackedDownload>,
    /// Paused ROM downloads (what they reached, like the core's .part files), by game id.
    paused_downloads: IndexMap<String, RomDownloadProgress>,
    /// The user's edits of host-only games, by the host's game id (the core keys them by the cloud key).
    remote_edits: HashMap<String, MetadataEdit>,
}

/// A host's game as `find_remote` found it.
struct FoundRemote {
    host: PairedHost,
    game: Game,
}

// The state's lock is, like the games', never held across an `.await`, an `emit` or a call of a `deps` closure.
struct Inner {
    deps: StreamingMockDeps,
    state: Mutex<State>,
}

/// Streaming's part of the API: the mock API's methods of the same names pass on to these.
#[derive(Clone)]
pub struct StreamingApi {
    inner: Arc<Inner>,
}

/// The Edit sheet for host-only games (`remote:` ids), as the core's remote edits (metadata_edits remote_edits): the
/// host's metadata is the scraped layer, the user's edit is kept here by the host's game id and goes with a downloaded
/// ROM. Each returns None for an id that is not a host-only game.
#[derive(Clone)]
pub struct StreamingMetadata {
    inner: Arc<Inner>,
}

/// ROM downloads for the mock's install queue (mod.rs), as the core's queue drives the streaming service: `check`
/// refuses with what download_remote_rom refuses with and names the game and its host; `start` begins one (false when
/// its host is gone; one paused earlier continues where it stopped); `cancel` stops one. Every end (done, failed,
/// cancelled) calls deps.download_ended. `pause` stops one keeping what it has (a 'paused' event, no download_ended:
/// the queue holds it); `discard` drops what a paused one kept (a 'cancelled' event), as the core deletes its .part
/// files when the game leaves the queue.
#[derive(Clone)]
pub struct StreamingRom {
    inner: Arc<Inner>,
}

/// What [`StreamingRom::check`] answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RomDownloadCheck {
    pub title: String,
    pub host_name: String,
}

/// What [`create_streaming_mock`] returns.
#[derive(Clone)]
pub struct StreamingMock {
    pub api: StreamingApi,
    pub metadata: StreamingMetadata,
    pub rom: StreamingRom,
}

pub fn create_streaming_mock(deps: StreamingMockDeps) -> StreamingMock {
    let enabled = (deps.settings)().streaming.host_enabled;
    let state = State {
        sunshine: if enabled {
            sunshine_running()
        } else {
            tool(StreamingToolStatusState::Missing)
        },
        host_state: if enabled {
            StreamingHostStatusState::Ready
        } else {
            StreamingHostStatusState::Off
        },
        port_forwarding: if enabled {
            forwarding(
                StreamingHostStatusPortForwardingState::Mapped,
                Some(EXTERNAL_IP),
            )
        } else {
            forwarding(StreamingHostStatusPortForwardingState::Off, None)
        },
        pairing: None,
        pairing_timer: None,
        clients: if deps.empty {
            Vec::new()
        } else {
            vec![PairedComputer {
                id: "client-laptop".to_string(),
                name: "Bedroom Laptop".to_string(),
                paired_at: days_ago(12.0),
                last_seen: Some(days_ago(1.0)),
                address: Some("192.168.1.31".to_string()),
            }]
        },
        host_run: 0,
        last_host_enabled: enabled,
        hosts: IndexMap::new(),
        sizes: HashMap::new(),
        remote_updated_at: iso_now(),
        session: None,
        session_timer: None,
        stream_run: 0,
        downloads: IndexMap::new(),
        paused_downloads: IndexMap::new(),
        remote_edits: HashMap::new(),
    };
    let inner = Arc::new(Inner {
        deps,
        state: Mutex::new(state),
    });
    if !inner.deps.empty {
        inner.add_host(&LIVING_ROOM, days_ago(30.0));
    }
    // A recompilation-only card made or merged: its original on the hosts is matched again (the core rebuilds on
    // every library change).
    let weak = Arc::downgrade(&inner);
    let _as_long_as_the_emitter =
        inner
            .deps
            .emitter
            .on(PlayOutEventName::LibraryChanged, move |event| {
                let PlayOutEvent::LibraryChanged(change) = event else {
                    return;
                };
                if matches!(
                    change.reason,
                    LibraryChangedReason::Scan | LibraryChangedReason::Remove
                ) {
                    if let Some(inner) = weak.upgrade() {
                        inner.emit_library();
                    }
                }
            });
    if inner.deps.showcase && enabled {
        inner.open_pairing();
    }
    StreamingMock {
        api: StreamingApi {
            inner: Arc::clone(&inner),
        },
        metadata: StreamingMetadata {
            inner: Arc::clone(&inner),
        },
        rom: StreamingRom { inner },
    }
}

/// A host game with the user's edit as its user data (the host's title override is its title here).
fn with_remote_edit(mut game: Game, edit: Option<&MetadataEdit>) -> Game {
    let user = std::mem::take(&mut game.user);
    if let Some(title) = user
        .title_override
        .as_deref()
        .map(str::trim)
        .filter(|title| !title.is_empty())
    {
        game.title = title.to_string();
    }
    if let Some(edit) = edit {
        game.user = with_metadata_edit(&GameUserData::default(), edit);
    }
    game
}

/// The host id and the host's game id of a `remote:<hostId>:<hostGameId>` id.
fn parse_remote_id(game_id: &str) -> Option<(&str, &str)> {
    game_id
        .strip_prefix("remote:")?
        .split_once(':')
        .filter(|(host_id, host_game_id)| !host_id.is_empty() && !host_game_id.is_empty())
}

/// `address` without a port at its end.
fn without_port(address: &str) -> &str {
    match address.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => host,
        _ => address,
    }
}

impl Inner {
    fn settings(&self) -> Settings {
        (self.deps.settings)()
    }

    fn add_host(&self, entry: &NetworkHost, paired_at: String) -> PairedHost {
        let port = self.settings().streaming.host_port;
        let offered = (entry.games)();
        let host = PairedHost {
            id: entry.id.to_string(),
            name: entry.name.to_string(),
            paired_at,
            last_seen: Some(iso_now()),
            address: Some(entry.address.to_string()),
            online: true,
            lan_address: Some(entry.address.to_string()),
            wan_address: (entry.id == MOCK_HOST_ID).then(|| "198.51.100.7".to_string()),
            port,
            games: Some(offered.len() as i64),
            error: None,
            emulation_sync: Some(EmulationSyncStatus {
                state: EmulationSyncStatusState::Synced,
                last_sync: Some(iso_time(rt::date_now() - 4 * 60_000)),
                done: None,
                total: None,
                message: None,
                last: Some(EmulationSyncStatusLast {
                    downloaded: 3,
                    uploaded: 1,
                    deleted: 0,
                    conflicts: 1,
                    failed: 0,
                }),
            }),
        };
        let mut state = self.state.lock();
        for o in &offered {
            if let Some(size) = o.size_bytes {
                state
                    .sizes
                    .insert((entry.id.to_string(), o.game.id.clone()), size);
            }
        }
        state.hosts.insert(
            entry.id.to_string(),
            MockHost {
                host: host.clone(),
                games: offered.into_iter().map(|o| o.game).collect(),
            },
        );
        host
    }

    fn status(&self) -> StreamingStatus {
        let settings = self.settings();
        let state = self.state.lock();
        StreamingStatus {
            host: StreamingHostStatus {
                enabled: settings.streaming.host_enabled,
                state: state.host_state,
                listening: state.host_state != StreamingHostStatusState::Off,
                error: None,
                sunshine: state.sunshine.clone(),
                port_forwarding: state.port_forwarding.clone(),
                lan_addresses: strings(&["192.168.1.24"]),
                port: settings.streaming.host_port,
                pairing: state.pairing.clone(),
                locked_until: None,
                clients: state.clients.clone(),
                controller_driver: false,
                streaming: None,
            },
            client: StreamingClientStatus {
                moonlight: StreamingToolStatus {
                    version: Some(MOONLIGHT_VERSION.to_string()),
                    ..tool(StreamingToolStatusState::Installed)
                },
                hosts: state.hosts.values().map(|h| h.host.clone()).collect(),
            },
        }
    }

    fn emit_status(&self) {
        self.deps
            .emitter
            .emit(PlayOutEvent::StreamingStatus(self.status()));
    }

    /// Same shape the core's build_remote_library returns; matching is by id only here (the real one also matches
    /// titles).
    fn remote_library(&self) -> RemoteLibrary {
        let settings = self.settings();
        let (mut hosts, sizes, remote_edits, updated_at) = {
            let state = self.state.lock();
            let hosts: Vec<(PairedHost, Vec<Game>)> = state
                .hosts
                .values()
                .filter(|h| h.host.online)
                .map(|h| (h.host.clone(), h.games.clone()))
                .collect();
            (
                hosts,
                state.sizes.clone(),
                state.remote_edits.clone(),
                state.remote_updated_at.clone(),
            )
        };
        hosts.sort_by(|(a, _), (b, _)| locale_compare(&a.name, &b.name));
        // This PC's games by id, and its recompilation-only cards (id, recompilation title key).
        let (own, cards): (HashSet<String>, Vec<(String, String)>) = {
            let games = self.deps.games.lock();
            (
                games.keys().cloned().collect(),
                games
                    .values()
                    .filter_map(|g| Some((g.id.clone(), recomp_only_key(g)?)))
                    .collect(),
            )
        };
        let info = |host: &PairedHost, game: &Game| RemoteGameInfo {
            host_id: host.id.clone(),
            host_name: host.name.clone(),
            host_game_id: game.id.clone(),
            streamable: true,
            downloadable: game.source == SourceId::Rom,
            size_bytes: sizes.get(&(host.id.clone(), game.id.clone())).copied(),
            offline: None,
            ra_hash: None,
        };
        let recomp_for = |game: &Game| self.deps.recomp_for.as_ref().and_then(|f| f(game));

        let mut games: Vec<Game> = Vec::new();
        let mut also_on_host: IndexMap<String, Vec<RemoteGameInfo>> = IndexMap::new();
        let mut listed: HashSet<&str> = HashSet::new();
        for (host, host_games) in &hosts {
            for game in host_games {
                let remote = info(host, game);
                if own.contains(&game.id) {
                    also_on_host
                        .entry(game.id.clone())
                        .or_default()
                        .push(remote);
                    continue;
                }
                if !listed.insert(&game.id) {
                    continue;
                }
                let mut copy = game.clone();
                // This PC's match, like the real app (the core's streaming rebuild()).
                if let Some(recomp) = recomp_for(game) {
                    copy.metadata.recomp = Some(recomp);
                }
                copy.id = format!("remote:{}:{}", host.id, game.id);
                // The host's favourite, shown while the favourites sync is on.
                copy.favorite = settings.streaming.sync_favorites && game.favorite;
                // When the host last played it, shown while the play time sync is on.
                if !settings.streaming.sync_playtime {
                    copy.last_played = None;
                }
                copy.installed = false;
                copy.owned = Some(false);
                copy.remote = Some(remote);
                // The real ids point at media://remote/...; the mock keeps the CDN art so cards have pictures. The
                // user's own edit lies over the host's metadata, as the core's library service shows it.
                let edited = with_remote_edit(copy, remote_edits.get(&game.id));
                games.push(effective_game(&edited, None).into_owned());
            }
        }
        // A recompilation-only card's original on a host, matched by recompilation title (the core's rebuild()).
        let mut recomp_sources: IndexMap<String, Vec<RemoteGameInfo>> = IndexMap::new();
        if !cards.is_empty() {
            for (host, host_games) in &hosts {
                for game in host_games.iter().filter(|g| g.source == SourceId::Rom) {
                    let Some(recomp) = recomp_for(game) else {
                        continue;
                    };
                    if let Some((card, _)) = cards.iter().find(|(_, key)| *key == recomp.title_key)
                    {
                        recomp_sources
                            .entry(card.clone())
                            .or_default()
                            .push(info(host, game));
                    }
                }
            }
        }
        RemoteLibrary {
            games,
            also_on_host,
            recomp_sources: (!recomp_sources.is_empty()).then_some(recomp_sources),
            updated_at,
        }
    }

    /// The remote library as the screens get it: without the game page's long fields, as the core sends it
    /// (playout_shared::library_game).
    fn screen_library(&self) -> ScreenRemoteLibrary {
        screen_remote_library(&self.remote_library())
    }

    fn emit_library(&self) {
        self.deps
            .emitter
            .emit(PlayOutEvent::StreamingLibrary(self.screen_library()));
    }

    fn find_remote(&self, game_id: &str, host_id: Option<&str>) -> Option<FoundRemote> {
        let (wanted_host, host_game_id) = match parse_remote_id(game_id) {
            Some((host_id, host_game_id)) => (Some(host_id), host_game_id),
            None => (host_id.filter(|id| !id.is_empty()), game_id),
        };
        let state = self.state.lock();
        state
            .hosts
            .values()
            .filter(|h| wanted_host.is_none_or(|wanted| h.host.id == wanted))
            .find_map(|h| {
                let game = h.games.iter().find(|g| g.id == host_game_id)?;
                Some(FoundRemote {
                    host: h.host.clone(),
                    game: game.clone(),
                })
            })
    }

    // --- host on/off ---------------------------------------------------------------

    fn show_sunshine_download(&self, percent: u32) {
        self.state.lock().sunshine = StreamingToolStatus {
            percent: Some(f64::from(percent)),
            ..tool(StreamingToolStatusState::Downloading)
        };
        self.emit_status();
    }

    fn show_host_ready(&self) {
        {
            let mut state = self.state.lock();
            state.sunshine = sunshine_running();
            state.host_state = StreamingHostStatusState::Ready;
            state.port_forwarding =
                forwarding(StreamingHostStatusPortForwardingState::Checking, None);
        }
        self.emit_status();
    }

    // PORT-NOTE: an async function in TS, which runs up to its first `await` at once. A task does not start before
    // the caller yields, so that first step (the state change and its event) is done here, before the task.
    fn start_host(self: &Arc<Self>) {
        let (run, download) = {
            let mut state = self.state.lock();
            state.host_run += 1;
            state.host_state = StreamingHostStatusState::Starting;
            (
                state.host_run,
                matches!(
                    state.sunshine.state,
                    StreamingToolStatusState::Missing | StreamingToolStatusState::Error
                ),
            )
        };
        if download {
            self.show_sunshine_download(0);
        } else {
            self.show_host_ready();
        }
        let inner = Arc::clone(self);
        rt::spawn_detached(async move {
            let stopped = || inner.state.lock().host_run != run;
            if download {
                for percent in [20, 40, 60, 80, 100] {
                    rt::sleep_ms(300).await;
                    if stopped() {
                        return;
                    }
                    if percent < 100 {
                        inner.show_sunshine_download(percent);
                    }
                }
                inner.show_host_ready();
            }
            rt::sleep_ms(900).await;
            if stopped() {
                return;
            }
            inner.state.lock().port_forwarding = forwarding(
                StreamingHostStatusPortForwardingState::Mapped,
                Some(EXTERNAL_IP),
            );
            inner.emit_status();
        });
    }

    fn stop_host(&self) {
        {
            let mut state = self.state.lock();
            state.host_run += 1;
            state.host_state = StreamingHostStatusState::Off;
            match state.sunshine.state {
                StreamingToolStatusState::Running => {
                    state.sunshine = StreamingToolStatus {
                        version: Some(SUNSHINE_VERSION.to_string()),
                        ..tool(StreamingToolStatusState::Installed)
                    }
                }
                StreamingToolStatusState::Downloading => {
                    state.sunshine = tool(StreamingToolStatusState::Missing)
                }
                _ => {}
            }
            state.port_forwarding = forwarding(StreamingHostStatusPortForwardingState::Off, None);
        }
        self.clear_pairing();
        self.emit_status();
    }

    fn clear_pairing(&self) {
        let timer = {
            let mut state = self.state.lock();
            state.pairing = None;
            state.pairing_timer.take()
        };
        rt::clear_timeout(timer);
    }

    fn open_pairing(self: &Arc<Self>) {
        self.clear_pairing();
        let pin = format!("{:04}", rand::thread_rng().gen_range(0..10_000));
        let timer = rt::set_timeout(PIN_TTL_MS, {
            let inner = Arc::clone(self);
            move || {
                {
                    let mut state = inner.state.lock();
                    state.pairing_timer = None;
                    state.pairing = None;
                }
                inner.emit_status();
            }
        });
        let mut state = self.state.lock();
        state.pairing = Some(StreamingHostStatusPairing {
            pin,
            expires_at: iso_time(rt::date_now() + PIN_TTL_MS as i64),
        });
        state.pairing_timer = Some(timer);
    }

    // --- streams and downloads ----------------------------------------------------------

    fn emit_session(&self, next: StreamSession) {
        self.state.lock().session = Some(next.clone());
        self.deps.emitter.emit(PlayOutEvent::StreamingSession(next));
    }

    /// The stream running, if any (ended and failed ones are over).
    fn live_session(&self) -> Option<StreamSession> {
        self.state.lock().session.clone().filter(|s| {
            !matches!(
                s.state,
                StreamSessionState::Ended | StreamSessionState::Error
            )
        })
    }

    fn end_stream(&self, message: Option<&str>) {
        let timer = {
            let mut state = self.state.lock();
            state.stream_run += 1;
            state.session_timer.take()
        };
        rt::clear_timeout(timer);
        if let Some(session) = self.live_session() {
            self.emit_session(StreamSession {
                state: StreamSessionState::Ended,
                message: message.map(str::to_string),
                ..session
            });
        }
    }

    fn emit_download(&self, progress: RomDownloadProgress) {
        self.deps
            .emitter
            .emit(PlayOutEvent::StreamingDownload(progress));
    }

    fn download_ended(&self, game_id: &str) {
        if let Some(ended) = &self.deps.download_ended {
            ended(game_id);
        }
    }

    fn next_tick(self: &Arc<Self>, game_id: &str) -> rt::Timer {
        let inner = Arc::clone(self);
        let game_id = game_id.to_string();
        rt::set_timeout(TICK_MS, move || inner.tick_download(&game_id))
    }

    fn tick_download(self: &Arc<Self>, game_id: &str) {
        let next = {
            let mut state = self.state.lock();
            let Some(tracked) = state.downloads.get_mut(game_id) else {
                return;
            };
            tracked.timer = None;
            let progress = &mut tracked.progress;
            let total = progress.bytes_total as f64;
            let step = total * TICK_MS as f64 / ROM_DOWNLOAD_MS as f64;
            let done = total.min(progress.bytes_done as f64 + step);
            (done < total).then(|| {
                progress.bytes_done = js_round(done) as i64;
                progress.percent = (done / total * 100.0).floor();
                progress.clone()
            })
        };
        let Some(progress) = next else {
            self.finish_download(game_id);
            return;
        };
        self.emit_download(progress);
        let timer = self.next_tick(game_id);
        let tracked = {
            let mut state = self.state.lock();
            match state.downloads.get_mut(game_id) {
                Some(tracked) => {
                    tracked.timer = Some(timer);
                    true
                }
                None => false,
            }
        };
        // A listener of the event above stopped the download: no more ticks.
        if !tracked {
            rt::clear_timeout(timer);
        }
    }

    fn finish_download(&self, game_id: &str) {
        let found = self.find_remote(game_id, None);
        let Some(tracked) = self.state.lock().downloads.shift_remove(game_id) else {
            return;
        };
        let Some(FoundRemote { game, .. }) = found else {
            self.emit_download(RomDownloadProgress {
                state: RomDownloadProgressState::Failed,
                message: Some("The host is no longer paired".to_string()),
                ..tracked.progress
            });
            self.download_ended(game_id);
            return;
        };
        let rom_path = format!("{ROMS_ROOT}\\{}", game.external_id.replace('/', "\\"));
        let carried = self.state.lock().remote_edits.get(&game.id).cloned();
        let mut local = game;
        // The host's achievement counts are its account's: this PC reads its own (the core never copies them).
        local.metadata.achievements = None;
        // The user's edit of the host's copy goes with it, as the core's adopt_remote_metadata_edit.
        if let Some(carried) = carried {
            local.user = with_metadata_edit(&local.user, &carried);
        }
        local.installed = true;
        local.launch = LaunchSpec::Emulator {
            system_id: local.platform_id.clone(),
            rom_path: rom_path.clone(),
            emulator_id: None,
        };
        local.rom_path = Some(rom_path);
        local.tracking = TrackingSpec::Spawned;
        local.added_at = iso_now();
        let (id, title) = (local.id.clone(), local.title.clone());
        // The real client rescans the ROM folder, which finds the game under the same id the host gave it.
        (self.deps.add_game)(local);
        self.emit_download(RomDownloadProgress {
            state: RomDownloadProgressState::Done,
            bytes_done: tracked.progress.bytes_total,
            percent: 100.0,
            message: Some(format!("{title} is in your library")),
            installed_game_id: Some(id),
            ..tracked.progress
        });
        self.emit_library();
        self.download_ended(game_id);
    }

    /// As the core checks a ROM download before queueing it: a ROM game of a paired host, with a ROM folder set.
    fn check_download(&self, game_id: &str) -> ApiResult<RomDownloadCheck> {
        let found = self
            .find_remote(game_id, None)
            .filter(|found| found.game.source == SourceId::Rom)
            .ok_or_else(|| ApiError::new("Only ROM games can be downloaded."))?;
        // As the core: a ROM download needs the ROM folder (the UI opens Settings > Library before asking).
        if self
            .settings()
            .library
            .roms_root
            .is_none_or(|root| root.is_empty())
        {
            return Err(ApiError::new(
                "Choose your Emulation folder in Settings > Library first",
            ));
        }
        let FoundRemote { host, game } = found;
        Ok(RomDownloadCheck {
            title: game
                .user
                .title_override
                .filter(|title| !title.is_empty())
                .unwrap_or(game.title),
            host_name: host.name,
        })
    }

    /// Start a checked ROM download now; false when it cannot (its host went away meanwhile).
    fn start_download(self: &Arc<Self>, game_id: &str, start_percent: f64) -> bool {
        let Some(found) = self
            .find_remote(game_id, None)
            .filter(|found| found.game.source == SourceId::Rom)
        else {
            return false;
        };
        if self.state.lock().downloads.contains_key(game_id) {
            return true;
        }
        let timer = self.next_tick(game_id);
        let progress = {
            let mut state = self.state.lock();
            let bytes_total = state
                .sizes
                .get(&(found.host.id.clone(), found.game.id.clone()))
                .copied()
                .unwrap_or(4 * 1024 * 1024);
            // A paused download continues from what it had (the core resumes from the .part with a Range request).
            let kept = state.paused_downloads.shift_remove(game_id);
            let total = bytes_total as f64;
            let bytes_done = match kept {
                Some(kept) if kept.bytes_total == bytes_total => kept.bytes_done,
                _ => (total * start_percent.clamp(0.0, 99.0) / 100.0).ceil() as i64,
            };
            let progress = RomDownloadProgress {
                game_id: game_id.to_string(),
                host_id: found.host.id,
                state: RomDownloadProgressState::Downloading,
                bytes_done,
                bytes_total,
                percent: (bytes_done as f64 / total * 100.0).floor(),
                message: None,
                host_offline: None,
                installed_game_id: None,
            };
            state.downloads.insert(
                game_id.to_string(),
                TrackedDownload {
                    progress: progress.clone(),
                    timer: Some(timer),
                },
            );
            progress
        };
        self.emit_download(progress);
        true
    }

    /// Take a running download out of the list: what it reached. Its next tick is called off.
    fn stop_download(&self, game_id: &str) -> Option<RomDownloadProgress> {
        let tracked = self.state.lock().downloads.shift_remove(game_id)?;
        rt::clear_timeout(tracked.timer);
        Some(tracked.progress)
    }

    fn cancel_download(&self, game_id: &str) {
        let Some(progress) = self.stop_download(game_id) else {
            return;
        };
        self.emit_download(RomDownloadProgress {
            state: RomDownloadProgressState::Cancelled,
            ..progress
        });
        self.download_ended(game_id);
    }

    fn pause_download(&self, game_id: &str) {
        let Some(progress) = self.stop_download(game_id) else {
            return;
        };
        let paused = RomDownloadProgress {
            state: RomDownloadProgressState::Paused,
            ..progress
        };
        self.state
            .lock()
            .paused_downloads
            .insert(game_id.to_string(), paused.clone());
        self.emit_download(paused);
    }

    fn discard_download(&self, game_id: &str) {
        let Some(kept) = self.state.lock().paused_downloads.shift_remove(game_id) else {
            return;
        };
        self.emit_download(RomDownloadProgress {
            state: RomDownloadProgressState::Cancelled,
            ..kept
        });
    }

    // --- metadata edits of host-only games -----------------------------------------------

    fn find_host_only(&self, game_id: &str) -> Option<FoundRemote> {
        if !game_id.starts_with("remote:") {
            return None;
        }
        self.find_remote(game_id, None)
    }

    fn remote_shown(&self, game_id: &str) -> Option<Game> {
        self.remote_library()
            .games
            .into_iter()
            .find(|g| g.id == game_id)
    }

    /// Change the user's edit of a host-only game with `change` (an edit left empty is dropped); the game as shown.
    fn change_edit(
        &self,
        game_id: &str,
        change: impl FnOnce(&mut MetadataEdit),
    ) -> Option<LibraryGame> {
        let id = self.find_host_only(game_id)?.game.id;
        {
            let mut state = self.state.lock();
            let mut next = state.remote_edits.remove(&id).unwrap_or_default();
            change(&mut next);
            if !next.is_empty() {
                state.remote_edits.insert(id, next);
            }
        }
        self.emit_library();
        self.remote_shown(game_id).map(into_library_game)
    }
}

impl StreamingApi {
    pub async fn get_streaming_status(&self) -> ApiResult<StreamingStatus> {
        Ok(self.inner.status())
    }

    pub async fn start_streaming_pairing(&self) -> ApiResult<StreamingStatus> {
        if !self.inner.settings().streaming.host_enabled {
            return Err(ApiError::new(
                "Turn on \"Let other PlayOut computers connect\" first.",
            ));
        }
        self.inner.open_pairing();
        self.inner.emit_status();
        Ok(self.inner.status())
    }

    pub async fn cancel_streaming_pairing(&self) -> ApiResult<StreamingStatus> {
        self.inner.clear_pairing();
        self.inner.emit_status();
        Ok(self.inner.status())
    }

    pub async fn remove_streaming_client(&self, client_id: &str) -> ApiResult<StreamingStatus> {
        self.inner
            .state
            .lock()
            .clients
            .retain(|c| c.id != client_id);
        self.inner.emit_status();
        Ok(self.inner.status())
    }

    pub async fn first_start_hosts(&self) -> ApiResult<Vec<DiscoveredHost>> {
        // ?firststart=1: a first start with the network's hosts unpaired.
        if self.inner.deps.first_start != Some(true) {
            return Ok(Vec::new());
        }
        let mut hosts = self.find_streaming_hosts().await?;
        hosts.retain(|h| !h.paired);
        Ok(hosts)
    }

    pub async fn find_streaming_hosts(&self) -> ApiResult<Vec<DiscoveredHost>> {
        rt::sleep_ms(1_500).await;
        let port = self.inner.settings().streaming.host_port;
        let state = self.inner.state.lock();
        Ok(NETWORK
            .iter()
            .map(|h| DiscoveredHost {
                id: h.id.to_string(),
                name: h.name.to_string(),
                address: h.address.to_string(),
                port,
                paired: state.hosts.contains_key(h.id),
            })
            .collect())
    }

    pub async fn pair_streaming_host(&self, address: &str, pin: &str) -> ApiResult<PairedHost> {
        let trimmed = address.trim();
        if trimmed.is_empty() {
            return Err(ApiError::new("Enter the address of the host."));
        }
        if pin.len() != 4 || !pin.bytes().all(|b| b.is_ascii_digit()) {
            return Err(ApiError::new("The PIN is the 4 digits the host shows."));
        }
        rt::sleep_ms(700).await;
        let ip = without_port(trimmed);
        let Some(entry) = NETWORK
            .iter()
            .find(|h| h.address == ip || h.name.to_lowercase() == ip.to_lowercase())
        else {
            return Err(ApiError::new(format!(
                "No PlayOut host answered at {trimmed}. Check that it is on and on this network."
            )));
        };
        if pin != MOCK_STREAMING_PIN {
            return Err(ApiError::new(
                "Wrong PIN. Check the PIN on the host and try again (mock: 1234).",
            ));
        }
        let host = self.inner.add_host(entry, iso_now());
        self.inner.state.lock().remote_updated_at = iso_now();
        self.inner.emit_status();
        self.inner.emit_library();
        Ok(host)
    }

    pub async fn remove_streaming_host(&self, host_id: &str) -> ApiResult<StreamingStatus> {
        let inner = &self.inner;
        let (downloads, paused): (Vec<String>, Vec<String>) = {
            let mut state = inner.state.lock();
            state.hosts.shift_remove(host_id);
            (
                state
                    .downloads
                    .iter()
                    .filter(|(_, tracked)| tracked.progress.host_id == host_id)
                    .map(|(game_id, _)| game_id.clone())
                    .collect(),
                state
                    .paused_downloads
                    .iter()
                    .filter(|(_, kept)| kept.host_id == host_id)
                    .map(|(game_id, _)| game_id.clone())
                    .collect(),
            )
        };
        // Its downloads can never finish: cancelled, as the real service aborts them (no error toast).
        for game_id in downloads {
            inner.cancel_download(&game_id);
        }
        for game_id in paused {
            inner.discard_download(&game_id);
        }
        if let Some(removed) = &inner.deps.host_removed {
            removed(host_id);
        }
        inner.state.lock().remote_updated_at = iso_now();
        inner.emit_status();
        inner.emit_library();
        Ok(inner.status())
    }

    pub async fn set_streaming_host_address(
        &self,
        host_id: &str,
        address: Option<&str>,
    ) -> ApiResult<StreamingStatus> {
        {
            let mut state = self.inner.state.lock();
            let mock = state
                .hosts
                .get_mut(host_id)
                .ok_or_else(|| ApiError::new("That computer is not paired any more"))?;
            mock.host.wan_address = address
                .map(str::trim)
                .filter(|address| !address.is_empty())
                .map(str::to_string);
        }
        self.inner.emit_status();
        Ok(self.inner.status())
    }

    pub async fn get_remote_library(&self) -> ApiResult<ScreenRemoteLibrary> {
        Ok(self.inner.screen_library())
    }

    pub async fn refresh_remote_library(&self) -> ApiResult<ScreenRemoteLibrary> {
        let inner = &self.inner;
        rt::sleep_ms(400).await;
        {
            let now = iso_now();
            let mut state = inner.state.lock();
            for h in state.hosts.values_mut() {
                h.host.last_seen = Some(now.clone());
            }
            state.remote_updated_at = now;
        }
        let library = inner.screen_library();
        inner
            .deps
            .emitter
            .emit(PlayOutEvent::StreamingLibrary(library.clone()));
        inner.emit_status();
        // The play time sync: each host's (one, fixed) session of every game both PCs have, counted once here.
        if let Some(take_sessions) = &inner.deps.take_sessions {
            if inner.settings().streaming.sync_playtime {
                for (host_id, sessions) in inner.host_sessions() {
                    take_sessions(&host_id, sessions);
                }
            }
        }
        Ok(library)
    }

    pub async fn stream_game(&self, game_id: &str, host_id: Option<&str>) -> ApiResult<()> {
        let inner = &self.inner;
        if let Some(session) = inner.live_session() {
            return Err(ApiError::new(format!(
                "{} is already streaming. Stop that stream first.",
                session.host_name
            )));
        }
        let Some(FoundRemote { host, .. }) = inner.find_remote(game_id, host_id) else {
            return Err(ApiError::new("No paired computer has this game."));
        };
        if !host.online {
            return Err(ApiError::new(format!("{} is offline.", host.name)));
        }
        let run = {
            let mut state = inner.state.lock();
            state.stream_run += 1;
            state.stream_run
        };
        let session = |state: StreamSessionState, message: Option<String>| StreamSession {
            game_id: game_id.to_string(),
            host_id: host.id.clone(),
            host_name: host.name.clone(),
            state,
            message,
        };
        let stopped = || inner.state.lock().stream_run != run;
        inner.emit_session(session(
            StreamSessionState::Preparing,
            Some(format!("Starting the game on {}…", host.name)),
        ));
        rt::sleep_ms(700).await;
        if stopped() {
            return Ok(());
        }
        inner.emit_session(session(
            StreamSessionState::Connecting,
            Some("Opening Moonlight…".to_string()),
        ));
        rt::sleep_ms(900).await;
        if stopped() {
            return Ok(());
        }
        inner.emit_session(session(StreamSessionState::Streaming, None));
        let timer = rt::set_timeout(STREAM_MS, {
            let inner = Arc::clone(inner);
            move || inner.end_stream(None)
        });
        inner.state.lock().session_timer = Some(timer);
        Ok(())
    }

    pub async fn stop_stream(&self) -> ApiResult<()> {
        self.inner.end_stream(Some("Stream stopped"));
        Ok(())
    }

    /// On every host that has the game, as the core's set_remote_favorite (the favourites sync).
    pub async fn set_remote_favorite(&self, game_id: &str, favorite: bool) -> ApiResult<()> {
        let inner = &self.inner;
        if !inner.settings().streaming.sync_favorites {
            return Err(ApiError::new(
                "Favourites of host games need \"Sync favourites\" (Settings › Streaming)",
            ));
        }
        let Some(found) = inner.find_remote(game_id, None) else {
            return Err(ApiError::new("No paired computer offers this game"));
        };
        rt::sleep_ms(200).await;
        {
            let at = iso_now();
            let mut state = inner.state.lock();
            for h in state.hosts.values_mut().filter(|h| h.host.online) {
                for g in h.games.iter_mut().filter(|g| g.id == found.game.id) {
                    g.favorite = favorite;
                    g.favorite_at = Some(at.clone());
                }
            }
        }
        inner.emit_library();
        Ok(())
    }

    /// At once, without the install queue: the full mock (mod.rs) replaces these two with queued ones.
    pub async fn download_remote_rom(&self, game_id: &str) -> ApiResult<()> {
        self.inner.check_download(game_id)?;
        self.inner.start_download(game_id, 0.0);
        Ok(())
    }

    pub async fn cancel_remote_rom_download(&self, game_id: &str) -> ApiResult<()> {
        self.inner.cancel_download(game_id);
        Ok(())
    }
}

impl Inner {
    /// Each online host's play sessions of the games this PC has too: one of 45 minutes per game, always the same.
    fn host_sessions(&self) -> Vec<(String, Vec<PlaySession>)> {
        const MINUTES: i64 = 45;
        let own: HashSet<String> = self.deps.games.lock().keys().cloned().collect();
        let started_at = days_ago(2.0);
        let ended_at = days_ago(2.0 - MINUTES as f64 / (24.0 * 60.0));
        let session = |host_id: &str, g: &Game| {
            // PORT-NOTE: TS wrote `/[^w-]/g` for `/[^\w-]/g`, which turned everything but "w" into "-": two games
            // whose ids are equally long got one session id, and only the first was counted. Fixed here.
            let safe_id: String =
                g.id.chars()
                    .map(|c| match c {
                        '_' | '-' => c,
                        c if c.is_ascii_alphanumeric() => c,
                        _ => '-',
                    })
                    .collect();
            PlaySession {
                id: format!("s_{host_id}-{safe_id}"),
                game_id: g.id.clone(),
                started_at: started_at.clone(),
                ended_at: Some(ended_at.clone()),
                minutes: MINUTES,
                from: None,
                synced_at: None,
                // Played on the host's copy of a store that reports an account total (the core's playtime_sync).
                store: matches!(g.source, SourceId::Steam | SourceId::Epic | SourceId::Xbox)
                    .then(|| g.source.as_str().to_string()),
                unknown: Default::default(),
            }
        };
        self.state
            .lock()
            .hosts
            .values()
            .filter(|h| h.host.online)
            .map(|h| {
                let shared = h.games.iter().filter(|g| own.contains(&g.id));
                (
                    h.host.id.clone(),
                    shared.map(|g| session(&h.host.id, g)).collect::<Vec<_>>(),
                )
            })
            .filter(|(_, sessions)| !sessions.is_empty())
            .collect()
    }
}

impl StreamingMetadata {
    pub fn layers(&self, game_id: &str) -> Option<MetadataLayers> {
        let found = self.inner.find_host_only(game_id)?;
        let edit = self
            .inner
            .state
            .lock()
            .remote_edits
            .get(&found.game.id)
            .cloned();
        Some(metadata_layers(
            &with_remote_edit(found.game, edit.as_ref()),
            None,
        ))
    }

    pub fn set(
        &self,
        game_id: &str,
        edit: &MetadataEdit,
        clear: Option<&[MetadataEditField]>,
    ) -> Option<LibraryGame> {
        self.inner.change_edit(game_id, |next| {
            for f in clear.unwrap_or_default() {
                next.clear(*f);
            }
            for f in METADATA_EDIT_FIELDS.iter().copied() {
                if edit.has(f) {
                    next.copy_field_from(edit, f);
                }
            }
            if next
                .title
                .as_deref()
                .is_some_and(|title| title.trim().is_empty())
            {
                next.title = None;
            }
        })
    }

    pub fn clear(
        &self,
        game_id: &str,
        fields: Option<&[MetadataEditField]>,
    ) -> Option<LibraryGame> {
        self.inner.change_edit(game_id, |next| {
            for f in fields.unwrap_or(METADATA_EDIT_FIELDS) {
                next.clear(*f);
            }
        })
    }

    /// The game page's long fields of a host-only game as shown (api.get_game_details).
    pub fn details(&self, game_id: &str) -> Option<GameDetails> {
        self.inner
            .remote_shown(game_id)
            .map(|shown| game_details(&shown))
    }
}

impl StreamingRom {
    pub fn check(&self, game_id: &str) -> ApiResult<RomDownloadCheck> {
        self.inner.check_download(game_id)
    }

    /// `start_percent`: a fresh download begins that far in (the `?rom=1` seed), not at 0.
    pub fn start(&self, game_id: &str, start_percent: Option<f64>) -> bool {
        self.inner
            .start_download(game_id, start_percent.unwrap_or(0.0))
    }

    pub fn cancel(&self, game_id: &str) {
        self.inner.cancel_download(game_id);
    }

    pub fn pause(&self, game_id: &str) {
        self.inner.pause_download(game_id);
    }

    pub fn discard(&self, game_id: &str) {
        self.inner.discard_download(game_id);
    }
}

impl StreamingMock {
    /// The mock's update_settings calls this, as the real service follows `settings.streaming.host_enabled`.
    pub fn settings_changed(&self, next: &Settings) {
        let inner = &self.api.inner;
        let enabled = next.streaming.host_enabled;
        {
            let mut state = inner.state.lock();
            if enabled == state.last_host_enabled {
                return;
            }
            state.last_host_enabled = enabled;
        }
        if enabled {
            inner.start_host();
        } else {
            inner.stop_host();
        }
    }
}
