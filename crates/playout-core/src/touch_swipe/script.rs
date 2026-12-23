//! The touch watcher's PowerShell script (docs/home-overlay.md, "Touch swipe"): C# compiled with Add-Type that watches
//! touches on a touchscreen and reports the ones that start in the left half of a monitor, so a swipe from the left
//! opens the in-game overlay. It has two sources:
//!
//! 1. Raw input (the main one): a hidden message-only window registered for HID touch screens (usage page 0x0D, usage
//!    0x04) with RIDEV_INPUTSINK gets a WM_INPUT for every touch report whichever program has the focus, and whether or
//!    not that program handles touch itself (SDL games register for WM_TOUCH / WM_POINTER, which stops Windows from
//!    turning their touches into mouse input). It also sees touches that start right at the screen edge, which Windows
//!    keeps for its own edge swipe. Reports are read with hid.dll's preparsed data: each finger is a link collection
//!    with X (page 1, 0x30), Y (0x31), contact id (page 0x0D, 0x51) and tip switch (0x42); the contact count (0x54)
//!    says how many fingers a frame has, which may span several reports ("hybrid" mode: later reports have a count of
//!    0). One stroke is followed: the first finger that goes down while no other is touching. A second finger cancels
//!    it (a two-finger touch is not a swipe), and nothing new starts until every finger has lifted. The touchscreen's
//!    monitor comes from GetPointerDevices (its device handle is the raw input handle), and its rotation from
//!    EnumDisplaySettings, so the reported points are in the monitor's visible orientation.
//! 2. A low-level mouse hook (WH_MOUSE_LL, the fallback for touchscreens that raw input cannot read): Windows turns a
//!    touch over a program that does not handle touch into mouse input marked as touch (dwExtraInfo & 0xFFFFFF80 ==
//!    0xFF515780; a pen has 0xFF515700), in screen pixels. Its callback only copies events to a queue (a slow hook lags
//!    the mouse, and Windows drops a hook that is too slow). Once raw input has reported a touch on a monitor, the hook
//!    is ignored there, and a raw touch going down cancels a hook stroke in progress, so one finger is never reported
//!    twice.
//!
//! Both only look; no input is swallowed or changed. One writer thread turns the queued events into lines. A stroke
//! starts only over the foreground program (the window under the finger belongs to the foreground window's process),
//! never over PlayOut's own windows: raw input sees touches over every program on every screen, and the overlay opens
//! over the foreground program. A touch the digitizer flags as a palm (confidence 0x0D/0x47 off) never starts a stroke.
//! When the hook cannot be installed, raw input runs alone.
//!
//! Output lines:
//!   `{"ready":true,"touch":<bool>}` first; with no touchscreen nothing is registered and the script only waits.
//!   `{"info":"<text>"}` what the raw input source found (devices, their monitors), for the log.
//!   `d <x> <y> <width> <height> <ms> <r|m>` a touch went down within the left half of its monitor (pixels from the
//!     monitor's top-left corner as the user sees it, the monitor's size, a millisecond clock, the source: raw input or
//!     mouse hook),
//!   `m <x> <y> <ms>` it moved (at most one line per 15 ms; the last position before the finger lifts is always sent),
//!   `u <ms>` it lifted (or was cancelled).
//! Touches starting anywhere else write nothing. At most one stroke is reported at a time.
//!
//! The C# is kept verbatim from the TypeScript original: it is Windows PowerShell that compiles and runs it.

// NOT-PORTED: the watcher stays C#: powershell.exe compiles it with Add-Type and runs it as its own process (see
// notes/not-ported/core_touch_swipe_1.md).
/// The touch watcher's C# source (see the module comment).
pub const TOUCH_SWIPE_CS: &str = r#"
using System;
using System.Collections.Concurrent;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;

