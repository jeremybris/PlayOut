//! The shown version of the Recompilation page: its name, its actions, what the project says of it, the facts rail, and
//! the sections of `sections.rs`.

use std::rc::Rc;

use dioxus::prelude::*;
use playout_shared::api::{RecompFolderKind, SaveConflictKeep};
use playout_shared::recomp::{
    is_unscanned_recomp, GameFileState, GameRecomps, InstalledRecomp, RecompEntry, RecompExeChosen,
    RecompExecutables, RecompLaunchResult, RecompProgress,
};
use playout_shared::translate_vars;

use crate::api::client::api;
use crate::components::button::{Button, ButtonSize, ButtonVariant};
use crate::components::chip::Chip;
use crate::cx;
use crate::hooks::use_focusable_control::{use_focusable_control, FocusableControlOptions};
use crate::i18n::{use_t, T};
use crate::icons::{
    ArrowBigUp, Check, CloudAlert, Download, ExternalLink, FolderOpen, Play, Trash2, TriangleAlert,
};
use crate::lib::format::intl::js_trim;
use crate::react::use_latest;
use crate::rt;
use crate::screens::recomp::markdown::Markdown;
use crate::screens::recomp::recomp_exe_chooser::RecompExeChooser;
use crate::screens::recomp::recomp_versions::{
    back_to_latest, use_alive, use_recomp_releases, Alive, Entry, FailHandler, ReleasesState,
};
use crate::screens::recomp::recomp_view::{
    conflict_text, entry_actions, entry_facts, host_name, progress_text, shown_needs, tag_tone,
    Tone,
};
use crate::state::library::use_game;
use crate::state::recomp::clear_recomp_progress;
use crate::state::ui::{Modal, UI_STORE};
use crate::store::Shared;

use super::sections::{
    GameFilesSection, OriginalImageSection, ProgramSection, ReadmeSection, ReleasesSection,
    SavesSection,
};
use super::{
    error_text, focus, focus_soon, focus_soon_if_there, is_own_card, joined, toast, toast_error,
    toast_success, EntryIcon, FileStatesSetter, LOG,
};

/// What the version's buttons work with. A clone goes into each call and confirm dialog, which may answer once the
/// version is no longer shown: the work and its toast still go through then, only the component's own state is left
/// alone.
#[derive(Clone)]
struct Details {
    game_id: String,
    game_title: String,
    entry: Shared<RecompEntry>,
    installed: Option<InstalledRecomp>,
    /// The tag of the update waiting for it.
    update: Option<String>,
    /// Its library card is there for this recompilation alone: Delete takes the card out too.
    last_of_own_card: bool,
    t: T,
    fail: FailHandler,
    file_states: FileStatesSetter,
    alive: Alive,
    exe_choice: Signal<Option<RecompExecutables>>,
}

impl Details {
    /// `t(key, { name: entry.name })`.
    fn named(&self, key: &str) -> String {
        self.t
            .tv(key, translate_vars! { "name" => &self.entry.name })
    }

    fn start_install(&self, tag: Option<String>) {
        // An empty tag names no release.
        let shown_tag = tag.as_deref().filter(|tag| !tag.is_empty());
        toast(&match shown_tag {
            Some(tag) => self.t.tv(
                "recomp.page.installingTag",
                translate_vars! { "name" => &self.entry.name, "tag" => tag },
            ),
            None => self.named("recomp.page.installing"),
        });
        let details = self.clone();
        rt::spawn_detached(async move {
            let entry = &details.entry;
            if let Err(err) = api().install_recomp(&entry.id, tag.as_deref()).await {
                LOG.error(format_args!("installRecomp failed: {err}"));
                toast_error(&details.t.tv(
                    "recomp.page.installFailed",
                    translate_vars! { "name" => &entry.name, "error" => error_text(&err) },
                ));
            }
        });
        focus_soon(focus::PRIMARY);
    }

