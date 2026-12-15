// main.rs — rustbar: clear 3-container monochrome status bar, per-monitor fullscreen hide,
// English popups (Calendar, Weather, Storage, Audio Mixer/EQ, Notes, Downloads)
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod backdrop;
mod calendar;
mod config;
mod downloads;
mod eq;
mod gfx;
mod holidays;
mod metrics;
mod notes;
mod popup;
mod renderer;
mod taskbar;
mod temp;
mod weather;

/// Wire format shared with rustbar_tap.dll (the tap/ crate).
#[path = "../tap/src/proto.rs"]
mod tap_proto;

use std::sync::{
    atomic::{AtomicU32, Ordering},
    Arc, Mutex,
};
use std::time::SystemTime;
use windows::{
    core::*,
    Win32::{
        Foundation::*,
        Graphics::{
            Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS},
            Gdi::{
                EnumDisplayMonitors, GetMonitorInfoW, MonitorFromRect, MonitorFromWindow,
                ValidateRect, HBRUSH, HDC, HMONITOR, MONITORINFO, MONITOR_DEFAULTTONEAREST,
            },
        },
        System::{
            Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED},
            LibraryLoader::GetModuleHandleW,
        },
        UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2},
        UI::{
            Shell::{
                SHAppBarMessage, SHQueryUserNotificationState, ABE_BOTTOM, ABE_TOP, ABN_POSCHANGED,
                ABM_NEW, ABM_QUERYPOS, ABM_REMOVE, ABM_SETPOS, APPBARDATA, QUNS_PRESENTATION_MODE,
                QUNS_RUNNING_D3D_FULL_SCREEN,
            },
            WindowsAndMessaging::*,
        },
    },
};

use config::BarConfig;
use metrics::Metrics;

const TIMER_REFRESH: usize = 1001; // 1 s — metrics + fullscreen + layered redraw
/// Fast one-shot follow-up while the taskbar TAP is being loaded into explorer.exe.
const TIMER_TASKBAR: usize = 1004;
const TASKBAR_POLL_MS: u32 = 150;
const WM_APP_CLOCK_TICK: u32 = WM_APP + 3;
const CLASS_NAME: PCWSTR = w!("RustBarClass");

static APBAR_CB_MSG: AtomicU32 = AtomicU32::new(0);
/// Broadcast by explorer.exe when it (re)creates the taskbar, e.g. after a restart.
static TASKBAR_CREATED_MSG: AtomicU32 = AtomicU32::new(0);

struct BarWin {
    hwnd: HWND,
    renderer: renderer::Renderer,
    appbar: APPBARDATA,
    registered: bool,
    mon: RECT,
    hits: Vec<renderer::Hit>,
    hidden: bool,
    fs_streak: u8,
    last: Option<RECT>,
    /// Look currently applied with `apply_to_bar` (None = not applied yet / must be re-applied).
    appearance: Option<backdrop::Look>,
}

