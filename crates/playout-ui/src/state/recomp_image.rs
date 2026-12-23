//! "Delete the original disc image?" and the test run after a Delete: the questions waiting, their choices and their
//! words. The port of state/recompImage.ts.
//!
//! Importing the module subscribed to 'recomp:image-offers' and 'recomp:held-images' and kept the Not now choices for the
//! run: [`init`].

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use indexmap::IndexMap;
use playout_shared::recomp::{
    RecompDeleteChoice, RecompHeldImage, RecompHeldState, RecompImageOffer, RecompOriginalImage,
    RecompUnpackedFolder,
};
use playout_shared::translate_vars;
use playout_shared::types::{PlayOutEvent, PlayOutEventName, RecompHeldImagesPayloadNote};

use super::ui::{EventToast, ToastKind};
use crate::api::client::api;
use crate::api_ctx;
use crate::i18n::{t, tv};
use crate::lib::format::intl::is_js_whitespace;
use crate::lib::log::{create_log, Log};
use crate::lib::platforms::locale_compare;
use crate::lib::run_flags::{run_list, set_run_list};
use crate::react::Unsubscribe;
use crate::store::{create, Shared, StoreApi};
use crate::window_local::WindowLocal;

const LOG: Log = create_log("recomp-image");

/// The run lists (lib/run_flags.rs) the Not now choices are kept in.
const OFFERS_DISMISSED: &str = "recomp-image-dismissed";
const HELD_DISMISSED: &str = "recomp-held-dismissed";

/// Store a store's `dismissed` list for the run whenever it changes.
fn keep_dismissed_for_the_run<S: 'static>(
    store: &'static StoreApi<S>,
    dismissed: fn(&S) -> &Shared<Vec<String>>,
    key: &'static str,
) {
    // Never stopped: it lives as long as the window.
    let _ = store.subscribe(move |s, prev| {
        if dismissed(s) != dismissed(prev) {
            set_run_list(key, dismissed(s));
        }
    });
}

/// "Delete the original disc image?" (the core's recomp/image_offer): the questions the core has waiting
/// ('recomp:image-offers' and `get_recomp_image_offers`), asked one at a time by App (RecompImageDialog). A question
/// closed with B / Escape ("Not now") or answered is not asked again this session; an unanswered one comes back at
/// PlayOut's next start.
#[derive(Debug, Clone, PartialEq)]
pub struct RecompImageState {
    pub offers: Shared<Vec<RecompImageOffer>>,
    /// Keys not to ask again this session (answered, or closed with Not now).
    pub dismissed: Shared<Vec<String>>,
    /// The Delete dropdown's choice to open a question with (the Recompilation page's own dropdown picked it).
    pub choices: Shared<IndexMap<String, RecompDeleteChoice>>,
    /// The Recompilation page's choice for a recompilation's question while its ask is under way: the core sends the
    /// question (and App may open it) before the ask's reply names its key.
    pub asking: Shared<IndexMap<String, RecompDeleteChoice>>,
}

pub static RECOMP_IMAGE_STORE: StoreApi<RecompImageState> = create(|| RecompImageState {
    offers: Shared::default(),
    dismissed: Shared::new(run_list(OFFERS_DISMISSED)),
    choices: Shared::default(),
    asking: Shared::default(),
});

/// `useRecompImageStore(selector)`.
pub fn use_recomp_image_store<S: PartialEq + 'static>(
    selector: impl Fn(&RecompImageState) -> S + 'static,
) -> S {
    RECOMP_IMAGE_STORE.use_select(selector)
}

/// Read the waiting questions (PlayOut's start).
pub async fn load_recomp_image_offers() {
    match api().get_recomp_image_offers().await {
        Ok(offers) => RECOMP_IMAGE_STORE.set_state(|s| s.offers = Shared::new(offers)),
        Err(err) => LOG.warn(format_args!("getRecompImageOffers failed: {err}")),
    }
}

/// Do not ask `key` again this session.
pub fn dismiss_recomp_image_offer(key: &str) {
    RECOMP_IMAGE_STORE.set_state_if(|s| dismiss(&mut s.dismissed, key));
}

