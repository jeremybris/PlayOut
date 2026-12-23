//! The helper commands (probe / inject / watch / peerparty-invite) and the argument parsing. Port of C++
//! `ingame-helper/helper/main.cpp`.

use std::collections::{BTreeSet, HashMap};
use std::ffi::{OsStr, OsString};
use std::os::windows::ffi::OsStrExt;
use std::process::ExitCode;

use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_INVALID_PARAMETER, HANDLE, STILL_ACTIVE, WAIT_OBJECT_0,
};
use windows::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TokenIntegrityLevel, TokenIsAppContainer,
    TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
};
use windows::Win32::Storage::FileSystem::{GetFileAttributesW, INVALID_FILE_ATTRIBUTES};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Memory::{
    CreateFileMappingW, MapViewOfFile, UnmapViewOfFile, VirtualAllocEx, VirtualFreeEx, FILE_MAP_WRITE,
    MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE,
};
use windows::Win32::System::ProcessStatus::{
    EnumDeviceDrivers, EnumProcessModulesEx, GetDeviceDriverBaseNameW, GetModuleBaseNameW, LIST_MODULES_ALL,
};
use windows::Win32::System::Services::{
    EnumServicesStatusExW, OpenSCManagerW, OpenServiceW, QueryServiceConfigW, ENUM_SERVICE_STATUS_PROCESSW,
    QUERY_SERVICE_CONFIGW, SC_ENUM_PROCESS_INFO, SC_MANAGER_ENUMERATE_SERVICE, SERVICE_ACTIVE, SERVICE_DRIVER,
    SERVICE_QUERY_CONFIG,
};
use windows::Win32::System::SystemInformation::{
    GetTickCount64, IMAGE_FILE_MACHINE_AMD64, IMAGE_FILE_MACHINE_ARM64, IMAGE_FILE_MACHINE_I386,
    IMAGE_FILE_MACHINE_UNKNOWN,
};
use windows::Win32::System::Threading::{
    CreateEventW, CreateRemoteThread, GetCurrentProcess, GetExitCodeProcess, GetExitCodeThread,
    GetProcessInformation, IsWow64Process2, OpenProcess, OpenProcessToken, QueryFullProcessImageNameW, ResetEvent,
    SetEvent, WaitForSingleObject, LPTHREAD_START_ROUTINE, PROCESS_MACHINE_INFORMATION,
    PROCESS_PROTECTION_LEVEL_INFORMATION, PROCESS_NAME_FORMAT, PROCESS_QUERY_INFORMATION,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_READ, ProcessMachineTypeInfo, ProcessProtectionLevelInfo,
};
use playout_ingame_common::anticheat_names;
use playout_ingame_common::names::{base_name, first_match, lower};
use playout_ingame_common::protocol as proto;
use playout_ingame_common::PLAYOUT_INGAME_VERSION;

const DLL_NAME: &str = "playoutoverlay64.dll";
const INJECT_RIGHTS: u32 = 0x0002 /*PROCESS_CREATE_THREAD*/
    | 0x0008 /*PROCESS_VM_OPERATION*/
    | 0x0020 /*PROCESS_VM_WRITE*/
    | 0x0010 /*PROCESS_VM_READ*/
    | 0x0400 /*PROCESS_QUERY_INFORMATION*/
    | 0x0010_0000 /*SYNCHRONIZE*/;

// ---- small helpers ----------------------------------------------------------------------------------------------

fn to_wide(text: &OsStr) -> Vec<u16> {
    text.encode_wide().chain(std::iter::once(0)).collect()
}

fn str_to_wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// A wide string (pointer + known cap) decoded to a Rust `String`, stopping at the first NUL.
fn wide_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&w| w == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// An owned handle that closes itself. Mirrors C++ `Handle`.
struct OwnedHandle(HANDLE);
impl OwnedHandle {
    fn new(h: HANDLE) -> Self {
        if h.is_invalid() {
            OwnedHandle(HANDLE::default())
        } else {
            OwnedHandle(h)
        }
    }
    fn get(&self) -> HANDLE {
        self.0
    }
    fn valid(&self) -> bool {
        !self.0.is_invalid()
    }
}
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

// ---- JSON output ------------------------------------------------------------------------------------------------

