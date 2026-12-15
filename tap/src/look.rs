// look.rs — which XAML elements make up each taskbar, and applying a Look to them.
//
// XAML objects are bound to the UI thread that created them, so everything about a taskbar's
// elements lives in a thread_local on that thread. The cross-thread part (`SHARED`) only holds
// plain data: the look rustbar asked for per taskbar window, and each frame's DispatcherQueue so
// the IPC thread can schedule a re-sync on the right UI thread.
//
// How each accent is drawn (mirrors TranslucentTB's ExplorerTAP):
//   normal  → the original BackgroundFill brush,
//   clear   → SolidColorBrush(tint), opaque → SolidColorBrush(tint, alpha 255),
//   acrylic → AcrylicBrush(BackgroundSource = Backdrop, TintColor = tint),
//   blur    → transparent fill + a composition child visual: Gaussian blur of the backdrop
//             (BlurAmount = blur_radius / 3) with the tint layered on top.
// The window under the XAML island is painted black while a custom look is active, which DWM shows
// as fully transparent (same trick as TranslucentTB).
use std::cell::{Cell, RefCell};
use std::mem::ManuallyDrop;
use std::sync::{Mutex, MutexGuard};

use windows::System::{DispatcherQueue, DispatcherQueueHandler};
use windows::UI::Color;
use windows::UI::Composition::{CompositionEffectSourceParameter, ContainerVisual, Visual};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BLACK_BRUSH, DCX_CACHE, DCX_WINDOW, FillRect, GetDCEx, GetStockObject, HBRUSH, InvalidateRect,
    ReleaseDC,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    GA_ROOT, GetAncestor, GetClassNameW, GetClientRect, GetWindowThreadProcessId, WM_NCDESTROY,
    WM_PAINT,
};
use windows_core::{HSTRING, IInspectable, IUnknown, Interface, Result};
use windows_numerics::Vector2;

use crate::bindings::diag::IDesktopWindowXamlSourceNative;
use crate::bindings::xaml::{
    AcrylicBackgroundSource, AcrylicBrush, Brush, DependencyObject, DependencyProperty,
    DependencyPropertyChangedCallback, DesktopWindowXamlSource, ElementCompositionPreview,
    FrameworkElement, Shape, SizeChangedEventHandler, SolidColorBrush, UIElement,
    VisualTreeHelper,
};
use crate::proto::{self, Look};
use crate::{blur, ipc, log};

// ───────────────────── cross-thread state ─────────────────────

struct Shared {
    /// Look per top-level taskbar window (as isize); missing = Windows default.
    looks: Vec<(isize, Look)>,
    /// DispatcherQueue of the UI thread owning each registered frame.
    queues: Vec<(u64, DispatcherQueue)>,
    /// DesktopWindowXamlSource handles not yet matched to a frame.
    sources: Vec<u64>,
}

static SHARED: Mutex<Shared> = Mutex::new(Shared {
    looks: Vec::new(),
    queues: Vec::new(),
    sources: Vec::new(),
});

fn shared() -> MutexGuard<'static, Shared> {
    SHARED.lock().unwrap_or_else(|e| e.into_inner())
}

fn desired(tray: HWND) -> Look {
    if !crate::active() {
        return Look::DEFAULT;
    }
    let key = tray.0 as isize;
    shared()
        .looks
        .iter()
        .find(|(t, _)| *t == key)
        .map(|(_, l)| *l)
        .unwrap_or(Look::DEFAULT)
}

/// IPC thread: remember the look for one taskbar and re-sync the UI threads.
pub fn set_look(tray: isize, look: Look) {
    {
        let mut s = shared();
        match s.looks.iter_mut().find(|(t, _)| *t == tray) {
            Some(entry) => entry.1 = look,
            None => s.looks.push((tray, look)),
        }
    }
    schedule_sync();
}

