//! Blocking the game's controller reads while the overlay is up (PROTOCOL.md, section 6). Port of C++ `hook/input.cpp`.
//!
//!   XInput: import address table entries of `XInputGetState` / `XInputGetStateEx` (ordinal 100) of `xinput1_3`,
//!           `xinput1_4` and `xinput9_1_0`, in every loaded module except system DLLs (plain and delay-load imports).
//!   DirectInput8: `GetDeviceState` (9) and `GetDeviceData` (10) of `IDirectInputDevice8W` and `...8A`, for game
//!           controllers.
//!
//! NOT-PORTED: the C++ runs every hook body under SEH (`__try/__except`) so a bad pointer from the game turns into a
//! `FAULT`. Stable Rust has no SEH; the logic is kept but a hardware exception is not caught. See
//! `notes/not-ported/ingame_hook.md`.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::Mutex;

use windows::core::{s, PCSTR, PCWSTR};
use windows::Win32::Foundation::{HMODULE, MAX_PATH};
use windows::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleW, GetProcAddress};
use windows::Win32::System::ProcessStatus::{EnumProcessModules, GetModuleInformation, MODULEINFO};
use windows::Win32::System::SystemInformation::GetWindowsDirectoryW;
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::Win32::UI::Input::XboxController::{XINPUT_GAMEPAD, XINPUT_STATE};

use crate::state;
use crate::vtable::patch_pointer;

// ---- PE image structures (hand-declared, standard layout) --------------------------------------------------------

const IMAGE_DOS_SIGNATURE: u16 = 0x5A4D; // 'MZ'
const IMAGE_NT_SIGNATURE: u32 = 0x0000_4550; // 'PE\0\0'
const IMAGE_NT_OPTIONAL_HDR64_MAGIC: u16 = 0x20B;
const IMAGE_ORDINAL_FLAG64: u64 = 0x8000_0000_0000_0000;
const IMAGE_DIRECTORY_ENTRY_IMPORT: usize = 1;
const IMAGE_DIRECTORY_ENTRY_DELAY_IMPORT: usize = 13;

#[repr(C)]
#[derive(Clone, Copy)]
struct ImageDataDirectory {
    virtual_address: u32,
    size: u32,
}

#[repr(C)]
struct ImageImportDescriptor {
    original_first_thunk: u32, // union with Characteristics
    time_date_stamp: u32,
    forwarder_chain: u32,
    name: u32,
    first_thunk: u32,
}

#[repr(C)]
struct ImgDelayDescr {
    gr_attrs: u32,
    rva_dll_name: u32,
    rva_hmod: u32,
    rva_iat: u32,
    rva_int: u32,
    rva_bound_iat: u32,
    rva_unload_iat: u32,
    time_stamp: u32,
}
const DLATTR_RVA: u32 = 0x1;

/// Reads a POD value at `base + offset`.
unsafe fn read_at<T: Copy>(base: *const u8, offset: usize) -> T {
    std::ptr::read_unaligned(base.add(offset) as *const T)
}

/// The data directory `index` of the PE at `base` (RVA + size), or `(0, 0)` when `base` is not a 64-bit PE.
unsafe fn data_directory(base: *const u8, index: usize) -> (u32, u32) {
    if read_at::<u16>(base, 0) != IMAGE_DOS_SIGNATURE {
        return (0, 0);
    }
    let e_lfanew = read_at::<i32>(base, 60) as usize;
    if read_at::<u32>(base, e_lfanew) != IMAGE_NT_SIGNATURE {
        return (0, 0);
    }
    // OptionalHeader starts at NT + 4 (Signature) + 20 (IMAGE_FILE_HEADER); Magic is its first u16.
    let optional = e_lfanew + 24;
    if read_at::<u16>(base, optional) != IMAGE_NT_OPTIONAL_HDR64_MAGIC {
        return (0, 0);
    }
    // IMAGE_OPTIONAL_HEADER64.DataDirectory is at offset 112 within the optional header.
    let dir = optional + 112 + index * std::mem::size_of::<ImageDataDirectory>();
    let d: ImageDataDirectory = read_at(base, dir);
    (d.virtual_address, d.size)
}