    fn install(&self, tag: Option<String>) {
        // Listed only because someone added it: nobody virus-scanned it, said before the first install.
        if self.installed.is_none() && is_unscanned_recomp(&self.entry.sources) {
            let details = self.clone();
            UI_STORE.open_modal(Modal::Confirm {
                title: self.named("recomp.browser.unscannedTitle"),
                message: self.t.tv(
                    "recomp.browser.unscannedMessage",
                    translate_vars! { "repo" => &self.entry.repo },
                ),
                confirm_label: Some(self.t.t("recomp.browser.unscannedConfirm")),
                cancel_label: None,
                danger: None,
                option: None,
                on_confirm: Rc::new(move |_checked| details.start_install(tag.clone())),
            });
            return;
        }
        self.start_install(tag);
    }

    fn update_now(&self) {
        toast(&match &self.update {
            Some(tag) => self.t.tv(
                "recomp.page.updatingTo",
                translate_vars! { "name" => &self.entry.name, "tag" => tag },
            ),
            None => self.named("recomp.page.updating"),
        });
        let details = self.clone();
        rt::spawn_detached(async move {
            let entry = &details.entry;
            if let Err(err) = api().update_recomp(&entry.id).await {
                LOG.error(format_args!("updateRecomp failed: {err}"));
                toast_error(&details.t.tv(
                    "recomp.page.updateFailed",
                    translate_vars! { "name" => &entry.name, "error" => error_text(&err) },
                ));
            }
        });
        focus_soon(focus::PRIMARY);
    }

    /// Pinned: install the newest release, and the pin goes (the progress takes the primary slot).
    fn latest_now(&self, busy: bool) {
        if busy {
            return;
        }
        back_to_latest(&Entry::from(&*self.entry), &self.fail);
        focus_soon(focus::PRIMARY);
    }

    fn play(&self) {
        let details = self.clone();
        rt::spawn_detached(async move {
            let started = api()
                .launch_recomp(&details.game_id, Some(&details.entry.id))
                .await;
            match started {
                Ok(result) => details.started(result),
                Err(err) => {
                    LOG.error(format_args!("launchRecomp failed: {err}"));
                    toast_error(&details.named("recomp.page.startFailed"));
                }
            }
        });
    }

    fn started(&self, result: RecompLaunchResult) {
        match result {
            RecompLaunchResult::Ok { warning } => {
                toast(&self.named("recomp.page.starting"));
                if let Some(warning) = warning.filter(|warning| !warning.is_empty()) {
                    toast_error(&warning);
                }
            }
            RecompLaunchResult::NeedsFiles { needs } => {
                toast(&self.named("recomp.page.pickFilesFirst"));
                let first = shown_needs(&needs).into_iter().find(|need| !need.ready);
                self.file_states.set(needs);
                if let Some(first) = first {
                    focus_soon(focus::file_pick(&first.need.id));
                }
            }
            RecompLaunchResult::ChooseExe { executables, .. } => {
                self.alive.set(self.exe_choice, Some(executables));
            }
            RecompLaunchResult::SaveConflict { conflict } => {
                // The re-read ('recomp:changed') shows the banner; say so in case it is scrolled away.
                toast(&if conflict.gone == Some(true) {
                    self.named("recomp.page.savesGone")
                } else {
                    self.t.t("recomp.page.saveConflict")
                });
                focus_soon_if_there(focus::CONFLICT_LOCAL, 50);
            }
            RecompLaunchResult::Failed { message, .. } => {
                toast_error(&if message.is_empty() {
                    self.named("recomp.page.startFailed")
                } else {
                    message
                });
            }
        }
    }

    fn use_preferred(&self) {
        let details = self.clone();
        rt::spawn_detached(async move {
            let entry = &details.entry;
            match api()
                .set_preferred_recomp(&details.game_id, &entry.id)
                .await
            {
                Ok(()) => toast_success(&details.t.tv(
                    "recomp.page.nowUses",
                    translate_vars! { "game" => &details.game_title, "name" => &entry.name },
                )),
                Err(err) => {
                    LOG.error(format_args!("setPreferredRecomp failed: {err}"));
                    toast_error(&details.t.t("recomp.page.useFailed"));
                }
            }
        });
    }

