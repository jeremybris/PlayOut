//! Starting a game from the renderer. [`press_play`] is the one entry point every Play goes through (the game page's
//! Play button, A on it, Start / UP, the Play menu): a game with more than one way to start and no remembered choice
//! first shows the launch chooser (components/launch_chooser.rs). Any future place that starts games (a library quick
//! play, the Home overlay) must call press_play too. See ARCHITECTURE.md §4.5 "Launch options". The port of
//! state/launch.ts.

use std::future::Future;

use playout_shared::api::LaunchGameOptions;
use playout_shared::launch_options::{needs_chooser, resolve_launch_options, DEFAULT_OPTION_ID};
use playout_shared::translate_vars;
use playout_shared::types::Game;

use super::ui::{Modal, ToastKind, UI_STORE};
use crate::api::client::api;
use crate::i18n::{tv, LANGUAGE_STORE};
use crate::lib::launch_options::option_label;
use crate::lib::library::display_title;
use crate::lib::log::{create_log, Log};
use crate::rt;

const LOG: Log = create_log("launch");

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaunchChoice {
    pub emulator_id: Option<String>,
    pub launch_option_id: Option<String>,
}

impl LaunchChoice {
    /// The choice without its empty ids, which count as none.
    fn given(self) -> Self {
        Self {
            emulator_id: self.emulator_id.filter(|id| !id.is_empty()),
            launch_option_id: self.launch_option_id.filter(|id| !id.is_empty()),
        }
    }
}

/// Start the game now (no chooser): the toast, the launch, and a toast when the call itself fails.
///
/// PORT-NOTE: not an `async fn`, so that the first toast shows at once, as it did when the promise was made; the
/// returned future is the launch.
pub fn start_launch(
    game: &Game,
    choice: Option<LaunchChoice>,
) -> impl Future<Output = ()> + 'static {
    let choice = choice.unwrap_or_default().given();
    let title = display_title(game);
    let option = choice
        .launch_option_id
        .as_deref()
        .filter(|id| *id != DEFAULT_OPTION_ID)
        .and_then(|id| {
            resolve_launch_options(game)
                .into_iter()
                .find(|option| option.id == id)
        });
    let text = match &option {
        Some(option) => tv(
            "gameDetail.toasts.launchingOption",
            translate_vars! {
                "title" => title.clone(),
                "option" => option_label(game, option, &LANGUAGE_STORE.get_state().t),
            },
        ),
        None => tv(
            "gameDetail.toasts.launching",
            translate_vars! { "title" => title.clone() },
        ),
    };
    UI_STORE.toast(&text, None, None);
    let options = (choice != LaunchChoice::default()).then_some(LaunchGameOptions {
        emulator_id: choice.emulator_id,
        launch_option_id: choice.launch_option_id,
    });
    let game_id = game.id.clone();
    async move {
        match api().launch_game(&game_id, options).await {
            Ok(result) => {
                // A failed launch also arrives as a 'launch:error' event, which App turns into the dialog.
                if !result.ok {
                    LOG.warn(format_args!(
                        "launch of {game_id} failed: {:?}",
                        result.error
                    ));
                }
            }
            Err(err) => {
                LOG.error(format_args!("launchGame failed: {err}"));
                UI_STORE.toast(
                    &tv(
                        "gameDetail.toasts.launchFailed",
                        translate_vars! { "title" => title },
                    ),
                    Some(ToastKind::Error),
                    None,
                );
            }
        }
    }
}

/// Play: the launch chooser when the game asks which way to start it, else the launch itself.
pub fn press_play(game: &Game, choice: Option<LaunchChoice>) {
    let choice = choice.unwrap_or_default().given();
    if choice == LaunchChoice::default() && needs_chooser(game) {
        UI_STORE.open_modal(Modal::LaunchChooser {
            game_id: game.id.clone(),
        });
        return;
    }
    rt::spawn_detached(start_launch(game, Some(choice)));
}
