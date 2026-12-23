//! The real panic hook ([`install_fatal_handlers`]) and what it leaves to the code around a panic. A test program of
//! its own: the hook, the host and "the first fatal error exits" are the whole process's.

use playout_core::host::set_host;
use playout_core::host::testing::FakeHost;
use playout_core::logger::create_logger;
use playout_core::main_process::{
    catch_panic, catch_panic_async, caught, finally, install_fatal_handlers, log_panic,
    spawn_awaited, spawn_awaited_on, spawn_blocking,
};

// One test: the steps share the process's hook, and the last one can happen once only.
#[test]
fn only_a_panic_nothing_catches_ends_playout() {
    let host = FakeHost::new();
    set_host(host.as_host());
    install_fatal_handlers();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("a runtime");
    let on = runtime.handle().clone();

    runtime.block_on(async move {
        // `try / catch`.
        assert!(catch_panic::<()>(|| panic!("caught")).is_err());
        let failed = catch_panic_async(async {
            tokio::task::yield_now().await;
            panic!("caught after a wait")
        });
        assert!(failed.await.map(|()| ()).is_err());
        let failed = caught::<()>(async { panic!("as an error") }).await;
        assert_eq!(failed.unwrap_err().to_string(), "as an error");

        // `try / finally` inside a `try / catch`.
        let mut ended = false;
        let failed = caught::<()>(finally(async { panic!("on its way") }, || ended = true)).await;
        assert_eq!(failed.unwrap_err().to_string(), "on its way");
        assert!(ended);

        // A rejected promise its caller handles.
        let failed = spawn_awaited(async { panic!("in a task") }).await;
        assert!(failed.map(|()| ()).is_err_and(|err| err.is_panic()));
        let failed = spawn_awaited_on(&on, async { panic!("in a task there") }).await;
        assert!(failed.map(|()| ()).is_err_and(|err| err.is_panic()));
        let failed = spawn_blocking::<()>(|| panic!("in blocking work")).await;
        assert!(failed.is_err_and(|err| err.is_panic()));

        // `void promise.catch(log)`: the task ends, nothing else does.
        let logged = tokio::spawn(log_panic(create_logger("panic-hook"), async {
            panic!("only logged")
        }));
        assert!(logged.await.is_ok());
    });
    assert_eq!(host.exit_code(), None);

    // An uncaught error, here one that went through a `finally`. No stores are open here, so nothing is saved before the exit.
    let uncaught = std::thread::spawn(|| {
        futures::executor::block_on(finally(async { panic!("nobody catches this") }, || {}))
    });
    assert!(uncaught.join().map(|()| ()).is_err());
    assert_eq!(host.exit_code(), Some(1));
}
