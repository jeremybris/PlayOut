//! The overlay's Friends tab: the port of overlay/FriendsTab.tsx.

use dioxus::prelude::*;
use playout_shared::friends::{friends_error_text, FriendPresence, FriendsErrorCode, SteamFriend};
use playout_shared::translate_vars;

use super::friends::{
    friend_sections, game_of, initial_of, last_online_text, presence_word, updated_text,
    FriendSections,
};
use super::friends_store::{use_friends_store, FRIENDS_STORE};
use crate::api::client::api;
use crate::assets::media_url;
use crate::components::button::Button;
use crate::cx;
use crate::dom::{self, ScrollLogicalPosition};
use crate::hooks::use_focusable_control::{use_focusable_control, FocusableControlOptions};
use crate::hooks::use_scroll_into_view::ScrollIntoViewOptions;
use crate::i18n::use_t;
use crate::icons::{MessageCircle, RefreshCw, UserX};
use crate::input::focus::set_focus;
use crate::lib::log::{create_log, Log};
use crate::react::{use_memo_with, use_mount};
use crate::rt;
use crate::state::ui::{ToastKind, UI_STORE};

const LOG: Log = create_log("overlay-friends");

/// Offline friends drawn per "Show more" (a list of 200+ stays light: most of it is never drawn).
pub const OFFLINE_PAGE: usize = 50;
/// How often "Updated n s ago" is redrawn.
const UPDATED_TICK_MS: u64 = 5000;

/// Friends tab (docs/home-overlay.md, "Friends"): the user's Steam friends, in a game first, then online, then
/// offline (folded away until asked for). Read when the tab opens and every 60 s while it stays open, never otherwise.
/// Each friend is one row: A opens Steam's own chat with them, after the overlay closes.
#[component]
pub fn FriendsTab() -> Element {
    let status = use_friends_store(|s| s.status.clone());
    let busy = use_friends_store(|s| s.busy);
    let t = use_t();
    use_mount(|| FRIENDS_STORE.watch());

    let sections = use_memo_with(status.clone(), |status| {
        friend_sections(
            status
                .as_ref()
                .map(|status| status.friends.as_slice())
                .unwrap_or_default(),
        )
    });
    let status = status.as_deref();
    let error = status.and_then(|status| status.error.as_ref());
    let listed = status.is_some_and(|status| !status.friends.is_empty());
    let updated = status
        .filter(|_| error.map(|error| error.code) != Some(FriendsErrorCode::NoCredentials))
        .map(|status| status.fetched_at);

    rsx! {
        div { class: "ov-friends-bar",
            if let Some(fetched_at) = updated {
                UpdatedLine { fetched_at }
            } else {
                span {}
            }
            Button {
                focus_key: "overlay:friends:refresh",
                icon: rsx! { RefreshCw {} },
                aria_disabled: busy.then_some(true),
                on_press: move |_: ()| {
                    if !busy {
                        rt::spawn_detached(FRIENDS_STORE.refresh(true));
                    }
                },
                if busy && status.is_some() {
                    {t.t("overlay.friends.refreshing")}
                } else {
                    {t.t("overlay.friends.refresh")}
                }
            }
        }
        if let Some(error) = error {
            div { class: "ov-note", role: "alert",
                UserX { class: "ov-note__icon" }
                span { class: "ov-note__text", {friends_error_text(error.code, &t)} }
            }
        }
        if status.is_none() {
            p { class: "ov-hint", {t.t("overlay.friends.loading")} }
        }
        if status.is_some() && error.is_none() && !listed {
            p { class: "ov-hint", {t.t("overlay.friends.none")} }
        }
        if let Some(status) = status.filter(|_| listed) {
            FriendList { sections, now: status.fetched_at }
        }
    }
}