// ---- XInput -----------------------------------------------------------------------------------------------------

type XInputGetStateFn = unsafe extern "system" fn(u32, *mut XINPUT_STATE) -> u32;

const XINPUT_DLLS: [&str; 3] = ["xinput1_3.dll", "xinput1_4.dll", "xinput9_1_0.dll"];
const XINPUT_DLL_COUNT: usize = 3;
const GET_STATE_EX_ORDINAL: u16 = 100;
const ERROR_SUCCESS: u32 = 0;
const ERROR_DEVICE_NOT_CONNECTED: u32 = 1167;

/// The original function of each DLL: `[dll][0 = XInputGetState, 1 = XInputGetStateEx]`.
static G_XINPUT_ORIGINAL: [[AtomicPtr<c_void>; 2]; XINPUT_DLL_COUNT] = [
    [AtomicPtr::new(std::ptr::null_mut()), AtomicPtr::new(std::ptr::null_mut())],
    [AtomicPtr::new(std::ptr::null_mut()), AtomicPtr::new(std::ptr::null_mut())],
    [AtomicPtr::new(std::ptr::null_mut()), AtomicPtr::new(std::ptr::null_mut())],
];

/// "Connected, nothing pressed": the gamepad part is zeroed (the packet number is kept). C++ `GuardedClearGamepad`.
// NOT-PORTED: the C++ ran this (and the DirectInput `AfterGetDeviceState` / `AfterGetDeviceData`) under `__try/__except`;
// stable Rust has no SEH, so a bad pointer from the game is not turned into a FAULT. See notes/not-ported/ingame_hook.md.
unsafe fn clear_gamepad(state: *mut XINPUT_STATE) {
    (*state).Gamepad = XINPUT_GAMEPAD::default();
}

unsafe fn hook_xinput(dll: usize, function: usize, user: u32, state: *mut XINPUT_STATE) -> u32 {
    let original = G_XINPUT_ORIGINAL[dll][function].load(Ordering::SeqCst);
    if original.is_null() {
        return ERROR_DEVICE_NOT_CONNECTED;
    }
    let f: XInputGetStateFn = std::mem::transmute(original);
    let result = f(user, state);
    if result == ERROR_SUCCESS && !state.is_null() && state::input_blocked() {
        clear_gamepad(state);
    }
    result
}

macro_rules! xinput_hook {
    ($name:ident, $dll:expr, $fnx:expr) => {
        unsafe extern "system" fn $name(user: u32, state: *mut XINPUT_STATE) -> u32 {
            hook_xinput($dll, $fnx, user, state)
        }
    };
}
xinput_hook!(hook_x0_0, 0, 0);
xinput_hook!(hook_x0_1, 0, 1);
xinput_hook!(hook_x1_0, 1, 0);
xinput_hook!(hook_x1_1, 1, 1);
xinput_hook!(hook_x2_0, 2, 0);
xinput_hook!(hook_x2_1, 2, 1);

const XINPUT_HOOKS: [[XInputGetStateFn; 2]; XINPUT_DLL_COUNT] =
    [[hook_x0_0, hook_x0_1], [hook_x1_0, hook_x1_1], [hook_x2_0, hook_x2_1]];