fn quote(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// One JSON object, built field by field in order. Mirrors C++ `Json`.
#[derive(Default)]
struct Json {
    text: String,
}
impl Json {
    fn new() -> Self {
        Json { text: String::from("{") }
    }
    fn raw(mut self, key: &str, json: &str) -> Self {
        if self.text.len() > 1 {
            self.text.push(',');
        }
        self.text.push_str(&quote(key));
        self.text.push(':');
        self.text.push_str(json);
        self
    }
    fn str(self, key: &str, value: &str) -> Self {
        let q = quote(value);
        self.raw(key, &q)
    }
    fn num(self, key: &str, value: u64) -> Self {
        let n = value.to_string();
        self.raw(key, &n)
    }
    fn bool(self, key: &str, value: bool) -> Self {
        self.raw(key, if value { "true" } else { "false" })
    }
    fn list(self, key: &str, values: &[String]) -> Self {
        let mut out = String::from("[");
        for (i, v) in values.iter().enumerate() {
            if i != 0 {
                out.push(',');
            }
            out.push_str(&quote(v));
        }
        out.push(']');
        self.raw(key, &out)
    }
    fn done(self) -> String {
        let mut t = self.text;
        t.push('}');
        t
    }
}

fn print_line(line: &str) {
    use std::io::Write;
    let out = format!("{line}\n");
    let _ = std::io::stdout().write_all(out.as_bytes());
}

fn failure(pid: u32, error: &str, step: &str) -> String {
    Json::new().bool("ok", false).num("pid", pid as u64).str("error", error).str("step", step).done()
}

fn last_error(what: &str) -> String {
    let code = unsafe { GetLastError() };
    format!("{what} (Windows error {})", code.0)
}

// ---- probe ------------------------------------------------------------------------------------------------------

#[derive(Default)]
struct ProbeResult {
    ok: bool,
    error: String,
    step: String,
    arch: String,
    elevated: bool,
    is_protected: bool,
    app_container: bool,
    injected: bool,
    anti_cheat: Vec<String>,
    graphics: Vec<String>,
    exe: String,
    drivers: usize,
    processes: usize,
    modules: usize,
}

/// The mandatory integrity level RID of a token, or -1 when it cannot be read. Mirrors C++ `IntegrityOf`.
unsafe fn integrity_of(token: HANDLE) -> i64 {
    let mut size = 0u32;
    let _ = GetTokenInformation(token, TokenIntegrityLevel, None, 0, &mut size);
    if size == 0 {
        return -1;
    }
    let mut buffer = vec![0u8; size as usize];
    if GetTokenInformation(
        token,
        TokenIntegrityLevel,
        Some(buffer.as_mut_ptr() as *mut _),
        size,
        &mut size,
    )
    .is_err()
    {
        return -1;
    }
    let label = &*(buffer.as_ptr() as *const TOKEN_MANDATORY_LABEL);
    let count = *GetSidSubAuthorityCount(label.Label.Sid);
    *GetSidSubAuthority(label.Label.Sid, (count - 1) as u32) as i64
}

unsafe fn arch_of(process: HANDLE) -> String {
    let mut machine = PROCESS_MACHINE_INFORMATION::default();
    if GetProcessInformation(
        process,
        ProcessMachineTypeInfo,
        &mut machine as *mut _ as *mut _,
        std::mem::size_of::<PROCESS_MACHINE_INFORMATION>() as u32,
    )
    .is_ok()
    {
        match machine.ProcessMachine {
            x if x == IMAGE_FILE_MACHINE_AMD64 => return "x64".to_string(),
            x if x == IMAGE_FILE_MACHINE_I386 => return "x86".to_string(),
            x if x == IMAGE_FILE_MACHINE_ARM64 => return "arm64".to_string(),
            _ => {}
        }
    }
    let mut process_machine = IMAGE_FILE_MACHINE_UNKNOWN;
    let mut native_machine = IMAGE_FILE_MACHINE_UNKNOWN;
    if IsWow64Process2(process, &mut process_machine, Some(&mut native_machine)).is_err() {
        return "unknown".to_string();
    }
    let m = if process_machine == IMAGE_FILE_MACHINE_UNKNOWN { native_machine } else { process_machine };
    match m {
        x if x == IMAGE_FILE_MACHINE_AMD64 => "x64".to_string(),
        x if x == IMAGE_FILE_MACHINE_I386 => "x86".to_string(),
        x if x == IMAGE_FILE_MACHINE_ARM64 => "arm64".to_string(),
        _ => "unknown".to_string(),
    }
}

/// Lower-case base names of the modules loaded in `process`; `None` when they could not be listed. C++ `ModulesOf`.
unsafe fn modules_of(process: HANDLE) -> Option<Vec<String>> {
    for _ in 0..5 {
        let mut modules = vec![windows::Win32::Foundation::HMODULE::default(); 1024];
        let mut needed = 0u32;
        if EnumProcessModulesEx(
            process,
            modules.as_mut_ptr(),
            (modules.len() * std::mem::size_of::<windows::Win32::Foundation::HMODULE>()) as u32,
            &mut needed,
            LIST_MODULES_ALL,
        )
        .is_ok()
        {
            let want = needed as usize / std::mem::size_of::<windows::Win32::Foundation::HMODULE>();
            if want > modules.len() {
                modules.resize(want, Default::default());
                if EnumProcessModulesEx(
                    process,
                    modules.as_mut_ptr(),
                    (modules.len() * std::mem::size_of::<windows::Win32::Foundation::HMODULE>()) as u32,
                    &mut needed,
                    LIST_MODULES_ALL,
                )
                .is_err()
                {
                    continue;
                }
            }
            modules.truncate(needed as usize / std::mem::size_of::<windows::Win32::Foundation::HMODULE>());
            let mut names = Vec::new();
            for m in modules {
                let mut name = [0u16; 260];
                if GetModuleBaseNameW(process, Some(m), &mut name) != 0 {
                    names.push(lower(&wide_to_string(&name)));
                }
            }
            return Some(names);
        }
        WaitForSingleObject(GetCurrentProcess(), 50);
    }
    None
}

/// Lower-case base names of the kernel drivers loaded on the system (two sources). C++ `LoadedDrivers`.
unsafe fn loaded_drivers() -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let mut bases = vec![std::ptr::null_mut::<std::ffi::c_void>(); 2048];
    let mut needed = 0u32;
    if EnumDeviceDrivers(
        bases.as_mut_ptr(),
        (bases.len() * std::mem::size_of::<*mut std::ffi::c_void>()) as u32,
        &mut needed,
    )
    .is_ok()
    {
        let want = needed as usize / std::mem::size_of::<*mut std::ffi::c_void>();
        if want > bases.len() {
            bases.resize(want, std::ptr::null_mut());
            if EnumDeviceDrivers(
                bases.as_mut_ptr(),
                (bases.len() * std::mem::size_of::<*mut std::ffi::c_void>()) as u32,
                &mut needed,
            )
            .is_err()
            {
                needed = 0;
            }
        }
        bases.truncate(needed as usize / std::mem::size_of::<*mut std::ffi::c_void>());
        for base in bases {
            let mut name = [0u16; 260];
            if !base.is_null() && GetDeviceDriverBaseNameW(base, &mut name) != 0 {
                names.insert(lower(&wide_to_string(&name)));
            }
        }
    }
    // Windows 11 24H2 hides driver addresses from processes without SeDebugPrivilege, so the list above can be empty:
    // the running kernel driver services (and their image files) are the second source.
    let scm = match OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_ENUMERATE_SERVICE) {
        Ok(h) => h,
        Err(_) => return names,
    };
    let mut bytes = 0u32;
    let mut count = 0u32;
    let mut resume = 0u32;
    let _ = EnumServicesStatusExW(
        scm,
        SC_ENUM_PROCESS_INFO,
        SERVICE_DRIVER,
        SERVICE_ACTIVE,
        None,
        &mut bytes,
        &mut count,
        Some(&mut resume),
        PCWSTR::null(),
    );
    let mut buffer = vec![0u8; bytes as usize + 4096];
    resume = 0;
    if EnumServicesStatusExW(
        scm,
        SC_ENUM_PROCESS_INFO,
        SERVICE_DRIVER,
        SERVICE_ACTIVE,
        Some(&mut buffer),
        &mut bytes,
        &mut count,
        Some(&mut resume),
        PCWSTR::null(),
    )
    .is_ok()
    {
        let services = buffer.as_ptr() as *const ENUM_SERVICE_STATUS_PROCESSW;
        for i in 0..count as isize {
            let service = &*services.offset(i);
            let service_name = wide_to_string_ptr(service.lpServiceName.0);
            names.insert(lower(&service_name) + ".sys");
            if let Ok(svc) = OpenServiceW(scm, PCWSTR(service.lpServiceName.0), SERVICE_QUERY_CONFIG) {
                let mut config_bytes = 0u32;
                let _ = QueryServiceConfigW(svc, None, 0, &mut config_bytes);
                if config_bytes != 0 {
                    let mut config = vec![0u8; config_bytes as usize];
                    let cfg = config.as_mut_ptr() as *mut QUERY_SERVICE_CONFIGW;
                    if QueryServiceConfigW(svc, Some(cfg), config_bytes, &mut config_bytes).is_ok()
                        && !(*cfg).lpBinaryPathName.is_null()
                    {
                        let path = wide_to_string_ptr((*cfg).lpBinaryPathName.0);
                        names.insert(lower(base_name(&path)));
                    }
                }
                let _ = windows::Win32::System::Services::CloseServiceHandle(svc);
            }
        }
    }
    let _ = windows::Win32::System::Services::CloseServiceHandle(scm);
    names
}

