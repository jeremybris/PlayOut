//! Popups that can be opened without first moving focus to the control that owns them (LT / RT in the Library open the
//! Sort and Filters menus over the focused card, so closing a menu returns to that card). A control registers an opener
//! under its focus key while it is mounted; the menu it opens records the focus it was opened from.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use crate::react::Unsubscribe;
use crate::window_local::WindowLocal;

static OPENERS: WindowLocal<RefCell<HashMap<String, Rc<dyn Fn()>>>> =
    WindowLocal::new(|| RefCell::new(HashMap::new()));

/// Register `open` for the control `focus_key`; returns the unregister function.
pub fn register_popup_opener(focus_key: &str, open: Rc<dyn Fn()>) -> Unsubscribe {
    let key = focus_key.to_string();
    OPENERS.with_mut(|openers| openers.insert(key.clone(), open.clone()));
    Box::new(move || {
        // Not when another control has taken the key since. The opener is dropped outside the borrow.
        let removed = OPENERS.with_mut(|openers| {
            let own = openers.get(&key).is_some_and(|now| Rc::ptr_eq(now, &open));
            own.then(|| openers.remove(&key)).flatten()
        });
        drop(removed);
    })
}

/// Open the popup of the control `focus_key`; false when no such control is mounted.
pub fn open_popup(focus_key: &str) -> bool {
    // Taken out of the map first: the opener may register or unregister others.
    let Some(open) = OPENERS.with_ref(|openers| openers.get(focus_key).cloned()) else {
        return false;
    };
    open();
    true
}

/// Brings a game's card into view and focuses it; false when it cannot.
type CardFocuser = Rc<dyn Fn(&str) -> bool>;

static CARD_FOCUSERS: WindowLocal<RefCell<HashMap<String, CardFocuser>>> =
    WindowLocal::new(|| RefCell::new(HashMap::new()));

/// A card row that can bring a game's card into view and focus it even when the card is not mounted (the windowed
/// Library grid). Returns the unregister function.
pub fn register_card_focuser(row_id: &str, focus: impl Fn(&str) -> bool + 'static) -> Unsubscribe {
    let key = row_id.to_string();
    let focus: CardFocuser = Rc::new(focus);
    CARD_FOCUSERS.with_mut(|focusers| focusers.insert(key.clone(), focus.clone()));
    Box::new(move || {
        let removed = CARD_FOCUSERS.with_mut(|focusers| {
            let own = focusers
                .get(&key)
                .is_some_and(|now| Rc::ptr_eq(now, &focus));
            own.then(|| focusers.remove(&key)).flatten()
        });
        drop(removed);
    })
}

/// Focus `game_id`'s card in row `row_id` through its registered focuser; false when the row cannot.
pub fn focus_card_in_row(row_id: &str, game_id: &str) -> bool {
    let focus = CARD_FOCUSERS.with_ref(|focusers| focusers.get(row_id).cloned());
    focus.is_some_and(|focus| focus(game_id))
}
