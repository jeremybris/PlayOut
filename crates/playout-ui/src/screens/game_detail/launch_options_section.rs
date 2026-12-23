//! The Edit sheet's "Launch options" section (shared launch_options): which way Play starts the game (ask every time,
//! or a remembered option), the game's options (the store's, the folder's and the user's own) with their names,
//! arguments, order and visibility, programs the user adds, and for Steam games Steam's own launch menu. Everything is
//! a draft of `user.launch` saved with the sheet; "Find programs in the game folder" applies at once. Store and folder
//! entries are never edited destructively: they can be renamed, given arguments, hidden or reordered, not changed. The
//! port of LaunchOptionsSection.tsx.

use std::cell::Cell;
use std::rc::Rc;

use dioxus::prelude::*;
use indexmap::IndexMap;
use playout_shared::api::{ChooseFileOptions, FileFilter};
use playout_shared::launch_options::{
    dir_of, file_stem, join_args, play_choices, resolve_launch_options, tokenize_args,
    ResolvedLaunchOption, DEFAULT_OPTION_ID,
};
use playout_shared::translate_vars;
use playout_shared::types::{
    Game, GameLaunchUserData, LaunchOption, LaunchOptionSource, LaunchSpec, SourceId,
};
use uuid::Uuid;

use crate::api::client::api;
use crate::components::button::{Button, ButtonVariant};
use crate::components::chip::Chip;
use crate::components::menu_item::{Menu, MenuItem};
use crate::components::select_field::{SelectField, SelectOption};
use crate::components::text_field::TextField;
use crate::components::toggle::Toggle;
use crate::i18n::{use_t, T};
use crate::icons::{ArrowDown, ArrowUp, FolderOpen, Play, Plus, Search, Trash2, Wrench};
use crate::input::focus::set_focus;
use crate::lib::format::intl::js_slice_to;
use crate::lib::launch_options::{option_label, option_source_label};
use crate::lib::log::{create_log, Log};
use crate::react::{use_effect_every_render, use_ref};
use crate::rt;
use crate::state::library::LIBRARY_STORE;
use crate::state::ui::{ToastKind, UI_STORE};

use super::game_edit_sheet::use_alive;

const LOG: Log = create_log("launch-options");

/// The longest name an option can be given.
const MAX_NAME: usize = 80;
/// The "On Play" value that asks at every Play.
const ASK: &str = "ask";

fn without(list: &Option<Vec<String>>, item: &str) -> Vec<String> {
    list.iter()
        .flatten()
        .filter(|x| *x != item)
        .cloned()
        .collect()
}

/// `[...without(list, item), item]`.
fn with_last(list: &Option<Vec<String>>, item: &str) -> Vec<String> {
    let mut next = without(list, item);
    next.push(item.to_string());
    next
}

fn without_key(map: &Option<IndexMap<String, String>>, key: &str) -> IndexMap<String, String> {
    let mut next = map.clone().unwrap_or_default();
    next.shift_remove(key);
    next
}

/// `{ ...(map ?? {}), [key]: value }`.
fn with_key(
    map: &Option<IndexMap<String, String>>,
    key: &str,
    value: String,
) -> IndexMap<String, String> {
    let mut next = map.clone().unwrap_or_default();
    next.insert(key.to_string(), value);
    next
}

/// What the section's handlers work with, as of the render that made them.
#[derive(Clone)]
struct Section {
    game: Game,
    draft: GameLaunchUserData,
    on_draft: EventHandler<GameLaunchUserData>,
    args: String,
    on_args: EventHandler<String>,
    focus_key: Callback<String, String>,
    on_game: EventHandler<Game>,
    /// The ids of the options, in the order shown.
    ids: Vec<String>,
    t: T,
    alive: Rc<Cell<bool>>,
    editing_id: Signal<Option<String>>,
    arg_text: Signal<String>,
    busy: Signal<bool>,
    /// Focus follows the switch between the list and an option's editor.
    focus_next: CopyValue<Option<String>>,
}

impl Section {
    fn fk(&self, name: &str) -> String {
        self.focus_key.call(format!("launch:{name}"))
    }

    fn set_focus_next(&self, name: &str) {
        let mut focus_next = self.focus_next;
        focus_next.set(Some(self.fk(name)));
    }

