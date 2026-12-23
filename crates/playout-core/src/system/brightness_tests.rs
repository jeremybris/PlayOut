// Port of src/main/system/brightness.test.ts.

use serde_json::{json, Value};

use super::brightness::parse_brightness;

// describe('brightness parsing')

#[test]
fn returns_the_percentage_or_null_when_no_panel_supports_it() {
    assert_eq!(parse_brightness(&json!({ "brightness": 56 })), Some(56.0));
    assert_eq!(parse_brightness(&json!({ "brightness": 250 })), Some(100.0));
    assert_eq!(parse_brightness(&json!({ "brightness": null })), None);
    assert_eq!(parse_brightness(&Value::Null), None);
}

/// describe.skipIf(!onWindows)('brightness on this machine')
///
/// The setter is not exercised here: it was verified by hand with Invoke-CimMethod WmiSetBrightness using the
/// panel's current value as a standard user (no error, value unchanged, no admin prompt).
#[cfg(windows)]
#[tokio::test]
async fn reads_a_percentage_or_null() {
    use super::brightness::read_brightness;
    use super::ps_worker::{create_ps_worker, PsWorkerOptions};
    use crate::logger::Logger;

    let worker = create_ps_worker(PsWorkerOptions {
        log: Logger::silent(),
        init: None,
        exe: None,
        idle_ms: None,
        keep_warm: None,
    });
    let started = std::time::Instant::now();
    let value = read_brightness(&worker, None).await.expect("a read");
    let ms = started.elapsed().as_millis();
    if let Some(value) = value {
        assert!((0.0..=100.0).contains(&value));
    }
    println!("[brightness] {value:?} in {ms} ms");
    worker.dispose();
}
