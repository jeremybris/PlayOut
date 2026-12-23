use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;
use playout_shared::types::{StreamResolution, StreamingToolStatusState};

use super::moonlight::{
    create_moonlight, stream_args, Moonlight, MoonlightChild, MoonlightDeps, MoonlightDisplayMode,
    MoonlightScreen, MoonlightSpawnOptions, MoonlightStreamOptions, SpawnFn,
};
use crate::launcher::types::ChildProcess;
use crate::logger::Logger;

/// A process that ends when it is told to, or killed.
fn fake_child() -> MoonlightChild {
    let process = ChildProcess::new(None);
    let killed = process.clone();
    MoonlightChild::new(process).with_kill(move || killed.emit_exit(Some(1), None))
}

#[derive(Clone)]
struct SpawnCall {
    command: PathBuf,
    args: Vec<String>,
    options: MoonlightSpawnOptions,
    child: MoonlightChild,
}

/// Answers each spawn with a fake process; `exit_code`: the process ends with it soon after.
fn fake_spawn(exit_code: Option<i32>) -> (SpawnFn, Arc<Mutex<Vec<SpawnCall>>>) {
    let calls: Arc<Mutex<Vec<SpawnCall>>> = Arc::default();
    let seen = calls.clone();
    let spawn: SpawnFn = Arc::new(move |command, args, options| {
        let child = fake_child();
        seen.lock().push(SpawnCall {
            command: command.to_path_buf(),
            args: args.to_vec(),
            options: options.clone(),
            child: child.clone(),
        });
        if let Some(code) = exit_code {
            let child = child.clone();
            tokio::spawn(async move { child.emit_exit(Some(code), None) });
        }
        Ok(child)
    });
    (spawn, calls)
}

/// A folder with Moonlight installed in it.
struct Installed {
    root: tempfile::TempDir,
    dir: PathBuf,
    exe: PathBuf,
}