struct AppGlobal {
    cfg: BarConfig,
    metrics: Arc<Mutex<Metrics>>,
    weather: weather::Weather,
    downloads: downloads::Downloads,
    backdrop: backdrop::Backdrop,
    taskbar: taskbar::TaskbarCtl,
    bars: Vec<BarWin>,
    clock_watcher: Option<metrics::ClockWatcher>,
    cal_popup: Option<HWND>,
    note_popup: Option<HWND>,
    disk_popup: Option<HWND>,
    vol_popup: Option<HWND>,
    weather_popup: Option<HWND>,
    dl_popup: Option<HWND>,
    note_preview: String,
    notes_mtime: Option<SystemTime>,
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    // Helper process that loads rustbar_tap.dll into explorer.exe (see taskbar.rs).
    if args.get(1).map(String::as_str) == Some(taskbar::INJECT_ARG) {
        std::process::exit(taskbar::run_inject(&args[2..]));
    }
    let cfg = config::load();
    if args.iter().any(|a| a == "--audit-temp") {
        let report = temp::run_audit_report(&cfg.cpu);
        print!("{report}");
        let out_path = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("rustbar-temp-audit.txt")))
            .unwrap_or_else(|| std::path::PathBuf::from("rustbar-temp-audit.txt"));
        if std::fs::write(&out_path, &report).is_err() {
            let _ = std::fs::write("rustbar-temp-audit.txt", &report);
        }
        return Ok(());
    }
    if args.iter().any(|a| a == "--audit-taskbar") {
        let report = unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let ctl = taskbar::TaskbarCtl::new(&cfg.taskbar);
            let mut targets: Vec<(String, HMONITOR)> = ctl
                .taskbars()
                .iter()
                .map(|t| (format!("taskbar {:#x}", t.hwnd.0 as usize), t.monitor))
                .collect();
            if cfg.taskbar.apply_to_bar {
                for (i, r) in enumerate_monitors().iter().enumerate() {
                    targets.push((format!("bar {i}"), MonitorFromRect(r, MONITOR_DEFAULTTONEAREST)));
                }
            }
            let mut r = String::from("rustbar taskbar audit\n=====================\n");
            r.push_str(&ctl.audit());
            r.push_str(&backdrop::run_audit_report(&cfg.taskbar, &targets));
            CoUninitialize();
            r
        };
        print!("{report}");
        let out_path = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("rustbar-taskbar-audit.txt")))
            .unwrap_or_else(|| std::path::PathBuf::from("rustbar-taskbar-audit.txt"));
        if std::fs::write(&out_path, &report).is_err() {
            let _ = std::fs::write("rustbar-taskbar-audit.txt", &report);
        }
        return Ok(());
    }
    gfx::set_render_mode(&cfg.bar.render_mode);
    eq::apply_on_startup();
    let metrics = Arc::new(Mutex::new(Metrics::new(&cfg)));

    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        metrics.lock().unwrap().refresh(&cfg);

        let hinstance: HINSTANCE = GetModuleHandleW(None)?.into();
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        APBAR_CB_MSG.store(RegisterWindowMessageW(w!("RustBarAppBar")), Ordering::Relaxed);
        TASKBAR_CREATED_MSG.store(RegisterWindowMessageW(w!("TaskbarCreated")), Ordering::Relaxed);

        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wndproc),
            hInstance: hinstance,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hbrBackground: HBRUSH(std::ptr::null_mut()),
            lpszClassName: CLASS_NAME,
            ..Default::default()
        };
        RegisterClassExW(&wc);
        popup::register_classes(hinstance);

        let rects = enumerate_monitors();
        let bar_h = cfg.bar.height as i32;
        let bottom = cfg.bar.position == "bottom";
        let mut bars: Vec<BarWin> = Vec::new();

        for rc in &rects {
            let w = rc.right - rc.left;
            if w <= 0 {
                continue;
            }
            let x = rc.left;
            let y = if bottom { rc.bottom - bar_h } else { rc.top };

            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_LAYERED,
                CLASS_NAME,
                w!("rustbar"),
                WS_POPUP | WS_VISIBLE,
                x,
                y,
                w,
                bar_h,
                None,
                None,
                Some(hinstance),
                None,
            )?;

            let mut appbar = APPBARDATA {
                cbSize: std::mem::size_of::<APPBARDATA>() as u32,
                hWnd: hwnd,
                uEdge: if bottom { ABE_BOTTOM } else { ABE_TOP },
                lParam: LPARAM(APBAR_CB_MSG.load(Ordering::Relaxed) as isize),
                ..Default::default()
            };
            appbar.rc = RECT {
                left: x,
                top: y,
                right: x + w,
                bottom: y + bar_h,
            };
            SHAppBarMessage(ABM_NEW, &mut appbar);
            // Let the broadcast through even if rustbar runs elevated (UIPI).
            let _ = ChangeWindowMessageFilterEx(
                hwnd,
                TASKBAR_CREATED_MSG.load(Ordering::Relaxed),
                MSGFLT_ALLOW,
                None,
            );

            let rend = renderer::Renderer::new(hwnd, w as u32, bar_h as u32)?;
            let mut bw = BarWin {
                hwnd,
                renderer: rend,
                appbar,
                registered: true,
                mon: *rc,
                hits: Vec::new(),
                hidden: false,
                fs_streak: 0,
                last: None,
                appearance: None,
            };
            refit_bar(&mut bw, &cfg);
            bars.push(bw);
        }

        let has_note = cfg.has_widget("notepad");
        let weather_svc = if cfg.has_widget("weather") {
            weather::Weather::start(cfg.weather.clone())
        } else {
            weather::Weather::disabled()
        };
        if cfg.has_widget("clock") {
            holidays::start(cfg.calendar.clone());
        }
        let dl_svc = if cfg.has_widget("downloads") {
            downloads::Downloads::start(cfg.downloads.clone())
        } else {
            downloads::Downloads::disabled(cfg.downloads.clone())
        };
        let backdrop_svc = backdrop::Backdrop::new(&cfg.taskbar);
        let taskbar_ctl = taskbar::TaskbarCtl::new(&cfg.taskbar);
        let global = Box::into_raw(Box::new(AppGlobal {
            cfg,
            metrics,
            weather: weather_svc,
            downloads: dl_svc,
            backdrop: backdrop_svc,
            taskbar: taskbar_ctl,
            bars,
            clock_watcher: None,
            cal_popup: None,
            note_popup: None,
            disk_popup: None,
            vol_popup: None,
            weather_popup: None,
            dl_popup: None,
            note_preview: if has_note { notes::preview() } else { String::new() },
            notes_mtime: if has_note { notes::mtime() } else { None },
        }));

        let (timer_hwnd, has_clock) = {
            let b0 = (&(*global).bars).first().map(|b| b.hwnd).unwrap_or_default();
            (b0, (&*global).cfg.has_widget("clock"))
        };
        if has_clock && !timer_hwnd.0.is_null() {
            let notify_raw = timer_hwnd.0 as usize;
            let cw = metrics::ClockWatcher::start(move || {
                let _ = PostMessageW(
                    Some(HWND(notify_raw as *mut _)),
                    WM_APP_CLOCK_TICK,
                    WPARAM(0),
                    LPARAM(0),
                );
            });
            (&mut *global).clock_watcher = Some(cw);
        }
        for b in &(&*global).bars {
            SetWindowLongPtrW(b.hwnd, GWLP_USERDATA, global as isize);
            let _ = ShowWindow(b.hwnd, SW_SHOWNOACTIVATE);
        }
        if !timer_hwnd.0.is_null() {
            (&mut *global).backdrop.install_hooks(timer_hwnd);
        }
        tick_taskbar(&mut *global);
        refresh_looks(&mut *global);
        redraw_bars(&mut *global);

        SetTimer(Some(timer_hwnd), TIMER_REFRESH, 1000, None);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        {
            let mut g = Box::from_raw(global);
            // Give the Windows taskbar its default look back.
            g.taskbar.shutdown();
            for mut b in g.bars {
                if b.registered {
                    SHAppBarMessage(ABM_REMOVE, &mut b.appbar);
                }
            }
        }
        gfx::shutdown();
        CoUninitialize();
    }
    Ok(())
}

