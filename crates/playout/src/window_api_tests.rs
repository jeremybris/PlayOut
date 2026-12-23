use std::pin::Pin;

use futures::future::join_all;
use playout_core::ipc::register::RegisterIpcOptions;
use tokio::sync::watch;

use super::*;

/// The API of a page over a gate of its own (the program's is shared by every test).
fn window_api() -> WindowApi {
    let mut api = WindowApi::new(
        Handle::current(),
        "app://playout/".to_string(),
        EventHub::new(),
    );
    api.ipc = Box::leak(Box::new(IpcMain::new()));
    api
}

/// Register handlers. The calls of these tests never use the API they are given.
fn register(ipc: &IpcMain) {
    ipc.register(
        Arc::new(window_api()),
        RegisterIpcOptions {
            is_trusted_sender: Some(Arc::new(|_: &str| true)),
        },
    );
}

type Call<'a> = Pin<Box<dyn Future<Output = ApiResult<usize>> + Send + 'a>>;

/// Make each call without waiting for the one before, as a page that does not await its invokes.
async fn make(calls: &mut [Call<'_>]) {
    for call in calls {
        assert!(futures::poll!(call.as_mut()).is_pending());
    }
}

/// `count` calls that note their number when they start and then take until `open` is told `true`.
fn long_calls<'a>(
    api: &'a WindowApi,
    count: usize,
    started: &Arc<Mutex<Vec<usize>>>,
    open: &watch::Receiver<bool>,
) -> Vec<Call<'a>> {
    (0..count)
        .map(|number| {
            let (started, mut open) = (started.clone(), open.clone());
            Box::pin(api.call(ApiMethod::GetLibrary, move |_| async move {
                started.lock().push(number);
                let _ = open.wait_for(|open| *open).await;
                Ok(number)
            })) as Call<'a>
        })
        .collect()
}

async fn until_all_started(started: &Mutex<Vec<usize>>, count: usize) {
    tokio::time::timeout(Duration::from_secs(30), async {
        while started.lock().len() < count {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("a call that takes long held up the ones after it");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn calls_start_in_the_order_they_were_made_and_a_long_one_holds_none_up() {
    const COUNT: usize = 300;
    let api = window_api();
    register(api.ipc);
    let started = Arc::new(Mutex::new(Vec::new()));
    let (gate, open) = watch::channel(false);
    let mut calls = long_calls(&api, COUNT, &started, &open);
    make(&mut calls).await;

    // None of them has ended yet.
    until_all_started(&started, COUNT).await;
    let numbers: Vec<usize> = (0..COUNT).collect();
    assert_eq!(*started.lock(), numbers);

    gate.send(true).unwrap();
    let results: Vec<usize> = join_all(calls)
        .await
        .into_iter()
        .map(Result::unwrap)
        .collect();
    assert_eq!(results, numbers);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn calls_made_before_the_handlers_are_there_start_in_order_too() {
    const COUNT: usize = 100;
    let api = window_api();
    let started = Arc::new(Mutex::new(Vec::new()));
    let (_gate, open) = watch::channel(false);
    let mut calls = long_calls(&api, COUNT, &started, &open);
    make(&mut calls).await;
    tokio::time::sleep(HANDLERS_POLL * 2).await;
    assert!(started.lock().is_empty());

    register(api.ipc);
    until_all_started(&started, COUNT).await;
    assert_eq!(*started.lock(), (0..COUNT).collect::<Vec<_>>());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_call_starts_only_once_the_one_before_has_run_to_its_first_wait() {
    let api = window_api();
    register(api.ipc);
    let started = Arc::new(Mutex::new(Vec::new()));
    let (_gate, open) = watch::channel(false);
    let (first, mut wait) = (started.clone(), open.clone());
    let mut calls = vec![
        Box::pin(api.call(ApiMethod::GetLibrary, move |_| async move {
            // Busy before its first wait: the other threads have time to start the next call too early.
            std::thread::sleep(Duration::from_millis(50));
            first.lock().push(100);
            let _ = wait.wait_for(|open| *open).await;
            Ok(100usize)
        })) as Call<'_>,
    ];
    calls.extend(long_calls(&api, 2, &started, &open));
    make(&mut calls).await;
    until_all_started(&started, 3).await;
    assert_eq!(*started.lock(), [100, 0, 1]);
}

#[tokio::test]
async fn a_call_that_fails_or_panics_lets_the_next_one_start() {
    let api = window_api();
    register(api.ipc);
    let failing = api.call(ApiMethod::GetLibrary, |_| async {
        Err::<usize, _>(ApiError::new("no library"))
    });
    let panicking = api.call(ApiMethod::GetGame, |_| async {
        if true {
            panic!("a handler's bug");
        }
        Ok(0usize)
    });
    let next = api.call(ApiMethod::GetGameDetails, |_| async { Ok(3usize) });
    let (failed, panicked, next) = tokio::join!(failing, panicking, next);
    assert_eq!(failed.unwrap_err().to_string(), "no library");
    // The gate hands a panic on as it does any error of a handler: with its own message.
    assert_eq!(panicked.unwrap_err().to_string(), "a handler's bug");
    assert_eq!(next.unwrap(), 3);
}

#[tokio::test]
async fn a_call_the_page_lost_interest_in_still_runs_in_its_turn() {
    let api = window_api();
    register(api.ipc);
    let started = Arc::new(Mutex::new(Vec::new()));
    let (_gate, open) = watch::channel(false);
    let mut calls = long_calls(&api, 3, &started, &open);
    make(&mut calls).await;
    drop(calls);
    until_all_started(&started, 3).await;
    assert_eq!(*started.lock(), [0, 1, 2]);
}

#[tokio::test(start_paused = true)]
async fn calls_that_wait_in_vain_for_the_handlers_fail_together() {
    let api = window_api();
    let made = Instant::now();
    let waiting = (0..3).map(|_| api.call(ApiMethod::GetLibrary, |_| async { Ok(0usize) }));
    for result in join_all(waiting).await {
        let message = result.unwrap_err().to_string();
        assert!(
            message.starts_with("No handler registered for"),
            "{message}"
        );
    }
    assert!(made.elapsed() >= HANDLERS_WAIT);
    assert!(made.elapsed() < HANDLERS_WAIT + Duration::from_secs(1));
}
