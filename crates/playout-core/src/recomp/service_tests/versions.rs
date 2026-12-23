//! service.test.ts: "change version (pinning)".

use std::sync::{Arc, OnceLock, Weak};

use parking_lot::Mutex;
use playout_shared::types::{PlayOutEvent, PlayOutEventName};
use serde_json::json;

use super::*;

/// Ask for a release (or Back to latest, None) and wait for the switch to finish.
async fn switch_and_wait(h: &Harness, tag: Option<&str>) {
    let from = h.rec.events.lock().len();
    h.service.set_recomp_version(ZELDA, tag).await.unwrap();
    install_finished(h, ZELDA, from).await;
}

/// `{}`.
fn no_updates() -> IndexMap<String, String> {
    IndexMap::new()
}

/// A check finds no update.
async fn assert_no_updates(h: &Harness) {
    assert_eq!(
        h.service.check_recomp_updates().await.unwrap(),
        no_updates()
    );
}

/// The updates the game page shows.
async fn page_updates(h: &Harness) -> IndexMap<String, String> {
    let view = h.service.get_game_recomps(&h.game_id).await.unwrap();
    view.expect("recompilations").updates
}

#[tokio::test]
async fn choosing_an_older_release_installs_it_and_pins_it_updates_skip_it_back_to_latest_unpins() {
    let env = Env::new();
    let h = harness(&env, Opts::default());
    install_and_wait(&h, ZELDA).await;
    switch_and_wait(&h, Some("v1.0.0")).await;
    assert_eq!(h.install_tags(), ["v2.0.0", "v1.0.0"]);
    // The install pipeline got the installed record (saves, game files, program are carried over by it).
    assert_eq!(h.installs()[1].previous.as_ref().unwrap().tag, "v2.0.0");
    let r = h.row().await;
    assert_matches(
        &r.installed,
        json!({ "tag": "v1.0.0", "pinnedTag": "v1.0.0", "prevTag": "v2.0.0" }),
    );
    assert_eq!(
        serde_json::to_value(&r.release).unwrap(),
        json!({ "prerelease": false, "latest": "v2.0.0" })
    );
    // No update while pinned: not offered, not by Update all, not on the game page.
    assert_no_updates(&h).await;
    assert_eq!(r.update, None);
    h.service.update_all_recomps().await.unwrap();
    sleep_ms(30).await;
    assert_eq!(h.installs().len(), 2);
    assert_eq!(page_updates(&h).await, no_updates());

    switch_and_wait(&h, None).await;
    assert_eq!(h.install_tags(), ["v2.0.0", "v1.0.0", "v2.0.0"]);
    assert_matches(
        &h.row().await.installed,
        json!({ "tag": "v2.0.0", "pinnedTag": null, "prevTag": "v1.0.0" }),
    );
}

#[tokio::test]
async fn choosing_the_newest_release_clears_the_pin() {
    let env = Env::new();
    let h = harness(&env, Opts::default());
    install_and_wait(&h, ZELDA).await;
    switch_and_wait(&h, Some("v1.0.0")).await;
    switch_and_wait(&h, Some("v2.0.0")).await;
    assert_matches(
        &h.row().await.installed,
        json!({ "tag": "v2.0.0", "pinnedTag": null }),
    );
}

#[tokio::test]
async fn choosing_the_release_in_use_only_pins_it_no_download() {
    let env = Env::new();
    let h = harness(&env, Opts::default());
    install_tag(&h, ZELDA, Some("v1.0.0")).await;
    // A first install of a chosen release is not pinned: the update is offered.
    assert_eq!(h.row().await.installed.pinned_tag, None);
    let updates = h.service.check_recomp_updates().await.unwrap();
    assert_eq!(
        updates,
        IndexMap::from([(ZELDA.to_string(), "v2.0.0".to_string())])
    );
    let set = h.service.set_recomp_version(ZELDA, Some("v1.0.0")).await;
    set.unwrap();
    assert_eq!(h.installs().len(), 1);
    let r = h.row().await;
    assert_eq!(r.installed.pinned_tag.as_deref(), Some("v1.0.0"));
    assert_eq!(r.update, None);
}

#[tokio::test]
async fn an_older_release_installed_from_the_recompilation_pages_releases_list_pins_it_too() {
    let env = Env::new();
    let h = harness(&env, Opts::default());
    install_and_wait(&h, ZELDA).await;
    install_tag(&h, ZELDA, Some("v1.0.0")).await;
    assert_matches(
        &h.row().await.installed,
        json!({ "tag": "v1.0.0", "pinnedTag": "v1.0.0" }),
    );
    assert_no_updates(&h).await;
    // The newest from that list unpins.
    install_tag(&h, ZELDA, Some("v2.0.0")).await;
    assert_matches(
        &h.row().await.installed,
        json!({ "tag": "v2.0.0", "pinnedTag": null }),
    );
}