unsafe fn enumerate_monitors() -> Vec<RECT> {
    unsafe {
        let mut rects: Vec<RECT> = Vec::new();
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(enum_monitor),
            LPARAM(&mut rects as *mut _ as isize),
        );
        if rects.is_empty() {
            rects.push(RECT {
                left: 0,
                top: 0,
                right: GetSystemMetrics(SM_CXSCREEN),
                bottom: GetSystemMetrics(SM_CYSCREEN),
            });
        }
        rects.sort_by_key(|r| {
            (
                !(r.left <= 0 && r.top <= 0 && r.right > 0 && r.bottom > 0),
                r.left,
            )
        });
        rects
    }
}

unsafe extern "system" fn enum_monitor(
    _mon: HMONITOR,
    _hdc: HDC,
    lprc: *mut RECT,
    data: LPARAM,
) -> BOOL {
    let list = unsafe { &mut *(data.0 as *mut Vec<RECT>) };
    if !lprc.is_null() {
        list.push(unsafe { *lprc });
    }
    TRUE
}

fn monitor_fullscreen(mr: RECT) -> bool {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.0.is_null() || fg == GetDesktopWindow() || fg == GetShellWindow() {
            return false;
        }
        // Ignore invisible, minimized, or DWM-cloaked transient windows (common when closing apps)
        if !IsWindowVisible(fg).as_bool() || IsIconic(fg).as_bool() {
            return false;
        }
        let mut cloaked: u32 = 0;
        if DwmGetWindowAttribute(
            fg,
            DWMWA_CLOAKED,
            &mut cloaked as *mut _ as *mut _,
            std::mem::size_of::<u32>() as u32,
        )
        .is_ok()
            && cloaked != 0
        {
            return false;
        }

        let mut buf = [0u16; 64];
        let n = GetClassNameW(fg, &mut buf) as usize;
        let cls = String::from_utf16_lossy(&buf[..n.min(buf.len())]);
        if cls.starts_with("RustBar")
            || matches!(
                cls.as_str(),
                "Progman"
                    | "WorkerW"
                    | "Shell_TrayWnd"
                    | "Shell_SecondaryTrayWnd"
                    | "Windows.UI.Core.CoreWindow"
                    | "XamlExplorerHostIslandWindow"
                    | "MultitaskingViewFrame"
                    | "ForegroundStaging"
                    | "SHELLDLL_DefView"
                    | "SysListView32"
                    | "NotifyIconOverflowWindow"
                    | "TaskListThumbnailWnd"
                    | "ApplicationManager_ImmersiveShellWindow"
            )
        {
            return false;
        }

        let fg_mon = MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(fg_mon, &mut mi).as_bool() {
            return false;
        }
        let fm = mi.rcMonitor;
        if fm.left != mr.left || fm.top != mr.top || fm.right != mr.right || fm.bottom != mr.bottom
        {
            return false;
        }

        // Only true exclusive fullscreen / presentation mode (avoid QUNS_BUSY transient triggers)
        if let Ok(state) = SHQueryUserNotificationState() {
            let s = state.0;
            if s == QUNS_RUNNING_D3D_FULL_SCREEN.0 || s == QUNS_PRESENTATION_MODE.0 {
                return true;
            }
        }

        // Use DWM extended frame bounds so invisible resize shadows don't falsely cover the monitor
        let mut wr = RECT::default();
        if DwmGetWindowAttribute(
            fg,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut wr as *mut _ as *mut _,
            std::mem::size_of::<RECT>() as u32,
        )
        .is_err()
            && GetWindowRect(fg, &mut wr).is_err()
        {
            return false;
        }
        wr.left <= mr.left && wr.top <= mr.top && wr.right >= mr.right && wr.bottom >= mr.bottom
    }
}

