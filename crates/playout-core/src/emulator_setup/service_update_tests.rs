//! Tests of Update all emulators (service.rs `update`), with fake module functions.
//!
//! PORT-NOTE: the TypeScript tests replaced `./presets` and `./presets/ryujinx` with `vi.mock`; here an empty presets
//! map is injected.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use futures::future::FutureExt;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::defaults::default_settings;
use playout_shared::types::{EmulatorSetupProgress, EmulatorUpdateItem, EmulatorUpdateItemResult};
use serde_json::{json, Value};

use super::service::{create_emulator_setup_service, EmulatorSetupModules, EmulatorSetupService};
use super::service_tests::{
    exists, fixed, ids, ls, ok, read, read_json, runner, spec, text, write, Fx, PlainSettings,
};
use super::types::{
    EmulatorSpec, EmulatorSpecUpdate, ResolvedDownload, Runner, RunnerResult, SourceSpec,
};

fn fixed_source(name: &str, version: &str) -> SourceSpec {
    fixed(&format!("https://example.test/{name}"), version, "x", name)
}

fn catalog() -> Vec<EmulatorSpec> {
    vec![
        EmulatorSpec {
            update: Some(EmulatorSpecUpdate {
                source: fixed_source("alpha-nightly.zip", "2.0-nightly"),
                channel: "nightly".to_string(),
                runtimes: None,
            }),
            keep: Some(vec!["settings.ini".to_string()]),
            ..spec(
                "ALPHA",
                "Alpha",
                "alpha.exe",
                fixed_source("alpha.zip", "1.0"),
            )
        },
        spec("BETA", "Beta", "beta.exe", fixed_source("beta.zip", "1.0")),
    ]
}

struct Fake {
    modules: EmulatorSetupModules,
    resolved: Arc<Mutex<Vec<String>>>,
    downloaded: Arc<Mutex<Vec<String>>>,
}

/// Fake modules: an "archive" is its version; unpacking writes <exe> holding that version, a default settings.ini and
/// a new file. `broken` names archives that unpack without the exe; looking `fail` up fails.
fn fake_modules(fail: Option<&str>, broken: Option<&str>) -> Fake {
    let resolved: Arc<Mutex<Vec<String>>> = Arc::default();
    let downloaded: Arc<Mutex<Vec<String>>> = Arc::default();
    let (fail, broken) = (fail.map(str::to_string), broken.map(str::to_string));
    let modules = EmulatorSetupModules {
        resolve_source: Some(Arc::new({
            let resolved = resolved.clone();
            move |spec: SourceSpec, _deps| {
                let (resolved, fail) = (resolved.clone(), fail.clone());
                async move {
                    let SourceSpec::Fixed {
                        url,
                        version,
                        file_name,
                        ..
                    } = spec
                    else {
                        anyhow::bail!("unexpected source");
                    };
                    resolved.lock().push(file_name.clone());
                    if fail.as_deref() == Some(file_name.as_str()) {
                        anyhow::bail!("HTTP 503 from example.test");
                    }
                    Ok(vec![ResolvedDownload {
                        version,
                        url,
                        file_name,
                        sha256: None,
                        size: None,
                    }])
                }
                .boxed()
            }
        })),
        download_file: Some(Arc::new({
            let downloaded = downloaded.clone();
            move |d: ResolvedDownload, dir: PathBuf, _deps, _on_bytes| {
                let downloaded = downloaded.clone();
                async move {
                    downloaded.lock().push(d.file_name.clone());
                    let file = dir.join(&d.file_name);
                    tokio::fs::write(&file, &d.version).await?;
                    Ok(file)
                }
                .boxed()
            }
        })),
        download_drive_folder: None,
        ensure_seven_zip: Some(Arc::new(|work_dir: PathBuf, _deps| {
            async move { Ok(work_dir.join("7zr.exe")) }.boxed()
        })),
        extract_archive: Some(Arc::new(
            move |file: PathBuf, dest_dir: PathBuf, _deps, _options| {
                let broken = broken.clone();
                async move {
                    let name = text(&file);
                    let exe = if name.contains("beta") {
                        "beta.exe"
                    } else {
                        "alpha.exe"
                    };
                    let version = tokio::fs::read_to_string(&file).await?;
                    tokio::fs::create_dir_all(&dest_dir).await?;
                    if !broken.is_some_and(|broken| name.ends_with(&broken)) {
                        tokio::fs::write(dest_dir.join(exe), &version).await?;
                    }
                    tokio::fs::write(dest_dir.join("settings.ini"), "defaults").await?;
                    tokio::fs::write(dest_dir.join(format!("new-in-{version}.dll")), "dll").await?;
                    Ok(())
                }
                .boxed()
            },
        )),
        // Folder settings are tested in configure_tests.rs.
        configure_emulator: Some(Arc::new(|_id, _ctx| async { Ok(()) }.boxed())),
        sync_bios: Some(Arc::new(|_ctx| async { Ok(Vec::new()) }.boxed())),
        runtimes_missing: Some(Arc::new(|_needs, _deps| async { Vec::new() }.boxed())),
        ensure_runtimes: Some(Arc::new(|_needs, _deps| async { Vec::new() }.boxed())),
    };
    Fake {
        modules,
        resolved,
        downloaded,
    }
}

