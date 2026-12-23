// PORT-NOTE: the TS test mocked `electron` with a stand-in BrowserWindow; here the window is one of a `FakeHost`.

use crate::host::testing::FakeHost;
use crate::host::WindowEvent;
use crate::window::{create_main_window, MainWindowOptions};

#[tokio::test]
async fn shows_the_window_for_the_first_load_only_never_for_a_later_resumed_page() {
    let host = FakeHost::new();
    let main = {
        let _guard = host.install();
        create_main_window(MainWindowOptions {
            start_fullscreen: false,
            ..MainWindowOptions::default()
        })
        .unwrap()
    };
    let win = main.get().unwrap();
    host.emit_window(win.id(), WindowEvent::ReadyToShow);
    assert_eq!(host.calls_of("show").len(), 1);
    // A park reloads the page while the window is minimised or in the tray: it must stay where it is.
    host.emit_window(win.id(), WindowEvent::ReadyToShow);
    assert_eq!(host.calls_of("show").len(), 1);
    // The first load itself (the fake host sends 'ready-to-show' when it ends) changes nothing either.
    main.when_loaded().await;
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert_eq!(host.calls_of("show").len(), 1);
}