/// IPC thread / owner-exit callback: every taskbar back to the Windows default.
pub fn clear_looks() {
    shared().looks.clear();
    schedule_sync();
}

/// Run `sync_thread` on every UI thread that hosts a taskbar.
pub fn schedule_sync() {
    let queues: Vec<DispatcherQueue> = {
        let s = shared();
        let mut out: Vec<DispatcherQueue> = Vec::new();
        for (_, q) in &s.queues {
            if !out.iter().any(|o| o.as_raw() == q.as_raw()) {
                out.push(q.clone());
            }
        }
        out
    };
    for q in queues {
        let handler = DispatcherQueueHandler::new(|| {
            shield("sync", || {
                sync_thread();
                Ok(())
            })
        });
        if !q.TryEnqueue(&handler).unwrap_or(false) {
            log::line("TryEnqueue failed (UI thread gone?)");
        }
    }
}

/// Run `f` later on the current UI thread (used when our thread-local state is busy).
fn defer(f: fn()) {
    if let Ok(q) = DispatcherQueue::GetForCurrentThread() {
        let handler = DispatcherQueueHandler::new(move || {
            shield("deferred", || {
                f();
                Ok(())
            })
        });
        let _ = q.TryEnqueue(&handler);
    }
}

/// Body of a delegate XAML calls: a panic or error must never travel back into explorer.
fn shield(what: &str, f: impl FnOnce() -> Result<()>) -> Result<()> {
    let _ = crate::guard(what, f);
    Ok(())
}

// ───────────────────── per-UI-thread state ─────────────────────

thread_local! {
    /// Never dropped: at thread exit XAML may already be torn down, so releasing these COM
    /// references there could crash explorer. Leaking a few pointers at exit is harmless.
    static FRAMES: ManuallyDrop<RefCell<Vec<Frame>>> =
        const { ManuallyDrop::new(RefCell::new(Vec::new())) };
    /// Set while we change a Fill ourselves, so our property-changed callback ignores it.
    static APPLYING: Cell<bool> = const { Cell::new(false) };
    /// Taskbar windows (on this thread) whose WM_PAINT we turn black.
    static BLACK: RefCell<Vec<isize>> = const { RefCell::new(Vec::new()) };
}

struct Frame {
    handle: u64,
    /// Top-level taskbar window; null until the XAML island hosting this frame is found.
    tray: HWND,
    /// Failed attempts at finding it.
    tries: u32,
    fill: Option<Part>,
    stroke: Option<Part>,
    blur: Option<BlurLayer>,
    subclassed: bool,
    black: bool,
}

/// One rectangle whose Fill we may replace.
struct Part {
    handle: u64,
    shape: Shape,
    /// Our own brushes. They are reused (only the color changes), so a Fill we made can always be
    /// told apart from one set by Windows or by another tool.
    solid: Option<SolidColorBrush>,
    acrylic: Option<AcrylicBrush>,
    /// The one of ours that is showing; None while the Fill is not ours.
    shown: Option<Brush>,
    /// The first Fill we ever replaced, i.e. the one Windows gave the shape.
    windows: Option<Saved>,
    /// The Fill to put back when we let go (another tool may have changed it meanwhile).
    saved: Option<Saved>,
    /// What we last applied: fill key or line visibility.
    applied: Option<(u32, u32, u32)>,
    callback: i64,
}

#[derive(Clone)]
enum Saved {
    /// No local value: the template/theme value shows again after ClearValue.
    Unset,
    Local(IInspectable),
}

struct BlurLayer {
    container: ContainerVisual,
    size_token: i64,
}

