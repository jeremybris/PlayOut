//! The port of runFlags.test.ts. Its `afterEach` is `new_page()` at the start of every test.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use super::run_flags::{
    is_resumed_load, mark_shown_this_run, reset_run_flags, run_list, run_storage, set_run_list,
    set_session_storage, shown_this_run, SessionStorage,
};
use crate::{page, window_local};

/// A page without flags, storage or parameters.
fn new_page() {
    window_local::reset_all();
}

/// The stubbed `sessionStorage` of the original.
#[derive(Default)]
struct Kept(RefCell<BTreeMap<String, String>>);

impl SessionStorage for Kept {
    fn get_item(&self, key: &str) -> Option<String> {
        self.0.borrow().get(key).cloned()
    }
    fn set_item(&self, key: &str, value: &str) {
        self.0
            .borrow_mut()
            .insert(key.to_string(), value.to_string());
    }
    fn remove_item(&self, key: &str) {
        self.0.borrow_mut().remove(key);
    }
}

fn kept() -> Rc<Kept> {
    let kept = Rc::new(Kept::default());
    set_session_storage(Some(kept.clone()));
    kept
}

#[test]
fn remembers_a_once_a_run_prompt_in_memory_without_session_storage() {
    new_page();
    assert!(!shown_this_run("first-start-hosts"));
    mark_shown_this_run("first-start-hosts");
    assert!(shown_this_run("first-start-hosts"));
    assert!(!shown_this_run("emulation-folder-offer"));
}

#[test]
fn reads_the_flag_from_session_storage_which_survives_the_page_loading_again() {
    new_page();
    let kept = kept();
    mark_shown_this_run("igdb-rejected");
    let keys: Vec<String> = kept.0.borrow().keys().cloned().collect();
    assert_eq!(keys, ["playout.once.igdb-rejected"]);
    assert!(shown_this_run("igdb-rejected"));
}

#[test]
fn a_page_loaded_by_a_return_from_parking_counts_as_resumed() {
    new_page();
    page::set_search("?resume=1");
    assert!(is_resumed_load());
    page::set_search("?mock=1");
    assert!(!is_resumed_load());
}

#[test]
fn keeps_a_list_for_the_run_in_memory_and_in_session_storage() {
    new_page();
    assert_eq!(run_list("recomp-image-dismissed"), Vec::<String>::new());
    set_run_list("recomp-image-dismissed", &["a".to_string()]);
    assert_eq!(run_list("recomp-image-dismissed"), ["a"]);
    reset_run_flags();
    let kept = kept();
    kept.set_item("playout.once.recomp-held-dismissed", r#"["x@1",3]"#);
    // Read back after a page load (only strings count); a broken value is an empty list.
    assert_eq!(run_list("recomp-held-dismissed"), ["x@1"]);
    kept.set_item("playout.once.broken", "{");
    assert_eq!(run_list("broken"), Vec::<String>::new());
    set_run_list("recomp-held-dismissed", &["y".to_string()]);
    assert_eq!(
        kept.get_item("playout.once.recomp-held-dismissed")
            .as_deref(),
        Some(r#"["y"]"#)
    );
}

/// Added with the port: the browser's own storage did this. Another thread has new window-locals, like a page that
/// loads again.
#[test]
fn the_apps_storage_keeps_the_flags_over_a_page_load_for_each_kind_of_window() {
    new_page();
    set_session_storage(Some(run_storage("test-window")));
    mark_shown_this_run("igdb-rejected");
    set_run_list("recomp-image-dismissed", &["a".to_string()]);
    let seen_by = |window: &'static str| {
        std::thread::spawn(move || {
            set_session_storage(Some(run_storage(window)));
            (
                shown_this_run("igdb-rejected"),
                run_list("recomp-image-dismissed"),
            )
        })
        .join()
        .expect("the page loads")
    };
    assert_eq!(seen_by("test-window"), (true, vec!["a".to_string()]));
    assert_eq!(seen_by("test-other-window"), (false, Vec::new()));
    reset_run_flags();
    assert_eq!(seen_by("test-window"), (false, Vec::new()));
}

/// Added with the port: without a storage, a page that returned from parking counts everything as shown.
#[test]
fn without_a_storage_a_resumed_page_shows_no_prompt_again() {
    new_page();
    page::set_search("?resume=1");
    assert!(shown_this_run("first-start-hosts"));
}