// PORT-NOTE: TS started reading the settings inside the event; here the listener reads them to the end before the
// event returns (on a runtime with several threads), which leaves the service no time to store the record after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reports_an_install_as_done_only_once_its_record_is_stored_it_is_busy_until_then() {
    let env = Env::new();
    let at_done: Arc<Mutex<Vec<Option<RecompRow>>>> = Arc::default();
    let service: Arc<OnceLock<Weak<RecompService>>> = Arc::default();
    let (rows, told) = (at_done.clone(), service.clone());
    let h = harness(
        &env,
        over(move |d, _| {
            drop(d.events.on(PlayOutEventName::RecompProgress, move |event| {
                // What Settings would show when it hears that the install is done.
                let PlayOutEvent::RecompProgress(p) = event else {
                    return;
                };
                if p.phase != RecompProgressPhase::Done {
                    return;
                }
                let service = told.get().and_then(Weak::upgrade).expect("the service");
                let view = tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(service.get_recomp_settings())
                });
                rows.lock().push(view.unwrap().rows.first().cloned());
            }));
        }),
    );
    let _ = service.set(Arc::downgrade(&h.service));
    install_and_wait(&h, ZELDA).await;
    install_tag(&h, ZELDA, Some("v1.0.0")).await;
    let rows = at_done.lock().clone();
    let tags: Vec<Option<String>> = rows
        .iter()
        .map(|r| r.as_ref().map(|r| r.installed.tag.clone()))
        .collect();
    assert_eq!(
        tags,
        [Some("v2.0.0".to_string()), Some("v1.0.0".to_string())]
    );
    let last = rows[1].as_ref().unwrap();
    assert_eq!(last.installed.pinned_tag.as_deref(), Some("v1.0.0"));
}

#[tokio::test]
async fn an_update_check_that_started_before_a_pin_does_not_offer_the_pinned_one_an_update() {
    let env = Env::new();
    let gate = Gate::new(true);
    let held = gate.clone();
    let h = harness(
        &env,
        over(move |d, _| {
            d.fetch_releases = Some(Arc::new(move |_, _, force| {
                let held = held.clone();
                async move {
                    if force {
                        held.wait().await;
                    }
                    Ok(two_releases())
                }
                .boxed()
            }))
        }),
    );
    install_tag(&h, ZELDA, Some("v1.0.0")).await;
    gate.close();
    let service = h.service.clone();
    let check = tokio::spawn(async move { service.check_recomp_updates().await });
    sleep_ms(20).await;
    // Pinned while the check waits for the releases.
    let set = h.service.set_recomp_version(ZELDA, Some("v1.0.0")).await;
    set.unwrap();
    assert!(!check.is_finished());
    gate.open();
    assert_eq!(check.await.unwrap().unwrap(), no_updates());
    assert_eq!(h.row().await.update, None);
    assert_eq!(page_updates(&h).await, no_updates());
}

#[tokio::test]
async fn automatic_updates_skip_a_pinned_recompilation() {
    let env = Env::new();
    let h = harness(&env, over(|d, _| d.start_delay_ms = Some(10)));
    install_and_wait(&h, ZELDA).await;
    switch_and_wait(&h, Some("v1.0.0")).await;
    h.service.set_recomp_auto_update(ZELDA, true).await.unwrap();
    h.service.start();
    until("the release check", || async {
        h.row().await.release.is_some()
    })
    .await;
    sleep_ms(50).await;
    assert_eq!(h.install_tags(), ["v2.0.0", "v1.0.0"]);
}

#[tokio::test]
async fn refuses_a_tag_that_is_not_a_release_one_without_a_windows_download_and_while_installing() {
    let env = Env::new();
    let gate = Gate::new(true);
    let h = harness(
        &env,
        Opts {
            releases: with_releases(vec![
                release("v2.0.0", "2026-10-01T00:00:00Z"),
                release_of(
                    "v1.5.0",
                    "2026-06-01T00:00:00Z",
                    "Zelda64Recompiled-Linux.tar.gz",
                ),
                release("v1.0.0", "2026-01-01T00:00:00Z"),
            ]),
            install_gate: Some(gate.clone()),
            ..Opts::default()
        },
    );
    install_and_wait(&h, ZELDA).await;
    let refused = |id: &'static str, tag: Option<&'static str>| {
        let h = &h;
        async move { err_of(h.service.set_recomp_version(id, tag).await) }
    };
    assert_contains(&refused(ZELDA, Some("v9.9.9")).await, "not a release");
    assert_contains(&refused(ZELDA, Some("v1.5.0")).await, "no Windows download");
    assert_contains(&refused(OTHER, Some("v1.0.0")).await, "not installed");
    gate.close();
    let set = h.service.set_recomp_version(ZELDA, Some("v1.0.0")).await;
    set.unwrap();
    until_eq(2, || async { h.installs().len() }).await;
    assert_contains(&refused(ZELDA, None).await, "installing");
    gate.open();
    until_eq("v1.0.0".to_string(), || async {
        h.row().await.installed.tag
    })
    .await;
}

#[tokio::test]
async fn uninstalling_clears_the_pin() {
    let env = Env::new();
    let h = harness(&env, Opts::default());
    install_and_wait(&h, ZELDA).await;
    switch_and_wait(&h, Some("v1.0.0")).await;
    h.service.uninstall_recomp(ZELDA).await.unwrap();
    install_and_wait(&h, ZELDA).await;
    assert_matches(
        &h.row().await.installed,
        json!({ "tag": "v2.0.0", "pinnedTag": null }),
    );
}
