//! The strip along the bottom of the game page: the port of ActionBar.tsx.

use std::sync::LazyLock;

use dioxus::prelude::*;
use playout_shared::gmr::GMR_SITE_URL;
use playout_shared::translate_vars;
use playout_shared::types::{
    Game, GameMetadataReviewScoreSource, InstallProgress, InstallQueueEntry, InstallQueueEntryKind,
    InstallQueueEntrySource, InstallQueueEntryState, InstallState, RemoteGameInfo,
    RomDownloadProgress, RomDownloadProgressState, SourceId, StreamSession, StreamSessionState,
};
use regex::Regex;

use super::achievements_stat::{achievements_stat, AchievementsStatLabel};
use super::feature_grid::FeatureGrid;
use super::features::{
    features_wait_for_play, present_features, Features, FeaturesWaitForPlayOptions,
    PeerPartyFeature, RecompFeature, SplitScreenFeature, UpgradeFeature,
};
use super::players_stat::PlayersStat;
use super::steam_links::present_steam_links;
use super::steam_links_grid::SteamLinksGrid;
use crate::api::client::api;
use crate::components::chip::Chip;
use crate::components::divider::Divider;
use crate::components::icon_button::{IconButton, IconButtonShape};
use crate::components::star_rating::StarRating;
use crate::components::stat::Stat;
use crate::cx;
use crate::dom::{use_node_ref, NodeRef};
use crate::hooks::use_drop_to_fit::{drop_class, use_drop_to_fit, COMPACT};
use crate::hooks::use_focusable_control::{use_focusable_control, FocusableControlOptions};
use crate::i18n::use_t;
use crate::icons::{
    Cast, ChevronDown, CircleStop, Download, Gauge, Heart, Pencil, Play, RotateCcw, Star, X,
};
use crate::input::focus::set_focus;
use crate::lib::format::{format_play_vs_beat, format_review_score, review_score_label};
use crate::lib::hltb::hltb_uses_solo;
use crate::lib::install_size::install_size_text;
use crate::lib::log::{create_log, Log};
use crate::lib::players::players_of;
use crate::lib::reviews::review_score_of;
use crate::lib::streaming::{
    download_running, host_offline_wait, remote_primary_action, remote_size_text,
    rom_download_progress_view, stream_active, stream_busy, stream_busy_label, ProgressView,
    RemotePrimaryAction,
};
use crate::react::*;
use crate::rt;
use crate::state::favorite::use_is_favorite;
use crate::state::install_queue::{
    queue_paused_text, queue_place_text, queue_starting, queue_starting_view,
};
use crate::state::installs::{format_bytes, install_percent, install_stalled};
use crate::state::settings::use_settings_store;
use crate::state::streaming::{no_rom_folder_text, use_streaming_store};

const LOG: Log = create_log("game-detail");

/// Focus key of the Play / Install button (the panel's preferred child; the progress block reuses it).
pub const PLAY_FOCUS_KEY: &str = "detail:play";
/// Focus key of the ACHIEVEMENTS stat (the achievements list returns focus to it).
pub const ACHIEVEMENTS_FOCUS_KEY: &str = "detail:achievements";

/// Focus keys of the bar's controls; the four-square grid's (features, recomp, upgrade, peer_party) come from
/// features.rs.
struct BarFocus {
    play: &'static str,
    play_menu: &'static str,
    achievements: &'static str,
    edit: &'static str,
    gauge: &'static str,
    favorite: &'static str,
}

const BAR_FOCUS: BarFocus = BarFocus {
    play: PLAY_FOCUS_KEY,
    play_menu: "detail:play-menu",
    achievements: ACHIEVEMENTS_FOCUS_KEY,
    edit: "detail:edit",
    gauge: "detail:gauge",
    favorite: "detail:favorite",
};

/// `ActionBarProps.offlineMode`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionBarOfflineMode {
    pub sub_label: String,
    pub hint: String,
}

/// `ActionBarProps.queued`.
#[derive(Clone, PartialEq)]
pub struct ActionBarQueued {
    /// Its place: 0 = downloading now, 1 = next.
    pub position: i64,
    /// The game being downloaded now.
    pub after: Option<String>,
    /// Why it is held back (InstallQueueEntry.waiting_for, e.g. its host is offline), said in the queue note.
    pub waiting_for: Option<String>,
    /// The user paused it (InstallQueueEntry.paused).
    pub paused: bool,
    pub from: Option<String>,
    pub on_remove: EventHandler<()>,
    pub on_resume: Option<EventHandler<()>>,
}

/// `ActionBarProps.streaming`.
#[derive(Clone, PartialEq)]
pub struct ActionBarStreaming {
    pub session: Option<StreamSession>,
    pub download: Option<RomDownloadProgress>,
    pub on_stream: EventHandler<()>,
    pub on_stop: EventHandler<()>,
    pub on_download: EventHandler<()>,
    /// A recompilation-only game whose original a paired PC has (RemoteLibrary.recomp_sources): Download takes Play's
    /// place (it gives the recompilation the original's files; UP still starts the recompilation), with the download's
    /// progress as a host-only game's.
    pub host_copy: Option<RemoteGameInfo>,
}