unsafe fn refit_bar(b: &mut BarWin, cfg: &BarConfig) {
    unsafe {
        let bar_h = cfg.bar.height as i32;
        let bottom = cfg.bar.position == "bottom";
        let y = if bottom { b.mon.bottom - bar_h } else { b.mon.top };

        let want = RECT {
            left: b.mon.left,
            top: y,
            right: b.mon.right,
            bottom: y + bar_h,
        };
        if b.last == Some(want) {
            return;
        }
        b.last = Some(want);

        b.appbar.uEdge = if bottom { ABE_BOTTOM } else { ABE_TOP };
        b.appbar.rc = want;
        SHAppBarMessage(ABM_QUERYPOS, &mut b.appbar);
        if bottom {
            b.appbar.rc.top = b.appbar.rc.bottom - bar_h;
        } else {
            b.appbar.rc.bottom = b.appbar.rc.top + bar_h;
        }
        SHAppBarMessage(ABM_SETPOS, &mut b.appbar);

        let rc = b.appbar.rc;
        let _ = SetWindowPos(
            b.hwnd,
            Some(HWND_TOPMOST),
            rc.left,
            rc.top,
            rc.right - rc.left,
            rc.bottom - rc.top,
            SWP_NOACTIVATE,
        );
    }
}

unsafe fn set_bar_visible(b: &mut BarWin, cfg: &BarConfig, show: bool) {
    unsafe {
        if show {
            if !b.registered {
                SHAppBarMessage(ABM_NEW, &mut b.appbar);
                b.registered = true;
            }
            refit_bar(b, cfg);
            let _ = SetWindowPos(
                b.hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        } else {
            let _ = ShowWindow(b.hwnd, SW_HIDE);
        }
    }
}

unsafe fn close_popup_handle(slot: &mut Option<HWND>, send_close: bool) {
    unsafe {
        if let Some(h) = slot.take() {
            if IsWindow(Some(h)).as_bool() {
                if send_close {
                    let _ = SendMessageW(h, WM_CLOSE, None, None);
                } else {
                    let _ = DestroyWindow(h);
                }
            }
        }
    }
}

unsafe fn close_popups(g: &mut AppGlobal) {
    unsafe {
        close_popup_handle(&mut g.cal_popup, false);
        close_popup_handle(&mut g.note_popup, true);
        close_popup_handle(&mut g.disk_popup, false);
        close_popup_handle(&mut g.vol_popup, false);
        close_popup_handle(&mut g.weather_popup, false);
        close_popup_handle(&mut g.dl_popup, false);
    }
}

fn popup_anchor(g: &AppGlobal, i: usize, kind: &str, pw: i32, ph: i32) -> (i32, i32, i32, bool) {
    let mon = g.bars[i].mon;
    let bar_h = g.cfg.bar.height as i32;
    let bottom = g.cfg.bar.position == "bottom";
    let wx = g.bars[i]
        .hits
        .iter()
        .find(|h| h.kind == kind)
        .map(|h| h.rect.left as i32)
        .unwrap_or(8);
    let mut px = mon.left + wx;
    if px + pw > mon.right {
        px = mon.right - pw - 6;
    }
    if px < mon.left {
        px = mon.left + 6;
    }
    let edge_y = if bottom { mon.bottom - bar_h } else { mon.top + bar_h };
    let py = if bottom { edge_y - ph - 4 } else { edge_y + 4 };
    (px, py, edge_y, bottom)
}

unsafe fn toggle_calendar(g: &mut AppGlobal, i: usize) {
    unsafe {
        let was_open = g
            .cal_popup
            .map(|h| IsWindow(Some(h)).as_bool())
            .unwrap_or(false);
        close_popups(g);
        if was_open {
            return;
        }
        let (px, py, _, _) = popup_anchor(g, i, "clock", popup::CAL_W, popup::CAL_H);
        if let Ok(h) = popup::show_calendar(&g.cfg.theme, px, py) {
            g.cal_popup = Some(h);
        }
    }
}

unsafe fn toggle_note(g: &mut AppGlobal, i: usize) {
    unsafe {
        let was_open = g
            .note_popup
            .map(|h| IsWindow(Some(h)).as_bool())
            .unwrap_or(false);
        close_popups(g);
        if was_open {
            return;
        }
        let (px, py, _, _) = popup_anchor(g, i, "notepad", popup::NOTE_W, popup::NOTE_H);
        let owner = g.bars[i].hwnd;
        if let Ok(h) = popup::show_notepad(&g.cfg.theme, owner, px, py) {
            g.note_popup = Some(h);
        }
    }
}

unsafe fn toggle_disk(g: &mut AppGlobal, i: usize) {
    unsafe {
        let was_open = g
            .disk_popup
            .map(|h| IsWindow(Some(h)).as_bool())
            .unwrap_or(false);
        close_popups(g);
        if was_open {
            return;
        }
        let cnt = g
            .metrics
            .lock()
            .map(|mut m| {
                m.refresh_disks();
                m.disks_info.len()
            })
            .unwrap_or(1);
        let ph = popup::disk_popup_height(cnt);
        let (px, py, _, _) = popup_anchor(g, i, "disk", popup::DISK_W, ph);
        if let Ok(h) = popup::show_disk(&g.cfg.theme, g.metrics.clone(), px, py, ph) {
            g.disk_popup = Some(h);
        }
    }
}

unsafe fn toggle_volume(g: &mut AppGlobal, i: usize) {
    unsafe {
        let was_open = g
            .vol_popup
            .map(|h| IsWindow(Some(h)).as_bool())
            .unwrap_or(false);
        close_popups(g);
        if was_open {
            return;
        }
        let (px, _, edge_y, bottom) = popup_anchor(g, i, "volume", popup::VOL_W, 200);
        let owner = g.bars[i].hwnd;
        if let Ok(h) = popup::show_volume(&g.cfg.theme, owner, px, edge_y, bottom) {
            g.vol_popup = Some(h);
        }
    }
}

unsafe fn toggle_weather(g: &mut AppGlobal, i: usize) {
    unsafe {
        let was_open = g
            .weather_popup
            .map(|h| IsWindow(Some(h)).as_bool())
            .unwrap_or(false);
        close_popups(g);
        if was_open {
            return;
        }
        let (px, py, _, _) = popup_anchor(g, i, "weather", popup::WEATHER_W, popup::WEATHER_H);
        if let Ok(h) = popup::show_weather(&g.cfg.theme, g.weather.clone(), px, py) {
            g.weather_popup = Some(h);
        }
    }
}

unsafe fn toggle_downloads(g: &mut AppGlobal, i: usize) {
    unsafe {
        let was_open = g
            .dl_popup
            .map(|h| IsWindow(Some(h)).as_bool())
            .unwrap_or(false);
        close_popups(g);
        if was_open {
            return;
        }
        g.downloads.refresh_now();
        let snap = g.downloads.snapshot();
        let ph = popup::dl_popup_height(if snap.connected { snap.items.len() } else { 0 });
        let (px, py, _, _) = popup_anchor(g, i, "downloads", popup::DL_W, ph);
        if let Ok(h) = popup::show_downloads(&g.cfg.theme, g.downloads.clone(), px, py, ph) {
            g.dl_popup = Some(h);
        }
    }
}

fn redraw_bar_idx(g: &mut AppGlobal, i: usize) {
    if i >= g.bars.len() || g.bars[i].hidden {
        return;
    }
    let wdata = g.weather.snapshot();
    let dl = g.downloads.snapshot();
    let note = g.note_preview.clone();
    let cfg = &g.cfg;
    let arc = g.metrics.clone();
    if let Ok(m) = arc.lock() {
        if let Ok(hits) = g.bars[i].renderer.draw(cfg, &m, &note, &wdata, &dl) {
            g.bars[i].hits = hits;
        }
    }
}

fn redraw_bars(g: &mut AppGlobal) {
    let wdata = g.weather.snapshot();
    let dl = g.downloads.snapshot();
    let note = g.note_preview.clone();
    let cfg = &g.cfg;
    let arc = g.metrics.clone();
    if let Ok(m) = arc.lock() {
        for b in &mut g.bars {
            if !b.hidden {
                if let Ok(hits) = b.renderer.draw(cfg, &m, &note, &wdata, &dl) {
                    b.hits = hits;
                }
            }
        }
    }
}

/// Re-evaluate the TranslucentTB-style state per monitor and hand each taskbar (and, with
/// `apply_to_bar`, each bar) the look for it; only changes are applied.
fn refresh_looks(g: &mut AppGlobal) {
    if !g.backdrop.active() {
        return;
    }
    let mut hmons: Vec<HMONITOR> = Vec::new();
    if g.taskbar.enabled() {
        for t in g.taskbar.taskbars() {
            if !hmons.contains(&t.monitor) {
                hmons.push(t.monitor);
            }
        }
    }
    let apply_bars = g.cfg.taskbar.apply_to_bar;
    let bar_mons: Vec<HMONITOR> = if apply_bars {
        g.bars
            .iter()
            .map(|b| unsafe { MonitorFromRect(&b.mon, MONITOR_DEFAULTTONEAREST) })
            .collect()
    } else {
        Vec::new()
    };
    for m in &bar_mons {
        if !hmons.contains(m) {
            hmons.push(*m);
        }
    }
    if hmons.is_empty() {
        return;
    }
    let looks = g.backdrop.evaluate(&hmons);
    let look_for = |m: HMONITOR| {
        hmons
            .iter()
            .position(|x| *x == m)
            .map(|i| looks[i])
            .unwrap_or(backdrop::Look::NORMAL)
    };
    g.taskbar.apply(&look_for);
    if !apply_bars {
        return;
    }
    let mut changed = false;
    for (b, m) in g.bars.iter_mut().zip(&bar_mons) {
        let look = look_for(*m);
        if b.appearance != Some(look) {
            backdrop::apply(b.hwnd, &look);
            b.renderer.set_background(look.fill());
            b.appearance = Some(look);
            changed = true;
        }
    }
    if changed {
        redraw_bars(g);
        // Second frame once DWM has taken the new accent (see backdrop::TIMER_BACKDROP_SETTLE).
        let _ = unsafe {
            SetTimer(
                Some(g.bars[0].hwnd),
                backdrop::TIMER_BACKDROP_SETTLE,
                backdrop::SETTLE_MS,
                None,
            )
        };
    }
}

/// Taskbar housekeeping; polls quickly while the TAP is being loaded into explorer.exe.
fn tick_taskbar(g: &mut AppGlobal) {
    g.taskbar.tick();
    if g.taskbar.connecting() {
        if let Some(b) = g.bars.first() {
            let _ = unsafe { SetTimer(Some(b.hwnd), TIMER_TASKBAR, TASKBAR_POLL_MS, None) };
        }
    }
}

/// explorer.exe restarted: it forgot our app bars and lost the TAP.
unsafe fn on_taskbar_created(g: &mut AppGlobal) {
    let cfg = g.cfg.clone();
    for b in &mut g.bars {
        if b.registered {
            unsafe { SHAppBarMessage(ABM_NEW, &mut b.appbar) };
        }
        b.last = None;
        if !b.hidden {
            unsafe { refit_bar(b, &cfg) };
        }
    }
    g.taskbar.explorer_restarted();
    tick_taskbar(g);
    refresh_looks(g);
    redraw_bars(g);
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let gptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut AppGlobal;

    let taskbar_created = TASKBAR_CREATED_MSG.load(Ordering::Relaxed);
    if taskbar_created != 0 && msg == taskbar_created {
        if !gptr.is_null() {
            let g = unsafe { &mut *gptr };
            // Every bar gets the broadcast; handle it once.
            if g.bars.first().map(|b| b.hwnd) == Some(hwnd) {
                unsafe { on_taskbar_created(g) };
            }
        }
        return LRESULT(0);
    }

    if !gptr.is_null() && msg == APBAR_CB_MSG.load(Ordering::Relaxed) {
        if wp.0 as u32 == ABN_POSCHANGED {
            let g = unsafe { &mut *gptr };
            if let Some(i) = g.bars.iter().position(|b| b.hwnd == hwnd) {
                let cfg = g.cfg.clone();
                unsafe { refit_bar(&mut g.bars[i], &cfg) };
                redraw_bar_idx(g, i);
            }
        }
        return LRESULT(0);
    }

    match msg {
        WM_DISPLAYCHANGE => {
            if !gptr.is_null() {
                let g = unsafe { &mut *gptr };
                let rects = unsafe { enumerate_monitors() };
                let cfg = g.cfg.clone();
                let bar_h = cfg.bar.height;
                for b in &mut g.bars {
                    let hmon = unsafe { MonitorFromWindow(b.hwnd, MONITOR_DEFAULTTONEAREST) };
                    let mut mi = MONITORINFO {
                        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                        ..Default::default()
                    };
                    if unsafe { GetMonitorInfoW(hmon, &mut mi).as_bool() } {
                        b.mon = mi.rcMonitor;
                    } else if let Some(r) = rects.first() {
                        b.mon = *r;
                    }
                    b.last = None;
                    b.appearance = None;
                    unsafe { refit_bar(b, &cfg) };
                    let w = (b.mon.right - b.mon.left).max(1) as u32;
                    b.renderer.resize(w, bar_h);
                }
                tick_taskbar(g);
                refresh_looks(g);
                redraw_bars(g);
            }
            LRESULT(0)
        }
        WM_SETTINGCHANGE => {
            if !gptr.is_null() {
                let g = unsafe { &mut *gptr };
                let cfg = g.cfg.clone();
                for b in &mut g.bars {
                    unsafe { refit_bar(b, &cfg) };
                }
                if let Ok(mut m) = g.metrics.lock() {
                    m.refresh_clock();
                }
                redraw_bars(g);
            }
            LRESULT(0)
        }
        WM_TIMECHANGE | WM_POWERBROADCAST => {
            if !gptr.is_null() {
                let g = unsafe { &mut *gptr };
                if let Ok(mut m) = g.metrics.lock() {
                    m.refresh_clock();
                }
                if let Some(ref cw) = g.clock_watcher {
                    cw.nudge();
                }
                redraw_bars(g);
            }
            LRESULT(0)
        }
        WM_PAINT => {
            if !gptr.is_null() {
                let g = unsafe { &mut *gptr };
                if let Some(i) = g.bars.iter().position(|b| b.hwnd == hwnd) {
                    redraw_bar_idx(g, i);
                }
            }
            let _ = unsafe { ValidateRect(Some(hwnd), None) };
            LRESULT(0)
        }
        WM_TIMER => {
            if !gptr.is_null() {
                let g = unsafe { &mut *gptr };
                if wp.0 == backdrop::TIMER_BACKDROP {
                    let _ = unsafe { KillTimer(Some(hwnd), backdrop::TIMER_BACKDROP) };
                    backdrop::timer_fired();
                    refresh_looks(g);
                } else if wp.0 == TIMER_TASKBAR {
                    let _ = unsafe { KillTimer(Some(hwnd), TIMER_TASKBAR) };
                    tick_taskbar(g);
                    refresh_looks(g);
                } else if wp.0 == backdrop::TIMER_BACKDROP_SETTLE {
                    let _ = unsafe { KillTimer(Some(hwnd), backdrop::TIMER_BACKDROP_SETTLE) };
                    redraw_bars(g);
                } else if wp.0 == TIMER_REFRESH {
                    {
                        let arc = g.metrics.clone();
                        arc.lock().unwrap().refresh(&g.cfg);
                    }
                    // TAP upkeep (explorer restarts, TranslucentTB) + safety net for missed WinEvents.
                    tick_taskbar(g);
                    refresh_looks(g);
                    if g.cfg.has_widget("notepad") {
                        let mt = notes::mtime();
                        if mt != g.notes_mtime {
                            g.notes_mtime = mt;
                            g.note_preview = notes::preview();
                        }
                    }

                    if g.cfg.bar.hide_on_fullscreen {
                        let mut any_hidden = false;
                        let mut newly_visible: Vec<usize> = Vec::new();
                        for (idx, b) in g.bars.iter_mut().enumerate() {
                            let is_fs = monitor_fullscreen(b.mon);
                            // Debounce hide (2 consecutive ticks) to ignore transient focus glitches on app close
                            let want_hide = if is_fs {
                                b.fs_streak = b.fs_streak.saturating_add(1);
                                b.fs_streak >= 2
                            } else {
                                b.fs_streak = 0;
                                false
                            };
                            if want_hide != b.hidden {
                                b.hidden = want_hide;
                                if want_hide {
                                    unsafe { set_bar_visible(b, &g.cfg, false) };
                                } else {
                                    newly_visible.push(idx);
                                }
                            }
                            any_hidden |= b.hidden;
                        }
                        if any_hidden {
                            unsafe { close_popups(g) };
                        }
                        // Draw latest clock & metrics into the layered DIB before unhiding
                        redraw_bars(g);
                        let cfg = g.cfg.clone();
                        for idx in newly_visible {
                            unsafe { set_bar_visible(&mut g.bars[idx], &cfg, true) };
                        }
                    } else {
                        redraw_bars(g);
                    }
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            if !gptr.is_null() {
                let g = unsafe { &mut *gptr };
                let u = lp.0 as u32;
                let x = (u & 0xFFFF) as i16 as f32;
                let y = ((u >> 16) & 0xFFFF) as i16 as f32;
                if let Some(i) = g.bars.iter().position(|b| b.hwnd == hwnd) {
                    let kind = g.bars[i]
                        .hits
                        .iter()
                        .find(|h| {
                            x >= h.rect.left
                                && x <= h.rect.right
                                && y >= h.rect.top
                                && y <= h.rect.bottom
                        })
                        .map(|h| h.kind.clone());
                    match kind.as_deref() {
                        Some("clock") => unsafe { toggle_calendar(g, i) },
                        Some("weather") => unsafe { toggle_weather(g, i) },
                        Some("notepad") => unsafe { toggle_note(g, i) },
                        Some("disk") => unsafe { toggle_disk(g, i) },
                        Some("volume") => unsafe { toggle_volume(g, i) },
                        Some("downloads") => unsafe { toggle_downloads(g, i) },
                        _ => {}
                    }
                }
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            if !gptr.is_null() {
                let g = unsafe { &mut *gptr };
                let delta = ((wp.0 >> 16) as i16) as f32 / 120.0;
                if delta.abs() > 0.0 {
                    let mut pt = POINT {
                        x: (lp.0 as u32 & 0xFFFF) as i16 as i32,
                        y: ((lp.0 as u32 >> 16) & 0xFFFF) as i16 as i32,
                    };
                    let _ = unsafe {
                        windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut pt)
                    };
                    let fx = pt.x as f32;
                    let fy = pt.y as f32;
                    if let Some(b) = g.bars.iter().find(|b| b.hwnd == hwnd) {
                        let over_vol = b.hits.iter().any(|h| {
                            h.kind == "volume"
                                && fx >= h.rect.left
                                && fx <= h.rect.right
                                && fy >= h.rect.top
                                && fy <= h.rect.bottom
                        });
                        if over_vol {
                            audio::adjust_master_volume(delta * 0.04);
                            if let Ok(mut m) = g.metrics.lock() {
                                m.refresh_volume();
                            }
                            redraw_bars(g);
                        }
                    }
                }
            }
            LRESULT(0)
        }
        m if m == popup::WM_APP_NOTES_SAVED => {
            if !gptr.is_null() {
                let g = unsafe { &mut *gptr };
                g.notes_mtime = notes::mtime();
                g.note_preview = notes::preview();
                redraw_bars(g);
            }
            LRESULT(0)
        }
        m if m == popup::WM_APP_AUDIO_CHANGED => {
            if !gptr.is_null() {
                let g = unsafe { &mut *gptr };
                if let Ok(mut m) = g.metrics.lock() {
                    m.refresh_volume();
                }
                redraw_bars(g);
            }
            LRESULT(0)
        }
        m if m == WM_APP_CLOCK_TICK => {
            if !gptr.is_null() {
                let g = unsafe { &mut *gptr };
                if let Ok(mut m) = g.metrics.lock() {
                    m.refresh_clock();
                }
                redraw_bars(g);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            if !gptr.is_null() {
                let g = unsafe { &mut *gptr };
                unsafe { close_popups(g) };
            }
            let _ = unsafe { DestroyWindow(hwnd) };
            LRESULT(0)
        }
        WM_DESTROY => {
            if !gptr.is_null() {
                let g = unsafe { &mut *gptr };
                g.clock_watcher = None;
            }
            let _ = unsafe { KillTimer(Some(hwnd), TIMER_REFRESH) };
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}
