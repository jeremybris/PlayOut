use std::sync::Arc;

use anyhow::anyhow;
use async_trait::async_trait;
use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::overlay::{WattsBackendStatus, WattsBackendStatusState};
use serde_json::{json, Value};

use super::asus::{AsusCaps, AsusProbe};
use super::backends::{
    asus_watts_backend, choose_watts_method, helper_watts_backend, HelperBackendDeps, WattsMethod,
    WattsPlan,
};
use super::helper::protocol::{
    parse_info, parse_response, HelperInfo, HelperRequest, HelperResponse,
};
use super::helper_client::{HelperClient, HelperSetResult};
use super::install::HelperInstallState;
use super::limits::{cap_range, SETTINGS_MAX_WATTS};
use super::native::{CpuInfo, NativeRead, OverlayApi, OverlaySource, PerfNative};
use super::smu::CpuId;

const NO_ASUS: AsusCaps = AsusCaps {
    mode_device: None,
    mode_value: None,
    watts: false,
};

fn intel() -> CpuInfo {
    CpuInfo {
        name: "Intel".to_string(),
        id: Some(CpuId {
            vendor: "intel".parse().unwrap(),
            family: 6,
            model: 204,
        }),
    }
}

fn phoenix() -> CpuInfo {
    CpuInfo {
        name: "Z1".to_string(),
        id: Some(CpuId {
            vendor: "amd".parse().unwrap(),
            family: 25,
            model: 116,
        }),
    }
}

// --- chooseWattsMethod ---

#[test]
fn prefers_the_asus_firmware_then_pawnio_by_vendor() {
    assert_eq!(
        choose_watts_method(
            &AsusCaps {
                watts: true,
                ..NO_ASUS
            },
            Some(&intel())
        ),
        Some(WattsPlan {
            method: WattsMethod::AsusWmi,
            module: None
        })
    );
    let plan = choose_watts_method(&NO_ASUS, Some(&intel())).unwrap();
    assert_eq!(plan.method, WattsMethod::IntelMsr);
    assert_eq!(plan.module.map(|m| m.as_str()), Some("IntelMSR.bin"));
    let plan = choose_watts_method(&NO_ASUS, Some(&phoenix())).unwrap();
    assert_eq!(plan.method, WattsMethod::RyzenSmu);
    assert_eq!(plan.module.map(|m| m.as_str()), Some("RyzenSMU.bin"));
    assert_eq!(
        choose_watts_method(
            &NO_ASUS,
            Some(&CpuInfo {
                name: "x".to_string(),
                id: Some(CpuId {
                    vendor: "amd".parse().unwrap(),
                    family: 25,
                    model: 33
                })
            })
        ),
        None
    );
    assert_eq!(choose_watts_method(&NO_ASUS, None), None);
}

// --- helper backend status ---

fn plan() -> WattsPlan {
    WattsPlan {
        method: WattsMethod::IntelMsr,
        module: "IntelMSR.bin".parse().ok(),
    }
}

/// A client that only answers `info`, with the helper's answer as JSON (TS: `({ info }) as unknown as HelperClient`).
struct InfoClient {
    info: Box<dyn Fn() -> anyhow::Result<Value> + Send + Sync>,
}

#[async_trait]
impl HelperClient for InfoClient {
    async fn request(&self, _req: HelperRequest) -> anyhow::Result<HelperResponse> {
        Err(anyhow!("not in this fake"))
    }
    async fn info(&self) -> anyhow::Result<HelperInfo> {
        let answer = (self.info)()?;
        parse_info(&parse_response(&answer.to_string())?)
    }
    async fn set(
        &self,
        _watts: Option<f64>,
        _boost_watts: Option<f64>,
    ) -> anyhow::Result<HelperSetResult> {
        Err(anyhow!("not in this fake"))
    }
    async fn restore(&self) -> anyhow::Result<()> {
        Err(anyhow!("not in this fake"))
    }
    fn close(&self) {}
}

fn backend_deps(
    state: HelperInstallState,
    info: impl Fn() -> anyhow::Result<Value> + Send + Sync + 'static,
) -> HelperBackendDeps {
    let client: Arc<dyn HelperClient> = Arc::new(InfoClient {
        info: Box::new(info),
    });
    HelperBackendDeps {
        plan: plan(),
        cpu: Some(intel()),
        install_state: Arc::new(move || async move { Ok(state) }.boxed()),
        client: Arc::new(move || Ok(client.clone())),
    }
}

#[tokio::test]
async fn asks_for_an_install_or_an_update() {
    let missing = helper_watts_backend(backend_deps(HelperInstallState::Missing, || {
        Ok(json!({ "ok": true }))
    }));
    let status = missing.status(None).await.unwrap();
    assert_eq!(status.state, WattsBackendStatusState::NotInstalled);
    assert_eq!(status.method.as_deref(), Some("intel-msr"));
    assert_eq!(status.cpu.as_deref(), Some("Intel"));
    let outdated = helper_watts_backend(backend_deps(HelperInstallState::Outdated, || {
        Ok(json!({ "ok": true }))
    }));
    assert!(outdated
        .status(None)
        .await
        .unwrap()
        .message
        .unwrap()
        .contains("update"));
}

