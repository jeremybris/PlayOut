use std::cell::RefCell;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use dioxus::prelude::*;
use tracing::{span, Event, Level, Metadata, Subscriber};

use super::use_library_shown::{use_library_shown, STARTUP_TIMEOUT_MS};
use crate::state::library::LIBRARY_STORE;
use crate::state::settings::SETTINGS_STORE;
use crate::state::ui::UI_STORE;
use crate::testing::{advance, settle, ui_test_with_root};
use crate::window_local::WindowLocal;

static SHOWN: WindowLocal<RefCell<Vec<bool>>> = WindowLocal::new(|| RefCell::new(Vec::new()));

#[allow(non_snake_case)]
fn Probe() -> Element {
    let shown = use_library_shown();
    SHOWN.with_mut(|list| list.push(shown));
    rsx! {}
}

fn last() -> Option<bool> {
    SHOWN.with_ref(|list| list.last().copied())
}

/// The stores as the original's `beforeEach` set them, and the first render settled.
async fn start() {
    UI_STORE.set_state(|s| s.library_ready = false);
    LIBRARY_STORE.set_state(|s| {
        s.loaded = false;
        s.error = None;
    });
    SETTINGS_STORE.set_state(|s| s.loaded = false);
    settle().await;
}

/// `vi.spyOn(console, 'warn')`: counts the warnings the hook logs while this is the default subscriber (only the
/// hook's own: debug builds of Dioxus log a warning too when a timer writes a component's signal).
struct WarnSpy(Arc<AtomicU32>);

impl Subscriber for WarnSpy {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        *metadata.level() == Level::WARN && metadata.target().ends_with("::use_library_shown")
    }
    fn new_span(&self, _span: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(1)
    }
    fn record(&self, _span: &span::Id, _values: &span::Record<'_>) {}
    fn record_follows_from(&self, _span: &span::Id, _follows: &span::Id) {}
    fn event(&self, _event: &Event<'_>) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
    fn enter(&self, _span: &span::Id) {}
    fn exit(&self, _span: &span::Id) {}
}

/// Run a test of the hook, handing its body the count of warnings logged.
fn probe_test<F>(body: impl FnOnce(Arc<AtomicU32>) -> F)
where
    F: std::future::Future<Output = ()> + 'static,
{
    let warnings = Arc::new(AtomicU32::new(0));
    let _spy = tracing::subscriber::set_default(WarnSpy(warnings.clone()));
    ui_test_with_root(Probe, body(warnings));
}

// describe('useLibraryShown (the start-up spinner or the Library)')

#[test]
fn waits_for_the_saved_tab_to_be_restored() {
    probe_test(|_| async {
        start().await;
        assert_eq!(last(), Some(false));
        UI_STORE.set_state(|s| s.library_ready = true);
        settle().await;
        assert_eq!(last(), Some(true));
    });
}

#[test]
fn shows_the_library_once_a_failed_library_load_ended_no_tabs_can_be_made() {
    probe_test(|_| async {
        start().await;
        SETTINGS_STORE.set_state(|s| s.loaded = true);
        LIBRARY_STORE.set_state(|s| {
            s.loaded = true;
            s.error = Some("failed".into());
        });
        settle().await;
        assert_eq!(last(), Some(true));
    });
}

#[test]
fn shows_the_library_anyway_when_the_loads_never_end_so_the_spinner_never_stays() {
    probe_test(|warnings| async move {
        start().await;
        advance(STARTUP_TIMEOUT_MS - 1).await;
        assert_eq!(last(), Some(false));
        assert_eq!(warnings.load(Ordering::Relaxed), 0);
        advance(1).await;
        assert_eq!(last(), Some(true));
        // Not in the original: shows that the spy of the next test hears the warning when there is one.
        assert_eq!(warnings.load(Ordering::Relaxed), 1);
    });
}

#[test]
fn never_times_out_once_the_library_is_shown() {
    probe_test(|warnings| async move {
        start().await;
        UI_STORE.set_state(|s| s.library_ready = true);
        settle().await;
        advance(STARTUP_TIMEOUT_MS * 2).await;
        assert_eq!(warnings.load(Ordering::Relaxed), 0);
    });
}
