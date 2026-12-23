//! UI store: the modal stack, toasts, the game the hero follows and the active input method.
//! Modals are rendered by the app's ModalHost in stack order; only the top one receives non-directional actions
//! (see input/actions.rs layers). The port of state/ui.ts.
//!
//! Importing the module put the input method on `<html>`: [`init`].

use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::Rc;

use indexmap::IndexMap;
use playout_shared::emulation_move::EmulationMoveRequest;
use playout_shared::recomp::{RecompHeldImage, RecompImageOffer};
use playout_shared::types::{DiscoveredHost, LaunchError, LibraryScrollPosition};

use crate::dom::NodeRef;
use crate::lib::library_view::{LibrarySort, LIBRARY_ALL_TAB, LIBRARY_SETTINGS_TAB};
use crate::rt::{self, Timer};
use crate::store::{create, Shared, StoreApi};
use crate::window_local::WindowLocal;

/// A TypeScript string-literal union of this file: an enum with the original strings behind `as_str()`.
macro_rules! ui_string_enum {
    ($(#[$m:meta])* $name:ident { $( $(#[$vm:meta])* $variant:ident => $s:literal ),+ $(,)? }) => {
        $(#[$m])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum $name {
            $( $(#[$vm])* $variant ),+
        }

        impl $name {
            /// The original string.
            pub const fn as_str(&self) -> &'static str {
                match self { $($name::$variant => $s),+ }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }
    };
}

ui_string_enum! {
    /// Where the quick panel opens ([`Modal::Quickpanel`]).
    QuickpanelFocus {
        Downloads => "downloads",
    }
}

ui_string_enum! {
    /// Where a game's Recompilation page opens ([`Modal::Recomp`]).
    RecompFocus {
        Files => "files",
    }
}

ui_string_enum! {
    /// What a Steam game's DLC dialog is for ([`Modal::SteamDlc`]).
    SteamDlcMode {
        Install => "install",
        Manage => "manage",
    }
}

ui_string_enum! {
    /// Where focus starts in the custom filter dialog ([`Modal::CustomFilter`]).
    #[derive(Default)]
    CustomFilterFocus {
        #[default]
        Name => "name",
        Icon => "icon",
    }
}

/// The switch of [`Modal::Confirm`].
#[derive(Debug, Clone, PartialEq)]
pub struct ConfirmOption {
    pub label: String,
    pub description: Option<String>,
    pub checked: bool,
}

#[derive(Clone)]
pub enum Modal {
    Detail {
        game_id: String,
    },
    Addgames,
    Settings {
        section: Option<String>,
    },
    Search,
    /// `focus`: Downloads opens on the install queue's list (the system bar's Downloads item); else the tiles.
    Quickpanel {
        focus: Option<QuickpanelFocus>,
    },
    /// `launch_option_id`: the launch option that failed (the PC-saves question starts the same one once answered).
    LaunchError {
        game_id: String,
        error: LaunchError,
        launch_option_id: Option<String>,
    },
    /// "How do you want to start <game>?" (components/launch_chooser): the game's launch options at Play.
    LaunchChooser {
        game_id: String,
    },
    /// The game's Recompilation page (screens/recomp): its native PC ports, which one to use, install / update / play.
    /// `focus`: Files opens on the game files it still needs (the UP button's launch asked for them).
    Recomp {
        game_id: String,
        focus: Option<RecompFocus>,
        recomp_id: Option<String>,
    },
    /// "Delete the original disc image?" (screens/recomp/recomp_image_dialog): a recompilation is ready and no longer
    /// needs the game's disc image (state/recomp_image.rs asks the core's questions one at a time).
    RecompImage {
        offer: RecompImageOffer,
    },
    /// The disc image a Delete answer moved aside while the recompilation was started to check it runs without it has
    /// a verdict (screens/recomp/recomp_held_dialog): Restore, Delete anyway or Test again.
    RecompHeld {
        item: RecompHeldImage,
    },
    /// Every recompilation in the catalogs (Settings › Recompilations › Browse recompilations).
    RecompBrowser,
    /// Recompilations another launcher installed, moved into PlayOut (Settings › Recompilations › Import).
    RecompImport,
    /// Every mod on the VR mod list (Settings › VR › Browse).
    VrBrowser,
    /// PlayOut's first start found PlayOut hosts on the network: offer to pair with one (screens/first_start).
    FirstStartHosts {
        hosts: Vec<DiscoveredHost>,
    },
    /// Moving the Emulation folder (screens/settings/emulation_move_dialog): Settings › Library's Choose / Generate /
    /// Default, Add games' ROM folder step, and at startup (`offer`) an Emulation folder inside PlayOut's install
    /// folder.
    EmulationMove {
        request: EmulationMoveRequest,
        offer: Option<bool>,
        on_done: Option<Rc<dyn Fn(String)>>,
    },
    /// A Steam game's DLC (screens/steam_dlc): Install = pick the DLC before its install (Install starts it), Manage
    /// = turn the installed game's DLC on or off (the Play menu's Manage DLC).
    SteamDlc {
        game_id: String,
        mode: SteamDlcMode,
    },
    /// One of the user's own filters (screens/custom_filter): `game_id` = Create a filter from a game's options menu
    /// (the game goes in it); `filter_id` = rename it or change its icon from Filters > Custom (`focus` = where focus
    /// starts).
    CustomFilter {
        game_id: Option<String>,
        filter_id: Option<String>,
        focus: Option<CustomFilterFocus>,
    },
    Confirm {
        title: String,
        message: String,
        confirm_label: Option<String>,
        /// The button that closes it without doing anything (default "Cancel").
        cancel_label: Option<String>,
        danger: Option<bool>,
        /// A switch shown under the message; `on_confirm` gets its state.
        option: Option<ConfirmOption>,
        on_confirm: Rc<dyn Fn(bool)>,
    },
}

ui_string_enum! {
    /// `Modal['type']`.
    ModalType {
        Detail => "detail",
        Addgames => "addgames",
        Settings => "settings",
        Search => "search",
        Quickpanel => "quickpanel",
        LaunchError => "launch-error",
        LaunchChooser => "launch-chooser",
        Recomp => "recomp",
        RecompImage => "recomp-image",
        RecompHeld => "recomp-held",
        RecompBrowser => "recomp-browser",
        RecompImport => "recomp-import",
        VrBrowser => "vr-browser",
        FirstStartHosts => "first-start-hosts",
        EmulationMove => "emulation-move",
        SteamDlc => "steam-dlc",
        CustomFilter => "custom-filter",
        Confirm => "confirm",
    }
}

impl Modal {
    /// `modal.type`.
    pub const fn type_(&self) -> ModalType {
        match self {
            Modal::Detail { .. } => ModalType::Detail,
            Modal::Addgames => ModalType::Addgames,
            Modal::Settings { .. } => ModalType::Settings,
            Modal::Search => ModalType::Search,
            Modal::Quickpanel { .. } => ModalType::Quickpanel,
            Modal::LaunchError { .. } => ModalType::LaunchError,
            Modal::LaunchChooser { .. } => ModalType::LaunchChooser,
            Modal::Recomp { .. } => ModalType::Recomp,
            Modal::RecompImage { .. } => ModalType::RecompImage,
            Modal::RecompHeld { .. } => ModalType::RecompHeld,
            Modal::RecompBrowser => ModalType::RecompBrowser,
            Modal::RecompImport => ModalType::RecompImport,
            Modal::VrBrowser => ModalType::VrBrowser,
            Modal::FirstStartHosts { .. } => ModalType::FirstStartHosts,
            Modal::EmulationMove { .. } => ModalType::EmulationMove,
            Modal::SteamDlc { .. } => ModalType::SteamDlc,
            Modal::CustomFilter { .. } => ModalType::CustomFilter,
            Modal::Confirm { .. } => ModalType::Confirm,
        }
    }
}

/// Its type only: some modals carry callbacks, which have nothing to print.
impl fmt::Debug for Modal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Modal").field(&self.type_()).finish()
    }
}

ui_string_enum! {
    /// Section ids the Settings modal understands ([`Modal::Settings`]).
    SettingsSection {
        Library => "library",
        Emulators => "emulators",
        Recompilations => "recompilations",
        Vr => "vr",
        Convert => "convert",
        Streaming => "streaming",
        Metadata => "metadata",
        Appearance => "appearance",
        Input => "input",
        Storage => "storage",
        System => "system",
        About => "about",
    }
}

/// Every section, in the menu's order.
pub const SETTINGS_SECTIONS: [SettingsSection; 12] = [
    SettingsSection::Library,
    SettingsSection::Emulators,
    SettingsSection::Recompilations,
    SettingsSection::Vr,
    SettingsSection::Convert,
    SettingsSection::Streaming,
    SettingsSection::Metadata,
    SettingsSection::Appearance,
    SettingsSection::Input,
    SettingsSection::Storage,
    SettingsSection::System,
    SettingsSection::About,
];

/// A modal on the stack; `id` is unique per open_modal call and is used as the element's key.
#[derive(Debug, Clone)]
pub struct OpenModal {
    pub id: i64,
    pub modal: Modal,
}

ui_string_enum! {
    #[derive(Default)]
    ToastKind {
        #[default]
        Info => "info",
        Success => "success",
        Warning => "warning",
        Error => "error",
    }
}

/// A toast one of the core's events makes (state/event_toasts.rs): its text, kind and how long it stays.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EventToast {
    pub text: String,
    pub kind: Option<ToastKind>,
    pub duration_ms: Option<i64>,
}