    fn edit(&self, id: Option<String>) {
        let mut editing_id = self.editing_id;
        editing_id.set(id);
    }

    fn set_arg_text(&self, text: String) {
        let mut arg_text = self.arg_text;
        arg_text.set(text);
    }

    /// Once its pick is done the section may be gone: React ignored the write then.
    fn set_busy(&self, on: bool) {
        let mut busy = self.busy;
        if self.alive.get() {
            busy.set(on);
        }
    }

    fn open(&self, option: &ResolvedLaunchOption) {
        self.edit(Some(option.id.clone()));
        self.set_arg_text(if option.id == DEFAULT_OPTION_ID {
            self.args.clone()
        } else {
            match (&option.source, &option.spec) {
                (LaunchOptionSource::User, LaunchSpec::Exec { args, .. }) => join_args(args),
                _ => self
                    .draft
                    .args
                    .as_ref()
                    .and_then(|args| args.get(&option.id))
                    .cloned()
                    .unwrap_or_default(),
            }
        });
        self.set_focus_next("edit:name");
    }

    fn close(&self) {
        let id = self.editing_id.peek().clone();
        self.edit(None);
        if let Some(id) = id.filter(|id| !id.is_empty()) {
            self.set_focus_next(&format!("opt:{id}"));
        }
    }

    /// A copy of the draft, changed.
    fn change(&self, change: impl FnOnce(&mut GameLaunchUserData)) {
        let mut next = self.draft.clone();
        change(&mut next);
        self.on_draft.call(next);
    }

    fn update_added(&self, id: &str, change: impl Fn(&mut LaunchOption)) {
        self.change(|draft| {
            draft
                .added
                .get_or_insert_with(Vec::new)
                .iter_mut()
                .filter(|option| option.id == id)
                .for_each(change)
        });
    }

    /// Swap an option with its neighbour `by` places away.
    fn move_by(&self, id: &str, by: isize) {
        let mut ids = self.ids.clone();
        let Some(i) = ids.iter().position(|other| other == id) else {
            return;
        };
        let Some(j) = i.checked_add_signed(by).filter(|j| *j < ids.len()) else {
            return;
        };
        ids.swap(i, j);
        self.change(|draft| draft.order = Some(ids));
    }

    fn remove(&self, id: &str) {
        self.change(|draft| {
            draft
                .added
                .get_or_insert_with(Vec::new)
                .retain(|option| option.id != id);
            draft.order = Some(without(&draft.order, id));
            draft.names = Some(without_key(&draft.names, id));
            draft.args = Some(without_key(&draft.args, id));
            if draft.default_id.as_deref() == Some(id) {
                draft.default_id = None;
            }
        });
        self.edit(None);
        self.set_focus_next("add");
    }

    /// Let the user pick a program, starting in `folder`; `None` when nothing was picked (or the section is gone).
    async fn choose_program(&self, folder: Option<String>) -> Option<String> {
        let options = ChooseFileOptions {
            title: Some(self.t.t("gameDetail.edit.launch.chooseProgram")),
            filters: Some(vec![FileFilter {
                name: self.t.t("gameDetail.edit.launch.programsFilter"),
                extensions: vec!["exe".to_string()],
            }]),
            default_path: folder,
        };
        match api().choose_file(Some(options)).await {
            Ok(file) => file.filter(|file| !file.is_empty() && self.alive.get()),
            Err(err) => {
                LOG.error(format_args!("chooseFile failed: {err}"));
                None
            }
        }
    }

    fn add_program(&self) {
        self.set_busy(true);
        let section = self.clone();
        rt::spawn_detached(async move {
            let folder = section
                .game
                .install_dir
                .clone()
                .filter(|dir| !dir.is_empty());
            if let Some(file) = section.choose_program(folder).await {
                let stem = file_stem(&file);
                let name = js_slice_to(&stem, MAX_NAME);
                let option = LaunchOption {
                    id: format!("user:{}", Uuid::new_v4()),
                    name: if name.is_empty() {
                        file.clone()
                    } else {
                        name.to_string()
                    },
                    spec: LaunchSpec::Exec {
                        args: Vec::new(),
                        cwd: Some(dir_of(&file)),
                        file,
                    },
                    is_play: true,
                    source: LaunchOptionSource::User,
                    exe_path: None,
                    suggested: None,
                };
                let id = option.id.clone();
                section.change(|draft| draft.added.get_or_insert_with(Vec::new).push(option));
                section.edit(Some(id));
                section.set_arg_text(String::new());
                section.set_focus_next("edit:name");
            }
            section.set_busy(false);
        });
    }