/// Add `key` to a `dismissed` list; false when it was there already.
fn dismiss(dismissed: &mut Shared<Vec<String>>, key: &str) -> bool {
    if dismissed.iter().any(|k| k == key) {
        return false;
    }
    *dismissed = dismissed.updated(|list| list.push(key.to_string()));
    true
}

/// Ask `key` again (the Recompilation page's "Delete…" brought it back), opening with `choice` picked in its Delete
/// dropdown when given.
pub fn undismiss_recomp_image_offer(key: &str, choice: Option<RecompDeleteChoice>) {
    RECOMP_IMAGE_STORE.set_state(|s| {
        if s.dismissed.iter().any(|k| k == key) {
            s.dismissed = s.dismissed.updated(|list| list.retain(|k| k != key));
        }
        if let Some(choice) = choice {
            s.choices = s.choices.updated(|choices| {
                choices.insert(key.to_string(), choice);
            });
        }
    });
}

/// The Recompilation page asks about recompilation `recomp_id` with `choice` picked: set before the ask so a question
/// that opens before its reply opens with that choice; `None` clears it (the ask finished or failed).
pub fn set_recomp_image_asking(recomp_id: &str, choice: Option<RecompDeleteChoice>) {
    RECOMP_IMAGE_STORE.set_state(|s| {
        s.asking = s.asking.updated(|asking| match choice {
            Some(choice) => {
                asking.insert(recomp_id.to_string(), choice);
            }
            None => {
                asking.shift_remove(recomp_id);
            }
        });
    });
}

/// The choice question `offer` opens with when the Recompilation page picked one (the ask under way first).
pub fn wanted_delete_choice(
    s: &RecompImageState,
    offer: &RecompImageOffer,
) -> Option<RecompDeleteChoice> {
    s.asking
        .get(&offer.recomp_id)
        .or_else(|| s.choices.get(&offer.key))
        .copied()
}

/// What Delete sends: the choice the player sees when the question still offers it; `None` when it no longer does (the
/// question changed while open: nothing is sent and the choice starts over).
pub fn delete_to_send(
    options: &[RecompDeleteOption],
    choice: RecompDeleteChoice,
) -> Option<RecompDeleteChoice> {
    options.iter().any(|o| o.value == choice).then_some(choice)
}

/// The question to ask next: the oldest one not dismissed this session.
pub fn next_recomp_image_offer(
    offers: &[RecompImageOffer],
    dismissed: &[String],
) -> Option<RecompImageOffer> {
    // The first of the oldest ones, as the original's stable sort gave.
    offers
        .iter()
        .filter(|o| !dismissed.contains(&o.key))
        .min_by(|a, b| locale_compare(&a.at, &b.at))
        .cloned()
}

/// One entry of the Delete dropdown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecompDeleteOption {
    pub value: RecompDeleteChoice,
    pub label: String,
}

/// A name that is there (`Some` and not empty), as the original's truthiness checks read it.
fn filled(name: Option<&str>) -> Option<&str> {
    name.filter(|name| !name.is_empty())
}

/// The Delete dropdown's entries for what may go: the disc image (first: the default), the unpacked game folder, or
/// both. One entry when only one of them may go (no dropdown is shown then).
pub fn recomp_delete_options(
    file_name: Option<&str>,
    folder: Option<&RecompUnpackedFolder>,
) -> Vec<RecompDeleteOption> {
    let has_file = filled(file_name).is_some();
    let mut out = Vec::new();
    if has_file {
        out.push(RecompDeleteOption {
            value: RecompDeleteChoice::Delete,
            label: t("state.recompImage.delete.image"),
        });
    }
    if folder.is_some() {
        out.push(RecompDeleteOption {
            value: RecompDeleteChoice::DeleteFolder,
            label: t("state.recompImage.delete.folder"),
        });
    }
    if has_file && folder.is_some() {
        out.push(RecompDeleteOption {
            value: RecompDeleteChoice::DeleteBoth,
            label: t("state.recompImage.delete.both"),
        });
    }
    out
}