unsafe fn wide_to_string_ptr(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0;
    while *ptr.add(len) != 0 {
        len += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
}

/// Lower-case image names of the running processes. C++ `RunningProcesses`.
unsafe fn running_processes() -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let snapshot = match CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) {
        Ok(h) => OwnedHandle::new(h),
        Err(_) => return names,
    };
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    if Process32FirstW(snapshot.get(), &mut entry).is_ok() {
        loop {
            names.insert(lower(&wide_to_string(&entry.szExeFile)));
            if Process32NextW(snapshot.get(), &mut entry).is_err() {
                break;
            }
        }
    }
    names
}

fn add_once(list: &mut Vec<String>, value: &str) {
    if !list.iter().any(|v| v == value) {
        list.push(value.to_string());
    }
}

unsafe fn probe(pid: u32) -> ProbeResult {
    let mut r = ProbeResult {
        arch: "unknown".to_string(),
        ..Default::default()
    };
    let query = OwnedHandle::new(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).unwrap_or_default());
    if !query.valid() {
        r.error = if GetLastError() == ERROR_INVALID_PARAMETER {
            "No process has that id.".to_string()
        } else {
            last_error("The process could not be opened")
        };
        r.step = "open".to_string();
        return r;
    }
    let mut exit_code = 0u32;
    if GetExitCodeProcess(query.get(), &mut exit_code).is_ok() && exit_code != STILL_ACTIVE.0 as u32 {
        r.error = "The process has ended.".to_string();
        r.step = "open".to_string();
        return r;
    }
    r.ok = true;
    let mut path = [0u16; 520];
    let mut path_size = path.len() as u32;
    if QueryFullProcessImageNameW(query.get(), PROCESS_NAME_FORMAT(0), PWSTR(path.as_mut_ptr()), &mut path_size)
        .is_ok()
    {
        r.exe = wide_to_string(&path[..path_size as usize]);
    }
    r.arch = arch_of(query.get());

    // Integrity: the helper's own level against the target's. A token that cannot be read counts as higher.
    let mut own = -1i64;
    {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_ok() {
            own = integrity_of(token);
            let _ = CloseHandle(token);
        }
    }
    let mut target_token = HANDLE::default();
    if OpenProcessToken(query.get(), TOKEN_QUERY, &mut target_token).is_ok() {
        let level = integrity_of(target_token);
        r.elevated = level < 0 || own < 0 || level > own;
        let mut is_app = 0u32;
        let mut size = 0u32;
        if GetTokenInformation(
            target_token,
            TokenIsAppContainer,
            Some(&mut is_app as *mut _ as *mut _),
            std::mem::size_of::<u32>() as u32,
            &mut size,
        )
        .is_ok()
            && is_app != 0
        {
            r.app_container = true;
        }
        let _ = CloseHandle(target_token);
    } else {
        r.elevated = true;
    }
    if lower(&r.exe).contains("\\windowsapps\\") {
        r.app_container = true;
    }

    let mut protection = PROCESS_PROTECTION_LEVEL_INFORMATION::default();
    if GetProcessInformation(
        query.get(),
        ProcessProtectionLevelInfo,
        &mut protection as *mut _ as *mut _,
        std::mem::size_of::<PROCESS_PROTECTION_LEVEL_INFORMATION>() as u32,
    )
    .is_ok()
        && protection.ProtectionLevel.0 != 0xFFFF_FFFF_u32
    {
        // PROTECTION_LEVEL_NONE is 0xFFFFFFFF; any other value is a protected process.
        r.is_protected = true;
    }
    let full = OwnedHandle::new(open_process_rights(pid));
    if !full.valid() {
        r.is_protected = true;
    }

    // Anti-cheat: drivers on the system, programs running, modules in the target.
    let drivers = loaded_drivers();
    let processes = running_processes();
    r.drivers = drivers.len();
    r.processes = processes.len();
    for driver in &drivers {
        if let Some(hit) = first_match(driver, anticheat_names::DRIVERS) {
            add_once(&mut r.anti_cheat, hit);
        }
    }
    for process in &processes {
        if let Some(hit) = first_match(process, anticheat_names::PROCESSES) {
            add_once(&mut r.anti_cheat, hit);
        }
    }
    let reader = if full.valid() {
        None
    } else {
        Some(OwnedHandle::new(
            OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, false, pid).unwrap_or_default(),
        ))
    };
    let handle = if full.valid() {
        full.get()
    } else {
        reader.as_ref().map(|h| h.get()).unwrap_or_default()
    };
    if let Some(modules) = modules_of(handle) {
        r.modules = modules.len();
        let mut d3d10 = false;
        let api: &[(&str, &str)] = &[
            ("d3d9.dll", "d3d9"),
            ("d3d11.dll", "d3d11"),
            ("d3d12.dll", "d3d12"),
            ("dxgi.dll", "dxgi"),
            ("vulkan-1.dll", "vulkan"),
            ("opengl32.dll", "opengl"),
        ];
        let mut found: BTreeSet<&str> = BTreeSet::new();
        for m in &modules {
            if let Some(hit) = first_match(m, anticheat_names::MODULES) {
                add_once(&mut r.anti_cheat, hit);
            }
            if m == DLL_NAME {
                r.injected = true;
            }
            if m.starts_with("d3d10") && m.ends_with(".dll") {
                d3d10 = true;
            }
            if let Some((_, name)) = api.iter().find(|(k, _)| k == m) {
                found.insert(name);
            }
        }
        if d3d10 {
            found.insert("d3d10");
        }
        for name in ["d3d9", "d3d10", "d3d11", "d3d12", "dxgi", "vulkan", "opengl"] {
            if found.contains(name) {
                r.graphics.push(name.to_string());
            }
        }
    } else {
        add_once(&mut r.anti_cheat, "unknown");
    }
    r
}

