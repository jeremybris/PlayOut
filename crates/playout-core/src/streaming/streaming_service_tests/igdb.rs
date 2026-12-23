//! The IGDB login kept the same both ways between paired computers.

use std::collections::HashMap;

use playout_shared::types::{IgdbCredentials, ScrapersSettingsPatch};

use super::super::host_client::IgdbLoginAnswer;
use super::super::streaming_service::{StreamingServiceDepsIgdbLogin, IGDB_EDIT_QUIET_MS};
use super::support::*;
use crate::logger::create_logger;
use crate::scrapers::igdb_login::IgdbLoginStatus::{self, Rejected, Unknown, Works};

const T_OLD: &str = "2026-10-01T00:00:00.000Z";
const T_NEW: &str = "2026-11-28T10:00:00.000Z";

// --- the log -----------------------------------------------------------------------------------------------------------

/// Every line logged on this thread, as "level message".
#[derive(Clone, Default)]
struct Lines(Calls<String>);

struct MessageOf(String);

impl tracing::field::Visit for MessageOf {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

impl tracing::Subscriber for Lines {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut message = MessageOf(String::new());
        event.record(&mut message);
        let level = event.metadata().level().as_str().to_lowercase();
        self.0.push(format!("{level} {}", message.0));
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

/// The test's runtime runs on this thread alone, so the lines logged while the guard lives come here.
struct Recording {
    lines: Calls<String>,
    _guard: tracing::subscriber::DefaultGuard,
}

fn recording_log() -> Recording {
    let lines = Lines::default();
    Recording {
        lines: lines.0.clone(),
        _guard: tracing::subscriber::set_default(lines),
    }
}

// --- this PC's IGDB login ----------------------------------------------------------------------------------------------

/// What igdb_login.rs knows (by "id|secret"), and Settings as the app writes an adopted pair.
#[derive(Clone)]
struct Igdb {
    known: Arc<Mutex<HashMap<String, IgdbLoginStatus>>>,
    /// What verify finds for this PC's own pair.
    twitch: Arc<Mutex<IgdbLoginStatus>>,
    settings: Arc<Mutex<Option<Arc<FakeSettings>>>>,
    verified: Arc<AtomicUsize>,
    adopted: Arc<AtomicUsize>,
}

impl Igdb {
    fn new(known: &[(&str, IgdbLoginStatus)]) -> Self {
        let known = known
            .iter()
            .map(|(pair, status)| (pair.to_string(), *status));
        Igdb {
            known: Arc::new(Mutex::new(known.collect())),
            twitch: Arc::new(Mutex::new(Unknown)),
            settings: Arc::default(),
            verified: Arc::default(),
            adopted: Arc::default(),
        }
    }

    fn settings(&self) -> Arc<FakeSettings> {
        self.settings.lock().clone().unwrap()
    }

    fn knows(&self, pair: &str, status: IgdbLoginStatus) {
        self.known.lock().insert(pair.to_string(), status);
    }

    fn twitch_answers(&self, status: IgdbLoginStatus) {
        *self.twitch.lock() = status;
    }

    fn verified(&self) -> usize {
        self.verified.load(Ordering::SeqCst)
    }

    fn adopted(&self) -> usize {
        self.adopted.load(Ordering::SeqCst)
    }