/// The choice a question opens with: the one asked for when it is offered, else the first entry.
pub fn initial_delete_choice(
    options: &[RecompDeleteOption],
    wanted: Option<RecompDeleteChoice>,
) -> RecompDeleteChoice {
    wanted
        .and_then(|wanted| delete_to_send(options, wanted))
        .or_else(|| options.first().map(|o| o.value))
        .unwrap_or(RecompDeleteChoice::Delete)
}

/// The size in words, or nothing (" (7 GB)").
fn sized(size: Option<&str>) -> String {
    filled(size).map_or_else(String::new, |size| format!(" ({size})"))
}

/// The dialog's text: "<Recomp> is ready. Delete the original <file> (<size>)? …", and the unpacked game folder when it
/// is offered too (or alone). `size` / `folder_size`: the image's and the folder's sizes in words.
pub fn recomp_image_message(
    offer: &RecompImageOffer,
    size: Option<&str>,
    folder_size: Option<&str>,
) -> String {
    let folder = offer.folder.as_ref();
    let recomp = &offer.recomp_name;
    let game = &offer.game_title;
    let Some(file) = filled(offer.file_name.as_deref()) else {
        return tv(
            "state.recompImage.folderOnly",
            translate_vars! {
                "recomp" => recomp,
                "game" => game,
                "folder" => folder
                    .map_or_else(|| t("state.recompImage.unpackedFolder"), |f| f.path.clone()),
                "size" => sized(folder_size),
            },
        );
    };
    let extra = offer.files.len() as i64 - 1;
    let what = if extra > 0 {
        tv(
            "state.recompImage.fileAndMore",
            translate_vars! { "file" => file, "count" => extra },
        )
    } else {
        file.to_string()
    };
    let image = tv(
        "state.recompImage.ready",
        translate_vars! { "recomp" => recomp, "what" => what, "size" => sized(size), "game" => game },
    );
    match folder {
        Some(folder) => tv(
            "state.recompImage.readyWithFolder",
            translate_vars! {
                "image" => image,
                "folder" => &folder.path,
                "size" => sized(folder_size),
            },
        ),
        None => image,
    }
}

/// The text beside "Delete…" (the Recompilation page's section and Settings › Recompilations' card): what `recomp_name`
/// no longer needs, the disc image and/or the unpacked game folder (`folder_size`: its size in words), and whether the
/// player chose to keep it before.
pub fn original_image_lines(
    recomp_name: &str,
    image: &RecompOriginalImage,
    folder_size: Option<&str>,
) -> Vec<String> {
    // "You chose to keep it before." is a sentence of its own, added after the line's.
    let kept = |text: String, was_kept: bool| -> String {
        if was_kept {
            format!("{text} {}", t("state.recompImage.keptBefore"))
        } else {
            text
        }
    };
    let mut lines = Vec::new();
    if let Some(file) = filled(image.file_name.as_deref()) {
        lines.push(kept(
            tv(
                "state.recompImage.imageLine",
                translate_vars! { "recomp" => recomp_name, "file" => file },
            ),
            image.kept,
        ));
    }
    if let Some(folder) = &image.folder {
        lines.push(kept(
            tv(
                "state.recompImage.folderLine",
                translate_vars! {
                    "recomp" => recomp_name,
                    "folder" => &folder.path,
                    "size" => sized(folder_size),
                },
            ),
            folder.kept,
        ));
    }
    lines
}

// --- The test run after Delete (the core's recomp service and held files) --------------------------------------------

/// Disc images a Delete answer moved aside while the recompilation is started to check it runs without them
/// ('recomp:held-images' and `get_recomp_held_images`). The ones with a verdict are asked one at a time by App
/// (RecompHeldDialog), before any "Delete the original disc image?" question. Not now (B / Escape) skips a verdict for
/// this session; it is asked again at PlayOut's next start (the core keeps the files aside until it is answered).
#[derive(Debug, Clone, PartialEq)]
pub struct RecompHeldStoreState {
    pub items: Shared<Vec<RecompHeldImage>>,
    /// [`held_ask_key`] values not to ask again this session.
    pub dismissed: Shared<Vec<String>>,
}

pub static RECOMP_HELD_STORE: StoreApi<RecompHeldStoreState> = create(|| RecompHeldStoreState {
    items: Shared::default(),
    dismissed: Shared::new(run_list(HELD_DISMISSED)),
});