fn eq_ignore_ascii(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

fn xinput_dll_index(name: &str) -> Option<usize> {
    (0..XINPUT_DLL_COUNT).find(|&i| eq_ignore_ascii(name, XINPUT_DLLS[i]))
}

fn is_our_hook(fn_ptr: *mut c_void) -> bool {
    XINPUT_HOOKS
        .iter()
        .flatten()
        .any(|&hook| hook as usize == fn_ptr as usize)
}

/// Which function an import names: 0 `XInputGetState`, 1 `XInputGetStateEx`, -1 neither. C++ `XInputFunction`.
unsafe fn xinput_function(base: *const u8, name_thunk: u64) -> i32 {
    if name_thunk & IMAGE_ORDINAL_FLAG64 != 0 {
        return if (name_thunk & 0xFFFF) as u16 == GET_STATE_EX_ORDINAL { 1 } else { -1 };
    }
    // IMAGE_IMPORT_BY_NAME: Hint (u16) then the NUL-terminated name.
    let name_ptr = base.add((name_thunk & 0x7FFF_FFFF) as usize + 2);
    let name = c_str(name_ptr);
    if name == b"XInputGetState" {
        return 0;
    }
    if name == b"XInputGetStateEx" {
        return 1;
    }
    -1
}

/// A NUL-terminated byte string at `ptr` as a slice (without the NUL).
unsafe fn c_str<'a>(ptr: *const u8) -> &'a [u8] {
    let mut len = 0;
    while *ptr.add(len) != 0 {
        len += 1;
    }
    std::slice::from_raw_parts(ptr, len)
}

/// The real function for a delay-load slot not yet bound. C++ `Resolve`.
unsafe fn resolve(dll: usize, function: usize) -> *mut c_void {
    let wide = to_wide(XINPUT_DLLS[dll]);
    let module = match GetModuleHandleW(PCWSTR(wide.as_ptr())) {
        Ok(m) => m,
        Err(_) => return std::ptr::null_mut(),
    };
    let proc = if function != 0 {
        GetProcAddress(module, PCSTR(GET_STATE_EX_ORDINAL as usize as *const u8))
    } else {
        GetProcAddress(module, s!("XInputGetState"))
    };
    proc.map_or(std::ptr::null_mut(), |p| p as *const () as *mut c_void)
}

/// Patches one import address table slot; `bound`: false for a delay-load slot that may still hold its stub.
/// Returns 1 when it patched a slot. C++ `PatchXInputSlot`.
unsafe fn patch_xinput_slot(module: HMODULE, slot: *mut *mut c_void, dll: usize, function: usize, bound: bool) -> i32 {
    let current = *slot;
    if is_our_hook(current) {
        return 0;
    }
    let mut original = current;
    if !bound {
        let mut info = MODULEINFO::default();
        let _ = GetModuleInformation(
            GetCurrentProcess(),
            module,
            &mut info,
            std::mem::size_of::<MODULEINFO>() as u32,
        );
        let start = info.lpBaseOfDll as usize;
        let at = current as usize;
        if at >= start && at < start + info.SizeOfImage as usize {
            original = resolve(dll, function); // still the stub
        }
        if original.is_null() {
            return 0; // the DLL is not loaded yet: the next scan tries again
        }
    }
    // Store the original only if not already stored (compare_exchange from null).
    let _ = G_XINPUT_ORIGINAL[dll][function].compare_exchange(
        std::ptr::null_mut(),
        original,
        Ordering::SeqCst,
        Ordering::SeqCst,
    );
    if patch_pointer(slot, XINPUT_HOOKS[dll][function] as *const () as *mut c_void).is_null() {
        0
    } else {
        1
    }
}

unsafe fn patch_module_imports(module: HMODULE) -> i32 {
    let base = module.0 as *const u8;
    if base.is_null() || read_at::<u16>(base, 0) != IMAGE_DOS_SIGNATURE {
        return 0;
    }
    let mut patched = 0;

    let (imports_rva, imports_size) = data_directory(base, IMAGE_DIRECTORY_ENTRY_IMPORT);
    if imports_rva != 0 && imports_size != 0 {
        let mut d = base.add(imports_rva as usize) as *const ImageImportDescriptor;
        while (*d).name != 0 {
            let dll_name = c_str(base.add((*d).name as usize));
            if let Some(dll) = xinput_dll_index(&String::from_utf8_lossy(dll_name)) {
                if (*d).original_first_thunk != 0 && (*d).first_thunk != 0 {
                    let mut names = base.add((*d).original_first_thunk as usize) as *const u64;
                    let mut slots = base.add((*d).first_thunk as usize) as *mut u64;
                    while *names != 0 {
                        let function = xinput_function(base, *names);
                        if function >= 0 {
                            patched += patch_xinput_slot(
                                module,
                                slots as *mut *mut c_void,
                                dll,
                                function as usize,
                                true,
                            );
                        }
                        names = names.add(1);
                        slots = slots.add(1);
                    }
                }
            }
            d = d.add(1);
        }
    }

    let (delay_rva, delay_size) = data_directory(base, IMAGE_DIRECTORY_ENTRY_DELAY_IMPORT);
    if delay_rva != 0 && delay_size != 0 {
        let mut d = base.add(delay_rva as usize) as *const ImgDelayDescr;
        while (*d).rva_dll_name != 0 {
            if (*d).gr_attrs & DLATTR_RVA != 0 {
                let dll_name = c_str(base.add((*d).rva_dll_name as usize));
                if let Some(dll) = xinput_dll_index(&String::from_utf8_lossy(dll_name)) {
                    if (*d).rva_int != 0 && (*d).rva_iat != 0 {
                        let mut names = base.add((*d).rva_int as usize) as *const u64;
                        let mut slots = base.add((*d).rva_iat as usize) as *mut u64;
                        while *names != 0 {
                            let function = xinput_function(base, *names);
                            if function >= 0 {
                                patched += patch_xinput_slot(
                                    module,
                                    slots as *mut *mut c_void,
                                    dll,
                                    function as usize,
                                    false,
                                );
                            }
                            names = names.add(1);
                            slots = slots.add(1);
                        }
                    }
                }
            }
            d = d.add(1);
        }
    }
    patched
}

/// Whether the module is part of Windows (under the Windows folder): its imports are left alone. C++ `IsSystemModule`.
unsafe fn is_system_module(module: HMODULE) -> bool {
    let mut path = [0u16; (MAX_PATH * 2) as usize];
    let length = GetModuleFileNameW(Some(module), &mut path);
    if length == 0 || length >= MAX_PATH * 2 {
        return true;
    }
    let mut windows_dir = [0u16; MAX_PATH as usize];
    let windows_length = GetWindowsDirectoryW(Some(&mut windows_dir));
    if windows_length == 0 || windows_length >= MAX_PATH {
        return false;
    }
    let wl = windows_length as usize;
    let prefix_eq = (0..wl).all(|i| {
        let a = (path[i] as u8 as char).to_ascii_lowercase();
        let b = (windows_dir[i] as u8 as char).to_ascii_lowercase();
        a == b
    });
    prefix_eq && (path[wl] == b'\\' as u16 || path[wl] == 0)
}

unsafe fn patch_xinput_imports() -> i32 {
    let mut modules = vec![HMODULE::default(); 1024];
    let mut needed = 0u32;
    if EnumProcessModules(
        GetCurrentProcess(),
        modules.as_mut_ptr(),
        (modules.len() * std::mem::size_of::<HMODULE>()) as u32,
        &mut needed,
    )
    .is_err()
    {
        return 0;
    }
    let count = (needed as usize / std::mem::size_of::<HMODULE>()).min(modules.len());
    modules.truncate(count);
    let mut patched = 0;
    for module in modules {
        if module == crate::self_hmodule() || is_system_module(module) {
            continue;
        }
        patched += patch_module_imports(module);
    }
    patched
}

// ---- DirectInput8 -----------------------------------------------------------------------------------------------

use windows::core::GUID;

const DIRECTINPUT_VERSION: u32 = 0x0800;
const IID_IDIRECTINPUT8W: GUID = GUID::from_u128(0xBF79_8031_483A_4DA2_AA99_5D64_ED36_9700);
const IID_IDIRECTINPUT8A: GUID = GUID::from_u128(0xBF79_8030_483A_4DA2_AA99_5D64_ED36_9700);
const GUID_SYS_KEYBOARD: GUID = GUID::from_u128(0x6F1D_2B61_D5A0_11CF_BFC7_4445_5354_0000);

const GET_DEVICE_STATE_INDEX: usize = 9;
const GET_DEVICE_DATA_INDEX: usize = 10;
const CREATE_DEVICE_INDEX: usize = 3;
const GET_CAPABILITIES_INDEX: usize = 3;
const RELEASE_INDEX: usize = 2;

type DirectInput8CreateFn =
    unsafe extern "system" fn(*mut c_void, u32, *const GUID, *mut *mut c_void, *mut c_void) -> windows::core::HRESULT;
type CreateDeviceFn =
    unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void, *mut c_void) -> windows::core::HRESULT;
