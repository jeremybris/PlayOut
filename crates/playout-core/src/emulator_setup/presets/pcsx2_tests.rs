use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use futures::FutureExt;

use super::pcsx2::{apply_presets, KEYBOARD_PAD1};
use super::test_support::Fx;
use super::types::PresetContext;
use crate::emulator_setup::service_tests::capture_logs;
use crate::emulator_setup::types::{Runner, RunnerOptions, RunnerResult};

struct T {
    fx: Fx,
    emu: PathBuf,
    ini: PathBuf,
}

async fn setup() -> T {
    let fx = Fx::new("pcsx2").await;
    let emu = fx.dir().join("emu");
    std::fs::create_dir_all(&emu).unwrap();
    let ini = emu.join("inis").join("PCSX2.ini");
    T { fx, emu, ini }
}

impl T {
    fn read(&self) -> String {
        std::fs::read_to_string(&self.ini).unwrap()
    }

    fn make_inis(&self) {
        std::fs::create_dir_all(self.emu.join("inis")).unwrap();
    }
}

const DEFAULT_UI: [&str; 2] = ["SettingsVersion = 1", "SetupWizardIncomplete = true"];
const WIZARD_DONE_UI: [&str; 2] = ["SettingsVersion = 1", "SetupWizardIncomplete = false"];

/// A PCSX2.ini as `pcsx2-qt -testconfig` writes it (abridged; PCSX2 writes LF-terminated `Key = Value`).
fn pcsx2_default(ui: &[&str]) -> String {
    let mut lines: Vec<String> = vec!["[UI]".to_string()];
    lines.extend(ui.iter().map(|l| l.to_string()));
    lines.extend(
        [
            "StartFullscreen = false",
            "StartBigPictureMode = false",
            "",
            "[EmuCore/Speedhacks]",
            "vuThread = true",
            "",
            "[InputSources]",
            "Keyboard = true",
            "SDL = true",
            "XInput = false",
            "",
            "[Pad1]",
            "Type = DualShock2",
            "Deadzone = 0",
            "AxisScale = 1.33",
        ]
        .iter()
        .map(|l| l.to_string()),
    );
    lines.extend(KEYBOARD_PAD1.iter().map(|(k, v)| format!("{k} = {v}")));
    lines.extend(
        [
            "",
            "[Pad2]",
            "Type = None",
            "",
            "[Hotkeys]",
            "ToggleFullscreen = Keyboard/Alt & Keyboard/Return",
            "",
        ]
        .iter()
        .map(|l| l.to_string()),
    );
    lines.join("\n")
}

/// One call of the runner: file, args, options.
type RunCall = (String, Vec<String>, Option<RunnerOptions>);
type Calls = Arc<Mutex<Vec<RunCall>>>;
type RunBody = Arc<dyn Fn() -> BoxFuture<'static, RunnerResult> + Send + Sync>;

/// `{ ...fx.ctx(firstTime), run: vi.fn(run) }`: the context and the calls its runner got.
fn with_runner(t: &T, first_time: bool, body: RunBody) -> (PresetContext, Calls) {
    let calls: Calls = Arc::new(Mutex::new(Vec::new()));
    let seen = calls.clone();
    let run: Runner = Arc::new(move |file, args, options| {
        seen.lock()
            .unwrap()
            .push((file.to_string(), args.to_vec(), options));
        let body = body.clone();
        async move { Ok(body().await) }.boxed()
    });
    (
        PresetContext {
            run,
            ..t.fx.ctx(first_time)
        },
        calls,
    )
}

fn result(code: i32, stderr: &str) -> RunnerResult {
    RunnerResult {
        code: Some(code),
        stdout: String::new(),
        stderr: stderr.to_string(),
    }
}

/// A runner that behaves like -testconfig: writes the default PCSX2.ini and exits 0.
fn testconfig(t: &T) -> RunBody {
    let (emu, ini) = (t.emu.clone(), t.ini.clone());
    Arc::new(move || {
        let (emu, ini) = (emu.clone(), ini.clone());
        async move {
            tokio::fs::create_dir_all(emu.join("inis")).await.unwrap();
            tokio::fs::write(&ini, pcsx2_default(&DEFAULT_UI))
                .await
                .unwrap();
            result(0, "")
        }
        .boxed()
    })
}

fn exits(code: i32, stderr: &'static str) -> RunBody {
    Arc::new(move || async move { result(code, stderr) }.boxed())
}