fn same_object(a: &IInspectable, b: &impl Interface) -> bool {
    match (a.cast::<IUnknown>(), b.cast::<IUnknown>()) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

fn color(argb: u32) -> Color {
    Color {
        A: (argb >> 24) as u8,
        R: (argb >> 16) as u8,
        G: (argb >> 8) as u8,
        B: argb as u8,
    }
}

impl Part {
    /// The Fill set on the shape itself, as something that can be put back later.
    fn local_fill(&self) -> Result<Saved> {
        let unset = DependencyProperty::UnsetValue()?;
        Ok(match self.shape.ReadLocalValue(&Shape::FillProperty()?) {
            Ok(v) if !same_object(&v, &unset) => Saved::Local(v),
            _ => Saved::Unset, // nothing set locally, or an explicit null
        })
    }

    fn is_ours(&self, fill: &Saved) -> bool {
        let Saved::Local(v) = fill else {
            return false;
        };
        self.solid.as_ref().is_some_and(|b| same_object(v, b))
            || self.acrylic.as_ref().is_some_and(|b| same_object(v, b))
    }

    fn put(&self, fill: &Saved) -> Result<()> {
        let dp = Shape::FillProperty()?;
        APPLYING.set(true);
        let r = match fill {
            Saved::Unset => self.shape.ClearValue(&dp),
            Saved::Local(v) => self.shape.SetValue(&dp, v),
        };
        APPLYING.set(false);
        r
    }

    fn show_solid(&mut self, argb: u32) -> Result<()> {
        let brush = match &self.solid {
            Some(b) => {
                b.SetColor(color(argb))?;
                b.clone()
            }
            None => SolidColorBrush::CreateInstanceWithColor(color(argb))?,
        };
        self.solid = Some(brush.clone());
        self.take_over(brush.cast()?)
    }

    fn show_acrylic(&mut self, argb: u32) -> Result<()> {
        let brush = match &self.acrylic {
            Some(b) => b.clone(),
            None => AcrylicBrush::new()?,
        };
        // Backdrop (not HostBackdrop): the taskbar window is transparent, so what is "behind the
        // XAML" is the desktop, and the effect does not switch off when explorer loses focus.
        brush.SetBackgroundSource(AcrylicBackgroundSource(1))?;
        brush.SetTintColor(color(argb))?;
        self.acrylic = Some(brush.clone());
        self.take_over(brush.cast()?)
    }

    /// Show one of our brushes, remembering the Fill it replaces.
    fn take_over(&mut self, brush: Brush) -> Result<()> {
        let current = self.local_fill()?;
        if !self.is_ours(&current) {
            if self.windows.is_none() {
                self.windows = Some(current.clone());
            }
            self.saved = Some(current);
        }
        self.put(&Saved::Local(brush.cast()?))?;
        self.shown = Some(brush);
        Ok(())
    }

    fn give_back(&mut self) -> Result<()> {
        if self.shown.take().is_none() {
            return Ok(());
        }
        let back = self.saved.take().or_else(|| self.windows.clone());
        self.put(&back.unwrap_or(Saved::Unset))
    }

    /// The Fill changed and it was not us.
    fn external_change(&mut self) -> Result<()> {
        let current = self.local_fill()?;
        let ours = self.is_ours(&current);
        match self.shown.clone() {
            // Windows (theme change) or another tool replaced it: keep theirs for later, show ours.
            Some(brush) if !ours => {
                self.saved = Some(current);
                self.put(&Saved::Local(brush.cast()?))
            }
            // A tool that started while our look was on (TranslucentTB) took our brush for the
            // Windows one and has just "restored" it: give the shape its real Fill instead.
            None if ours => match &self.windows {
                Some(fill) => self.put(fill),
                None => Ok(()),
            },
            _ => Ok(()),
        }
    }

    /// Stop tracking (element going away or DLL detaching); does not restore.
    fn forget(&mut self) {
        if self.callback != 0 {
            if let Ok(dp) = Shape::FillProperty() {
                let _ = self.shape.UnregisterPropertyChangedCallback(&dp, self.callback);
            }
            self.callback = 0;
        }
    }
}

impl BlurLayer {
    fn build(shape: &Shape, amount: f32, argb: u32) -> Result<BlurLayer> {
        let compositor = ElementCompositionPreview::GetElementVisual(shape)?.Compositor()?;
        let name = HSTRING::from("backdrop");
        let source = CompositionEffectSourceParameter::Create(&name)?;
        let factory = compositor.CreateEffectFactory(&blur::effect(source.cast()?, amount))?;
        let brush = factory.CreateBrush()?;
        brush.SetSourceParameter(&name, &compositor.CreateBackdropBrush()?)?;

        let full = Vector2 { X: 1.0, Y: 1.0 };
        let container = compositor.CreateContainerVisual()?;
        let blurred = compositor.CreateSpriteVisual()?;
        blurred.SetBrush(&brush)?;
        blurred.SetRelativeSizeAdjustment(full)?;
        container.Children()?.InsertAtTop(&blurred)?;
        if argb >> 24 != 0 {
            let tint = compositor.CreateSpriteVisual()?;
            tint.SetBrush(&compositor.CreateColorBrushWithColor(color(argb))?)?;
            tint.SetRelativeSizeAdjustment(full)?;
            container.Children()?.InsertAtTop(&tint)?;
        }

        // Keep the layer as large as the rectangle.
        let fe: FrameworkElement = shape.cast()?;
        container.SetSize(Vector2 {
            X: fe.ActualWidth()? as f32,
            Y: fe.ActualHeight()? as f32,
        })?;
        let sized = container.clone();
        let size_token = fe.SizeChanged(&SizeChangedEventHandler::new(move |_, args| {
            shield("blur resize", || {
                if let Some(args) = args.as_ref() {
                    let s = args.NewSize()?;
                    sized.SetSize(Vector2 {
                        X: s.Width,
                        Y: s.Height,
                    })?;
                }
                Ok(())
            })
        }))?;
        ElementCompositionPreview::SetElementChildVisual(shape, &container)?;
        Ok(BlurLayer {
            container,
            size_token,
        })
    }

    fn remove(self, shape: &Shape) {
        let _ = ElementCompositionPreview::SetElementChildVisual(shape, None::<&Visual>);
        if let Ok(fe) = shape.cast::<FrameworkElement>() {
            let _ = fe.RemoveSizeChanged(self.size_token);
        }
        let _ = self.container.Close();
    }
}

impl Frame {
    fn apply(&mut self, look: Look) {
        let Frame {
            fill, stroke, blur, ..
        } = self;

        if let Some(part) = fill.as_mut() {
            let key = (look.accent, look.argb, look.blur_amount.to_bits());
            if part.applied != Some(key) {
                let r = (|| -> Result<()> {
                    if look.accent != proto::ACCENT_BLUR {
                        if let Some(layer) = blur.take() {
                            layer.remove(&part.shape);
                        }
                    }
                    match look.accent {
                        proto::ACCENT_OPAQUE => part.show_solid(look.argb | 0xFF00_0000),
                        proto::ACCENT_CLEAR => part.show_solid(look.argb),
                        proto::ACCENT_ACRYLIC => part.show_acrylic(look.argb),
                        proto::ACCENT_BLUR => {
                            part.show_solid(0)?;
                            if let Some(layer) = blur.take() {
                                layer.remove(&part.shape);
                            }
                            *blur = Some(BlurLayer::build(
                                &part.shape,
                                look.blur_amount.max(0.0),
                                look.argb,
                            )?);
                            Ok(())
                        }
                        _ => part.give_back(),
                    }
                })();
                match r {
                    Ok(()) => part.applied = Some(key),
                    Err(e) => log::line(format!("apply background: {e}")),
                }
            }
        }

        if let Some(part) = stroke.as_mut() {
            let key = (u32::MAX, look.show_line, 0);
            if part.applied != Some(key) {
                let r = if look.show_line != 0 {
                    part.give_back()
                } else {
                    part.show_solid(0)
                };
                match r {
                    Ok(()) => part.applied = Some(key),
                    Err(e) => log::line(format!("apply line: {e}")),
                }
            }
        }

        self.set_black(look.accent != proto::ACCENT_NORMAL);
    }

    /// Paint the taskbar window black under the XAML island while a custom look is active.
    fn set_black(&mut self, on: bool) {
        if on == self.black {
            return;
        }
        let tray = self.tray;
        if on && !self.subclassed {
            let owner = unsafe { GetWindowThreadProcessId(tray, None) };
            if owner == unsafe { GetCurrentThreadId() } {
                self.subclassed =
                    unsafe { SetWindowSubclass(tray, Some(tray_proc), SUBCLASS_ID, 0) }.as_bool();
            }
            if !self.subclassed {
                log::line(format!("{:#x}: cannot subclass the taskbar window", tray.0 as usize));
            }
        }
        mark_black(tray, on);
        self.black = on;
        unsafe {
            let _ = InvalidateRect(Some(tray), None, true);
        }
    }

    /// Restore everything and stop tracking (DLL detaching).
    fn release(&mut self) {
        self.apply(Look::DEFAULT);
        if let Some(part) = self.fill.as_mut() {
            if let Some(layer) = self.blur.take() {
                layer.remove(&part.shape);
            }
        }
        for part in [self.fill.as_mut(), self.stroke.as_mut()].into_iter().flatten() {
            part.forget();
        }
        if self.subclassed {
            unsafe {
                let _ = RemoveWindowSubclass(self.tray, Some(tray_proc), SUBCLASS_ID);
            }
            self.subclassed = false;
        }
    }

    /// Element gone: just drop our references.
    fn drop_part(&mut self, handle: u64) {
        if self.fill.as_ref().is_some_and(|p| p.handle == handle) {
            if let Some(mut p) = self.fill.take() {
                if let Some(layer) = self.blur.take() {
                    layer.remove(&p.shape);
                }
                p.forget();
            }
        }
        if self.stroke.as_ref().is_some_and(|p| p.handle == handle) {
            if let Some(mut p) = self.stroke.take() {
                p.forget();
            }
        }
    }
}

const SUBCLASS_ID: usize = 0x5242_5442; // "RBTB"

fn mark_black(tray: HWND, on: bool) {
    let key = tray.0 as isize;
    let _ = BLACK.try_with(|b| {
        if let Ok(mut b) = b.try_borrow_mut() {
            b.retain(|t| *t != key);
            if on {
                b.push(key);
            }
        }
    });
}

unsafe extern "system" fn tray_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    id: usize,
    _data: usize,
) -> LRESULT {
    if msg == WM_PAINT {
        let key = hwnd.0 as isize;
        let black = BLACK
            .try_with(|b| b.try_borrow().map(|b| b.contains(&key)).unwrap_or(false))
            .unwrap_or(false);
        if black {
            unsafe {
                let mut rc = RECT::default();
                if GetClientRect(hwnd, &mut rc).is_ok() {
                    let dc = GetDCEx(Some(hwnd), None, DCX_WINDOW | DCX_CACHE);
                    if !dc.is_invalid() {
                        FillRect(dc, &rc, HBRUSH(GetStockObject(BLACK_BRUSH).0));
                        ReleaseDC(Some(hwnd), dc);
                    }
                }
            }
        }
    } else if msg == WM_NCDESTROY {
        unsafe {
            let _ = RemoveWindowSubclass(hwnd, Some(tray_proc), id);
        }
    }
    unsafe { DefSubclassProc(hwnd, msg, wp, lp) }
}