/// `useRecompHeldStore(selector)`.
pub fn use_recomp_held_store<S: PartialEq + 'static>(
    selector: impl Fn(&RecompHeldStoreState) -> S + 'static,
) -> S {
    RECOMP_HELD_STORE.use_select(selector)
}

/// The toast for a test's outcome (also for one that came while the main window was parked).
pub fn recomp_held_note_toast(note: Option<&RecompHeldImagesPayloadNote>) -> Option<EventToast> {
    note.map(|note| EventToast {
        text: note.message.clone(),
        kind: Some(if note.ok {
            ToastKind::Success
        } else {
            ToastKind::Error
        }),
        duration_ms: None,
    })
}

type NoteListener = Rc<dyn Fn(&RecompHeldImagesPayloadNote)>;

static NOTE_LISTENERS: WindowLocal<RefCell<Vec<(u64, NoteListener)>>> =
    WindowLocal::new(|| RefCell::new(Vec::new()));
static NEXT_NOTE_LISTENER: WindowLocal<Cell<u64>> = WindowLocal::new(|| Cell::new(0));

/// Show a test's outcome (App: a toast); returns the unsubscribe.
pub fn on_recomp_held_note(f: impl Fn(&RecompHeldImagesPayloadNote) + 'static) -> Unsubscribe {
    let id = NEXT_NOTE_LISTENER.get() + 1;
    NEXT_NOTE_LISTENER.set(id);
    NOTE_LISTENERS.with_mut(|listeners| listeners.push((id, Rc::new(f))));
    Box::new(move || {
        let _removed = NOTE_LISTENERS.with_mut(|listeners| {
            let at = listeners.iter().position(|(other, _)| *other == id)?;
            Some(listeners.remove(at))
        });
    })
}

/// Read the held images (PlayOut's start: a test PlayOut did not finish is asked about again).
pub async fn load_recomp_held_images() {
    match api().get_recomp_held_images().await {
        Ok(items) => RECOMP_HELD_STORE.set_state(|s| s.items = Shared::new(items)),
        Err(err) => LOG.warn(format_args!("getRecompHeldImages failed: {err}")),
    }
}

/// One verdict of one hold: a new verdict (after Test again) asks again even after Not now.
pub fn held_ask_key(item: &RecompHeldImage) -> String {
    format!(
        "{}@{}",
        item.hold_id,
        item.decided_at.as_deref().unwrap_or("")
    )
}

/// Do not ask this verdict again this session.
pub fn dismiss_recomp_held(item: &RecompHeldImage) {
    let key = held_ask_key(item);
    RECOMP_HELD_STORE.set_state_if(|s| dismiss(&mut s.dismissed, &key));
}

/// The held image to ask about next: the oldest with a verdict (not testing) not dismissed this session.
pub fn next_recomp_held(
    items: &[RecompHeldImage],
    dismissed: &[String],
) -> Option<RecompHeldImage> {
    items
        .iter()
        .filter(|i| i.state != RecompHeldState::Testing && !dismissed.contains(&held_ask_key(i)))
        .min_by(|a, b| locale_compare(&a.at, &b.at))
        .cloned()
}

/// What was moved aside, in words ("Game.iso", "C:\…\game", or both).
pub fn held_what(item: &RecompHeldImage) -> String {
    match (
        filled(item.file_name.as_deref()),
        filled(item.folder.as_deref()),
    ) {
        (Some(file), Some(folder)) => tv(
            "state.recompHeld.both",
            translate_vars! { "file" => file, "folder" => folder },
        ),
        (Some(one), None) | (None, Some(one)) => one.to_string(),
        (None, None) => t("state.recompHeld.files"),
    }
}

/// The held dialog's title and text ([`recomp_held_message`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecompHeldMessage {
    pub title: String,
    pub message: String,
}

/// The reason without its closing period (it is put in a sentence): `text.replace(/[.\s]+$/, '')`.
fn bare(text: &str) -> &str {
    text.trim_end_matches(|c: char| c == '.' || is_js_whitespace(c))
}

