// Port of src/main/system/bluetooth.test.ts.

use serde_json::{json, Value};

use super::bluetooth::{parse_bluetooth, BluetoothStatus, NO_BLUETOOTH};

fn status(available: bool, on: bool) -> BluetoothStatus {
    BluetoothStatus { available, on }
}

// describe('bluetooth parsing')

#[test]
fn reads_the_radio_state_from_winrt_radios() {
    assert_eq!(
        parse_bluetooth(&json!({
            "source": "radios",
            "radios": [
                { "Name": "Wi-Fi", "Kind": 1, "State": 1 },
                { "Name": "Bluetooth", "Kind": 3, "State": 1 }
            ]
        })),
        status(true, true)
    );
    assert_eq!(
        parse_bluetooth(&json!({
            "source": "radios",
            "radios": { "Name": "Bluetooth", "Kind": 3, "State": 2 }
        })),
        status(true, false)
    );
    assert_eq!(
        parse_bluetooth(&json!({
            "source": "radios",
            "radios": [{ "Name": "Wi-Fi", "Kind": 1, "State": 1 }]
        })),
        NO_BLUETOOTH
    );
    assert_eq!(
        parse_bluetooth(&json!({ "source": "radios", "radios": [] })),
        NO_BLUETOOTH
    );
}

#[test]
fn falls_back_to_plug_and_play_presence() {
    assert_eq!(
        parse_bluetooth(&json!({
            "source": "pnp",
            "devices": [{ "FriendlyName": "Intel(R) Wireless Bluetooth(R)", "Status": "OK" }]
        })),
        status(true, true)
    );
    assert_eq!(
        parse_bluetooth(&json!({
            "source": "pnp",
            "devices": { "FriendlyName": "Intel(R) Wireless Bluetooth(R)", "Status": "Error" }
        })),
        status(true, false)
    );
    assert_eq!(
        parse_bluetooth(&json!({ "source": "pnp", "devices": [] })),
        NO_BLUETOOTH
    );
    assert_eq!(parse_bluetooth(&Value::Null), NO_BLUETOOTH);
}

// describe.skipIf(!onWindows)('bluetooth probe on this machine')

#[cfg(windows)]
#[tokio::test]
async fn returns_a_well_formed_status_quickly_once_the_winrt_helper_is_initialised() {
    use super::bluetooth::{read_bluetooth, RADIO_INIT};
    use super::ps_worker::{create_ps_worker, PsRunner, PsWorkerOptions};
    use crate::logger::Logger;

    let worker = create_ps_worker(PsWorkerOptions {
        log: Logger::silent(),
        init: Some(RADIO_INIT.to_string()),
        exe: None,
        idle_ms: None,
        keep_warm: None,
    });
    let first = read_bluetooth(&worker, None).await.expect("a first read");
    if !first.available {
        assert!(!first.on);
    }
    let started = std::time::Instant::now();
    let second = read_bluetooth(&worker, None).await.expect("a second read");
    let ms = started.elapsed().as_millis();
    assert_eq!(second, first);
    let source = PsRunner::run(
        &worker,
        "if ($null -ne $global:PlayOutRadioAsTask) { 'radios' } else { 'pnp' }",
        None,
    )
    .await
    .expect("the source");
    println!("[bluetooth] {second:?} via {source} in {ms} ms (warm)");
    worker.dispose();
}
