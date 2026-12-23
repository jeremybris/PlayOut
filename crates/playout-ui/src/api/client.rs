//! The one API instance the whole renderer uses: the core the window was opened with, or the in-memory mock.
//!
//! PORT-NOTE: importing the original module chose the API once (`isMock ? createMockApi() : window.playout`). Here
//! `boot` puts the window's API in `api_ctx` (what `window.playout` was) and [`init`] makes the same choice: with
//! `?mock=1`, or in a window that was given no API, it puts the mock there instead. The API therefore lives in one
//! place, and `api_ctx::api()`, `api_ctx::on(..)` and [`api`] always agree on it.
//!
//! `entry` must call [`init`] right after `boot::use_boot()`, before anything that uses the API.

use std::cell::Cell;
use std::sync::Arc;

use playout_shared::api::PlayOutApi;

use crate::api::mock::{create_mock_api, MockOptions};
use crate::window_local::WindowLocal;
use crate::{api_ctx, page};

fn should_use_mock() -> bool {
    if api_ctx::try_api().is_none() {
        return true;
    }
    page::search_param("mock").as_deref() == Some("1")
}

/// Decided once per window, on first use: installing the mock must not change the answer.
static IS_MOCK: WindowLocal<bool> = WindowLocal::new(should_use_mock);

/// True when the in-memory mock backs the UI (browser dev, --mock, screenshots).
pub fn is_mock() -> bool {
    *IS_MOCK.handle()
}

/// What importing this module did in the renderer: give the window the mock when [`is_mock`]. Called once per
/// window by `entry`, right after `boot::use_boot()`.
pub fn init() {
    static DONE: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));
    if DONE.replace(true) {
        return;
    }
    if is_mock() {
        let mock: Arc<dyn PlayOutApi> = create_mock_api(MockOptions::default());
        api_ctx::provide_api(mock);
    }
}

/// The one API instance the whole renderer uses: `api().get_settings().await`.
///
/// The same value as `api_ctx::api()`, except that a window without an API gets the mock (as the original did when
/// there was no `window.playout`) instead of a panic.
pub fn api() -> Arc<dyn PlayOutApi> {
    if api_ctx::try_api().is_none() {
        init();
    }
    api_ctx::api()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::ui_test;

    /// Stands in for `window.playout`: any API that is not the one `init` would make.
    fn window_api() -> Arc<dyn PlayOutApi> {
        create_mock_api(MockOptions {
            search: Some(String::new()),
        })
    }

    #[test]
    fn a_window_without_an_api_gets_the_mock() {
        ui_test(async {
            assert!(api_ctx::try_api().is_none());
            let first = api();
            assert!(is_mock());
            assert!(Arc::ptr_eq(&first, &api()), "one instance per window");
            assert!(Arc::ptr_eq(&first, &api_ctx::api()));
        });
    }

    #[test]
    fn a_window_with_an_api_keeps_it() {
        ui_test(async {
            let given = window_api();
            api_ctx::provide_api(given.clone());
            init();
            assert!(!is_mock());
            assert!(Arc::ptr_eq(&given, &api()));
        });
    }

    #[test]
    fn mock_1_replaces_the_api_of_the_window() {
        ui_test(async {
            page::set_search("?mock=1");
            let given = window_api();
            api_ctx::provide_api(given.clone());
            init();
            assert!(is_mock());
            assert!(!Arc::ptr_eq(&given, &api()));
        });
    }

    #[test]
    fn only_the_value_1_asks_for_the_mock() {
        ui_test(async {
            page::set_search("?mock=slow");
            api_ctx::provide_api(window_api());
            assert!(!is_mock());
        });
    }
}