type ReleaseFn = unsafe extern "system" fn(*mut c_void) -> u32;
type GetCapabilitiesFn = unsafe extern "system" fn(*mut c_void, *mut DIDEVCAPS) -> windows::core::HRESULT;
type GetDeviceStateFn = unsafe extern "system" fn(*mut c_void, u32, *mut c_void) -> windows::core::HRESULT;
type GetDeviceDataFn =
    unsafe extern "system" fn(*mut c_void, u32, *mut c_void, *mut u32, u32) -> windows::core::HRESULT;

#[repr(C)]
#[derive(Default)]
struct DIDEVCAPS {
    dw_size: u32,
    dw_flags: u32,
    dw_dev_type: u32,
    dw_axes: u32,
    dw_buttons: u32,
    dw_povs: u32,
    dw_ff_sample_period: u32,
    dw_ff_min_time_resolution: u32,
    dw_firmware_revision: u32,
    dw_hardware_revision: u32,
    dw_ff_driver_version: u32,
}

#[repr(C)]
struct DIJOYSTATE {
    axes: [i32; 8], // lX, lY, lZ, lRx, lRy, lRz, rglSlider[2]
    rgdw_pov: [u32; 4],
    rgb_buttons: [u8; 32],
}
const SIZEOF_DIJOYSTATE: usize = std::mem::size_of::<DIJOYSTATE>(); // 80
const SIZEOF_DIJOYSTATE2: usize = 272;

