use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use futures::FutureExt;
use parking_lot::Mutex;
use serde_json::{json, Map, Value};

use super::helper::{
    create_ingame_helper, parse_helper_line, parse_inject, parse_peer_party_invite, parse_probe,
    HelperFailure, HelperOutput, HelperRun, HelperRunner, IngameHelper, IngameHelperDeps,
    InjectOptions, InjectResult, InjectStep, PeerPartyInviteAnswer, ProbeResult, HELPER_EXE,
    OVERLAY_DLL, PEERPARTY_INVITE_TIMEOUT_MS,
};
use crate::logger::Logger;

const PROBE_LINE: &str = r#"{"ok":true,"pid":1234,"arch":"x64","elevated":false,"protected":false,"appContainer":false,"antiCheat":[],"graphics":["d3d11","dxgi"],"injected":false,"exe":"C:\\G\\Spel2.exe"}"#;

const DIR: &str = "C:\\app\\resources\\ingame";

#[derive(Debug, Clone, PartialEq)]
struct Call {
    file: PathBuf,
    args: Vec<String>,
    timeout: u64,
}

struct Fixture {
    h: Arc<dyn IngameHelper>,
    calls: Arc<Mutex<Vec<Call>>>,
    #[allow(dead_code)]
    kills: Arc<AtomicUsize>,
}

impl Fixture {
    fn calls(&self) -> Vec<Call> {
        self.calls.lock().clone()
    }
}

fn printed(stdout: &str) -> HelperOutput {
    HelperOutput {
        code: Some(0),
        stdout: stdout.to_string(),
        error: None,
    }
}

fn helper_with(answers: Vec<(&str, HelperOutput)>, present: bool) -> Fixture {
    let answers: HashMap<String, HelperOutput> = answers
        .into_iter()
        .map(|(command, output)| (command.to_string(), output))
        .collect();
    let calls: Arc<Mutex<Vec<Call>>> = Arc::new(Mutex::new(Vec::new()));
    let kills = Arc::new(AtomicUsize::new(0));
    let run: HelperRunner = {
        let calls = calls.clone();
        let kills = kills.clone();
        Arc::new(move |file: &Path, args: &[String], timeout: u64| {
            calls.lock().push(Call {
                file: file.to_path_buf(),
                args: args.to_vec(),
                timeout,
            });
            let output = args
                .first()
                .and_then(|command| answers.get(command))
                .cloned()
                .unwrap_or_else(|| printed(""));
            let kills = kills.clone();
            HelperRun {
                done: futures::future::ready(output).boxed(),
                kill: Arc::new(move || {
                    kills.fetch_add(1, Ordering::SeqCst);
                }),
            }
        })
    };
    let h = create_ingame_helper(IngameHelperDeps {
        log: Logger::silent(),
        dir: PathBuf::from(DIR),
        run: Some(run),
        exists: Some(Arc::new(move |_path: &Path| {
            futures::future::ready(present).boxed()
        })),
    });
    Fixture { h, calls, kills }
}

fn helper(answers: Vec<(&str, &str)>) -> Fixture {
    helper_with(
        answers
            .into_iter()
            .map(|(command, stdout)| (command, printed(stdout)))
            .collect(),
        true,
    )
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        other => panic!("not an object: {other}"),
    }
}

