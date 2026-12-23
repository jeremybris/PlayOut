// The PC's local drives and their space (Settings › Storage): each fixed drive's size and free space, as Windows
// reports them. Nothing is scanned: the Storage tab works out "Other" as size minus free minus the games' sizes.

use playout_shared::types::StorageDrive;
use serde_json::Value;

use super::ps_worker::{PsRunOptions, PsRunner};
use crate::emulator_setup::presets::keys::js_number;
use crate::util::text::js_trim;

/// Fixed local drives (DriveType 3: no USB sticks, optical or network drives), one row each.
pub const FIXED_DRIVES_SCRIPT: &str = r"Get-CimInstance Win32_LogicalDisk -Filter 'DriveType=3' |
  Select-Object DeviceID, VolumeName, Size, FreeSpace";

fn num(value: Option<&Value>) -> Option<f64> {
    let n = match value? {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => js_number(s),
        _ => return None,
    };
    (n.is_finite() && n >= 0.0).then_some(n)
}

/// `C:`: a drive letter and a colon, nothing else.
fn is_drive(id: &str) -> bool {
    matches!(id.as_bytes(), [b'A'..=b'Z', b':'])
}

/// The script's rows (one object or an array) as drives, sorted by letter; rows without a size are left out.
pub fn parse_drives(value: &Value) -> Vec<StorageDrive> {
    let rows: &[Value] = match value {
        Value::Array(rows) => rows,
        Value::Object(_) => std::slice::from_ref(value),
        _ => &[],
    };
    let mut drives: Vec<StorageDrive> = rows
        .iter()
        .filter_map(|row| {
            let id = js_trim(row.get("DeviceID")?.as_str()?).to_uppercase();
            let total = num(row.get("Size"))?;
            let free = num(row.get("FreeSpace"))?;
            if !is_drive(&id) || total <= 0.0 {
                return None;
            }
            let label = row
                .get("VolumeName")
                .and_then(Value::as_str)
                .map(js_trim)
                .filter(|label| !label.is_empty())
                .map(str::to_string);
            Some(StorageDrive {
                root: format!("{id}\\"),
                label,
                total_bytes: total as i64,
                free_bytes: free.min(total) as i64,
            })
        })
        .collect();
    drives.sort_by(|a, b| a.root.cmp(&b.root));
    drives
}

/// The PC's fixed drives with their size and free space; empty when Windows cannot be asked.
///
/// PORT-NOTE: TS let a failed script reject. The one reader (the Storage tab) shows an empty list and a failure the
/// same way ("Try again"), so the failure is logged here and the list is empty, as the line above always said.
pub async fn list_fixed_drives(ps: &dyn PsRunner) -> Vec<StorageDrive> {
    let options = PsRunOptions {
        timeout_ms: Some(15_000),
    };
    match ps.run(FIXED_DRIVES_SCRIPT, Some(options)).await {
        Ok(rows) => parse_drives(&rows),
        Err(err) => {
            tracing::warn!("the fixed drives could not be read: {err}");
            Vec::new()
        }
    }
}
