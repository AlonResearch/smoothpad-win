// smoothpad-win (v0) - Zero-driver native Windows scroll & gesture smoother for legacy-mouse Bluetooth touchpads.
// Pure Rust (zero external crates), 64-bit Windows.
//
// Design goals:
//   - Laptop Precision Touchpad (fractional wheel deltas): 100% untouched passthrough.
//   - Regular mouse wheel (Raw Input device != TARGET, +-120, fast spin +-240; fallback >=480):
//     100% untouched native passthrough.
//   - TARGET touchpad (VID_1234 & PID_5678, BT Classic or BLE):
//       * Exact reference-calibrated scroll tuning:
//         scale_y=0.20, scale_x=0.16, accel_pow=1.80, max_event=2500, max_buf=14000,
//         omega=9.0 (latches to eff_omega=2.1 when |rem| >= 350), follow=24.0, max_vel=20000,
//         tick_ms=8 (fixed dt=0.008).
//       * Raw Input Keyboard (RIDEV_INPUTSINK, UsagePage=0x01 Usage=0x06) alongside Mouse on the
//         existing HWND_MESSAGE window distinguishes real (non-TARGET) keyboard Ctrl from TARGET COL01
//         fake pinch Ctrl with zero WH_KEYBOARD_LL overhead.
//       * Real (non-TARGET) keyboard Ctrl + TARGET vertical wheel: always zooms immediately
//         (un-inverted -delta, capped +-120), even while coasting or with --no-pinch.
//       * TARGET COL01 Ctrl only: allows intentional pinch from rest (un-inverted -delta, capped
//         +-120); blocks fake mid-scroll (<800 ms), mid-coast (y/x active), horizontal HWHEEL,
//         runaway (|delta| > 240), or --no-pinch glitches by routing them as normal TARGET scroll.
//       * Worker pauses scroll emission during transient Ctrl pulses (up to 400 ms cap) so Chrome
//         never zooms on a coasting tick while TARGET LCtrl is down, preserving full scroll inertia.
//   - High-res timer (timeBeginPeriod(1)) is RAII-guarded and ONLY active while draining a scroll.
//   - Hook path NEVER calls println!, SendInput(), or blocking I/O; --log uses a non-blocking
//     bounded queue drained on a dedicated logger thread with panic-free writes.
//   - Worker-liveness guard guarantees TARGET events fall back to passthrough if worker ever stops.
//   - Silent Ctrl+Alt+B toggles FORCE-TARGET mode (NO Beep() / audio cues).
//   - Clean Ctrl+C shutdown via SetConsoleCtrlHandler.

#![allow(non_snake_case, non_camel_case_types, dead_code)]

use std::collections::VecDeque;
use std::env;
use std::ffi::c_void;
use std::fs;
use std::io::{self, Write};
use std::mem;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

// --- Win32 primitive types ---
type BOOL = i32;
type UINT = u32;
type DWORD = u32;
type WORD = u16;
type USHORT = u16;
type ULONG = u32;
type LONG = i32;
type WPARAM = usize;
type LPARAM = isize;
type LRESULT = isize;
type HHOOK = *mut c_void;
type HMODULE = *mut c_void;
type HWND = *mut c_void;
type HANDLE = *mut c_void;

// --- Win32 constants ---
const WH_MOUSE_LL: i32 = 14;
const WM_INPUT: UINT = 0x00FF;
const WM_MOUSEWHEEL: usize = 0x020A;
const WM_MOUSEHWHEEL: usize = 0x020E;
const WM_HOTKEY: UINT = 0x0312;
const WM_QUIT: UINT = 0x0012;

const INPUT_MOUSE: DWORD = 0;
const MOUSEEVENTF_WHEEL: DWORD = 0x0800;
const MOUSEEVENTF_HWHEEL: DWORD = 0x1000;
const LLMHF_INJECTED: DWORD = 0x0000_0001;

const RID_INPUT: UINT = 0x1000_0003;
const RIDI_DEVICENAME: UINT = 0x2000_0007;
const RIDEV_INPUTSINK: DWORD = 0x0000_0100;
const RIM_TYPEMOUSE: DWORD = 0;
const RIM_TYPEKEYBOARD: DWORD = 1;

const RI_KEY_BREAK: USHORT = 0x0001;
const RI_KEY_E0: USHORT = 0x0002;

const VK_CONTROL: i32 = 0x11;
const VK_LCONTROL: USHORT = 0xA2;
const VK_RCONTROL: USHORT = 0xA3;
const MOD_ALT: UINT = 0x0001;
const MOD_CONTROL: UINT = 0x0002;
const MOD_NOREPEAT: UINT = 0x4000;
const VK_B: UINT = 0x42;
const HOTKEY_TOGGLE_ID: i32 = 1;

const CTRL_C_EVENT: DWORD = 0;
const CTRL_BREAK_EVENT: DWORD = 1;
const CTRL_CLOSE_EVENT: DWORD = 2;
const CTRL_SHUTDOWN_EVENT: DWORD = 6;
const ERROR_ALREADY_EXISTS: DWORD = 183;

const HWND_MESSAGE: HWND = -3isize as HWND;
const MAGIC_TAG: usize = 0x5A00_AE01;

const DEV_OTHER: u8 = 0;
const DEV_TARGET: u8 = 1;

const CTRL_BIT_LEFT: u8 = 0x01;
const CTRL_BIT_RIGHT: u8 = 0x02;

const TARGET_PINCH_COOLDOWN_MS: u64 = 800;
const CTRL_PAUSE_CAP_MS: u64 = 400;

const LOG_QUEUE_CAP: usize = 512;

// --- Win32 #[repr(C)] structs (x64) ---
#[repr(C)]
struct POINT {
    x: i32,
    y: i32,
}

#[repr(C)]
struct MSLLHOOKSTRUCT {
    pt: POINT,
    mouseData: DWORD,
    flags: DWORD,
    time: DWORD,
    dwExtraInfo: usize,
}

#[repr(C)]
struct MOUSEINPUT {
    dx: LONG,
    dy: LONG,
    mouseData: i32,
    dwFlags: DWORD,
    time: DWORD,
    dwExtraInfo: usize,
}

#[repr(C)]
struct INPUT {
    r#type: DWORD,
    mi: MOUSEINPUT,
}

#[repr(C)]
struct MSG {
    hwnd: HWND,
    message: UINT,
    wParam: WPARAM,
    lParam: LPARAM,
    time: DWORD,
    pt: POINT,
}

#[repr(C)]
struct RAWINPUTDEVICE {
    usUsagePage: USHORT,
    usUsage: USHORT,
    dwFlags: DWORD,
    hwndTarget: HWND,
}

#[repr(C)]
struct RAWINPUTHEADER {
    dwType: DWORD,
    dwSize: DWORD,
    hDevice: HANDLE,
    wParam: WPARAM,
}

// Win32 RAWMOUSE (24 bytes on x64): 2-byte pad between usFlags and union { ulButtons; { usButtonFlags, usButtonData } }.
#[repr(C)]
#[derive(Clone, Copy)]
struct RAWMOUSE {
    usFlags: USHORT,
    _pad: USHORT,
    usButtonFlags: USHORT,
    usButtonData: USHORT,
    ulRawButtons: ULONG,
    lLastX: LONG,
    lLastY: LONG,
    ulExtraInformation: ULONG,
}

// Win32 RAWKEYBOARD (16 bytes on x64).
#[repr(C)]
#[derive(Clone, Copy)]
struct RAWKEYBOARD {
    MakeCode: USHORT,
    Flags: USHORT,
    Reserved: USHORT,
    VKey: USHORT,
    Message: UINT,
    ExtraInformation: ULONG,
}

#[repr(C)]
union RawInputPayload {
    mouse: RAWMOUSE,
    keyboard: RAWKEYBOARD,
    _pad: [u8; 40],
}

#[repr(C, align(8))]
struct RawInputBuf {
    header: RAWINPUTHEADER,
    data: RawInputPayload, // total 64 bytes >= RAWINPUTHEADER(24) + RAWMOUSE(24) / RAWKEYBOARD(16)
}

type WndProc = unsafe extern "system" fn(HWND, UINT, WPARAM, LPARAM) -> LRESULT;
type LowLevelMouseProc = unsafe extern "system" fn(i32, WPARAM, LPARAM) -> LRESULT;
type HandlerRoutine = unsafe extern "system" fn(DWORD) -> BOOL;

#[repr(C)]
struct WNDCLASSW {
    style: UINT,
    lpfnWndProc: WndProc,
    cbClsExtra: i32,
    cbWndExtra: i32,
    hInstance: HMODULE,
    hIcon: *mut c_void,
    hCursor: *mut c_void,
    hbrBackground: *mut c_void,
    lpszMenuName: *const u16,
    lpszClassName: *const u16,
}

#[link(name = "user32")]
extern "system" {
    fn SetWindowsHookExW(idHook: i32, lpfn: LowLevelMouseProc, hMod: HMODULE, dwThreadId: DWORD) -> HHOOK;
    fn UnhookWindowsHookEx(hhk: HHOOK) -> BOOL;
    fn CallNextHookEx(hhk: HHOOK, nCode: i32, wParam: WPARAM, lParam: LPARAM) -> LRESULT;
    fn GetMessageW(lpMsg: *mut MSG, hWnd: HWND, wMsgFilterMin: UINT, wMsgFilterMax: UINT) -> BOOL;
    fn TranslateMessage(lpMsg: *const MSG) -> BOOL;
    fn DispatchMessageW(lpMsg: *const MSG) -> LRESULT;
    fn DefWindowProcW(hWnd: HWND, Msg: UINT, wParam: WPARAM, lParam: LPARAM) -> LRESULT;
    fn PostThreadMessageW(idThread: DWORD, Msg: UINT, wParam: WPARAM, lParam: LPARAM) -> BOOL;
    fn RegisterClassW(lpWndClass: *const WNDCLASSW) -> u16;
    fn CreateWindowExW(
        dwExStyle: DWORD,
        lpClassName: *const u16,
        lpWindowName: *const u16,
        dwStyle: DWORD,
        x: i32,
        y: i32,
        nWidth: i32,
        nHeight: i32,
        hWndParent: HWND,
        hMenu: *mut c_void,
        hInstance: HMODULE,
        lpParam: *mut c_void,
    ) -> HWND;
    fn DestroyWindow(hWnd: HWND) -> BOOL;
    fn RegisterRawInputDevices(pRawInputDevices: *const RAWINPUTDEVICE, uiNumDevices: UINT, cbSize: UINT) -> BOOL;
    fn GetRawInputData(
        hRawInput: HANDLE,
        uiCommand: UINT,
        pData: *mut c_void,
        pcbSize: *mut UINT,
        cbSizeHeader: UINT,
    ) -> UINT;
    fn GetRawInputDeviceInfoW(hDevice: HANDLE, uiCommand: UINT, pData: *mut c_void, pcbSize: *mut UINT) -> UINT;
    fn SendInput(cInputs: UINT, pInputs: *const INPUT, cbSize: i32) -> UINT;
    fn GetAsyncKeyState(vKey: i32) -> i16;
    fn RegisterHotKey(hWnd: HWND, id: i32, fsModifiers: UINT, vk: UINT) -> BOOL;
    fn UnregisterHotKey(hWnd: HWND, id: i32) -> BOOL;
}