public static class PlayOutTouchSwipe {
  [StructLayout(LayoutKind.Sequential)] struct POINT { public int X, Y; }
  [StructLayout(LayoutKind.Sequential)] struct RECT { public int L, T, R, B; }
  [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)] struct MONITORINFOEX {
    public int Size; public RECT Monitor, Work; public uint Flags;
    [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 32)] public string Device;
  }
  [StructLayout(LayoutKind.Sequential)] struct MSG { public IntPtr Hwnd; public uint Message; public IntPtr W, L; public uint Time; public POINT Pt; }
  [StructLayout(LayoutKind.Sequential)] struct RAWINPUTDEVICE { public ushort UsagePage, Usage; public uint Flags; public IntPtr Target; }
  [StructLayout(LayoutKind.Sequential)] struct RAWINPUTDEVICELIST { public IntPtr Device; public uint Type; }
  [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)] struct POINTER_DEVICE_INFO {
    public uint DisplayOrientation; public IntPtr Device; public int Type; public IntPtr Monitor;
    public uint StartingCursorId; public ushort MaxActiveContacts;
    [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 520)] public string Product;
  }
  delegate IntPtr WndProc(IntPtr hwnd, uint msg, IntPtr w, IntPtr l);
  [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)] struct WNDCLASSEX {
    public uint Size, Style; public WndProc Proc; public int ClsExtra, WndExtra;
    public IntPtr Instance, Icon, Cursor, Background; public string MenuName, ClassName; public IntPtr IconSmall;
  }
  delegate IntPtr HookProc(int code, IntPtr w, IntPtr l);
  delegate bool MonitorEnumProc(IntPtr monitor, IntPtr dc, IntPtr rect, IntPtr data);

  [DllImport("user32.dll", SetLastError = true)] static extern IntPtr SetWindowsHookEx(int id, HookProc fn, IntPtr mod, uint thread);
  [DllImport("user32.dll")] static extern IntPtr CallNextHookEx(IntPtr hook, int code, IntPtr w, IntPtr l);
  [DllImport("user32.dll")] static extern int GetMessage(out MSG msg, IntPtr hwnd, uint min, uint max);
  [DllImport("user32.dll")] static extern IntPtr DispatchMessage(ref MSG msg);
  [DllImport("user32.dll")] static extern int GetSystemMetrics(int index);
  [DllImport("user32.dll")] static extern bool SetProcessDpiAwarenessContext(IntPtr value);
  [DllImport("user32.dll")] static extern IntPtr MonitorFromPoint(POINT pt, uint flags);
  [DllImport("user32.dll", EntryPoint = "GetMonitorInfoW", CharSet = CharSet.Unicode)] static extern bool GetMonitorInfo(IntPtr monitor, ref MONITORINFOEX info);
  [DllImport("user32.dll")] static extern bool EnumDisplayMonitors(IntPtr dc, IntPtr clip, MonitorEnumProc fn, IntPtr data);
  [DllImport("user32.dll", EntryPoint = "EnumDisplaySettingsW", CharSet = CharSet.Unicode)] static extern bool EnumDisplaySettings(string device, int mode, byte[] devmode);
  [DllImport("user32.dll", EntryPoint = "RegisterClassExW", CharSet = CharSet.Unicode, SetLastError = true)] static extern ushort RegisterClassEx(ref WNDCLASSEX cls);
  [DllImport("user32.dll", EntryPoint = "CreateWindowExW", CharSet = CharSet.Unicode, SetLastError = true)] static extern IntPtr CreateWindowEx(int exStyle, string cls, string name, int style, int x, int y, int w, int h, IntPtr parent, IntPtr menu, IntPtr instance, IntPtr param);
  [DllImport("user32.dll", EntryPoint = "DefWindowProcW")] static extern IntPtr DefWindowProc(IntPtr hwnd, uint msg, IntPtr w, IntPtr l);
  [DllImport("user32.dll", SetLastError = true)] static extern bool RegisterRawInputDevices(RAWINPUTDEVICE[] devices, uint count, uint size);
  [DllImport("user32.dll")] static extern uint GetRawInputData(IntPtr input, uint command, byte[] data, ref uint size, uint headerSize);
  [DllImport("user32.dll", EntryPoint = "GetRawInputDeviceInfoW")] static extern uint GetRawInputDeviceInfo(IntPtr device, uint command, IntPtr data, ref uint size);
  [DllImport("user32.dll", EntryPoint = "GetRawInputDeviceInfoW", CharSet = CharSet.Unicode)] static extern uint GetRawInputDeviceName(IntPtr device, uint command, StringBuilder data, ref uint size);
  [DllImport("user32.dll")] static extern uint GetRawInputDeviceList([Out] RAWINPUTDEVICELIST[] list, ref uint count, uint size);
  [DllImport("user32.dll")] static extern bool GetPointerDevices(ref uint count, [Out] POINTER_DEVICE_INFO[] devices);
  [DllImport("user32.dll")] static extern bool GetPointerDeviceRects(IntPtr device, out RECT deviceRect, out RECT displayRect);
  [DllImport("kernel32.dll")] static extern IntPtr GetModuleHandle(string name);
  [DllImport("user32.dll")] static extern IntPtr GetForegroundWindow();
  [DllImport("user32.dll")] static extern IntPtr WindowFromPoint(POINT pt);
  [DllImport("user32.dll")] static extern IntPtr GetAncestor(IntPtr hwnd, uint flags);
  [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr hwnd, out uint pid);
  [DllImport("hid.dll")] static extern int HidP_GetCaps(IntPtr preparsed, byte[] caps);
  [DllImport("hid.dll")] static extern int HidP_GetValueCaps(int type, byte[] caps, ref ushort length, IntPtr preparsed);
  [DllImport("hid.dll")] static extern int HidP_GetButtonCaps(int type, byte[] caps, ref ushort length, IntPtr preparsed);
  [DllImport("hid.dll")] static extern int HidP_GetUsageValue(int type, ushort page, ushort collection, ushort usage, out uint value, IntPtr preparsed, byte[] report, uint length);
  [DllImport("hid.dll")] static extern int HidP_GetUsages(int type, ushort page, ushort collection, ushort[] usages, ref uint length, IntPtr preparsed, byte[] report, uint length2);

  const int HIDP_OK = 0x00110000;
  const uint RIDI_PREPARSEDDATA = 0x20000005, RIDI_DEVICENAME = 0x20000007, RIDI_DEVICEINFO = 0x2000000b;
  const int DOWN = 0x201, MOVE = 0x200, UP = 0x202;

  // Src 0: mouse hook (X/Y in screen pixels); Src 1: raw input (X/Y from the monitor's corner, L/T that corner on
  // the screen, W/H the monitor's size).
  struct Ev { public int Src, Msg, X, Y, L, T, W, H; public long Mon, Ms; }
  static readonly ConcurrentQueue<Ev> queue = new ConcurrentQueue<Ev>();
  static readonly AutoResetEvent signal = new AutoResetEvent(false);
  static readonly System.Diagnostics.Stopwatch clock = System.Diagnostics.Stopwatch.StartNew();
  static readonly object writeLock = new object();
  static HookProc keep;
  static WndProc keepWnd;
  // PlayOut's own process: touches over its windows never start a swipe.
  static uint ownPid;
  // Set once the raw input thread has registered (rawOk) or given up.
  static readonly ManualResetEvent rawSettled = new ManualResetEvent(false);
  static volatile bool rawOk;

  static void Write(string line) { lock (writeLock) { Console.Out.WriteLine(line); Console.Out.Flush(); } }

  static string Json(string s) {
    var b = new StringBuilder("\"");
    foreach (char c in s ?? "") {
      if (c == '"' || c == '\\') b.Append('\\').Append(c);
      else if (c < ' ') b.Append("\\u").Append(((int)c).ToString("x4"));
      else b.Append(c);
    }
    return b.Append('"').ToString();
  }

  static void Info(string text) { Write("{\"info\":" + Json(text) + "}"); }

  static void Enqueue(Ev e) { queue.Enqueue(e); signal.Set(); }

  // A stroke may start only over the program in the foreground (normally the game), never over PlayOut: raw input
  // sees touches over every program on every screen, and the overlay opens over the foreground program. The window
  // under the finger must belong to the foreground window's process, and that must not be PlayOut's.
  static bool OverForeground(int x, int y) {
    IntPtr fg = GetForegroundWindow();
    if (fg == IntPtr.Zero) return false;
    IntPtr at = WindowFromPoint(new POINT { X = x, Y = y });
    if (at == IntPtr.Zero) return false;
    uint fgPid, atPid;
    GetWindowThreadProcessId(fg, out fgPid);
    GetWindowThreadProcessId(GetAncestor(at, 2), out atPid);
    return atPid != 0 && atPid == fgPid && atPid != ownPid;
  }

  // ---- mouse hook ----

  static IntPtr OnMouse(int code, IntPtr w, IntPtr l) {
    if (code >= 0) {
      ulong extra = (ulong)Marshal.ReadIntPtr(l, IntPtr.Size == 8 ? 24 : 20).ToInt64();
      if ((extra & 0xFFFFFF80UL) == 0xFF515780UL) {
        int msg = w.ToInt32();
        if (msg == MOVE || msg == DOWN || msg == UP)
          Enqueue(new Ev { Src = 0, Msg = msg, X = Marshal.ReadInt32(l, 0), Y = Marshal.ReadInt32(l, 4), Ms = clock.ElapsedMilliseconds });
      }
    }
    return CallNextHookEx(IntPtr.Zero, code, w, l);
  }

  // ---- raw input ----

  class Finger { public ushort Lc; public bool HasX, HasY, HasId, HasTip, HasConf; public int XMin, XMax, YMin, YMax; }

  class Dev {
    public IntPtr Handle, Pp;
    public bool HasCount; public ushort CountLc;
    public List<Finger> Fingers = new List<Finger>();
    public byte[] Report = new byte[0];
    // The frame being read: contact id -> native position (0..1 across the digitizer's X and Y).
    public int Remaining;
    public Dictionary<int, double[]> Frame = new Dictionary<int, double[]>();
    // Contacts in the frame that the digitizer says are not a finger (confidence 0x0D/0x47 off: a palm).
    public HashSet<int> Palms = new HashSet<int>();
    // The stroke: the contact followed (-1 none), whether it is reported (its device has a monitor), and whether
    // a second finger came down (nothing starts again until every finger has lifted).
    public int Tracked = -1; public bool Out, Blocked, Unmapped;
    public long Mon; public int Orient, MonL, MonT, MonW, MonH; public string MonName;
  }

  static readonly Dictionary<IntPtr, Dev> devs = new Dictionary<IntPtr, Dev>();
  static readonly ushort[] usages = new ushort[64];
  static byte[] rawBuf = new byte[1024];

  static ushort U16(byte[] b, int o) { return BitConverter.ToUInt16(b, o); }

  static bool HasUsage(byte[] caps, int o, ushort usage) {
    ushort min = U16(caps, o + 56), max = caps[o + 12] != 0 ? U16(caps, o + 58) : min;
    return usage >= min && usage <= max;
  }

  static Finger FingerFor(SortedDictionary<ushort, Finger> fingers, ushort lc) {
    Finger f;
    if (!fingers.TryGetValue(lc, out f)) { f = new Finger { Lc = lc }; fingers[lc] = f; }
    return f;
  }

  // Reads a touch screen's report layout from its preparsed data; null when it has no finger with X and Y.
  static Dev Load(IntPtr handle) {
    uint size = 0;
    GetRawInputDeviceInfo(handle, RIDI_PREPARSEDDATA, IntPtr.Zero, ref size);
    if (size == 0) return null;
    IntPtr pp = Marshal.AllocHGlobal((int)size);
    if (GetRawInputDeviceInfo(handle, RIDI_PREPARSEDDATA, pp, ref size) == uint.MaxValue) { Marshal.FreeHGlobal(pp); return null; }
    var d = new Dev { Handle = handle, Pp = pp };
    var caps = new byte[64];
    if (HidP_GetCaps(pp, caps) != HIDP_OK) { Marshal.FreeHGlobal(pp); return null; }
    var fingers = new SortedDictionary<ushort, Finger>();
    ushort nButtons = U16(caps, 46), nValues = U16(caps, 48);
    var vc = new byte[72 * Math.Max(1, (int)nValues)];
    ushort len = nValues;
    if (nValues > 0 && HidP_GetValueCaps(0, vc, ref len, pp) == HIDP_OK) {
      for (int i = 0; i < len; i++) {
        int o = i * 72;
        ushort page = U16(vc, o), lc = U16(vc, o + 6), bits = U16(vc, o + 18);
        int min = BitConverter.ToInt32(vc, o + 40), max = BitConverter.ToInt32(vc, o + 44);
        // Some descriptors give a 16-bit maximum as a negative number: use the field's full range then.
        if (max <= min) { min = 0; max = bits >= 31 ? int.MaxValue : (1 << bits) - 1; }
        if (page == 0x01 && HasUsage(vc, o, 0x30)) { var f = FingerFor(fingers, lc); f.HasX = true; f.XMin = min; f.XMax = max; }
        if (page == 0x01 && HasUsage(vc, o, 0x31)) { var f = FingerFor(fingers, lc); f.HasY = true; f.YMin = min; f.YMax = max; }
        if (page == 0x0D && HasUsage(vc, o, 0x51)) FingerFor(fingers, lc).HasId = true;
        if (page == 0x0D && HasUsage(vc, o, 0x54)) { d.HasCount = true; d.CountLc = lc; }
      }
    }
    var bc = new byte[72 * Math.Max(1, (int)nButtons)];
    len = nButtons;
    if (nButtons > 0 && HidP_GetButtonCaps(0, bc, ref len, pp) == HIDP_OK) {
      for (int i = 0; i < len; i++) {
        int o = i * 72;
        if (U16(bc, o) == 0x0D && HasUsage(bc, o, 0x42)) FingerFor(fingers, U16(bc, o + 6)).HasTip = true;
        if (U16(bc, o) == 0x0D && HasUsage(bc, o, 0x47)) FingerFor(fingers, U16(bc, o + 6)).HasConf = true;
      }
    }
    foreach (var f in fingers.Values) if (f.HasX && f.HasY) d.Fingers.Add(f);
    if (d.Fingers.Count == 0) { Marshal.FreeHGlobal(pp); return null; }
    return d;
  }

  static int Orientation(string device) {
    var dm = new byte[220];
    BitConverter.GetBytes((ushort)220).CopyTo(dm, 68);
    if (!EnumDisplaySettings(device, -1, dm)) return 0;
    return BitConverter.ToInt32(dm, 84);
  }

  // Finds the touchscreen's monitor (GetPointerDevices: its device handle is the raw input handle), that monitor's
  // size in physical pixels and its rotation. Runs at each stroke start, so a rotated or moved screen is followed.
  static bool Map(Dev d) {
    uint n = 0;
    if (!GetPointerDevices(ref n, null) || n == 0) return false;
    var list = new POINTER_DEVICE_INFO[n];
    if (!GetPointerDevices(ref n, list)) return false;
    for (int i = 0; i < n; i++) {
      if (list[i].Device != d.Handle) continue;
      var mi = new MONITORINFOEX(); mi.Size = Marshal.SizeOf(typeof(MONITORINFOEX));
      if (!GetMonitorInfo(list[i].Monitor, ref mi)) return false;
      d.Mon = list[i].Monitor.ToInt64();
      d.MonL = mi.Monitor.L; d.MonT = mi.Monitor.T;
      d.MonW = mi.Monitor.R - mi.Monitor.L; d.MonH = mi.Monitor.B - mi.Monitor.T;
      d.MonName = mi.Device;
      d.Orient = Orientation(mi.Device);
      return d.MonW > 0 && d.MonH > 0;
    }
    return false;
  }

  static double Norm(uint v, int min, int max) {
    double r = ((double)v - min) / ((double)max - min);
    return r < 0 ? 0 : r > 1 ? 1 : r;
  }

  // A native digitizer position (u across, v down the panel's own landscape axes) to pixels on the monitor as the
  // user sees it. DMDO_90 is Windows' "Portrait": the panel's right edge is the top of the picture.
  static void Emit(Dev d, int msg, double[] p, long ms) {
    if (!d.Out) return;
    var e = new Ev { Src = 1, Msg = msg, L = d.MonL, T = d.MonT, W = d.MonW, H = d.MonH, Mon = d.Mon, Ms = ms };
    if (p != null) {
      double u = p[0], v = p[1], x, y;
      switch (d.Orient) {
        case 1: x = v; y = 1 - u; break;
        case 2: x = 1 - u; y = 1 - v; break;
        case 3: x = 1 - v; y = u; break;
        default: x = u; y = v; break;
      }
      e.X = (int)Math.Round(x * (d.MonW - 1)); e.Y = (int)Math.Round(y * (d.MonH - 1));
    }
    Enqueue(e);
  }

  // A whole frame was read: start, move, end or cancel the stroke. A palm counts as a contact that never starts a
  // stroke, and it cancels the stroke it turns out to be.
  static void EndFrame(Dev d, long ms) {
    int count = d.Frame.Count;
    if (d.Tracked == -1) {
      if (d.Blocked) { if (count == 0) d.Blocked = false; return; }
      if (count == 0) return;
      if (count > 1 || d.Palms.Count > 0) { d.Blocked = true; return; }
      foreach (var kv in d.Frame) {
        d.Tracked = kv.Key;
        bool known = d.MonName != null;
        d.Out = Map(d);
        if (!d.Out && !d.Unmapped) Info("touchscreen " + d.Handle.ToInt64() + " has no monitor: its touches are left to the mouse hook");
        else if (d.Out && !known) Info("touchscreen " + d.Handle.ToInt64() + " is on " + d.MonName + " (" + d.MonW + "x" + d.MonH + ", orientation " + d.Orient + ")");
        d.Unmapped = !d.Out;
        Emit(d, DOWN, kv.Value, ms);
      }
      return;
    }
    double[] p;
    if (count > 1 || d.Palms.Contains(d.Tracked)) { Emit(d, UP, null, ms); d.Tracked = -1; d.Blocked = true; return; }
    if (d.Frame.TryGetValue(d.Tracked, out p)) { Emit(d, MOVE, p, ms); return; }
    Emit(d, UP, null, ms);
    d.Tracked = -1;
    if (count > 0) d.Blocked = true;
  }

  static void OnReport(Dev d, byte[] r, uint len, long ms) {
    uint v;
    if (d.HasCount) {
      if (HidP_GetUsageValue(0, 0x0D, d.CountLc, 0x54, out v, d.Pp, r, len) != HIDP_OK) return;
      if (v > 0) { d.Remaining = (int)v; d.Frame.Clear(); d.Palms.Clear(); }
      else if (d.Remaining <= 0) { d.Frame.Clear(); d.Palms.Clear(); EndFrame(d, ms); return; }
    } else { d.Remaining = d.Fingers.Count; d.Frame.Clear(); d.Palms.Clear(); }
    int n = Math.Min(d.Fingers.Count, d.Remaining);
    for (int i = 0; i < n; i++) {
      Finger f = d.Fingers[i];
      uint x, y, id;
      if (HidP_GetUsageValue(0, 0x01, f.Lc, 0x30, out x, d.Pp, r, len) != HIDP_OK) continue;
      if (HidP_GetUsageValue(0, 0x01, f.Lc, 0x31, out y, d.Pp, r, len) != HIDP_OK) continue;
      int contact = 1000 + i;
      if (f.HasId && HidP_GetUsageValue(0, 0x0D, f.Lc, 0x51, out id, d.Pp, r, len) == HIDP_OK) contact = (int)id;
      bool tip = !f.HasTip, conf = !f.HasConf;
      if (f.HasTip || f.HasConf) {
        uint count = (uint)usages.Length;
        if (HidP_GetUsages(0, 0x0D, f.Lc, usages, ref count, d.Pp, r, len) == HIDP_OK)
          for (int k = 0; k < count; k++) { if (usages[k] == 0x42) tip = true; if (usages[k] == 0x47) conf = true; }
      }
      if (!tip) continue;
      d.Frame[contact] = new double[] { Norm(x, f.XMin, f.XMax), Norm(y, f.YMin, f.YMax) };
      if (!conf) d.Palms.Add(contact);
    }
    d.Remaining -= n;
    if (d.Remaining <= 0) EndFrame(d, ms);
  }

  static void OnInput(IntPtr input) {
    uint size = 0, header = (uint)(8 + 2 * IntPtr.Size);
    GetRawInputData(input, 0x10000003, null, ref size, header);
    if (size == 0) return;
    if (rawBuf.Length < size) rawBuf = new byte[size * 2];
    if (GetRawInputData(input, 0x10000003, rawBuf, ref size, header) == uint.MaxValue) return;
    if (BitConverter.ToInt32(rawBuf, 0) != 2) return;
    IntPtr handle = IntPtr.Size == 8 ? new IntPtr(BitConverter.ToInt64(rawBuf, 8)) : new IntPtr(BitConverter.ToInt32(rawBuf, 8));
    Dev d;
    if (!devs.TryGetValue(handle, out d)) {
      d = Load(handle);
      devs[handle] = d;
      if (d == null) Info("touchscreen " + handle.ToInt64() + " has no readable finger reports: its touches are left to the mouse hook");
      else Info("touchscreen " + handle.ToInt64() + ": " + d.Fingers.Count + " finger(s) per report, contact count " + (d.HasCount ? "yes" : "no"));
    }
    if (d == null) return;
    uint each = BitConverter.ToUInt32(rawBuf, (int)header), count = BitConverter.ToUInt32(rawBuf, (int)header + 4);
    if (each == 0 || header + 8 + (ulong)each * count > size) return;
    if (d.Report.Length != each) d.Report = new byte[each];
    long ms = clock.ElapsedMilliseconds;
    for (uint i = 0; i < count; i++) {
      Buffer.BlockCopy(rawBuf, (int)(header + 8 + i * each), d.Report, 0, (int)each);
      OnReport(d, d.Report, each, ms);
    }
  }

  static IntPtr OnWindow(IntPtr hwnd, uint msg, IntPtr w, IntPtr l) {
    try {
      if (msg == 0xFF) OnInput(l);
      else if (msg == 0xFE && w.ToInt64() == 2) {
        Dev d;
        if (devs.TryGetValue(l, out d)) { devs.Remove(l); if (d != null) { if (d.Tracked != -1) Emit(d, UP, null, clock.ElapsedMilliseconds); Marshal.FreeHGlobal(d.Pp); } }
      }
    } catch (Exception) { }
    return DefWindowProc(hwnd, msg, w, l);
  }

  static void RawThread() {
    try {
      keepWnd = OnWindow;
      var cls = new WNDCLASSEX();
      cls.Size = (uint)Marshal.SizeOf(typeof(WNDCLASSEX));
      cls.Proc = keepWnd;
      cls.Instance = GetModuleHandle(null);
      cls.ClassName = "PlayOutTouchRaw" + System.Diagnostics.Process.GetCurrentProcess().Id;
      if (RegisterClassEx(ref cls) == 0) { Info("raw input unavailable: RegisterClassEx " + Marshal.GetLastWin32Error()); return; }
      // HWND_MESSAGE: a message-only window, never shown and never in the way.
      IntPtr hwnd = CreateWindowEx(0, cls.ClassName, "", 0, 0, 0, 0, 0, new IntPtr(-3), IntPtr.Zero, cls.Instance, IntPtr.Zero);
      if (hwnd == IntPtr.Zero) { Info("raw input unavailable: CreateWindowEx " + Marshal.GetLastWin32Error()); return; }
      // Touch screens, in the background too (RIDEV_INPUTSINK), with arrival/removal notices (RIDEV_DEVNOTIFY).
      var rid = new RAWINPUTDEVICE[] { new RAWINPUTDEVICE { UsagePage = 0x0D, Usage = 0x04, Flags = 0x100 | 0x2000, Target = hwnd } };
      if (!RegisterRawInputDevices(rid, 1, (uint)Marshal.SizeOf(typeof(RAWINPUTDEVICE)))) { Info("raw input unavailable: RegisterRawInputDevices " + Marshal.GetLastWin32Error()); return; }
      Info("raw touch input registered");
      rawOk = true;
      rawSettled.Set();
      MSG m;
      while (GetMessage(out m, IntPtr.Zero, 0, 0) > 0) DispatchMessage(ref m);
    } catch (Exception e) { Info("raw input failed: " + e.Message); }
    finally { rawOk = false; rawSettled.Set(); }
  }

  // ---- lines ----

  // Turns the queued events into lines. A hook stroke runs from its first event to the lift (or a second without
  // events, in case the lift was missed); a raw stroke from its down to its up (or a second without events).
  static void Writer() {
    bool mActive = false, mWanted = false, mUnsent = false;
    int mLeft = 0, mTop = 0, mX = 0, mY = 0;
    long mLast = 0, mSent = 0;
    bool rActive = false, rWanted = false, rUnsent = false;
    int rX = 0, rY = 0;
    long rLast = 0, rSent = 0;
    // Monitors raw input has reported a touch on: the hook is not needed there.
    var rawMonitors = new HashSet<long>();
    while (true) {
      signal.WaitOne(250);
      Ev e;
      while (queue.TryDequeue(out e)) {
        if (e.Src == 1) {
          if (e.Msg == DOWN) {
            rawMonitors.Add(e.Mon);
            if (rActive && rWanted) Write("u " + rLast);
            // The same finger through the hook, if it got there first.
            if (mActive && mWanted) { Write("u " + e.Ms); mWanted = false; }
            rActive = true; rUnsent = false;
            rWanted = e.X * 2 <= e.W && OverForeground(e.L + e.X, e.T + e.Y);
            if (rWanted) { Write("d " + e.X + " " + e.Y + " " + e.W + " " + e.H + " " + e.Ms + " r"); rSent = e.Ms; }
          } else if (rActive && rWanted) {
            if (e.Msg == MOVE) {
              rX = e.X; rY = e.Y;
              if (e.Ms - rSent >= 15) { Write("m " + rX + " " + rY + " " + e.Ms); rSent = e.Ms; rUnsent = false; }
              else rUnsent = true;
            } else {
              if (rUnsent) Write("m " + rX + " " + rY + " " + e.Ms);
              Write("u " + e.Ms);
            }
          }
          if (e.Msg == UP) rActive = false;
          rLast = e.Ms;
          continue;
        }
        if (mActive && e.Ms - mLast > 1000) {
          if (mWanted) Write("u " + mLast);
          mActive = false;
        }
        if (!mActive) {
          mActive = true; mUnsent = false;
          var info = new MONITORINFOEX(); info.Size = Marshal.SizeOf(typeof(MONITORINFOEX));
          IntPtr mon = MonitorFromPoint(new POINT { X = e.X, Y = e.Y }, 2);
          mWanted = GetMonitorInfo(mon, ref info);
          int width = info.Monitor.R - info.Monitor.L, height = info.Monitor.B - info.Monitor.T;
          mLeft = info.Monitor.L; mTop = info.Monitor.T;
          mWanted = mWanted && width > 0 && height > 0 && (e.X - mLeft) * 2 <= width && !rActive && !rawMonitors.Contains(mon.ToInt64()) && OverForeground(e.X, e.Y);
          if (mWanted) { Write("d " + (e.X - mLeft) + " " + (e.Y - mTop) + " " + width + " " + height + " " + e.Ms + " m"); mSent = e.Ms; }
        } else if (mWanted) {
          mX = e.X - mLeft; mY = e.Y - mTop;
          if (e.Msg == UP || e.Ms - mSent >= 15) { Write("m " + mX + " " + mY + " " + e.Ms); mSent = e.Ms; mUnsent = false; }
          else mUnsent = true;
        }
        mLast = e.Ms;
        if (e.Msg == UP) {
          if (mWanted) { if (mUnsent) Write("m " + mX + " " + mY + " " + e.Ms); Write("u " + e.Ms); }
          mActive = false;
        }
      }
      long now = clock.ElapsedMilliseconds;
      if (mActive && now - mLast > 1000) {
        if (mWanted) Write("u " + mLast);
        mActive = false;
      }
      if (rActive && now - rLast > 1000) {
        if (rWanted) Write("u " + rLast);
        rActive = false;
      }
    }
  }

  public static void Run(int playOutPid) {
    ownPid = (uint)playOutPid;
    // The parent closing stdin (quitting, crashing) ends this process instead of leaving the hook in place.
    var watch = new Thread(() => { while (Console.In.ReadLine() != null) { } Environment.Exit(0); });
    watch.IsBackground = true;
    watch.Start();
    // SM_DIGITIZER: NID_INTEGRATED_TOUCH (1) or NID_EXTERNAL_TOUCH (2), and NID_READY (0x80).
    int digitizer = GetSystemMetrics(94);
    bool touch = (digitizer & 0x3) != 0 && (digitizer & 0x80) != 0;
    Write("{\"ready\":true,\"touch\":" + (touch ? "true" : "false") + "}");
    if (!touch) { Thread.Sleep(Timeout.Infinite); return; }
    // Per-monitor aware, so the hook's points and the monitor rectangles are both physical pixels.
    try { SetProcessDpiAwarenessContext(new IntPtr(-4)); } catch (Exception) { }
    var writer = new Thread(Writer);
    writer.IsBackground = true;
    writer.Start();
    var raw = new Thread(RawThread);
    raw.IsBackground = true;
    raw.Start();
    keep = OnMouse;
    IntPtr hook = SetWindowsHookEx(14, keep, GetModuleHandle(null), 0);
    if (hook == IntPtr.Zero) {
      int error = Marshal.GetLastWin32Error();
      // Raw input does not need the hook: keep running on it alone, and fail only when neither source works.
      rawSettled.WaitOne(10000);
      if (!rawOk) throw new Exception("SetWindowsHookEx failed: " + error + ", and raw input is unavailable");
      Info("mouse hook unavailable (SetWindowsHookEx " + error + "): raw input only");
      raw.Join();
      return;
    }
    // A low-level hook is called on the thread that set it, through its message loop.
    MSG m;
    while (GetMessage(out m, IntPtr.Zero, 0, 0) > 0) { }
  }

  static string Rect(RECT r) { return "[" + r.L + "," + r.T + "," + r.R + "," + r.B + "]"; }

  // A read-only report of what Run would find (touch screens, their report layout, their pointer device and monitor),
  // as JSON. Registers nothing and installs no hook; for checking the script on a machine.
  public static string SelfCheck() {
    try { SetProcessDpiAwarenessContext(new IntPtr(-4)); } catch (Exception) { }
    var b = new StringBuilder("{\"digitizer\":" + GetSystemMetrics(94));
    uint fgPid; GetWindowThreadProcessId(GetForegroundWindow(), out fgPid);
    b.Append(",\"foregroundPid\":" + fgPid);
    b.Append(",\"rawTouchScreens\":[");
    uint n = 0, entry = (uint)Marshal.SizeOf(typeof(RAWINPUTDEVICELIST));
    GetRawInputDeviceList(null, ref n, entry);
    var list = new RAWINPUTDEVICELIST[n];
    if (n > 0) GetRawInputDeviceList(list, ref n, entry);
    bool first = true;
    for (int i = 0; i < n; i++) {
      if (list[i].Type != 2) continue;
      IntPtr h = list[i].Device;
      var info = new byte[32]; BitConverter.GetBytes(32).CopyTo(info, 0);
      uint size = 32;
      var pinned = GCHandle.Alloc(info, GCHandleType.Pinned);
      try { GetRawInputDeviceInfo(h, RIDI_DEVICEINFO, pinned.AddrOfPinnedObject(), ref size); } finally { pinned.Free(); }
      ushort page = U16(info, 20), usage = U16(info, 22);
      if (page != 0x0D) continue;
      uint chars = 0; GetRawInputDeviceName(h, RIDI_DEVICENAME, null, ref chars);
      var name = new StringBuilder((int)chars + 1); GetRawInputDeviceName(h, RIDI_DEVICENAME, name, ref chars);
      if (!first) b.Append(','); first = false;
      b.Append("{\"handle\":" + h.ToInt64() + ",\"usage\":" + usage + ",\"name\":" + Json(name.ToString()));
      if (usage == 0x04) {
        Dev d = Load(h);
        if (d == null) b.Append(",\"readable\":false");
        else {
          b.Append(",\"readable\":true,\"contactCount\":" + (d.HasCount ? "true" : "false") + ",\"fingers\":[");
          for (int k = 0; k < d.Fingers.Count; k++) {
            Finger f = d.Fingers[k];
            if (k > 0) b.Append(',');
            b.Append("{\"lc\":" + f.Lc + ",\"id\":" + (f.HasId ? "true" : "false") + ",\"tip\":" + (f.HasTip ? "true" : "false") + ",\"confidence\":" + (f.HasConf ? "true" : "false") +",\"x\":[" + f.XMin + "," + f.XMax + "],\"y\":[" + f.YMin + "," + f.YMax + "]}");
          }
          b.Append("]");
          bool mapped = Map(d);
          b.Append(",\"mapped\":" + (mapped ? "true" : "false"));
          if (mapped) b.Append(",\"monitor\":" + d.Mon + ",\"monitorName\":" + Json(d.MonName) + ",\"size\":[" + d.MonW + "," + d.MonH + "],\"orientation\":" + d.Orient);
          Marshal.FreeHGlobal(d.Pp);
        }
      }
      b.Append("}");
    }
    b.Append("],\"pointerDevices\":[");
    uint pn = 0;
    if (GetPointerDevices(ref pn, null) && pn > 0) {
      var pl = new POINTER_DEVICE_INFO[pn];
      if (GetPointerDevices(ref pn, pl)) {
        for (int i = 0; i < pn; i++) {
          RECT dr, sr;
          bool rects = GetPointerDeviceRects(pl[i].Device, out dr, out sr);
          if (i > 0) b.Append(',');
          b.Append("{\"device\":" + pl[i].Device.ToInt64() + ",\"type\":" + pl[i].Type + ",\"monitor\":" + pl[i].Monitor.ToInt64() + ",\"displayOrientation\":" + pl[i].DisplayOrientation + ",\"contacts\":" + pl[i].MaxActiveContacts + ",\"product\":" + Json(pl[i].Product));
          if (rects) b.Append(",\"deviceRect\":" + Rect(dr) + ",\"displayRect\":" + Rect(sr));
          b.Append("}");
        }
      }
    }
    b.Append("],\"monitors\":[");
    var mons = new List<string>();
    EnumDisplayMonitors(IntPtr.Zero, IntPtr.Zero, (mon, dc, r, data) => {
      var mi = new MONITORINFOEX(); mi.Size = Marshal.SizeOf(typeof(MONITORINFOEX));
      if (GetMonitorInfo(mon, ref mi)) {
        var dm = new byte[220]; BitConverter.GetBytes((ushort)220).CopyTo(dm, 68);
        bool ok = EnumDisplaySettings(mi.Device, -1, dm);
        mons.Add("{\"monitor\":" + mon.ToInt64() + ",\"name\":" + Json(mi.Device) + ",\"rect\":" + Rect(mi.Monitor) + ",\"primary\":" + ((mi.Flags & 1) != 0 ? "true" : "false") +
          (ok ? ",\"orientation\":" + BitConverter.ToInt32(dm, 84) + ",\"mode\":[" + BitConverter.ToInt32(dm, 172) + "," + BitConverter.ToInt32(dm, 176) + "]" : "") + "}");
      }
      return true;
    }, IntPtr.Zero);
    b.Append(string.Join(",", mons.ToArray()));
    b.Append("]}");
    return b.ToString();
  }
}
"#;

/// `Number.MAX_SAFE_INTEGER`.
const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

/// The whole script, written to `powershell.exe -Command -` (a blank line ends the here-string; see
/// native_host/pad_script.rs). `play_out_pid` is PlayOut's own process (its windows belong to the main process),
/// this one when `None`: touches over them are ignored. A pid that cannot be one becomes 0.
pub fn touch_swipe_script(play_out_pid: Option<i64>) -> String {
    let play_out_pid = play_out_pid.unwrap_or_else(|| i64::from(std::process::id()));
    let pid = if (1..=MAX_SAFE_INTEGER).contains(&play_out_pid) {
        play_out_pid
    } else {
        0
    };
    [
        "$ErrorActionPreference = 'Stop'".to_string(),
        format!("Add-Type -TypeDefinition @'\n{TOUCH_SWIPE_CS}\n'@"),
        String::new(),
        format!("[PlayOutTouchSwipe]::Run({pid})"),
        String::new(),
    ]
    .join("\n")
}