unsafe fn open_process_rights(pid: u32) -> HANDLE {
    OpenProcess(windows::Win32::System::Threading::PROCESS_ACCESS_RIGHTS(INJECT_RIGHTS), false, pid)
        .unwrap_or_default()
}

fn probe_json(pid: u32, r: &ProbeResult) -> String {
    if !r.ok {
        return failure(pid, &r.error, &r.step);
    }
    Json::new()
        .bool("ok", true)
        .num("pid", pid as u64)
        .str("arch", &r.arch)
        .bool("elevated", r.elevated)
        .bool("protected", r.is_protected)
        .bool("appContainer", r.app_container)
        .list("antiCheat", &r.anti_cheat)
        .list("graphics", &r.graphics)
        .bool("injected", r.injected)
        .str("exe", &r.exe)
        .raw(
            "checked",
            &Json::new()
                .num("drivers", r.drivers as u64)
                .num("processes", r.processes as u64)
                .num("modules", r.modules as u64)
                .done(),
        )
        .str("helper", PLAYOUT_INGAME_VERSION)
        .done()
}

// ---- inject -----------------------------------------------------------------------------------------------------

/// Why `inject` must not go ahead, or `None` when it may. C++ `Refusal`.
fn refusal(r: &ProbeResult) -> Option<String> {
    if r.arch != "x64" {
        return Some(format!("The game is not a 64-bit x64 program ({}).", r.arch));
    }
    if r.elevated {
        return Some("The game runs as administrator or at a higher integrity level than PlayOut.".to_string());
    }
    if r.is_protected {
        return Some("The game is a protected process or cannot be opened for injection.".to_string());
    }
    if r.app_container {
        return Some("The game is a Microsoft Store (AppContainer) app.".to_string());
    }
    if !r.anti_cheat.is_empty() {
        return Some(format!("Anti-cheat found: {}.", r.anti_cheat.join(", ")));
    }
    if !r.graphics.iter().any(|g| g == "d3d11" || g == "dxgi") {
        return Some("The game has not loaded Direct3D 11 / DXGI.".to_string());
    }
    None
}