#[link(name = "kernel32")]
extern "system" {
    fn GetModuleHandleW(lpModuleName: *const u16) -> HMODULE;
    fn GetLastError() -> DWORD;
    fn GetCurrentThreadId() -> DWORD;
    fn SetConsoleCtrlHandler(handler: Option<HandlerRoutine>, add: BOOL) -> BOOL;
    fn CreateMutexW(lpMutexAttributes: *mut c_void, bInitialOwner: BOOL, lpName: *const u16) -> HANDLE;
    fn CloseHandle(hObject: HANDLE) -> BOOL;
}

#[link(name = "winmm")]
extern "system" {
    fn timeBeginPeriod(uPeriod: UINT) -> UINT;
    fn timeEndPeriod(uPeriod: UINT) -> UINT;
}

// --- Panic-free stdout/stderr helpers ---
fn write_stdout_line(s: &str) {
    let mut out = io::stdout().lock();
    let _ = out.write_all(s.as_bytes());
    let _ = out.write_all(b"\n");
    let _ = out.flush();
}

fn write_stderr_line(s: &str) {
    let mut err = io::stderr().lock();
    let _ = err.write_all(s.as_bytes());
    let _ = err.write_all(b"\n");
    let _ = err.flush();
}

// --- RAII guards ---
struct HighResTimerGuard(bool);

impl HighResTimerGuard {
    fn acquire() -> Self {
        unsafe {
            timeBeginPeriod(1);
        }
        Self(true)
    }
}

impl Drop for HighResTimerGuard {
    fn drop(&mut self) {
        if self.0 {
            self.0 = false;
            unsafe {
                timeEndPeriod(1);
            }
        }
    }
}

struct WorkerAliveGuard(Arc<AtomicBool>);

impl WorkerAliveGuard {
    fn new(flag: Arc<AtomicBool>) -> Self {
        flag.store(true, Ordering::Release);
        Self(flag)
    }
}

impl Drop for WorkerAliveGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

// --- Configuration & shaping math (100% preserved reference-calibrated v5 tuning) ---
#[derive(Clone, Copy)]
struct ScrollConfig {
    scale_y: f64,
    scale_x: f64,
    accel_pow: f64,
    max_event: f64,
    max_buf: f64,
    omega: f64,
    follow: f64,
    max_vel: f64,
    tick_ms: u64,
    tune_remote: bool,
    invert_remote: bool,
    disable_pinch: bool,
    log: bool,
}

impl ScrollConfig {
    fn default_with_flags(tune_remote: bool, invert_remote: bool, log: bool) -> Self {
        Self {
            scale_y: 0.20,     // slow 120 -> 24.0u (~20 px in Chrome)
            scale_x: 0.16,     // slow 120 -> 19.2u (~16 px in Chrome)
            accel_pow: 1.80,   // calibrated 1:1 to reference touchpad fast flick (~2,780 px)
            max_event: 2500.0, // lets full fast flick packets through without clipping
            max_buf: 14000.0,  // multi-page reference-matched inertia headroom
            omega: 9.0,        // crisp slow-scroll decay; latches to 2.1 on fast flicks (~2.6s coast)
            follow: 24.0,      // smooth launch ramp bridging ~25 ms BT HID packets
            max_vel: 20000.0,  // matches reference touchpad fast peak headroom
            tick_ms: 8,        // ~125 Hz emission cadence
            tune_remote,
            invert_remote,
            disable_pinch: false,
            log,
        }
    }
}

fn shape_TARGET_delta(delta: i32, is_vert: bool, invert: bool, cfg: &ScrollConfig) -> f64 {
    if delta == 0 {
        return 0.0;
    }
    let n = (delta.abs() as f64) / 120.0;
    let base_scale = if is_vert { cfg.scale_y } else { cfg.scale_x };
    let mag = (n.powf(cfg.accel_pow) * 120.0 * base_scale).min(cfg.max_event);
    let mut sign = if delta >= 0 { 1.0 } else { -1.0 };
    if invert {
        sign = -sign;
    }
    mag * sign
}

// --- Target Device Filter (edit these two substrings for your hardware; run --log to discover yours) ---
// Match is case-insensitive against the Windows Raw Input device path (VID/PID work for both BT Classic and BLE).
// Example placeholder values below will NOT match real hardware until you replace them.
const TARGET_MATCH_A: &str = "1234";
const TARGET_MATCH_B: &str = "5678";
fn is_TARGET_device_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.contains(TARGET_MATCH_A) && lower.contains(TARGET_MATCH_B)
}