#[derive(Props, Clone, PartialEq)]
pub struct ActionBarProps {
    pub game: Game,
    /// The game is being tracked as running: Play reads "Running" and is disabled.
    pub running: bool,
    /// The game's source has a store client that can install it (every store source; never manual / rom).
    pub can_install: bool,
    /// The tracked background install of this game, while one exists (state/installs.rs).
    #[props(default)]
    pub install: Option<InstallProgress>,
    pub menu_open: bool,
    pub achievements_open: bool,
    pub on_play: EventHandler<()>,
    /// Upgrades (PC games, the core's upgrades): the sparkles square (top right of the grid), opening the Upgrade menu
    /// anchored to the grid. `open` while that menu is shown.
    #[props(default)]
    pub upgrade: Option<UpgradeFeature>,
    /// Recompilations (the core's recomp): the game has a native PC port. The UP-arrow square (top left of the grid):
    /// 'available' opens the Recompilation page, 'installed' starts the chosen recompilation, 'busy' while one installs
    /// or updates (it opens the page, which shows the progress). `label` is its tooltip and accessible name.
    #[props(default)]
    pub recomp: Option<RecompFeature>,
    /// PeerParty (the core's peerparty): LAN play for an eligible installed game; the bottom-right square of the grid.
    #[props(default)]
    pub peer_party: Option<PeerPartyFeature>,
    /// Split-screen through PeerParty for the same games; the bottom-left square of the grid.
    #[props(default)]
    pub split_screen: Option<SplitScreenFeature>,
    /// The game's recompilation stands in for it (its game file is gone: shared recomp_play's recomp_in_place_of): Play
    /// is shown, and starts it, even though the game is not installed.
    #[props(default)]
    pub plays_recomp: bool,
    /// Offline Mode (Settings › Library) is on and applies to this game: Play's second line says whether Play starts it
    /// through Offline Mode's PeerParty ("Offline Mode", or its download / start progress) or normally, and `hint` (its
    /// tooltip) says why.
    #[props(default)]
    pub offline_mode: Option<ActionBarOfflineMode>,
    /// Install (or retry a failed install) through the store client.
    pub on_install: EventHandler<()>,
    /// Set while the game is in the install queue (state/install_queue.rs): its place, the game being downloaded now,
    /// and taking it out of the queue. A waiting game shows "Unqueue" (Remove from queue) in Install's / Download's
    /// place; the active one before its first progress shows "Starting…" (the menu stops it). Paused: "Resume"
    /// (on_resume) takes the Play slot and the note says "Paused" (the active store install, which PlayOut cannot pause,
    /// adds "Pause it in <from> too"). Ignored for a game installed on this PC: Play always wins.
    #[props(default)]
    pub queued: Option<ActionBarQueued>,
    /// Streaming (ARCHITECTURE.md §4.13). `session`: this game's stream, any game (a host-only one, or this PC's own
    /// started from "Stream from <host>"). `download`: a host ROM's download into this PC's ROM folder.
    #[props(default)]
    pub streaming: Option<ActionBarStreaming>,
    /// The split button element, so the panel can open the play menu from X as well as from the chevron.
    pub play_ref: NodeRef,
    /// Open the play menu anchored to the split button (its element is passed for positioning).
    pub on_open_menu: EventHandler<NodeRef>,
    pub on_toggle_achievements: EventHandler<()>,
    /// The pen: the Edit sheet (metadata corrections and the game's own settings).
    pub on_open_edit: EventHandler<()>,
    pub on_open_quick_panel: EventHandler<()>,
    pub on_toggle_favorite: EventHandler<()>,
}

/// What stands in the Play slot.
///
/// PORT-NOTE: the original chose between JSX elements in one chain of conditions; React kept the same button mounted
/// (and focused) from one of its variants to the next. Dioxus keeps a component only while the same rsx renders it, so
/// the chain picks one of these and each is rendered in one place.
enum PlaySlot {
    Button(PlayButton),
    Progress(ProgressView),
    /// A chip: the game can neither be played nor installed from here.
    Chip(String),
}

/// A [`PlaySplitButton`] of the Play slot, without what every variant shares.
struct PlayButton {
    label: String,
    aria_label: Option<String>,
    icon: Option<Element>,
    sub_label: Option<String>,
    hint: Option<String>,
    disabled: bool,
    running: bool,
    on_press: EventHandler<()>,
}

impl PlayButton {
    fn new(label: String, on_press: EventHandler<()>) -> Self {
        Self {
            label,
            aria_label: None,
            icon: None,
            sub_label: None,
            hint: None,
            disabled: false,
            running: false,
            on_press,
        }
    }
}

/// Strings the original tested by truthiness: an empty one counts as none.
fn some_text(text: Option<String>) -> Option<String> {
    text.filter(|text| !text.is_empty())
}

/// The parts of a tracked install the progress block reads.
fn install_view(install: &InstallProgress) -> ProgressView {
    ProgressView {
        state: install.state,
        percent: install.percent,
        bytes_done: install.bytes_done,
        bytes_total: install.bytes_total,
        message: install.message.clone(),
        stalled: install.stalled,
    }
}

/// The size a game takes and whether it is an estimate: its host's copy's (`host_copy`, or its own as a host's game),
/// else this PC's or the store's.
fn size_of(game: &Game, host_copy: Option<&RemoteGameInfo>) -> Option<(String, bool)> {
    let remote = match host_copy {
        Some(host_copy) => remote_size_text(&Game {
            remote: Some(host_copy.clone()),
            ..game.clone()
        }),
        None => remote_size_text(game),
    };
    match remote {
        Some(size) => Some((size.value, size.estimate)),
        None => install_size_text(game).map(|size| (size.value, size.estimate)),
    }
}

