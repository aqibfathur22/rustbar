// backdrop.rs — TranslucentTB-style states: which look (normal / clear / opaque / blur / acrylic)
// each monitor's taskbar — and optionally rustbar's own bar — should have right now.
//
// Model reverse-engineered from TranslucentTB 2026.x (ExplorerHooks.dll, ExplorerTAP.dll):
//   * One look per monitor, picked by a state machine:
//       start opened > maximised window > visible window > desktop
//   * The Windows 11 taskbar gets its look from inside explorer.exe (taskbar.rs + tap/).
//   * rustbar's own bars (`apply_to_bar`) use DWM accents: SetWindowCompositionAttribute.
// Adapted for rustbar's per-pixel-alpha layered window (verified on Windows 11 build 26200):
//   * blur / acrylic must use AccentFlags = 0 — flag 2 (TranslucentTB's value) renders solid black;
//   * the tint for clear / opaque / blur is painted by our own renderer, acrylic tints via DWM.
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use windows::core::{s, w, BOOL};
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, HMONITOR, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::Shell::{AppVisibility, IAppVisibility};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetAncestor, GetClassNameW, GetForegroundWindow, GetWindowLongPtrW,
    GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible, IsZoomed,
    SetTimer, CHILDID_SELF, EVENT_OBJECT_CLOAKED, EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE,
    EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_UNCLOAKED, EVENT_SYSTEM_FOREGROUND,
    EVENT_SYSTEM_MINIMIZEEND, EVENT_SYSTEM_MINIMIZESTART, GA_ROOT, GWL_EXSTYLE, OBJID_WINDOW,
    WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WS_EX_APPWINDOW, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW,
};

use crate::config::{TaskbarConfig, TaskbarState};

/// One-shot timer (on the first bar window) armed by WinEvent hooks.
pub const TIMER_BACKDROP: usize = 1002;
/// Window events are coalesced into one refresh this long after the first of a burst.
const COALESCE_MS: u32 = 60;
/// One-shot follow-up redraw after an accent change. DWM sometimes drops an UpdateLayeredWindow
/// frame that lands right after SetWindowCompositionAttribute (measured: ~15% of clear->blur
/// switches kept the old frame until the next 1 s tick); a second frame shortly after fixes it.
pub const TIMER_BACKDROP_SETTLE: usize = 1003;
pub const SETTLE_MS: u32 = 50;
/// Back-off before re-creating IAppVisibility (e.g. while explorer.exe restarts).
const APP_VIS_RETRY: Duration = Duration::from_secs(30);

const WCA_ACCENT_POLICY: u32 = 19;
const ACCENT_DISABLED: u32 = 0;
const ACCENT_ENABLE_BLURBEHIND: u32 = 3;
const ACCENT_ENABLE_ACRYLICBLURBEHIND: u32 = 4;

/// Shell windows that are always "visible" but never count as user windows.
const SHELL_CLASSES: [&str; 4] = ["Progman", "WorkerW", "Shell_TrayWnd", "Shell_SecondaryTrayWnd"];

// ───────────────────── Look model ─────────────────────

/// Same accent names as TranslucentTB's settings.json.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Accent {
    Normal,
    Opaque,
    Clear,
    Blur,
    Acrylic,
}

impl Accent {
    pub fn parse(s: &str) -> Accent {
        match s.trim().to_ascii_lowercase().as_str() {
            "opaque" => Accent::Opaque,
            "clear" => Accent::Clear,
            "blur" => Accent::Blur,
            "acrylic" => Accent::Acrylic,
            _ => Accent::Normal,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Accent::Normal => "normal",
            Accent::Opaque => "opaque",
            Accent::Clear => "clear",
            Accent::Blur => "blur",
            Accent::Acrylic => "acrylic",
        }
    }
}