/// The longest the main window's page holds its event toasts back (a core that never answers for its notices).
pub const EVENT_TOAST_HOLD_MAX_MS: u64 = 15_000;

type HeldToast = Box<dyn FnOnce()>;

/// Event toasts (and dialogs) held back while the page waits for its parked notices (hold_event_toasts), or `None`.
static HELD_EVENT_TOASTS: WindowLocal<RefCell<Option<Vec<HeldToast>>>> =
    WindowLocal::new(|| RefCell::new(None));
static HOLD_TIMER: WindowLocal<Cell<Option<Timer>>> = WindowLocal::new(|| Cell::new(None));

/// The main window's page, from its first line until its parked notices arrived (the core's window park): the core
/// keeps the notice events (playout_shared::parked_notices) as notices until the page asks for them and may also send
/// them live, so their live toasts wait here and release_event_toasts decides. Every show_event_toast caller is a
/// notice event's listener (state/event_toasts.rs notice_toast). `None` holds them for [`EVENT_TOAST_HOLD_MAX_MS`].
pub fn hold_event_toasts(max_ms: Option<u64>) {
    if HELD_EVENT_TOASTS.with_ref(Option::is_some) {
        return;
    }
    HELD_EVENT_TOASTS.set(Some(Vec::new()));
    HOLD_TIMER.set(Some(rt::set_timeout(
        max_ms.unwrap_or(EVENT_TOAST_HOLD_MAX_MS),
        || release_event_toasts(true),
    )));
}