// DI8 device type low byte (GET_DIDEVICE_TYPE = dwDevType & 0xFF).
const DI8DEVTYPE_JOYSTICK: u32 = 0x14;
const DI8DEVTYPE_GAMEPAD: u32 = 0x15;
const DI8DEVTYPE_DRIVING: u32 = 0x16;
const DI8DEVTYPE_FLIGHT: u32 = 0x17;
const DI8DEVTYPE_1STPERSON: u32 = 0x18;

static G_STATE_W: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static G_DATA_W: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static G_STATE_A: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static G_DATA_A: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static G_DIRECTINPUT_HOOKED: AtomicBool = AtomicBool::new(false);

/// The stick positions each controller last reported unblocked, so a blocked read keeps them resting there.
#[derive(Clone, Copy, Default)]
struct RestingAxes {
    device: usize,
    axes: [i32; 8],
}
static G_AXES: Mutex<([RestingAxes; 8], usize)> = Mutex::new(([RestingAxes { device: 0, axes: [0; 8] }; 8], 0));

fn is_joystick_state(size: u32) -> bool {
    size as usize == SIZEOF_DIJOYSTATE || size as usize == SIZEOF_DIJOYSTATE2
}

unsafe fn remember_axes(device: *mut c_void, state: *const DIJOYSTATE) {
    let mut guard = G_AXES.lock().unwrap();
    let (axes_table, next) = &mut *guard;
    let key = device as usize;
    let mut slot = axes_table.iter_mut().position(|a| a.device == key);
    if slot.is_none() {
        let n = *next;
        *next = (*next + 1) % 8;
        axes_table[n].device = key;
        slot = Some(n);
    }
    axes_table[slot.unwrap()].axes = (*state).axes;
}

/// A controller state with nothing pressed: buttons up, hats centred, sticks where they last rested. C++ `NeutralState`.
unsafe fn neutral_state(device: *mut c_void, size: u32, data: *mut c_void) {
    if !is_joystick_state(size) {
        std::ptr::write_bytes(data as *mut u8, 0, size as usize); // an unknown data format: zeroed
        return;
    }
    let state = data as *mut DIJOYSTATE;
    let mut axes = (*state).axes;
    {
        let guard = G_AXES.lock().unwrap();
        let key = device as usize;
        for a in guard.0.iter() {
            if a.device == key {
                axes = a.axes;
            }
        }
    }
    std::ptr::write_bytes(data as *mut u8, 0, size as usize);
    (*state).axes = axes;
    for pov in (*state).rgdw_pov.iter_mut() {
        *pov = 0xFFFF_FFFF;
    }
}

