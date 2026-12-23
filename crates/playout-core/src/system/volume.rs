//! The master volume of the default output device (port of `src/main/system/volume.ts`).

use playout_shared::types::SystemStatusVolume;
use serde_json::Value;

use super::ps_worker::{PsRunOptions, PsRunner};

/// `level` (0-100) and `muted`: the `volume` of the system status.
pub type VolumeState = SystemStatusVolume;

/// CoreAudio endpoint volume through COM interop (docs/research/electron-stack.md section 6.4). Compiling the type
/// costs ~150-250 ms once per PowerShell process, so this runs in the persistent worker's init script; each
/// get/set then costs a few milliseconds. The default render endpoint is re-queried on every call so switching
/// output devices needs no restart.
pub const AUDIO_TYPE_INIT: &str = r#"
if (-not ('PlayOut.Audio' -as [type])) {
Add-Type -TypeDefinition @'
using System; using System.Runtime.InteropServices;
namespace PlayOut {
  [Guid("5CDF2C82-841E-4546-9722-0CF74078229A"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
  public interface IAudioEndpointVolume {
    int RegisterControlChangeNotify(IntPtr pNotify); int UnregisterControlChangeNotify(IntPtr pNotify);
    int GetChannelCount(out uint pnChannelCount);
    int SetMasterVolumeLevel(float fLevelDB, ref Guid pguidEventContext);
    int SetMasterVolumeLevelScalar(float fLevel, ref Guid pguidEventContext);
    int GetMasterVolumeLevel(out float pfLevelDB);
    int GetMasterVolumeLevelScalar(out float pfLevel);
    int SetChannelVolumeLevel(uint nChannel, float fLevelDB, ref Guid pguidEventContext);
    int SetChannelVolumeLevelScalar(uint nChannel, float fLevel, ref Guid pguidEventContext);
    int GetChannelVolumeLevel(uint nChannel, out float pfLevelDB);
    int GetChannelVolumeLevelScalar(uint nChannel, out float pfLevel);
    int SetMute([MarshalAs(UnmanagedType.Bool)] bool bMute, ref Guid pguidEventContext);
    int GetMute([MarshalAs(UnmanagedType.Bool)] out bool pbMute);
    int GetVolumeStepInfo(out uint pnStep, out uint pnStepCount);
    int VolumeStepUp(ref Guid pguidEventContext); int VolumeStepDown(ref Guid pguidEventContext);
    int QueryHardwareSupport(out uint pdwHardwareSupportMask);
    int GetVolumeRange(out float pflVolumeMindB, out float pflVolumeMaxdB, out float pflVolumeIncrementdB);
  }
  [Guid("D666063F-1587-4E43-81F1-B948E807363F"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
  public interface IMMDevice {
    int Activate(ref Guid iid, int dwClsCtx, IntPtr pActivationParams, [MarshalAs(UnmanagedType.IUnknown)] out object ppInterface);
    int OpenPropertyStore(int stgmAccess, out IntPtr ppProperties);
    int GetId([MarshalAs(UnmanagedType.LPWStr)] out string ppstrId); int GetState(out int pdwState);
  }
  [Guid("A95664D2-9614-4F35-A746-DE8DB63617E6"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
  public interface IMMDeviceEnumerator {
    int EnumAudioEndpoints(int dataFlow, int dwStateMask, out IntPtr ppDevices);
    int GetDefaultAudioEndpoint(int dataFlow, int role, out IMMDevice ppEndpoint);
    int GetDevice([MarshalAs(UnmanagedType.LPWStr)] string pwstrId, out IMMDevice ppDevice);
    int RegisterEndpointNotificationCallback(IntPtr pClient); int UnregisterEndpointNotificationCallback(IntPtr pClient);
  }
  [ComImport, Guid("BCDE0395-E52F-467C-8E3D-C4579291692E")] public class MMDeviceEnumerator { }
  public static class Audio {
    static IAudioEndpointVolume Vol() {
      var en = (IMMDeviceEnumerator)(new MMDeviceEnumerator());
      IMMDevice dev; en.GetDefaultAudioEndpoint(0 /*eRender*/, 1 /*eMultimedia*/, out dev);
      var iid = typeof(IAudioEndpointVolume).GUID; object o; dev.Activate(ref iid, 23 /*CLSCTX_ALL*/, IntPtr.Zero, out o);
      return (IAudioEndpointVolume)o;
    }
    public static float GetVolume() { float v; Vol().GetMasterVolumeLevelScalar(out v); return v; }
    public static bool GetMute() { bool m; Vol().GetMute(out m); return m; }
    public static void SetVolume(float v) { var g = Guid.Empty; Vol().SetMasterVolumeLevelScalar(v, ref g); }
    public static void SetMute(bool m) { var g = Guid.Empty; Vol().SetMute(m, ref g); }
  }
}
'@
}
"#;

const READ_SCRIPT: &str = r#"
@{ level = [math]::Round([PlayOut.Audio]::GetVolume() * 100); muted = [bool][PlayOut.Audio]::GetMute() }
"#;

const DEFAULT_TIMEOUT_MS: u64 = 5_000;

fn run_options(timeout_ms: Option<u64>) -> Option<PsRunOptions> {
    Some(PsRunOptions {
        timeout_ms: Some(timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS)),
    })
}

pub fn parse_volume(raw: &Value) -> Option<VolumeState> {
    let level = raw.get("level").and_then(Value::as_f64)?;
    if !level.is_finite() {
        return None;
    }
    Some(VolumeState {
        level: clamp_percent(level),
        muted: raw.get("muted") == Some(&Value::Bool(true)),
    })
}

/// Current master volume of the default output device; `None` when there is no audio endpoint. `timeout_ms`:
/// default 5 s.
pub async fn read_volume(
    ps: &dyn PsRunner,
    timeout_ms: Option<u64>,
) -> anyhow::Result<Option<VolumeState>> {
    Ok(parse_volume(
        &ps.run(READ_SCRIPT, run_options(timeout_ms)).await?,
    ))
}

/// `level`: 0-100. `timeout_ms`: default 5 s.
pub async fn set_volume(
    ps: &dyn PsRunner,
    level: f64,
    timeout_ms: Option<u64>,
) -> anyhow::Result<()> {
    let percent = clamp_percent(level);
    // Numbers only ever reach the script (never strings from the UI), so no quoting is needed.
    ps.run(
        &format!("[PlayOut.Audio]::SetVolume([float]{:.4})", percent / 100.0),
        run_options(timeout_ms),
    )
    .await?;
    Ok(())
}

/// `timeout_ms`: default 5 s.
pub async fn set_muted(
    ps: &dyn PsRunner,
    muted: bool,
    timeout_ms: Option<u64>,
) -> anyhow::Result<()> {
    ps.run(
        &format!(
            "[PlayOut.Audio]::SetMute({})",
            if muted { "$true" } else { "$false" }
        ),
        run_options(timeout_ms),
    )
    .await?;
    Ok(())
}

/// A whole percentage, 0 to 100; 0 for what is no number.
pub fn clamp_percent(value: f64) -> f64 {
    if !value.is_finite() {
        return 0.0;
    }
    // Math.round: a half goes up. The added zero turns -0 into 0, which would print as "-0.0000".
    let whole = value.floor();
    let rounded = if value - whole >= 0.5 {
        whole + 1.0
    } else {
        whole
    };
    rounded.clamp(0.0, 100.0) + 0.0
}
