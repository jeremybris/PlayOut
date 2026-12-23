//! The Library tabs kept the same on paired computers.

use playout_shared::types::LibraryTabDef;

use super::super::host_client::LibraryTabsAnswer;
use super::support::*;

const NEVER: &str = "1970-01-01T00:00:00.000Z";

fn tab_sorted(id: &str, sort: &str) -> Value {
    json!({
        "id": id,
        "filters": {
            "platforms": [],
            "stores": [],
            "genres": [],
            "eras": [],
            "tags": [],
            "sizes": [],
            "hltb": [],
            "controls": [],
            "players": [],
            "online": [],
            "hidden": false,
            "favorites": false,
            "recomp": false
        },
        "sort": sort,
        "sortReversed": false,
        "playableFirst": true
    })
}

fn tab(id: &str) -> Value {
    tab_sorted(id, "title-asc")
}

/// The tabs of a PC, set by its user.
fn put(settings: &mut Settings, tabs: &[Value]) {
    let tabs: Vec<LibraryTabDef> = tabs
        .iter()
        .map(|tab| serde_json::from_value(tab.clone()).unwrap())
        .collect();
    settings.ui.library_tabs = Some(tabs);
}

fn tabs_of(s: &Setup) -> Value {
    js(s.settings.now().ui.library_tabs)
}

fn count(tabs: &Value) -> usize {
    tabs.as_array().map_or(0, Vec::len)
}

fn doc_of(tabs: &[Value], updated_at: &str, by: &str) -> Value {
    json!({ "v": 1, "tabs": tabs, "updatedAt": updated_at, "by": by })
}

async fn host(
    change: impl FnOnce(&mut Settings) + 'static,
    secrets: Option<Arc<dyn SecretsStore>>,
) -> (Setup, Arc<dyn HostHandlers>) {
    host_pc(Options {
        sync_tabs: Some(None),
        secrets,
        settings: patch(move |x| {
            put(x, &[tab("h1")]);
            change(x);
        }),
        ..Default::default()
    })
    .await
}

/// What a host answers this client's copy with; Null: nothing (403).
fn exchange(handlers: &Arc<dyn HostHandlers>, id: &str, body: Value) -> Value {
    js(handlers.library_tabs(&ctx_of(id), &body).unwrap())
}

type Asked = Calls<(Value, i64)>;

/// A client paired with host-1, whose tabs exchange goes to `answer`.
async fn client(
    answer: impl Fn(Value, i64) -> Option<LibraryTabsAnswer> + Send + Sync + 'static,
    change: impl FnOnce(&mut Settings) + 'static,
    is_also_client: bool,
) -> (Setup, Asked) {
    let secrets = paired(&temp_dir()).await;
    if is_also_client {
        also_client(&secrets).await;
    }
    let asked = Asked::default();
    let s = setup(Options {
        secrets: Some(secrets),
        sync_tabs: Some(Some(50)),
        settings: patch(move |x| {
            put(x, &[tab("c1")]);
            change(x);
        }),
        io: to_host(Conn {
            library_tabs: answers(with!([asked] move |(doc, now): (Value, i64)| {
                asked.push((doc.clone(), now));
                Ok(answer(doc, now))
            })),
            ..Default::default()
        }),
        ..Default::default()
    })
    .await;
    s.start().await;
    (s, asked)
}

fn answer_with(doc: Value) -> Option<LibraryTabsAnswer> {
    Some(LibraryTabsAnswer {
        doc,
        now: Some(json!(now_ms())),
    })
}

#[test]
fn as_host_offline_mode_this_pc_s_own_setting_is_in_nothing_a_paired_pc_gets() {
    run(async {
        let (s, handlers) = host(
            |x| {
                x.library.offline_mode = true;
                x.scrapers.steamgriddb.api_key = "fake-key-1".to_string();
            },
            None,
        )
        .await;
        assert!(s.settings.now().library.offline_mode);
        let t = now_ms();
        let ctx = ctx_of("client-1");
        let answers = [
            js(handlers.info()),
            js(handlers.library(&ctx).await.unwrap()),
            js(handlers.logins(&ctx).unwrap()),
            exchange(
                &handlers,
                "client-1",
                json!({ "doc": doc_of(&[tab("c1")], &iso(t), "client-1"), "now": t }),
            ),
        ];
        // Each answer is real (a check of nothing would pass whatever is sent).
        assert_has(
            &answers[2],
            json!({ "steamgriddb": { "apiKey": "fake-key-1" } }),
        );
        assert_has(&answers[3], json!({ "doc": { "tabs": [tab("c1")] } }));
        for answer in answers {
            let answer = answer.to_string();
            assert!(!answer.to_lowercase().contains("offlinemode"), "{answer}");
            assert!(!answer.contains("\"library\":{"), "{answer}");
        }
    });
}

#[test]
fn as_host_takes_a_newer_copy_from_a_client_and_answers_with_it_an_older_one_gets_the_host_copy() {
    run(async {
        let (s, handlers) = host(|_| {}, None).await;
        let t = now_ms();
        let newer = doc_of(&[tab("c1")], &iso(t), "client-1");
        let answer = exchange(&handlers, "client-1", json!({ "doc": newer, "now": t }));
        assert_eq!(tabs_of(&s), json!([tab("c1")]));
        assert_has(
            answer,
            json!({ "doc": { "tabs": [tab("c1")], "by": "client-1" } }),
        );
        // An older (never edited) copy: the host keeps its own and answers with it.
        let old = doc_of(&[tab("x")], NEVER, "client-2");
        assert_has(
            exchange(&handlers, "client-2", json!({ "doc": old, "now": t })),
            json!({ "doc": { "tabs": [tab("c1")] } }),
        );
        assert_eq!(tabs_of(&s), json!([tab("c1")]));
    });
}

