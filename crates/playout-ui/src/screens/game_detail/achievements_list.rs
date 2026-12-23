//! The game page's achievement list: the port of AchievementsList.tsx.

use std::cell::Cell;
use std::rc::Rc;

use dioxus::prelude::*;
use playout_shared::recomp_play::recomp_achievements_for;
use playout_shared::store_achievements::{store_achievements_source, StoreAchievementsSource};
use playout_shared::translate_vars;
use playout_shared::types::{
    AchievementsInfo, AchievementsInfoListItem, AchievementsProvider, Game,
    RetroAchievementsStatusState, SourceId,
};

use super::achievements_stat::{
    achievements_stat, is_host_rom, provider_link, AchievementsStatLabel,
};
use crate::api::client::api;
use crate::assets::media_url_opt;
use crate::components::button::Button;
use crate::components::spinner::Spinner;
use crate::cx;
use crate::dom::ScrollLogicalPosition;
use crate::hooks::use_action_handlers::use_action_handlers;
use crate::hooks::use_focusable_control::{use_focusable_control, FocusableControlOptions};
use crate::hooks::use_scroll_into_view::ScrollIntoViewOptions;
use crate::i18n::use_t;
use crate::icons::{ExternalLink, Lock, Settings as SettingsIcon, Trophy};
use crate::input::actions::{ActionHandler, ActionHandlers, ButtonAction};
use crate::input::focus::set_focus;
use crate::lib::format::{format_date, format_percent, DateStyle};
use crate::lib::log::{create_log, Log};
use crate::react::*;
use crate::rt;
use crate::state::retroachievements::{retro_signed_in, use_retro_achievements_status};
use crate::state::ui::{Modal, UI_STORE};
use crate::store::Shared;

const LOG: Log = create_log("achievements");

#[derive(Props, Clone, PartialEq)]
pub struct AchievementsListProps {
    pub game: Game,
    /// Focus key to return to when the list closes (the ACHIEVEMENTS stat).
    #[props(into)]
    pub return_focus_key: String,
    pub on_close: EventHandler<()>,
}

/// A list is compared by identity (`Shared`), as the effect that moves the focus compared the original's state.
#[derive(Clone, PartialEq)]
enum LoadState {
    Loading,
    Ready { info: Shared<AchievementsInfo> },
    Unavailable,
    Error { message: String },
}

/// The provider's name for the header and its link; `None` for a recompilation's own list.
fn provider_name(info: &AchievementsInfo) -> Option<&'static str> {
    match info.provider.unwrap_or(AchievementsProvider::Steam) {
        AchievementsProvider::Steam => Some("Steam"),
        AchievementsProvider::Retroachievements => Some("RetroAchievements"),
        AchievementsProvider::Gog => Some("GOG"),
        AchievementsProvider::Epic => Some("Epic Games"),
        AchievementsProvider::Recomp => None,
    }
}

/// A load result remembers which game it belongs to, so switching games shows "loading" without a reset effect.
/// (`state` is never `Loading`.)
#[derive(Clone, PartialEq)]
struct Loaded {
    game_id: String,
    state: LoadState,
}

/// Open Settings on a section.
fn open_settings(section: &str) {
    UI_STORE.open_modal(Modal::Settings {
        section: Some(section.to_string()),
    });
}