fn strs(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

// --- parseHelperLine -----------------------------------------------------------------------------------------------

#[test]
fn takes_the_last_json_object_line() {
    assert_eq!(
        parse_helper_line("noise\r\n{\"a\":1}\r\n{\"b\":2}\r\n"),
        Some(object(json!({ "b": 2 })))
    );
    assert_eq!(
        parse_helper_line("{\"a\":1}\n{broken"),
        Some(object(json!({ "a": 1 })))
    );
    assert_eq!(parse_helper_line(""), None);
    assert_eq!(parse_helper_line("[1]"), None);
}

// --- parseProbe / parseInject --------------------------------------------------------------------------------------

#[test]
fn reads_a_full_probe_and_refuses_an_incomplete_one() {
    let line = object(serde_json::from_str(PROBE_LINE).unwrap());
    match parse_probe(Some(&line), 1234) {
        Some(ProbeResult::Ok(p)) => {
            assert_eq!(p.arch, "x64");
            assert_eq!(p.graphics, strs(&["d3d11", "dxgi"]));
            assert_eq!(p.exe, "C:\\G\\Spel2.exe");
        }
        other => panic!("not a full probe: {other:?}"),
    }
    match parse_probe(Some(&object(json!({ "ok": true, "arch": "x64" }))), 1) {
        Some(ProbeResult::Failed(failure)) => assert_eq!(failure.step, "parse"),
        other => panic!("not refused: {other:?}"),
    }
    assert_eq!(
        parse_probe(
            Some(&object(
                json!({ "ok": false, "error": "denied", "step": "open" })
            )),
            1
        ),
        Some(ProbeResult::Failed(HelperFailure {
            pid: 1,
            error: "denied".to_string(),
            step: "open".to_string(),
        }))
    );
    assert_eq!(parse_probe(None, 1), None);
}

#[test]
fn reads_inject_answers() {
    assert_eq!(
        parse_inject(Some(&object(json!({ "ok": true, "step": "done" }))), 5),
        Some(InjectResult::Ok {
            pid: 5,
            step: InjectStep::Done
        })
    );
    assert_eq!(
        parse_inject(Some(&object(json!({ "ok": true, "step": "already" }))), 5),
        Some(InjectResult::Ok {
            pid: 5,
            step: InjectStep::Already
        })
    );
    assert_eq!(
        parse_inject(
            Some(&object(
                json!({ "ok": false, "error": "x", "step": "thread" })
            )),
            5
        ),
        Some(InjectResult::Failed(HelperFailure {
            pid: 5,
            error: "x".to_string(),
            step: "thread".to_string(),
        }))
    );
    let weird = parse_inject(Some(&object(json!({ "ok": true, "step": "weird" }))), 5);
    assert!(matches!(weird, Some(InjectResult::Failed(_))));
}

// --- createIngameHelper --------------------------------------------------------------------------------------------

#[tokio::test]
async fn runs_probe_inject_and_watch_with_their_arguments_and_timeouts() {
    let t = helper(vec![
        ("probe", PROBE_LINE),
        ("inject", r#"{"ok":true,"pid":1234,"step":"done"}"#),
        ("watch", r#"{"pid":1234,"exitCode":3221225477}"#),
    ]);
    assert!(t.h.probe(1234).await.is_some_and(|p| p.ok()));
    assert_eq!(
        t.calls()[0],
        Call {
            file: Path::new(DIR).join(HELPER_EXE),
            args: strs(&["probe", "--pid", "1234"]),
            timeout: 5000,
        }
    );
    if cfg!(windows) {
        assert_eq!(
            t.calls()[0].file.to_string_lossy(),
            "C:\\app\\resources\\ingame\\PlayOutIngame64.exe"
        );
    }
    assert_eq!(
        t.h.inject(InjectOptions {
            pid: 1234,
            dll: t.h.dll(),
            pipe: "\\\\.\\pipe\\x".to_string(),
            token: "ab".to_string(),
            playout_pid: 9,
        })
        .await,
        Some(InjectResult::Ok {
            pid: 1234,
            step: InjectStep::Done
        })
    );
    let dll = Path::new(DIR).join(OVERLAY_DLL);
    if cfg!(windows) {
        assert_eq!(
            dll.to_string_lossy(),
            "C:\\app\\resources\\ingame\\PlayOutOverlay64.dll"
        );
    }
    assert_eq!(
        t.calls()[1].args,
        strs(&[
            "inject",
            "--pid",
            "1234",
            "--dll",
            &dll.to_string_lossy(),
            "--pipe",
            "\\\\.\\pipe\\x",
            "--token",
            "ab",
            "--playout-pid",
            "9",
        ])
    );
    assert_eq!(t.h.watch(1234).await, Some(0xc000_0005_i64));
    assert_eq!(t.calls()[2].args, strs(&["watch", "--pid", "1234"]));
    assert_eq!(t.calls()[2].timeout, 0);
}

#[tokio::test]
async fn is_unavailable_without_its_files_no_runs_null_answers() {
    let t = helper_with(vec![("probe", printed(PROBE_LINE))], false);
    assert!(!t.h.available().await);
    assert_eq!(t.h.probe(1).await, None);
    assert_eq!(
        t.h.inject(InjectOptions {
            pid: 1,
            dll: PathBuf::from("d"),
            pipe: "p".to_string(),
            token: "t".to_string(),
            playout_pid: 2,
        })
        .await,
        None
    );
    assert_eq!(t.h.watch(1).await, None);
    assert_eq!(t.calls().len(), 0);
}

#[tokio::test]
async fn gives_null_for_a_helper_that_printed_nothing() {
    let t = helper_with(
        vec![
            (
                "probe",
                HelperOutput {
                    code: None,
                    stdout: String::new(),
                    error: None,
                },
            ),
            (
                "watch",
                HelperOutput {
                    code: Some(1),
                    stdout: "oops".to_string(),
                    error: None,
                },
            ),
        ],
        true,
    );
    assert_eq!(t.h.probe(1).await, None);
    assert_eq!(t.h.watch(1).await, None);
}

#[tokio::test]
async fn stops_running_watches_on_dispose() {
    let calls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let run: HelperRunner = {
        let calls = calls.clone();
        Arc::new(move |_file: &Path, _args: &[String], _timeout: u64| {
            let (finish, finished) = tokio::sync::oneshot::channel::<HelperOutput>();
            let finish = Mutex::new(Some(finish));
            let calls = calls.clone();
            HelperRun {
                done: async move { finished.await.unwrap_or_default() }.boxed(),
                kill: Arc::new(move || {
                    calls.lock().push("kill".to_string());
                    if let Some(finish) = finish.lock().take() {
                        let _ = finish.send(HelperOutput {
                            code: None,
                            stdout: String::new(),
                            error: None,
                        });
                    }
                }),
            }
        })
    };
    let h = create_ingame_helper(IngameHelperDeps {
        log: Logger::silent(),
        dir: PathBuf::from("d"),
        run: Some(run),
        exists: Some(Arc::new(|_path: &Path| {
            futures::future::ready(true).boxed()
        })),
    });
    let watched = {
        let h = h.clone();
        tokio::spawn(async move { h.watch(5).await })
    };
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    h.dispose();
    assert_eq!(watched.await.unwrap(), None);
    assert_eq!(*calls.lock(), vec!["kill".to_string()]);
}

// --- peerparty-invite ----------------------------------------------------------------------------------------------

#[tokio::test]
async fn runs_the_command_with_no_arguments_and_reads_whether_a_game_took_the_invite() {
    let taken = helper(vec![("peerparty-invite", r#"{"ok":true,"taken":true}"#)]);
    assert_eq!(
        taken.h.peer_party_invite().await,
        Some(PeerPartyInviteAnswer::Ok { taken: true })
    );
    let calls = taken.calls();
    assert_eq!(calls.len(), 1);
    assert!(calls[0]
        .file
        .to_string_lossy()
        .ends_with("PlayOutIngame64.exe"));
    assert_eq!(calls[0].args, strs(&["peerparty-invite"]));
    assert_eq!(calls[0].timeout, PEERPARTY_INVITE_TIMEOUT_MS);
    assert_eq!(
        helper(vec![("peerparty-invite", r#"{"ok":true,"taken":false}"#)])
            .h
            .peer_party_invite()
            .await,
        Some(PeerPartyInviteAnswer::Ok { taken: false })
    );
    assert_eq!(
        helper(vec![(
            "peerparty-invite",
            r#"{"ok":false,"error":"PeerParty's invite event could not be opened (Windows error 5)","step":"event"}"#
        )])
        .h
        .peer_party_invite()
        .await,
        Some(PeerPartyInviteAnswer::Failed {
            error: "PeerParty's invite event could not be opened (Windows error 5)".to_string()
        })
    );
}

#[tokio::test]
async fn gives_null_for_no_answer_an_older_helper_usage_error_or_a_missing_one() {
    assert_eq!(helper(vec![]).h.peer_party_invite().await, None);
    assert_eq!(
        parse_peer_party_invite(Some(&object(json!({ "ok": true })))),
        None
    );
    assert_eq!(parse_peer_party_invite(None), None);
    // An older helper refuses the command as a usage error: shown as that error.
    assert_eq!(
        parse_peer_party_invite(Some(&object(json!({
            "ok": false,
            "error": "--pid is missing or not a process id",
            "step": "usage"
        })))),
        Some(PeerPartyInviteAnswer::Failed {
            error: "--pid is missing or not a process id".to_string()
        })
    );
    let missing = helper_with(
        vec![("peerparty-invite", printed(r#"{"ok":true,"taken":true}"#))],
        false,
    );
    assert_eq!(missing.h.peer_party_invite().await, None);
    assert!(missing.calls().is_empty());
}
