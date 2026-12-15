// rustbar_tap.dll — runs inside explorer.exe and restyles the Windows 11 taskbar.
//
// rustbar.exe loads this DLL with InitializeXamlDiagnosticsEx (the documented XAML Diagnostics
// entry point; TranslucentTB's ExplorerTAP works the same way). XAML then creates our TAP object
// (CLSID_TAP) and hands it an IXamlDiagnostics site, from which we:
//   * watch the visual tree (tree.rs) for each taskbar's `Taskbar.TaskbarFrame` and its
//     `BackgroundFill` / `BackgroundStroke` rectangles,
//   * apply the look rustbar asks for (look.rs, blur.rs) on that taskbar's UI thread,
//   * listen for rustbar's commands on a message-only window (ipc.rs).
// Everything is undone when rustbar says so, when rustbar's process dies, or on OP_DETACH.
// Panics never cross into explorer: every entry point runs inside `guard`.
mod bindings;
mod blur;
mod ipc;
mod log;
mod look;
mod proto;
mod tree;

use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Foundation::{
    CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, E_FAIL, E_ILLEGAL_METHOD_CALL, E_POINTER,
    E_UNEXPECTED, HMODULE, S_FALSE, S_OK,
};
use windows::Win32::System::Com::{IClassFactory, IClassFactory_Impl};
use windows::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
    GetModuleFileNameW, GetModuleHandleExW,
};
use windows::Win32::System::Ole::{IObjectWithSite, IObjectWithSite_Impl};
use windows_core::{BOOL, GUID, HRESULT, IUnknown, Interface, PCWSTR, Ref, Result, implement};

use bindings::diag::{
    IVisualTreeService3, IVisualTreeServiceCallback, IVisualTreeServiceCallback2, IXamlDiagnostics,
};

/// COM pointer that we promise to use correctly across threads ourselves.
pub(crate) struct Unsync<T>(pub T);
unsafe impl<T> Send for Unsync<T> {}
unsafe impl<T> Sync for Unsync<T> {}

static DIAG: OnceLock<Unsync<IXamlDiagnostics>> = OnceLock::new();
static STARTED: AtomicBool = AtomicBool::new(false);
static ACTIVE: AtomicBool = AtomicBool::new(false);

/// The XAML Diagnostics service of explorer.exe (set once the TAP is sited).
pub(crate) fn diag() -> Result<&'static IXamlDiagnostics> {
    DIAG.get().map(|d| &d.0).ok_or_else(|| E_UNEXPECTED.into())
}

/// False after OP_DETACH: this copy of the DLL then leaves the taskbar alone for good.
pub(crate) fn active() -> bool {
    ACTIVE.load(Ordering::Acquire)
}

pub(crate) fn deactivate() {
    ACTIVE.store(false, Ordering::Release);
}

/// Run `f`, logging errors and turning a panic into E_UNEXPECTED.
pub(crate) fn guard<T>(what: &str, f: impl FnOnce() -> Result<T>) -> Result<T> {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => {
            log::line(format!("{what}: {e}"));
            Err(e)
        }
        Err(_) => {
            log::line(format!("{what}: panicked"));
            Err(E_UNEXPECTED.into())
        }
    }
}

/// This DLL's module handle.
pub(crate) fn module() -> HMODULE {
    static ANCHOR: u8 = 0;
    let mut h = HMODULE::default();
    unsafe {
        let _ = GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            PCWSTR(&ANCHOR as *const u8 as *const u16),
            &mut h,
        );
    }
    h
}

/// File name of this DLL (rustbar names each build `rustbar_tap-<hash>.dll`).
pub(crate) fn module_file_name() -> String {
    let mut buf = [0u16; 520];
    let n = unsafe { GetModuleFileNameW(Some(module()), &mut buf) } as usize;
    let full = String::from_utf16_lossy(&buf[..n.min(buf.len())]);
    full.rsplit(['\\', '/']).next().unwrap_or_default().to_string()
}

// ───────────────────── COM entry points ─────────────────────

#[implement(IClassFactory)]
struct Factory;