/// "Updated 12 s ago", redrawn on its own so the list does not re-render with it. A fresh answer can be newer than the
/// last tick: updated_text reads that as "just now".
#[component]
fn UpdatedLine(fetched_at: i64) -> Element {
    // updated_text reads the language itself; subscribing re-renders the line when it changes.
    let _ = use_t();
    let mut now = use_signal(rt::date_now);
    use_mount(move || {
        let timer = rt::set_interval(UPDATED_TICK_MS, move || now.set(rt::date_now()));
        move || rt::clear_interval(timer)
    });
    rsx! {
        span { class: "ov-hint", {updated_text(fetched_at, now())} }
    }
}

/// Open Steam's own chat with a friend.
fn message(friend: SteamFriend, failed: String) {
    rt::spawn_detached(async move {
        if let Err(err) = api().message_steam_friend(&friend.steam_id).await {
            LOG.error(format_args!("messageSteamFriend failed: {err}"));
            UI_STORE.toast(&failed, Some(ToastKind::Error), None);
        }
    });
}

/// The three sections in one list, so a friend moving between them (starting a game) keeps their row and the focus.
/// `now`: when the list was read, for the offline friends' "Last online" times.
#[component]
pub fn FriendList(sections: FriendSections, now: i64) -> Element {
    let FriendSections {
        playing,
        online,
        offline,
    } = sections;
    // With nobody online the offline friends are the list: shown straight away.
    let mut show_offline = use_signal(|| false);
    let mut offline_shown = use_signal(|| OFFLINE_PAGE);
    let offline_open = show_offline() || playing.is_empty() && online.is_empty();
    let t = use_t();

    let on_message = use_callback({
        let t = t.clone();
        move |friend: SteamFriend| message(friend, t.t("overlay.friends.chatFailed"))
    });

    let head = |key: &str, title: String, count: usize| {
        rsx! {
            div { key: "head:{key}", class: "ov-group__head ov-friends__head",
                h3 { class: "ov-group__title", "{title}" }
                span { class: "ov-friends__count", "{count}" }
            }
        }
    };
    let row = |friend: &SteamFriend, detail: String| {
        rsx! {
            FriendRow {
                key: "{friend.steam_id}",
                friend: friend.clone(),
                detail,
                on_message,
            }
        }
    };

    let mut rows: Vec<Element> = Vec::new();
    if !playing.is_empty() {
        rows.push(head(
            "playing",
            t.t("overlay.friends.playing"),
            playing.len(),
        ));
        rows.extend(
            playing
                .iter()
                .map(|f| row(f, f.game.clone().unwrap_or_default())),
        );
    }
    if !online.is_empty() {
        rows.push(head("online", t.t("overlay.friends.online"), online.len()));
        rows.extend(online.iter().map(|f| row(f, presence_word(f.presence))));
    }
    if !offline.is_empty() {
        rows.push(head(
            "offline",
            t.t("overlay.friends.offline"),
            offline.len(),
        ));
        if offline_open {
            let shown = offline_shown();
            rows.extend(
                offline
                    .iter()
                    .take(shown)
                    .map(|f| row(f, last_online_text(f, now))),
            );
            let left = offline.len().saturating_sub(shown);
            if left > 0 {
                let next = offline.get(shown).cloned();
                let more_key = "more";
                rows.push(rsx! {
                    Button {
                        key: "{more_key}",
                        focus_key: "overlay:friends:more",
                        class: "ov-friends__more",
                        on_press: move |_: ()| {
                            offline_shown.with_mut(|n| *n += OFFLINE_PAGE);
                            focus_soon(next.as_ref());
                        },
                        {t.tv(
                            "overlay.friends.showMore",
                            translate_vars! { "count" => left.min(OFFLINE_PAGE) },
                        )}
                    }
                });
            }
        } else {
            let first = offline.first().cloned();
            let show_offline_key = "show-offline";
            rows.push(rsx! {
                Button {
                    key: "{show_offline_key}",
                    focus_key: "overlay:friends:offline",
                    class: "ov-friends__more",
                    on_press: move |_: ()| {
                        show_offline.set(true);
                        focus_soon(first.as_ref());
                    },
                    {t.tv(
                        "overlay.friends.showOffline",
                        translate_vars! { "count" => offline.len() },
                    )}
                }
            });
        }
    }

    rsx! {
        div { class: "ov-friends", role: "group", aria_label: t.t("overlay.friends.listLabel"),
            {rows.into_iter()}
        }
    }
}

