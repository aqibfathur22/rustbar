// taskbar.rs — gives the Windows 11 taskbar a TranslucentTB-style look, without TranslucentTB.
//
// The look is applied from inside explorer.exe by rustbar_tap.dll (crate tap/). rustbar loads it
// with InitializeXamlDiagnosticsEx — the documented XAML Diagnostics entry point TranslucentTB's
// ExplorerTAP relies on as well — and then drives it over WM_COPYDATA (tap/src/proto.rs):
//   * rustbar_tap.dll next to rustbar.exe is first copied to
//     %LOCALAPPDATA%\rustbar\rustbar_tap-<content hash>.dll: explorer keeps a loaded DLL locked
//     until it restarts, and the hash in the name lets a newer build tell an older TAP to stand
//     down (OP_DETACH) instead of fighting it.
//   * The load runs in a short-lived `rustbar.exe --tap-inject` helper process, so a stuck call can
//     never freeze the bar. It is retried with back-off and redone whenever explorer restarts.
//   * The TAP restores the taskbar when rustbar exits, crashes or is killed (it watches our pid).
//   * If explorer keeps dying right after the load, rustbar stops loading it (CrashGuard).
//   * While TranslucentTB itself runs, rustbar leaves the taskbar alone (both would fight over the
//     same brush) and takes over as soon as TranslucentTB exits.
use std::ffi::c_void;
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use windows::core::{s, w, GUID, HRESULT, HSTRING, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, E_FAIL, E_INVALIDARG, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, HMONITOR, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, FindWindowW, GetClassNameW, GetWindowTextW, GetWindowThreadProcessId, IsWindow,
    SendMessageTimeoutW, HWND_MESSAGE, SMTO_ABORTIFHUNG, SMTO_ERRORONEXIT, WM_COPYDATA,
};

use crate::backdrop::{Accent, Look};
use crate::config::TaskbarConfig;
use crate::tap_proto as proto;

const DLL_NAME: &str = "rustbar_tap.dll";
/// Command-line switch of the helper process that loads the TAP into explorer.exe.
pub const INJECT_ARG: &str = "--tap-inject";
/// Wait before load attempt n (explorer may still be starting); the last value repeats forever.
const BACKOFF_SECS: [u64; 6] = [0, 2, 5, 15, 30, 120];
/// A helper still running after this is killed (and the attempt counts as failed).
const HELPER_TIMEOUT: Duration = Duration::from_secs(20);
/// Child window of the taskbar that hosts its XAML content (Windows 11). Loading the TAP before it
/// exists would only fail, so wait for it — but not forever, in case a Windows update renames it.
const ISLAND_CLASS: PCWSTR = w!("Windows.UI.Composition.DesktopWindowContentBridge");
const ISLAND_WAIT: Duration = Duration::from_secs(30);
/// After a successful load the TAP's window appears within milliseconds; give up after this.
const WINDOW_WAIT: Duration = Duration::from_secs(5);
/// CrashGuard: an explorer.exe gone this soon after loading the TAP counts as short-lived …
const CRASH_WINDOW: Duration = Duration::from_secs(60);
/// … and after this many in a row rustbar stops loading it.
const MAX_SHORT_LIVED: u32 = 3;
const TTB_PROCESS: &str = "TranslucentTB.exe";
const TTB_CHECK: Duration = Duration::from_secs(3);
const SEND_TIMEOUT_MS: u32 = 300;
/// XAML Diagnostics endpoint names tried per load ("VisualDiagConnection1..N").
const ENDPOINTS: u32 = 8;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// A taskbar window (primary Shell_TrayWnd or a Shell_SecondaryTrayWnd) and its monitor.
#[derive(Clone, Copy)]
pub struct Taskbar {
    pub hwnd: HWND,
    pub monitor: HMONITOR,
}

/// Stops a crash loop: should explorer.exe keep dying right after the TAP is loaded (say, because
/// a Windows update changed the taskbar), rustbar gives up instead of loading it into every new
/// explorer and leaving the user without a usable shell.
#[derive(Default)]
struct CrashGuard {
    /// explorer.exe the TAP was last loaded into, and when.
    loaded: Option<(u32, Instant)>,
    /// Explorers in a row that were gone within CRASH_WINDOW of that.
    short_lived: u32,
}