/// Reads a device vtable's `GetCapabilities` and tells whether the device is a game controller. C++ `IsController`.
unsafe fn is_controller(device: *mut c_void) -> bool {
    let vtable = *(device as *const *mut *mut c_void);
    let get_caps: GetCapabilitiesFn = std::mem::transmute(*vtable.add(GET_CAPABILITIES_INDEX));
    let mut caps = DIDEVCAPS {
        dw_size: std::mem::size_of::<DIDEVCAPS>() as u32,
        ..Default::default()
    };
    if get_caps(device, &mut caps).is_err() {
        return false;
    }
    matches!(
        caps.dw_dev_type & 0xFF,
        DI8DEVTYPE_JOYSTICK | DI8DEVTYPE_GAMEPAD | DI8DEVTYPE_DRIVING | DI8DEVTYPE_FLIGHT | DI8DEVTYPE_1STPERSON
    )
}

unsafe fn after_get_device_state(device: *mut c_void, size: u32, data: *mut c_void) {
    if data.is_null() {
        return;
    }
    if !state::input_blocked() {
        if is_joystick_state(size) {
            remember_axes(device, data as *const DIJOYSTATE);
        }
        return;
    }
    if is_controller(device) {
        neutral_state(device, size, data);
    }
}

unsafe fn after_get_device_data(device: *mut c_void, count: *mut u32) {
    if !count.is_null() && state::input_blocked() && is_controller(device) {
        *count = 0; // read (and so dropped), none returned
    }
}

unsafe extern "system" fn hook_get_device_state_w(
    this: *mut c_void,
    size: u32,
    data: *mut c_void,
) -> windows::core::HRESULT {
    let original: GetDeviceStateFn = std::mem::transmute(G_STATE_W.load(Ordering::SeqCst));
    let hr = original(this, size, data);
    if hr.is_ok() && !state::G_FAULTED.load(Ordering::SeqCst) {
        after_get_device_state(this, size, data);
    }
    hr
}

unsafe extern "system" fn hook_get_device_state_a(
    this: *mut c_void,
    size: u32,
    data: *mut c_void,
) -> windows::core::HRESULT {
    let original: GetDeviceStateFn = std::mem::transmute(G_STATE_A.load(Ordering::SeqCst));
    let hr = original(this, size, data);
    if hr.is_ok() && !state::G_FAULTED.load(Ordering::SeqCst) {
        after_get_device_state(this, size, data);
    }
    hr
}

unsafe extern "system" fn hook_get_device_data_w(
    this: *mut c_void,
    object_size: u32,
    data: *mut c_void,
    count: *mut u32,
    flags: u32,
) -> windows::core::HRESULT {
    let original: GetDeviceDataFn = std::mem::transmute(G_DATA_W.load(Ordering::SeqCst));
    let hr = original(this, object_size, data, count, flags);
    if hr.is_ok() && !state::G_FAULTED.load(Ordering::SeqCst) {
        after_get_device_data(this, count);
    }
    hr
}

unsafe extern "system" fn hook_get_device_data_a(
    this: *mut c_void,
    object_size: u32,
    data: *mut c_void,
    count: *mut u32,
    flags: u32,
) -> windows::core::HRESULT {
    let original: GetDeviceDataFn = std::mem::transmute(G_DATA_A.load(Ordering::SeqCst));
    let hr = original(this, object_size, data, count, flags);
    if hr.is_ok() && !state::G_FAULTED.load(Ordering::SeqCst) {
        after_get_device_data(this, count);
    }
    hr
}

/// Patches one device-vtable slot (stores the original once). C++ `PatchVtable`.
unsafe fn patch_vtable(vtable: *mut *mut c_void, index: usize, hook: *mut c_void, original: &AtomicPtr<c_void>) {
    let slot = vtable.add(index);
    if *slot == hook {
        return;
    }
    original.store(*slot, Ordering::SeqCst);
    patch_pointer(slot, hook);
}

