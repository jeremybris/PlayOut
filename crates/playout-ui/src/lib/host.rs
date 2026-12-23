//! Which PlayOut build the UI runs in, known at once (the first render already hides what the system cannot do).
//!
//! PORT-NOTE: the renderer read it from the page (`window.__PLAYOUT_ANDROID__`, Electron's user agent); here it is the
//! platform the binary was built for. The mock API used for UI work therefore shows the host it runs on, where the
//! browser mock always was Windows.

use std::sync::LazyLock;

use playout_shared::host_platform::{current_host_platform, host_caps, HostCaps, HostPlatform};

pub fn host_platform() -> HostPlatform {
    current_host_platform()
}

pub fn host() -> &'static HostCaps {
    static HOST: LazyLock<HostCaps> = LazyLock::new(|| host_caps(host_platform()));
    &HOST
}

pub const IS_ANDROID: bool = cfg!(target_os = "android");
pub const IS_LINUX: bool = cfg!(target_os = "linux");