impl CrashGuard {
    fn loading(&mut self, pid: u32, now: Instant) {
        self.loaded = Some((pid, now));
    }

    /// Explorer is process `pid` now; false = too many short-lived ones, leave it alone.
    fn allows(&mut self, pid: u32, now: Instant) -> bool {
        if let Some((_, at)) = self.loaded.filter(|(old, _)| *old != pid) {
            self.loaded = None;
            self.short_lived = if now.duration_since(at) < CRASH_WINDOW { self.short_lived + 1 } else { 0 };
        }
        self.short_lived < MAX_SHORT_LIVED
    }
}

pub struct TaskbarCtl {
    enabled: bool,
    /// Per-build copy of the TAP in %LOCALAPPDATA%\rustbar (None = unavailable, see `status`).
    dll: Option<PathBuf>,
    /// Its file name, which is also the title of the TAP's command window.
    dll_name: String,
    /// Latest notable event (audit / log).
    status: String,
    explorer_pid: u32,
    /// When this explorer.exe was first seen.
    explorer_since: Instant,
    /// Command window of our TAP inside explorer.exe once connected.
    tap: Option<HWND>,
    helper: Option<(Child, Instant)>,
    guard: CrashGuard,
    attempts: usize,
    next_attempt: Instant,
    /// A helper reported success; waiting for the TAP window to show up.
    loaded_at: Option<Instant>,
    ttb_running: bool,
    ttb_checked: Option<Instant>,
    taskbars: Vec<Taskbar>,
    /// Look last sent per taskbar window.
    sent: Vec<(isize, proto::Look)>,
}

