use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use regex::Regex;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt, WriteHalf};
use tokio_util::sync::CancellationToken;

use super::pipe_server::{
    create_pipe_server, PipeServer, PipeServerDeps, PipeServerEvent, PipeServerEvents, PipeStream,
};
use super::protocol::{encode_json, FromDll, MessageReader, ToDll, PIPE_PREFIX};
use crate::logger::Logger;

const GAME: i64 = 4321;

#[derive(Default)]
struct Opts {
    ping_ms: Option<u64>,
    pong_timeout_ms: Option<u64>,
}

/// Closes the server when the test ends, however it ends (the TS `afterEach`).
struct Served(Arc<dyn PipeServer>);

impl Drop for Served {
    fn drop(&mut self) {
        self.0.close();
    }
}

impl std::ops::Deref for Served {
    type Target = dyn PipeServer;

    fn deref(&self) -> &Self::Target {
        &*self.0
    }
}

async fn server(opts: Opts) -> Served {
    let s = create_pipe_server(PipeServerDeps {
        hello_timeout_ms: Some(300),
        ping_ms: opts.ping_ms,
        pong_timeout_ms: opts.pong_timeout_ms,
        ..PipeServerDeps::new(Logger::silent(), GAME)
    });
    s.listen().await.expect("the pipe listens");
    Served(s)
}

/// One attempt to open the pipe as a client.
async fn try_connect(name: &str) -> std::io::Result<Box<dyn PipeStream>> {
    #[cfg(windows)]
    {
        let client = tokio::net::windows::named_pipe::ClientOptions::new().open(name)?;
        Ok(Box::new(client))
    }
    #[cfg(unix)]
    {
        let client = tokio::net::UnixStream::connect(name).await?;
        Ok(Box::new(client))
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = name;
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "no pipes on this system",
        ))
    }
}

/// Open the pipe, waiting out the moment between two clients in which every instance of it is taken.
async fn connect(name: &str) -> Box<dyn PipeStream> {
    let end = Instant::now() + Duration::from_millis(2000);
    loop {
        match try_connect(name).await {
            Ok(stream) => return stream,
            Err(err) if Instant::now() > end => panic!("could not open {name}: {err}"),
            Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
        }
    }
}

/// A DLL stand-in: connects, collects the messages it gets.
struct Dll {
    writer: Arc<tokio::sync::Mutex<Option<WriteHalf<Box<dyn PipeStream>>>>>,
    got: Arc<Mutex<Vec<u32>>>,
    closed: Arc<AtomicBool>,
    /// Answer whatever arrives with a PONG.
    pong: Arc<AtomicBool>,
    stop: CancellationToken,
}