fn row_key(friend: &SteamFriend) -> String {
    format!("overlay:friends:{}", friend.steam_id)
}

/// The button pressed to show more friends goes away (or moves below them): focus goes to the first friend it showed,
/// once that row has mounted, so the gamepad is never left without a focus.
fn focus_soon(friend: Option<&SteamFriend>) {
    if let Some(friend) = friend {
        let key = row_key(friend);
        // Never cancelled, as in the original.
        let _ = dom::request_animation_frame(move |_now| set_focus(&key));
    }
}

/// One friend: picture with a presence dot, name, what they play (or their status), and the Message hint.
#[component]
fn FriendRow(
    friend: SteamFriend,
    detail: String,
    on_message: EventHandler<SteamFriend>,
) -> Element {
    let press = use_callback({
        let friend = friend.clone();
        move |_: ()| on_message.call(friend.clone())
    });
    let control = use_focusable_control(FocusableControlOptions {
        focus_key: Some(row_key(&friend)),
        on_press: Some(press),
        scroll: Some(
            ScrollIntoViewOptions {
                inline: Some(ScrollLogicalPosition::Nearest),
                block: Some(ScrollLogicalPosition::Nearest),
                ..Default::default()
            }
            .into(),
        ),
        ..Default::default()
    });
    let t = use_t();
    let offline = friend.presence == FriendPresence::Offline;
    let kind = if offline {
        "offline"
    } else if game_of(&friend).is_some() {
        "playing"
    } else {
        "online"
    };
    let dim = matches!(
        friend.presence,
        FriendPresence::Away | FriendPresence::Snooze
    );
    let label = t.tv(
        "overlay.friends.row",
        translate_vars! { "name" => &friend.name, "detail" => &detail },
    );
    let avatar_url = friend.avatar_url.clone().unwrap_or_default();
    rsx! {
        button {
            "data-ref": "{control.node}",
            r#type: "button",
            class: "ov-friend ov-friend--{kind}",
            aria_label: "{label}",
            ..control.props,
            span { class: "ov-friend__avatar", aria_hidden: "true",
                // Keyed by the picture: another one starts without the old one's failure.
                for url in [avatar_url] {
                    Avatar { key: "{url}", url: url.clone(), name: friend.name.clone() }
                }
                if !offline {
                    span {
                        class: cx!(
                            "ov-friend__dot",
                            format!("ov-friend__dot--{kind}"),
                            dim.then_some("ov-friend__dot--dim")
                        ),
                    }
                }
            }
            span { class: "ov-friend__text",
                span { class: "ov-friend__name u-truncate", "{friend.name}" }
                span { class: "ov-friend__detail u-truncate", "{detail}" }
            }
            span { class: "ov-friend__action", aria_hidden: "true",
                MessageCircle {}
                {t.t("overlay.friends.message")}
            }
        }
    }
}

/// Steam's picture, or the name's first letter when there is none (`url` empty) or it does not load.
#[component]
fn Avatar(url: String, name: String) -> Element {
    let mut failed = use_signal(|| false);
    if url.is_empty() || failed() {
        return rsx! {
            span { class: "ov-friend__initial", {initial_of(&name)} }
        };
    }
    rsx! {
        img {
            src: media_url(&url),
            alt: "",
            loading: "lazy",
            decoding: "async",
            referrerpolicy: "no-referrer",
            onerror: move |_| failed.set(true),
        }
    }
}