/// The dark strip along the bottom of the detail panel (design 3.4): Play split button, the four-square grid of the
/// game's extra features (Recompilation, Upgrade, Split-screen, PeerParty: FeatureGrid), play-time and
/// achievement stats, a divider, the three HowLongToBeat stats and the pen (Edit) / gauge / star icon buttons.
/// For a game that is not installed the Play part is an Install button of the same size (or a "Not
/// installed" chip when no store client can install it), and while an install is tracked it becomes a
/// progress block: percent and bytes when measurable, an indeterminate bar with the tracker's message
/// otherwise; a failed install shows its message with a Retry button. A paired host's game (Streaming) has Stream
/// (PC games) or Download (ROMs, with the download's progress in the same block) there instead, and any game being
/// streamed shows "Connecting…" and then "Stop streaming". A game waiting in the install queue shows its place beside
/// an "Unqueue" button; a paused one "Resume" beside "Paused". Every variant registers the Play focus key.
#[component]
pub fn ActionBar(props: ActionBarProps) -> Element {
    static ABOUT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^About\s+").expect("static regex"));

    let ActionBarProps {
        game,
        running,
        can_install,
        install,
        menu_open,
        achievements_open,
        on_play,
        upgrade,
        recomp,
        peer_party,
        split_screen,
        plays_recomp,
        offline_mode,
        on_install,
        queued: queued_prop,
        streaming,
        play_ref,
        on_open_menu,
        on_toggle_achievements,
        on_open_edit,
        on_open_quick_panel,
        on_toggle_favorite,
    } = props;
    let t = use_t();
    let host_copy = streaming
        .as_ref()
        .and_then(|streaming| streaming.host_copy.as_ref());
    let favorite = use_is_favorite(Some(&game.id));
    let meta = &game.metadata;
    let total_minutes = game.playtime_minutes + game.store_playtime_minutes.unwrap_or(0);
    // A paired host's game: this PC has no record of it, so nothing that writes the game (its settings) is offered.
    // Its favourite is its host's (offered while the favourites sync is on), and so are its achievements: shown when
    // the host's offer has its counts, the list comes from the host.
    let remote = game.remote.is_some();
    let can_star = use_settings_store(move |s| {
        !remote
            || s.settings
                .as_deref()
                .is_none_or(|settings| settings.streaming.sync_favorites)
    });
    // An installed game of this PC keeps Play whatever the queue still says (its entry leaves it a moment later).
    let queued = queued_prop.filter(|_| !game.installed || remote);
    // ROMs: RetroAchievements takes the place of store achievements (its list says how to sign in when needed); left
    // out for a ROM (a recompilation's game too) known to have none: its system has none, or the RetroAchievements
    // sync found none for it. A recompilation whose achievements PlayOut reads shows its own (achievements_stat.rs).
    let ach_stat = achievements_stat(&game);
    let show_achievements = ach_stat.show;
    // The list open when the sync finds the game has none: it closes, and focus goes to Play (its stat is gone).
    // Once per opening: the toggle flips, so a second call would open it again.
    let mut closed_for = use_ref(|| false);
    use_effect_with(
        (achievements_open, show_achievements),
        move |&(achievements_open, show_achievements)| {
            if !achievements_open {
                closed_for.set(false);
                return;
            }
            if show_achievements || closed_for() {
                return;
            }
            closed_for.set(true);
            on_toggle_achievements.call(());
            set_focus(PLAY_FOCUS_KEY);
        },
    );
    let achievements_value = meta.achievements.as_ref().map_or_else(
        || "—".to_string(),
        |a| format!("{}/{}", a.unlocked, a.total),
    );
    let install_state = install.as_ref().map(|install| install.state);
    // A `done` install whose library refresh has not landed yet counts as installed: Play (disabled until the
    // snapshot confirms) rather than a flash of the Install button that a held A press would activate.
    let just_installed = !game.installed && install_state == Some(InstallState::Done);
    let failed = !game.installed && install_state == Some(InstallState::Failed);
    let tracking = install
        .as_ref()
        .filter(|_| !game.installed && !just_installed && !failed);
    // The size a game takes, shown only on its Install / Download button, on a smaller second line under the action
    // ("Install" / "45 GB"; an estimate "~45 GB"), never for an installed game. Unknown or still being measured: the
    // plain button.
    let size = size_of(&game, host_copy).filter(|(value, _)| value != "—");
    let size_on_button = some_text(size.as_ref().map(|(value, estimate)| {
        if *estimate {
            format!("~{}", ABOUT.replace(value, ""))
        } else {
            value.clone()
        }
    }));
    let size_aria = |action: String| -> String {
        let (Some(shown), Some((_, estimate))) = (&size_on_button, &size) else {
            return action;
        };
        t.tv(
            if *estimate {
                "gameDetail.bar.sizeAriaEstimate"
            } else {
                "gameDetail.bar.sizeAria"
            },
            translate_vars! {
                "action" => action,
                "size" => shown.strip_prefix('~').unwrap_or(shown),
            },
        )
    };

    // Streaming: a stream that is starting or running takes the slot whatever the game is; a host-only game gets
    // Stream or Download (a running download shows as the install progress does) in Install's place.
    let session = streaming
        .as_ref()
        .and_then(|streaming| streaming.session.as_ref());
    let connecting = stream_busy(session);
    let live = stream_active(session);
    let remote_action = remote_primary_action(&game);
    // What this game downloads is a host's ROM, not a store install.
    let from_host = remote || host_copy.is_some();
    let download = streaming
        .as_ref()
        .and_then(|streaming| streaming.download.as_ref())
        .filter(|_| from_host);
    // Download is this game's main action: a host-only ROM, or a recompilation-only game's original on a paired PC.
    let download_action =
        (remote && remote_action == Some(RemotePrimaryAction::Download)) || host_copy.is_some();
    let downloading = download_running(download);
    let download_failed =
        download.is_some_and(|download| download.state == RomDownloadProgressState::Failed);
    // A stream that failed keeps its reason here (its toast fades), like a failed download or install.
    let failed_stream = session.filter(|session| session.state == StreamSessionState::Error);
    let stream_failed = failed_stream.is_some();
    // The first stream downloads Moonlight while it prepares: the busy label shows that.
    let moonlight = use_streaming_store(|s| {
        s.status
            .as_ref()
            .map(|status| status.client.moonlight.clone())
    });
    // Download with no ROM folder opens Settings > Library (state/streaming.rs); the line says why beforehand.
    let rom_folder_missing = use_settings_store(|s| {
        s.settings.as_deref().is_some_and(|settings| {
            settings
                .library
                .roms_root
                .as_deref()
                .is_none_or(str::is_empty)
        })
    });
    let offers_download = download_action && download.is_none();
    // In the queue: waiting for its turn, or its turn came with no progress yet (never Install / Download then).
    let waiting_in_queue = queued.as_ref().is_some_and(|queued| queued.position > 0);
    let starting = queue_starting(
        queued.as_ref().map(|queued| queued.position),
        if from_host {
            download.map(|download| download.state.as_str())
        } else {
            install.as_ref().map(|install| install.state.as_str())
        },
    );
    // A ROM whose host cannot be reached keeps its place in the queue (the core's waiting_for: "Waiting for <host>…";
    // until that arrives, the download's own 'failed' event saying so): a queue note, not a failure (no Retry: it
    // restarts by itself when the host answers again).
    let waiting_for_host = queued
        .as_ref()
        .filter(|_| waiting_in_queue)
        .and_then(|queued| queued.waiting_for.clone())
        .or_else(|| {
            waiting_in_queue
                .then(|| host_offline_wait(download))
                .flatten()
        });
    let held_by_host = waiting_for_host
        .as_deref()
        .is_some_and(|text| !text.is_empty());
    let failure = some_text(if starting {
        None
    } else if let Some(session) = failed_stream {
        some_text(session.message.clone()).or_else(|| {
            Some(t.tv(
                "gameDetail.bar.streamFailed",
                translate_vars! { "host" => &session.host_name },
            ))
        })
    } else if download_failed && !held_by_host {
        download.and_then(|download| download.message.clone())
    } else if failed {
        install.as_ref().and_then(|install| install.message.clone())
    } else if offers_download && rom_folder_missing {
        Some(no_rom_folder_text())
    } else {
        game.remote
            .as_ref()
            .filter(|remote| remote.offline == Some(true) && !held_by_host)
            .map(|remote| {
                t.tv(
                    "gameDetail.bar.hostOffline",
                    translate_vars! { "host" => &remote.host_name },
                )
            })
    });
    // Paused by the user: what it reached (a paused ROM download keeps it; a store install goes on in the store).
    let paused = queued.as_ref().is_some_and(|queued| queued.paused);
    let paused_at = if from_host {
        download
            .filter(|download| {
                download.state == RomDownloadProgressState::Paused && download.bytes_total > 0
            })
            .map(|download| download.percent)
    } else {
        install_percent(install.as_ref().map(install_view).as_ref())
    };
    let place_text = queued.as_ref().map_or_else(String::new, |queued| {
        let place = queue_place_text(queued.position);
        match queued.after.as_ref().filter(|after| !after.is_empty()) {
            Some(after) => t.tv(
                "gameDetail.bar.placeAfter",
                translate_vars! { "place" => place, "title" => after },
            ),
            None => place,
        }
    });
    // A failure says more than the queue's place: a retried game that waits again shows the place once it is cleared.
    let queue_note = queued
        .as_ref()
        .filter(|_| failure.is_none())
        .and_then(|queued| {
            if paused {
                let from = queued
                    .from
                    .clone()
                    .or_else(|| game.remote.as_ref().map(|remote| remote.host_name.clone()))
                    .or_else(|| host_copy.map(|host| host.host_name.clone()))
                    .unwrap_or_else(|| t.t("gameDetail.bar.theStore"));
                let text = queue_paused_text(
                    &paused_entry(&game, from_host, waiting_in_queue, from),
                    paused_at,
                );
                let place = if waiting_in_queue {
                    place_text.clone()
                } else {
                    String::new()
                };
                let parts: Vec<String> = [text, place]
                    .into_iter()
                    .filter(|part| !part.is_empty())
                    .collect();
                some_text(Some(parts.join(" · ")))
            } else if waiting_in_queue {
                let why = waiting_for_host
                    .clone()
                    .unwrap_or_else(|| t.t("gameDetail.bar.queued"));
                Some(format!("{why} · {place_text}"))
            } else {
                None
            }
        });

    // The stats after Play time are left out from the right (Players, then the review
    // score; Play time / Main story never) only as far as the bar is too narrow for them, measured with what they show:
    // a long score label takes room, a short one gives it back.
    let solo = hltb_uses_solo(&game);
    let beat_hours = meta
        .hltb
        .as_ref()
        .and_then(|hltb| if solo { hltb.solo } else { hltb.main });
    // Play time against How Long To Beat's time ('12.5 / 59 Hrs'): how close the player is to beating it.
    let has_beat = beat_hours.is_some_and(|hours| hours.is_finite() && hours > 0.0);
    let play_label = t.t(match (has_beat, solo) {
        (false, _) => "gameDetail.stats.playTime",
        (true, true) => "gameDetail.stats.playTimeVsSolo",
        (true, false) => "gameDetail.stats.playTimeVsMain",
    });
    let play_value = format_play_vs_beat(Some(total_minutes), beat_hours, None);
    // Their short forms, for a compact row (use_drop_to_fit): 'Played / Main', '179 / 53 Hrs'.
    let play_label_short = match (has_beat, solo) {
        (false, _) => play_label.clone(),
        (true, true) => t.t("gameDetail.stats.playedVsSolo"),
        (true, false) => t.t("gameDetail.stats.playedVsMain"),
    };
    let play_value_short = format_play_vs_beat(Some(total_minutes), beat_hours, Some(true));
    // Steam games: players online now against the all-time peak.
    let players = if game.source == SourceId::Steam {
        players_of(meta)
    } else {
        None
    };
    let rating_label = review_score_label();
    let score_source = meta.review_score.as_ref().and_then(|review| review.source);
    let rating_value = format_review_score(review_score_of(meta), score_source);
    let rated = rating_value != "—";
    let rating_source = match score_source {
        Some(GameMetadataReviewScoreSource::Gmr) => t.t("gameDetail.stats.ratingSource.gmr"),
        Some(GameMetadataReviewScoreSource::Igdb) => "IGDB".to_string(),
        _ => "Steam".to_string(),
    };
    // Game Mag Ratings' data is CC BY-NC (UVL, uvlist.net): its credit goes with the score, and the score opens the
    // site.
    let rating_credit = some_text(
        (score_source == Some(GameMetadataReviewScoreSource::Gmr))
            .then(|| t.t("gameDetail.stats.gmrAttribution")),
    );
    let rating_title = t.tv(
        "gameDetail.stats.rating",
        translate_vars! { "score" => &rating_value, "source" => &rating_source },
    );
    let features = Features {
        recomp,
        upgrade,
        split_screen,
        peer_party,
    };
    let stats_ref = use_node_ref();
    let fit = use_drop_to_fit(
        stats_ref,
        &[
            play_label.as_str(),
            &play_value,
            &play_value_short,
            if show_achievements {
                &achievements_value
            } else {
                ""
            },
            &players
                .map(|players| format!("{:?}/{:?}", players.current, players.peak))
                .unwrap_or_default(),
            &rating_label,
            &rating_value,
            size_on_button.as_deref().unwrap_or_default(),
            failure.as_deref().unwrap_or_default(),
            queue_note.as_deref().unwrap_or_default(),
            &present_features(&features),
            &present_steam_links(&game),
        ]
        .join("|"),
    );

    // The busy "Adding to library…" button is disabled while the downloaded ROM is added, so its press does nothing.
    let noop = use_callback(|_: ()| {});
    let open_rating_site = use_callback(|_: ()| {
        rt::spawn_detached(async move {
            if let Err(err) = api().open_external(GMR_SITE_URL).await {
                LOG.error(format_args!("openExternal failed: {err}"));
            }
        });
    });

    let queued_resume = queued
        .as_ref()
        .filter(|_| paused)
        .and_then(|queued| queued.on_resume);
    let queued_remove = queued
        .as_ref()
        .filter(|_| waiting_in_queue)
        .map(|queued| queued.on_remove);
    let slot = match (&streaming, session) {
        // Pressable: it cancels (Moonlight's pairing and the host's start can take a while).
        (Some(streaming), Some(session)) if connecting => {
            let status = stream_busy_label(session, moonlight.as_ref());
            PlaySlot::Button(PlayButton {
                aria_label: Some(t.tv(
                    "gameDetail.bar.pressToCancel",
                    translate_vars! { "status" => &status },
                )),
                icon: Some(rsx! { CircleStop { aria_hidden: "true" } }),
                ..PlayButton::new(status, streaming.on_stop)
            })
        }
        (Some(streaming), _) if live => PlaySlot::Button(PlayButton {
            icon: Some(rsx! { CircleStop { aria_hidden: "true" } }),
            running: true,
            ..PlayButton::new(t.t("gameDetail.bar.stopStreaming"), streaming.on_stop)
        }),
        (streaming, _) => {
            if let Some(on_resume) = queued_resume {
                // Paused (waiting, or the store install PlayOut cannot pause): Resume; the note says it is paused.
                PlaySlot::Button(PlayButton {
                    aria_label: Some(t.t("gameDetail.bar.resumeDownload")),
                    icon: Some(rsx! { Play { aria_hidden: "true" } }),
                    ..PlayButton::new(t.t("gameDetail.bar.resume"), on_resume)
                })
            } else if let Some(on_remove) = queued_remove {
                // "Unqueue" fits the Play slot; the note beside it says what the game waits for.
                PlaySlot::Button(PlayButton {
                    aria_label: Some(t.t("gameDetail.bar.removeFromQueue")),
                    icon: Some(rsx! { X { aria_hidden: "true" } }),
                    ..PlayButton::new(t.t("gameDetail.bar.unqueue"), on_remove)
                })
            } else if starting {
                // Its turn came; the first progress has not (a store hand-off, a host ROM download resuming).
                PlaySlot::Progress(queue_starting_view())
            } else if let Some(download) = download.filter(|_| downloading) {
                PlaySlot::Progress(rom_download_progress_view(download))
            } else if download
                .is_some_and(|download| download.state == RomDownloadProgressState::Done)
            {
                // The ROM is on this PC; the rescan that adds it to the library has not landed yet. Download again
                // would copy it a second time, so the slot waits (the panel then turns into this PC's game).
                PlaySlot::Button(PlayButton {
                    icon: Some(rsx! { Download { aria_hidden: "true" } }),
                    disabled: true,
                    ..PlayButton::new(t.t("gameDetail.bar.addingToLibrary"), noop)
                })
            } else if let Some(streaming) = streaming.as_ref().filter(|_| download_action) {
                PlaySlot::Button(if download_failed {
                    let retry = t.t("gameDetail.bar.retry");
                    PlayButton {
                        aria_label: Some(retry.clone()),
                        icon: Some(rsx! { RotateCcw { aria_hidden: "true" } }),
                        ..PlayButton::new(retry, streaming.on_download)
                    }
                } else {
                    let action = t.t("gameDetail.bar.download");
                    PlayButton {
                        sub_label: size_on_button.clone(),
                        aria_label: Some(size_aria(action.clone())),
                        icon: Some(rsx! { Download { aria_hidden: "true" } }),
                        ..PlayButton::new(action, streaming.on_download)
                    }
                })
            } else if let Some(streaming) = streaming
                .as_ref()
                .filter(|_| remote && remote_action == Some(RemotePrimaryAction::Stream))
            {
                PlaySlot::Button(if stream_failed {
                    PlayButton {
                        icon: Some(rsx! { RotateCcw { aria_hidden: "true" } }),
                        ..PlayButton::new(t.t("gameDetail.bar.retry"), streaming.on_stream)
                    }
                } else {
                    PlayButton {
                        icon: Some(rsx! { Cast { aria_hidden: "true" } }),
                        ..PlayButton::new(t.t("gameDetail.bar.stream"), streaming.on_stream)
                    }
                })
            } else if let Some(host) = &game.remote {
                PlaySlot::Chip(t.tv(
                    "gameDetail.bar.notAvailableFrom",
                    translate_vars! { "host" => &host.host_name },
                ))
            } else if game.installed || just_installed || plays_recomp {
                let play = PlayButton {
                    disabled: running || just_installed,
                    running,
                    ..PlayButton::new(
                        if running {
                            t.t("gameDetail.bar.running")
                        } else {
                            t.t("gameDetail.bar.play")
                        },
                        on_play,
                    )
                };
                PlaySlot::Button(match offline_mode {
                    Some(offline_mode) if !running && !just_installed => PlayButton {
                        aria_label: Some(format!(
                            "{}, {}",
                            t.t("gameDetail.bar.play"),
                            offline_mode.sub_label
                        )),
                        sub_label: Some(offline_mode.sub_label),
                        hint: Some(offline_mode.hint),
                        ..play
                    },
                    _ => play,
                })
            } else if let Some(install) = tracking {
                PlaySlot::Progress(install_view(install))
            } else if can_install {
                PlaySlot::Button(if failed {
                    let retry = t.t("gameDetail.bar.retry");
                    PlayButton {
                        aria_label: Some(retry.clone()),
                        icon: Some(rsx! { RotateCcw { aria_hidden: "true" } }),
                        ..PlayButton::new(retry, on_install)
                    }
                } else {
                    let action = t.t("gameDetail.bar.install");
                    PlayButton {
                        sub_label: size_on_button.clone(),
                        aria_label: Some(size_aria(action.clone())),
                        icon: Some(rsx! { Download { aria_hidden: "true" } }),
                        ..PlayButton::new(action, on_install)
                    }
                })
            } else {
                PlaySlot::Chip(t.t("gameDetail.bar.notInstalled"))
            }
        }
    };
    let slot = match slot {
        PlaySlot::Button(button) => rsx! {
            PlaySplitButton {
                label: button.label,
                aria_label: button.aria_label,
                icon: button.icon,
                sub_label: button.sub_label,
                hint: button.hint,
                disabled: button.disabled,
                running: button.running,
                menu_open,
                on_press: button.on_press,
                play_ref,
                on_open_menu,
            }
        },
        PlaySlot::Progress(install) => rsx! {
            InstallProgressBlock { install, menu_open, play_ref, on_open_menu }
        },
        PlaySlot::Chip(text) => rsx! {
            div { "data-ref": "{play_ref}", class: "gdetail__play gdetail__play--chip",
                Chip { class: "gdetail__not-installed", "{text}" }
                MenuChevron { menu_open, play_ref, on_open_menu }
            }
        },
    };

    let play_disabled = features_wait_for_play(FeaturesWaitForPlayOptions {
        running,
        just_installed,
        stream_connecting: connecting,
        stream_live: live,
    });
    let achievements_label = match ach_stat.label {
        AchievementsStatLabel::Retro => "RetroAchievements".to_string(),
        AchievementsStatLabel::Achievements => t.t("gameDetail.stats.achievements"),
    };
    // Pressable only while shown: a stat the row drops (display: none) must not take the D-pad's focus.
    let rating_opens = rating_credit.is_some() && rated;
    let rating = if rated {
        let score = meta
            .review_score
            .as_ref()
            .and_then(|review| review.score)
            .unwrap_or(0.0);
        let short_title = match &rating_credit {
            Some(credit) => format!("{rating_title}\n{credit}"),
            None => rating_title.clone(),
        };
        rsx! {
            span { class: "fit-full",
                StarRating { score, source: rating_source, credit: rating_credit }
            }
            // Compact row: one star and the score ('★ 98%').
            span {
                class: "fit-short gdetail__rating-short",
                role: "img",
                aria_label: "{rating_title}",
                title: "{short_title}",
                Star { aria_hidden: "true" }
                "{rating_value}"
            }
        }
    } else {
        rsx! { "{rating_value}" }
    };

    rsx! {
        div {
            class: "gdetail__bar",
            role: "toolbar",
            aria_label: t.t("gameDetail.bar.label"),
            {slot}
            FeatureGrid {
                recomp: features.recomp,
                upgrade: features.upgrade,
                split_screen: features.split_screen,
                peer_party: features.peer_party,
                play_disabled,
            }
            SteamLinksGrid { game: game.clone() }
            if let Some(failure) = failure {
                span { class: "gdetail__install-failed", role: "status", "{failure}" }
            }
            if let Some(queue_note) = queue_note {
                span { class: "gdetail__install-failed gdetail__queue-note", role: "status",
                    "{queue_note}"
                }
            }
            div {
                "data-ref": "{stats_ref}",
                class: cx!("gdetail__stats", fit.compact.then_some(COMPACT)),
                if show_achievements {
                    Stat {
                        label: rsx! { "{achievements_label}" },
                        value: rsx! { "{achievements_value}" },
                        trailing: rsx! {
                            ChevronDown {
                                class: cx!(
                                    "gdetail__ach-chevron",
                                    achievements_open.then_some("gdetail__ach-chevron--open")
                                ),
                                aria_hidden: "true",
                            }
                        },
                        focus_key: BAR_FOCUS.achievements,
                        on_press: on_toggle_achievements,
                        class: "gdetail__stat-achievements",
                    }
                    Divider { vertical: true, tight: true, class: "gdetail__hltb-divider" }
                }
                // Play time, then How Long To Beat's main time (a game HLTB shows as "Solo", play styles combined or no
                // Main Story time: its Solo time). Never left out: it is the player's own time.
                Stat {
                    label: rsx! { FitText { full: play_label, short: play_label_short } },
                    value: rsx! { FitText { full: play_value, short: play_value_short } },
                    class: "gdetail__playtime",
                }
                // Steam's user reviews (percent positive), else IGDB's user rating out of 100 (a ROM game: Game Mag
                // Ratings' Final Score first): five stars filled in proportion (84 = 4.2 stars).
                Stat {
                    label: rsx! { "{rating_label}" },
                    focus_key: rating_opens.then(|| "detail:rating".to_string()),
                    on_press: (rating_opens && fit.up_to < 2).then_some(open_rating_site),
                    value: rating,
                    class: cx!("gdetail__hltb gdetail__rating", drop_class(2, fit.up_to)),
                }
                if players.is_some() {
                    PlayersStat { meta: meta.clone(), class: drop_class(1, fit.up_to) }
                }
                // How Long To Beat's Main + extras and Completionist are not shown: Play time already sets the player
                // against Main story.
            }
            div { class: "gdetail__bar-actions",
                IconButton {
                    icon: rsx! { Pencil {} },
                    aria_label: t.t("gameDetail.bar.editGame"),
                    shape: IconButtonShape::Square,
                    focus_key: BAR_FOCUS.edit.to_string(),
                    on_press: on_open_edit,
                }
                IconButton {
                    icon: rsx! { Gauge {} },
                    aria_label: t.t("gameDetail.bar.performancePanel"),
                    shape: IconButtonShape::Square,
                    focus_key: BAR_FOCUS.gauge.to_string(),
                    on_press: on_open_quick_panel,
                }
                if can_star {
                    IconButton {
                        icon: rsx! {
                            Heart { style: if favorite { "fill: currentColor;" } else { "fill: none;" } }
                        },
                        aria_label: if favorite {
                            t.t("gameDetail.bar.removeFavourite")
                        } else {
                            t.t("gameDetail.bar.addFavourite")
                        },
                        shape: IconButtonShape::Square,
                        focus_key: BAR_FOCUS.favorite.to_string(),
                        on_press: on_toggle_favorite,
                    }
                }
            }
        }
    }
}