fn is_hex_token(token: &str) -> bool {
    token.len() == 64 && token.chars().all(|c| c.is_ascii_hexdigit())
}

/// Waits up to `ms` for the DLL to mark the mapping consumed. C++ `WaitConsumed`.
unsafe fn wait_consumed(config: *mut proto::ConfigMapping, ms: u64) -> bool {
    let consumed = std::ptr::addr_of_mut!((*config).consumed) as *const std::sync::atomic::AtomicI32;
    let until = GetTickCount64() + ms;
    while GetTickCount64() < until {
        if (*consumed).load(std::sync::atomic::Ordering::SeqCst) == 1 {
            return true;
        }
        WaitForSingleObject(GetCurrentProcess(), 20);
    }
    (*consumed).load(std::sync::atomic::Ordering::SeqCst) == 1
}

unsafe fn inject(pid: u32, dll: &[u16], pipe: &[u16], token: &str, playout_pid: u32) -> String {
    let r = probe(pid);
    if !r.ok {
        return failure(pid, &r.error, &r.step);
    }
    if let Some(refusal) = refusal(&r) {
        return failure(pid, &refusal, "check");
    }

    let name = format!("{}{}", proto::CONFIG_MAPPING_PREFIX, pid);
    let name_w = str_to_wide(&name);
    let mapping = match CreateFileMappingW(
        windows::Win32::Foundation::INVALID_HANDLE_VALUE,
        None,
        PAGE_READWRITE,
        0,
        std::mem::size_of::<proto::ConfigMapping>() as u32,
        PCWSTR(name_w.as_ptr()),
    ) {
        Ok(h) => OwnedHandle::new(h),
        Err(_) => return failure(pid, &last_error("The config mapping could not be created"), "mapping"),
    };
    let view = MapViewOfFile(mapping.get(), FILE_MAP_WRITE, 0, 0, std::mem::size_of::<proto::ConfigMapping>());
    if view.Value.is_null() {
        return failure(pid, &last_error("The config mapping could not be mapped"), "mapping");
    }
    let config = view.Value as *mut proto::ConfigMapping;
    std::ptr::write_bytes(config as *mut u8, 0, std::mem::size_of::<proto::ConfigMapping>());
    (*config).version = proto::CONFIG_VERSION;
    (*config).playout_pid = playout_pid;
    // pipe (NUL-terminated, truncated to the field).
    let pipe_len = pipe.len().min(255);
    std::ptr::copy_nonoverlapping(pipe.as_ptr(), std::ptr::addr_of_mut!((*config).pipe) as *mut u16, pipe_len);
    let token_bytes = token.as_bytes();
    for i in 0..64 {
        (*config).token[i] = token_bytes[i];
    }
    (*config).token[64] = 0;
    std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
    (*config).magic = proto::CONFIG_MAGIC; // written last: a reader that sees the magic sees the rest

    let result = inject_inner(pid, dll, &r, config);
    let _ = UnmapViewOfFile(view);
    result
}