    fn uninstall(&self) {
        let Some(installed) = &self.installed else {
            return;
        };
        // Whole sentences, the ones that apply.
        let mut message = vec![self.t.tv(
            "recomp.page.deleteMessage",
            translate_vars! { "name" => &self.entry.name, "dir" => &installed.dir },
        )];
        if installed.cloud.enabled {
            message.push(self.t.t("recomp.page.deleteCloudStays"));
        }
        if self.last_of_own_card {
            message.push(self.t.t("recomp.page.deleteLeavesLibrary"));
        }
        message.retain(|sentence| !sentence.is_empty());
        let details = self.clone();
        UI_STORE.open_modal(Modal::Confirm {
            title: self.named("recomp.page.deleteTitle"),
            message: message.join(" "),
            confirm_label: Some(self.t.t("recomp.page.delete")),
            cancel_label: None,
            danger: Some(true),
            option: None,
            on_confirm: Rc::new(move |_checked| details.uninstall_now()),
        });
    }

    fn uninstall_now(&self) {
        let details = self.clone();
        rt::spawn_detached(async move {
            let entry = &details.entry;
            match api().uninstall_recomp(&entry.id).await {
                Ok(()) => {
                    clear_recomp_progress(&entry.id);
                    toast(&details.named("recomp.page.deleted"));
                    focus_soon_if_there(focus::PRIMARY, 0);
                }
                Err(err) => {
                    LOG.error(format_args!("uninstallRecomp failed: {err}"));
                    toast_error(&details.t.tv(
                        "recomp.page.uninstallFailed",
                        translate_vars! { "name" => &entry.name, "error" => error_text(&err) },
                    ));
                }
            }
        });
    }

    fn open_folder(&self, which: RecompFolderKind) {
        let details = self.clone();
        rt::spawn_detached(async move {
            if let Err(err) = api().open_recomp_folder(&details.entry.id, which).await {
                LOG.error(format_args!("openRecompFolder failed: {err}"));
                toast_error(&details.t.t("recomp.page.openFolderFailed"));
            }
        });
    }

    fn open_repo(&self) {
        let details = self.clone();
        rt::spawn_detached(async move {
            if let Err(err) = api().open_external(&details.entry.repo_url).await {
                LOG.error(format_args!("openExternal failed: {err}"));
                toast_error(&details.t.tv(
                    "recomp.page.openHostFailed",
                    translate_vars! { "host" => host_name(details.entry.host) },
                ));
            }
        });
    }

    fn resolve_conflict(&self, keep: SaveConflictKeep) {
        // "The saves are gone from this PC": 'cloud' restores them, 'fresh' starts fresh (main refuses 'fresh' once
        // the saves came back, and the two-sided question shows instead).
        let gone = self
            .installed
            .as_ref()
            .and_then(|installed| installed.cloud.conflict.as_ref())
            .is_some_and(|conflict| conflict.gone == Some(true));
        let details = self.clone();
        rt::spawn_detached(async move {
            match api().resolve_recomp_conflict(&details.entry.id, keep).await {
                Ok(_) => toast_success(&details.t.t(match keep {
                    SaveConflictKeep::Fresh => "recomp.page.startedFresh",
                    SaveConflictKeep::Cloud if gone => "recomp.page.restored",
                    SaveConflictKeep::Local => "recomp.page.keptLocal",
                    SaveConflictKeep::Cloud => "recomp.page.keptCloud",
                })),
                Err(err) => {
                    LOG.error(format_args!("resolveRecompConflict failed: {err}"));
                    toast_error(&details.t.tv(
                        "recomp.page.keepFailed",
                        translate_vars! { "error" => error_text(&err) },
                    ));
                }
            }
        });
        focus_soon(focus::PRIMARY);
    }
}