/// How a taskbar (or bar) should look: accent + tint (straight-alpha 0xAARRGGBB) + extras.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Look {
    pub accent: Accent,
    pub argb: u32,
    /// TranslucentTB's blur_radius (accent = blur on the taskbar).
    pub blur_radius: f32,
    /// Keep the thin line along the taskbar edge.
    pub show_line: bool,
}

impl Look {
    pub const NORMAL: Look = Look {
        accent: Accent::Normal,
        argb: 0,
        blur_radius: 9.0,
        show_line: true,
    };

    /// Strip background the renderer paints under the containers (None = theme background).
    pub fn fill(&self) -> Option<u32> {
        match self.accent {
            Accent::Normal => None,
            Accent::Opaque => Some(self.argb | 0xFF00_0000),
            Accent::Clear | Accent::Blur => Some(self.argb),
            // Acrylic is tinted by DWM itself (GradientColor).
            Accent::Acrylic => Some(0),
        }
    }

    /// (AccentState, AccentFlags, GradientColor as ABGR) for SetWindowCompositionAttribute.
    pub fn accent_policy(&self) -> (u32, u32, u32) {
        match self.accent {
            Accent::Blur => (ACCENT_ENABLE_BLURBEHIND, 0, 0),
            Accent::Acrylic => {
                // Acrylic misbehaves with a fully transparent tint (same fix as TranslucentTB).
                let argb = if self.argb >> 24 == 0 {
                    self.argb | 0x0100_0000
                } else {
                    self.argb
                };
                (ACCENT_ENABLE_ACRYLICBLURBEHIND, 0, argb_to_abgr(argb))
            }
            _ => (ACCENT_DISABLED, 0, 0),
        }
    }

    pub fn describe(&self) -> String {
        let mut s = format!("{} #{:08X}", self.accent.as_str(), self.argb);
        if self.accent == Accent::Blur {
            s.push_str(&format!(" radius {}", self.blur_radius));
        }
        if !self.show_line {
            s.push_str(", no line");
        }
        s
    }
}

/// Look for each state; `None` = state disabled (falls through to the next one).
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct StateTable {
    pub desktop: Look,
    pub visible: Option<Look>,
    pub maximized: Option<Look>,
    pub start: Option<Look>,
}

/// What is on a monitor right now.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Detected {
    pub visible: bool,
    pub maximized: bool,
    pub start: bool,
}

impl StateTable {
    /// TranslucentTB's priority order (battery saver / search / task view states are not mirrored).
    pub fn pick(&self, d: Detected) -> (&'static str, Look) {
        if d.start {
            if let Some(a) = self.start {
                return ("start_opened", a);
            }
        }
        if d.maximized {
            if let Some(a) = self.maximized {
                return ("maximized_window", a);
            }
        }
        if d.maximized || d.visible {
            if let Some(a) = self.visible {
                return ("visible_window", a);
            }
        }
        ("desktop", self.desktop)
    }

    pub fn from_config(cfg: &TaskbarConfig) -> StateTable {
        let conv = |st: &TaskbarState| Look {
            accent: Accent::parse(&st.accent),
            argb: argb_from_rustbar_hex(&st.color).unwrap_or(0),
            blur_radius: st.blur_radius.max(0.0),
            show_line: st.show_line,
        };
        let opt = |st: &TaskbarState| st.enabled.then(|| conv(st));
        StateTable {
            desktop: conv(&cfg.desktop),
            visible: opt(&cfg.visible_window),
            maximized: opt(&cfg.maximized_window),
            start: opt(&cfg.start_opened),
        }
    }
}

// ───────────────────── Colors ─────────────────────

fn argb_to_abgr(argb: u32) -> u32 {
    (argb & 0xFF00_FF00) | ((argb >> 16) & 0xFF) | ((argb & 0xFF) << 16)
}

/// rustbar color: "#RRGGBB" or "#AARRGGBB".
pub fn argb_from_rustbar_hex(s: &str) -> Option<u32> {
    let h = s.trim().trim_start_matches('#');
    let v = u32::from_str_radix(h, 16).ok()?;
    match h.len() {
        6 => Some(0xFF00_0000 | v),
        8 => Some(v),
        _ => None,
    }
}