impl TaskbarCtl {
    pub fn new(cfg: &TaskbarConfig) -> Self {
        let mut ctl = TaskbarCtl {
            enabled: cfg.enabled,
            dll: None,
            dll_name: String::new(),
            status: if cfg.enabled { "starting".into() } else { "disabled in rustbar.toml".into() },
            explorer_pid: 0,
            explorer_since: Instant::now(),
            tap: None,
            helper: None,
            guard: CrashGuard::default(),
            attempts: 0,
            next_attempt: Instant::now(),
            loaded_at: None,
            ttb_running: false,
            ttb_checked: None,
            taskbars: Vec::new(),
            sent: Vec::new(),
        };
        if ctl.enabled {
            match prepare_dll() {
                Ok(path) => {
                    ctl.dll_name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    ctl.dll = Some(path);
                }
                Err(e) => ctl.note(e),
            }
            ctl.taskbars = enum_taskbars();
        }
        ctl
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn taskbars(&self) -> &[Taskbar] {
        &self.taskbars
    }

    /// The TAP is being loaded (worth polling faster than once a second).
    pub fn connecting(&self) -> bool {
        self.tap.is_none() && (self.helper.is_some() || self.loaded_at.is_some())
    }

    fn note(&mut self, msg: impl Into<String>) {
        let msg = msg.into();
        if msg != self.status {
            log(&msg);
            self.status = msg;
        }
    }

    /// Explorer told every top-level window that a new taskbar exists (it restarted).
    pub fn explorer_restarted(&mut self) {
        self.explorer_pid = 0;
        self.tap = None;
        self.sent.clear();
    }

    /// Housekeeping, about once a second: taskbars, explorer restarts, TranslucentTB, the TAP.
    pub fn tick(&mut self) {
        if !self.enabled || self.dll.is_none() {
            return;
        }
        self.taskbars = enum_taskbars();

        if self.ttb_checked.is_none_or(|t| t.elapsed() >= TTB_CHECK) {
            self.ttb_checked = Some(Instant::now());
            let running = process_running(TTB_PROCESS);
            if running != self.ttb_running {
                self.ttb_running = running;
                if running {
                    self.restore_all();
                    self.note("TranslucentTB is running: leaving the taskbar to it");
                } else {
                    self.note("TranslucentTB exited: taking over the taskbar");
                }
            }
        }
        if self.ttb_running {
            return;
        }

        let pid = self.taskbars.first().map(|t| window_pid(t.hwnd)).unwrap_or(0);
        if pid == 0 {
            self.tap = None; // explorer.exe is not running (yet)
            return;
        }
        if pid != self.explorer_pid {
            if self.explorer_pid != 0 {
                log(&format!("explorer.exe restarted (pid {pid})"));
            }
            self.explorer_pid = pid;
            self.explorer_since = Instant::now();
            self.tap = None;
            self.sent.clear();
            self.attempts = 0;
            self.next_attempt = Instant::now();
            self.loaded_at = None;
            if let Some((mut child, _)) = self.helper.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        if !self.guard.allows(pid, Instant::now()) {
            self.note("explorer.exe kept restarting right after loading the TAP: taskbar styling is off until rustbar is restarted");
            return;
        }
        if let Some(tap) = self.tap {
            if unsafe { IsWindow(Some(tap)) }.as_bool() && window_pid(tap) == pid {
                return;
            }
            self.tap = None;
            self.sent.clear();
            self.note("lost the TAP command window");
        }
        if self.connect(pid) {
            return;
        }
        self.load(pid);
    }

    /// Talk to our TAP if explorer already has it; ask TAPs of other builds to stand down.
    fn connect(&mut self, pid: u32) -> bool {
        let mut ours = None;
        for (hwnd, title) in tap_windows(pid) {
            if title.eq_ignore_ascii_case(&self.dll_name) {
                ours = Some(hwnd);
            } else if send(hwnd, &command(proto::OP_DETACH)) {
                log(&format!("asked the TAP of another build ({title}) to stand down"));
            }
        }
        let Some(hwnd) = ours else {
            return false;
        };
        if !send(hwnd, &command(proto::OP_HELLO)) {
            return false;
        }
        self.tap = Some(hwnd);
        self.sent.clear();
        self.loaded_at = None;
        let msg = format!("connected to {} in explorer.exe (pid {pid})", self.dll_name);
        self.note(msg);
        true
    }

    /// Run (or keep an eye on) the helper that loads the TAP into explorer.exe.
    fn load(&mut self, pid: u32) {
        if let Some((child, started)) = &mut self.helper {
            match child.try_wait() {
                Ok(None) if started.elapsed() < HELPER_TIMEOUT => return,
                Ok(None) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    self.helper = None;
                    self.note("loading the TAP into explorer.exe timed out");
                }
                Ok(Some(status)) => {
                    let code = status.code().unwrap_or(-1) as u32;
                    self.helper = None;
                    if code == 0 {
                        self.loaded_at = Some(Instant::now());
                        if self.connect(pid) {
                            return;
                        }
                    } else {
                        self.note(format!("loading the TAP into explorer.exe failed (0x{code:08X})"));
                    }
                }
                Err(_) => self.helper = None,
            }
        }
        if let Some(t) = self.loaded_at {
            if t.elapsed() < WINDOW_WAIT {
                return;
            }
            self.loaded_at = None;
            self.note("the TAP loaded but its command window never appeared");
        }
        if Instant::now() < self.next_attempt {
            return;
        }
        if !self.taskbar_ready() {
            return;
        }
        let Some(dll) = self.dll.clone() else {
            return;
        };
        self.attempts += 1;
        let wait = BACKOFF_SECS[self.attempts.min(BACKOFF_SECS.len() - 1)];
        self.next_attempt = Instant::now() + Duration::from_secs(wait);
        self.guard.loading(pid, Instant::now());
        match spawn_helper(pid, &dll) {
            Ok(child) => {
                log(&format!(
                    "loading {} into explorer.exe (pid {pid}, attempt {})",
                    self.dll_name, self.attempts
                ));
                self.helper = Some((child, Instant::now()));
            }
            Err(e) => self.note(format!("cannot start the TAP loader: {e}")),
        }
    }

    /// The taskbar's XAML content is up (or has been given plenty of time).
    fn taskbar_ready(&self) -> bool {
        self.explorer_since.elapsed() >= ISLAND_WAIT
            || self.taskbars.first().is_some_and(|t| has_island(t.hwnd))
    }

    /// Send every taskbar the look of its monitor (only what changed since last time).
    pub fn apply(&mut self, look_for: impl Fn(HMONITOR) -> Look) {
        if self.ttb_running {
            return;
        }
        let Some(tap) = self.tap else {
            return;
        };
        for tb in &self.taskbars {
            let want = wire(&look_for(tb.monitor));
            let key = tb.hwnd.0 as isize;
            if self.sent.iter().any(|(k, l)| *k == key && *l == want) {
                continue;
            }
            let mut cmd = command(proto::OP_SET);
            cmd.taskbar = key as u64;
            cmd.look = want;
            if !send(tap, &cmd) {
                self.tap = None;
                self.sent.clear();
                return;
            }
            self.sent.retain(|(k, _)| *k != key);
            self.sent.push((key, want));
        }
    }

    /// Every taskbar back to the Windows default (the TAP stays loaded, ready for later).
    pub fn restore_all(&mut self) {
        if let Some(tap) = self.tap {
            send(tap, &command(proto::OP_RESTORE_ALL));
        }
        self.sent.clear();
    }

    /// rustbar is exiting.
    pub fn shutdown(&mut self) {
        self.restore_all();
        if let Some((mut child, _)) = self.helper.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    /// Read-only report for `--audit-taskbar` (never loads anything into explorer).
    pub fn audit(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("taskbar styling: {}\n", if self.enabled { "enabled" } else { "disabled" }));
        if !self.enabled {
            return out;
        }
        match &self.dll {
            Some(p) => out.push_str(&format!("TAP dll: {}\n", p.display())),
            None => out.push_str(&format!("TAP dll: unavailable ({})\n", self.status)),
        }
        out.push_str(&format!(
            "TranslucentTB running: {}\n",
            if process_running(TTB_PROCESS) { "yes (rustbar stands aside while it runs)" } else { "no" }
        ));
        let pid = self.taskbars.first().map(|t| window_pid(t.hwnd)).unwrap_or(0);
        out.push_str(&format!("explorer.exe pid: {pid}\n"));
        for tb in &self.taskbars {
            out.push_str(&format!(
                "  taskbar {:#x} {} on monitor {}{}\n",
                tb.hwnd.0 as usize,
                class_name(tb.hwnd),
                monitor_text(tb.monitor),
                if has_island(tb.hwnd) { "" } else { " (no XAML island: not a Windows 11 taskbar?)" }
            ));
        }
        let taps = tap_windows(pid);
        if taps.is_empty() {
            out.push_str("TAP in explorer.exe: not loaded (rustbar loads it on start)\n");
        }
        for (hwnd, title) in taps {
            let whose = if title.eq_ignore_ascii_case(&self.dll_name) { "this build" } else { "another build" };
            out.push_str(&format!("TAP in explorer.exe: {title} ({whose}, window {:#x})\n", hwnd.0 as usize));
        }
        out
    }
}

/// Look → wire format (fields the accent does not use are zeroed so they never cause a resend).
/// TranslucentTB's blur radius maps to a Gaussian standard deviation of radius / 3.
fn wire(look: &Look) -> proto::Look {
    proto::Look {
        accent: match look.accent {
            Accent::Normal => proto::ACCENT_NORMAL,
            Accent::Opaque => proto::ACCENT_OPAQUE,
            Accent::Clear => proto::ACCENT_CLEAR,
            Accent::Blur => proto::ACCENT_BLUR,
            Accent::Acrylic => proto::ACCENT_ACRYLIC,
        },
        argb: if look.accent == Accent::Normal { 0 } else { look.argb },
        blur_amount: if look.accent == Accent::Blur {
            (look.blur_radius / 3.0).max(0.0)
        } else {
            0.0
        },
        show_line: look.show_line as u32,
    }
}

// ───────────────────── DLL copy ─────────────────────

fn local_dir() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("rustbar"))
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