/// The held dialog's title and text, by verdict.
pub fn recomp_held_message(item: &RecompHeldImage) -> RecompHeldMessage {
    let what = held_what(item);
    // A disc image puts its game card back when restored (`game`); a game folder alone does not.
    let image = filled(item.file_name.as_deref()).is_some();
    let recomp = &item.recomp_name;
    let game = &item.game_title;
    // The core's reason comes first, as a sentence of its own.
    let reason = filled(item.reason.as_deref())
        .map_or_else(String::new, |reason| format!("{}. ", bare(reason)));
    match item.state {
        RecompHeldState::Crashed => RecompHeldMessage {
            title: if image {
                t("state.recompHeld.crashed.titleImage")
            } else {
                t("state.recompHeld.crashed.titleFolder")
            },
            message: reason
                + &if image {
                    tv(
                        "state.recompHeld.crashed.messageImage",
                        translate_vars! { "recomp" => recomp, "what" => what, "game" => game },
                    )
                } else {
                    tv(
                        "state.recompHeld.crashed.messageFolder",
                        translate_vars! { "recomp" => recomp, "what" => what },
                    )
                },
        },
        RecompHeldState::Passed => RecompHeldMessage {
            title: t("state.recompHeld.passed.title"),
            message: reason
                + &if image {
                    tv(
                        "state.recompHeld.passed.messageImage",
                        translate_vars! { "what" => what, "game" => game },
                    )
                } else {
                    tv(
                        "state.recompHeld.passed.messageFolder",
                        translate_vars! { "what" => what },
                    )
                },
        },
        RecompHeldState::Interrupted => RecompHeldMessage {
            title: if image {
                t("state.recompHeld.interrupted.titleImage")
            } else {
                t("state.recompHeld.interrupted.titleFolder")
            },
            message: {
                let why = item
                    .reason
                    .clone()
                    .unwrap_or_else(|| t("state.recompHeld.interrupted.closed"));
                tv(
                    "state.recompHeld.interrupted.message",
                    translate_vars! { "what" => what, "recomp" => recomp, "reason" => bare(&why) },
                )
            },
        },
        RecompHeldState::NotTested | RecompHeldState::Testing => RecompHeldMessage {
            title: if image {
                t("state.recompHeld.notStarted.titleImage")
            } else {
                t("state.recompHeld.notStarted.titleFolder")
            },
            message: {
                let why = item
                    .reason
                    .clone()
                    .unwrap_or_else(|| t("state.recompHeld.notStarted.notStarted"));
                tv(
                    "state.recompHeld.notStarted.message",
                    translate_vars! { "recomp" => recomp, "what" => what, "reason" => bare(&why) },
                )
            },
        },
    }
}

/// What importing the module did: keep the Not now choices for the run and follow the core's lists. Runs once per
/// window.
pub fn init() {
    static DONE: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));
    if DONE.replace(true) {
        return;
    }
    // "This session" is the run of PlayOut, not the page: a return from parking (the core's window park) loads the page
    // again, and a question closed with Not now must not come back after every game. Kept like the once-a-run flags.
    keep_dismissed_for_the_run(&RECOMP_IMAGE_STORE, |s| &s.dismissed, OFFERS_DISMISSED);
    keep_dismissed_for_the_run(&RECOMP_HELD_STORE, |s| &s.dismissed, HELD_DISMISSED);

    // Never stopped: they live as long as the window.
    let _ = api_ctx::on(PlayOutEventName::RecompImageOffers, |event| {
        let PlayOutEvent::RecompImageOffers(payload) = event else {
            return;
        };
        RECOMP_IMAGE_STORE.set_state(|s| s.offers = Shared::new(payload.offers.clone()));
    });
    let _ = api_ctx::on(PlayOutEventName::RecompHeldImages, |event| {
        let PlayOutEvent::RecompHeldImages(payload) = event else {
            return;
        };
        RECOMP_HELD_STORE.set_state(|s| s.items = Shared::new(payload.items.clone()));
        if let Some(note) = &payload.note {
            for (_, listener) in NOTE_LISTENERS.cloned() {
                listener(note);
            }
        }
    });
}