    fn find_programs(&self) {
        self.set_busy(true);
        let section = self.clone();
        rt::spawn_detached(async move {
            let t = &section.t;
            match api().find_launch_programs(&section.game.id).await {
                Ok(updated) => {
                    let count = updated
                        .launch_options
                        .iter()
                        .flatten()
                        .filter(|option| option.source == LaunchOptionSource::Scan)
                        .count();
                    if section.alive.get() {
                        section.on_game.call(updated);
                    } else {
                        // PORT-NOTE: the sheet closed meanwhile, and its handler with it. What that handler does
                        // besides its own state is this (a host's game never shows this section).
                        LIBRARY_STORE.apply_game(updated);
                    }
                    UI_STORE.toast(
                        &t.tv(
                            "gameDetail.edit.launch.found",
                            translate_vars! { "count" => count },
                        ),
                        Some(ToastKind::Success),
                        None,
                    );
                }
                Err(err) => {
                    LOG.error(format_args!("findLaunchPrograms failed: {err}"));
                    UI_STORE.toast(
                        &t.t("gameDetail.edit.launch.findFailed"),
                        Some(ToastKind::Error),
                        None,
                    );
                }
            }
            section.set_busy(false);
        });
    }

    /// Another program for an entry the user added; it then starts in that program's folder.
    fn change_program(&self, id: &str, current: &str) {
        self.set_busy(true);
        let section = self.clone();
        let id = id.to_string();
        let folder = dir_of(current);
        rt::spawn_detached(async move {
            if let Some(picked) = section.choose_program(Some(folder)).await {
                section.update_added(&id, |option| {
                    if let LaunchSpec::Exec { file, cwd, .. } = &mut option.spec {
                        *cwd = Some(dir_of(&picked));
                        file.clone_from(&picked);
                    }
                });
            }
            section.set_busy(false);
        });
    }

    /// Another folder for an entry the user added to start in.
    fn change_start_folder(&self, id: &str) {
        self.set_busy(true);
        let section = self.clone();
        let id = id.to_string();
        let title = self.t.t("gameDetail.edit.launch.startIn");
        rt::spawn_detached(async move {
            match api().choose_folder(Some(&title)).await {
                Ok(dir) => {
                    if let Some(dir) = dir.filter(|dir| !dir.is_empty() && section.alive.get()) {
                        section.update_added(&id, |option| {
                            if let LaunchSpec::Exec { cwd, .. } = &mut option.spec {
                                *cwd = Some(dir.clone());
                            }
                        });
                    }
                }
                Err(err) => LOG.error(format_args!("chooseFolder failed: {err}")),
            }
            section.set_busy(false);
        });
    }
}