impl Dll {
    async fn send(&self, r#type: u32, json: Option<Value>) {
        send_on(&self.writer, r#type, json).await;
    }

    fn got(&self, r#type: u32) -> bool {
        self.got.lock().contains(&r#type)
    }

    /// The server closed the pipe (or it broke).
    async fn closed(&self) {
        until(|| self.closed.load(Ordering::SeqCst)).await;
    }

    /// `socket.destroy()`.
    async fn destroy(&self) {
        self.stop.cancel();
        *self.writer.lock().await = None;
    }
}

async fn send_on(
    writer: &tokio::sync::Mutex<Option<WriteHalf<Box<dyn PipeStream>>>>,
    r#type: u32,
    json: Option<Value>,
) {
    let message = encode_json(r#type, json.as_ref()).unwrap();
    if let Some(writer) = writer.lock().await.as_mut() {
        // A pipe the server already closed takes nothing: that is what some tests are about.
        let _ = writer.write_all(&message).await;
        let _ = writer.flush().await;
    }
}

async fn dll(name: &str) -> Dll {
    let stream = connect(name).await;
    let (mut rd, wr) = tokio::io::split(stream);
    let writer = Arc::new(tokio::sync::Mutex::new(Some(wr)));
    let got: Arc<Mutex<Vec<u32>>> = Arc::new(Mutex::new(Vec::new()));
    let closed = Arc::new(AtomicBool::new(false));
    let pong = Arc::new(AtomicBool::new(false));
    let stop = CancellationToken::new();
    {
        let (writer, got, closed, pong, stop) = (
            writer.clone(),
            got.clone(),
            closed.clone(),
            pong.clone(),
            stop.clone(),
        );
        tokio::spawn(async move {
            let mut reader = MessageReader::new();
            let mut buffer = vec![0u8; 16 * 1024];
            loop {
                let read = tokio::select! {
                    _ = stop.cancelled() => break,
                    read = rd.read(&mut buffer) => read,
                };
                match read {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        for m in reader.push(&buffer[..n]).unwrap_or_default() {
                            got.lock().push(m.r#type);
                        }
                        if pong.load(Ordering::SeqCst) {
                            send_on(&writer, FromDll::PONG, None).await;
                        }
                    }
                }
            }
            drop(rd);
            *writer.lock().await = None;
            closed.store(true, Ordering::SeqCst);
        });
    }
    Dll {
        writer,
        got,
        closed,
        pong,
        stop,
    }
}

fn hello(s: &dyn PipeServer, over: Value) -> Option<Value> {
    let mut hello = json!({
        "proto": 1,
        "dll": "0.1.0",
        "pid": GAME,
        "token": s.token(),
        "api": "d3d11",
        "width": 1920,
        "height": 1080,
        "format": 87,
        "exclusive": true,
        "hwnd": "77"
    });
    if let (Some(hello), Value::Object(over)) = (hello.as_object_mut(), over) {
        for (key, value) in over {
            hello.insert(key, value);
        }
    }
    Some(hello)
}

async fn until(cond: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_millis(2000);
    while !cond() {
        if Instant::now() > end {
            panic!("timed out");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn collect(
    s: &dyn PipeServer,
    event: PipeServerEvent,
    seen: &Arc<Mutex<Vec<String>>>,
    describe: impl Fn(&PipeServerEvents) -> String + Send + Sync + 'static,
) {
    let seen = seen.clone();
    let _ = s.on(
        event,
        Arc::new(move |payload: &PipeServerEvents| seen.lock().push(describe(payload))),
    );
}

fn gone_reasons(s: &dyn PipeServer, gone: &Arc<Mutex<Vec<String>>>) {
    collect(s, PipeServerEvent::Gone, gone, |g| match g {
        PipeServerEvents::Gone { reason } => reason.clone(),
        other => panic!("not gone: {other:?}"),
    });
}

#[test]
fn names_the_pipe_with_32_hex_characters_and_makes_a_64_hex_token() {
    let s = create_pipe_server(PipeServerDeps::new(Logger::silent(), 1));
    let name = Regex::new(&format!("^{}[0-9a-f]{{32}}$", regex::escape(PIPE_PREFIX))).unwrap();
    assert!(name.is_match(&s.name()), "{}", s.name());
    assert!(Regex::new("^[0-9a-f]{64}$").unwrap().is_match(&s.token()));
    assert_ne!(
        create_pipe_server(PipeServerDeps::new(Logger::silent(), 1)).token(),
        s.token()
    );
}

#[tokio::test]
async fn accepts_a_hello_with_the_token_version_and_pid_then_pings_and_passes_messages_on() {
    let s = server(Opts {
        ping_ms: Some(30),
        ..Default::default()
    })
    .await;
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    collect(&*s, PipeServerEvent::Hello, &seen, |e| match e {
        PipeServerEvents::Hello(h) => format!("hello {}", h.width),
        other => panic!("{other:?}"),
    });
    collect(&*s, PipeServerEvent::Resize, &seen, |e| match e {
        PipeServerEvents::Resize(r) => {
            format!(
                "resize {}x{} {} {}",
                r.width, r.height, r.format, r.exclusive
            )
        }
        other => panic!("{other:?}"),
    });
    collect(&*s, PipeServerEvent::Presenting, &seen, |e| match e {
        PipeServerEvents::Presenting(p) => format!("presenting {}", p.held),
        other => panic!("{other:?}"),
    });
    collect(&*s, PipeServerEvent::Unsupported, &seen, |e| match e {
        PipeServerEvents::Unsupported(u) => format!("unsupported {}", u.reason),
        other => panic!("{other:?}"),
    });
    collect(&*s, PipeServerEvent::Hidden, &seen, |e| match e {
        PipeServerEvents::Hidden => "hidden".to_string(),
        other => panic!("{other:?}"),
    });
    collect(&*s, PipeServerEvent::Fault, &seen, |e| match e {
        PipeServerEvents::Fault(f) => format!("fault {} {}", f.r#where, f.code),
        other => panic!("{other:?}"),
    });
    collect(&*s, PipeServerEvent::Log, &seen, |e| match e {
        PipeServerEvents::Log(l) => format!("log {} {}", l.level, l.message),
        other => panic!("{other:?}"),
    });
    let d = dll(&s.name()).await;
    d.send(FromDll::HELLO, hello(&*s, json!({}))).await;
    until(|| s.connected()).await;
    assert_eq!(s.hello().map(|h| h.hwnd), Some("77".to_string()));
    d.send(
        FromDll::RESIZE,
        Some(json!({ "width": 1280, "height": 720, "format": 28, "exclusive": true })),
    )
    .await;
    d.send(FromDll::PRESENTING, Some(json!({ "held": true })))
        .await;
    d.send(FromDll::UNSUPPORTED, Some(json!({ "reason": "format" })))
        .await;
    d.send(FromDll::HIDDEN, None).await;
    d.send(
        FromDll::FAULT,
        Some(json!({ "where": "present", "code": 3221225477u32 })),
    )
    .await;
    d.send(
        FromDll::LOG,
        Some(json!({ "level": "warn", "message": "hi" })),
    )
    .await;
    until(|| seen.lock().len() == 7).await;
    assert_eq!(
        *seen.lock(),
        vec![
            "hello 1920",
            "resize 1280x720 28 true",
            "presenting true",
            "unsupported format",
            "hidden",
            "fault present 3221225477",
            "log warn hi",
        ]
    );
    assert!(s.send(ToDll::SHOW, Some(&json!({ "hold": false }))));
    until(|| d.got(ToDll::PING) && d.got(ToDll::SHOW)).await;
}

async fn drops_a_client_with(over: Value) {
    let s = server(Opts::default()).await;
    let d = dll(&s.name()).await;
    d.send(FromDll::HELLO, hello(&*s, over)).await;
    d.closed().await;
    assert!(!s.connected());
}

#[tokio::test]
async fn drops_a_client_with_a_wrong_token() {
    drops_a_client_with(json!({ "token": "b".repeat(64) })).await;
}

#[tokio::test]
async fn drops_a_client_with_another_protocol_version() {
    drops_a_client_with(json!({ "proto": 2 })).await;
}

#[tokio::test]
async fn drops_a_client_with_another_pid() {
    drops_a_client_with(json!({ "pid": 1 })).await;
}

#[tokio::test]
async fn drops_a_client_with_a_broken_hello() {
    drops_a_client_with(json!({ "width": "wide" })).await;
}

#[tokio::test]
async fn drops_a_client_whose_first_message_is_not_a_hello_or_that_says_nothing() {
    let s = server(Opts::default()).await;
    let a = dll(&s.name()).await;
    a.send(FromDll::PONG, None).await;
    a.closed().await;
    let b = dll(&s.name()).await;
    b.closed().await;
    // The right DLL can still come in afterwards.
    let c = dll(&s.name()).await;
    c.send(FromDll::HELLO, hello(&*s, json!({}))).await;
    until(|| s.connected()).await;
}

#[tokio::test]
async fn stops_listening_once_the_dll_is_in() {
    let s = server(Opts::default()).await;
    let d = dll(&s.name()).await;
    d.send(FromDll::HELLO, hello(&*s, json!({}))).await;
    until(|| s.connected()).await;
    assert!(try_connect(&s.name()).await.is_err());
}

#[tokio::test]
async fn counts_the_dll_gone_without_a_pong_and_keeps_it_while_it_answers() {
    let s = server(Opts {
        ping_ms: Some(20),
        pong_timeout_ms: Some(150),
    })
    .await;
    let gone: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    gone_reasons(&*s, &gone);
    let d = dll(&s.name()).await;
    d.pong.store(true, Ordering::SeqCst);
    d.send(FromDll::HELLO, hello(&*s, json!({}))).await;
    until(|| s.connected()).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(gone.lock().is_empty());
    d.pong.store(false, Ordering::SeqCst);
    until(|| gone.lock().len() == 1).await;
    assert_eq!(*gone.lock(), vec!["no PONG"]);
    assert!(!s.connected());
}

#[tokio::test]
async fn reports_the_pipe_closing_and_sends_detach_on_close() {
    let s = server(Opts::default()).await;
    let gone: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    gone_reasons(&*s, &gone);
    let d = dll(&s.name()).await;
    d.send(FromDll::HELLO, hello(&*s, json!({}))).await;
    until(|| s.connected()).await;
    s.close();
    until(|| d.got(ToDll::DETACH)).await;
    assert_eq!(*gone.lock(), vec!["closed by PlayOut"]);
    assert!(!s.send(ToDll::HIDE, None));

    let s2 = server(Opts::default()).await;
    gone_reasons(&*s2, &gone);
    let d2 = dll(&s2.name()).await;
    d2.send(FromDll::HELLO, hello(&*s2, json!({}))).await;
    until(|| s2.connected()).await;
    d2.destroy().await;
    until(|| gone.lock().len() == 2).await;
    assert_eq!(gone.lock()[1], "pipe closed");
}
