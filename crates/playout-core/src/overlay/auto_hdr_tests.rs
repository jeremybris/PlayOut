use std::sync::Arc;

use futures::future::BoxFuture;
use parking_lot::Mutex;

use super::auto_hdr::{
    create_auto_hdr, parse_auto_hdr, parse_reg_query, with_auto_hdr, AutoHdrDeps, AUTO_HDR_KEY,
    AUTO_HDR_VALUE,
};
use crate::system::power::{CommandResult, CommandRunner};

const LIVE: &str = "AutoHDREnable=1;SwapEffectUpgradeEnable=1;VRROptimizeEnable=0;";
const UNABLE: &str = "ERROR: The system was unable to find the specified registry key or value.";

fn result(code: i32, stdout: &str, stderr: &str) -> CommandResult {
    CommandResult {
        code: code.into(),
        stdout: stdout.to_string(),
        stderr: stderr.to_string(),
    }
}

/// A command runner from a plain closure over the arguments.
fn runner(run: impl Fn(&str, &[String]) -> CommandResult + Send + Sync + 'static) -> CommandRunner {
    Arc::new(
        move |file: &str, args: &[String], _timeout_ms: u64| -> BoxFuture<'static, CommandResult> {
            let answer = run(file, args);
            Box::pin(async move { answer })
        },
    )
}

fn deps(run: CommandRunner) -> AutoHdrDeps {
    AutoHdrDeps { run, read: None }
}

fn error_text<T>(result: anyhow::Result<T>) -> String {
    match result {
        Ok(_) => panic!("expected an error"),
        Err(err) => err.to_string(),
    }
}

// --- Auto HDR value ---

#[test]
fn reads_the_auto_hdr_enable_token() {
    assert_eq!(parse_auto_hdr(Some(LIVE)), Some(true));
    assert_eq!(
        parse_auto_hdr(Some("SwapEffectUpgradeEnable=1;AutoHDREnable=0;")),
        Some(false)
    );
    assert_eq!(parse_auto_hdr(Some("AutoHDREnable=2097;")), Some(true));
    assert_eq!(parse_auto_hdr(Some("SwapEffectUpgradeEnable=1;")), None);
    assert_eq!(parse_auto_hdr(Some("")), None);
    assert_eq!(parse_auto_hdr(None), None);
    assert_eq!(parse_auto_hdr(Some("AutoHDREnable=;")), None);
}

#[test]
fn replaces_only_that_token_and_keeps_the_others_in_order() {
    assert_eq!(
        with_auto_hdr(Some(LIVE), false),
        "AutoHDREnable=0;SwapEffectUpgradeEnable=1;VRROptimizeEnable=0;"
    );
    assert_eq!(
        with_auto_hdr(
            Some("SwapEffectUpgradeEnable=1;AutoHDREnable=0;VRROptimizeEnable=0;"),
            true
        ),
        "SwapEffectUpgradeEnable=1;AutoHDREnable=1;VRROptimizeEnable=0;"
    );
    assert_eq!(
        with_auto_hdr(Some("SwapEffectUpgradeEnable=1;"), true),
        "SwapEffectUpgradeEnable=1;AutoHDREnable=1;"
    );
    assert_eq!(with_auto_hdr(None, true), "AutoHDREnable=1;");
    assert_eq!(
        with_auto_hdr(Some("SwapEffectUpgradeEnable=1"), false),
        "SwapEffectUpgradeEnable=1;AutoHDREnable=0;"
    );
    // A repeated token is collapsed into the first.
    assert_eq!(
        with_auto_hdr(Some("AutoHDREnable=1;X=2;AutoHDREnable=1;"), false),
        "AutoHDREnable=0;X=2;"
    );
}

#[test]
fn parses_reg_exes_answer() {
    let out = format!(
        "\r\nHKEY_CURRENT_USER\\Software\\Microsoft\\DirectX\\UserGpuPreferences\r\n    {AUTO_HDR_VALUE}    REG_SZ    {LIVE}\r\n\r\n"
    );
    assert_eq!(
        parse_reg_query(&result(0, &out, "")).unwrap(),
        Some(LIVE.to_string())
    );
    assert_eq!(parse_reg_query(&result(1, "", UNABLE)).unwrap(), None);
    // reg.exe exits 1 for every failure: only its "unable to find" answer means absent.
    assert!(
        error_text(parse_reg_query(&result(1, "", "ERROR: Access is denied.")))
            .contains("Access is denied")
    );
    assert!(error_text(parse_reg_query(&result(1, "", ""))).contains("exit 1"));
    assert!(error_text(parse_reg_query(&result(-1, "", ""))).contains("exit -1"));
}

// --- createAutoHdr ---

struct Fake {
    run: CommandRunner,
    calls: Arc<Mutex<Vec<Vec<String>>>>,
    value: Arc<Mutex<Option<String>>>,
}

impl Fake {
    fn data(&self) -> Option<String> {
        self.value.lock().clone()
    }

    fn calls(&self) -> Vec<Vec<String>> {
        self.calls.lock().clone()
    }
}

