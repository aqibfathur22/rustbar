// tree.rs — XAML visual tree watcher.
//
// XAML Diagnostics replays every element once AdviseVisualTreeChange is called and then reports
// additions/removals, each on the UI thread that owns the element. We only care about:
//   * DesktopWindowXamlSource      — the island hosting a taskbar (gives us its HWND),
//   * Taskbar.TaskbarFrame         — one per taskbar,
//   * Rectangle "BackgroundFill"   — the taskbar background brush,
//   * Rectangle "BackgroundStroke" — the 1px line along the taskbar edge.
use std::mem::ManuallyDrop;

use windows_core::{BSTR, PCWSTR, Result, implement};

use crate::bindings::diag::{
    IVisualTreeServiceCallback_Impl, IVisualTreeServiceCallback2, IVisualTreeServiceCallback2_Impl,
    ParentChildRelation, VisualElement, VisualElementState, VisualMutationType,
};
use crate::look;

const MUTATION_ADD: VisualMutationType = VisualMutationType(0);
const MUTATION_REMOVE: VisualMutationType = VisualMutationType(1);

const TYPE_XAML_SOURCE: &str = "Windows.UI.Xaml.Hosting.DesktopWindowXamlSource";
const TYPE_FRAME: &str = "Taskbar.TaskbarFrame";
const TYPE_RECTANGLE: &str = "Windows.UI.Xaml.Shapes.Rectangle";

/// Not agile, like TranslucentTB's watcher: XAML calls it directly on each UI thread.
#[implement(IVisualTreeServiceCallback2, Agile = false)]
pub struct Watcher;

/// XAML hands the element's strings to the callback, which must free them.
unsafe fn take(s: &ManuallyDrop<BSTR>) -> BSTR {
    unsafe { ManuallyDrop::into_inner(std::ptr::read(s)) }
}

fn is(s: &BSTR, ascii: &str) -> bool {
    let w: &[u16] = s;
    w.len() == ascii.len() && w.iter().copied().eq(ascii.encode_utf16())
}

impl IVisualTreeServiceCallback_Impl for Watcher_Impl {
    fn OnVisualTreeChange(
        &self,
        relation: &ParentChildRelation,
        element: &VisualElement,
        mutation: VisualMutationType,
    ) -> Result<()> {
        let (ty, name, _file, _hash) = unsafe {
            (
                take(&element.Type),
                take(&element.Name),
                take(&element.SrcInfo.FileName),
                take(&element.SrcInfo.Hash),
            )
        };
        if !crate::active() {
            return Ok(());
        }
        let handle = element.Handle;
        let parent = relation.Parent;
        let _ = crate::guard("visual tree change", || {
            if mutation == MUTATION_ADD {
                if is(&ty, TYPE_XAML_SOURCE) {
                    look::add_source(handle);
                } else if is(&ty, TYPE_FRAME) {
                    look::add_frame(handle)?;
                } else if is(&ty, TYPE_RECTANGLE) {
                    let fill = is(&name, "BackgroundFill");
                    if fill || is(&name, "BackgroundStroke") {
                        look::add_part(parent, handle, fill)?;
                    }
                }
            } else if mutation == MUTATION_REMOVE {
                look::remove(handle);
            }
            Ok(())
        });
        Ok(())
    }
}

impl IVisualTreeServiceCallback2_Impl for Watcher_Impl {
    fn OnElementStateChanged(
        &self,
        _element: u64,
        _state: VisualElementState,
        _context: &PCWSTR,
    ) -> Result<()> {
        Ok(())
    }
}