struct Made {
    service: EmulatorSetupService,
    emitted: Arc<Mutex<Vec<EmulatorSetupProgress>>>,
    on_installed: Arc<AtomicUsize>,
}

fn make(fx: &Fx, modules: &EmulatorSetupModules, run: Option<Runner>) -> Made {
    let emitted: Arc<Mutex<Vec<EmulatorSetupProgress>>> = Arc::default();
    let on_installed = Arc::new(AtomicUsize::new(0));
    let mut deps = fx.deps(PlainSettings::new(default_settings()));
    // The settings have no change listeners, and nothing here waits for a debounce.
    deps.debounce_ms = None;
    deps.emit = Arc::new({
        let emitted = emitted.clone();
        move |progress: EmulatorSetupProgress| emitted.lock().push(progress)
    });
    deps.on_installed = Some(Arc::new({
        let on_installed = on_installed.clone();
        move || {
            on_installed.fetch_add(1, Ordering::SeqCst);
        }
    }));
    deps.catalog = Some(catalog());
    deps.modules = Some(modules.clone());
    deps.presets = Some(IndexMap::new());
    deps.presets_version = Some(1);
    if let Some(run) = run {
        deps.run = Some(run);
    }
    Made {
        service: create_emulator_setup_service(deps),
        emitted,
        on_installed,
    }
}

async fn manifest(fx: &Fx) -> Value {
    read_json(fx.root().join(".playout").join("emulators.json")).await
}

fn alpha(fx: &Fx, file: &str) -> PathBuf {
    fx.root().join("Alpha").join(file)
}

fn first_item(status: &playout_shared::types::EmulatorSetupStatus) -> EmulatorUpdateItem {
    status.last_update.as_ref().unwrap().items[0].clone()
}

fn item(
    id: &str,
    name: &str,
    result: EmulatorUpdateItemResult,
    from: &str,
    to: Option<&str>,
    channel: Option<&str>,
) -> EmulatorUpdateItem {
    EmulatorUpdateItem {
        id: id.to_string(),
        name: name.to_string(),
        result,
        from: Some(from.to_string()),
        to: to.map(str::to_string),
        channel: channel.map(str::to_string),
        error: None,
    }
}