fn prepare_dll() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let src = exe.with_file_name(DLL_NAME);
    let bytes =
        std::fs::read(&src).map_err(|_| format!("{DLL_NAME} not found next to rustbar.exe"))?;
    let dir = local_dir().ok_or("LOCALAPPDATA is not set")?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let name = format!("rustbar_tap-{:016x}.dll", fnv1a64(&bytes));
    let dst = dir.join(&name);
    if !std::fs::metadata(&dst).is_ok_and(|m| m.len() == bytes.len() as u64) {
        std::fs::write(&dst, &bytes).map_err(|e| format!("cannot write {}: {e}", dst.display()))?;
    }
    // Copies of older builds: the ones explorer still has loaded stay locked, which is fine.
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for e in entries.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if n.starts_with("rustbar_tap-") && n.ends_with(".dll") && n != name {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    Ok(dst)
}

// ───────────────────── Loader (helper process) ─────────────────────

fn spawn_helper(pid: u32, dll: &Path) -> std::io::Result<Child> {
    Command::new(std::env::current_exe()?)
        .arg(INJECT_ARG)
        .arg(pid.to_string())
        .arg(dll)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
}

type InitializeXamlDiagnosticsEx =
    unsafe extern "system" fn(PCWSTR, u32, PCWSTR, PCWSTR, GUID, PCWSTR) -> HRESULT;

