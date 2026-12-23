use super::*;

#[test]
fn cookies_of_the_web_view_become_electrons() {
    let cookie = cookie_of(&json!({
        "name": "sid", "value": "1", "domain": ".example.com", "path": "/",
        "expires": 1893456000.5, "httpOnly": true, "secure": true, "session": false,
    }));
    assert_eq!(cookie.name, "sid");
    assert_eq!(cookie.domain.as_deref(), Some(".example.com"));
    assert!(cookie.http_only && cookie.secure);
    assert_eq!(cookie.expiration_date, Some(1893456000.5));
    let session = cookie_of(&json!({ "name": "s", "value": "", "expires": -1 }));
    assert_eq!(session.expiration_date, None);
}

#[test]
fn a_script_gives_its_value_or_its_error() {
    let value = com::script_value(json!({ "result": { "type": "number", "value": 3 } }));
    assert_eq!(value.unwrap(), json!(3));
    let nothing = com::script_value(json!({ "result": { "type": "undefined" } }));
    assert_eq!(nothing.unwrap(), Value::Null);
    let thrown = com::script_value(json!({
        "result": {},
        "exceptionDetails": { "text": "Uncaught", "exception": { "description": "Error: no" } },
    }));
    assert_eq!(thrown.unwrap_err().to_string(), "Error: no");
}

#[tokio::test]
async fn a_window_answers_before_it_is_made_and_a_dead_one_is_never_an_error() {
    let (start, asked) = mpsc::channel();
    let host = DesktopHost::new(Handle::current(), start);
    let window = host
        .create_window(WindowOptions {
            label: "main".to_string(),
            show: false,
            ..WindowOptions::default()
        })
        .unwrap();
    // The event loop is asked for, once.
    assert!(asked.try_recv().is_ok());
    assert!(!host.is_destroyed(window));
    assert!(!host.is_visible(window));
    host.show(window);
    assert!(host.is_visible(window));
    assert_eq!(host.native_handle(window), None);
    assert_eq!(host.all_windows(), [window]);

    let gone = WindowId(u64::MAX);
    assert!(host.is_destroyed(gone));
    host.show(gone);
    assert_eq!(host.url(gone), "");
    assert!(host.load(gone, WindowContent::app()).await.is_err());
}

#[tokio::test]
async fn a_newer_load_aborts_the_one_before() {
    let (start, _asked) = mpsc::channel();
    let host = Arc::new(DesktopHost::new(Handle::current(), start));
    let window = host.create_window(WindowOptions::default()).unwrap();
    let first = {
        let host = host.clone();
        tokio::spawn(async move { host.load(window, WindowContent::app()).await })
    };
    while host.shared.read(window, |w| w.generation) != Some(1) {
        tokio::task::yield_now().await;
    }
    let second = {
        let host = host.clone();
        tokio::spawn(async move {
            host.load(window, WindowContent::Url("about:blank".to_string()))
                .await
        })
    };
    assert!(first.await.unwrap().unwrap_err().is_aborted());
    host.shared.finish_load(window, 2, Ok(()));
    assert_eq!(second.await.unwrap(), Ok(()));
}

#[tokio::test]
async fn back_and_forward_are_news_only_when_they_change() {
    let (start, _asked) = mpsc::channel();
    let host = DesktopHost::new(Handle::current(), start);
    let window = host.create_window(WindowOptions::default()).unwrap();
    assert!(!host.shared.note_history(window, false, false));
    assert!(host.shared.note_history(window, true, false));
    assert!(host.can_go_back(window) && !host.can_go_forward(window));
    assert!(!host.shared.note_history(window, true, false));
    assert!(host.shared.note_history(window, false, true));
    assert!(!host.can_go_back(window) && host.can_go_forward(window));
    // A window that is gone has no news.
    assert!(!host.shared.note_history(WindowId(u64::MAX), true, true));
}