// ───────────────────── Manager ─────────────────────

pub struct Backdrop {
    /// Something wants looks: the taskbar (`enabled`) and/or the bars (`apply_to_bar`).
    active: bool,
    table: StateTable,
    /// Start-menu (launcher) visibility; re-created after explorer restarts.
    app_vis: Option<IAppVisibility>,
    app_vis_retry: Option<Instant>,
    hooks: Vec<HWINEVENTHOOK>,
}

/// Needs COM initialised on the calling (UI) thread.
fn create_app_visibility() -> Option<IAppVisibility> {
    unsafe { CoCreateInstance(&AppVisibility, None, CLSCTX_ALL).ok() }
}

impl Backdrop {
    pub fn new(cfg: &TaskbarConfig) -> Self {
        let active = cfg.enabled || cfg.apply_to_bar;
        Self {
            active,
            table: StateTable::from_config(cfg),
            app_vis: if active { create_app_visibility() } else { None },
            app_vis_retry: None,
            hooks: Vec::new(),
        }
    }

    pub fn active(&self) -> bool {
        self.active
    }

    /// Look for each monitor (same order as `monitors`).
    pub fn evaluate(&mut self, monitors: &[HMONITOR]) -> Vec<Look> {
        if !self.active {
            return vec![Look::NORMAL; monitors.len()];
        }
        let table = self.table;
        let found = self.detect(monitors, None);
        found.into_iter().map(|d| table.pick(d).1).collect()
    }

    /// Some(open) while IAppVisibility works, None while it is unavailable.
    fn launcher_visible(&mut self) -> Option<bool> {
        if self.app_vis.is_none() {
            if self.app_vis_retry.is_some_and(|t| Instant::now() < t) {
                return None;
            }
            self.app_vis = create_app_visibility();
        }
        let res = match &self.app_vis {
            Some(v) => unsafe { v.IsLauncherVisible() }.ok().map(|b| b.as_bool()),
            None => None,
        };
        if res.is_none() {
            // Creation failed or the proxy died with explorer.exe: rebuild on a later tick.
            self.app_vis = None;
            self.app_vis_retry = Some(Instant::now() + APP_VIS_RETRY);
        }
        res
    }

    fn detect(&mut self, hmons: &[HMONITOR], log: Option<&mut Vec<String>>) -> Vec<Detected> {
        let mut scan = Scan {
            hmons,
            found: vec![Detected::default(); hmons.len()],
            own_pid: unsafe { GetCurrentProcessId() },
            log,
        };
        unsafe {
            let _ = EnumWindows(Some(enum_proc), LPARAM(&mut scan as *mut Scan as isize));
        }
        if self.launcher_visible() == Some(true) {
            let fg = unsafe { GetForegroundWindow() };
            let fg_mon = unsafe { MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST) };
            let idx = hmons.iter().position(|m| *m == fg_mon);
            for (i, d) in scan.found.iter_mut().enumerate() {
                if idx.is_none() || idx == Some(i) {
                    d.start = true;
                }
            }
        }
        scan.found
    }

    /// Instant re-evaluation on window show/hide/move/minimize/cloak/foreground changes.
    pub fn install_hooks(&mut self, notify: HWND) {
        if !self.active || !self.hooks.is_empty() {
            return;
        }
        NOTIFY_HWND.store(notify.0 as isize, Ordering::Relaxed);
        let ranges = [
            (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
            (EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND),
            (EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE),
            (EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_LOCATIONCHANGE),
            (EVENT_OBJECT_CLOAKED, EVENT_OBJECT_UNCLOAKED),
        ];
        for (lo, hi) in ranges {
            let h = unsafe {
                SetWinEventHook(
                    lo,
                    hi,
                    None,
                    Some(win_event_proc),
                    0,
                    0,
                    WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
                )
            };
            if !h.0.is_null() {
                self.hooks.push(h);
            }
        }
    }
}