#[derive(Props, Clone, PartialEq)]
pub(super) struct EntryDetailsProps {
    game_id: String,
    game_title: String,
    data: Shared<GameRecomps>,
    entry: Shared<RecompEntry>,
    multiple: bool,
    progress: Option<RecompProgress>,
    file_states: Vec<GameFileState>,
    on_file_states: FileStatesSetter,
}

#[component]
pub(super) fn EntryDetails(props: EntryDetailsProps) -> Element {
    let EntryDetailsProps {
        game_id,
        game_title,
        data,
        entry,
        multiple,
        progress,
        file_states,
        on_file_states,
    } = props;
    let t = use_t();
    let alive = use_alive();
    let installed = data.installed.get(&entry.id).cloned();
    // An empty tag is no update.
    let update = data
        .updates
        .get(&entry.id)
        .cloned()
        .filter(|tag| !tag.is_empty());
    let actions = entry_actions(
        &entry,
        installed.as_ref(),
        update.as_deref(),
        progress.as_ref(),
    );
    let preferred = data.preferred == entry.id;
    let game = use_game(Some(&game_id));
    let last_of_own_card = game.as_ref().is_some_and(|game| {
        let installs = game
            .metadata
            .recomp
            .as_ref()
            .map_or(0, |recomp| recomp.installed.len());
        is_own_card(game) && installs <= 1
    });
    // The project's releases (main caches them; the Version section reads the same list): Last updated goes by them.
    let releases = use_recomp_releases(&entry.id, true).releases;
    let known_releases = match &releases {
        ReleasesState::Ready { value } => Some(value.as_slice()),
        ReleasesState::Loading | ReleasesState::Error => None,
    };
    let facts = entry_facts(
        &entry,
        installed.as_ref(),
        update.as_deref(),
        known_releases,
    );
    let needs = shown_needs(&file_states);
    let missing: Vec<&str> = needs
        .iter()
        .filter(|need| !need.ready)
        .map(|need| need.need.label.as_str())
        .collect();
    // Play asked which program starts the game (its folder has several): the chooser, then Play again.
    let mut exe_choice = use_signal(|| None::<RecompExecutables>);
    let fail = use_hook(|| {
        FailHandler::new(|what, fallback, err| {
            LOG.error(format_args!("{what} failed: {err}"));
            toast_error(&format!("{fallback}: {}", error_text(err)));
        })
    });
    // The newest render's: the buttons below read it when they are pressed.
    let details = use_latest(Details {
        game_id: game_id.clone(),
        game_title: game_title.clone(),
        entry: entry.clone(),
        installed: installed.clone(),
        update: update.clone(),
        last_of_own_card,
        t: t.clone(),
        fail: fail.clone(),
        file_states: on_file_states.clone(),
        alive,
        exe_choice,
    });

    let busy = actions.busy;
    let conflict = installed
        .as_ref()
        .and_then(|installed| installed.cloud.conflict.clone());
    let by_line = joined([
        (!entry.author.is_empty())
            .then(|| t.tv("recomp.by", translate_vars! { "author" => &entry.author })),
        (entry.game != game_title).then(|| entry.game.clone()),
    ]);
    let user_chose_exe = installed
        .as_ref()
        .is_some_and(|installed| installed.exe_chosen == Some(RecompExeChosen::User));
    let installer_note = (entry.installer && !user_chose_exe).then(|| {
        t.t(if installed.is_some() {
            "recomp.page.installerNoteInstalled"
        } else {
            "recomp.page.installerNote"
        })
    });
    let needs_copy = (installed.is_none() && !missing.is_empty()).then(|| {
        t.tv(
            "recomp.page.needsCopy",
            translate_vars! { "files" => missing.join(", ") },
        )
    });
    let about =
        !entry.description.is_empty() && js_trim(&entry.description) != js_trim(&entry.blurb);
    let original_image = data
        .original_image
        .clone()
        .filter(|image| installed.is_some() && image.recomp_id == entry.id);

    rsx! {
        div { class: "recomp__body",
            if let Some(executables) = exe_choice() {
                RecompExeChooser {
                    title: game_title.clone(),
                    executables,
                    on_chosen: move |_| {
                        exe_choice.set(None);
                        details.cloned().play();
                    },
                    on_close: move |_| exe_choice.set(None),
                }
            }
            div { class: "recomp__main",
                section {
                    class: "recomp__section recomp__summary",
                    aria_label: "{entry.name}",
                    div { class: "recomp__entry-head",
                        EntryIcon { entry: entry.clone(), large: true }
                        div { class: "recomp__entry-text",
                            h2 { class: "recomp__entry-name", "{entry.name}" }
                            span { class: "recomp__entry-by", "{by_line}" }
                        }
                    }
                    if !entry.blurb.is_empty() {
                        p { class: "recomp__blurb", "{entry.blurb}" }
                    }

                    if let Some(conflict) = conflict {
                        div { class: "recomp-banner recomp-banner--warn", role: "alert",
                            CloudAlert { class: "recomp-banner__icon", aria_hidden: "true" }
                            div { class: "recomp-banner__text",
                                strong {
                                    if conflict.gone == Some(true) {
                                        {t.tv("recomp.conflict.goneTitle", translate_vars! { "name" => &entry.name })}
                                    } else {
                                        {t.tv("recomp.conflict.title", translate_vars! { "name" => &entry.name })}
                                    }
                                }
                                span { {conflict_text(&conflict)} }
                            }
                            if conflict.gone == Some(true) {
                                // The saves are gone from this PC: Restore first (the first button keeps the key the
                                // page focuses).
                                div { class: "recomp-banner__actions",
                                    Button {
                                        focus_key: focus::CONFLICT_LOCAL,
                                        on_press: move |_: ()| details.cloned().resolve_conflict(SaveConflictKeep::Cloud),
                                        {t.t("recomp.conflict.restore")}
                                    }
                                    Button {
                                        focus_key: focus::CONFLICT_CLOUD,
                                        on_press: move |_: ()| details.cloned().resolve_conflict(SaveConflictKeep::Fresh),
                                        {t.t("recomp.conflict.startFresh")}
                                    }
                                }
                            } else {
                                div { class: "recomp-banner__actions",
                                    Button {
                                        focus_key: focus::CONFLICT_LOCAL,
                                        on_press: move |_: ()| details.cloned().resolve_conflict(SaveConflictKeep::Local),
                                        {t.t("recomp.conflict.keepLocal")}
                                    }
                                    Button {
                                        focus_key: focus::CONFLICT_CLOUD,
                                        on_press: move |_: ()| details.cloned().resolve_conflict(SaveConflictKeep::Cloud),
                                        {t.t("recomp.conflict.keepCloud")}
                                    }
                                }
                            }
                        }
                    }

                    div { class: "recomp__actions",
                        PrimaryAction {
                            entry: entry.clone(),
                            progress,
                            busy,
                            install: actions.install.clone(),
                            play: actions.play,
                            on_install: move |_: ()| details.cloned().install(None),
                            on_play: move |_: ()| details.cloned().play(),
                        }
                        if let Some(tag) = &actions.update {
                            Button {
                                focus_key: focus::UPDATE,
                                size: ButtonSize::Lg,
                                icon: rsx! {
                                    Download {}
                                },
                                on_press: move |_: ()| details.cloned().update_now(),
                                {t.tv("recomp.page.updateTo", translate_vars! { "tag" => tag })}
                            }
                        } else if let Some(tag) = &actions.pinned {
                            Chip { class: "recomp-vm__pin",
                                {t.tv("recomp.version.pinnedTo", translate_vars! { "tag" => tag })}
                            }
                            Button {
                                focus_key: focus::UPDATE,
                                size: ButtonSize::Lg,
                                icon: rsx! {
                                    ArrowBigUp {}
                                },
                                on_press: move |_: ()| details.cloned().latest_now(busy),
                                {t.t("recomp.page.backToLatest")}
                            }
                        }
                        if multiple && !preferred {
                            Button {
                                focus_key: focus::USE,
                                size: ButtonSize::Lg,
                                icon: rsx! {
                                    Check {}
                                },
                                on_press: move |_: ()| details.cloned().use_preferred(),
                                {t.t("recomp.page.useThisOne")}
                            }
                        }
                        Button {
                            focus_key: focus::REPO,
                            icon: rsx! {
                                ExternalLink {}
                            },
                            on_press: move |_: ()| details.cloned().open_repo(),
                            {t.tv("recomp.page.viewOn", translate_vars! { "host" => host_name(entry.host) })}
                        }
                        if installed.is_some() {
                            Button {
                                focus_key: focus::FOLDER,
                                icon: rsx! {
                                    FolderOpen {}
                                },
                                on_press: move |_: ()| details.cloned().open_folder(RecompFolderKind::Install),
                                {t.t("recomp.page.openFolder")}
                            }
                            Button {
                                focus_key: focus::UNINSTALL,
                                variant: ButtonVariant::Ghost,
                                icon: rsx! {
                                    Trash2 {}
                                },
                                disabled: busy,
                                on_press: move |_: ()| details.cloned().uninstall(),
                                {t.t("recomp.page.delete")}
                            }
                        }
                    }

                    if let Some(failed) = &actions.failed {
                        p { class: "recomp__note recomp__note--error", role: "status",
                            TriangleAlert { aria_hidden: "true" }
                            "{failed}"
                        }
                    }
                    if let Some(warning) = &actions.warning {
                        p { class: "recomp__note recomp__note--warn", role: "status",
                            TriangleAlert { aria_hidden: "true" }
                            "{warning}"
                        }
                    }
                    if let Some(note) = installer_note {
                        p { class: "recomp__note", "{note}" }
                    }
                    if let Some(note) = needs_copy {
                        p { class: "recomp__note", "{note}" }
                    }
                    if entry.archived {
                        p { class: "recomp__note recomp__note--warn",
                            TriangleAlert { aria_hidden: "true" }
                            {t.t("recomp.page.archived")}
                        }
                    }

                    if !entry.tags.is_empty() {
                        div { class: "recomp__tags",
                            for tag in entry.tags.iter() {
                                Chip {
                                    key: "{tag.kind}:{tag.label}",
                                    accent: tag_tone(tag) == Tone::Accent,
                                    class: cx!((tag_tone(tag) == Tone::Warn).then_some("recomp-chip--warn")),
                                    "{tag.label}"
                                }
                            }
                        }
                    }
                }

                if !entry.features.is_empty() {
                    section {
                        class: "recomp__section",
                        aria_label: t.t("recomp.page.features"),
                        h2 { class: "recomp__section-title", {t.t("recomp.page.features")} }
                        ul { class: "recomp__features",
                            // PORT-NOTE: the index is part of the key: a catalog that lists a feature twice made React
                            // warn, and Dioxus needs different keys.
                            for (i , feature) in entry.features.iter().enumerate() {
                                li { key: "{feature}:{i}",
                                    Check { aria_hidden: "true" }
                                    span { "{feature}" }
                                }
                            }
                        }
                    }
                }

                if about {
                    section { class: "recomp__section", aria_label: t.t("recomp.page.about"),
                        h2 { class: "recomp__section-title", {t.t("recomp.page.about")} }
                        Markdown {
                            text: entry.description.clone(),
                            base_url: entry.repo_url.clone(),
                        }
                    }
                }

                if !entry.setup_notes.is_empty() {
                    section { class: "recomp__section", aria_label: t.t("recomp.page.setup"),
                        h2 { class: "recomp__section-title", {t.t("recomp.page.setup")} }
                        ol { class: "recomp__steps",
                            for (i , note) in entry.setup_notes.iter().enumerate() {
                                li { key: "{i}", "{note}" }
                            }
                        }
                    }
                }

                if !needs.is_empty() {
                    GameFilesSection {
                        game_id: game_id.clone(),
                        entry: entry.clone(),
                        installed: installed.is_some(),
                        needs: needs.clone(),
                        on_file_states,
                    }
                }

                if let Some(installed) = &installed {
                    ProgramSection { entry: entry.clone(), installed: installed.clone() }
                }

                if let Some(image) = original_image {
                    OriginalImageSection {
                        game_id: game_id.clone(),
                        entry: entry.clone(),
                        image,
                    }
                }

                if let Some(installed) = &installed {
                    SavesSection {
                        entry: entry.clone(),
                        installed: installed.clone(),
                        on_open_folder: move |which: RecompFolderKind| details.cloned().open_folder(which),
                        on_manage: move |_: ()| {
                            UI_STORE
                                .open_modal(Modal::Settings {
                                    section: Some("recompilations".to_string()),
                                });
                        },
                    }
                }

                ReleasesSection {
                    entry: entry.clone(),
                    installed: installed.clone(),
                    update,
                    busy,
                    on_install: move |tag: String| details.cloned().install(Some(tag)),
                    fail,
                }

                ReadmeSection { entry: entry.clone() }
            }

            aside { class: "recomp__rail", aria_label: t.t("recomp.facts.label"),
                dl { class: "recomp-facts",
                    for fact in facts {
                        div {
                            key: "{fact.label}",
                            class: cx!(
                                "recomp-facts__row", (fact.tone == Some(Tone::Warn))
                                .then_some("recomp-facts__row--warn")
                            ),
                            dt { "{fact.label}" }
                            dd { "{fact.value}" }
                        }
                    }
                }
            }
        }
    }
}