#[tokio::test]
async fn puts_the_nightly_build_over_the_installed_one_keeping_settings_and_reports_each_emulator()
{
    let fx = Fx::new();
    let fake = fake_modules(None, None);
    let made = make(&fx, &fake.modules, None);
    made.service.setup(None).await;
    write(alpha(&fx, "settings.ini"), "mine");
    write(alpha(&fx, "saves.dat"), "progress");
    made.on_installed.store(0, Ordering::SeqCst);

    let status = made.service.update().await;
    assert_eq!(
        status.last_update.as_ref().unwrap().items,
        vec![
            item(
                "ALPHA",
                "Alpha",
                EmulatorUpdateItemResult::Updated,
                "1.0",
                Some("2.0-nightly"),
                Some("nightly")
            ),
            item(
                "BETA",
                "Beta",
                EmulatorUpdateItemResult::Unavailable,
                "1.0",
                None,
                None
            ),
        ]
    );
    assert_eq!(read(alpha(&fx, "alpha.exe")).await, "2.0-nightly");
    assert_eq!(read(alpha(&fx, "settings.ini")).await, "mine");
    assert_eq!(read(alpha(&fx, "saves.dat")).await, "progress");
    assert_eq!(read(alpha(&fx, "new-in-2.0-nightly.dll")).await, "dll");
    let listed = status.items.iter().find(|i| i.id == "ALPHA").unwrap();
    assert_eq!(listed.version.as_deref(), Some("2.0-nightly"));
    assert_eq!(listed.channel.as_deref(), Some("nightly"));
    let m = manifest(&fx).await;
    assert_eq!(m["installed"]["ALPHA"]["version"], json!("2.0-nightly"));
    assert_eq!(m["installed"]["ALPHA"]["channel"], json!("nightly"));
    assert!(m["installed"]["ALPHA"]["updatedAt"]
        .as_str()
        .is_some_and(|at| !at.is_empty()));
    assert_eq!(made.on_installed.load(Ordering::SeqCst), 1);
    let emitted = made.emitted.lock().clone();
    assert!(emitted
        .iter()
        .any(|p| p.stage.is_some_and(|s| s.as_str() == "updates") && p.total == 1));
    assert_eq!(emitted.last(), Some(&EmulatorSetupProgress::default()));
    // Nothing left behind: no staging folder, no backup, no archive.
    assert_eq!(ls(fx.root()), vec![".playout", "Alpha", "Beta"]);
    assert!(ls(fx.root().join(".playout").join("downloads")).is_empty());
    assert!(!ls(fx.root().join(".playout")).contains(&"update-backup".to_string()));

    // The same build again: nothing is downloaded.
    fake.downloaded.lock().clear();
    let again = made.service.update().await;
    let first = first_item(&again);
    assert_eq!(first.result, EmulatorUpdateItemResult::Current);
    assert_eq!(first.to.as_deref(), Some("2.0-nightly"));
    assert!(fake.downloaded.lock().is_empty());
}

#[tokio::test]
async fn leaves_an_emulator_that_is_open_alone() {
    let fx = Fx::new();
    let fake = fake_modules(None, None);
    let open = Arc::new(AtomicBool::new(false));
    let run = runner({
        let open = open.clone();
        move |file, _| {
            ok(if file == "tasklist" && open.load(Ordering::SeqCst) {
                "\"alpha.exe\",\"1234\",\"Console\",\"1\",\"10,000 K\"\r\n"
            } else {
                ""
            })
        }
    });
    let made = make(&fx, &fake.modules, Some(run));
    made.service.setup(None).await;
    open.store(true, Ordering::SeqCst);
    fake.resolved.lock().clear();
    let status = made.service.update().await;
    let first = first_item(&status);
    assert_eq!(first.result, EmulatorUpdateItemResult::Running);
    assert_eq!(first.from.as_deref(), Some("1.0"));
    assert!(fake.resolved.lock().is_empty());
    assert_eq!(read(alpha(&fx, "alpha.exe")).await, "1.0");
}

#[tokio::test]
async fn keeps_the_installed_build_when_the_feed_or_the_download_fails() {
    let fx = Fx::new();
    let failing = fake_modules(Some("alpha-nightly.zip"), None);
    let made = make(&fx, &failing.modules, None);
    made.service.setup(None).await;
    let status = made.service.update().await;
    let first = first_item(&status);
    assert_eq!(first.result, EmulatorUpdateItemResult::Failed);
    assert_eq!(first.error.as_deref(), Some("HTTP 503 from example.test"));
    assert_eq!(read(alpha(&fx, "alpha.exe")).await, "1.0");
    assert_eq!(
        manifest(&fx).await["installed"]["ALPHA"]["version"],
        json!("1.0")
    );
}

#[tokio::test]
async fn refuses_a_build_without_the_exe_and_leaves_the_folder_as_it_was() {
    let fx = Fx::new();
    let broken = fake_modules(None, Some("alpha-nightly.zip"));
    let made = make(&fx, &broken.modules, None);
    made.service.setup(None).await;
    let status = made.service.update().await;
    let first = first_item(&status);
    assert_eq!(first.result, EmulatorUpdateItemResult::Failed);
    assert_eq!(
        first.error.as_deref(),
        Some("alpha.exe is not in the downloaded files")
    );
    assert_eq!(read(alpha(&fx, "alpha.exe")).await, "1.0");
    assert!(!ls(fx.root().join("Alpha")).contains(&"new-in-2.0-nightly.dll".to_string()));
}