#[component]
pub fn LaunchOptionsSection(
    game: Game,
    draft: GameLaunchUserData,
    on_draft: EventHandler<GameLaunchUserData>,
    /// The default entry's arguments (user.extra_args, the sheet's own field).
    args: String,
    on_args: EventHandler<String>,
    focus_key: Callback<String, String>,
    /// The game after "Find programs in the game folder" (applied at once).
    on_game: EventHandler<Game>,
) -> Element {
    let t = use_t();
    let editing_id = use_signal(|| None::<String>);
    let arg_text = use_signal(String::new);
    let busy = use_signal(|| false);
    let mut focus_next = use_ref(|| None::<String>);
    let alive = use_alive();

    let mut draft_game = game.clone();
    draft_game.user.launch = Some(draft.clone());
    let options = resolve_launch_options(&draft_game);
    let choices = play_choices(&draft_game);

    use_effect_every_render(move || {
        let next = focus_next.write().take();
        if let Some(key) = next.filter(|key| !key.is_empty()) {
            set_focus(&key);
        }
    });

    let section = Section {
        game,
        draft,
        on_draft,
        args,
        on_args,
        focus_key,
        on_game,
        ids: options.iter().map(|option| option.id.clone()).collect(),
        t: t.clone(),
        alive,
        editing_id,
        arg_text,
        busy,
        focus_next,
    };
    let fk = |name: &str| section.fk(name);
    let busy = busy();

    let editing = editing_id()
        .filter(|id| !id.is_empty())
        .and_then(|id| options.iter().position(|option| option.id == id));
    if let Some(position) = editing {
        return editor(
            &section,
            &draft_game,
            &options[position],
            position,
            options.len(),
            busy,
        );
    }

    let draft = &section.draft;
    let steam_toggle = (section.game.source == SourceId::Steam).then(|| {
        let section = section.clone();
        rsx! {
            Toggle {
                focus_key: fk("steamDialog"),
                label: t.t("gameDetail.edit.launch.steamDialog"),
                description: t.t("gameDetail.edit.launch.steamDialogDescription"),
                checked: draft.steam_dialog == Some(true),
                on_change: move |on: bool| {
                    section.change(|draft| draft.steam_dialog = on.then_some(true));
                },
            }
        }
    });
    let on_play = (choices.len() >= 2).then(|| {
        let ask_value = draft
            .default_id
            .clone()
            .filter(|id| {
                !id.is_empty()
                    && draft.always_ask != Some(true)
                    && choices.iter().any(|choice| choice.id == *id)
            })
            .unwrap_or_else(|| ASK.to_string());
        let mut picks = vec![SelectOption::new(
            ASK.to_string(),
            t.t("gameDetail.edit.launch.askEveryTime"),
        )];
        picks.extend(choices.iter().map(|choice| {
            SelectOption::new(
                choice.id.clone(),
                t.tv(
                    "gameDetail.edit.launch.startOption",
                    translate_vars! { "option" => option_label(&draft_game, choice, &t) },
                ),
            )
        }));
        let section = section.clone();
        rsx! {
            SelectField {
                focus_key: fk("onPlay"),
                label: t.t("gameDetail.edit.launch.onPlay"),
                value: ask_value,
                options: picks,
                on_change: move |value: String| {
                    section
                        .change(|draft| {
                            if value == ASK {
                                draft.default_id = None;
                                draft.always_ask = Some(true);
                            } else {
                                draft.default_id = Some(value);
                                draft.always_ask = None;
                            }
                        });
                },
            }
        }
    });
    let rows = options.iter().map(|option| {
        let source = option_source_label(&draft_game, option, &t);
        let tool = (!option.is_play).then(|| t.t("gameDetail.edit.launch.tool"));
        let hidden = option.hidden.then(|| t.t("gameDetail.edit.launch.hidden"));
        let section = section.clone();
        let opened = option.clone();
        let icon = if option.is_play {
            rsx! { Play {} }
        } else {
            rsx! { Wrench {} }
        };
        rsx! {
            MenuItem {
                key: "{option.id}",
                focus_key: fk(&format!("opt:{}", option.id)),
                icon,
                label: option_label(&draft_game, option, &t),
                class: option.hidden.then(|| "control--disabled".to_string()),
                trailing: rsx! {
                    Chip { "{source}" }
                    if let Some(tool) = tool {
                        Chip { "{tool}" }
                    }
                    if let Some(hidden) = hidden {
                        Chip { "{hidden}" }
                    }
                },
                on_press: move |_: ()| section.open(&opened),
            }
        }
    });
    let add = {
        let section = section.clone();
        move |_: ()| section.add_program()
    };
    let find = (section.game.source == SourceId::Manual && section.game.installed).then(|| {
        let section = section.clone();
        rsx! {
            Button {
                focus_key: fk("find"),
                icon: rsx! { Search {} },
                disabled: busy,
                on_press: move |_: ()| section.find_programs(),
                {t.t("gameDetail.edit.launch.find")}
            }
        }
    });

    rsx! {
        div { class: "gsheet__section",
            div { class: "gsheet__title", {t.t("gameDetail.edit.sections.launch")} }
            {steam_toggle}
            {on_play}
            Menu { aria_label: t.t("gameDetail.edit.sections.launch"), {rows} }
            div { class: "gsheet__media-actions",
                Button {
                    focus_key: fk("add"),
                    icon: rsx! { Plus {} },
                    disabled: busy,
                    on_press: add,
                    {t.t("gameDetail.edit.launch.add")}
                }
                {find}
            }
        }
    }
}

