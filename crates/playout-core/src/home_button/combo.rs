use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use playout_shared::overlay::{buttons_of, mask_of, ComboCaptureEvent, PadButton, PadInfo};

use crate::i18n::t_main;

/// The clock of a [`ComboMatcher`]: now, in milliseconds.
pub type ComboClock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// `Date.now()`.
pub(crate) fn date_now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PadPhase {
    /// Waiting for a press.
    Idle,
    /// Completed at `since`, waiting for the hold time.
    Holding,
    /// Until released.
    Fired,
}

#[derive(Debug, Clone, Copy)]
struct PadState {
    prev: u32,
    phase: PadPhase,
    since: i64,
}

/// The options of [`create_combo_matcher`].
#[derive(Clone, Default)]
pub struct CreateComboMatcherOptions {
    pub combo: Vec<PadButton>,
    /// How long the completed combo must stay held, ms. Negative or not a number: none.
    pub hold_ms: f64,
    /// Default: the system clock.
    pub now: Option<ComboClock>,
}

/// The home combo matcher (docs/home-overlay.md, "Controller buttons"). Pure: it is fed every pad report and says
/// when the combo completes.
///
/// - A combo fires on the press that completes it: every combo button held on ONE pad (two pads holding half each
///   never count) and at least one of them pressed since the last report. Extra buttons held alongside are allowed.
/// - With a hold time the completed combo must stay held that long. Reports only arrive when buttons change, so the
///   caller asks `pending_until()` and calls `update` again at that time with the same pads.
/// - Once fired it cannot fire again until one of its buttons is released, so holding Guide opens the overlay once.
/// - A pad seen for the first time is taken as it is: buttons it already holds were not "just pressed". This keeps
///   the Guide press that turns an Xbox pad on (and connects it) from opening the overlay.
/// - A pad that disconnects forgets its state.
pub struct ComboMatcher {
    combo: u32,
    hold_ms: f64,
    now: ComboClock,
    state: HashMap<String, PadState>,
}

pub fn create_combo_matcher(options: CreateComboMatcherOptions) -> ComboMatcher {
    let hold_ms = if options.hold_ms.is_finite() {
        options.hold_ms.max(0.0)
    } else {
        0.0
    };
    ComboMatcher {
        combo: mask_of(&options.combo),
        hold_ms,
        now: options.now.unwrap_or_else(|| Arc::new(date_now)),
        state: HashMap::new(),
    }
}

impl ComboMatcher {
    /// Feed the pads as reported now (`t`: None = the clock); true exactly once per completed press.
    pub fn update(&mut self, pads: &[PadInfo], t: Option<i64>) -> bool {
        let t = t.unwrap_or_else(|| (self.now)());
        let combo = self.combo;
        let mut fired = false;
        let mut seen: HashSet<&str> = HashSet::new();
        for pad in pads {
            seen.insert(pad.id.as_str());
            let mask = pad.buttons;
            let s = self.state.entry(pad.id.clone()).or_insert(PadState {
                prev: mask,
                phase: PadPhase::Idle,
                since: 0,
            });
            if combo == 0 {
                s.prev = mask;
                continue;
            }
            let held = (mask & combo) == combo;
            let just_pressed = (mask & !s.prev & combo) != 0;
            s.prev = mask;
            if !held {
                s.phase = PadPhase::Idle;
                continue;
            }
            if s.phase == PadPhase::Idle && just_pressed {
                s.phase = PadPhase::Holding;
                s.since = t;
            }
            if s.phase == PadPhase::Holding && (t - s.since) as f64 >= self.hold_ms {
                s.phase = PadPhase::Fired;
                fired = true;
            }
        }
        self.state.retain(|id, _| seen.contains(id.as_str()));
        fired
    }

    /// When a held combo will complete its hold (ms, the `now` clock), or None when none is waiting.
    // PORT-NOTE: a whole millisecond (a hold time with a fraction is rounded up, so the caller is never early).
    pub fn pending_until(&self) -> Option<i64> {
        self.state
            .values()
            .filter(|s| s.phase == PadPhase::Holding)
            .map(|s| s.since + self.hold_ms.ceil() as i64)
            .min()
    }
}

/// The most buttons a combo may have (the settings schema's limit).
pub const MAX_COMBO_BUTTONS: usize = 4;