/// The queue entry [`queue_paused_text`] describes: its kind, state and `from` are what the text reads (the original
/// passed those three alone).
fn paused_entry(game: &Game, from_host: bool, waiting: bool, from: String) -> InstallQueueEntry {
    InstallQueueEntry {
        game_id: game.id.clone(),
        title: game.title.clone(),
        kind: if from_host {
            InstallQueueEntryKind::HostRom
        } else {
            InstallQueueEntryKind::Store
        },
        source: game
            .source
            .as_str()
            .parse()
            .ok()
            .filter(|_| !from_host)
            .unwrap_or(InstallQueueEntrySource::Host),
        from,
        state: if waiting {
            InstallQueueEntryState::Waiting
        } else {
            InstallQueueEntryState::Active
        },
        added_at: String::new(),
        waiting_for: None,
        paused: Some(true),
    }
}

/// The split button of the Play slot.
#[derive(Props, Clone, PartialEq)]
struct PlaySplitButtonProps {
    /// 'Play', 'Running', 'Install', 'Retry', or Streaming's 'Stream', 'Download', 'Connecting…', 'Stop streaming'.
    label: String,
    /// What a screen reader says when it differs from the label (the busy stream button cancels).
    aria_label: Option<String>,
    /// Glyph before the label (the Install / Retry variants).
    icon: Option<Element>,
    /// A smaller second line under the label (Install's and Download's size: "45 GB"; Play's "Offline Mode").
    sub_label: Option<String>,
    /// The tooltip, when it is not the screen reader's label (Play with Offline Mode: why it starts as it does).
    hint: Option<String>,
    disabled: bool,
    running: bool,
    menu_open: bool,
    on_press: EventHandler<()>,
    play_ref: NodeRef,
    on_open_menu: EventHandler<NodeRef>,
}