unsafe fn inject_inner(pid: u32, dll: &[u16], r: &ProbeResult, config: *mut proto::ConfigMapping) -> String {
    if r.injected {
        if !wait_consumed(config, 10000) {
            return failure(pid, "The overlay already in the game did not pick up the new connection.", "consume");
        }
        return Json::new().bool("ok", true).num("pid", pid as u64).str("step", "already").done();
    }

    let process = OwnedHandle::new(open_process_rights(pid));
    if !process.valid() {
        return failure(pid, &last_error("The game could not be opened"), "check");
    }
    let bytes = dll.len() * std::mem::size_of::<u16>();
    let remote = VirtualAllocEx(process.get(), None, bytes, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
    if remote.is_null() {
        return failure(pid, &last_error("Memory could not be allocated in the game"), "alloc");
    }
    if windows::Win32::System::Diagnostics::Debug::WriteProcessMemory(
        process.get(),
        remote,
        dll.as_ptr() as *const _,
        bytes,
        None,
    )
    .is_err()
    {
        let _ = VirtualFreeEx(process.get(), remote, 0, MEM_RELEASE);
        return failure(pid, &last_error("The DLL path could not be written into the game"), "alloc");
    }
    let kernel32 = GetModuleHandleW(windows::core::w!("kernel32.dll")).unwrap_or_default();
    let load_library = GetProcAddress(kernel32, windows::core::s!("LoadLibraryW"));
    let load_library: LPTHREAD_START_ROUTINE = std::mem::transmute(load_library);
    let thread = match CreateRemoteThread(process.get(), None, 0, load_library, Some(remote), 0, None) {
        Ok(t) => OwnedHandle::new(t),
        Err(_) => {
            let _ = VirtualFreeEx(process.get(), remote, 0, MEM_RELEASE);
            return failure(pid, &last_error("The loader thread could not be started in the game"), "thread");
        }
    };
    if WaitForSingleObject(thread.get(), 5000) != WAIT_OBJECT_0 {
        return failure(pid, "LoadLibraryW did not finish within 5 seconds.", "thread"); // memory left: still in use
    }
    let mut loaded = 0u32;
    let _ = GetExitCodeThread(thread.get(), &mut loaded);
    let _ = VirtualFreeEx(process.get(), remote, 0, MEM_RELEASE);
    if loaded == 0 {
        return failure(pid, "The game could not load the overlay DLL.", "load");
    }
    if !wait_consumed(config, 10000) {
        return failure(pid, "The overlay DLL did not read its configuration within 10 seconds.", "consume");
    }
    Json::new().bool("ok", true).num("pid", pid as u64).str("step", "done").done()
}

// ---- watch ------------------------------------------------------------------------------------------------------

unsafe fn watch(pid: u32) -> String {
    let process = OwnedHandle::new(
        OpenProcess(
            windows::Win32::System::Threading::PROCESS_ACCESS_RIGHTS(0x0010_0000) | PROCESS_QUERY_LIMITED_INFORMATION,
            false,
            pid,
        )
        .unwrap_or_default(),
    );
    if !process.valid() {
        return failure(pid, &last_error("The process could not be opened"), "open");
    }
    WaitForSingleObject(process.get(), u32::MAX);
    let mut code = 0u32;
    let _ = GetExitCodeProcess(process.get(), &mut code);
    Json::new().num("pid", pid as u64).num("exitCode", code as u64).done()
}

// ---- peerparty-invite -------------------------------------------------------------------------------------------

const INVITE_LAST_EVENT: &str = "Local\\peerparty.invite.last";
const INVITE_ACK_EVENT: &str = "Local\\peerparty.invite.ack";
const INVITE_WAIT_MS: u32 = 1500;

unsafe fn peerparty_invite() -> String {
    let last_w = str_to_wide(INVITE_LAST_EVENT);
    let ack_w = str_to_wide(INVITE_ACK_EVENT);
    let event = OwnedHandle::new(CreateEventW(None, true, false, PCWSTR(last_w.as_ptr())).unwrap_or_default());
    let ack = OwnedHandle::new(CreateEventW(None, true, false, PCWSTR(ack_w.as_ptr())).unwrap_or_default());
    if !event.valid() || !ack.valid() {
        return Json::new()
            .bool("ok", false)
            .str("error", &last_error("PeerParty's invite event could not be opened"))
            .str("step", "event")
            .done();
    }
    let _ = ResetEvent(ack.get());
    let _ = SetEvent(event.get());
    let taken = WaitForSingleObject(ack.get(), INVITE_WAIT_MS) == WAIT_OBJECT_0;
    let _ = ResetEvent(event.get());
    let _ = ResetEvent(ack.get());
    Json::new().bool("ok", true).bool("taken", taken).done()
}

// ---- arguments --------------------------------------------------------------------------------------------------

fn usage(why: &str) -> ExitCode {
    print_line(&Json::new().bool("ok", false).str("error", why).str("step", "usage").done());
    eprint!(
        "usage: PlayOutIngame64 probe --pid <pid>\n       PlayOutIngame64 inject --pid <pid> --dll <path> --pipe <name> --token <64 hex> --playout-pid <pid>\n       PlayOutIngame64 watch --pid <pid>\n       PlayOutIngame64 peerparty-invite\n"
    );
    ExitCode::from(2)
}

fn parse_pid(text: &OsStr) -> Option<u32> {
    let s = text.to_string_lossy();
    if s.is_empty() || s.len() > 10 {
        return None;
    }
    let mut value: u64 = 0;
    for c in s.chars() {
        if !c.is_ascii_digit() {
            return None;
        }
        value = value * 10 + (c as u64 - '0' as u64);
    }
    if value == 0 || value > 0xFFFF_FFFF {
        return None;
    }
    Some(value as u32)
}

pub fn run() -> ExitCode {
    let argv: Vec<OsString> = std::env::args_os().collect();
    if argv.len() < 2 {
        return usage("no command");
    }
    let command = argv[1].to_string_lossy().into_owned();
    let mut args: HashMap<String, OsString> = HashMap::new();
    let mut i = 2;
    while i < argv.len() {
        let key = argv[i].to_string_lossy().into_owned();
        if !key.starts_with("--") || i + 1 >= argv.len() {
            return usage(&format!("bad argument {key}"));
        }
        args.insert(key[2..].to_string(), argv[i + 1].clone());
        i += 2;
    }

    // The one command without a process: it takes no arguments at all.
    if command == "peerparty-invite" {
        if !args.is_empty() {
            return usage("peerparty-invite takes no arguments");
        }
        print_line(&unsafe { peerparty_invite() });
        return ExitCode::SUCCESS;
    }

    let pid = match args.get("pid").and_then(|p| parse_pid(p)) {
        Some(p) => p,
        None => return usage("--pid is missing or not a process id"),
    };

    match command.as_str() {
        "probe" => {
            print_line(&probe_json(pid, &unsafe { probe(pid) }));
            ExitCode::SUCCESS
        }
        "watch" => {
            print_line(&unsafe { watch(pid) });
            ExitCode::SUCCESS
        }
        "inject" => {
            let playout_pid = match args.get("playout-pid").and_then(|p| parse_pid(p)) {
                Some(p) => p,
                None => return usage("--playout-pid is missing"),
            };
            let dll = args.get("dll").cloned().unwrap_or_default();
            let pipe = args.get("pipe").cloned().unwrap_or_default();
            let token = args.get("token").cloned().unwrap_or_default().to_string_lossy().into_owned();
            let dll_str = dll.to_string_lossy();
            if dll_str.len() < 4 || dll_str.len() >= 260 * 4 || dll_str.find(":\\") != Some(1) {
                return usage("--dll must be an absolute path");
            }
            let dll_w = to_wide(&dll);
            if unsafe { GetFileAttributesW(PCWSTR(dll_w.as_ptr())) } == INVALID_FILE_ATTRIBUTES {
                return usage("--dll does not exist");
            }
            let pipe_str = pipe.to_string_lossy();
            if !pipe_str.starts_with("\\\\.\\pipe\\PlayOut-ingame-") || pipe_str.len() >= 256 {
                return usage("--pipe must be \\\\.\\pipe\\PlayOut-ingame-<hex>");
            }
            if !is_hex_token(&token) {
                return usage("--token must be 64 hex characters");
            }
            let pipe_w = to_wide(&pipe);
            print_line(&unsafe { inject(pid, &dll_w, &pipe_w, &token, playout_pid) });
            ExitCode::SUCCESS
        }
        other => usage(&format!("unknown command {other}")),
    }
}
