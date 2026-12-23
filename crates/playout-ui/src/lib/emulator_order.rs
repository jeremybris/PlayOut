//! The orders of Settings › Emulators' lists: the port of lib/emulatorOrder.ts.
//!
//! PORT-NOTE: the TypeScript took anything with a `name` (and a `path`, or an `id` and a `label`); the traits below
//! are those shapes, implemented for the API's types.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::sync::LazyLock;

use icu_collator::CollatorBorrowed;
use playout_shared::collation::numeric_base_collator;
use playout_shared::i18n::system_locale;
use playout_shared::types::{EmulatorCommand, EmulatorStatus, SystemDefinition, SystemInfo};

/// `new Intl.Collator(undefined, { sensitivity: 'base', numeric: true }).compare`: names compared alphabetically in the
/// system's language, ignoring case and reading digits as numbers ("PCSX2" after "PCSX").
pub fn compare_names(a: &str, b: &str) -> Ordering {
    static COLLATOR: LazyLock<CollatorBorrowed<'static>> =
        LazyLock::new(|| numeric_base_collator(Some(system_locale())));
    COLLATOR.compare(a, b)
}

/// Something with a name to sort by.
pub trait Named {
    fn name(&self) -> &str;
}

/// An emulator of the Emulators tab: its name, and its program's path when this PC has it.
pub trait ListedEmulator: Named {
    fn path(&self) -> Option<&str>;
}

/// One of a system's emulator choices.
pub trait EmulatorChoice {
    fn id(&self) -> &str;
    fn label(&self) -> &str;
}

impl<T: Named> Named for &T {
    fn name(&self) -> &str {
        (**self).name()
    }
}

impl<T: ListedEmulator> ListedEmulator for &T {
    fn path(&self) -> Option<&str> {
        (**self).path()
    }
}

impl<T: EmulatorChoice> EmulatorChoice for &T {
    fn id(&self) -> &str {
        (**self).id()
    }
    fn label(&self) -> &str {
        (**self).label()
    }
}

impl Named for EmulatorStatus {
    fn name(&self) -> &str {
        &self.name
    }
}

impl ListedEmulator for EmulatorStatus {
    fn path(&self) -> Option<&str> {
        self.path.as_deref()
    }
}

impl Named for SystemInfo {
    fn name(&self) -> &str {
        &self.name
    }
}

impl Named for SystemDefinition {
    fn name(&self) -> &str {
        &self.name
    }
}

impl EmulatorChoice for EmulatorCommand {
    fn id(&self) -> &str {
        &self.id
    }
    fn label(&self) -> &str {
        &self.label
    }
}

/// The emulators the Emulators tab lists: the ones this PC has (detected or given a path) first, then the missing
/// ones, each group in alphabetical order.
pub fn order_emulators<T: ListedEmulator + Clone>(emulators: &[T]) -> Vec<T> {
    let missing = |emulator: &T| emulator.path().is_none_or(str::is_empty);
    let mut ordered = emulators.to_vec();
    ordered.sort_by(|a, b| {
        missing(a)
            .cmp(&missing(b))
            .then_with(|| compare_names(a.name(), b.name()))
    });
    ordered
}

/// The systems (platforms) in alphabetical order by name.
pub fn order_systems<T: Named + Clone>(systems: &[T]) -> Vec<T> {
    let mut ordered = systems.to_vec();
    ordered.sort_by(|a, b| compare_names(a.name(), b.name()));
    ordered
}

/// A system's emulator choices: the ones this PC has first, then the missing ones, each group alphabetical.
pub fn order_choices<T: EmulatorChoice + Clone>(
    choices: &[T],
    available: &HashSet<String>,
) -> Vec<T> {
    let missing = |choice: &T| !available.contains(choice.id());
    let mut ordered = choices.to_vec();
    ordered.sort_by(|a, b| {
        missing(a)
            .cmp(&missing(b))
            .then_with(|| compare_names(a.label(), b.label()))
    });
    ordered
}