/// 225x76u split button: the main part launches (or installs), the 52u chevron part opens the play menu.
#[component]
fn PlaySplitButton(props: PlaySplitButtonProps) -> Element {
    let PlaySplitButtonProps {
        label,
        aria_label,
        icon,
        sub_label,
        hint,
        disabled,
        running,
        menu_open,
        on_press,
        play_ref,
        on_open_menu,
    } = props;
    let main = use_focusable_control(FocusableControlOptions {
        focus_key: Some(BAR_FOCUS.play.to_string()),
        on_press: Some(on_press),
        disabled: Some(disabled),
        scroll: Some(false.into()),
        ..Default::default()
    });
    let title = hint.or_else(|| aria_label.clone());
    let name = aria_label.unwrap_or_else(|| label.clone());
    rsx! {
        div {
            "data-ref": "{play_ref}",
            class: cx!("gdetail__play", running.then_some("gdetail__play--running")),
            button {
                "data-ref": "{main.node}",
                r#type: "button",
                class: "gdetail__play-main",
                disabled,
                aria_label: "{name}",
                title,
                ..main.props,
                if let Some(icon) = icon {
                    span { class: "gdetail__play-icon", {icon} }
                }
                if let Some(sub_label) = some_text(sub_label) {
                    span { class: "gdetail__play-text",
                        span { "{label}" }
                        span { class: "gdetail__play-sub", "{sub_label}" }
                    }
                } else {
                    span { "{label}" }
                }
            }
            MenuChevron { menu_open, play_ref, on_open_menu }
        }
    }
}

