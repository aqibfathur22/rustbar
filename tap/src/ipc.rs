// ipc.rs — rustbar → TAP commands over WM_COPYDATA, plus "restore when rustbar dies".
//
// A message-only window (class proto::WINDOW_CLASS, title = this DLL's file name) on its own thread
// receives proto::Command structs. Handling a command only updates the shared look table and
// queues a re-sync on the taskbar UI threads, so explorer never waits on us.
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicIsize, Ordering};

use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::Threading::{
    INFINITE, OpenProcess, PROCESS_SYNCHRONIZE, RegisterWaitForSingleObject, UnregisterWaitEx,
    WT_EXECUTEONLYONCE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, HWND_MESSAGE,
    KillTimer, MSG, PostMessageW, PostQuitMessage, RegisterClassW, SetTimer, TranslateMessage,
    WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_COPYDATA, WM_TIMER, WNDCLASSW,
};
use windows_core::{HSTRING, PCWSTR};

use crate::proto::{self, Command};
use crate::{log, look};

static WINDOW: AtomicIsize = AtomicIsize::new(0);

const WM_APP_RETRY: u32 = WM_APP + 1;
const TIMER_RETRY: usize = 1;
const RETRY_MS: u32 = 500;

/// UI threads: run another sync in a moment (a taskbar is still being built).
pub fn retry_later() {
    let hwnd = HWND(WINDOW.load(Ordering::Acquire) as *mut c_void);
    if !hwnd.0.is_null() {
        let _ = unsafe { PostMessageW(Some(hwnd), WM_APP_RETRY, WPARAM(0), LPARAM(0)) };
    }
}

pub fn start() {
    let r = std::thread::Builder::new()
        .name("rustbar-tap-ipc".into())
        .spawn(|| {
            let _ = crate::guard("ipc thread", run);
        });
    if r.is_err() {
        log::line("could not start the ipc thread");
    }
}

fn run() -> windows_core::Result<()> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let hinstance = crate::module();
    let class = HSTRING::from(proto::WINDOW_CLASS);
    let wc = WNDCLASSW {
        lpfnWndProc: Some(wndproc),
        hInstance: hinstance.into(),
        lpszClassName: PCWSTR(class.as_ptr()),
        ..Default::default()
    };
    unsafe { RegisterClassW(&wc) };
    let title = HSTRING::from(crate::module_file_name());
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            &class,
            &title,
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(hinstance.into()),
            None,
        )?
    };
    WINDOW.store(hwnd.0 as isize, Ordering::Release);
    log::line(format!("command window ready ({title})"));
    // Frames that showed up before the window existed could not ask for a retry.
    look::schedule_sync();

    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    log::line("command window closed");
    Ok(())
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_COPYDATA {
        let ok = std::panic::catch_unwind(|| unsafe { on_copydata(hwnd, lp) }).unwrap_or(false);
        return LRESULT(ok as isize);
    }
    if msg == WM_APP_RETRY {
        unsafe { SetTimer(Some(hwnd), TIMER_RETRY, RETRY_MS, None) };
        return LRESULT(0);
    }
    if msg == WM_TIMER && wp.0 == TIMER_RETRY {
        let _ = unsafe { KillTimer(Some(hwnd), TIMER_RETRY) };
        let _ = std::panic::catch_unwind(look::schedule_sync);
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

unsafe fn on_copydata(hwnd: HWND, lp: LPARAM) -> bool {
    let cds = lp.0 as *const COPYDATASTRUCT;
    if cds.is_null() {
        return false;
    }
    let cds = unsafe { &*cds };
    if cds.dwData != proto::COPYDATA_TAG || cds.lpData.is_null() {
        return false;
    }
    let bytes = unsafe { std::slice::from_raw_parts(cds.lpData as *const u8, cds.cbData as usize) };
    let Some(cmd) = Command::from_bytes(bytes) else {
        return false;
    };
    if !crate::active() {
        return false;
    }
    match cmd.op {
        proto::OP_HELLO => {
            watch_owner(cmd.owner_pid);
            true
        }
        proto::OP_SET => {
            look::set_look(cmd.taskbar as isize, cmd.look);
            true
        }
        proto::OP_RESTORE_ALL => {
            // An older rustbar that is still shutting down must not undo its successor's looks.
            if is_owner(cmd.owner_pid) {
                look::clear_looks();
            }
            true
        }
        proto::OP_DETACH => {
            log::line("detaching (another build takes over)");
            crate::deactivate();
            look::clear_looks();
            stop_watching_owner();
            WINDOW.store(0, Ordering::Release);
            unsafe {
                let _ = DestroyWindow(hwnd);
                PostQuitMessage(0);
            }
            true
        }
        _ => false,
    }
}

// ───────────────────── owner process watch ─────────────────────

struct Owner {
    pid: u32,
    process: isize,
    wait: isize,
}

static OWNER: Mutex<Option<Owner>> = Mutex::new(None);

/// True for the rustbar that said hello last (or when nobody did / the sender is unknown).
fn is_owner(pid: u32) -> bool {
    pid == 0
        || OWNER
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_none_or(|o| o.pid == pid)
}

fn stop_watching_owner() {
    if let Some(o) = OWNER.lock().unwrap_or_else(|e| e.into_inner()).take() {
        unsafe {
            // No completion event: don't block if the callback is running right now.
            let _ = UnregisterWaitEx(HANDLE(o.wait as *mut c_void), None);
            let _ = CloseHandle(HANDLE(o.process as *mut c_void));
        }
    }
}

fn watch_owner(pid: u32) {
    if pid == 0 {
        return;
    }
    if OWNER
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|o| o.pid == pid)
    {
        return;
    }
    stop_watching_owner();
    let Ok(process) = (unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }) else {
        log::line(format!("cannot watch rustbar pid {pid}"));
        return;
    };
    let mut wait = HANDLE::default();
    let registered = unsafe {
        RegisterWaitForSingleObject(
            &mut wait,
            process,
            Some(owner_exited),
            Some(pid as usize as *const c_void),
            INFINITE,
            WT_EXECUTEONLYONCE,
        )
    };
    if registered.is_err() {
        unsafe {
            let _ = CloseHandle(process);
        }
        log::line(format!("cannot watch rustbar pid {pid}"));
        return;
    }
    *OWNER.lock().unwrap_or_else(|e| e.into_inner()) = Some(Owner {
        pid,
        process: process.0 as isize,
        wait: wait.0 as isize,
    });
    log::line(format!("rustbar pid {pid} connected"));
}

unsafe extern "system" fn owner_exited(context: *mut c_void, _timed_out: bool) {
    let pid = context as usize as u32;
    let _ = std::panic::catch_unwind(|| {
        // After a quick restart the next rustbar may have said hello already: keep its looks.
        if is_owner(pid) {
            log::line("rustbar exited: restoring the taskbar");
            look::clear_looks();
        }
    });
}