#[tokio::test]
async fn reports_a_failing_helper_as_an_error_with_its_message() {
    let b = helper_watts_backend(backend_deps(HelperInstallState::Installed, || {
        Err(anyhow!("Could not open the PawnIO driver (0x80070005)"))
    }));
    let status = b.status(None).await.unwrap();
    assert_eq!(status.state, WattsBackendStatusState::Error);
    assert!(status.message.unwrap().contains("PawnIO driver"));
    let status = b.status(Some(false)).await.unwrap();
    assert_eq!(status.state, WattsBackendStatusState::Ready);
    assert_eq!(status.method.as_deref(), Some("intel-msr"));
}

#[tokio::test]
async fn caps_max_watts_at_what_the_settings_accept_200_w_whatever_the_helper_reports() {
    let b = helper_watts_backend(backend_deps(HelperInstallState::Installed, || {
        // A 125 W TDP desktop part without PMAX: TDP x 2.5.
        Ok(json!({
            "ok": true,
            "method": "intel-msr",
            "cpu": "i9",
            "minWatts": 5,
            "maxWatts": 312
        }))
    }));
    let status = b.status(None).await.unwrap();
    assert_eq!(status.state, WattsBackendStatusState::Ready);
    assert_eq!(status.min_watts, Some(5.0));
    assert_eq!(status.max_watts, Some(SETTINGS_MAX_WATTS as f64));
    assert_eq!(SETTINGS_MAX_WATTS as f64, 200.0);
}

// --- capRange ---

/// `{ minWatts, maxWatts }` as a status (what capRange is used on), and back.
fn capped(min_watts: Option<f64>, max_watts: Option<f64>) -> (Option<f64>, Option<f64>) {
    let status = cap_range(WattsBackendStatus {
        state: WattsBackendStatusState::Ready,
        method: None,
        cpu: None,
        min_watts,
        max_watts,
        current_watts: None,
        helper_version: None,
        message: None,
    });
    (status.min_watts, status.max_watts)
}

#[test]
fn caps_max_at_200_w_and_keeps_min_at_or_below_it() {
    assert_eq!(capped(Some(5.0), Some(312.0)), (Some(5.0), Some(200.0)));
    assert_eq!(capped(Some(250.0), Some(400.0)), (Some(200.0), Some(200.0)));
    assert_eq!(capped(Some(5.0), Some(30.0)), (Some(5.0), Some(30.0)));
    assert_eq!(capped(Some(5.0), None), (Some(5.0), None));
}

// --- ASUS backend ---

type AtkSet = Box<dyn Fn(u32, i64) -> i64 + Send + Sync>;

/// TS fakeNative: every call answers "nothing there", except the two the tests replace.
struct FakeNative {
    asus: Option<AsusProbe>,
    atk_set: AtkSet,
}

#[async_trait]
impl PerfNative for FakeNative {
    async fn read(&self) -> anyhow::Result<NativeRead> {
        Ok(NativeRead {
            asus: self.asus,
            scheme: None,
            cpu: None,
            overlay: None,
        })
    }
    async fn cpu(&self) -> anyhow::Result<Option<CpuInfo>> {
        Ok(None)
    }
    async fn atk_set(&self, devid: u32, value: i64) -> anyhow::Result<i64> {
        Ok((self.atk_set)(devid, value))
    }
    async fn active_scheme(&self) -> anyhow::Result<Option<String>> {
        Ok(None)
    }
    async fn overlay_api(&self) -> anyhow::Result<OverlayApi> {
        Ok(OverlayApi {
            api: false,
            on_battery: false,
        })
    }
    async fn set_overlay(&self, _source: OverlaySource, _guid: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn writes_pl1_then_pl2_and_restores_by_re_writing_the_thermal_policy() {
    let calls: Arc<Mutex<Vec<(u32, i64)>>> = Arc::new(Mutex::new(Vec::new()));
    let native = {
        let calls = calls.clone();
        Arc::new(FakeNative {
            asus: Some(AsusProbe {
                vivo: 0x2203_0002,
                rog: -1,
                pl1: 0x10000,
                pl2: 0x10000,
            }),
            atk_set: Box::new(move |d, v| {
                calls.lock().push((d, v));
                1
            }),
        })
    };
    let b = asus_watts_backend(native, Some(intel()));
    b.set(Some(18.0), Some(30.0)).await.unwrap();
    b.restore().await.unwrap();
    assert_eq!(
        *calls.lock(),
        vec![(0x0012_00a3, 18), (0x0012_00a0, 30), (0x0011_0019, 2)]
    );
    assert!(b.status(None).await.unwrap().max_watts.unwrap() <= SETTINGS_MAX_WATTS as f64);
}

#[tokio::test]
async fn fails_when_the_firmware_does_not_accept_a_value() {
    let native = Arc::new(FakeNative {
        asus: None,
        atk_set: Box::new(|_, _| 0),
    });
    let err = asus_watts_backend(native, None)
        .set(Some(18.0), None)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("did not accept 18 W"));
}