impl Drop for Backdrop {
    fn drop(&mut self) {
        NOTIFY_HWND.store(0, Ordering::Relaxed);
        PENDING.store(false, Ordering::Relaxed);
        for h in self.hooks.drain(..) {
            unsafe {
                let _ = UnhookWinEvent(h);
            }
        }
    }
}

static NOTIFY_HWND: AtomicIsize = AtomicIsize::new(0);
/// A refresh is already scheduled: later events ride along instead of pushing it back.
static PENDING: AtomicBool = AtomicBool::new(false);

/// Call when TIMER_BACKDROP fires, right before re-evaluating.
pub fn timer_fired() {
    PENDING.store(false, Ordering::Relaxed);
}

unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _thread: u32,
    _time: u32,
) {
    if id_object != OBJID_WINDOW.0 || id_child != CHILDID_SELF as i32 {
        return;
    }
    // Only top-level windows matter (a destroyed window can no longer be queried).
    if event != EVENT_OBJECT_DESTROY && !hwnd.0.is_null() && unsafe { GetAncestor(hwnd, GA_ROOT) } != hwnd {
        return;
    }
    let n = NOTIFY_HWND.load(Ordering::Relaxed);
    // Throttle, not debounce: the first event of a burst schedules a refresh COALESCE_MS later and
    // events after that refresh schedule the next one, so drags/animations never postpone the
    // update and the final state is always picked up.
    if n != 0 && !PENDING.swap(true, Ordering::Relaxed) {
        let id = unsafe { SetTimer(Some(HWND(n as *mut c_void)), TIMER_BACKDROP, COALESCE_MS, None) };
        if id == 0 {
            PENDING.store(false, Ordering::Relaxed);
        }
    }
}

struct Scan<'a> {
    hmons: &'a [HMONITOR],
    found: Vec<Detected>,
    own_pid: u32,
    log: Option<&'a mut Vec<String>>,
}

unsafe extern "system" fn enum_proc(hwnd: HWND, lp: LPARAM) -> BOOL {
    let scan = unsafe { &mut *(lp.0 as *mut Scan) };
    if let Some(maximized) = unsafe { classify(hwnd, scan.own_pid) } {
        let mon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        if let Some(i) = scan.hmons.iter().position(|m| *m == mon) {
            let d = &mut scan.found[i];
            if maximized {
                d.maximized = true;
            } else {
                d.visible = true;
            }
            if let Some(log) = scan.log.as_deref_mut() {
                log.push(format!(
                    "  [monitor {i}] {:<9} {:<28} \"{}\"",
                    if maximized { "maximized" } else { "visible" },
                    class_name(hwnd),
                    window_title(hwnd)
                ));
            }
        }
    }
    BOOL(1)
}

/// TranslucentTB's `is_user_window` (visible, not tool/no-activate, top-level, not cloaked,
/// i.e. on the current virtual desktop) plus: not minimized, not ours, not a shell window.
/// Returns Some(is_maximized) for windows that count.
unsafe fn classify(hwnd: HWND, own_pid: u32) -> Option<bool> {
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return None;
        }
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        if ex & WS_EX_TOOLWINDOW.0 != 0 {
            return None;
        }
        if ex & WS_EX_NOACTIVATE.0 != 0 && ex & WS_EX_APPWINDOW.0 == 0 {
            return None;
        }
        if GetAncestor(hwnd, GA_ROOT) != hwnd {
            return None;
        }
        let mut cloaked: u32 = 0;
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut c_void,
            std::mem::size_of::<u32>() as u32,
        )
        .is_ok()
            && cloaked != 0
        {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == own_pid {
            return None;
        }
        if SHELL_CLASSES.contains(&class_name(hwnd).as_str()) {
            return None;
        }
        let mut rc = RECT::default();
        if GetWindowRect(hwnd, &mut rc).is_err() || rc.right <= rc.left || rc.bottom <= rc.top {
            return None;
        }
        Some(IsZoomed(hwnd).as_bool())
    }
}