#[test]
fn as_host_ignores_a_malformed_copy() {
    run(async {
        let (s, handlers) = host(|_| {}, None).await;
        let body = json!({ "doc": { "v": 1, "tabs": "no" } });
        assert_has(
            exchange(&handlers, "client-1", body),
            json!({ "doc": { "tabs": [tab("h1")] } }),
        );
        assert_eq!(tabs_of(&s), json!([tab("h1")]));
    });
}

#[test]
fn as_host_answers_nothing_403_while_the_sync_is_off_here_and_takes_nothing() {
    run(async {
        let (s, handlers) = host(|x| x.streaming.sync_library_tabs = false, None).await;
        let newer = doc_of(&[tab("c1")], &iso(now_ms()), "client-1");
        assert_eq!(
            exchange(
                &handlers,
                "client-1",
                json!({ "doc": newer, "now": now_ms() })
            ),
            Value::Null
        );
        assert_eq!(tabs_of(&s), json!([tab("h1")]));
    });
}

#[test]
fn as_host_nothing_with_a_pc_that_is_this_pc_s_own_host() {
    run(async {
        let secrets = paired_secrets(&temp_dir(), &[("client-1", "192.168.1.30")]).await;
        let (_s, handlers) = host(|_| {}, Some(secrets)).await;
        assert_eq!(
            exchange(&handlers, "client-1", json!({ "doc": null })),
            Value::Null
        );
    });
}

#[test]
fn as_client_takes_the_host_s_tabs_on_first_contact_without_stamping_or_sending_them_back() {
    run(async {
        let host_doc = doc_of(&[tab("h1"), tab("h2")], NEVER, "host-1");
        let (s, asked) = client(move |_, _| answer_with(host_doc.clone()), |_| {}, false).await;
        s.service.refresh_remote_library().await;
        until(|| count(&tabs_of(&s)) == 2).await;
        assert_eq!(tabs_of(&s), json!([tab("h1"), tab("h2")]));
        assert_has(
            asked.at(0).0,
            json!({ "tabs": [tab("c1")], "updatedAt": NEVER }),
        );
        // Taking them was no local change: no exchange follows the pause.
        later(200).await;
        assert_eq!(asked.len(), 1);
    });
}

#[test]
fn as_client_a_burst_of_tab_changes_here_goes_to_the_host_once_after_the_pause() {
    run(async {
        let (s, asked) = client(|doc, _| answer_with(doc), |_| {}, false).await;
        s.service.refresh_remote_library().await;
        until(|| asked.len() == 1).await;
        let changed = [tab("c1"), tab_sorted("c2", "recent")];
        s.settings.set(|x| put(x, &[tab("c1"), tab("c2")]));
        s.settings.set(|x| put(x, &changed));
        assert_eq!(asked.len(), 1);
        until(|| asked.len() == 2).await;
        let sent = asked.at(1).0;
        assert_eq!(sent["tabs"], json!(changed));
        assert_ne!(sent["updatedAt"], NEVER);
        later(200).await;
        assert_eq!(asked.len(), 2);
    });
}

#[test]
fn as_client_nothing_is_sent_or_taken_while_the_sync_is_off_here() {
    run(async {
        let (s, asked) = client(
            |_, _| answer_with(doc_of(&[tab("h")], &iso(now_ms() - 60_000), "host-1")),
            |x| x.streaming.sync_library_tabs = false,
            false,
        )
        .await;
        s.service.refresh_remote_library().await;
        s.settings.set(|x| put(x, &[tab("c2")]));
        later(200).await;
        assert!(asked.is_empty());
        assert_eq!(tabs_of(&s), json!([tab("c2")]));
        // Switched on: the tabs go at once; the change made while it was off is the newest and stays.
        s.settings.set(|x| x.streaming.sync_library_tabs = true);
        until(|| !asked.is_empty()).await;
        assert_has(asked.at(0).0, json!({ "tabs": [tab("c2")] }));
        assert_eq!(tabs_of(&s), json!([tab("c2")]));
    });
}

#[test]
fn as_client_nothing_with_a_host_that_is_also_its_client() {
    run(async {
        let (s, asked) = client(|_, _| None, |_| {}, true).await;
        s.service.refresh_remote_library().await;
        s.settings.set(|x| put(x, &[tab("c2")]));
        later(200).await;
        assert!(asked.is_empty());
    });
}

#[test]
fn a_change_on_client_a_reaches_the_host_then_client_b() {
    run(async {
        let (h, handlers) = host(|_| {}, None).await;
        let via = |id: &'static str| {
            let handlers = handlers.clone();
            move |doc: Value, now: i64| {
                let body = json!({ "doc": doc, "now": now });
                let answer = handlers.library_tabs(&ctx_of(id), &body).unwrap()?;
                Some(LibraryTabsAnswer {
                    doc: answer.doc,
                    now: Some(json!(answer.now)),
                })
            }
        };
        let (a, _) = client(via("client-a"), |_| {}, false).await;
        let (b, _) = client(via("client-b"), |_| {}, false).await;
        a.service.refresh_remote_library().await;
        b.service.refresh_remote_library().await;
        until(|| tabs_of(&b)[0]["id"] == "h1").await;
        until(|| tabs_of(&a)[0]["id"] == "h1").await;
        assert_eq!(tabs_of(&h), json!([tab("h1")]));

        let changed = [tab("h1"), tab_sorted("a2", "size")];
        a.settings.set(|x| put(x, &changed));
        until(|| count(&tabs_of(&h)) == 2).await;
        assert_eq!(tabs_of(&h), json!(changed));
        b.service.refresh_remote_library().await;
        until(|| count(&tabs_of(&b)) == 2).await;
        assert_eq!(tabs_of(&b), json!(changed));
    });
}