/// Achievement list that replaces the description block while expanded (design 6.8). Loads lazily from
/// api.get_achievements: Steam for store games, RetroAchievements for ROMs, the recompilation's own for a game Play
/// starts a recompilation of whose achievements PlayOut reads (gamerscore, unlock dates from its unlock file). A null
/// result points to the sign-in the game needs (Steam account or key; the RetroAchievements account in Settings >
/// Emulators; for a paired host's ROM too, since this PC's account reads it), for a GOG or Epic game to its store's
/// sign-in, or for a recompilation to playing it once. The header names the service the list came from, with a link to
/// its page. Rows are focusable so the gamepad can scroll the list; B collapses it.
#[component]
pub fn AchievementsList(props: AchievementsListProps) -> Element {
    let AchievementsListProps {
        game,
        return_focus_key,
        on_close,
    } = props;
    let t = use_t();
    // The recompilation's own achievements (the one Play starts), or RetroAchievements' for a ROM
    // (achievements_stat.rs).
    let is_rom = achievements_stat(&game).label == AchievementsStatLabel::Retro;
    let recomp = game.remote.is_none() && recomp_achievements_for(&game).is_some();
    // A rejected key counts as signed out: the fix is in Settings, not in the ROM.
    let retro_status = use_retro_achievements_status();
    let retro_ready = retro_signed_in(retro_status.as_ref());
    // A paired host's game: its list is the host's (its accounts), so this PC's sign-in would not help; except a
    // host's ROM file, which this PC's RetroAchievements account reads first.
    let host_game = game.remote.is_some();
    let host_rom_sign_in = is_host_rom(&game) && is_rom && !retro_ready;
    let store = if host_game {
        None
    } else {
        store_achievements_source(&game)
    };
    // The unavailable message offers a settings button when signing in would help.
    let settings_hint = !recomp
        && ((!host_game && game.source == SourceId::Steam)
            || (is_rom && !retro_ready && (!host_game || host_rom_sign_in)));
    let mut loaded = use_signal(|| None::<Loaded>);
    let state = loaded
        .read()
        .as_ref()
        .filter(|loaded| loaded.game_id == game.id)
        .map_or(LoadState::Loading, |loaded| loaded.state.clone());

    // Detached with a flag, not a cancelled task: a load whose list closed (or moved to another game) still runs to its
    // end and logs its failure; only its result is ignored.
    use_effect_with(game.id.clone(), move |game_id| {
        let game_id = game_id.clone();
        let cancelled = Rc::new(Cell::new(false));
        let cancel = cancelled.clone();
        rt::spawn_detached(async move {
            let state = match api().get_achievements(&game_id).await {
                Ok(Some(info)) => LoadState::Ready {
                    info: Shared::new(info),
                },
                Ok(None) => LoadState::Unavailable,
                Err(err) => {
                    LOG.error(format_args!("getAchievements failed: {err}"));
                    LoadState::Error {
                        message: err.to_string(),
                    }
                }
            };
            if !cancelled.get() {
                loaded.set(Some(Loaded { game_id, state }));
            }
        });
        move || cancel.set(true)
    });

    // Move focus into the list once rows exist; otherwise onto the hint button or back to the stat. Only a new load
    // result (or the hint button appearing or going) moves it: a status change while rows show must not.
    let hint_shown = state == LoadState::Unavailable && settings_hint;
    use_effect_with(
        (state.clone(), hint_shown, return_focus_key.clone()),
        |(state, hint_shown, return_focus_key)| {
            let target = match state {
                LoadState::Loading => return,
                LoadState::Ready { info } if !info.list.is_empty() => "detail:ach:0",
                _ if *hint_shown => "detail:ach:settings",
                _ => return_focus_key.as_str(),
            };
            set_focus(target);
        },
    );

    // Registered after the Modal's own back handler, so B collapses the list before it would close the panel.
    let on_back: ActionHandler = Rc::new(move |_action, _source| {
        on_close.call(());
        set_focus(&return_focus_key);
        true
    });
    use_action_handlers(
        ActionHandlers::from_iter([(ButtonAction::Back, on_back)]),
        None,
    );

    let info = match &state {
        LoadState::Ready { info } => Some(info.clone()),
        _ => None,
    };
    let counts = game.metadata.achievements.as_ref();
    let (unlocked, total) = match (&info, counts) {
        (Some(info), _) => (info.unlocked, info.total),
        (None, Some(counts)) => (counts.unlocked, counts.total),
        (None, None) => (0, 0),
    };
    let points = info
        .as_ref()
        .and_then(|info| info.points.clone())
        .filter(|points| points.total > 0);
    let gamerscore = info
        .as_ref()
        .is_some_and(|info| info.provider == Some(AchievementsProvider::Recomp));
    let provider = info.as_ref().and_then(|info| provider_name(info));
    let provider_url = info.as_ref().and_then(|info| provider_link(info));

    let title = t.t("gameDetail.achievements.title");
    let share = unlocked as f64 / total as f64 * 100.0;

    let body = match &state {
        LoadState::Loading => rsx! {
            Spinner {
                label: t.t("gameDetail.achievements.loading"),
                class: "gdetail__ach-status",
            }
        },
        LoadState::Error { message } => rsx! {
            p { class: "gdetail__ach-status gdetail__ach-status--error",
                {t.tv("gameDetail.achievements.loadFailed", translate_vars! { "message" => message })}
            }
        },
        LoadState::Unavailable => {
            let hint = if host_game && !host_rom_sign_in {
                let host = game
                    .remote
                    .as_ref()
                    .map(|remote| remote.host_name.as_str())
                    .filter(|host| !host.is_empty());
                let text = match host {
                    Some(host) => t.tv(
                        "gameDetail.achievements.hostNone",
                        translate_vars! { "host" => host },
                    ),
                    None => t.t("gameDetail.achievements.hostNoneUnknown"),
                };
                rsx! { p { "{text}" } }
            } else if recomp {
                rsx! { p { {t.t("gameDetail.achievements.recompPlayOnce")} } }
            } else if game.source == SourceId::Steam {
                rsx! {
                    p { {t.t("gameDetail.achievements.steamNone")} }
                    Button {
                        focus_key: "detail:ach:settings",
                        icon: rsx! { SettingsIcon {} },
                        on_press: move |_: ()| open_settings("metadata"),
                        {t.t("gameDetail.achievements.openMetadataSettings")}
                    }
                }
            } else if let Some(store) = store {
                let text = t.t(if store == StoreAchievementsSource::Epic {
                    "gameDetail.achievements.epicNone"
                } else {
                    "gameDetail.achievements.gogNone"
                });
                rsx! { p { "{text}" } }
            } else if is_rom && !retro_ready {
                let refused = retro_status.as_ref().filter(|status| {
                    matches!(
                        status.state,
                        RetroAchievementsStatusState::Invalid | RetroAchievementsStatusState::Error
                    )
                });
                let text = match refused {
                    Some(status) => {
                        let message = status
                            .message
                            .clone()
                            .unwrap_or_else(|| t.t("gameDetail.achievements.raNotSignedIn"));
                        t.tv(
                            "gameDetail.achievements.raCheckSettings",
                            translate_vars! { "message" => message },
                        )
                    }
                    None => t.t("gameDetail.achievements.raSignInHint"),
                };
                rsx! {
                    p { "{text}" }
                    Button {
                        focus_key: "detail:ach:settings",
                        icon: rsx! { SettingsIcon {} },
                        on_press: move |_: ()| open_settings("emulators"),
                        {t.t("gameDetail.achievements.raSignIn")}
                    }
                }
            } else if is_rom {
                rsx! { p { {t.t("gameDetail.achievements.raUnknownRom")} } }
            } else {
                rsx! { p { {t.t("gameDetail.achievements.noData")} } }
            };
            rsx! { div { class: "gdetail__ach-status", {hint} } }
        }
        LoadState::Ready { info } if info.list.is_empty() => {
            let text = if gamerscore && info.unlocked > 0 {
                t.tv(
                    "gameDetail.achievements.recompCountOnly",
                    translate_vars! { "count" => info.unlocked },
                )
            } else {
                t.t("gameDetail.achievements.noneInGame")
            };
            rsx! { p { class: "gdetail__ach-status", "{text}" } }
        }
        LoadState::Ready { info } => rsx! {
            ul { class: "gdetail__ach-list", role: "list",
                for (index, achievement) in info.list.iter().enumerate() {
                    AchievementRow {
                        key: "{achievement.id}",
                        index,
                        achievement: achievement.clone(),
                        gamerscore,
                    }
                }
            }
        },
    };

    rsx! {
        section { class: "gdetail__achievements", aria_label: "{title}",
            header { class: "gdetail__ach-header",
                Trophy { class: "gdetail__ach-trophy", aria_hidden: "true" }
                span { class: "gdetail__ach-title",
                    if is_rom { "RetroAchievements" } else { "{title}" }
                }
                if let Some(provider) = provider.filter(|_| !is_rom) {
                    span { class: "gdetail__ach-provider", "{provider}" }
                }
                if total > 0 {
                    span { class: "gdetail__ach-count u-tabular", "{unlocked}/{total}" }
                    span { class: "gdetail__ach-percent", {format_percent(Some(share))} }
                    if let Some(points) = points {
                        span { class: "gdetail__ach-points u-tabular",
                            {t.tv(
                                if gamerscore {
                                    "gameDetail.achievements.gamerscore"
                                } else {
                                    "gameDetail.achievements.points"
                                },
                                translate_vars! { "earned" => points.earned, "total" => points.total },
                            )}
                        }
                    }
                    span { class: "gdetail__ach-progress", aria_hidden: "true",
                        span {
                            class: "gdetail__ach-progress-fill",
                            width: "{share.min(100.0)}%",
                        }
                    }
                }
            }
            div { class: "gdetail__ach-body",
                {body}
                if let (Some(provider), Some(provider_url)) = (provider, provider_url) {
                    div { class: "gdetail__ach-link",
                        Button {
                            focus_key: "detail:ach:link",
                            icon: rsx! { ExternalLink {} },
                            on_press: move |_: ()| {
                                let provider_url = provider_url.clone();
                                rt::spawn_detached(async move {
                                    if let Err(err) = api().open_external(&provider_url).await {
                                        LOG.error(format_args!("openExternal failed: {err}"));
                                    }
                                });
                            },
                            {t.tv(
                                "gameDetail.achievements.openProvider",
                                translate_vars! { "provider" => provider },
                            )}
                        }
                    }
                }
            }
        }
    }
}