/// `rustbar.exe --tap-inject <explorer pid> <dll path>`: load the TAP, exit code = HRESULT.
pub fn run_inject(args: &[String]) -> i32 {
    let pid = args.first().and_then(|p| p.parse::<u32>().ok());
    let (Some(pid), Some(dll)) = (pid, args.get(1)) else {
        return E_INVALIDARG.0;
    };
    let init = unsafe {
        let Ok(xaml) =
            LoadLibraryExW(w!("Windows.UI.Xaml.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)
        else {
            return E_FAIL.0;
        };
        let Some(f) = GetProcAddress(xaml, s!("InitializeXamlDiagnosticsEx")) else {
            return E_FAIL.0;
        };
        std::mem::transmute::<unsafe extern "system" fn() -> isize, InitializeXamlDiagnosticsEx>(f)
    };
    let mut last = E_FAIL;
    for i in 1..=ENDPOINTS {
        let dll = dll.clone();
        // XAML Diagnostics initializes once per thread: one fresh thread per endpoint.
        let hr = std::thread::spawn(move || unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let endpoint = HSTRING::from(format!("VisualDiagConnection{i}"));
            let dll = HSTRING::from(dll);
            let hr = init(
                PCWSTR(endpoint.as_ptr()),
                pid,
                PCWSTR::null(),
                PCWSTR(dll.as_ptr()),
                GUID::from_u128(proto::CLSID_TAP),
                PCWSTR::null(),
            );
            CoUninitialize();
            hr
        })
        .join()
        .unwrap_or(E_FAIL);
        if hr.is_ok() {
            return 0;
        }
        last = hr;
    }
    last.0
}

// ───────────────────── Windows & processes ─────────────────────

fn enum_taskbars() -> Vec<Taskbar> {
    let mut out = Vec::new();
    let mut add = |hwnd: HWND| {
        let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        out.push(Taskbar { hwnd, monitor });
    };
    unsafe {
        if let Ok(h) = FindWindowW(w!("Shell_TrayWnd"), PCWSTR::null()) {
            add(h);
        }
        let mut after = None;
        while let Ok(h) = FindWindowExW(None, after, w!("Shell_SecondaryTrayWnd"), PCWSTR::null()) {
            add(h);
            after = Some(h);
        }
    }
    out
}

fn has_island(taskbar: HWND) -> bool {
    unsafe { FindWindowExW(Some(taskbar), None, ISLAND_CLASS, PCWSTR::null()) }.is_ok()
}

/// Command windows of rustbar TAPs inside process `pid`, with their titles (= DLL file names).
fn tap_windows(pid: u32) -> Vec<(HWND, String)> {
    let mut out = Vec::new();
    if pid == 0 {
        return out;
    }
    let class = HSTRING::from(proto::WINDOW_CLASS);
    let mut after = None;
    while let Ok(h) = unsafe { FindWindowExW(Some(HWND_MESSAGE), after, &class, PCWSTR::null()) } {
        after = Some(h);
        if window_pid(h) == pid {
            out.push((h, window_text(h)));
        }
    }
    out
}

/// A command signed with our process id.
fn command(op: u32) -> proto::Command {
    proto::Command {
        owner_pid: unsafe { GetCurrentProcessId() },
        ..proto::Command::new(op)
    }
}

fn send(hwnd: HWND, cmd: &proto::Command) -> bool {
    let bytes = cmd.to_bytes();
    let cds = COPYDATASTRUCT {
        dwData: proto::COPYDATA_TAG,
        cbData: bytes.len() as u32,
        lpData: bytes.as_ptr() as *mut c_void,
    };
    let mut result = 0usize;
    let ok = unsafe {
        SendMessageTimeoutW(
            hwnd,
            WM_COPYDATA,
            WPARAM(0),
            LPARAM(&cds as *const COPYDATASTRUCT as isize),
            SMTO_ABORTIFHUNG | SMTO_ERRORONEXIT,
            SEND_TIMEOUT_MS,
            Some(&mut result),
        )
    };
    ok.0 != 0 && result == 1
}

fn window_pid(hwnd: HWND) -> u32 {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    pid
}

fn window_text(hwnd: HWND) -> String {
    let mut buf = [0u16; 260];
    let n = unsafe { GetWindowTextW(hwnd, &mut buf) }.max(0) as usize;
    String::from_utf16_lossy(&buf[..n.min(buf.len())])
}

fn class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 64];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) }.max(0) as usize;
    String::from_utf16_lossy(&buf[..n.min(buf.len())])
}