/// Re-apply the wanted look to every taskbar of the current UI thread.
fn sync_thread() {
    enum Next {
        Done,
        Busy,
        Retry,
    }
    let next = FRAMES
        .try_with(|cell| {
            let Ok(mut frames) = cell.try_borrow_mut() else {
                return Next::Busy;
            };
            if !crate::active() {
                for fr in frames.iter_mut() {
                    fr.release();
                }
                frames.clear();
                return Next::Done;
            }
            let mut next = Next::Done;
            for fr in frames.iter_mut() {
                if fr.locate() {
                    let look = desired(fr.tray);
                    fr.apply(look);
                } else if fr.tries < MAX_TRIES {
                    next = Next::Retry;
                }
            }
            next
        })
        .unwrap_or(Next::Done);
    match next {
        Next::Done => {}
        Next::Busy => defer(sync_thread),
        Next::Retry => ipc::retry_later(),
    }
}

// ───────────────────── registration (UI thread, from tree.rs) ─────────────────────

pub fn add_source(handle: u64) {
    let mut s = shared();
    if !s.sources.contains(&handle) {
        s.sources.push(handle);
    }
}

fn class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 64];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) } as usize;
    String::from_utf16_lossy(&buf[..n.min(buf.len())])
}

/// The taskbar window hosting a TaskbarFrame: the island whose content is the frame's XAML root.
fn find_tray(frame: u64) -> Result<Option<HWND>> {
    let diag = crate::diag()?;
    let element: UIElement = unsafe { diag.GetIInspectableFromHandle(frame)? }.cast()?;
    let root: IUnknown = element.XamlRoot()?.Content()?.cast()?;
    let sources = shared().sources.clone();
    for handle in sources {
        let Ok(obj) = (unsafe { diag.GetIInspectableFromHandle(handle) }) else {
            continue;
        };
        let Ok(source) = obj.cast::<DesktopWindowXamlSource>() else {
            continue;
        };
        // Fails with RPC_E_WRONG_THREAD for islands of other UI threads.
        let Ok(content) = source.Content() else {
            continue;
        };
        if content.cast::<IUnknown>()? != root {
            continue;
        }
        let island = unsafe { source.cast::<IDesktopWindowXamlSourceNative>()?.WindowHandle()? };
        shared().sources.retain(|h| *h != handle);
        return Ok(Some(unsafe { GetAncestor(island, GA_ROOT) }));
    }
    Ok(None)
}