fn installed() -> Installed {
    let root = tempfile::Builder::new()
        .prefix("playout-moonlight-")
        .tempdir()
        .unwrap();
    let app = root.path().join("app");
    let dir = app.join("v6.2.0").join("MoonlightPortable");
    std::fs::create_dir_all(&dir).unwrap();
    let exe = dir.join("Moonlight.exe");
    std::fs::write(&exe, "").unwrap();
    std::fs::write(app.join("installed.json"), r#"{"tag":"v6.2.0"}"#).unwrap();
    Installed { root, dir, exe }
}

fn moonlight(root: &Path, spawn: SpawnFn) -> Arc<dyn Moonlight> {
    create_moonlight(MoonlightDeps {
        root: root.to_path_buf(),
        log: Logger::silent(),
        spawn: Some(spawn),
        fetch: None,
        tool: None,
        on_status: None,
    })
}

fn base(resolution: StreamResolution) -> MoonlightStreamOptions {
    MoonlightStreamOptions {
        resolution,
        screen: None,
        fps: 60,
        bitrate_kbps: 0,
        display_mode: MoonlightDisplayMode::Fullscreen,
    }
}

// describe('streamArgs')

#[test]
fn stream_args_maps_the_preset_resolutions_to_their_flags() {
    assert_eq!(
        stream_args("10.0.0.2", "PlayOut", &base(StreamResolution::R1080)),
        [
            "stream",
            "10.0.0.2",
            "PlayOut",
            "--1080",
            "--fps",
            "60",
            "--display-mode",
            "fullscreen",
            "--quit-after"
        ]
    );
    assert!(stream_args("h", "a", &base(StreamResolution::R4K)).contains(&"--4K".to_string()));
}

#[test]
fn stream_args_uses_the_screen_size_for_auto_and_the_bitrate_when_set() {
    let args = stream_args(
        "h",
        "a",
        &MoonlightStreamOptions {
            screen: Some(MoonlightScreen {
                width: 2560.0,
                height: 1440.0,
            }),
            bitrate_kbps: 30000,
            ..base(StreamResolution::Auto)
        },
    );
    for wanted in ["--resolution", "2560x1440", "--bitrate", "30000"] {
        assert!(args.iter().any(|arg| arg == wanted), "{wanted} in {args:?}");
    }
    assert!(
        !stream_args("h", "a", &base(StreamResolution::Auto)).contains(&"--resolution".to_string())
    );
}

// describe('createMoonlight')

#[tokio::test]
async fn runs_from_its_own_folder_with_portable_dat_beside_it() {
    let at = installed();
    let (spawn, calls) = fake_spawn(None);
    let m = moonlight(at.root.path(), spawn);
    let child = m
        .stream(
            "192.168.1.5",
            "PlayOut",
            &MoonlightStreamOptions {
                fps: 30,
                ..base(StreamResolution::R720)
            },
        )
        .await
        .unwrap();
    let call = calls.lock()[0].clone();
    assert!(child.same(&call.child));
    assert_eq!(call.command, at.exe);
    assert_eq!(call.options.cwd.as_deref(), Some(at.dir.as_path()));
    assert_eq!(
        call.args[..4],
        ["stream", "192.168.1.5", "PlayOut", "--720"]
    );
    assert!(at.dir.join("portable.dat").exists());
    let status = m.status();
    assert_eq!(status.state, StreamingToolStatusState::Installed);
    assert_eq!(status.version.as_deref(), Some("v6.2.0"));
}

#[tokio::test]
async fn pairs_with_the_given_pin_and_reports_when_the_window_closed() {
    let at = installed();
    let (spawn, calls) = fake_spawn(None);
    let m = moonlight(at.root.path(), spawn);
    let pairing = m.pair("192.168.1.5:47989", "0420").await.unwrap();
    assert_eq!(
        calls.lock()[0].args,
        ["pair", "192.168.1.5:47989", "--pin", "0420"]
    );
    pairing.child.kill();
    pairing.done.await;
    let refused = m.pair("h", "12345").await.err().unwrap();
    assert!(refused.to_string().contains("4 digits"), "{refused}");
}

#[tokio::test]
async fn knows_it_is_paired_from_the_list_exit_code() {
    let at = installed();
    let (spawn, calls) = fake_spawn(Some(0));
    assert!(moonlight(at.root.path(), spawn)
        .is_paired("10.0.0.2")
        .await
        .unwrap());
    assert_eq!(calls.lock()[0].args, ["list", "10.0.0.2"]);
    let (spawn, _) = fake_spawn(Some(-1));
    assert!(!moonlight(at.root.path(), spawn)
        .is_paired("10.0.0.2")
        .await
        .unwrap());
}

#[tokio::test]
async fn quits_the_host_app() {
    let at = installed();
    let (spawn, calls) = fake_spawn(Some(0));
    moonlight(at.root.path(), spawn)
        .quit("10.0.0.2")
        .await
        .unwrap();
    assert_eq!(calls.lock()[0].args, ["quit", "10.0.0.2"]);
}

#[tokio::test]
async fn refuses_host_strings_that_would_read_as_options() {
    let at = installed();
    let m = moonlight(at.root.path(), fake_spawn(None).0);
    let refused = m.quit("--help").await.unwrap_err();
    assert!(refused.to_string().contains("not a host"), "{refused}");
    let refused = m.is_paired("a b").await.unwrap_err();
    assert!(refused.to_string().contains("not a host"), "{refused}");
}

#[tokio::test]
async fn says_when_moonlight_is_not_installed() {
    let at = installed();
    std::fs::remove_dir_all(at.root.path().join("app")).unwrap();
    let m = moonlight(at.root.path(), fake_spawn(None).0);
    let refused = m.quit("h").await.unwrap_err();
    assert!(refused.to_string().contains("not installed"), "{refused}");
    assert_eq!(m.status().state, StreamingToolStatusState::Missing);
}