fn s(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[tokio::test]
async fn lets_pcsx2_generate_its_defaults_patches_them_and_is_idempotent() {
    let t = setup().await;
    let (ctx, calls) = with_runner(&t, true, testconfig(&t));
    apply_presets(&ctx).await.unwrap();
    {
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        let (file, args, options) = &calls[0];
        assert_eq!(file, &s(&t.emu.join("pcsx2-qt.exe")));
        assert_eq!(args, &vec!["-testconfig".to_string()]);
        let options = options.as_ref().expect("options");
        assert_eq!(options.cwd.as_deref(), Some(t.emu.as_path()));
        assert_eq!(options.timeout_ms, Some(60_000));
    }
    assert!(t.emu.join("portable.txt").exists());
    let text = t.read();
    assert!(text.contains(
        "[UI]\nSettingsVersion = 1\nSetupWizardIncomplete = false\nStartFullscreen = true\n"
    ));
    assert!(text.contains("[EmuCore/Speedhacks]\nvuThread = true\n"));
    assert!(text.contains("Deadzone = 0\nAxisScale = 1.33\nUp = Keyboard/Up\nUp = SDL-0/DPadUp\n"));
    assert!(text.contains("Cross = Keyboard/K\nCross = SDL-0/FaceSouth\n"));
    assert!(text.contains("Analog = SDL-0/Guide\n"));
    assert!(text.contains("[Pad2]\nType = DualShock2\nUp = SDL-1/DPadUp\n"));
    assert!(text.contains("SmallMotor = SDL-1/SmallMotor\n\n[Hotkeys]\n"));
    assert!(!text.contains('\r'));

    let (again, again_calls) = with_runner(&t, false, testconfig(&t));
    apply_presets(&again).await.unwrap();
    assert!(again_calls.lock().unwrap().is_empty());
    assert_eq!(t.read(), text);
    t.fx.cleanup().await;
}

#[tokio::test]
async fn throws_and_writes_nothing_when_testconfig_fails() {
    let t = setup().await;
    let (ctx, _calls) = with_runner(&t, true, exits(1, "Qt failed"));
    let err = apply_presets(&ctx).await.unwrap_err().to_string();
    // /exited with 1.*Qt failed/
    let at = err.find("exited with 1").expect("the exit code");
    assert!(err[at..].contains("Qt failed"), "{err}");
    assert!(!t.ini.exists());
    t.fx.cleanup().await;
}

#[tokio::test]
async fn throws_when_testconfig_exits_0_without_a_valid_pcsx2_ini() {
    let t = setup().await;
    let (ctx, _calls) = with_runner(&t, true, exits(0, ""));
    let err = apply_presets(&ctx).await.unwrap_err().to_string();
    assert!(err.contains("SettingsVersion"), "{err}");
    assert!(!t.ini.exists());
    t.fx.cleanup().await;
}

#[tokio::test]
async fn merges_into_an_existing_file_without_forcing_fullscreen_after_the_first_time_setup() {
    let t = setup().await;
    t.make_inis();
    std::fs::write(&t.ini, pcsx2_default(&WIZARD_DONE_UI)).unwrap();
    apply_presets(&t.fx.ctx(false)).await.unwrap();
    let text = t.read();
    assert!(text.contains("StartFullscreen = false"));
    assert!(text.contains("Cross = Keyboard/K\nCross = SDL-0/FaceSouth\n"));
    assert!(text.contains("[Pad2]\nType = DualShock2\n"));
    t.fx.cleanup().await;
}

#[tokio::test]
async fn clears_an_unfinished_setup_wizard_on_the_first_time_setup_only() {
    let t = setup().await;
    t.make_inis();
    std::fs::write(&t.ini, pcsx2_default(&DEFAULT_UI)).unwrap();
    apply_presets(&t.fx.ctx(false)).await.unwrap();
    assert!(t.read().contains("SetupWizardIncomplete = true"));
    apply_presets(&t.fx.ctx(true)).await.unwrap();
    let text = t.read();
    assert!(text.contains("SetupWizardIncomplete = false"));
    assert!(text.contains("StartFullscreen = true"));
    t.fx.cleanup().await;
}

#[tokio::test]
async fn leaves_pads_the_user_changed_alone() {
    let t = setup().await;
    t.make_inis();
    let original = pcsx2_default(&DEFAULT_UI).replacen("Cross = Keyboard/K", "Cross = SDL-0/A", 1);
    std::fs::write(&t.ini, &original).unwrap();
    apply_presets(&t.fx.ctx(false)).await.unwrap();
    assert_eq!(t.read(), original);
    t.fx.cleanup().await;
}

#[tokio::test]
async fn starts_in_big_picture_with_the_pause_menu_on_start_select_once_on_an_install_from_presets_version_1(
) {
    let t = setup().await;
    t.make_inis();
    let original = pcsx2_default(&WIZARD_DONE_UI).replacen(
        "[Hotkeys]\n",
        "[Hotkeys]\nOpenPauseMenu = Keyboard/Escape\n",
        1,
    );
    std::fs::write(&t.ini, original).unwrap();
    apply_presets(&t.fx.ctx_from(false, 1)).await.unwrap();
    let text = t.read();
    assert!(text.contains("StartBigPictureMode = true\n"));
    // Next to Escape, never instead of it; the keyboard and pad bindings are both read (repeated keys are a list).
    assert!(text
        .contains("OpenPauseMenu = Keyboard/Escape\nOpenPauseMenu = SDL-0/Back & SDL-0/Start\n"));
    assert!(text.contains("StartFullscreen = false\n"));
    apply_presets(&t.fx.ctx_from(false, 1)).await.unwrap();
    assert_eq!(t.read(), text);

    // After version 2, Big Picture turned off stays off; a pad menu binding the user chose is never doubled.
    let own = text
        .replacen(
            "StartBigPictureMode = true",
            "StartBigPictureMode = false",
            1,
        )
        .replacen(
            "OpenPauseMenu = SDL-0/Back & SDL-0/Start",
            "OpenPauseMenu = SDL-0/LeftStick",
            1,
        );
    std::fs::write(&t.ini, &own).unwrap();
    apply_presets(&t.fx.ctx_from(false, 2)).await.unwrap();
    assert_eq!(t.read(), own);
    apply_presets(&t.fx.ctx_from(false, 1)).await.unwrap();
    assert_eq!(
        t.read(),
        own.replacen(
            "StartBigPictureMode = false",
            "StartBigPictureMode = true",
            1
        )
    );
    t.fx.cleanup().await;
}

#[tokio::test]
async fn applies_the_users_pcsx2_settings_once_over_pcsx2s_defaults_only() {
    let t = setup().await;
    t.make_inis();
    let original = pcsx2_default(&WIZARD_DONE_UI)
        .replacen(
            "[EmuCore/Speedhacks]\n",
            "[EmuCore/Speedhacks]\nEECycleRate = 0\n",
            1,
        )
        // Chosen by the user before: kept.
        .replacen(
            "[InputSources]",
            "[EmuCore/GS]\nAspectRatio = 4:3\nupscale_multiplier = 1.000000\n\n[InputSources]",
            1,
        );
    std::fs::write(&t.ini, original).unwrap();
    apply_presets(&t.fx.ctx_from(false, 2)).await.unwrap();
    let text = t.read();
    assert!(text.contains("[UI]\nSettingsVersion = 1\nSetupWizardIncomplete = false\n"));
    assert!(text.contains("ConfirmShutdown = false\n"));
    assert!(text.contains("EECycleRate = 2\n"));
    assert!(text.contains("AspectRatio = 4:3\n"));
    // "1.000000" is PCSX2's default too.
    assert!(text.contains("upscale_multiplier = 3\n"));
    for line in [
        "EnableCheats = true",
        "EnableWideScreenPatches = true",
        "EnableNoInterlacingPatches = true",
        "VsyncEnable = true",
        "FMVAspectRatioSwitch = Auto 4:3/3:2",
        "LoadTextureReplacements = true",
        "fxaa = true",
        "ShadeBoost = true",
        "pcrtc_antiblur = true",
        "[SPU2/Output]\nBufferMS = 30",
        "[Achievements]\nEnabled = true",
    ] {
        assert!(text.contains(&format!("{line}\n")), "{line}");
    }
    assert!(!text.contains("AspectRatio = 16:9"));

    // Applied: a later run changes nothing, and a value turned back afterwards stays.
    apply_presets(&t.fx.ctx_from(false, 3)).await.unwrap();
    assert_eq!(t.read(), text);
    std::fs::write(
        &t.ini,
        text.replacen("VsyncEnable = true", "VsyncEnable = false", 1),
    )
    .unwrap();
    apply_presets(&t.fx.ctx_from(false, 3)).await.unwrap();
    assert!(t.read().contains("VsyncEnable = false\n"));
    t.fx.cleanup().await;
}

#[tokio::test]
async fn leaves_a_file_without_settingsversion_1_for_pcsx2_to_reset() {
    let t = setup().await;
    t.make_inis();
    let original = pcsx2_default(&["SetupWizardIncomplete = true"]);
    std::fs::write(&t.ini, &original).unwrap();
    let (log, logs) = capture_logs();
    let ctx = PresetContext {
        log,
        ..t.fx.ctx(true)
    };
    apply_presets(&ctx).await.unwrap();
    assert_eq!(t.read(), original);
    assert!(logs.any(tracing::Level::WARN));
    assert_eq!(t.fx.run_calls(), 0);
    t.fx.cleanup().await;
}
