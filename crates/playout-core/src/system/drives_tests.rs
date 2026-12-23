// Port of src/main/system/drives.test.ts.

use async_trait::async_trait;
use parking_lot::Mutex;
use playout_shared::types::StorageDrive;
use serde_json::{json, Value};

use super::drives::{list_fixed_drives, parse_drives};
use super::ps_worker::{PsRunOptions, PsRunner};

fn drive(root: &str, label: Option<&str>, total_bytes: i64, free_bytes: i64) -> StorageDrive {
    StorageDrive {
        root: root.to_string(),
        label: label.map(str::to_string),
        total_bytes,
        free_bytes,
    }
}

// describe('parseDrives')

#[test]
fn reads_one_row_or_many_sorted_by_letter_leaving_out_rows_without_a_size() {
    assert_eq!(
        parse_drives(&json!([
            { "DeviceID": "D:", "VolumeName": "Games", "Size": "2000", "FreeSpace": 600 },
            { "DeviceID": "c:", "VolumeName": "", "Size": 1000, "FreeSpace": 200 },
            { "DeviceID": "E:", "Size": null, "FreeSpace": 0 },
            { "DeviceID": "not a drive", "Size": 5, "FreeSpace": 1 }
        ])),
        vec![
            drive("C:\\", None, 1000, 200),
            drive("D:\\", Some("Games"), 2000, 600)
        ]
    );
    assert_eq!(
        parse_drives(&json!({ "DeviceID": "C:", "Size": 10, "FreeSpace": 20 })),
        vec![drive("C:\\", None, 10, 10)]
    );
    assert_eq!(parse_drives(&Value::Null), vec![]);
}

#[tokio::test]
async fn asks_powershell_for_the_fixed_drives() {
    struct Fake(Mutex<String>);
    #[async_trait]
    impl PsRunner for Fake {
        async fn run(&self, script: &str, _options: Option<PsRunOptions>) -> anyhow::Result<Value> {
            *self.0.lock() = script.to_string();
            Ok(json!([{ "DeviceID": "C:", "Size": 100, "FreeSpace": 40 }]))
        }
    }
    let ps = Fake(Mutex::new(String::new()));
    let drives = list_fixed_drives(&ps).await;
    assert!(ps.0.lock().contains("DriveType=3"));
    assert_eq!(drives.len(), 1);
}
