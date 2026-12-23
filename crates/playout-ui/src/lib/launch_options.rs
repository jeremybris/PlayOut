// How the screens name and describe a game's launch options (playout_shared::launch_options): the chooser at Play, the
// Play menu's "Play: <option>" entries and the Edit sheet's Launch options section.

use std::sync::LazyLock;

use indexmap::IndexMap;
use playout_shared::launch_options::{
    file_name, file_stem, ResolvedLaunchOption, DEFAULT_OPTION_ID,
};
use playout_shared::translate_vars;
use playout_shared::types::{
    Game, GameLaunchUserData, LaunchOption, LaunchOptionSource, LaunchSpec, SourceId,
};
use regex::Regex;

use super::format::intl::{js_slice_to, js_trim};
use super::host::IS_ANDROID;
use super::library::display_title;
use super::platforms::store_name_of;
use crate::i18n::T;

fn is_galaxy(option: &ResolvedLaunchOption) -> bool {
    static GALAXY: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)(^|[\\/])galaxyclient\.exe$").expect("static regex"));
    matches!(&option.spec, LaunchSpec::Exec { file, .. } if GALAXY.is_match(file))
}

/// The option's name as shown: the user's or the store's, else one made from how it starts.
pub fn option_label(game: &Game, option: &ResolvedLaunchOption, t: &T) -> String {
    let name = option.name.as_deref().filter(|name| !name.is_empty());
    if option.id == DEFAULT_OPTION_ID && is_galaxy(option) {
        return match name {
            Some(name) => t.tv(
                "gameDetail.launchChooser.galaxyName",
                translate_vars! { "name" => name },
            ),
            None => "GOG Galaxy".to_string(),
        };
    }
    if let Some(name) = name.filter(|name| !js_trim(name).is_empty()) {
        return name.to_string();
    }
    match &option.spec {
        LaunchSpec::Exec { file, .. } => file_stem(file),
        LaunchSpec::Uri { .. } => store_name_of(game.source).unwrap_or_else(|| display_title(game)),
        LaunchSpec::Uwp { .. } | LaunchSpec::Emulator { .. } => display_title(game),
    }
}

/// One line under the option: the program it runs, or how it starts (through a store client, a Store app).
pub fn option_description(game: &Game, option: &ResolvedLaunchOption, t: &T) -> String {
    let via_store = |store: &str| {
        t.tv(
            "gameDetail.launchChooser.viaStore",
            translate_vars! { "store" => store },
        )
    };
    if is_galaxy(option) {
        return via_store("GOG Galaxy");
    }
    match &option.spec {
        LaunchSpec::Exec { file, .. } => file_name(file),
        LaunchSpec::Uwp { .. } => {
            match option.exe_path.as_deref().filter(|path| !path.is_empty()) {
                Some(path) => file_name(path),
                None => t.t("gameDetail.launchChooser.app"),
            }
        }
        LaunchSpec::Uri { .. } => {
            store_name_of(game.source).map_or_else(String::new, |store| via_store(&store))
        }
        LaunchSpec::Emulator { .. } => String::new(),
    }
}

/// The source chip of the Edit sheet ("From GOG", "Found in the game folder", "Added by you").
pub fn option_source_label(game: &Game, option: &ResolvedLaunchOption, t: &T) -> String {
    match option.source {
        LaunchOptionSource::User => t.t("gameDetail.edit.launch.source.user"),
        LaunchOptionSource::Scan => t.t("gameDetail.edit.launch.source.scan"),
        _ => t.tv(
            "gameDetail.edit.launch.source.store",
            translate_vars! {
                "store" => store_name_of(game.source).unwrap_or_else(|| "PC".to_string())
            },
        ),
    }
}

/// The section is shown for PC games of this PC (not ROMs, emulator games, a host's game, or on Android).
pub fn shows_launch_options(game: &Game) -> bool {
    !IS_ANDROID
        && game.remote.is_none()
        && game.source != SourceId::Rom
        && !matches!(game.launch, LaunchSpec::Emulator { .. })
}

// What a save accepts (the core's user launch schema): a name, at most 50 arguments of 500 characters, 2000 for a line.
const MAX_NAME: usize = 80;
const MAX_ARGS: usize = 50;
const MAX_ARG: usize = 500;
const MAX_ARGS_TEXT: usize = 2000;

/// A program the user added, made savable: a blank name (the field may be emptied while typing) becomes the exe's
/// name, and arguments past the limits are cut, so one field never makes the whole Edit sheet fail to save.
fn tidy_added(option: &LaunchOption) -> LaunchOption {
    let mut out = option.clone();
    let mut stem = String::new();
    if let LaunchSpec::Exec { file, args, .. } = &mut out.spec {
        stem = file_stem(file);
        args.truncate(MAX_ARGS);
        for arg in args {
            arg.truncate(js_slice_to(arg, MAX_ARG).len());
        }
    }
    let typed = js_slice_to(js_trim(&option.name), MAX_NAME);
    out.name = [typed, js_slice_to(&stem, MAX_NAME), "Program"]
        .into_iter()
        .find(|name| !name.is_empty())
        .unwrap_or_default()
        .to_string();
    out
}

/// The draft with empty lists and maps dropped and every value made savable (what is saved).
pub fn tidy_launch_draft(draft: &GameLaunchUserData) -> GameLaunchUserData {
    fn filled(list: &Option<Vec<String>>) -> Option<Vec<String>> {
        list.clone().filter(|list| !list.is_empty())
    }
    // The entries with a text, the text cut to `max`.
    fn texts(
        map: &Option<IndexMap<String, String>>,
        max: usize,
    ) -> Option<IndexMap<String, String>> {
        let kept: IndexMap<String, String> = map
            .iter()
            .flatten()
            .filter(|(_, v)| !js_trim(v).is_empty())
            .map(|(k, v)| (k.clone(), js_slice_to(v, max).to_string()))
            .collect();
        (!kept.is_empty()).then_some(kept)
    }
    GameLaunchUserData {
        added: draft
            .added
            .as_ref()
            .filter(|added| !added.is_empty())
            .map(|added| added.iter().map(tidy_added).collect()),
        hidden: filled(&draft.hidden),
        offered: filled(&draft.offered),
        order: filled(&draft.order),
        names: texts(&draft.names, usize::MAX),
        args: texts(&draft.args, MAX_ARGS_TEXT),
        default_id: draft.default_id.clone().filter(|id| !id.is_empty()),
        always_ask: draft.always_ask.filter(|on| *on),
        steam_dialog: draft.steam_dialog.filter(|on| *on),
        // The core's schema takes no field it does not know; it keeps the stored ones (GameUserDataPatch::apply_to).
        unknown: Default::default(),
    }
}