fn fake(data: Option<&str>) -> Fake {
    let value = Arc::new(Mutex::new(data.map(str::to_string)));
    let calls: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let run = {
        let value = value.clone();
        let calls = calls.clone();
        runner(move |file, args| {
            let mut call = vec![file.to_string()];
            call.extend(args.iter().cloned());
            calls.lock().push(call);
            match args.first().map(String::as_str) {
                Some("query") => match value.lock().clone() {
                    None => result(1, "", UNABLE),
                    Some(value) => result(
                        0,
                        &format!(
                            "\r\n{AUTO_HDR_KEY}\r\n    {AUTO_HDR_VALUE}    REG_SZ    {value}\r\n"
                        ),
                        "",
                    ),
                },
                Some("add") => {
                    let at = args.iter().position(|a| a == "/d").expect("a /d argument");
                    *value.lock() = Some(args[at + 1].clone());
                    result(0, "", "")
                }
                _ => result(1, "", ""),
            }
        })
    };
    Fake { run, calls, value }
}

#[tokio::test]
async fn reads_first_then_writes_only_the_global_value_with_the_token_changed() {
    let f = fake(Some(LIVE));
    let hdr = create_auto_hdr(deps(f.run.clone()));
    assert_eq!(hdr.read().await.unwrap(), Some(true));
    hdr.write(false).await.unwrap();
    assert_eq!(
        f.data().as_deref(),
        Some("AutoHDREnable=0;SwapEffectUpgradeEnable=1;VRROptimizeEnable=0;")
    );
    let calls = f.calls();
    let add = calls
        .iter()
        .find(|c| c[1] == "add")
        .expect("an add call")
        .clone();
    assert_eq!(
        add,
        vec![
            "reg.exe",
            "add",
            AUTO_HDR_KEY,
            "/v",
            AUTO_HDR_VALUE,
            "/t",
            "REG_SZ",
            "/d",
            "AutoHDREnable=0;SwapEffectUpgradeEnable=1;VRROptimizeEnable=0;",
            "/f"
        ]
    );
    // Every reg.exe call names the global value only.
    for c in &calls {
        assert!(c.iter().any(|a| a == AUTO_HDR_VALUE), "{c:?}");
    }
    assert_eq!(hdr.read().await.unwrap(), Some(false));
}

#[tokio::test]
async fn writes_nothing_when_the_value_already_says_so() {
    let f = fake(Some(LIVE));
    create_auto_hdr(deps(f.run.clone()))
        .write(true)
        .await
        .unwrap();
    assert!(f.calls().iter().all(|c| c[1] != "add"));
}

#[tokio::test]
async fn creates_the_value_when_absent_and_refuses_to_write_over_a_failed_read() {
    let f = fake(None);
    create_auto_hdr(deps(f.run.clone()))
        .write(true)
        .await
        .unwrap();
    assert_eq!(f.data().as_deref(), Some("AutoHDREnable=1;"));
    let denied = runner(|_file, _args| result(1, "", "ERROR: Access is denied."));
    let err = error_text(create_auto_hdr(deps(denied)).write(true).await);
    assert!(err.contains("Access is denied"), "{err}");
}

#[tokio::test]
async fn never_writes_over_the_other_tokens_when_reg_query_times_out_or_cannot_start() {
    for failed_code in [-1, 1] {
        let calls: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
        let run = {
            let calls = calls.clone();
            runner(move |_file, args| {
                calls.lock().push(args.to_vec());
                if args.first().map(String::as_str) == Some("query")
                    && args.iter().any(|a| a == "/v")
                {
                    return result(failed_code, "", "");
                }
                // The key listing fails too (a timeout, or no reg.exe).
                result(-1, "", "")
            })
        };
        let err = error_text(create_auto_hdr(deps(run.clone())).write(true).await);
        assert!(err.contains("reg query failed"), "{err}");
        let err = error_text(create_auto_hdr(deps(run.clone())).read().await);
        assert!(err.contains("reg query failed"), "{err}");
        assert!(!calls.lock().iter().any(|c| c[0] == "add"));
    }
}

#[tokio::test]
async fn tells_not_found_in_another_language_from_a_failure_by_listing_the_key() {
    let calls: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let listing = Arc::new(Mutex::new(format!(
        "\n{AUTO_HDR_KEY}\n    OtherApp.exe    REG_SZ    AppStatus=1;\n"
    )));
    let run = {
        let calls = calls.clone();
        let listing = listing.clone();
        runner(move |_file, args| {
            calls.lock().push(args.to_vec());
            let query = args.first().map(String::as_str) == Some("query");
            if query && args.iter().any(|a| a == "/v") {
                return result(1, "", "FEHLER: Wert nicht gefunden.");
            }
            if query {
                return result(0, &listing.lock(), "");
            }
            result(0, "", "")
        })
    };
    let hdr = create_auto_hdr(deps(run));
    assert_eq!(hdr.read().await.unwrap(), None);
    hdr.write(true).await.unwrap();
    let last = calls.lock().last().cloned().expect("a call");
    assert!(last.iter().any(|a| a == "AutoHDREnable=1;"), "{last:?}");
    // The listing shows the value after all: its data is used, nothing else is lost.
    *listing.lock() = format!("\n{AUTO_HDR_KEY}\n    {AUTO_HDR_VALUE}    REG_SZ    {LIVE}\n");
    hdr.write(false).await.unwrap();
    let last = calls.lock().last().cloned().expect("a call");
    assert!(
        last.iter()
            .any(|a| a == "AutoHDREnable=0;SwapEffectUpgradeEnable=1;VRROptimizeEnable=0;"),
        "{last:?}"
    );
}

#[tokio::test]
async fn reports_a_write_windows_refused() {
    let run = runner(|_file, args| {
        if args.first().map(String::as_str) == Some("query") {
            result(1, "", UNABLE)
        } else {
            result(1, "", "ERROR: denied")
        }
    });
    let err = error_text(create_auto_hdr(deps(run)).write(true).await);
    assert!(err.contains("did not accept"), "{err}");
}