/// About 20 s at ipc::RETRY_MS: plenty for a taskbar that is still being built.
const MAX_TRIES: u32 = 40;

impl Frame {
    /// True once we know which taskbar window this frame belongs to.
    fn locate(&mut self) -> bool {
        if !self.tray.0.is_null() {
            return true;
        }
        if self.tries >= MAX_TRIES {
            return false;
        }
        match find_tray(self.handle) {
            Ok(Some(tray)) => {
                self.tray = tray;
                log::line(format!(
                    "taskbar frame {:#x} in {} {:#x}",
                    self.handle,
                    class_name(tray),
                    tray.0 as usize
                ));
                true
            }
            other => {
                self.tries += 1;
                if self.tries == 1 || self.tries == MAX_TRIES {
                    let why = match other {
                        Err(e) => e.to_string(),
                        _ => "no matching XAML island".into(),
                    };
                    let end = if self.tries == 1 { "retrying" } else { "giving up" };
                    log::line(format!("taskbar frame {:#x}: {why}, {end}", self.handle));
                }
                false
            }
        }
    }
}

/// A Taskbar.TaskbarFrame appeared (one per taskbar).
pub fn add_frame(handle: u64) -> Result<()> {
    let queue = DispatcherQueue::GetForCurrentThread()?;
    {
        let mut s = shared();
        s.queues.retain(|(h, _)| *h != handle);
        s.queues.push((handle, queue));
    }
    let _ = FRAMES.try_with(|cell| {
        if let Ok(mut frames) = cell.try_borrow_mut() {
            if !frames.iter().any(|f| f.handle == handle) {
                frames.push(Frame {
                    handle,
                    tray: HWND::default(),
                    tries: 0,
                    fill: None,
                    stroke: None,
                    blur: None,
                    subclassed: false,
                    black: false,
                });
            }
        }
    });
    Ok(())
}

