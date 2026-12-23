use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use serde_json::{json, Value};

use super::asus::{AsusProbe, ATK_DEVID, ATK_IOCTL, ATK_METHOD};
use super::native::{
    create_perf_native, hex, parse_cpu, parse_native_read, NativeRead, OverlayValues, PerfNative,
    PERF_NATIVE_INIT, PERF_READ_SCRIPT,
};
use super::powercfg::{CpuPowerValues, PERFBOOSTMODE, PROCTHROTTLEMAX, SUB_PROCESSOR};
use crate::system::ps_worker::{PsRunOptions, PsRunner};

/// A PowerShell runner that answers every script with `answer`.
struct FakeRunner<F: Fn() -> Value + Send + Sync> {
    answer: F,
}

#[async_trait]
impl<F: Fn() -> Value + Send + Sync> PsRunner for FakeRunner<F> {
    async fn run(&self, _script: &str, _options: Option<PsRunOptions>) -> Result<Value> {
        Ok((self.answer)())
    }
}

// PORT-NOTE: added. The scripts are constants with the numbers and GUIDs written out (native.rs); in TypeScript the
// template strings took them from asus.ts and powercfg.ts.
#[test]
fn the_scripts_carry_the_constants_of_asus_and_powercfg() {
    assert!(PERF_NATIVE_INIT.contains(&format!("DeviceIoControl(h, {}, inb", hex(ATK_IOCTL))));
    assert!(PERF_NATIVE_INIT.contains(&format!(
        "AtkGet(uint devid) {{ return Atk({}, devid, 0); }}",
        hex(ATK_METHOD.dsts)
    )));
    assert!(PERF_NATIVE_INIT.contains(&format!(
        "AtkSet(uint devid, uint value) {{ return Atk({}, devid, value); }}",
        hex(ATK_METHOD.devs)
    )));
    assert!(PERF_NATIVE_INIT.contains(&format!("Guid sub = new Guid(\"{SUB_PROCESSOR}\");")));
    assert!(PERF_READ_SCRIPT.contains(&format!(
        "$atk = @(\n  [PlayOut.PerfNative]::AtkGet({}),\n  [PlayOut.PerfNative]::AtkGet({}),\n  [PlayOut.PerfNative]::AtkGet({}),\n  [PlayOut.PerfNative]::AtkGet({})\n)",
        hex(ATK_DEVID.vivo_mode),
        hex(ATK_DEVID.rog_mode),
        hex(ATK_DEVID.pl1),
        hex(ATK_DEVID.pl2)
    )));
    assert!(PERF_READ_SCRIPT.contains(&format!("ReadProcessor($scheme, '{PROCTHROTTLEMAX}')")));
    assert!(PERF_READ_SCRIPT.contains(&format!("ReadProcessor($scheme, '{PERFBOOSTMODE}')")));
    assert_eq!(hex(0x0012_00a3), "0x001200A3");
    // The lengths of the TypeScript strings.
    assert_eq!(PERF_NATIVE_INIT.len(), 5314);
    assert_eq!(PERF_READ_SCRIPT.len(), 505);
}

// describe('parseNativeRead')

#[test]
fn reads_the_atk_answers_the_active_plan_with_its_processor_settings_and_both_overlays() {
    assert_eq!(
        parse_native_read(&json!({
            "atk": [0x2203_0000, -1, -1, -1],
            "scheme": "381B4222-F694-41F0-9685-FF5BB260DF2E",
            "max": [100, 100],
            "boost": [2, 2],
            "overlay": ["3af9b8d9-7c97-431d-ad78-34a8bfea439f", "00000000-0000-0000-0000-000000000000"]
        })),
        NativeRead {
            asus: Some(AsusProbe {
                vivo: 0x2203_0000,
                rog: -1,
                pl1: -1,
                pl2: -1
            }),
            scheme: Some("381b4222-f694-41f0-9685-ff5bb260df2e".to_string()),
            cpu: Some(CpuPowerValues {
                max_ac: 100,
                max_dc: 100,
                boost_ac: 2,
                boost_dc: 2
            }),
            overlay: Some(OverlayValues {
                ac: Some("3af9b8d9-7c97-431d-ad78-34a8bfea439f".to_string()),
                dc: Some("00000000-0000-0000-0000-000000000000".to_string()),
            }),
        }
    );
}

#[test]
fn has_no_asus_probe_without_the_atkacpi_device_minus_2_and_no_cpu_values_when_a_read_failed() {
    let nothing = NativeRead {
        asus: None,
        scheme: None,
        cpu: None,
        overlay: None,
    };
    assert_eq!(
        parse_native_read(&json!({ "atk": [-2, -2, -2, -2], "max": null, "boost": [2, 2] })),
        nothing
    );
    assert_eq!(parse_native_read(&Value::Null), nothing);
}

#[test]
fn has_no_processor_values_without_the_plan_they_belong_to_and_keeps_a_missing_overlay_side_as_null(
) {
    let read =
        parse_native_read(&json!({ "max": [100, 100], "boost": [2, 2], "overlay": ["", "junk"] }));
    assert_eq!(read.cpu, None);
    assert_eq!(read.overlay, Some(OverlayValues { ac: None, dc: None }));
}