/// Whether a recorded combo can be the home button. More than 4 buttons is over the settings' limit, and a single
/// button other than Guide (Home) is one games use all the time (pressing B to back out of the capture would make B
/// open the overlay in every game).
///
/// PORT-NOTE: TypeScript's `{ ok: true } | { ok: false, reason }` is a `Result`: `Err` carries the reason.
pub fn validate_combo(buttons: &[PadButton]) -> Result<(), String> {
    if buttons.is_empty() {
        return Err(t_main("mainApp.combo.pressOne", None));
    }
    if buttons.len() > MAX_COMBO_BUTTONS {
        return Err(t_main("mainApp.combo.atMostFour", None));
    }
    if buttons.len() == 1 && buttons[0] != PadButton::Guide {
        return Err(t_main("mainApp.combo.single", None));
    }
    Ok(())
}

/// Settings' "Press new buttons": records the buttons the user holds together.
///
/// The first pad that presses something owns the capture; its held buttons accumulate (pressing LB, then adding RB
/// records both) and the capture is done when that pad releases everything. At most 4 buttons are kept: the first
/// four pressed (several in one report count in button order); later ones are ignored. Pads that already hold
/// buttons when the capture starts (the A press that clicked "Press new buttons") are ignored until they release all
/// their buttons. The owner disconnecting starts over.
///
/// A recorded combo that `validate_combo` refuses (a single button other than Guide, such as B pressed to back out)
/// ends the capture with `{ held: [], done: [] }`: an empty `done` means cancelled/rejected, and nothing is saved.
/// The reason is in `rejected` (ComboCaptureEvent in shared/overlay has no field for it).
#[derive(Debug, Default)]
pub struct ComboCapture {
    blocked: HashSet<String>,
    known: HashSet<String>,
    owner: Option<String>,
    union: u32,
    finished: bool,
    rejected: Option<String>,
}

pub fn create_combo_capture() -> ComboCapture {
    ComboCapture::default()
}

impl ComboCapture {
    /// True once the capture ended, recorded or rejected (further feeds return None).
    pub fn finished(&self) -> bool {
        self.finished
    }

    /// Why the recorded buttons were refused (the capture then ended with an empty done), else None.
    pub fn rejected(&self) -> Option<&str> {
        self.rejected.as_deref()
    }

    /// `union` plus the new buttons in `mask`, up to MAX_COMBO_BUTTONS.
    fn add(&self, mask: u32) -> u32 {
        let mut next = self.union;
        let mut count = buttons_of(self.union).len();
        for b in buttons_of(mask & !self.union) {
            if count >= MAX_COMBO_BUTTONS {
                break;
            }
            next |= mask_of(&[b]);
            count += 1;
        }
        next
    }

    /// Feed the pads as reported now; the event to send when what is shown changed, else None.
    pub fn feed(&mut self, pads: &[PadInfo]) -> Option<ComboCaptureEvent> {
        if self.finished {
            return None;
        }
        // Like `new Map(entries)`: a later pad with the same id wins.
        let by_id: HashMap<&str, u32> = pads.iter().map(|p| (p.id.as_str(), p.buttons)).collect();
        for pad in pads {
            if !self.known.contains(&pad.id) {
                self.known.insert(pad.id.clone());
                if pad.buttons != 0 {
                    self.blocked.insert(pad.id.clone());
                }
            } else if self.blocked.contains(&pad.id) && pad.buttons == 0 {
                self.blocked.remove(&pad.id);
            }
        }
        let blocked = &mut self.blocked;
        self.known.retain(|id| {
            let present = by_id.contains_key(id.as_str());
            if !present {
                blocked.remove(id);
            }
            present
        });

        let owner_gone = self
            .owner
            .as_deref()
            .is_some_and(|owner| !by_id.contains_key(owner));
        if owner_gone {
            self.owner = None;
            let had = self.union;
            self.union = 0;
            if had != 0 {
                return Some(ComboCaptureEvent {
                    held: Vec::new(),
                    done: None,
                });
            }
        }
        let owner = match &self.owner {
            Some(owner) => owner.clone(),
            None => {
                let first = pads
                    .iter()
                    .find(|p| p.buttons != 0 && !self.blocked.contains(&p.id))?;
                self.owner = Some(first.id.clone());
                first.id.clone()
            }
        };

        let mask = by_id.get(owner.as_str()).copied().unwrap_or(0);
        if mask == 0 {
            self.finished = true;
            let combo = buttons_of(self.union);
            if let Err(reason) = validate_combo(&combo) {
                self.rejected = Some(reason);
                return Some(ComboCaptureEvent {
                    held: Vec::new(),
                    done: Some(Vec::new()),
                });
            }
            return Some(ComboCaptureEvent {
                held: combo.clone(),
                done: Some(combo),
            });
        }
        let next = self.add(mask);
        if next == self.union {
            return None;
        }
        self.union = next;
        Some(ComboCaptureEvent {
            held: buttons_of(self.union),
            done: None,
        })
    }
}
