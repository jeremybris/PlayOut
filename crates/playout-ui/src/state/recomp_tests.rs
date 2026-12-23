//! The port of recomp.test.ts.

use std::cell::RefCell;
use std::rc::Rc;

use playout_shared::api::ApiResult;
use playout_shared::recomp::{RecompProgress, RecompProgressPhase};

use super::recomp::{clear_recomp_progress, when_recomp_finished, RECOMP_STORE};
use crate::rt;
use crate::testing::{settle, ui_test};

const ID: &str = "github:a/b";

fn report(phase: RecompProgressPhase) -> RecompProgress {
    RecompProgress {
        id: ID.into(),
        phase,
        progress: None,
        bytes: None,
        total: None,
        message: None,
        warning: None,
    }
}

fn emit(p: RecompProgress) {
    RECOMP_STORE.set_state(|s| {
        s.progress = s.progress.updated(|progress| {
            progress.insert(p.id.clone(), p);
        });
    });
}

// describe('recomp store')

#[test]
fn forgets_a_report_on_uninstall_so_its_warning_or_error_is_not_shown_on_the_uninstalled_version() {
    ui_test(async {
        emit(RecompProgress {
            warning: Some("not verified".into()),
            ..report(RecompProgressPhase::Done)
        });
        emit(RecompProgress {
            id: "other".into(),
            ..report(RecompProgressPhase::Failed)
        });
        clear_recomp_progress(ID);
        let ids: Vec<String> = RECOMP_STORE.with(|s| s.progress.keys().cloned().collect());
        assert_eq!(ids, ["other"]);
        // Nothing to clear: the state is left alone.
        let before = RECOMP_STORE.get_state();
        clear_recomp_progress("missing");
        assert!(Rc::ptr_eq(&RECOMP_STORE.get_state(), &before));
    });
}

#[test]
fn waits_for_the_install_started_after_the_old_report_to_finish() {
    ui_test(async {
        let old = report(RecompProgressPhase::Done);
        emit(old.clone());
        let result: Rc<RefCell<Option<ApiResult<RecompProgress>>>> = Rc::default();
        let wait = when_recomp_finished(ID, Some(&old));
        rt::spawn_detached({
            let result = result.clone();
            async move {
                let end = wait.await;
                *result.borrow_mut() = Some(end);
            }
        });
        settle().await;
        // The old 'done' report is not taken for this install; the queued and downloading ones are not the end.
        assert!(result.borrow().is_none());
        emit(report(RecompProgressPhase::Queued));
        emit(RecompProgress {
            progress: Some(0.5),
            ..report(RecompProgressPhase::Downloading)
        });
        settle().await;
        assert!(result.borrow().is_none());
        let done = report(RecompProgressPhase::Done);
        emit(done.clone());
        settle().await;
        let end = result.borrow_mut().take();
        assert_eq!(end.expect("the wait ended").expect("it is done"), done);
    });
}

#[test]
fn rejects_with_main_s_message_when_the_install_fails() {
    ui_test(async {
        let wait = when_recomp_finished(ID, None);
        emit(report(RecompProgressPhase::Checking));
        emit(RecompProgress {
            message: Some("Checksum mismatch".into()),
            ..report(RecompProgressPhase::Failed)
        });
        let err = wait.await.expect_err("the install failed");
        assert_eq!(err.message, "Checksum mismatch");
    });
}

// PORT-NOTE: not in the original, whose reports were told apart by identity.
#[test]
fn a_second_failure_with_the_same_message_ends_the_wait_too() {
    ui_test(async {
        let old = RecompProgress {
            message: Some("No space left".into()),
            ..report(RecompProgressPhase::Failed)
        };
        emit(old.clone());
        let wait = when_recomp_finished(ID, Some(&old));
        emit(report(RecompProgressPhase::Queued));
        emit(old);
        let err = wait.await.expect_err("the install failed again");
        assert_eq!(err.message, "No space left");
    });
}

#[test]
fn settles_at_once_when_the_install_already_finished_before_it_was_asked() {
    ui_test(async {
        let done = report(RecompProgressPhase::Done);
        emit(done.clone());
        assert_eq!(
            when_recomp_finished(ID, None).await.expect("it is done"),
            done
        );
    });
}