/// The section while one option is edited, `position` of `count` in the list.
fn editor(
    section: &Section,
    draft_game: &Game,
    editing: &ResolvedLaunchOption,
    position: usize,
    count: usize,
    busy: bool,
) -> Element {
    let t = &section.t;
    let draft = &section.draft;
    let fk = |name: &str| section.fk(name);
    let id = editing.id.clone();
    let is_default = id == DEFAULT_OPTION_ID;
    let is_user = editing.source == LaunchOptionSource::User;
    let user_entry = draft
        .added
        .iter()
        .flatten()
        .find(|option| is_user && option.id == id);

    let name = if is_user {
        user_entry.map(|entry| entry.name.clone())
    } else {
        draft
            .names
            .as_ref()
            .and_then(|names| names.get(&id))
            .cloned()
    }
    .unwrap_or_default();
    let name_placeholder = (!is_user).then(|| {
        editing.name.clone().unwrap_or_else(|| {
            let unnamed = ResolvedLaunchOption {
                name: None,
                ..editing.clone()
            };
            option_label(&section.game, &unnamed, t)
        })
    });
    let on_name = {
        let (section, id) = (section.clone(), id.clone());
        move |value: String| {
            let name = js_slice_to(&value, MAX_NAME).to_string();
            if is_user {
                // May be emptied while typing: a blank name is saved as the exe's name (tidy_launch_draft).
                section.update_added(&id, |option| option.name.clone_from(&name));
            } else {
                section.change(|draft| draft.names = Some(with_key(&draft.names, &id, name)));
            }
        }
    };
    let args_field = matches!(editing.spec, LaunchSpec::Exec { .. }).then(|| {
        let (section, id) = (section.clone(), id.clone());
        rsx! {
            TextField {
                focus_key: fk("edit:args"),
                label: t.t("gameDetail.edit.launch.args"),
                value: (section.arg_text)(),
                placeholder: t.t("gameDetail.edit.settings.argsPlaceholder"),
                on_change: move |value: String| {
                    section.set_arg_text(value.clone());
                    if is_default {
                        section.on_args.call(value);
                    } else if is_user {
                        section
                            .update_added(
                                &id,
                                |option| {
                                    if let LaunchSpec::Exec { args, .. } = &mut option.spec {
                                        *args = tokenize_args(&value);
                                    }
                                },
                            );
                    } else {
                        section
                            .change(|draft| draft.args = Some(with_key(&draft.args, &id, value)));
                    }
                },
                clearable: true,
                class: "gsheet__field",
            }
        }
    });
    let on_move = |by: isize| {
        let (section, id) = (section.clone(), id.clone());
        move |_: ()| section.move_by(&id, by)
    };
    let set_default = editing.offered.then(|| {
        let (section, id) = (section.clone(), id.clone());
        rsx! {
            Button {
                focus_key: fk("edit:default"),
                icon: rsx! { Play {} },
                disabled: draft.default_id.as_deref() == Some(id.as_str()) && draft.always_ask != Some(true),
                on_press: move |_: ()| {
                    section
                        .change(|draft| {
                            draft.default_id = Some(id.clone());
                            draft.always_ask = None;
                        });
                },
                {t.t("gameDetail.edit.launch.setDefault")}
            }
        }
    });
    let hide = (!is_default && !is_user).then(|| {
        let (section, id) = (section.clone(), id.clone());
        rsx! {
            Toggle {
                focus_key: fk("edit:hidden"),
                label: t.t("gameDetail.edit.launch.hide"),
                checked: editing.hidden,
                on_change: move |hide: bool| {
                    section
                        .change(|draft| {
                            draft.hidden = Some(
                                if hide {
                                    with_last(&draft.hidden, &id)
                                } else {
                                    without(&draft.hidden, &id)
                                },
                            );
                            if hide && draft.default_id.as_ref() == Some(&id) {
                                draft.default_id = None;
                            }
                        });
                },
            }
        }
    });
    let offer = (editing.suggested && editing.is_play).then(|| {
        let (section, id) = (section.clone(), id.clone());
        rsx! {
            Toggle {
                focus_key: fk("edit:offer"),
                label: t.t("gameDetail.edit.launch.offer"),
                checked: draft.offered.iter().flatten().any(|offered| *offered == id),
                on_change: move |on: bool| {
                    section
                        .change(|draft| {
                            draft.offered = Some(
                                if on {
                                    with_last(&draft.offered, &id)
                                } else {
                                    without(&draft.offered, &id)
                                },
                            );
                        });
                },
            }
        }
    });
    // The program of an entry the user added, the folder it starts in, and whether it is a tool.
    let program = user_entry.and_then(|entry| {
        let LaunchSpec::Exec { file, cwd, .. } = &entry.spec else {
            return None;
        };
        let on_program = {
            let (section, id, file) = (section.clone(), id.clone(), file.clone());
            move |_: ()| section.change_program(&id, &file)
        };
        let on_folder = {
            let (section, id) = (section.clone(), id.clone());
            move |_: ()| section.change_start_folder(&id)
        };
        let on_tool = {
            let (section, id) = (section.clone(), id.clone());
            move |tool: bool| {
                section.change(|draft| {
                    for option in draft.added.get_or_insert_with(Vec::new) {
                        if option.id == id {
                            option.is_play = !tool;
                        }
                    }
                    // A tool is never Play's choice.
                    if tool && draft.default_id.as_ref() == Some(&id) {
                        draft.default_id = None;
                    }
                });
            }
        };
        let start_in = cwd
            .as_ref()
            .filter(|cwd| !cwd.is_empty())
            .map(|cwd| format!(" ({cwd})"))
            .unwrap_or_default();
        Some(rsx! {
            div { class: "gsheet__media-actions",
                Button {
                    focus_key: fk("edit:program"),
                    icon: rsx! { FolderOpen {} },
                    disabled: busy,
                    on_press: on_program,
                    {t.t("gameDetail.edit.launch.changeProgram")}
                }
                Button {
                    focus_key: fk("edit:cwd"),
                    icon: rsx! { FolderOpen {} },
                    disabled: busy,
                    on_press: on_folder,
                    {t.t("gameDetail.edit.launch.startIn")}
                }
            }
            p { class: "gsheet__note", "{file}{start_in}" }
            Toggle {
                focus_key: fk("edit:tool"),
                label: t.t("gameDetail.edit.launch.isTool"),
                checked: !entry.is_play,
                on_change: on_tool,
            }
        })
    });
    let remove = is_user.then(|| {
        let (section, id) = (section.clone(), id.clone());
        rsx! {
            Button {
                focus_key: fk("edit:remove"),
                variant: ButtonVariant::Danger,
                icon: rsx! { Trash2 {} },
                on_press: move |_: ()| section.remove(&id),
                {t.t("gameDetail.edit.launch.remove")}
            }
        }
    });
    let done = {
        let section = section.clone();
        move |_: ()| section.close()
    };
    let title = t.t("gameDetail.edit.sections.launch");
    let label = option_label(draft_game, editing, t);
    rsx! {
        div { class: "gsheet__section",
            div { class: "gsheet__title", "{title}: {label}" }
            TextField {
                focus_key: fk("edit:name"),
                label: t.t("gameDetail.edit.launch.name"),
                value: name,
                placeholder: name_placeholder,
                on_change: on_name,
                clearable: !is_user,
                class: "gsheet__field",
            }
            {args_field}
            div { class: "gsheet__media-actions",
                Button {
                    focus_key: fk("edit:up"),
                    icon: rsx! { ArrowUp {} },
                    disabled: position == 0,
                    on_press: on_move(-1),
                    {t.t("gameDetail.edit.launch.moveUp")}
                }
                Button {
                    focus_key: fk("edit:down"),
                    icon: rsx! { ArrowDown {} },
                    disabled: position + 1 >= count,
                    on_press: on_move(1),
                    {t.t("gameDetail.edit.launch.moveDown")}
                }
                {set_default}
            }
            {hide}
            {offer}
            {program}
            div { class: "gsheet__media-actions",
                {remove}
                Button {
                    focus_key: fk("edit:done"),
                    variant: ButtonVariant::Primary,
                    on_press: done,
                    {t.t("gameDetail.edit.launch.done")}
                }
            }
        }
    }
}