impl IClassFactory_Impl for Factory_Impl {
    fn CreateInstance(
        &self,
        outer: Ref<'_, IUnknown>,
        iid: *const GUID,
        object: *mut *mut c_void,
    ) -> Result<()> {
        guard("CreateInstance", || {
            if object.is_null() || iid.is_null() {
                return Err(E_POINTER.into());
            }
            unsafe { *object = std::ptr::null_mut() };
            if !outer.is_null() {
                return Err(CLASS_E_NOAGGREGATION.into());
            }
            let tap: IObjectWithSite = Tap {
                site: Mutex::new(None),
            }
            .into();
            unsafe { tap.query(iid, object).ok() }
        })
    }

    fn LockServer(&self, _lock: BOOL) -> Result<()> {
        Ok(())
    }
}

/// The object XAML Diagnostics creates and sites in explorer.exe.
#[implement(IObjectWithSite)]
struct Tap {
    site: Mutex<Option<Unsync<IUnknown>>>,
}

impl IObjectWithSite_Impl for Tap_Impl {
    fn SetSite(&self, site: Ref<'_, IUnknown>) -> Result<()> {
        guard("SetSite", || {
            let site = site.cloned();
            *self.site.lock().unwrap_or_else(|e| e.into_inner()) = site.clone().map(Unsync);
            match site {
                Some(site) => start(site),
                None => Ok(()),
            }
        })
    }

    fn GetSite(&self, iid: *const GUID, object: *mut *mut c_void) -> Result<()> {
        if object.is_null() || iid.is_null() {
            return Err(E_POINTER.into());
        }
        let site = self.site.lock().unwrap_or_else(|e| e.into_inner());
        match site.as_ref() {
            Some(s) => unsafe { s.0.query(iid, object).ok() },
            None => {
                unsafe { *object = std::ptr::null_mut() };
                Err(E_FAIL.into())
            }
        }
    }
}

fn start(site: IUnknown) -> Result<()> {
    // One TAP per DLL copy; a newer build gets its own file (and so its own module).
    if STARTED.swap(true, Ordering::AcqRel) {
        return Err(E_ILLEGAL_METHOD_CALL.into());
    }
    let diag: IXamlDiagnostics = site.cast()?;
    let _ = DIAG.set(Unsync(diag.clone()));
    ACTIVE.store(true, Ordering::Release);
    log::line(format!("attached to explorer.exe as {}", module_file_name()));

    ipc::start();

    let service: IVisualTreeService3 = diag.cast()?;
    let watcher: IVisualTreeServiceCallback2 = tree::Watcher.into();
    let watcher: IVisualTreeServiceCallback = watcher.cast()?;
    let job = Unsync((service, watcher));
    // AdviseVisualTreeChange replays the existing tree on the UI threads; calling it from the
    // thread that sites us can hang, so do it from a helper thread (as TranslucentTB does).
    let spawned = std::thread::Builder::new()
        .name("rustbar-tap-advise".into())
        .spawn(move || {
            let job = job;
            let (service, watcher) = &job.0;
            let r = guard("AdviseVisualTreeChange", || unsafe {
                service.AdviseVisualTreeChange(watcher)
            });
            if r.is_ok() {
                log::line("watching the taskbar visual tree");
            }
        });
    if spawned.is_err() {
        log::line("could not start the advise thread");
    }
    Ok(())
}

/// COM class object lookup (InitializeXamlDiagnosticsEx calls this after loading the DLL).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllGetClassObject(
    clsid: *const GUID,
    iid: *const GUID,
    object: *mut *mut c_void,
) -> HRESULT {
    let r = guard("DllGetClassObject", || unsafe {
        if clsid.is_null() || iid.is_null() || object.is_null() {
            return Err(E_POINTER.into());
        }
        *object = std::ptr::null_mut();
        if *clsid != GUID::from_u128(proto::CLSID_TAP) {
            return Err(CLASS_E_CLASSNOTAVAILABLE.into());
        }
        let factory: IClassFactory = Factory.into();
        factory.query(iid, object).ok()
    });
    match r {
        Ok(()) => S_OK,
        Err(e) => e.code(),
    }
}

/// XAML Diagnostics pins the DLL for the life of explorer.exe anyway; never allow unloading.
#[unsafe(no_mangle)]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    S_FALSE
}