fn ancestor_named(start: &DependencyObject, name: &str) -> Option<FrameworkElement> {
    let mut cur = start.clone();
    for _ in 0..64 {
        if let Ok(fe) = cur.cast::<FrameworkElement>() {
            if fe.Name().is_ok_and(|n| n == name) {
                return Some(fe);
            }
        }
        cur = VisualTreeHelper::GetParent(&cur).ok()?;
    }
    None
}

/// BackgroundFill / BackgroundStroke appeared under some element `parent`.
pub fn add_part(parent: u64, handle: u64, is_fill: bool) -> Result<()> {
    let diag = crate::diag()?;
    let start: DependencyObject = unsafe { diag.GetIInspectableFromHandle(parent)? }.cast()?;
    let Some(frame) = ancestor_named(&start, "TaskbarFrame") else {
        return Ok(()); // a rectangle with the same name elsewhere in explorer's XAML
    };
    let frame_handle = unsafe { diag.GetHandleFromIInspectable(&frame.cast::<IInspectable>()?)? };
    let shape: Shape = unsafe { diag.GetIInspectableFromHandle(handle)? }.cast()?;
    let callback = shape.RegisterPropertyChangedCallback(
        &Shape::FillProperty()?,
        &DependencyPropertyChangedCallback::new(move |_, _| {
            shield("fill changed", || {
                on_fill_changed(handle);
                Ok(())
            })
        }),
    )?;
    add_frame(frame_handle)?; // normally known already
    let mut part = Some(Part {
        handle,
        shape,
        solid: None,
        acrylic: None,
        shown: None,
        windows: None,
        saved: None,
        applied: None,
        callback,
    });
    let _ = FRAMES.try_with(|cell| {
        if let Ok(mut frames) = cell.try_borrow_mut() {
            if let Some(fr) = frames.iter_mut().find(|f| f.handle == frame_handle) {
                let slot = if is_fill { &mut fr.fill } else { &mut fr.stroke };
                if let Some(mut old) = slot.take() {
                    old.forget();
                }
                *slot = part.take();
            }
        }
    });
    if let Some(mut p) = part {
        p.forget();
        log::line(format!("{handle:#x}: frame {frame_handle:#x} not registered"));
        return Ok(());
    }
    log::line(format!(
        "frame {frame_handle:#x}: {} {handle:#x}",
        if is_fill { "BackgroundFill" } else { "BackgroundStroke" }
    ));
    sync_thread();
    Ok(())
}