// --- Pure Ctrl-source tracking & anti-zoom decision logic ---
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CtrlSource {
    None,
    RealKeyboard,
    TARGETOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WheelAction {
    Scroll,
    Zoom(i32), // un-inverted wheel delta to emit
    PassThrough(&'static str),
}

fn ctrl_vkey_bit(vkey: USHORT, flags: USHORT) -> u8 {
    if vkey == VK_LCONTROL {
        CTRL_BIT_LEFT
    } else if vkey == VK_RCONTROL {
        CTRL_BIT_RIGHT
    } else if vkey == VK_CONTROL as USHORT {
        if (flags & RI_KEY_E0) != 0 {
            CTRL_BIT_RIGHT
        } else {
            CTRL_BIT_LEFT
        }
    } else {
        0
    }
}

fn update_ctrl_masks(
    real_ctrl_mask: u8,
    TARGET_ctrl_down: bool,
    is_TARGET_dev: bool,
    vkey: USHORT,
    flags: USHORT,
) -> (u8, bool) {
    let bit = ctrl_vkey_bit(vkey, flags);
    if bit == 0 {
        return (real_ctrl_mask, TARGET_ctrl_down);
    }
    let is_up = (flags & RI_KEY_BREAK) != 0;
    if is_TARGET_dev {
        (real_ctrl_mask, !is_up)
    } else if is_up {
        (real_ctrl_mask & !bit, TARGET_ctrl_down)
    } else {
        (real_ctrl_mask | bit, TARGET_ctrl_down)
    }
}

fn resolve_ctrl_source(async_ctrl_down: bool, real_ctrl_mask: u8) -> CtrlSource {
    if !async_ctrl_down {
        CtrlSource::None
    } else if real_ctrl_mask != 0 {
        CtrlSource::RealKeyboard
    } else {
        // Either TARGET COL01 sent LCtrl DOWN (recorded in TARGET_ctrl_down), or WH_MOUSE_LL raced
        // slightly ahead of WM_INPUT for a same-millisecond TARGET LCtrl+Wheel packet.
        // Real laptop Ctrl is held well before scrolling, so real_ctrl_mask is already non-zero.
        CtrlSource::TARGETOnly
    }
}

fn decide_TARGET_wheel_action(
    delta: i32,
    is_vert: bool,
    is_injected: bool,
    ctrl: CtrlSource,
    coasting: bool,
    recently_scrolling: bool,
    disable_pinch: bool,
) -> WheelAction {
    match ctrl {
        CtrlSource::None => WheelAction::Scroll,
        CtrlSource::RealKeyboard => {
            if is_vert && !is_injected {
                WheelAction::Zoom(-delta.clamp(-120, 120))
            } else {
                WheelAction::PassThrough("real-ctrl-pass")
            }
        }
        CtrlSource::TARGETOnly => {
            if is_injected {
                return WheelAction::PassThrough("ctrl-pass");
            }
            let allow_pinch = !disable_pinch
                && is_vert
                && !coasting
                && !recently_scrolling
                && delta.abs() <= 240;
            if allow_pinch {
                WheelAction::Zoom(-delta.clamp(-120, 120))
            } else {
                // Spurious mid-scroll / mid-coast / horizontal / runaway / --no-pinch glitch:
                // route as normal TARGET scroll so inertia is preserved and Chrome never zooms.
                WheelAction::Scroll
            }
        }
    }
}

// --- Smooth inertia axis state (100% preserved) ---
#[derive(Default, Clone, Copy, Debug)]
struct AxisState {
    rem: f64,
    vel: f64,
    acc: f64,
    is_flick: bool,
}

impl AxisState {
    fn clear(&mut self) {
        self.rem = 0.0;
        self.vel = 0.0;
        self.acc = 0.0;
        self.is_flick = false;
    }

    fn push(&mut self, scaled: f64, max_buf: f64) {
        if !scaled.is_finite() || scaled == 0.0 {
            return;
        }
        // Crisp reset on direction reversal (also if residual acc is opposite sign).
        let cur = self.rem + self.acc;
        if (cur > 0.0 && scaled < 0.0) || (cur < 0.0 && scaled > 0.0) {
            self.clear();
        }
        self.rem = (self.rem + scaled).clamp(-max_buf, max_buf);
        // Latch into low-damped Precision Touchpad glide once a flick builds momentum.
        if self.rem.abs() >= 350.0 {
            self.is_flick = true;
        }
    }

    fn is_active(&self) -> bool {
        self.rem.abs() >= 0.5 || (self.rem + self.acc).abs() >= 0.5
    }

    fn step(&mut self, dt_raw: f64, omega: f64, follow: f64, max_vel: f64) -> i32 {
        if !self.rem.is_finite() || !self.vel.is_finite() || !self.acc.is_finite() {
            self.clear();
            return 0;
        }
        if !self.is_active() {
            self.clear();
            return 0;
        }
        // Final sub-unit settle: flush remaining exact rounded integer so total emitted == target.
        if self.rem.abs() < 0.5 {
            let flush = (self.rem + self.acc).round() as i32;
            self.clear();
            return flush;
        }

        let dt = dt_raw.clamp(0.001, 0.025);
        // Latched PTP glide: slow nudges stay crisp (omega=9.0); fast flicks keep omega=2.1
        // all the way down to zero so the tail coasts gently for ~2.4-2.7s like reference Precision Touchpad.
        let eff_omega = if self.is_flick { 2.1 } else { omega };
        let target_vel = (self.rem * eff_omega).clamp(-max_vel, max_vel);
        let k = 1.0 - (-follow * dt).exp();
        self.vel += (target_vel - self.vel) * k;

        let mut delta = self.vel * dt;
        if delta * self.rem <= 0.0 {
            delta = 0.0;
        } else if delta.abs() > self.rem.abs() {
            delta = self.rem;
            self.vel = 0.0;
        }

        self.rem -= delta;
        self.acc += delta;
        let out = self.acc.trunc() as i32;
        self.acc -= out as f64;

        // If nothing remains (>= 0.5u), settle immediately instead of spinning an extra idle tick.
        if self.rem.abs() < 0.5 && (self.rem + self.acc).abs() < 0.5 {
            self.clear();
        }
        out
    }
}

// --- Pure worker tick step (shared by live worker and deterministic tests/replayer) ---
#[derive(Default, Clone, Copy, Debug)]
struct WorkerTickResult {
    send_z: i32,
    send_y: i32,
    send_x: i32,
    keep_going: bool,
}

fn step_worker_axes(
    y: &mut AxisState,
    x: &mut AxisState,
    zoom_y: &mut i32,
    ctrl_held: bool,
    ctrl_paused_ms: &mut u64,
    cfg: &ScrollConfig,
) -> WorkerTickResult {
    let dt = (cfg.tick_ms as f64) / 1000.0;
    let sz = *zoom_y;
    *zoom_y = 0;

    let (sy, sx) = if ctrl_held && sz != 0 {
        // Intentional zoom arrived while Ctrl is held: cancel any stale scroll inertia.
        y.clear();
        x.clear();
        *ctrl_paused_ms = 0;
        (0, 0)
    } else if ctrl_held {
        // Pause scroll emission while transient TARGET LCtrl pulse (~60-90 ms) is down so Chrome
        // never zooms on a coasting tick AND we preserve full scroll inertia!
        // Cap pause duration so holding laptop Ctrl never pins timeBeginPeriod(1) forever.
        *ctrl_paused_ms = ctrl_paused_ms.saturating_add(cfg.tick_ms);
        if *ctrl_paused_ms > CTRL_PAUSE_CAP_MS {
            y.clear();
            x.clear();
            *ctrl_paused_ms = 0;
        }
        (0, 0)
    } else {
        *ctrl_paused_ms = 0;
        (
            y.step(dt, cfg.omega, cfg.follow, cfg.max_vel),
            x.step(dt, cfg.omega, cfg.follow, cfg.max_vel),
        )
    };

    let keep_going = *zoom_y != 0 || y.is_active() || x.is_active();
    WorkerTickResult {
        send_z: sz,
        send_y: sy,
        send_x: sx,
        keep_going,
    }
}

// --- Shared worker state ---
struct SharedState {
    y: AxisState,
    x: AxisState,
    zoom_y: i32,
    stop: bool,
}

// --- Non-blocking diagnostic log queue (never blocks or panics in WH_MOUSE_LL) ---
enum LogEntry {
    RawPath { hdev: usize, name: String, is_TARGET: bool, is_kbd: bool },
    RawSwitch { is_TARGET: bool },
    RawKbdCtrl { is_TARGET: bool, is_down: bool, vkey: USHORT },
    Pass { is_vert: bool, raw: i32, is_TARGET_dev: bool, injected: bool, reason: &'static str },
    Wheel { is_vert: bool, raw: i32, shaped: f64, is_TARGET_dev: bool, injected: bool, ctrl_suppressed: bool },
    Zoom { raw: i32, unflipped: i32, real_ctrl: bool },
    Emit { is_vert: bool, amount: i32, sent: u32, is_zoom: bool },
    EmitErr { is_vert: bool, amount: i32, err: u32, is_zoom: bool },
    ForceToggle { on: bool },
    Note(&'static str),
}

struct LogQueue {
    buf: VecDeque<LogEntry>,
    dropped: u64,
    stop: bool,
}

struct Logger {
    inner: Arc<(Mutex<LogQueue>, Condvar)>,
}

impl Logger {
    fn new() -> Self {
        Self {
            inner: Arc::new((
                Mutex::new(LogQueue {
                    buf: VecDeque::with_capacity(LOG_QUEUE_CAP),
                    dropped: 0,
                    stop: false,
                }),
                Condvar::new(),
            )),
        }
    }

    // Never blocks: uses try_lock() so WH_MOUSE_LL / wnd_proc can never stall on logging.
    fn push_nonblocking(&self, entry: LogEntry) {
        let (lock, cvar) = &*self.inner;
        if let Ok(mut q) = lock.try_lock() {
            if q.buf.len() < LOG_QUEUE_CAP {
                q.buf.push_back(entry);
                cvar.notify_one();
            } else {
                q.dropped = q.dropped.saturating_add(1);
            }
        }
    }

    fn push_blocking(&self, entry: LogEntry) {
        let (lock, cvar) = &*self.inner;
        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
        if q.buf.len() < LOG_QUEUE_CAP {
            q.buf.push_back(entry);
            cvar.notify_one();
        } else {
            q.dropped = q.dropped.saturating_add(1);
        }
    }

    fn spawn_drain_thread(&self) -> thread::JoinHandle<()> {
        let inner = Arc::clone(&self.inner);
        thread::spawn(move || {
            let (lock, cvar) = &*inner;
            let mut local = VecDeque::with_capacity(64);
            loop {
                let (dropped, should_stop) = {
                    let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
                    while q.buf.is_empty() && !q.stop {
                        q = cvar.wait(q).unwrap_or_else(|e| e.into_inner());
                    }
                    mem::swap(&mut local, &mut q.buf);
                    let d = q.dropped;
                    q.dropped = 0;
                    (d, q.stop)
                };

                for item in local.drain(..) {
                    format_and_write_log(item);
                }
                if dropped > 0 {
                    write_stdout_line(&format!("[LOG  ] dropped {} entries (queue full)", dropped));
                }
                if should_stop {
                    break;
                }
            }
        })
    }

    fn stop(&self) {
        let (lock, cvar) = &*self.inner;
        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
        q.stop = true;
        cvar.notify_all();
    }
}

fn format_and_write_log(entry: LogEntry) {
    let line = match entry {
        LogEntry::RawPath { hdev, name, is_TARGET, is_kbd } => format!(
            "[RAW  ] new {} hdev=0x{:X} path={} -> {}",
            if is_kbd { "KBD" } else { "MSE" },
            hdev,
            name,
            if is_TARGET { "TARGET" } else { "OTHER" }
        ),
        LogEntry::RawSwitch { is_TARGET } => format!(
            "[RAW  ] active device -> {}",
            if is_TARGET { "TARGET" } else { "OTHER" }
        ),
        LogEntry::RawKbdCtrl { is_TARGET, is_down, vkey } => format!(
            "[KBD  ] {} Ctrl {} (vk=0x{:02X})",
            if is_TARGET { "TARGET-COL01" } else { "REAL-KBD" },
            if is_down { "DOWN" } else { "UP" },
            vkey
        ),
        LogEntry::Pass { is_vert, raw, is_TARGET_dev, injected, reason } => format!(
            "[PASS ] {} raw={} dev={} inj={} ({})",
            if is_vert { "V" } else { "H" },
            raw,
            if is_TARGET_dev { "TARGET" } else { "OTHER" },
            injected,
            reason
        ),
        LogEntry::Wheel { is_vert, raw, shaped, is_TARGET_dev, injected, ctrl_suppressed } => format!(
            "[WHEEL] {} raw={} shaped={:.1} dev={} inj={}{}",
            if is_vert { "V" } else { "H" },
            raw,
            shaped,
            if is_TARGET_dev { "TARGET" } else { "OTHER" },
            injected,
            if ctrl_suppressed { " (ctrl-glitch->scroll)" } else { "" }
        ),
        LogEntry::Zoom { raw, unflipped, real_ctrl } => format!(
            "[ZOOM ] V raw={} unflipped={} src={}",
            raw,
            unflipped,
            if real_ctrl { "REAL-CTRL" } else { "TARGET-PINCH" }
        ),
        LogEntry::Emit { is_vert, amount, sent, is_zoom } => format!(
            "[EMIT ] {}{} amount={} sent={}",
            if is_vert { "V" } else { "H" },
            if is_zoom { "(Z)" } else { "   " },
            amount,
            sent
        ),
        LogEntry::EmitErr { is_vert, amount, err, is_zoom } => format!(
            "[EMIT-ERR] {}{} amount={} SendInput=0 GetLastError={}",
            if is_vert { "V" } else { "H" },
            if is_zoom { "(Z)" } else { "   " },
            amount,
            err
        ),
        LogEntry::ForceToggle { on } => format!(
            "[MODE ] FORCE-TARGET -> {}",
            if on { "ON" } else { "OFF" }
        ),
        LogEntry::Note(msg) => format!("[INFO ] {}", msg),
    };
    write_stdout_line(&line);
}

// --- Global context shared with Win32 callbacks ---
struct GlobalCtx {
    shared: Arc<(Mutex<SharedState>, Condvar)>,
    worker_alive: Arc<AtomicBool>,
    cfg: ScrollConfig,
    force_TARGET: AtomicBool,
    last_hw_dev: AtomicU8,
    real_ctrl_mask: AtomicU8,
    TARGET_ctrl_down: AtomicBool,
    start_time: Instant,
    last_scroll_ms: AtomicU64,
    dev_cache: Mutex<Vec<(usize, u8)>>,
    logger: Option<Arc<Logger>>,
}

static mut GLOBAL_CTX: *const GlobalCtx = ptr::null();
static MAIN_THREAD_ID: AtomicU32 = AtomicU32::new(0);
static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

unsafe extern "system" fn ctrl_handler(ctrl_type: DWORD) -> BOOL {
    match ctrl_type {
        CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT | CTRL_SHUTDOWN_EVENT => {
            STOP_REQUESTED.store(true, Ordering::SeqCst);
            let tid = MAIN_THREAD_ID.load(Ordering::Acquire);
            if tid != 0 {
                PostThreadMessageW(tid, WM_QUIT, 0, 0);
            }
            1
        }
        _ => 0,
    }
}

fn classify_device(hdev: HANDLE) -> (u8, Option<String>) {
    let mut size: UINT = 0;
    unsafe {
        GetRawInputDeviceInfoW(hdev, RIDI_DEVICENAME, ptr::null_mut(), &mut size);
        if size == 0 || size > 1024 {
            return (DEV_OTHER, None);
        }
        let mut buf = vec![0u16; size as usize + 1];
        let got = GetRawInputDeviceInfoW(
            hdev,
            RIDI_DEVICENAME,
            buf.as_mut_ptr() as *mut c_void,
            &mut size,
        );
        if got == 0 || got == UINT::MAX {
            return (DEV_OTHER, None);
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let name = String::from_utf16_lossy(&buf[..end]);
        let kind = if is_TARGET_device_path(&name) { DEV_TARGET } else { DEV_OTHER };
        (kind, Some(name))
    }
}

fn lookup_or_classify_device(ctx: &GlobalCtx, hdev: HANDLE, is_kbd: bool) -> u8 {
    let hdev_val = hdev as usize;
    let mut cache = ctx.dev_cache.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&(_, k)) = cache.iter().find(|&&(h, _)| h == hdev_val) {
        k
    } else {
        let (k, name_opt) = classify_device(hdev);
        cache.push((hdev_val, k));
        if let Some(ref logger) = ctx.logger {
            logger.push_nonblocking(LogEntry::RawPath {
                hdev: hdev_val,
                name: name_opt.unwrap_or_else(|| "<unknown>".to_string()),
                is_TARGET: k == DEV_TARGET,
                is_kbd,
            });
        }
        k
    }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: UINT, wParam: WPARAM, lParam: LPARAM) -> LRESULT {
    if msg == WM_INPUT {
        let ctx_ptr = GLOBAL_CTX;
        if !ctx_ptr.is_null() {
            let mut raw: RawInputBuf = mem::zeroed();
            let mut size = mem::size_of::<RawInputBuf>() as UINT;
            let got = GetRawInputData(
                lParam as HANDLE,
                RID_INPUT,
                (&mut raw as *mut RawInputBuf) as *mut c_void,
                &mut size,
                mem::size_of::<RAWINPUTHEADER>() as UINT,
            );
            let hdr_sz = mem::size_of::<RAWINPUTHEADER>() as UINT;
            if got != UINT::MAX && got >= hdr_sz && !raw.header.hDevice.is_null() {
                let ctx = &*ctx_ptr;
                if raw.header.dwType == RIM_TYPEMOUSE {
                    let kind = lookup_or_classify_device(ctx, raw.header.hDevice, false);
                    let prev = ctx.last_hw_dev.swap(kind, Ordering::Relaxed);
                    if prev != kind {
                        if let Some(ref logger) = ctx.logger {
                            logger.push_nonblocking(LogEntry::RawSwitch {
                                is_TARGET: kind == DEV_TARGET,
                            });
                        }
                    }
                } else if raw.header.dwType == RIM_TYPEKEYBOARD
                    && got >= hdr_sz + mem::size_of::<RAWKEYBOARD>() as UINT
                {
                    let kbd = raw.data.keyboard;
                    let bit = ctrl_vkey_bit(kbd.VKey, kbd.Flags);
                    // Ultra-fast path: ignore all non-Ctrl keys without touching dev_cache.
                    if bit != 0 {
                        let kind = lookup_or_classify_device(ctx, raw.header.hDevice, true);
                        let is_TARGET = kind == DEV_TARGET;
                        let is_up = (kbd.Flags & RI_KEY_BREAK) != 0;
                        if is_TARGET {
                            ctx.TARGET_ctrl_down.store(!is_up, Ordering::Relaxed);
                        } else if is_up {
                            ctx.real_ctrl_mask.fetch_and(!bit, Ordering::Relaxed);
                        } else {
                            ctx.real_ctrl_mask.fetch_or(bit, Ordering::Relaxed);
                        }
                        if let Some(ref logger) = ctx.logger {
                            logger.push_nonblocking(LogEntry::RawKbdCtrl {
                                is_TARGET,
                                is_down: !is_up,
                                vkey: kbd.VKey,
                            });
                        }
                    }
                }
            }
        }
    }
    DefWindowProcW(hwnd, msg, wParam, lParam)
}

unsafe extern "system" fn mouse_proc(nCode: i32, wParam: WPARAM, lParam: LPARAM) -> LRESULT {
    // Ultra-fast path: never touch WM_MOUSEMOVE, clicks, etc.
    if nCode < 0 || (wParam != WM_MOUSEWHEEL && wParam != WM_MOUSEHWHEEL) {
        return CallNextHookEx(ptr::null_mut(), nCode, wParam, lParam);
    }

    let info = &*(lParam as *const MSLLHOOKSTRUCT);
    if info.dwExtraInfo == MAGIC_TAG {
        return CallNextHookEx(ptr::null_mut(), nCode, wParam, lParam);
    }

    let delta = ((info.mouseData >> 16) as u16) as i16 as i32;
    let abs_d = delta.abs();

    // Leave Laptop Precision Touchpad fractional deltas 100% untouched.
    if abs_d < 120 || abs_d % 120 != 0 {
        return CallNextHookEx(ptr::null_mut(), nCode, wParam, lParam);
    }

    let ctx_ptr = GLOBAL_CTX;
    if ctx_ptr.is_null() {
        return CallNextHookEx(ptr::null_mut(), nCode, wParam, lParam);
    }
    let ctx = &*ctx_ptr;

    // Safety fallback: never swallow hardware scroll if worker thread is not running.
    if !ctx.worker_alive.load(Ordering::Acquire) {
        return CallNextHookEx(ptr::null_mut(), nCode, wParam, lParam);
    }

    let is_vert = wParam == WM_MOUSEWHEEL;
    let is_injected = (info.flags & LLMHF_INJECTED) != 0;
    let forced = ctx.force_TARGET.load(Ordering::Relaxed);

    let use_TARGET = if is_injected {
        ctx.cfg.tune_remote || ctx.cfg.invert_remote || forced
    } else if forced {
        true
    } else if abs_d >= 480 {
        // Fast regular mouse spins can hit +-240; >=480 is unambiguously TARGET.
        ctx.last_hw_dev.store(DEV_TARGET, Ordering::Relaxed);
        true
    } else {
        ctx.last_hw_dev.load(Ordering::Relaxed) == DEV_TARGET
    };

    if !use_TARGET {
        if let Some(ref logger) = ctx.logger {
            logger.push_nonblocking(LogEntry::Pass {
                is_vert,
                raw: delta,
                is_TARGET_dev: ctx.last_hw_dev.load(Ordering::Relaxed) == DEV_TARGET,
                injected: is_injected,
                reason: if is_injected { "injected" } else { "other-dev" },
            });
        }
        return CallNextHookEx(ptr::null_mut(), nCode, wParam, lParam);
    }

    // Distinguish real (non-TARGET) keyboard Ctrl vs TARGET COL01 Ctrl, with self-healing if async Ctrl is up.
    let async_ctrl = (GetAsyncKeyState(VK_CONTROL) as u16 & 0x8000) != 0;
    if !async_ctrl {
        ctx.real_ctrl_mask.store(0, Ordering::Relaxed);
        ctx.TARGET_ctrl_down.store(false, Ordering::Relaxed);
    }
    let ctrl_src = resolve_ctrl_source(async_ctrl, ctx.real_ctrl_mask.load(Ordering::Relaxed));

    let now_ms = ctx.start_time.elapsed().as_millis() as u64;
    let last_ms = ctx.last_scroll_ms.load(Ordering::Relaxed);
    let recently_scrolling = last_ms != 0 && now_ms.saturating_sub(last_ms) < TARGET_PINCH_COOLDOWN_MS;

    let (lock, cvar) = &*ctx.shared;
    let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
    let coasting = st.y.is_active() || st.x.is_active();

    let action = decide_TARGET_wheel_action(
        delta,
        is_vert,
        is_injected,
        ctrl_src,
        coasting,
        recently_scrolling,
        ctx.cfg.disable_pinch,
    );

    match action {
        WheelAction::Zoom(unflipped) => {
            if let Some(ref logger) = ctx.logger {
                logger.push_nonblocking(LogEntry::Zoom {
                    raw: delta,
                    unflipped,
                    real_ctrl: ctrl_src == CtrlSource::RealKeyboard,
                });
            }
            st.zoom_y = st.zoom_y.saturating_add(unflipped);
            cvar.notify_one();
            1
        }
        WheelAction::Scroll => {
            ctx.last_scroll_ms.store(now_ms, Ordering::Relaxed);
            let invert = is_injected && ctx.cfg.invert_remote;
            let scaled = shape_TARGET_delta(delta, is_vert, invert, &ctx.cfg);
            if let Some(ref logger) = ctx.logger {
                logger.push_nonblocking(LogEntry::Wheel {
                    is_vert,
                    raw: delta,
                    shaped: scaled,
                    is_TARGET_dev: true,
                    injected: is_injected,
                    ctrl_suppressed: ctrl_src == CtrlSource::TARGETOnly,
                });
            }
            if is_vert {
                st.y.push(scaled, ctx.cfg.max_buf);
            } else {
                st.x.push(scaled, ctx.cfg.max_buf);
            }
            cvar.notify_one();
            1
        }
        WheelAction::PassThrough(reason) => {
            drop(st);
            if let Some(ref logger) = ctx.logger {
                logger.push_nonblocking(LogEntry::Pass {
                    is_vert,
                    raw: delta,
                    is_TARGET_dev: true,
                    injected: is_injected,
                    reason,
                });
            }
            CallNextHookEx(ptr::null_mut(), nCode, wParam, lParam)
        }
    }
}

fn emit_wheel(flag: DWORD, amount: i32, is_zoom: bool, logger: Option<&Arc<Logger>>) {
    if amount == 0 {
        return;
    }
    let inp = INPUT {
        r#type: INPUT_MOUSE,
        mi: MOUSEINPUT {
            dx: 0,
            dy: 0,
            mouseData: amount,
            dwFlags: flag,
            time: 0,
            dwExtraInfo: MAGIC_TAG,
        },
    };
    let sent = unsafe { SendInput(1, &inp, mem::size_of::<INPUT>() as i32) };
    let is_vert = flag == MOUSEEVENTF_WHEEL;
    if sent == 0 {
        let err = unsafe { GetLastError() };
        if let Some(log) = logger {
            log.push_blocking(LogEntry::EmitErr { is_vert, amount, err, is_zoom });
        } else {
            write_stderr_line(&format!(
                "[EMIT-ERR] {} amount={} SendInput=0 GetLastError={}",
                if is_vert { "V" } else { "H" },
                amount,
                err
            ));
        }
    } else if let Some(log) = logger {
        log.push_blocking(LogEntry::Emit { is_vert, amount, sent, is_zoom });
    }
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn verify_struct_sizes() -> Result<(), String> {
    let checks = [
        ("isize (x64)", mem::size_of::<isize>(), 8),
        ("INPUT", mem::size_of::<INPUT>(), 40),
        ("MOUSEINPUT", mem::size_of::<MOUSEINPUT>(), 32),
        ("MSLLHOOKSTRUCT", mem::size_of::<MSLLHOOKSTRUCT>(), 32),
        ("RAWINPUTDEVICE", mem::size_of::<RAWINPUTDEVICE>(), 16),
        ("RAWINPUTHEADER", mem::size_of::<RAWINPUTHEADER>(), 24),
        ("RAWMOUSE", mem::size_of::<RAWMOUSE>(), 24),
        ("RAWKEYBOARD", mem::size_of::<RAWKEYBOARD>(), 16),
        ("RawInputBuf", mem::size_of::<RawInputBuf>(), 64),
        ("MSG", mem::size_of::<MSG>(), 48),
    ];
    for (name, got, expected) in checks {
        if got != expected {
            return Err(format!("struct size mismatch: {} got {}, expected {}", name, got, expected));
        }
    }
    Ok(())
}

// --- Offline log replayer (replays real smoothpad-win logs & timestamped touchpad.log through v6) ---
#[derive(Default, Debug)]
struct ReplaySummary {
    format_name: &'static str,
    total_wheel_events: usize,
    before_zooms: usize,
    before_h_ctrl_pass: usize,
    v6_zooms_allowed: usize,
    v6_zooms_blocked_to_scroll: usize,
    v6_h_ctrl_caught_to_scroll: usize,
    v6_h_ctrl_pass_leaks: usize,
    inertia_survived_glitches: usize,
    inertia_lost_glitches: usize,
    notes: Vec<String>,
}

fn parse_i32_after(s: &str, key: &str) -> Option<i32> {
    let idx = s.find(key)?;
    let rest = &s[idx + key.len()..];
    let end = rest
        .find(|c: char| !c.is_ascii_digit() && c != '-')
        .unwrap_or(rest.len());
    rest[..end].parse::<i32>().ok()
}

fn parse_hms_ms(line: &str) -> Option<u64> {
    // Format: HH:MM:SS.mmm
    if line.len() < 12 {
        return None;
    }
    let b = line.as_bytes();
    if b[2] != b':' || b[5] != b':' || b[8] != b'.' {
        return None;
    }
    let hh: u64 = line[0..2].parse().ok()?;
    let mm: u64 = line[3..5].parse().ok()?;
    let ss: u64 = line[6..8].parse().ok()?;
    let ms: u64 = line[9..12].parse().ok()?;
    Some(((hh * 3600 + mm * 60 + ss) * 1000) + ms)
}

fn replay_log_text(content: &str, disable_pinch: bool) -> ReplaySummary {
    let cfg = ScrollConfig {
        disable_pinch,
        ..ScrollConfig::default_with_flags(false, false, false)
    };
    let is_touchpad_log = content
        .lines()
        .take(50)
        .any(|l| parse_hms_ms(l).is_some() && (l.contains("[TARGET-") || l.contains("MSE WHEEL")));

    let mut sum = ReplaySummary {
        format_name: if is_touchpad_log {
            "timestamped-hid (touchpad.log)"
        } else {
            "smoothpad-win diagnostic log"
        },
        ..ReplaySummary::default()
    };

    let mut y = AxisState::default();
    let mut x = AxisState::default();
    let mut zoom_y = 0i32;
    let mut ctrl_paused_ms = 0u64;
    let mut last_scroll_ms = 0u64;
    let mut now_ms = 1000u64; // non-zero start so last_scroll_ms == 0 means "never scrolled"

    if is_touchpad_log {
        let mut base_ts: Option<u64> = None;
        let mut sim_ms = 0u64;
        let mut TARGET_ctrl = false;

        for (line_idx, line) in content.lines().enumerate() {
            let Some(ts) = parse_hms_ms(line) else {
                continue;
            };
            let rel_ms = match base_ts {
                Some(b) => ts.saturating_sub(b),
                None => {
                    base_ts = Some(ts);
                    0
                }
            };
            let target_ms = 1000 + rel_ms;
            // Advance simulated worker at 8 ms ticks up to target_ms.
            while sim_ms + cfg.tick_ms <= target_ms {
                sim_ms += cfg.tick_ms;
                if zoom_y != 0 || y.is_active() || x.is_active() {
                    let _ = step_worker_axes(&mut y, &mut x, &mut zoom_y, TARGET_ctrl, &mut ctrl_paused_ms, &cfg);
                }
            }
            sim_ms = target_ms;
            now_ms = target_ms;

            if line.contains("KBD DOWN") && line.contains("VK=0x11") {
                TARGET_ctrl = true;
                continue;
            }
            if line.contains("KBD UP") && line.contains("VK=0x11") {
                TARGET_ctrl = false;
                continue;
            }
            let (is_vert, raw_opt) = if line.contains("MSE WHEEL=") {
                (true, parse_i32_after(line, "MSE WHEEL="))
            } else if line.contains("MSE HWHEEL=") {
                (false, parse_i32_after(line, "MSE HWHEEL="))
            } else {
                (true, None)
            };
            let Some(raw) = raw_opt else {
                continue;
            };
            if raw.abs() < 120 || raw.abs() % 120 != 0 {
                continue;
            }
            sum.total_wheel_events += 1;
            let ctrl = if TARGET_ctrl { CtrlSource::TARGETOnly } else { CtrlSource::None };
            if TARGET_ctrl && is_vert {
                sum.before_zooms += 1;
            } else if TARGET_ctrl && !is_vert {
                sum.before_h_ctrl_pass += 1;
            }

            let coasting = y.is_active() || x.is_active();
            let recently = last_scroll_ms != 0 && now_ms.saturating_sub(last_scroll_ms) < TARGET_PINCH_COOLDOWN_MS;
            let action = decide_TARGET_wheel_action(raw, is_vert, false, ctrl, coasting, recently, cfg.disable_pinch);

            match action {
                WheelAction::Zoom(unflipped) => {
                    sum.v6_zooms_allowed += 1;
                    zoom_y = zoom_y.saturating_add(unflipped);
                    sum.notes.push(format!(
                        "L{} ({}): ALLOWED intentional pinch raw={} -> unflipped={} (coasting={} recent={})",
                        line_idx + 1,
                        &line[0..12],
                        raw,
                        unflipped,
                        coasting,
                        recently
                    ));
                }
                WheelAction::Scroll => {
                    if TARGET_ctrl {
                        if is_vert {
                            sum.v6_zooms_blocked_to_scroll += 1;
                        } else {
                            sum.v6_h_ctrl_caught_to_scroll += 1;
                        }
                    }
                    let had_inertia = y.is_active() || x.is_active();
                    last_scroll_ms = now_ms;
                    let shaped = shape_TARGET_delta(raw, is_vert, false, &cfg);
                    if is_vert {
                        y.push(shaped, cfg.max_buf);
                    } else {
                        x.push(shaped, cfg.max_buf);
                    }
                    if TARGET_ctrl {
                        let still_active = y.is_active() || x.is_active();
                        if had_inertia && still_active {
                            sum.inertia_survived_glitches += 1;
                        } else if had_inertia && !still_active {
                            sum.inertia_lost_glitches += 1;
                        }
                        sum.notes.push(format!(
                            "L{} ({}): BLOCKED fake {} raw={} -> scroll shaped={:.1} (coasting={} recent={})",
                            line_idx + 1,
                            &line[0..12],
                            if is_vert { "Ctrl+V" } else { "Ctrl+H" },
                            raw,
                            shaped,
                            coasting,
                            recently
                        ));
                    }
                }
                WheelAction::PassThrough(_) => {
                    if TARGET_ctrl && !is_vert {
                        sum.v6_h_ctrl_pass_leaks += 1;
                    }
                }
            }
        }
    } else {
        // Replay smoothpad-win diagnostic logs using [EMIT ] lines as 8 ms clock ticks.
        let mut ticks_since_last_hw = 0u64;
        for (line_idx, line) in content.lines().enumerate() {
            if line.starts_with("[EMIT ]") {
                if !line.contains("(Z)") {
                    now_ms += cfg.tick_ms;
                    ticks_since_last_hw += 1;
                    if zoom_y != 0 || y.is_active() || x.is_active() {
                        let _ = step_worker_axes(&mut y, &mut x, &mut zoom_y, false, &mut ctrl_paused_ms, &cfg);
                    }
                }
                continue;
            }

            if line.starts_with("[WHEEL]") {
                let is_vert = line.contains("[WHEEL] V ");
                let Some(raw) = parse_i32_after(line, "raw=") else {
                    continue;
                };
                if ticks_since_last_hw == 0 {
                    now_ms += 1;
                }
                ticks_since_last_hw = 0;
                sum.total_wheel_events += 1;
                last_scroll_ms = now_ms;
                let shaped = shape_TARGET_delta(raw, is_vert, false, &cfg);
                if is_vert {
                    y.push(shaped, cfg.max_buf);
                } else {
                    x.push(shaped, cfg.max_buf);
                }
                continue;
            }

            if line.starts_with("[ZOOM ]") {
                let Some(raw) = parse_i32_after(line, "raw=") else {
                    continue;
                };
                if ticks_since_last_hw == 0 {
                    now_ms += 1;
                }
                ticks_since_last_hw = 0;
                sum.total_wheel_events += 1;
                sum.before_zooms += 1;

                let coasting = y.is_active() || x.is_active();
                let recently = last_scroll_ms != 0 && now_ms.saturating_sub(last_scroll_ms) < TARGET_PINCH_COOLDOWN_MS;
                let action = decide_TARGET_wheel_action(
                    raw,
                    true,
                    false,
                    CtrlSource::TARGETOnly,
                    coasting,
                    recently,
                    cfg.disable_pinch,
                );
                match action {
                    WheelAction::Zoom(unflipped) => {
                        sum.v6_zooms_allowed += 1;
                        zoom_y = zoom_y.saturating_add(unflipped);
                        if sum.notes.len() < 16 {
                            sum.notes.push(format!(
                                "L{}: ALLOWED rest-pinch raw={} -> unflipped={} (coasting={} recent={})",
                                line_idx + 1,
                                raw,
                                unflipped,
                                coasting,
                                recently
                            ));
                        }
                    }
                    WheelAction::Scroll => {
                        sum.v6_zooms_blocked_to_scroll += 1;
                        let had_inertia = y.is_active() || x.is_active();
                        last_scroll_ms = now_ms;
                        let shaped = shape_TARGET_delta(raw, true, false, &cfg);
                        y.push(shaped, cfg.max_buf);
                        // Simulate a 64 ms TARGET LCtrl pulse (8 ticks paused) and verify inertia survives!
                        let mut p_ms = 0u64;
                        for _ in 0..8 {
                            let r = step_worker_axes(&mut y, &mut x, &mut zoom_y, true, &mut p_ms, &cfg);
                            if r.send_y != 0 || r.send_x != 0 {
                                sum.inertia_lost_glitches += 1;
                            }
                        }
                        if had_inertia {
                            if y.is_active() || x.is_active() {
                                sum.inertia_survived_glitches += 1;
                            } else {
                                sum.inertia_lost_glitches += 1;
                            }
                        }
                        if sum.notes.len() < 16 {
                            sum.notes.push(format!(
                                "L{}: BLOCKED bogus ZOOM raw={} -> scroll shaped={:.1} (coasting={} recent={})",
                                line_idx + 1,
                                raw,
                                shaped,
                                coasting,
                                recently
                            ));
                        }
                    }
                    WheelAction::PassThrough(_) => {}
                }
                continue;
            }

            if line.starts_with("[PASS ]") && line.contains("(ctrl-pass)") {
                let is_vert = line.contains("[PASS ] V ");
                let Some(raw) = parse_i32_after(line, "raw=") else {
                    continue;
                };
                if ticks_since_last_hw == 0 {
                    now_ms += 1;
                }
                ticks_since_last_hw = 0;
                sum.total_wheel_events += 1;
                if !is_vert {
                    sum.before_h_ctrl_pass += 1;
                }
                let coasting = y.is_active() || x.is_active();
                let recently = last_scroll_ms != 0 && now_ms.saturating_sub(last_scroll_ms) < TARGET_PINCH_COOLDOWN_MS;
                let action = decide_TARGET_wheel_action(
                    raw,
                    is_vert,
                    false,
                    CtrlSource::TARGETOnly,
                    coasting,
                    recently,
                    cfg.disable_pinch,
                );
                match action {
                    WheelAction::Scroll => {
                        if !is_vert {
                            sum.v6_h_ctrl_caught_to_scroll += 1;
                        }
                        last_scroll_ms = now_ms;
                        let shaped = shape_TARGET_delta(raw, is_vert, false, &cfg);
                        if is_vert {
                            y.push(shaped, cfg.max_buf);
                        } else {
                            x.push(shaped, cfg.max_buf);
                        }
                        if sum.notes.len() < 16 {
                            sum.notes.push(format!(
                                "L{}: CAUGHT ctrl-pass {} raw={} -> scroll shaped={:.1}",
                                line_idx + 1,
                                if is_vert { "V" } else { "H" },
                                raw,
                                shaped
                            ));
                        }
                    }
                    WheelAction::PassThrough(_) => {
                        if !is_vert {
                            sum.v6_h_ctrl_pass_leaks += 1;
                        }
                    }
                    WheelAction::Zoom(_) => {
                        sum.v6_zooms_allowed += 1;
                    }
                }
            }
        }
    }

    sum
}

fn decode_log_bytes(bytes: &[u8]) -> String {
    if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xFE {
        let u16s: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16_lossy(&u16s);
    }
    if bytes.len() >= 2 && bytes[0] == 0xFE && bytes[1] == 0xFF {
        let u16s: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16_lossy(&u16s);
    }
    let slice = if bytes.len() >= 3 && bytes[0] == 0xEF && bytes[1] == 0xBB && bytes[2] == 0xBF {
        &bytes[3..]
    } else {
        bytes
    };
    String::from_utf8_lossy(slice).into_owned()
}

fn run_replay_file(path: &str, disable_pinch: bool) -> i32 {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) => {
            write_stderr_line(&format!("ERROR: cannot read '{}': {}", path, e));
            return 1;
        }
    };
    let content = decode_log_bytes(&bytes);
    let s = replay_log_text(&content, disable_pinch);
    write_stdout_line(&format!("=== REPLAY: {} ===", path));
    write_stdout_line(&format!("  Format                 : {}", s.format_name));
    write_stdout_line(&format!(
        "  Mode                   : {}",
        if disable_pinch { "--no-pinch" } else { "default (TARGET pinch from rest allowed)" }
    ));
    write_stdout_line(&format!("  Total wheel events     : {}", s.total_wheel_events));
    write_stdout_line(&format!(
        "  BEFORE -> AFTER zooms  : {} -> {} allowed ({} bogus blocked -> scroll)",
        s.before_zooms, s.v6_zooms_allowed, s.v6_zooms_blocked_to_scroll
    ));
    write_stdout_line(&format!(
        "  BEFORE -> AFTER H-pass : {} -> {} leaks ({} caught -> scroll)",
        s.before_h_ctrl_pass, s.v6_h_ctrl_pass_leaks, s.v6_h_ctrl_caught_to_scroll
    ));
    write_stdout_line(&format!(
        "  Mid-coast inertia kept : {} survived, {} lost",
        s.inertia_survived_glitches, s.inertia_lost_glitches
    ));
    for note in &s.notes {
        write_stdout_line(&format!("    * {}", note));
    }
    0
}

// --- Deterministic self-test suite (zero hooks, zero SendInput, zero background threads) ---
fn run_self_test() -> i32 {
    let cfg = ScrollConfig::default_with_flags(false, false, false);
    let mut failures = 0usize;

    let mut check = |name: &str, ok: bool, detail: String| {
        if ok {
            write_stdout_line(&format!("[PASS] {}: {}", name, detail));
        } else {
            write_stdout_line(&format!("[FAIL] {}: {}", name, detail));
            failures += 1;
        }
    };

    // 1. Win32 struct sizes
    match verify_struct_sizes() {
        Ok(()) => check(
            "struct_sizes",
            true,
            format!(
                "INPUT={} MSLLHOOKSTRUCT={} RAWINPUTDEVICE={} RAWINPUTHEADER={} RAWMOUSE={} RAWKEYBOARD={} RawInputBuf={} MSG={}",
                mem::size_of::<INPUT>(),
                mem::size_of::<MSLLHOOKSTRUCT>(),
                mem::size_of::<RAWINPUTDEVICE>(),
                mem::size_of::<RAWINPUTHEADER>(),
                mem::size_of::<RAWMOUSE>(),
                mem::size_of::<RAWKEYBOARD>(),
                mem::size_of::<RawInputBuf>(),
                mem::size_of::<MSG>(),
            ),
        ),
        Err(e) => check("struct_sizes", false, e),
    }

    // 2. Device path classification (mouse COL03 + keyboard COL01, BT Classic + BLE + negative cases)
    let path_cases = [
        (
            "BT Classic TARGET COL03 (mouse)",
            r"\\?\hid#{00001124-0000-1000-8000-00805f9b34fb}_vid&00021234_pid&5678&col03#a&example001&0&0002#{378de44c-56ef-11d1-bc8c-00a0c91405dd}",
            true,
        ),
        (
            "BLE TARGET COL03 (mouse)",
            r"\\?\hid#{00001812-0000-1000-8000-00805f9b34fb}_dev_vid&021234_pid&5678_rev&0023_001122334455&col03#{378de44c-56ef-11d1-bc8c-00a0c91405dd}",
            true,
        ),
        (
            "BT Classic TARGET COL01 (keyboard)",
            r"\\?\HID#{00001124-0000-1000-8000-00805f9b34fb}_VID&00021234_PID&5678&COL01#a&example001&0&0000#{884b96c3-56ef-11d1-bc8c-00a0c91405dd}",
            true,
        ),
        (
            "BLE TARGET COL01 (keyboard)",
            r"\\?\HID#{00001812-0000-1000-8000-00805f9b34fb}_DEV_VID&021234_PID&5678_REV&0023_001122334455&COL01#{884b96c3-56ef-11d1-bc8c-00a0c91405dd}",
            true,
        ),
        (
            "Laptop Precision Touchpad",
            r"\\?\HID#PNP0C50&Col01#5&abcd1234&0&0000#{378de44c-56ef-11d1-bc8c-00a0c91405dd}",
            false,
        ),
        (
            "Laptop ACPI Keyboard",
            r"\\?\ACPI#ATK3001#4&1234abcd&0#{884b96c3-56ef-11d1-bc8c-00a0c91405dd}",
            false,
        ),
        (
            "USB External Keyboard",
            r"\\?\HID#VID_046D&PID_C52B&MI_00#7&abcdef&0&0000#{884b96c3-56ef-11d1-bc8c-00a0c91405dd}",
            false,
        ),
        (
            "Regular Mouse",
            r"\\?\HID#VID_046D&PID_C52B&MI_01&Col01#7&abcdef&0&0000#{378de44c-56ef-11d1-bc8c-00a0c91405dd}",
            false,
        ),
        ("Empty path", "", false),
    ];
    for (label, path, expected) in path_cases {
        let got = is_TARGET_device_path(path);
        check(
            &format!("device_path({})", label),
            got == expected,
            format!("got={} expected={}", got, expected),
        );
    }

    // 3. Raw Input Keyboard Ctrl tracking (real L/R Ctrl vs TARGET COL01 Ctrl + self-heal)
    {
        let mut real_mask = 0u8;
        let mut TARGET_ctrl = false;
        // Real LCtrl down
        (real_mask, TARGET_ctrl) = update_ctrl_masks(real_mask, TARGET_ctrl, false, VK_CONTROL as USHORT, 0);
        let s1 = resolve_ctrl_source(true, real_mask);
        // Real RCtrl down too, then LCtrl up -> still RealKeyboard!
        (real_mask, TARGET_ctrl) = update_ctrl_masks(real_mask, TARGET_ctrl, false, VK_CONTROL as USHORT, RI_KEY_E0);
        (real_mask, TARGET_ctrl) = update_ctrl_masks(real_mask, TARGET_ctrl, false, VK_CONTROL as USHORT, RI_KEY_BREAK);
        let s2 = resolve_ctrl_source(true, real_mask);
        // Real RCtrl up -> none
        (real_mask, TARGET_ctrl) = update_ctrl_masks(real_mask, TARGET_ctrl, false, VK_CONTROL as USHORT, RI_KEY_E0 | RI_KEY_BREAK);
        let s3 = resolve_ctrl_source(false, real_mask);
        // TARGET COL01 LCtrl down -> TARGETOnly
        (real_mask, TARGET_ctrl) = update_ctrl_masks(real_mask, TARGET_ctrl, true, VK_CONTROL as USHORT, 0);
        let s4 = resolve_ctrl_source(true, real_mask);
        // Self-heal when async Ctrl is false even if mask was non-zero
        let s5 = resolve_ctrl_source(false, CTRL_BIT_LEFT);

        let ok = s1 == CtrlSource::RealKeyboard
            && s2 == CtrlSource::RealKeyboard
            && s3 == CtrlSource::None
            && s4 == CtrlSource::TARGETOnly
            && TARGET_ctrl
            && s5 == CtrlSource::None;
        check(
            "ctrl_source_tracking",
            ok,
            format!("s1={:?} s2={:?} s3={:?} s4={:?} TARGET={} s5={:?}", s1, s2, s3, s4, TARGET_ctrl, s5),
        );
    }

    // 4. Anti-zoom & gesture filter unit tests
    {
        // 4a. Real (non-TARGET) keyboard Ctrl always zooms immediately (un-inverted, capped +-120),
        // even mid-coast, <800 ms, and even when --no-pinch is set!
        let a_real_coast = decide_TARGET_wheel_action(120, true, false, CtrlSource::RealKeyboard, true, true, true);
        let a_real_neg = decide_TARGET_wheel_action(-240, true, false, CtrlSource::RealKeyboard, true, true, true);
        check(
            "filter_real_ctrl_always_zooms",
            a_real_coast == WheelAction::Zoom(-120) && a_real_neg == WheelAction::Zoom(120),
            format!("coast={:?} neg={:?}", a_real_coast, a_real_neg),
        );

        // 4b. Mid-scroll (<800ms) & mid-coast fake TARGET Ctrl+Wheel -> routed to Scroll
        let a_recent = decide_TARGET_wheel_action(120, true, false, CtrlSource::TARGETOnly, false, true, false);
        let a_coast = decide_TARGET_wheel_action(120, true, false, CtrlSource::TARGETOnly, true, false, false);
        check(
            "filter_mid_scroll_and_coast_routed_to_scroll",
            a_recent == WheelAction::Scroll && a_coast == WheelAction::Scroll,
            format!("recent={:?} coast={:?}", a_recent, a_coast),
        );

        // 4c. Horizontal Ctrl+HWheel from TARGET -> routed to Scroll (zero ctrl-pass leak)
        let a_horiz_rest = decide_TARGET_wheel_action(120, false, false, CtrlSource::TARGETOnly, false, false, false);
        let a_horiz_scroll = decide_TARGET_wheel_action(240, false, false, CtrlSource::TARGETOnly, true, true, false);
        check(
            "filter_horizontal_ctrl_hwheel_to_scroll",
            a_horiz_rest == WheelAction::Scroll && a_horiz_scroll == WheelAction::Scroll,
            format!("rest={:?} scroll={:?}", a_horiz_rest, a_horiz_scroll),
        );

        // 4d. Runaway raw=1440 / raw=360 TARGET Ctrl+Wheel -> routed to Scroll (never zoomed!)
        let a_1440 = decide_TARGET_wheel_action(1440, true, false, CtrlSource::TARGETOnly, false, false, false);
        let a_360 = decide_TARGET_wheel_action(-360, true, false, CtrlSource::TARGETOnly, false, false, false);
        let shaped_1440 = shape_TARGET_delta(1440, true, false, &cfg);
        check(
            "filter_runaway_1440_to_scroll_capped",
            a_1440 == WheelAction::Scroll && a_360 == WheelAction::Scroll && shaped_1440 <= cfg.max_event,
            format!("a_1440={:?} a_360={:?} shaped_1440={:.1} (cap={})", a_1440, a_360, shaped_1440, cfg.max_event),
        );

        // 4e. Intentional TARGET pinch from rest -> un-inverted -delta, capped +-120
        let a_pinch_pos = decide_TARGET_wheel_action(120, true, false, CtrlSource::TARGETOnly, false, false, false);
        let a_pinch_neg = decide_TARGET_wheel_action(-120, true, false, CtrlSource::TARGETOnly, false, false, false);
        let a_pinch_240 = decide_TARGET_wheel_action(240, true, false, CtrlSource::TARGETOnly, false, false, false);
        check(
            "filter_intentional_pinch_from_rest",
            a_pinch_pos == WheelAction::Zoom(-120)
                && a_pinch_neg == WheelAction::Zoom(120)
                && a_pinch_240 == WheelAction::Zoom(-120),
            format!("+120={:?} -120={:?} +240={:?}", a_pinch_pos, a_pinch_neg, a_pinch_240),
        );

        // 4f. --no-pinch mode blocks TARGET pinch even from rest, while real keyboard Ctrl still zooms
        let a_no_pinch_TARGET = decide_TARGET_wheel_action(120, true, false, CtrlSource::TARGETOnly, false, false, true);
        let a_no_pinch_real = decide_TARGET_wheel_action(120, true, false, CtrlSource::RealKeyboard, false, false, true);
        check(
            "filter_no_pinch_mode",
            a_no_pinch_TARGET == WheelAction::Scroll && a_no_pinch_real == WheelAction::Zoom(-120),
            format!("TARGET={:?} real={:?}", a_no_pinch_TARGET, a_no_pinch_real),
        );
    }

    // 5. Worker pause-on-ctrl_held: preserves inertia across 80 ms TARGET LCtrl pulse & caps at 400 ms
    {
        let mut y = AxisState::default();
        let mut x = AxisState::default();
        let mut zoom_y = 0i32;
        let mut paused_ms = 0u64;
        y.push(shape_TARGET_delta(720, true, false, &cfg), cfg.max_buf);

        // Run 5 normal ticks
        let mut pre_emitted = 0i32;
        for _ in 0..5 {
            let r = step_worker_axes(&mut y, &mut x, &mut zoom_y, false, &mut paused_ms, &cfg);
            pre_emitted += r.send_y;
        }
        let rem_before_glitch = y.rem;

        // 10 ticks (80 ms) of TARGET LCtrl pulse: must emit 0 scroll ticks and keep rem intact!
        let mut emitted_during_ctrl = 0i32;
        for _ in 0..10 {
            let r = step_worker_axes(&mut y, &mut x, &mut zoom_y, true, &mut paused_ms, &cfg);
            emitted_during_ctrl += r.send_y.abs() + r.send_x.abs();
        }
        let rem_after_glitch = y.rem;

        // Release Ctrl: inertia resumes smoothly
        let r_resume = step_worker_axes(&mut y, &mut x, &mut zoom_y, false, &mut paused_ms, &cfg);

        // Hold Ctrl continuously > 400 ms (55 ticks = 440 ms): must clear inertia so timer stops
        for _ in 0..55 {
            let _ = step_worker_axes(&mut y, &mut x, &mut zoom_y, true, &mut paused_ms, &cfg);
        }
        let cleared_after_cap = !y.is_active();

        let ok = pre_emitted > 0
            && emitted_during_ctrl == 0
            && (rem_after_glitch - rem_before_glitch).abs() < 1e-9
            && r_resume.send_y > 0
            && cleared_after_cap;
        check(
            "worker_ctrl_pause_preserves_inertia_and_caps",
            ok,
            format!(
                "pre={} during_ctrl={} rem_before={:.1} rem_after={:.1} resume={} cleared_after_400ms={}",
                pre_emitted, emitted_during_ctrl, rem_before_glitch, rem_after_glitch, r_resume.send_y, cleared_after_cap
            ),
        );
    }

    // Helper: drain an axis at 8 ms (125 Hz) ticks and verify exact total, monotonicity, and idle return.
    let drain_single = |raw: i32, is_vert: bool| -> (i32, i32, usize, bool, bool) {
        let shaped = shape_TARGET_delta(raw, is_vert, false, &cfg);
        let expected = shaped.round() as i32;
        let mut axis = AxisState::default();
        axis.push(shaped, cfg.max_buf);

        let mut total = 0i32;
        let mut ticks = 0usize;
        let mut monotonic = true;
        let sign = expected.signum();
        for _ in 0..500 {
            if !axis.is_active() {
                break;
            }
            let out = axis.step(0.008, cfg.omega, cfg.follow, cfg.max_vel);
            if out != 0 && out.signum() != sign {
                monotonic = false;
            }
            total += out;
            ticks += 1;
            if total.abs() > expected.abs() {
                monotonic = false;
            }
        }
        let idle = !axis.is_active() && axis.rem == 0.0 && axis.vel == 0.0 && axis.acc == 0.0;
        (expected, total, ticks, monotonic, idle)
    };

    // 6. Single-event smoother tests (slow, medium, fast, horizontal, negative, extreme -1080)
    let single_cases = [
        ("slow_V_+120", 120, true),
        ("slow_V_-120", -120, true),
        ("slow_H_+120", 120, false),
        ("slow_H_-120", -120, false),
        ("med_V_+240", 240, true),
        ("med_V_+360", 360, true),
        ("fast_V_+480", 480, true),
        ("fast_V_+720", 720, true),
        ("fast_V_+960", 960, true),
        ("extreme_V_-1080_capped", -1080, true),
    ];
    for (label, raw, is_vert) in single_cases {
        let (expected, total, ticks, monotonic, idle) = drain_single(raw, is_vert);
        let ok = total == expected && monotonic && idle && ticks < 600;
        check(
            label,
            ok,
            format!(
                "raw={} target={} emitted={} ticks={} ({}ms) mono={} idle={}",
                raw,
                expected,
                total,
                ticks,
                ticks * 8,
                monotonic,
                idle
            ),
        );
    }

    // 7. Multi-packet fast flick burst (simulates ~42 Hz TARGET top-to-bottom swipe)
    {
        let burst = [240, 480, 720, 720, 600, 480, 360, 240];
        let mut axis = AxisState::default();
        let mut expected_f = 0.0f64;
        let mut total = 0i32;
        let mut monotonic = true;
        let mut peak_tick = 0i32;
        let mut ticks = 0usize;

        for (idx, &raw) in burst.iter().enumerate() {
            let s = shape_TARGET_delta(raw, true, false, &cfg);
            expected_f += s;
            axis.push(s, cfg.max_buf);
            // 3 ticks * 8ms = 24ms between BT packets (~41.7 Hz)
            let steps = if idx + 1 < burst.len() { 3 } else { 0 };
            for _ in 0..steps {
                let out = axis.step(0.008, cfg.omega, cfg.follow, cfg.max_vel);
                if out < 0 {
                    monotonic = false;
                }
                peak_tick = peak_tick.max(out);
                total += out;
                ticks += 1;
            }
        }
        for _ in 0..500 {
            if !axis.is_active() {
                break;
            }
            let out = axis.step(0.008, cfg.omega, cfg.follow, cfg.max_vel);
            if out < 0 {
                monotonic = false;
            }
            peak_tick = peak_tick.max(out);
            total += out;
            ticks += 1;
        }
        let expected = expected_f.round() as i32;
        let idle = !axis.is_active();
        let ok = (total - expected).abs() <= 1 && monotonic && idle && total > 900;
        check(
            "fast_flick_burst",
            ok,
            format!(
                "target={} emitted={} peak_tick={}u ticks={} ({}ms) mono={} idle={}",
                expected,
                total,
                peak_tick,
                ticks,
                ticks * 8,
                monotonic,
                idle
            ),
        );
    }

    // 8. Mid-glide direction reversal (crisp reset, zero positive ticks after reversal)
    {
        let mut axis = AxisState::default();
        axis.push(shape_TARGET_delta(480, true, false, &cfg), cfg.max_buf);
        let mut pre_total = 0i32;
        for _ in 0..10 {
            pre_total += axis.step(0.008, cfg.omega, cfg.follow, cfg.max_vel);
        }
        let rev_shaped = shape_TARGET_delta(-240, true, false, &cfg);
        let rev_expected = rev_shaped.round() as i32;
        axis.push(rev_shaped, cfg.max_buf);

        let mut post_total = 0i32;
        let mut any_pos_after = false;
        for _ in 0..300 {
            if !axis.is_active() {
                break;
            }
            let out = axis.step(0.008, cfg.omega, cfg.follow, cfg.max_vel);
            if out > 0 {
                any_pos_after = true;
            }
            post_total += out;
        }
        let idle = !axis.is_active();
        let ok = pre_total > 0 && post_total == rev_expected && !any_pos_after && idle;
        check(
            "direction_reversal",
            ok,
            format!(
                "pre={} post={} expected={} any_pos_after={} idle={}",
                pre_total, post_total, rev_expected, any_pos_after, idle
            ),
        );
    }

    // 9. Non-finite safety
    {
        let mut axis = AxisState::default();
        axis.push(f64::NAN, cfg.max_buf);
        axis.push(f64::INFINITY, cfg.max_buf);
        axis.push(f64::NEG_INFINITY, cfg.max_buf);
        let out = axis.step(0.008, cfg.omega, cfg.follow, cfg.max_vel);
        let ok = out == 0 && !axis.is_active();
        check("non_finite_guard", ok, format!("out={} active={}", out, axis.is_active()));
    }

    // Print shaping curve table (unchanged from v5)
    write_stdout_line("");
    write_stdout_line("Tuning curve table (Chrome ~100 px per 120 wheel units):");
    write_stdout_line("  Raw Delta |  V units (~Chrome px) |  H units (~Chrome px)");
    write_stdout_line("  ----------+-----------------------+----------------------");
    for raw in [120, 240, 360, 480, 600, 720, 960, 1080] {
        let vy = shape_TARGET_delta(raw, true, false, &cfg);
        let vx = shape_TARGET_delta(raw, false, false, &cfg);
        write_stdout_line(&format!(
            "  {:>9} | {:>6.1}u  (~{:>5.1} px)  | {:>6.1}u  (~{:>5.1} px)",
            raw,
            vy,
            vy * (100.0 / 120.0),
            vx,
            vx * (100.0 / 120.0),
        ));
    }

    write_stdout_line("");
    if failures == 0 {
        write_stdout_line("SELF-TEST RESULT: ALL PASSED (0 failures)");
        0
    } else {
        write_stdout_line(&format!("SELF-TEST RESULT: FAILED ({} failures)", failures));
        1
    }
}

fn print_help() {
    write_stdout_line("smoothpad-win - Native zero-driver scroll tuner for TARGET touchpad");
    write_stdout_line("Usage: smoothpad-win.exe [OPTIONS]");
    write_stdout_line("  --self-test      Run deterministic unit & struct-size checks and exit");
    write_stdout_line("  --replay <file>  Replay a captured log file through the v6 anti-zoom filter and exit");
    write_stdout_line("  --no-pinch       Disable TARGET COL01 pinch-to-zoom (real keyboard Ctrl+scroll still zooms!)");
    write_stdout_line("  --log            Enable asynchronous end-to-end diagnostics");
    write_stdout_line("  --force-TARGET     Start with FORCE-TARGET mode ON (toggle anytime: Ctrl+Alt+B)");
    write_stdout_line("  --tune-remote    Apply TARGET smoothing to LLMHF_INJECTED scroll events");
    write_stdout_line("  --invert-remote  Invert + smooth LLMHF_INJECTED scroll events");
    write_stdout_line("  --help, -h       Show this help");
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        print_help();
        return;
    }
    if args.iter().any(|a| a == "--self-test") {
        let code = run_self_test();
        std::process::exit(code);
    }

    let disable_pinch = args.iter().any(|a| a == "--no-pinch");
    if let Some(pos) = args.iter().position(|a| a == "--replay") {
        if let Some(path) = args.get(pos + 1) {
            let code = run_replay_file(path, disable_pinch);
            std::process::exit(code);
        } else {
            write_stderr_line("ERROR: --replay requires a file path argument.");
            std::process::exit(1);
        }
    }

    if let Err(e) = verify_struct_sizes() {
        write_stderr_line(&format!("ERROR: {}", e));
        std::process::exit(1);
    }

    // Single-instance guard so we never accidentally stack multiple smoothpad-win hooks.
    let mutex_name = to_wide("Local\\SmoothPadWinSingleton");
    let instance_mutex = unsafe { CreateMutexW(ptr::null_mut(), 0, mutex_name.as_ptr()) };
    if instance_mutex.is_null() {
        write_stderr_line("ERROR: CreateMutexW failed.");
        std::process::exit(1);
    }
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        write_stderr_line("ERROR: Another smoothpad-win instance is already running.");
        unsafe {
            CloseHandle(instance_mutex);
        }
        std::process::exit(1);
    }

    let invert_remote = args.iter().any(|a| a == "--invert-remote");
    let tune_remote = args.iter().any(|a| a == "--tune-remote");
    let start_forced = args.iter().any(|a| a == "--force-TARGET");
    let log = args.iter().any(|a| a == "--log");

    let mut cfg = ScrollConfig::default_with_flags(tune_remote, invert_remote, log);
    cfg.disable_pinch = disable_pinch;

    let logger = if log { Some(Arc::new(Logger::new())) } else { None };
    let logger_thread = logger.as_ref().map(|l| l.spawn_drain_thread());

    let shared = Arc::new((
        Mutex::new(SharedState {
            y: AxisState::default(),
            x: AxisState::default(),
            zoom_y: 0,
            stop: false,
        }),
        Condvar::new(),
    ));
    let worker_alive = Arc::new(AtomicBool::new(false));

    let ctx = Box::new(GlobalCtx {
        shared: Arc::clone(&shared),
        worker_alive: Arc::clone(&worker_alive),
        cfg,
        force_TARGET: AtomicBool::new(start_forced),
        last_hw_dev: AtomicU8::new(DEV_OTHER),
        real_ctrl_mask: AtomicU8::new(0),
        TARGET_ctrl_down: AtomicBool::new(false),
        start_time: Instant::now(),
        last_scroll_ms: AtomicU64::new(0),
        dev_cache: Mutex::new(Vec::new()),
        logger: logger.clone(),
    });
    let ctx_raw: *const GlobalCtx = &*ctx;
    unsafe {
        GLOBAL_CTX = ctx_raw;
    }

    // Dedicated ~125 Hz worker thread. Acquires timeBeginPeriod(1) ONLY while actively draining.
    let worker_shared = Arc::clone(&shared);
    let worker_alive_flag = Arc::clone(&worker_alive);
    let worker_logger = logger.clone();
    let worker = thread::spawn(move || {
        let _alive_guard = WorkerAliveGuard::new(worker_alive_flag);
        let (lock, cvar) = &*worker_shared;
        let tick = Duration::from_millis(cfg.tick_ms);
        if let Some(ref l) = worker_logger {
            l.push_blocking(LogEntry::Note("worker thread started"));
        }

        loop {
            let immediate_zoom = {
                let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                while !st.stop && st.zoom_y == 0 && !st.y.is_active() && !st.x.is_active() {
                    st = cvar.wait(st).unwrap_or_else(|e| e.into_inner());
                }
                if st.stop {
                    break;
                }
                let z = st.zoom_y;
                st.zoom_y = 0;
                z
            };

            if immediate_zoom != 0 {
                emit_wheel(MOUSEEVENTF_WHEEL, immediate_zoom, true, worker_logger.as_ref());
            }

            // Check whether any smooth scroll axis needs draining.
            {
                let st = lock.lock().unwrap_or_else(|e| e.into_inner());
                if st.stop {
                    break;
                }
                if !st.y.is_active() && !st.x.is_active() {
                    continue;
                }
            }

            // Active smooth drain loop: RAII timer guard guarantees timeEndPeriod(1) on any exit.
            let _timer_guard = HighResTimerGuard::acquire();
            let mut next_tick = Instant::now() + tick;
            let mut ctrl_paused_ms = 0u64;

            loop {
                let ctrl_held = unsafe { (GetAsyncKeyState(VK_CONTROL) as u16 & 0x8000) != 0 };

                let res = {
                    let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                    if st.stop {
                        WorkerTickResult::default()
                    } else {
                        let s = &mut *st;
                        step_worker_axes(
                            &mut s.y,
                            &mut s.x,
                            &mut s.zoom_y,
                            ctrl_held,
                            &mut ctrl_paused_ms,
                            &cfg,
                        )
                    }
                };

                if res.send_z != 0 {
                    emit_wheel(MOUSEEVENTF_WHEEL, res.send_z, true, worker_logger.as_ref());
                }
                if res.send_y != 0 {
                    emit_wheel(MOUSEEVENTF_WHEEL, res.send_y, false, worker_logger.as_ref());
                }
                if res.send_x != 0 {
                    emit_wheel(MOUSEEVENTF_HWHEEL, res.send_x, false, worker_logger.as_ref());
                }
                if !res.keep_going {
                    break;
                }

                // Wait until next_tick, OR wake instantly if zoom_y or stop arrives!
                let after = Instant::now();
                if next_tick > after {
                    let wait_dur = next_tick - after;
                    let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                    while !st.stop && st.zoom_y == 0 {
                        let now2 = Instant::now();
                        if now2 >= next_tick {
                            break;
                        }
                        let rem_wait = next_tick - now2;
                        let (guard, timeout_res) = cvar
                            .wait_timeout(st, rem_wait.min(wait_dur))
                            .unwrap_or_else(|e| e.into_inner());
                        st = guard;
                        if timeout_res.timed_out() {
                            break;
                        }
                    }
                    if st.stop {
                        break;
                    }
                    if st.zoom_y != 0 {
                        next_tick = Instant::now() + tick;
                    } else {
                        next_tick += tick;
                    }
                } else {
                    next_tick = after + tick;
                }
            }
            // _timer_guard drops here -> timeEndPeriod(1)
        }

        if let Some(ref l) = worker_logger {
            l.push_blocking(LogEntry::Note("worker thread exiting cleanly"));
        }
    });

    // Wait briefly for worker_alive to flip true before installing the hook.
    for _ in 0..100 {
        if worker_alive.load(Ordering::Acquire) {
            break;
        }
        thread::sleep(Duration::from_millis(1));
    }

    write_stdout_line("smoothpad-win active (zero-driver native Rust, Raw Input Mouse + Keyboard tracking)");
    write_stdout_line("  Laptop Precision Touchpad : untouched (fractional deltas skipped)");
    write_stdout_line("  Regular mouse wheel     : untouched (100% native passthrough, 3 lines instant)");
    write_stdout_line("  TARGET (TARGET_VID/PID)        : slow 0.20V/0.16H, pow=1.80, latched flick glide omega=2.1 (~2.6s coast)");
    write_stdout_line("  Real keyboard Ctrl+TARGET : ALWAYS zooms immediately (un-inverted, capped +-120)");
    write_stdout_line(&format!(
        "  TARGET COL01 pinch        : {}",
        if cfg.disable_pinch {
            "DISABLED (--no-pinch -> routed to scroll; real keyboard Ctrl still zooms)"
        } else {
            "un-inverted from rest; blocked while scrolling/coasting (<800ms), HWHEEL, or |delta|>240"
        }
    ));
    write_stdout_line(&format!("  Remote injected scroll  : tune={} invert={}", tune_remote, invert_remote));
    write_stdout_line(&format!(
        "  Toggle FORCE-TARGET mode  : Ctrl+Alt+B (silent, currently: {})",
        if start_forced { "ON" } else { "OFF" }
    ));
    write_stdout_line("Press Ctrl+C to quit cleanly.");

    unsafe {
        MAIN_THREAD_ID.store(GetCurrentThreadId(), Ordering::Release);
        let _ = SetConsoleCtrlHandler(Some(ctrl_handler), 1);

        let hmod = GetModuleHandleW(ptr::null());
        let cls_name = to_wide("TARGETScrollNeonRawSink");
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: wnd_proc,
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hmod,
            hIcon: ptr::null_mut(),
            hCursor: ptr::null_mut(),
            hbrBackground: ptr::null_mut(),
            lpszMenuName: ptr::null(),
            lpszClassName: cls_name.as_ptr(),
        };
        let _ = RegisterClassW(&wc);

        let hwnd = CreateWindowExW(
            0,
            cls_name.as_ptr(),
            cls_name.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            ptr::null_mut(),
            hmod,
            ptr::null_mut(),
        );

        let mut hook: HHOOK = ptr::null_mut();
        let mut hotkey_ok = false;

        if hwnd.is_null() {
            write_stderr_line("ERROR: CreateWindowExW(HWND_MESSAGE) failed.");
        } else {
            let rids = [
                RAWINPUTDEVICE {
                    usUsagePage: 0x01,
                    usUsage: 0x02, // Generic Desktop: Mouse
                    dwFlags: RIDEV_INPUTSINK,
                    hwndTarget: hwnd,
                },
                RAWINPUTDEVICE {
                    usUsagePage: 0x01,
                    usUsage: 0x06, // Generic Desktop: Keyboard (distinguishes real Ctrl vs TARGET COL01 Ctrl)
                    dwFlags: RIDEV_INPUTSINK,
                    hwndTarget: hwnd,
                },
            ];
            if RegisterRawInputDevices(
                rids.as_ptr(),
                rids.len() as UINT,
                mem::size_of::<RAWINPUTDEVICE>() as UINT,
            ) == 0
            {
                write_stderr_line("ERROR: RegisterRawInputDevices failed.");
            } else {
                hook = SetWindowsHookExW(WH_MOUSE_LL, mouse_proc, hmod, 0);
                if hook.is_null() {
                    write_stderr_line("ERROR: SetWindowsHookExW failed.");
                } else {
                    hotkey_ok = RegisterHotKey(
                        ptr::null_mut(),
                        HOTKEY_TOGGLE_ID,
                        MOD_CONTROL | MOD_ALT | MOD_NOREPEAT,
                        VK_B,
                    ) != 0;

                    let mut msg: MSG = mem::zeroed();
                    while !STOP_REQUESTED.load(Ordering::Acquire)
                        && GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0
                    {
                        if msg.message == WM_HOTKEY && msg.wParam == HOTKEY_TOGGLE_ID as usize {
                            let prev = ctx.force_TARGET.fetch_xor(true, Ordering::Relaxed);
                            let now_on = !prev;
                            if let Some(ref l) = logger {
                                l.push_blocking(LogEntry::ForceToggle { on: now_on });
                            } else {
                                write_stdout_line(&format!(
                                    "FORCE-TARGET mode -> {}",
                                    if now_on {
                                        "ON (all discrete scroll uses TARGET profile)"
                                    } else {
                                        "OFF (Raw Input auto device detection)"
                                    }
                                ));
                            }
                        } else if msg.message == WM_QUIT {
                            break;
                        }
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
            }
        }

        if hotkey_ok {
            let _ = UnregisterHotKey(ptr::null_mut(), HOTKEY_TOGGLE_ID);
        }
        if !hook.is_null() {
            UnhookWindowsHookEx(hook);
        }
        if !hwnd.is_null() {
            DestroyWindow(hwnd);
        }
        let _ = SetConsoleCtrlHandler(Some(ctrl_handler), 0);
        GLOBAL_CTX = ptr::null();
    }

    // Stop worker cleanly and join before dropping ctx.
    {
        let (lock, cvar) = &*shared;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.stop = true;
        cvar.notify_all();
    }
    let _ = worker.join();

    if let Some(ref l) = logger {
        l.stop();
    }
    if let Some(h) = logger_thread {
        let _ = h.join();
    }

    drop(ctx);
    unsafe {
        CloseHandle(instance_mutex);
    }
    write_stdout_line("smoothpad-win exited cleanly.");
}
