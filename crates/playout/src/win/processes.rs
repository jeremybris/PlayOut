//! The web view's processes: their numbers for the memory log and the performance page (`app.getAppMetrics()`,
//! `webContents.getOSProcessId()`).

use std::sync::Arc;

use playout_core::host::{ProcessMemoryInfo, ProcessMetric, WindowId};
use webview2_com::GetProcessExtendedInfosCompletedHandler;
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use windows::core::Interface;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::ProcessStatus::{
    GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
};
use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

use super::shared::{Shared, WebViewProcess};

/// Chromium's names of its process types, as Electron reported them. The web view's own browser process is not
/// PlayOut's ("Browser" is), so it counts as a helper.
fn type_name(kind: COREWEBVIEW2_PROCESS_KIND) -> &'static str {
    match kind {
        COREWEBVIEW2_PROCESS_KIND_RENDERER => "Tab",
        COREWEBVIEW2_PROCESS_KIND_GPU => "GPU",
        COREWEBVIEW2_PROCESS_KIND_BROWSER => "WebView",
        COREWEBVIEW2_PROCESS_KIND_SANDBOX_HELPER => "Sandbox helper",
        _ => "Utility",
    }
}

/// Ask WebView2 for its processes and note them: all of them, and the one that draws `window`'s page.
pub fn refresh(shared: &Arc<Shared>, window: WindowId, core: &ICoreWebView2) {
    let _ = ask(shared.clone(), window, core);
}

fn ask(shared: Arc<Shared>, window: WindowId, core: &ICoreWebView2) -> windows::core::Result<()> {
    // SAFETY: WebView2 calls on the UI thread, on objects that are alive; every out parameter is a local.
    unsafe {
        let environment = core.cast::<ICoreWebView2_2>()?.Environment()?;
        let environment = environment.cast::<ICoreWebView2Environment13>()?;
        let mut browser = 0;
        core.BrowserProcessId(&mut browser)?;
        let mut main_frame = 0;
        core.cast::<ICoreWebView2_20>()?.FrameId(&mut main_frame)?;
        environment.GetProcessExtendedInfos(&GetProcessExtendedInfosCompletedHandler::create(
            Box::new(move |result, infos| {
                result?;
                let Some(infos) = infos else { return Ok(()) };
                let mut found = Vec::new();
                let mut page_pid = 0;
                let mut count = 0;
                infos.Count(&mut count)?;
                for index in 0..count {
                    let extended = infos.GetValueAtIndex(index)?;
                    let info = extended.ProcessInfo()?;
                    let (mut pid, mut kind) = (0, COREWEBVIEW2_PROCESS_KIND::default());
                    info.ProcessId(&mut pid)?;
                    info.Kind(&mut kind)?;
                    found.push(WebViewProcess {
                        pid: pid as u32,
                        kind: type_name(kind),
                    });
                    if kind != COREWEBVIEW2_PROCESS_KIND_RENDERER {
                        continue;
                    }
                    let frames = extended.AssociatedFrameInfos()?.GetIterator()?;
                    let mut more = windows::core::BOOL::default();
                    frames.HasCurrent(&mut more)?;
                    while more.as_bool() {
                        let mut id = 0;
                        frames
                            .GetCurrent()?
                            .cast::<ICoreWebView2FrameInfo2>()?
                            .FrameId(&mut id)?;
                        if id == main_frame {
                            page_pid = pid as u32;
                        }
                        frames.MoveNext(&mut more)?;
                    }
                }
                shared.processes.lock().insert(browser, found);
                shared.update(window, |w| w.page_pid = page_pid);
                Ok(())
            }),
        ))
    }
}

/// The memory of a process, or `None` when it is gone.
fn memory(pid: u32) -> Option<ProcessMemoryInfo> {
    // SAFETY: the handle is closed again; `counters` says its size.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut counters = PROCESS_MEMORY_COUNTERS_EX {
            cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
            ..Default::default()
        };
        let read = GetProcessMemoryInfo(
            process,
            (&raw mut counters).cast::<PROCESS_MEMORY_COUNTERS>(),
            counters.cb,
        );
        let _ = CloseHandle(process);
        read.ok()?;
        Some(ProcessMemoryInfo {
            working_set_size: (counters.WorkingSetSize / 1024) as i64,
            private_bytes: Some((counters.PrivateUsage / 1024) as i64),
        })
    }
}

/// The web view's processes that still run.
pub fn metrics(shared: &Shared) -> Vec<ProcessMetric> {
    let known: Vec<WebViewProcess> = shared
        .processes
        .lock()
        .values()
        .flatten()
        .cloned()
        .collect();
    known
        .into_iter()
        .filter_map(|process| {
            Some(ProcessMetric {
                pid: process.pid,
                r#type: process.kind.to_string(),
                name: None,
                memory: memory(process.pid)?,
            })
        })
        .collect()
}