fn class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 128];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) } as usize;
    String::from_utf16_lossy(&buf[..n.min(buf.len())])
}

fn window_title(hwnd: HWND) -> String {
    let mut buf = [0u16; 128];
    let n = unsafe { GetWindowTextW(hwnd, &mut buf) } as usize;
    let t = String::from_utf16_lossy(&buf[..n.min(buf.len())]);
    let mut out: String = t.chars().take(48).collect();
    if t.chars().count() > 48 {
        out.push('…');
    }
    out
}

// ───────────────────── DWM accent ─────────────────────

#[repr(C)]
struct AccentPolicy {
    accent_state: u32,
    accent_flags: u32,
    gradient_color: u32,
    animation_id: u32,
}

#[repr(C)]
struct WindowCompositionAttribData {
    attrib: u32,
    pv_data: *mut c_void,
    cb_data: usize,
}

type SwcaFn = unsafe extern "system" fn(HWND, *mut WindowCompositionAttribData) -> BOOL;

/// Undocumented user32!SetWindowCompositionAttribute (resolved once, like TranslucentTB does).
fn swca() -> Option<SwcaFn> {
    static FN: OnceLock<usize> = OnceLock::new();
    let addr = *FN.get_or_init(|| unsafe {
        GetModuleHandleW(w!("user32.dll"))
            .ok()
            .and_then(|m| GetProcAddress(m, s!("SetWindowCompositionAttribute")))
            .map(|f| f as usize)
            .unwrap_or(0)
    });
    (addr != 0).then(|| unsafe { std::mem::transmute::<usize, SwcaFn>(addr) })
}

/// Apply the DWM accent for a look to a bar window.
pub fn apply(hwnd: HWND, look: &Look) -> bool {
    let Some(f) = swca() else {
        return false;
    };
    let (state, flags, color) = look.accent_policy();
    let mut policy = AccentPolicy {
        accent_state: state,
        accent_flags: flags,
        gradient_color: color,
        animation_id: 0,
    };
    let mut data = WindowCompositionAttribData {
        attrib: WCA_ACCENT_POLICY,
        pv_data: &mut policy as *mut AccentPolicy as *mut c_void,
        cb_data: std::mem::size_of::<AccentPolicy>(),
    };
    unsafe { f(hwnd, &mut data).as_bool() }
}

// ───────────────────── Audit ─────────────────────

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