fn monitor_text(m: HMONITOR) -> String {
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !unsafe { GetMonitorInfoW(m, &mut mi) }.as_bool() {
        return "?".into();
    }
    let RECT { left, top, right, bottom } = mi.rcMonitor;
    format!("({left},{top})-({right},{bottom})")
}

fn process_running(exe: &str) -> bool {
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return false;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut found = false;
        let mut more = Process32FirstW(snap, &mut entry).is_ok();
        while more {
            let len = entry.szExeFile.iter().position(|c| *c == 0).unwrap_or(entry.szExeFile.len());
            if String::from_utf16_lossy(&entry.szExeFile[..len]).eq_ignore_ascii_case(exe) {
                found = true;
                break;
            }
            more = Process32NextW(snap, &mut entry).is_ok();
        }
        let _ = CloseHandle(snap);
        found
    }
}

// ───────────────────── Log ─────────────────────

/// Shares %LOCALAPPDATA%\rustbar\tap.log with the TAP, so one file tells the whole story.
fn log(msg: &str) {
    let Some(dir) = local_dir() else {
        return;
    };
    let t = unsafe { GetLocalTime() };
    let line = format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03} [rustbar] {msg}\n",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds
    );
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("tap.log")) {
        let _ = f.write_all(line.as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crash_guard_stops_a_crash_loop_only() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);

        // Explorer dies within seconds of every load: the third time is the last.
        let mut g = CrashGuard::default();
        assert!(g.allows(10, at(0)));
        g.loading(10, at(0));
        assert!(g.allows(10, at(5)), "still the same explorer");
        assert!(g.allows(11, at(8)));
        g.loading(11, at(8));
        assert!(g.allows(12, at(16)));
        g.loading(12, at(16));
        assert!(!g.allows(13, at(24)));
        assert!(!g.allows(13, at(999)), "stays off until rustbar restarts");

        // One that lived long enough starts the count again.
        let mut g = CrashGuard::default();
        g.loading(1, at(0));
        assert!(g.allows(2, at(5)));
        g.loading(2, at(5));
        assert!(g.allows(3, at(10)));
        g.loading(3, at(10));
        assert!(g.allows(4, at(10 + 3600)));
        g.loading(4, at(3610));
        assert!(g.allows(5, at(3615)));

        // Explorer restarts we did not load into never count.
        let mut g = CrashGuard::default();
        assert!((1..20).all(|pid| g.allows(pid, at(pid as u64))));
    }

    #[test]
    fn maps_looks_to_the_wire_format() {
        let look = Look {
            accent: Accent::Blur,
            argb: 0x4000_0000,
            blur_radius: 9.0,
            show_line: false,
        };
        let w = wire(&look);
        assert_eq!(w.accent, proto::ACCENT_BLUR);
        assert_eq!(w.argb, 0x4000_0000);
        assert_eq!(w.blur_amount, 3.0, "TranslucentTB divides blur_radius by 3");
        assert_eq!(w.show_line, 0);
        assert_eq!(wire(&Look::NORMAL), proto::Look::DEFAULT);
        assert_eq!(fnv1a64(b""), 0xcbf2_9ce4_8422_2325);
        assert_ne!(fnv1a64(b"a"), fnv1a64(b"b"));
    }
}