/// The vtable of a dummy system keyboard device (every DirectInput8 device shares its class). C++ `DeviceVtable`.
unsafe fn device_vtable(create: DirectInput8CreateFn, iid: &GUID) -> *mut *mut c_void {
    let mut input: *mut c_void = std::ptr::null_mut();
    if create(crate::self_hinstance().0, DIRECTINPUT_VERSION, iid, &mut input, std::ptr::null_mut()).is_err()
        || input.is_null()
    {
        return std::ptr::null_mut();
    }
    let input_vtable = *(input as *const *mut *mut c_void);
    let create_device: CreateDeviceFn = std::mem::transmute(*input_vtable.add(CREATE_DEVICE_INDEX));
    let release: ReleaseFn = std::mem::transmute(*input_vtable.add(RELEASE_INDEX));
    let mut device: *mut c_void = std::ptr::null_mut();
    let mut vtable: *mut *mut c_void = std::ptr::null_mut();
    if create_device(input, &GUID_SYS_KEYBOARD, &mut device, std::ptr::null_mut()).is_ok() && !device.is_null() {
        vtable = *(device as *const *mut *mut c_void);
        let device_release: ReleaseFn = std::mem::transmute(*vtable.add(RELEASE_INDEX));
        device_release(device);
    }
    release(input);
    vtable
}

/// Hooks DirectInput8 once dinput8.dll is loaded by the game (never loaded by the DLL itself). C++ `HookDirectInput`.
unsafe fn hook_direct_input() {
    if G_DIRECTINPUT_HOOKED.load(Ordering::SeqCst) {
        return;
    }
    let dinput = match GetModuleHandleW(windows::core::w!("dinput8.dll")) {
        Ok(m) => m,
        Err(_) => return,
    };
    let create_proc = match GetProcAddress(dinput, s!("DirectInput8Create")) {
        Some(p) => p,
        None => return,
    };
    let create: DirectInput8CreateFn = std::mem::transmute(create_proc);
    G_DIRECTINPUT_HOOKED.store(true, Ordering::SeqCst);
    let w = device_vtable(create, &IID_IDIRECTINPUT8W);
    if !w.is_null() {
        patch_vtable(w, GET_DEVICE_STATE_INDEX, hook_get_device_state_w as *const () as *mut c_void, &G_STATE_W);
        patch_vtable(w, GET_DEVICE_DATA_INDEX, hook_get_device_data_w as *const () as *mut c_void, &G_DATA_W);
    }
    let a = device_vtable(create, &IID_IDIRECTINPUT8A);
    if !a.is_null() {
        patch_vtable(a, GET_DEVICE_STATE_INDEX, hook_get_device_state_a as *const () as *mut c_void, &G_STATE_A);
        patch_vtable(a, GET_DEVICE_DATA_INDEX, hook_get_device_data_a as *const () as *mut c_void, &G_DATA_A);
    }
    state::log("info", "DirectInput8 controller reads hooked");
}

static G_INSTALL: Mutex<()> = Mutex::new(());
static G_XINPUT_SLOTS: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

/// Installs the input hooks; safe to call again (new modules). C++ `InstallInputHooks`.
pub fn install_input_hooks() {
    let _lock = G_INSTALL.lock().unwrap();
    // SAFETY: module enumeration and vtable patching on the process's own modules.
    unsafe {
        let patched = patch_xinput_imports();
        if patched != 0 {
            G_XINPUT_SLOTS.fetch_add(patched, Ordering::SeqCst);
            state::log("info", &format!("XInput imports hooked: {patched}"));
        }
        hook_direct_input();
    }
}

/// What the input hooks cover, for the log. C++ `InputHookSummary`.
pub fn input_hook_summary() -> String {
    let _lock = G_INSTALL.lock().unwrap();
    format!(
        "XInput import slots: {}, DirectInput8: {}",
        G_XINPUT_SLOTS.load(Ordering::SeqCst),
        if G_DIRECTINPUT_HOOKED.load(Ordering::SeqCst) { "yes" } else { "no" }
    )
}

// ---- helpers ----------------------------------------------------------------------------------------------------

fn to_wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}