    fn dep(&self) -> Option<StreamingServiceDepsIgdbLogin> {
        let (asked, trying, adopting) = (self.clone(), self.clone(), self.clone());
        Some(StreamingServiceDepsIgdbLogin {
            status: Arc::new(move |id, secret| {
                let known = asked.known.lock();
                known
                    .get(&format!("{id}|{secret}"))
                    .copied()
                    .unwrap_or(Unknown)
            }),
            verify: Arc::new(move || {
                trying.verified.fetch_add(1, Ordering::SeqCst);
                let own = trying.settings().now().scrapers.igdb;
                let found = *trying.twitch.lock();
                if found != Unknown {
                    trying.knows(&format!("{}|{}", own.client_id, own.client_secret), found);
                }
                Box::pin(async { Ok(()) })
            }),
            adopt: Arc::new(move |login| {
                adopting.adopted.fetch_add(1, Ordering::SeqCst);
                adopting.settings().set(|x| x.scrapers.igdb = login);
            }),
        })
    }
}

fn pair(client_id: &str, client_secret: &str) -> IgdbCredentials {
    IgdbCredentials {
        client_id: client_id.to_string(),
        client_secret: client_secret.to_string(),
        changed_at: None,
    }
}

fn pair_of(client_secret: &str, changed_at: &str) -> IgdbCredentials {
    IgdbCredentials {
        changed_at: Some(changed_at.to_string()),
        ..pair("app-id", client_secret)
    }
}

fn own(s: &Setup) -> IgdbCredentials {
    s.settings.now().scrapers.igdb
}

fn secret(s: &Setup) -> String {
    own(s).client_secret
}

/// The IGDB login message of another PC.
fn message(client_secret: &str, changed_at: i64, works: IgdbLoginStatus) -> Value {
    json!({
        "clientId": "app-id",
        "clientSecret": client_secret,
        "changedAt": changed_at,
        "works": works,
        "now": now_ms()
    })
}

// --- as host -----------------------------------------------------------------------------------------------------------

struct Host {
    s: Setup,
    handlers: Arc<dyn HostHandlers>,
    igdb: Igdb,
    log: Recording,
    seen: Seen,
}

impl Host {
    /// What it answers the client's login with; Null: nothing (403).
    async fn exchange(&self, message: Value) -> Value {
        let ctx = ctx_named("client-1", "Laptop", "192.168.1.30");
        js(self.handlers.igdb_login(&ctx, &message).await.unwrap())
    }
}

async fn igdb_host(login: IgdbCredentials, known: &[(&str, IgdbLoginStatus)]) -> Host {
    igdb_host_with(login, known, |_| {}, None, None).await
}

async fn igdb_host_with(
    login: IgdbCredentials,
    known: &[(&str, IgdbLoginStatus)],
    change: impl FnOnce(&mut Settings) + 'static,
    secrets: Option<Arc<dyn SecretsStore>>,
    clock: Option<&Arc<AtomicI64>>,
) -> Host {
    let igdb = Igdb::new(known);
    let log = recording_log();
    // The slot is filled before the service starts: the settings come from setup.
    let (s, handlers) = host_pc(Options {
        log: Some(create_logger("streaming")),
        igdb_login: igdb.dep(),
        secrets,
        io: PartialStreamingIo {
            now: clock.and_then(set_clock),
            ..Default::default()
        },
        settings: patch(move |x| {
            x.scrapers.igdb = login;
            change(x);
        }),
        ..Default::default()
    })
    .await;
    *igdb.settings.lock() = Some(s.settings.clone());
    let seen = s.seen(PlayOutEventName::StreamingIgdbLogin);
    Host {
        s,
        handlers,
        igdb,
        log,
        seen,
    }
}

#[test]
fn as_host_its_refused_secret_is_replaced_by_the_client_s_new_one_the_user_s_case_and_only_the_pc_s_name_is_logged(
) {
    run(async {
        let h = igdb_host(
            pair("app-id", "old-secret-value"),
            &[("app-id|old-secret-value", Rejected)],
        )
        .await;
        let answer = h
            .exchange(message("new-secret-value", ms(T_NEW), Unknown))
            .await;
        let now = own(&h.s);
        assert_eq!(now.client_id, "app-id");
        assert_eq!(now.client_secret, "new-secret-value");
        assert!((ms(&now.changed_at.unwrap()) - ms(T_NEW)).abs() < 2000);
        assert_has(
            answer,
            json!({ "clientId": "app-id", "clientSecret": "new-secret-value" }),
        );
        assert_eq!(h.seen.list(), [json!({ "pcName": "Laptop" })]);
        h.log.lines.assert_has("info IGDB login taken from Laptop");
        for line in h.log.lines.list() {
            assert!(!line.contains("new-secret-value"), "{line}");
            assert!(!line.contains("old-secret-value"), "{line}");
        }
    });
}

#[test]
fn as_host_keeps_its_working_pair_against_an_older_or_untried_one_and_answers_with_it() {
    run(async {
        let h = igdb_host(
            pair_of("host-secret", T_NEW),
            &[("app-id|host-secret", Works)],
        )
        .await;
        let answer = h.exchange(message("stale-secret", ms(T_OLD), Works)).await;
        assert_has(
            &answer,
            json!({ "clientSecret": "host-secret", "works": "works" }),
        );
        assert!((answer["changedAt"].as_f64().unwrap() - ms(T_NEW) as f64).abs() < 1.0);
        // A newer pair nobody has tried yet does not replace a working one either.
        h.exchange(message("untried", ms(T_NEW) + 1000, Unknown))
            .await;
        assert_eq!(secret(&h.s), "host-secret");
        assert_eq!(h.igdb.adopted(), 0);
        assert!(h.seen.is_empty());
    });
}

#[test]
fn as_host_the_newest_change_wins_between_two_working_pairs_a_refused_pair_never_wins() {
    run(async {
        let h = igdb_host(
            pair_of("host-secret", T_OLD),
            &[
                ("app-id|host-secret", Works),
                ("app-id|refused-here", Rejected),
            ],
        )
        .await;
        h.exchange(message("refused-there", ms(T_NEW), Rejected))
            .await;
        h.exchange(message("refused-here", ms(T_NEW), Works)).await;
        assert_eq!(secret(&h.s), "host-secret");
        h.exchange(message("client-secret", ms(T_NEW), Works)).await;
        assert_eq!(secret(&h.s), "client-secret");
    });
}

#[test]
fn as_host_tries_its_own_untried_pair_once_before_deciding_against_the_client_s_working_one() {
    run(async {
        let h = igdb_host(pair("app-id", "host-secret"), &[]).await;
        h.igdb.twitch_answers(Rejected);
        h.exchange(message("client-secret", ms(T_OLD), Works)).await;
        assert_eq!(h.igdb.verified(), 1);
        assert_eq!(secret(&h.s), "client-secret");
    });
}

#[test]
fn as_host_a_pair_the_user_is_typing_is_neither_replaced_nor_handed_out_until_it_settles() {
    run(async {
        let clock = Arc::new(AtomicI64::new(ms(T_NEW)));
        let h = igdb_host_with(
            pair("app-id", "host-secret"),
            &[("app-id|host-secret", Rejected)],
            |_| {},
            None,
            Some(&clock),
        )
        .await;
        // The user pastes a new Client ID; the secret comes minutes later (made at dev.twitch.tv meanwhile).
        h.s.settings
            .set(|x| x.scrapers.igdb.client_id = "new-app-id".to_string());
        clock.fetch_add(60_000, Ordering::SeqCst);
        let answer = h.exchange(message("client-secret", ms(T_NEW), Works)).await;
        assert_eq!(answer, Value::Null);
        assert_eq!(h.igdb.adopted(), 0);
        assert_eq!(h.igdb.verified(), 0);
        assert_eq!(own(&h.s).client_id, "new-app-id");
        // Left half-typed past the wait: tried with Twitch, refused, and the client's working pair is taken.
        clock.fetch_add(IGDB_EDIT_QUIET_MS, Ordering::SeqCst);
        h.igdb.twitch_answers(Rejected);
        h.exchange(message("client-secret", ms(T_NEW), Works)).await;
        assert_eq!(own(&h.s).client_id, "app-id");
        assert_eq!(secret(&h.s), "client-secret");
    });
}

#[test]
fn as_host_a_pair_just_typed_that_twitch_accepts_is_exchanged_at_once() {
    run(async {
        let clock = Arc::new(AtomicI64::new(ms(T_NEW)));
        let h = igdb_host_with(
            pair("app-id", "host-secret"),
            &[],
            |_| {},
            None,
            Some(&clock),
        )
        .await;
        h.s.settings
            .set(|x| x.scrapers.igdb.client_secret = "typed-secret".to_string());
        h.igdb.knows("app-id|typed-secret", Works);
        clock.fetch_add(1000, Ordering::SeqCst);
        assert_has(
            h.exchange(message("client-secret", ms(T_OLD), Works)).await,
            json!({ "clientSecret": "typed-secret", "works": "works" }),
        );
        assert_eq!(h.igdb.adopted(), 0);
    });
}

#[test]
fn as_host_nothing_403_while_share_my_logins_is_off_nor_with_its_own_host() {
    run(async {
        let rejected = [("app-id|host-secret", Rejected)];
        let off = igdb_host_with(
            pair("app-id", "host-secret"),
            &rejected,
            |x| x.streaming.share_logins = false,
            None,
            None,
        )
        .await;
        let answer = off
            .exchange(message("client-secret", ms(T_NEW), Unknown))
            .await;
        assert_eq!(answer, Value::Null);
        assert_eq!(secret(&off.s), "host-secret");

        let secrets = paired_secrets(&temp_dir(), &[("client-1", "192.168.1.30")]).await;
        let mine = igdb_host_with(
            pair("app-id", "host-secret"),
            &rejected,
            |_| {},
            Some(secrets),
            None,
        )
        .await;
        let answer = mine
            .exchange(message("client-secret", ms(T_NEW), Unknown))
            .await;
        assert_eq!(answer, Value::Null);
        assert_eq!(mine.igdb.adopted(), 0);
    });
}

// --- as client ---------------------------------------------------------------------------------------------------------

struct Client {
    s: Setup,
    /// The logins sent to the host.
    sent: Calls<Value>,
    /// The other logins filled in.
    filled: Calls<Value>,
    igdb: Igdb,
    log: Recording,
    seen: Seen,
}

#[derive(Default)]
struct ClientOptions {
    known: Vec<(&'static str, IgdbLoginStatus)>,
    logins: Option<Value>,
    settings: Option<Box<dyn FnOnce(&mut Settings)>>,
    is_also_client: bool,
    now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
}

/// A client paired with host-1, whose IGDB exchange answers `answer` (the host's login message, or Off / Old).
async fn igdb_client(
    login: IgdbCredentials,
    answer: impl Fn(Value) -> IgdbLoginAnswer + Send + Sync + 'static,
    options: ClientOptions,
) -> Client {
    let secrets = paired(&temp_dir()).await;
    if options.is_also_client {
        also_client(&secrets).await;
    }
    let sent = Calls::<Value>::default();
    let filled = Calls::<Value>::default();
    let igdb = Igdb::new(&options.known);
    let log = recording_log();
    let logins = options.logins;
    let change = options.settings;
    let fill_logins: FillLoginsFn =
        Arc::new(with!([igdb, filled] move |patch: ScrapersSettingsPatch| {
            filled.push(js(&patch));
            igdb.settings().set(|x| patch.apply_to(&mut x.scrapers));
        }));
    let s = setup(Options {
        secrets: Some(secrets),
        log: Some(create_logger("streaming")),
        fill_logins: Some(fill_logins),
        igdb_login: igdb.dep(),
        settings: patch(move |x| {
            x.scrapers.igdb = login;
            if let Some(change) = change {
                change(x);
            }
        }),
        io: PartialStreamingIo {
            now: options.now,
            ..to_host(Conn {
                igdb_login: answers(with!([sent] move |message: Value| {
                    sent.push(message.clone());
                    Ok(answer(message))
                })),
                logins: answers(move |()| Ok(logins.clone())),
                ..Default::default()
            })
        },
        ..Default::default()
    })
    .await;
    *igdb.settings.lock() = Some(s.settings.clone());
    let seen = s.seen(PlayOutEventName::StreamingIgdbLogin);
    s.start().await;
    Client {
        s,
        sent,
        filled,
        igdb,
        log,
        seen,
    }
}

/// The host answers with its own login.
fn host_message(client_secret: &str, changed_at: &str, works: IgdbLoginStatus) -> IgdbLoginAnswer {
    answer_of(message(client_secret, ms(changed_at), works))
}

fn answer_of(message: Value) -> IgdbLoginAnswer {
    IgdbLoginAnswer::Answer(message.as_object().unwrap().clone())
}

#[test]
fn as_client_a_half_typed_pair_is_not_sent_nor_replaced_by_the_host_s_while_the_user_types_it() {
    run(async {
        let clock = Arc::new(AtomicI64::new(ms(T_NEW)));
        let c = igdb_client(
            pair_of("old-secret", T_OLD),
            |_| host_message("host-secret", T_OLD, Works),
            ClientOptions {
                known: vec![("app-id|old-secret", Rejected)],
                now: set_clock(&clock),
                ..Default::default()
            },
        )
        .await;
        let settings = &c.s.settings;
        // The fields are cleared to type a new pair: first the new Client ID.
        settings.set(|x| {
            x.scrapers.igdb.client_id.clear();
            x.scrapers.igdb.client_secret.clear();
        });
        settings.set(|x| x.scrapers.igdb.client_id = "new-app-id".to_string());
        clock.fetch_add(30_000, Ordering::SeqCst);
        c.s.service.refresh_remote_library().await;
        later(50).await;
        assert!(c.sent.is_empty());
        assert_eq!(c.igdb.adopted(), 0);
        assert_eq!(own(&c.s).client_id, "new-app-id");
        // The secret lands and Twitch accepts the pair: it goes to the host at the next exchange.
        settings.set(|x| x.scrapers.igdb.client_secret = "new-secret".to_string());
        c.igdb.knows("new-app-id|new-secret", Works);
        c.s.service.refresh_remote_library().await;
        until(|| !c.sent.is_empty()).await;
        assert_has(
            c.sent.at(0),
            json!({
                "clientId": "new-app-id",
                "clientSecret": "new-secret",
                "works": "works"
            }),
        );
        assert!(c.seen.is_empty());
    });
}

#[test]
fn as_client_sends_its_login_when_it_reaches_the_host_takes_the_host_s_newer_working_one_and_nothing_goes_back(
) {
    run(async {
        let c = igdb_client(
            pair_of("old-secret", T_OLD),
            |_| host_message("host-new-secret", T_NEW, Works),
            ClientOptions {
                known: vec![("app-id|old-secret", Works)],
                // GET /v1/logins also has the IGDB login: not filled twice, the other services still are.
                logins: Some(json!({
                    "igdb": { "clientId": "app-id", "clientSecret": "host-new-secret" },
                    "steamgriddb": { "apiKey": "fake-key-1" }
                })),
                ..Default::default()
            },
        )
        .await;
        c.s.service.refresh_remote_library().await;
        until(|| !c.seen.is_empty()).await;
        assert_has(
            c.sent.at(0),
            json!({
                "clientId": "app-id",
                "clientSecret": "old-secret",
                "changedAt": ms(T_OLD),
                "works": "works"
            }),
        );
        assert_eq!(secret(&c.s), "host-new-secret");
        assert_eq!(c.seen.list(), [json!({ "pcName": "Living Room" })]);
        until(|| !c.filled.is_empty()).await;
        let expected = json!({ "steamgriddb": { "apiKey": "fake-key-1" } });
        assert!(c.filled.any(|patch| *patch == expected));
        let lines = c.log.lines.list();
        let taken: Vec<&String> = lines
            .iter()
            .filter(|l| l.contains("IGDB login taken"))
            .collect();
        assert_eq!(taken, ["info IGDB login taken from Living Room"]);
        for line in &lines {
            assert!(!line.contains("old-secret"), "{line}");
            assert!(!line.contains("host-new-secret"), "{line}");
        }

        // The next exchange: this PC now sends the host's own pair and stamp, and takes nothing more.
        let before = c.sent.len();
        c.s.service.refresh_remote_library().await;
        until(|| c.sent.len() > before).await;
        later(50).await;
        let sent = c.sent.at(before);
        assert_has(&sent, json!({ "clientSecret": "host-new-secret" }));
        assert!((sent["changedAt"].as_i64().unwrap() - ms(T_NEW)).abs() < 2000);
        assert_eq!(c.seen.len(), 1);
    });
}

#[test]
fn as_client_keeps_its_own_newer_working_pair_the_host_s_stale_one_never_comes_back() {
    run(async {
        let c = igdb_client(
            pair_of("new-secret", T_NEW),
            |_| host_message("stale-secret", T_OLD, Works),
            ClientOptions {
                known: vec![("app-id|new-secret", Works)],
                ..Default::default()
            },
        )
        .await;
        c.s.service.refresh_remote_library().await;
        until(|| !c.sent.is_empty()).await;
        later(50).await;
        assert_eq!(secret(&c.s), "new-secret");
        assert!(c.seen.is_empty());
    });
}

#[test]
fn as_client_an_older_host_404_gets_the_igdb_login_filled_only_when_this_pc_has_none_as_before() {
    run(async {
        let theirs = json!({ "igdb": { "clientId": "app-id", "clientSecret": "host-secret" } });
        let c = igdb_client(
            pair("", ""),
            |_| IgdbLoginAnswer::Old,
            ClientOptions {
                logins: Some(theirs.clone()),
                ..Default::default()
            },
        )
        .await;
        c.s.service.refresh_remote_library().await;
        until(|| !c.filled.is_empty()).await;
        assert!(c.filled.any(|patch| *patch == theirs));
        assert!(c.seen.is_empty());
    });
}

#[test]
fn as_client_sends_nothing_while_its_own_share_my_logins_is_off_nor_to_a_host_that_is_also_its_client(
) {
    run(async {
        let theirs = |_| host_message("theirs", T_NEW, Works);
        let off = igdb_client(
            pair("app-id", "mine"),
            theirs,
            ClientOptions {
                settings: patch(|x| x.streaming.share_logins = false),
                ..Default::default()
            },
        )
        .await;
        off.s.service.refresh_remote_library().await;
        later(50).await;
        assert!(off.sent.is_empty());
        assert_eq!(secret(&off.s), "mine");

        let both = igdb_client(
            pair("app-id", "mine"),
            theirs,
            ClientOptions {
                is_also_client: true,
                ..Default::default()
            },
        )
        .await;
        both.s.service.refresh_remote_library().await;
        later(50).await;
        assert!(both.sent.is_empty());
    });
}

#[test]
fn as_client_a_login_changed_here_goes_to_the_host_shortly_tried_with_twitch_first() {
    run(async {
        let c = igdb_client(
            pair_of("typed-secret", T_NEW),
            |mut sent| {
                sent["now"] = json!(now_ms());
                answer_of(sent)
            },
            ClientOptions::default(),
        )
        .await;
        c.s.service.refresh_remote_library().await;
        until(|| !c.sent.is_empty()).await;
        c.igdb.twitch_answers(Works);
        let before = c.sent.len();
        c.s.service.igdb_login_changed();
        until(|| c.sent.len() > before).await;
        assert!(c.igdb.verified() > 0);
        assert_has(
            c.sent.at(before),
            json!({ "clientSecret": "typed-secret", "works": "works" }),
        );
    });
}