fn on_fill_changed(handle: u64) {
    if APPLYING.try_with(|a| a.get()).unwrap_or(true) {
        return;
    }
    let _ = FRAMES.try_with(|cell| {
        if let Ok(mut frames) = cell.try_borrow_mut() {
            for fr in frames.iter_mut() {
                for part in [fr.fill.as_mut(), fr.stroke.as_mut()].into_iter().flatten() {
                    if part.handle == handle {
                        if let Err(e) = part.external_change() {
                            log::line(format!("fill changed: {e}"));
                        }
                    }
                }
            }
        }
    });
}

/// Any element was removed (only its handle is valid now).
pub fn remove(handle: u64) {
    {
        let mut s = shared();
        s.sources.retain(|h| *h != handle);
        s.queues.retain(|(h, _)| *h != handle);
    }
    let _ = FRAMES.try_with(|cell| {
        if let Ok(mut frames) = cell.try_borrow_mut() {
            frames.retain_mut(|fr| {
                if fr.handle == handle {
                    for part in [fr.fill.as_mut(), fr.stroke.as_mut()].into_iter().flatten() {
                        part.forget();
                    }
                    if fr.black {
                        mark_black(fr.tray, false);
                    }
                    log::line(format!("taskbar frame {handle:#x} removed"));
                    return false;
                }
                fr.drop_part(handle);
                true
            });
        }
    });
}
