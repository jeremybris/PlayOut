//! The port of startup.test.ts.

use std::cell::RefCell;
use std::future::{ready, Future, Ready};

use anyhow::{anyhow, Result};

use super::startup::isolated_step;

/// What an `on_error` spy was called with.
#[derive(Default)]
struct Reported(RefCell<Vec<(String, String)>>);

impl Reported {
    fn report(&self) -> impl FnOnce(&str, &anyhow::Error) + '_ {
        |label, err| {
            self.0
                .borrow_mut()
                .push((label.to_string(), err.to_string()))
        }
    }

    fn calls(&self) -> Vec<(String, String)> {
        self.0.borrow().clone()
    }
}

fn call(label: &str, err: &str) -> Vec<(String, String)> {
    vec![(label.to_string(), err.to_string())]
}

#[tokio::test]
async fn resolves_to_the_step_result() {
    let on_error = Reported::default();
    assert_eq!(
        isolated_step("a", || ready(Ok(1)), on_error.report()).await,
        Some(1)
    );
    assert_eq!(
        isolated_step("b", || async { Ok("x") }, on_error.report()).await,
        Some("x")
    );
    assert_eq!(on_error.calls(), []);
}

#[tokio::test]
async fn reports_a_rejection_and_resolves_to_undefined() {
    let on_error = Reported::default();
    let step = isolated_step(
        "streaming",
        || async { Err::<(), _>(anyhow!("ipc down")) },
        on_error.report(),
    );
    assert_eq!(step.await, None);
    assert_eq!(on_error.calls(), call("streaming", "ipc down"));
}

#[tokio::test]
async fn reports_a_synchronous_throw_and_resolves_to_undefined() {
    let on_error = Reported::default();
    let run = || -> Ready<Result<i64>> { panic!("not a function") };
    assert_eq!(isolated_step("offers", run, on_error.report()).await, None);
    assert_eq!(on_error.calls(), call("offers", "not a function"));
}

#[tokio::test]
async fn survives_a_reporter_that_throws() {
    let step = isolated_step(
        "x",
        || async { Err::<(), _>(anyhow!("no")) },
        |_label, _err| panic!("log failed"),
    );
    assert_eq!(step.await, None);
}

#[tokio::test]
async fn keeps_a_chain_going_the_steps_after_and_beside_a_failed_one_still_run() {
    let ran = RefCell::new(Vec::<&str>::new());
    let failed = RefCell::new(Vec::<String>::new());
    async fn step<T, Fut: Future<Output = Result<T>>>(
        failed: &RefCell<Vec<String>>,
        label: &str,
        run: impl FnOnce() -> Fut,
    ) -> Option<T> {
        isolated_step(label, run, |name, _err| {
            failed.borrow_mut().push(name.to_string())
        })
        .await
    }
    let ok = |name: &'static str| {
        let ran = &ran;
        move || async move {
            ran.borrow_mut().push(name);
            Ok(name)
        }
    };
    step(&failed, "settings", ok("settings")).await;
    futures::join!(
        step(&failed, "library", ok("library")),
        step(&failed, "streaming", || async {
            Err::<(), _>(anyhow!("no"))
        }),
        step(&failed, "installs", ok("installs")),
    );
    step(&failed, "offers", || -> Ready<Result<()>> {
        panic!("sync")
    })
    .await;
    step(&failed, "held", ok("held")).await;
    let hosts = step(&failed, "hosts", ok("hosts")).await;
    assert_eq!(
        *ran.borrow(),
        ["settings", "library", "installs", "held", "hosts"]
    );
    assert_eq!(*failed.borrow(), ["streaming", "offers"]);
    assert_eq!(hosts, Some("hosts"));
}

// PORT-NOTE: added. PlayOut's panic hook leaves a panic to the step and to its reporter's caller.
#[tokio::test]
async fn a_panic_in_a_step_or_its_reporter_is_marked_as_caught() {
    use playout_shared::panics::is_caught;

    assert!(!is_caught());
    let reported = RefCell::new(None);
    let done = isolated_step(
        "a",
        || async {
            assert!(is_caught());
            tokio::task::yield_now().await;
            if is_caught() {
                panic!("still marked");
            }
            Ok(())
        },
        |_, err| {
            reported.replace(Some((err.to_string(), is_caught())));
            panic!("the reporter too");
        },
    );
    assert_eq!(done.await, None);
    assert_eq!(reported.take(), Some(("still marked".to_string(), true)));
    assert!(!is_caught());
}