// describe('parseCpu')

#[test]
fn reads_the_name_and_the_cpuid_family_model() {
    let cpu = parse_cpu(&json!({
        "Name": "Intel(R) Core(TM) Ultra X9 388H  ",
        "Caption": "Intel64 Family 6 Model 204 Stepping 2",
        "Manufacturer": "GenuineIntel"
    }))
    .expect("a CPU");
    assert_eq!(cpu.name, "Intel(R) Core(TM) Ultra X9 388H");
    let id = cpu.id.expect("an id");
    assert_eq!(id.vendor.as_str(), "intel");
    assert_eq!(id.family as i64, 6);
    assert_eq!(id.model as i64, 204);
    assert_eq!(parse_cpu(&Value::Null), None);
}

// describe('createPerfNative')

#[tokio::test]
async fn validates_devs_values_before_running_anything() {
    let ran = Arc::new(AtomicBool::new(false));
    let native = create_perf_native(Arc::new(FakeRunner {
        answer: {
            let ran = ran.clone();
            move || {
                ran.store(true, Ordering::SeqCst);
                json!(1)
            }
        },
    }));
    let err = native.atk_set(0x0011_0019, -1).await.expect_err("-1");
    assert!(err.to_string().contains("Invalid"), "{err}");
    // PORT-NOTE: the TS also refused 1.5; a value that is not a whole number cannot be passed here (i64). The
    // other end of the range stands in for it.
    let err = native
        .atk_set(0x0011_0019, 0x1_0000)
        .await
        .expect_err("above 0xffff");
    assert!(err.to_string().contains("Invalid"), "{err}");
    assert!(!ran.load(Ordering::SeqCst));
}

#[tokio::test]
async fn reports_a_refused_devs_call() {
    let native = create_perf_native(Arc::new(FakeRunner {
        answer: || json!(-1),
    }));
    let err = native.atk_set(0x0012_00a3, 15).await.expect_err("refused");
    assert!(
        err.to_string().contains("refused device 0x001200A3"),
        "{err}"
    );
}

/// Read-only on the real PC: compiles the C# in a PowerShell worker, DSTS and PowerRead*ValueIndex only.
// describe.skipIf(process.platform !== 'win32')('on this PC (read-only)')
#[cfg(windows)]
mod on_this_pc_read_only {
    use std::sync::Arc;

    use regex::Regex;
    use serde_json::Value;

    use super::super::native::{create_perf_native, PerfNative, PERF_NATIVE_INIT};
    use crate::logger::Logger;
    use crate::system::ps_worker::{create_ps_worker, PsRunner, PsWorker, PsWorkerOptions};

    fn worker() -> Arc<PsWorker> {
        Arc::new(create_ps_worker(PsWorkerOptions {
            log: Logger::silent(),
            init: Some(PERF_NATIVE_INIT.to_string()),
            exe: None,
            idle_ms: None,
            keep_warm: None,
        }))
    }

    #[tokio::test]
    async fn reads_the_processor_settings_the_asus_firmware_and_the_cpu() {
        let worker = worker();
        let native = create_perf_native(worker.clone());
        let read = native.read().await.expect("a read");
        let cpu_values = read.cpu.expect("processor values");
        assert!(cpu_values.max_ac >= 0);
        assert!(cpu_values.max_ac <= 100);
        // asus is None on a PC without \\.\ATKACPI; on an ASUS PC the four answers are numbers (they are i64 here).
        let cpu = native.cpu().await.expect("a CPU read").expect("a CPU");
        assert!(!cpu.name.is_empty());
        assert!(cpu.id.expect("an id").family as i64 > 0);
        worker.dispose();
    }

    #[tokio::test]
    async fn reads_the_active_plan_and_both_power_mode_overlays_and_probes_the_overlay_api_nothing_is_set(
    ) {
        let worker = worker();
        let native = create_perf_native(worker.clone());
        let read = native.read().await.expect("a read");
        let guid =
            Regex::new(r"^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$").unwrap();
        let scheme = read.scheme.clone().expect("the active plan");
        assert!(guid.is_match(&scheme), "{scheme}");
        assert_eq!(native.active_scheme().await.expect("a read"), read.scheme);
        // Windows 11 keeps an overlay per source in HKLM (readable without admin).
        let overlay = read.overlay.expect("the overlays");
        let side = overlay.ac.or(overlay.dc).expect("an overlay");
        assert!(Regex::new(r"^[0-9a-f-]{36}$").unwrap().is_match(&side));
        // GetProcAddress only: PowerSetUserConfiguredAC/DCPowerMode exist on Windows 11 22H2 and later.
        let api = native.overlay_api().await.expect("the probe");
        // PORT-NOTE: the TS read the build from os.release(); here the worker is asked for it.
        let build = worker
            .run("[Environment]::OSVersion.Version.Build", None)
            .await
            .ok()
            .as_ref()
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if build >= 22621 {
            assert!(api.api);
        }
        worker.dispose();
    }
}