/// The page's notices arrived: the toasts held meanwhile are shown (`show_held`, when the core kept no notices: a page
/// not loaded by a return from parking) or dropped (they are among the notices, shown from those). Once; later calls
/// do nothing.
pub fn release_event_toasts(show_held: bool) {
    let held = HELD_EVENT_TOASTS.take();
    rt::clear_timeout(HOLD_TIMER.replace(None));
    if show_held {
        for show in held.into_iter().flatten() {
            show();
        }
    }
}

/// Show what a notice event makes in the main window (a toast, the launch error's dialog) now, or once the page's
/// parked notices arrived when the core may have kept the event as one of them (hold_event_toasts).
pub fn show_for_notice_event(show: impl FnOnce() + 'static) {
    if HELD_EVENT_TOASTS.with_ref(Option::is_some) {
        HELD_EVENT_TOASTS.with_mut(|held| held.get_or_insert_default().push(Box::new(show)));
    } else {
        show();
    }
}

/// Show an event's toast at once, held back or not (the parked notices' replay).
pub fn show_event_toast_now(notice: Option<EventToast>) {
    if let Some(notice) = notice {
        UI_STORE.toast(&notice.text, notice.kind, notice.duration_ms);
    }
}

/// Show an event's toast, if it makes one (held back while the page waits for its parked notices).
pub fn show_event_toast(notice: Option<EventToast>) {
    if notice.is_some() {
        show_for_notice_event(move || show_event_toast_now(notice));
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Toast {
    pub id: i64,
    pub text: String,
    pub kind: ToastKind,
    pub created_at: i64,
    /// Auto-dismiss delay; ToastHost removes the toast after it.
    pub duration_ms: i64,
}

ui_string_enum! {
    InputMethod {
        Gamepad => "gamepad",
        Keyboard => "keyboard",
        Mouse => "mouse",
        Touch => "touch",
    }
}

/// [`LibraryFilters`], its patch (`Partial<LibraryFilters>`) and the spread of one over the other.
macro_rules! library_filters {
    ($( $(#[$m:meta])* $field:ident: $ty:ty, )+) => {
        /// The Library view: the shown tab and its filters and sort (copied from the tab, and saved back to it:
        /// state/library_tabs.rs), plus the search, which is the view's only.
        #[derive(Debug, Clone, PartialEq)]
        pub struct LibraryFilters {
            $( $(#[$m])* pub $field: $ty, )+
        }

        /// `Partial<LibraryFilters>`: the fields to change.
        #[derive(Debug, Clone, Default, PartialEq)]
        pub struct LibraryFiltersPatch {
            $( pub $field: Option<$ty>, )+
        }

        impl LibraryFiltersPatch {
            /// `{ ...filters, ...patch }`.
            pub fn apply_to(self, filters: &mut LibraryFilters) {
                $(
                    if let Some(value) = self.$field {
                        filters.$field = value;
                    }
                )+
            }
        }
    };
}

library_filters! {
    tab: String,
    query: String,
    sort: LibrarySort,
    /// The sort order turned around (its menu entry picked again): Z to A, oldest first, smallest first.
    sort_reversed: bool,
    /// The playable-first button (beside the search): playable games before the rest, each part in the sort's order.
    playable_first: bool,
    /// Filters > Platform: the platform ids picked (consoles and other systems); empty = every platform.
    platforms: Vec<String>,
    /// Filters > Genre: the genres picked (a game with any of them shows); empty = every genre.
    genres: Vec<String>,
    /// Filters > Tags: the TAG_FILTERS ids picked (lib/steam_tags.rs; a game with any of them shows); empty = every
    /// game.
    tags: Vec<String>,
    /// Filters > Platform, below the line: the stores picked (source ids, lib/store_filters.rs; a card with a copy
    /// from any of them shows).
    stores: Vec<String>,
    /// Filters > Release: the RELEASE_ERAS ids picked (lib/release_eras.rs); empty = every year.
    eras: Vec<String>,
    /// Filters > Size: the SIZE_BUCKETS ids picked (lib/install_size.rs); empty = every size.
    sizes: Vec<String>,
    /// Filters > H.L.T.B.: the HLTB_BUCKETS ids picked (lib/hltb.rs); empty = every time.
    hltb: Vec<String>,
    /// Filters > Difficulty: the levels picked (playout_shared::difficulty DIFFICULTY_IDS); empty = every level.
    difficulty: Vec<String>,
    /// Filters > Reviews: the REVIEW_BANDS ids picked (lib/reviews.rs); empty = every game.
    reviews: Vec<String>,
    /// Filters > Controls: the CONTROLS_FILTERS ids picked (lib/controls.rs); empty = any controls.
    controls: Vec<String>,
    /// Filters > Local Multiplayer: 'local-all' and player counts (lib/local_multiplayer.rs); empty = any.
    players: Vec<String>,
    /// Filters > Online Multiplayer: 'online-all', 'coop', 'pvp' (lib/online_multiplayer.rs); empty = any.
    online: Vec<String>,
    /// Filters > Hidden: show the hidden games instead of the visible ones.
    hidden: bool,
    /// Filters > Favorites: only favourite games.
    favorites: bool,
    /// Filters > Recompilations: only games with a recompilation available.
    recomp: bool,
    /// A game page's developer buttons: games by any of these developers (case-insensitive); empty = any.
    developers: Vec<String>,
    /// A game page's publisher buttons: games by any of these publishers (case-insensitive); empty = any.
    publishers: Vec<String>,
    /// Filters > Custom: the user's filters picked (settings.library.custom_filters ids); empty = every game.
    custom: Vec<String>,
}

/// DEFAULT_LIBRARY_FILTERS.
///
/// PORT-NOTE: `Default` instead of a constant, which cannot hold a `String`.
impl Default for LibraryFilters {
    fn default() -> Self {
        Self {
            tab: LIBRARY_ALL_TAB.to_string(),
            query: String::new(),
            sort: LibrarySort::TitleAsc,
            sort_reversed: false,
            playable_first: true,
            platforms: Vec::new(),
            genres: Vec::new(),
            tags: Vec::new(),
            stores: Vec::new(),
            eras: Vec::new(),
            sizes: Vec::new(),
            hltb: Vec::new(),
            difficulty: Vec::new(),
            reviews: Vec::new(),
            controls: Vec::new(),
            players: Vec::new(),
            online: Vec::new(),
            hidden: false,
            favorites: false,
            recomp: false,
            developers: Vec::new(),
            publishers: Vec::new(),
            custom: Vec::new(),
        }
    }
}

/// The card the Library focuses once it is interactive ([`UiState::library_focus_request`]).
#[derive(Debug, Clone, PartialEq)]
pub struct LibraryFocusRequest {
    pub game_id: String,
    /// Tells repeated requests apart.
    pub n: i64,
}

/// A Settings request the Library's Settings tab shows ([`UiState::settings_tab_request`]).
#[derive(Debug, Clone, PartialEq)]
pub struct SettingsTabRequest {
    pub section: Option<String>,
    /// Tells repeated requests apart.
    pub n: i64,
}

/// A host address for Settings › Streaming's pair form ([`UiState::pairing_request`]).
#[derive(Debug, Clone, PartialEq)]
pub struct PairingRequest {
    pub address: String,
    /// Tells repeated requests apart.
    pub n: i64,
}

/// The options menu open over a cover ([`UiState::cover_menu`]).
#[derive(Debug, Clone, PartialEq)]
pub struct CoverMenu {
    pub game_id: String,
    pub focus_key: String,
}

#[derive(Debug, Clone)]
pub struct UiState {
    /// The Library (PlayOut's only full-screen view) can show: its saved tabs are restored and the last session's tab
    /// is active (state/library_tabs.rs restore_library_tabs). Until then the app shows a loading screen, so no other
    /// tab flashes.
    pub library_ready: bool,
    pub library: LibraryFilters,
    /// Control last focused in each Library tab (tab id -> game id of the card, or the focus key of a store-accounts
    /// control on the Settings tab), so switching back lands on the same one.
    pub library_focus: Shared<IndexMap<String, String>>,
    /// Each Library tab's scroll (tab id -> top row's game and offset), so switching back opens scrolled the same.
    pub library_scroll: Shared<IndexMap<String, LibraryScrollPosition>>,
    /// The card the Library focuses once it is interactive (show_in_library).
    pub library_focus_request: Option<LibraryFocusRequest>,
    pub modals: Shared<Vec<OpenModal>>,
    /// A Settings request the Library's Settings tab shows (its section, then focus).
    pub settings_tab_request: Option<SettingsTabRequest>,
    /// A host address for Settings › Streaming's pair form (the first-start prompt).
    pub pairing_request: Option<PairingRequest>,
    /// Settings modals mounted right now, the one playing its exit animation included (it left `modals` already):
    /// the Library's Settings tab, which uses the same focus keys, mounts only while this is 0.
    pub settings_modals_mounted: i32,
    pub toasts: Shared<Vec<Toast>>,
    /// The game of the last focused card (the Library's hero backdrop follows it).
    pub focused_game_id: Option<String>,
    pub input_method: InputMethod,
    /// The options menu (Y) open over a cover: the game and the focus key of the card it was opened on, which the
    /// menu is placed over and gives focus back to.
    pub cover_menu: Option<CoverMenu>,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            library_ready: false,
            library: LibraryFilters::default(),
            library_focus: Shared::default(),
            library_scroll: Shared::default(),
            library_focus_request: None,
            modals: Shared::default(),
            settings_tab_request: None,
            pairing_request: None,
            settings_modals_mounted: 0,
            toasts: Shared::default(),
            focused_game_id: None,
            input_method: InputMethod::Gamepad,
            cover_menu: None,
        }
    }
}

static NEXT_ID: WindowLocal<Cell<i64>> = WindowLocal::new(|| Cell::new(1));

/// `nextId++`.
fn next_id() -> i64 {
    let id = NEXT_ID.get();
    NEXT_ID.set(id + 1);
    id
}

fn apply_input_method_attribute(method: InputMethod) {
    NodeRef::html().set_data("inputMethod", Some(method.as_str()));
}

fn same_modal(a: &Modal, b: &Modal) -> bool {
    match (a, b) {
        (Modal::Detail { game_id: a }, Modal::Detail { game_id: b }) => a == b,
        (Modal::Settings { section: a }, Modal::Settings { section: b }) => a == b,
        (Modal::Recomp { game_id: a, .. }, Modal::Recomp { game_id: b, .. }) => a == b,
        (Modal::LaunchChooser { game_id: a }, Modal::LaunchChooser { game_id: b }) => a == b,
        (
            Modal::SteamDlc { game_id, mode },
            Modal::SteamDlc {
                game_id: other_game,
                mode: other_mode,
            },
        ) => game_id == other_game && mode == other_mode,
        (Modal::RecompImage { offer: a }, Modal::RecompImage { offer: b }) => a.key == b.key,
        (Modal::RecompHeld { item: a }, Modal::RecompHeld { item: b }) => a.hold_id == b.hold_id,
        (Modal::LaunchError { .. } | Modal::Confirm { .. }, _) => false,
        _ => a.type_() == b.type_(),
    }
}

pub static UI_STORE: StoreApi<UiState> = create(UiState::default);

/// `useUiStore(selector)`.
pub fn use_ui_store<S: PartialEq + 'static>(selector: impl Fn(&UiState) -> S + 'static) -> S {
    UI_STORE.use_select(selector)
}

impl StoreApi<UiState> {
    pub fn set_library_filters(&'static self, patch: LibraryFiltersPatch) {
        self.set_state(|s| patch.apply_to(&mut s.library));
    }

    pub fn remember_library_focus(&'static self, tab: &str, game_id: &str) {
        self.set_state_if(|s| {
            if s.library_focus.get(tab).is_some_and(|id| id == game_id) {
                return false;
            }
            s.library_focus = s.library_focus.updated(|focus| {
                focus.insert(tab.to_string(), game_id.to_string());
            });
            true
        });
    }

    pub fn remember_library_scroll(
        &'static self,
        tab: &str,
        position: Option<LibraryScrollPosition>,
    ) {
        self.set_state_if(|s| {
            if s.library_scroll.get(tab) == position.as_ref() {
                return false;
            }
            s.library_scroll = s.library_scroll.updated(|scroll| {
                match position {
                    Some(position) => scroll.insert(tab.to_string(), position),
                    None => scroll.shift_remove(tab),
                };
            });
            true
        });
    }

    /// Show the Library on tab `tab_id` with `view` (its filters and sort: state/library_tabs.rs
    /// show_choice_in_library and toggle_tab_choice, for a chip, developer or publisher pressed on a game's page):
    /// every modal closes, the search is cleared unless `view` has one, and the grid opens on `game_id`'s card. With
    /// `game_id` `None` (the game's card is not on that tab) no card is asked for: the Library keeps its own focus and
    /// the tab's scroll.
    pub fn show_in_library(
        &'static self,
        view: LibraryFiltersPatch,
        game_id: Option<&str>,
        tab_id: &str,
    ) {
        let mut library = LibraryFilters::default();
        view.apply_to(&mut library);
        library.tab = tab_id.to_string();
        self.set_state(|s| {
            s.library = library;
            s.modals = Shared::default();
            let Some(game_id) = game_id else {
                return;
            };
            s.library_focus = s.library_focus.updated(|focus| {
                focus.insert(tab_id.to_string(), game_id.to_string());
            });
            // The tab opens on that game, not scrolled where it was left.
            s.library_scroll = s.library_scroll.updated(|scroll| {
                scroll.shift_remove(tab_id);
            });
            s.library_focus_request = Some(LibraryFocusRequest {
                game_id: game_id.to_string(),
                n: next_id(),
            });
        });
    }

    pub fn clear_library_focus_request(&'static self) {
        self.set_state_if(|s| s.library_focus_request.take().is_some());
    }

    /// Push a modal; returns its id. Opening the same modal that is already on top is a no-op (returns its id). The
    /// Settings modal is not opened while the Library shows its Settings tab, which is the same menu: the request goes
    /// to the tab instead (`settings_tab_request`) and 0 is returned.
    pub fn open_modal(&'static self, modal: Modal) -> i64 {
        let state = self.get_state();
        if let Modal::Settings { section } = &modal {
            if state.library.tab == LIBRARY_SETTINGS_TAB {
                let request = SettingsTabRequest {
                    section: section.clone(),
                    n: next_id(),
                };
                self.set_state(|s| s.settings_tab_request = Some(request));
                return 0;
            }
        }
        if let Some(top) = state
            .modals
            .last()
            .filter(|top| same_modal(&top.modal, &modal))
        {
            return top.id;
        }
        let id = next_id();
        self.set_state(|s| {
            s.modals = s.modals.updated(|modals| {
                modals.push(OpenModal { id, modal });
            });
        });
        id
    }

    pub fn note_settings_modal(&'static self, delta: i32) {
        self.set_state(|s| {
            s.settings_modals_mounted = (s.settings_modals_mounted + delta).max(0);
        });
    }

    pub fn clear_settings_tab_request(&'static self) {
        self.set_state_if(|s| s.settings_tab_request.take().is_some());
    }

    pub fn request_pairing(&'static self, address: &str) {
        self.set_state(|s| {
            s.pairing_request = Some(PairingRequest {
                address: address.to_string(),
                n: next_id(),
            });
        });
    }

    pub fn clear_pairing_request(&'static self) {
        self.set_state_if(|s| s.pairing_request.take().is_some());
    }

    /// Close the top modal, or the given one.
    pub fn close_modal(&'static self, id: Option<i64>) {
        self.set_state_if(|s| {
            if s.modals.is_empty() {
                return false;
            }
            s.modals = s.modals.updated(|modals| match id {
                None => {
                    modals.pop();
                }
                Some(id) => modals.retain(|open| open.id != id),
            });
            true
        });
    }

    pub fn close_all(&'static self) {
        self.set_state(|s| s.modals = Shared::default());
    }

    /// Show a toast; returns its id. `None`: an info toast, for the default duration of 4 s (6 s for errors).
    pub fn toast(
        &'static self,
        text: &str,
        kind: Option<ToastKind>,
        duration_ms: Option<i64>,
    ) -> i64 {
        let id = next_id();
        let kind = kind.unwrap_or_default();
        let toast = Toast {
            id,
            text: text.to_string(),
            kind,
            created_at: rt::date_now(),
            duration_ms: duration_ms.unwrap_or(if kind == ToastKind::Error { 6000 } else { 4000 }),
        };
        self.set_state(|s| {
            s.toasts = s.toasts.updated(|toasts| {
                toasts.drain(..toasts.len().saturating_sub(4));
                toasts.push(toast);
            });
        });
        id
    }

    pub fn dismiss_toast(&'static self, id: i64) {
        self.set_state(|s| {
            s.toasts = s
                .toasts
                .updated(|toasts| toasts.retain(|toast| toast.id != id));
        });
    }

    pub fn set_cover_menu(&'static self, menu: Option<CoverMenu>) {
        self.set_state(|s| s.cover_menu = menu);
    }

    pub fn set_focused_game(&'static self, id: Option<&str>) {
        self.set_state_if(|s| {
            if s.focused_game_id.as_deref() == id {
                return false;
            }
            s.focused_game_id = id.map(str::to_string);
            true
        });
    }

    pub fn set_input_method(&'static self, method: InputMethod) {
        if self.with(|s| s.input_method == method) {
            return;
        }
        apply_input_method_attribute(method);
        self.set_state(|s| s.input_method = method);
    }
}

/// What importing the module did: the input method goes on `<html>`. Runs once per window.
pub fn init() {
    static DONE: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));
    if DONE.replace(true) {
        return;
    }
    apply_input_method_attribute(UI_STORE.with(|s| s.input_method));
}

/// The modal currently on top of the stack, if any.
pub fn top_modal() -> Option<OpenModal> {
    UI_STORE.with(|s| s.modals.last().cloned())
}

/// Hook: true when at least one modal is open.
pub fn use_modal_open() -> bool {
    use_ui_store(|s| !s.modals.is_empty())
}