#[tokio::test]
async fn reports_nothing_to_update_when_no_emulator_is_installed() {
    let fx = Fx::new();
    let made = make(&fx, &fake_modules(None, None).modules, None);
    let status = made.service.update().await;
    assert!(status.last_update.as_ref().unwrap().items.is_empty());
    assert!(!made
        .emitted
        .lock()
        .iter()
        .any(|p| p.stage.is_some_and(|s| s.as_str() == "updates")));
}

#[tokio::test]
async fn joins_a_running_update_instead_of_starting_a_second_one() {
    let fx = Fx::new();
    let fake = fake_modules(None, None);
    let made = make(&fx, &fake.modules, None);
    made.service.setup(None).await;
    fake.downloaded.lock().clear();
    let (a, b) = tokio::join!(made.service.update(), made.service.update());
    assert_eq!(a.last_update, b.last_update);
    assert_eq!(*fake.downloaded.lock(), ids(&["alpha-nightly.zip"]));
}

#[tokio::test]
async fn touches_nothing_when_the_list_of_running_programs_cannot_be_read() {
    let fx = Fx::new();
    let fake = fake_modules(None, None);
    let broken = Arc::new(AtomicBool::new(false));
    let run = runner({
        let broken = broken.clone();
        move |_, _| {
            if broken.load(Ordering::SeqCst) {
                RunnerResult {
                    code: Some(1),
                    stdout: String::new(),
                    stderr: "denied".to_string(),
                }
            } else {
                ok("")
            }
        }
    });
    let made = make(&fx, &fake.modules, Some(run));
    made.service.setup(None).await;
    broken.store(true, Ordering::SeqCst);
    fake.resolved.lock().clear();
    let status = made.service.update().await;
    let first = first_item(&status);
    assert_eq!(first.result, EmulatorUpdateItemResult::Failed);
    assert!(first
        .error
        .as_deref()
        .is_some_and(|error| error.contains("running programs could not be read")));
    assert!(fake.resolved.lock().is_empty());
    assert_eq!(read(alpha(&fx, "alpha.exe")).await, "1.0");
}

#[tokio::test]
async fn leaves_an_emulator_playout_just_began_launching_alone() {
    let fx = Fx::new();
    let fake = fake_modules(None, None);
    let made = make(&fx, &fake.modules, None);
    made.service.setup(None).await;
    made.service
        .before_launch("ALPHA", None::<&Path>, None, None)
        .await
        .unwrap();
    let status = made.service.update().await;
    assert_eq!(
        first_item(&status).result,
        EmulatorUpdateItemResult::Running
    );
    assert_eq!(read(alpha(&fx, "alpha.exe")).await, "1.0");
}

#[tokio::test]
async fn undoes_at_the_next_start_an_update_playout_closed_during() {
    let fx = Fx::new();
    let fake = fake_modules(None, None);
    let first = make(&fx, &fake.modules, None);
    first.service.setup(None).await;
    // What a swap cut short leaves: the new exe in place, the old one in the backup, and the journal.
    let backup = fx
        .root()
        .join(".playout")
        .join("update-backup")
        .join("Alpha");
    std::fs::create_dir_all(&backup).unwrap();
    std::fs::rename(alpha(&fx, "alpha.exe"), backup.join("alpha.exe")).unwrap();
    write(alpha(&fx, "alpha.exe"), "2.0-nightly");
    write(alpha(&fx, "half.dll"), "new");
    write(
        format!("{}.journal", text(&backup)),
        "B\talpha.exe\nC\talpha.exe\nC\thalf.dll\n",
    );
    first.service.dispose().await;

    let second = make(&fx, &fake.modules, None);
    second.service.startup().await;
    assert_eq!(read(alpha(&fx, "alpha.exe")).await, "1.0");
    assert!(!exists(alpha(&fx, "half.dll")));
    assert!(!ls(fx.root().join(".playout")).contains(&"update-backup".to_string()));
}