/// The version's first action, always under one focus key so focus stays on it while it turns from Install into the
/// progress block and then into Play: Install · size, the progress (not pressable), or Play.
#[component]
fn PrimaryAction(
    entry: Shared<RecompEntry>,
    progress: Option<RecompProgress>,
    busy: bool,
    install: Option<String>,
    play: bool,
    on_install: EventHandler<()>,
    on_play: EventHandler<()>,
) -> Element {
    let t = use_t();
    let on_press = if busy {
        None
    } else if play {
        Some(on_play)
    } else {
        install
            .as_deref()
            .is_some_and(|label| !label.is_empty())
            .then_some(on_install)
    };
    let control = use_focusable_control(FocusableControlOptions {
        focus_key: Some(focus::PRIMARY.to_string()),
        on_press,
        ..Default::default()
    });
    if let Some(progress) = progress.filter(|_| busy) {
        let text = progress_text(&progress);
        return rsx! {
            button {
                "data-ref": "{control.node}",
                r#type: "button",
                class: "recomp-progress",
                role: "progressbar",
                aria_label: t.tv(
                    "recomp.page.progressLabel",
                    translate_vars! { "name" => &entry.name, "status" => &text.title },
                ),
                aria_valuenow: text.percent.map(|percent| percent.to_string()),
                aria_valuemin: "0",
                aria_valuemax: "100",
                aria_busy: "true",
                aria_disabled: "true",
                style: text.percent.map(|percent| format!("--p: {percent};")),
                ..control.props,
                span { class: "recomp-progress__text",
                    span { class: "recomp-progress__title", "{text.title}" }
                    span { class: "recomp-progress__detail", "{text.detail}" }
                }
                span {
                    class: cx!(
                        "recomp-progress__bar", text.percent.is_none()
                        .then_some("recomp-progress__bar--indeterminate")
                    ),
                    aria_hidden: "true",
                }
            }
        };
    }
    let label = if play {
        t.t("recomp.page.play")
    } else {
        install.unwrap_or_else(|| t.t("recomp.actions.install"))
    };
    let aria_label = if play {
        t.tv(
            "recomp.page.playLabel",
            translate_vars! { "name" => &entry.name },
        )
    } else {
        label.clone()
    };
    rsx! {
        button {
            "data-ref": "{control.node}",
            r#type: "button",
            class: "btn btn--primary btn--lg recomp__primary",
            aria_label,
            ..control.props,
            span { class: "btn__icon",
                if play {
                    Play {}
                } else {
                    Download {}
                }
            }
            span { class: "btn__label", "{label}" }
        }
    }
}