/// Human-readable report: state table, counted windows, chosen state per target (taskbar / bar).
pub fn run_audit_report(cfg: &TaskbarConfig, targets: &[(String, HMONITOR)]) -> String {
    let mut bd = Backdrop::new(cfg);
    let mut out = String::new();
    out.push_str(&format!(
        "looks for: {}{}\n",
        if cfg.enabled { "the Windows taskbar" } else { "-" },
        if cfg.apply_to_bar { " + rustbar's bars" } else { "" }
    ));
    let t = bd.table;
    let opt = |a: Option<Look>| a.map(|a| a.describe()).unwrap_or_else(|| "disabled".into());
    out.push_str(&format!(
        "state table (rustbar.toml [taskbar]):\n  desktop          {}\n  visible_window   {}\n  maximized_window {}\n  start_opened     {}\n",
        t.desktop.describe(),
        opt(t.visible),
        opt(t.maximized),
        opt(t.start)
    ));
    let start = match bd.launcher_visible() {
        Some(true) => "open",
        Some(false) => "closed",
        None => "unavailable (IAppVisibility)",
    };
    out.push_str(&format!(
        "start menu: {start}\nSetWindowCompositionAttribute: {}\n",
        if swca().is_some() { "available" } else { "missing" }
    ));
    let mut hmons: Vec<HMONITOR> = Vec::new();
    for (_, m) in targets {
        if !hmons.contains(m) {
            hmons.push(*m);
        }
    }
    for (i, m) in hmons.iter().enumerate() {
        out.push_str(&format!("monitor {i}: {}\n", monitor_text(*m)));
    }
    out.push_str("counted windows:\n");
    let mut log = Vec::new();
    let found = bd.detect(&hmons, Some(&mut log));
    if log.is_empty() {
        out.push_str("  (none)\n");
    }
    for l in log {
        out.push_str(&l);
        out.push('\n');
    }
    for (label, m) in targets {
        let i = hmons.iter().position(|x| x == m).unwrap_or(0);
        let (state, look) = t.pick(found[i]);
        out.push_str(&format!("{label} on monitor {i}: state={state} -> {}\n", look.describe()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn look(accent: Accent, argb: u32) -> Look {
        Look { accent, argb, ..Look::NORMAL }
    }

    #[test]
    fn builds_state_table_from_config_and_parses_colors() {
        let cfg: TaskbarConfig = toml::from_str(
            "desktop = { accent = \"clear\", color = \"#00000000\", show_line = false }\n\
             visible_window = { accent = \"blur\", color = \"#40102030\", blur_radius = 12 }\n\
             maximized_window = { enabled = false, accent = \"opaque\" }\n",
        )
        .unwrap();
        let t = StateTable::from_config(&cfg);
        assert_eq!(t.desktop, Look { show_line: false, ..look(Accent::Clear, 0) });
        assert_eq!(
            t.visible,
            Some(Look { blur_radius: 12.0, ..look(Accent::Blur, 0x4010_2030) })
        );
        assert_eq!(t.maximized, None, "disabled states fall through");
        assert_eq!(t.start, None, "start_opened is off unless configured");
        assert_eq!(argb_from_rustbar_hex("#80112233"), Some(0x8011_2233));
        assert_eq!(argb_from_rustbar_hex("#112233"), Some(0xFF11_2233));
        assert_eq!(argb_from_rustbar_hex("nope"), None);
    }

    #[test]
    fn picks_state_in_translucenttb_priority_order() {
        let t = StateTable {
            desktop: look(Accent::Clear, 0),
            visible: Some(look(Accent::Blur, 0)),
            maximized: Some(look(Accent::Opaque, 0)),
            start: Some(look(Accent::Acrylic, 0)),
        };
        let d = |visible, maximized, start| Detected { visible, maximized, start };
        assert_eq!(t.pick(d(false, false, false)).0, "desktop");
        assert_eq!(t.pick(d(true, false, false)).0, "visible_window");
        assert_eq!(t.pick(d(true, true, false)).0, "maximized_window");
        assert_eq!(t.pick(d(true, true, true)).0, "start_opened");
        // Disabled maximized state falls back to the visible-window look (TranslucentTB rule).
        let t2 = StateTable { maximized: None, ..t };
        assert_eq!(t2.pick(d(false, true, false)), ("visible_window", look(Accent::Blur, 0)));
    }

    #[test]
    fn maps_accents_for_layered_windows() {
        // Blur/acrylic must use AccentFlags 0 on layered windows; acrylic alpha is bumped to >= 1.
        assert_eq!(look(Accent::Blur, 0x4000_0000).accent_policy(), (3, 0, 0));
        assert_eq!(look(Accent::Acrylic, 0x0011_2233).accent_policy(), (4, 0, 0x0133_2211));
        assert_eq!(look(Accent::Clear, 0x2000_0000).accent_policy(), (0, 0, 0));
        // Tint is painted by the renderer for clear/opaque/blur.
        assert_eq!(look(Accent::Blur, 0x4000_0000).fill(), Some(0x4000_0000));
        assert_eq!(look(Accent::Opaque, 0x0012_3456).fill(), Some(0xFF12_3456));
        assert_eq!(look(Accent::Acrylic, 0x8012_3456).fill(), Some(0));
        assert_eq!(Look::NORMAL.fill(), None);
    }
}