#[component]
fn AchievementRow(
    index: usize,
    achievement: AchievementsInfoListItem,
    /// Points are Xbox gamerscore ("25 G").
    gamerscore: bool,
) -> Element {
    let t = use_t();
    let control = use_focusable_control(FocusableControlOptions {
        focus_key: Some(format!("detail:ach:{index}")),
        scroll: Some(
            ScrollIntoViewOptions {
                inline: Some(ScrollLogicalPosition::Nearest),
                block: Some(ScrollLogicalPosition::Nearest),
                pointer: None,
            }
            .into(),
        ),
        ..Default::default()
    });
    let unlocked = achievement.unlocked;
    let hidden_locked = achievement.hidden == Some(true) && !unlocked;
    let icon = media_url_opt(achievement.icon.as_deref());
    let name = if hidden_locked {
        t.t("gameDetail.achievements.hidden")
    } else {
        achievement.name
    };
    let description = if hidden_locked {
        Some(t.t("gameDetail.achievements.hiddenHint"))
    } else {
        achievement.description.filter(|text| !text.is_empty())
    };
    let points = achievement.points.map(|points| {
        t.tv(
            if gamerscore {
                "gameDetail.achievements.gamerscorePts"
            } else {
                "gameDetail.achievements.pts"
            },
            translate_vars! { "points" => points },
        )
    });
    let when = if unlocked {
        let unlocked_at = achievement
            .unlocked_at
            .as_deref()
            .filter(|at| !at.is_empty());
        let mut when = match unlocked_at {
            Some(at) => t.tv(
                "gameDetail.achievements.unlockedOn",
                translate_vars! { "date" => format_date(Some(at), Some(DateStyle::Medium), None) },
            ),
            None => t.t("gameDetail.achievements.unlocked"),
        };
        if achievement.hardcore == Some(true) {
            when.push_str(" · ");
            when.push_str(&t.t("gameDetail.achievements.hardcore"));
        }
        when
    } else {
        t.t("gameDetail.achievements.locked")
    };
    rsx! {
        li {
            "data-ref": "{control.node}",
            class: cx!("gdetail__ach-row", (!unlocked).then_some("gdetail__ach-row--locked")),
            ..control.props,
            span { class: "gdetail__ach-icon", aria_hidden: "true",
                if let Some(icon) = icon {
                    img { src: "{icon}", alt: "", draggable: "false" }
                } else if unlocked {
                    Trophy {}
                } else {
                    Lock {}
                }
            }
            span { class: "gdetail__ach-text",
                span { class: "gdetail__ach-name", "{name}" }
                if let Some(description) = description {
                    span { class: "gdetail__ach-desc", "{description}" }
                }
            }
            span { class: "gdetail__ach-when",
                if let Some(points) = points {
                    span { class: "gdetail__ach-pts u-tabular", "{points}" }
                }
                "{when}"
            }
        }
    }
}