/// A text with a full and a short form: the short one in a compact stats row (use_drop_to_fit).
#[component]
fn FitText(full: String, short: String) -> Element {
    if full == short {
        return rsx! { "{full}" };
    }
    rsx! {
        span { class: "fit-full", "{full}" }
        span { class: "fit-short", "{short}" }
    }
}

/// The 52u chevron segment of the split control: opens the play menu anchored to the whole control.
#[component]
fn MenuChevron(menu_open: bool, play_ref: NodeRef, on_open_menu: EventHandler<NodeRef>) -> Element {
    let t = use_t();
    let press = use_callback(move |_: ()| on_open_menu.call(play_ref));
    let control = use_focusable_control(FocusableControlOptions {
        focus_key: Some(BAR_FOCUS.play_menu.to_string()),
        on_press: Some(press),
        scroll: Some(false.into()),
        ..Default::default()
    });
    rsx! {
        button {
            "data-ref": "{control.node}",
            r#type: "button",
            class: "gdetail__play-chevron",
            aria_label: t.t("gameDetail.bar.moreOptions"),
            aria_haspopup: "menu",
            aria_expanded: "{menu_open}",
            ..control.props,
            ChevronDown { aria_hidden: "true" }
        }
    }
}

/// The tracked install in the Play button's place: a bar with the percent and "<done> / <total>" when the
/// store exposes numbers, an indeterminate shimmer with the tracker's message otherwise. Focusable under the
/// Play key (so focus stays put and B / X / the chevron keep working) but not activatable: the menu holds
/// Cancel tracking. When the confirming scan marks the game installed the parent swaps in the Play button.
#[component]
fn InstallProgressBlock(
    /// A tracked store install, or a host ROM's download shaped like one (lib/streaming.rs).
    install: ProgressView,
    menu_open: bool,
    play_ref: NodeRef,
    on_open_menu: EventHandler<NodeRef>,
) -> Element {
    let t = use_t();
    let control = use_focusable_control(FocusableControlOptions {
        focus_key: Some(BAR_FOCUS.play.to_string()),
        scroll: Some(false.into()),
        ..Default::default()
    });
    // PORT-NOTE: the original had its own copy of installPercent (progressPercent) for this narrower type; here both
    // read a ProgressView.
    let percent = install_percent(Some(&install));
    let stalled = install_stalled(Some(&install));
    let bytes = install
        .bytes_done
        .zip(install.bytes_total)
        .map(|(done, total)| {
            t.tv(
                "gameDetail.bar.bytesOf",
                translate_vars! { "done" => format_bytes(done), "total" => format_bytes(total) },
            )
        });
    let message = install
        .message
        .unwrap_or_else(|| t.t("gameDetail.bar.installing"));
    let headline = match percent {
        Some(percent) => format!("{}%", percent.round()),
        None => message.clone(),
    };
    // A stalled store install ("No progress from <Store>…") says so in place of the bytes.
    let detail = match percent {
        Some(_) if stalled => message.clone(),
        Some(_) => bytes.unwrap_or_else(|| message.clone()),
        None => bytes.unwrap_or_default(),
    };
    rsx! {
        div {
            "data-ref": "{play_ref}",
            class: cx!(
                "gdetail__play",
                "gdetail__play--progress",
                menu_open.then_some("gdetail__play--menu-open")
            ),
            div {
                "data-ref": "{control.node}",
                class: "gdetail__install",
                role: "progressbar",
                aria_label: "{message}",
                aria_valuenow: percent.map(|percent| percent.to_string()),
                aria_valuemin: "0",
                aria_valuemax: "100",
                aria_busy: "true",
                style: percent.map(|percent| format!("--p: {percent};")),
                ..control.props,
                div { class: "gdetail__install-text",
                    span { class: "gdetail__install-message", "{headline}" }
                    span { class: "gdetail__install-detail", "{detail}" }
                }
                span {
                    class: cx!(
                        "gdetail__install-bar",
                        percent.is_none().then_some("gdetail__install-bar--indeterminate")
                    ),
                    aria_hidden: "true",
                }
            }
            MenuChevron { menu_open, play_ref, on_open_menu }
        }
    }
}
