// gfx.rs — shared single-instance Direct2D/DirectWrite factories, render target creation,
// and deduplicated drawing helpers for both layered bar renderer and popups.
use std::cell::RefCell;
use std::sync::atomic::{AtomicU8, Ordering};
use windows::core::*;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1DCRenderTarget, ID2D1Factory1, ID2D1HwndRenderTarget,
    ID2D1RenderTarget, ID2D1SolidColorBrush, D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_ELLIPSE,
    D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_HWND_RENDER_TARGET_PROPERTIES,
    D2D1_PRESENT_OPTIONS_RETAIN_CONTENTS, D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE,
    D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_RENDER_TARGET_TYPE_HARDWARE,
    D2D1_RENDER_TARGET_TYPE_SOFTWARE, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
};
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat, DWRITE_FACTORY_TYPE_SHARED,
    DWRITE_MEASURING_MODE_NATURAL,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;

use crate::config::parse_color;
use crate::weather::WeatherKind;

const MODE_SOFTWARE: u8 = 0;
const MODE_HARDWARE: u8 = 1;
const MODE_AUTO: u8 = 2;

static RENDER_MODE: AtomicU8 = AtomicU8::new(MODE_SOFTWARE);

struct SharedFactories {
    d2d: ID2D1Factory1,
    dw: IDWriteFactory,
}

thread_local! {
    static FACTORIES: RefCell<Option<SharedFactories>> = const { RefCell::new(None) };
}

pub fn set_render_mode(mode: &str) {
    let v = match mode.trim().to_ascii_lowercase().as_str() {
        "hardware" | "hw" => MODE_HARDWARE,
        "auto" | "default" => MODE_AUTO,
        _ => MODE_SOFTWARE,
    };
    RENDER_MODE.store(v, Ordering::Relaxed);
}

fn target_type() -> D2D1_RENDER_TARGET_TYPE {
    match RENDER_MODE.load(Ordering::Relaxed) {
        MODE_HARDWARE => D2D1_RENDER_TARGET_TYPE_HARDWARE,
        MODE_AUTO => D2D1_RENDER_TARGET_TYPE_DEFAULT,
        _ => D2D1_RENDER_TARGET_TYPE_SOFTWARE,
    }
}

pub fn factories() -> Result<(ID2D1Factory1, IDWriteFactory)> {
    FACTORIES.with(|cell| {
        if let Some(ref f) = *cell.borrow() {
            return Ok((f.d2d.clone(), f.dw.clone()));
        }
        unsafe {
            let d2d: ID2D1Factory1 =
                D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let dw: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let out = (d2d.clone(), dw.clone());
            *cell.borrow_mut() = Some(SharedFactories { d2d, dw });
            Ok(out)
        }
    })
}

pub fn shutdown() {
    FACTORIES.with(|cell| {
        *cell.borrow_mut() = None;
    });
}

pub fn create_dc_rt(factory: &ID2D1Factory1) -> Result<ID2D1DCRenderTarget> {
    let props = D2D1_RENDER_TARGET_PROPERTIES {
        r#type: target_type(),
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
        },
        ..Default::default()
    };
    let rt = unsafe {
        factory.CreateDCRenderTarget(&props).or_else(|_| {
            let mut fallback = props;
            fallback.r#type = D2D1_RENDER_TARGET_TYPE_DEFAULT;
            factory.CreateDCRenderTarget(&fallback)
        })
    }?;
    // Grayscale AA is required on layered windows so white/gray text has clean alpha edges.
    unsafe {
        let _ = rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
    }
    Ok(rt)
}

pub fn create_hwnd_rt(
    factory: &ID2D1Factory1,
    hwnd: HWND,
    width: u32,
    height: u32,
    retain_contents: bool,
) -> Result<ID2D1HwndRenderTarget> {
    let hwnd_props = D2D1_HWND_RENDER_TARGET_PROPERTIES {
        hwnd,
        pixelSize: D2D_SIZE_U {
            width: width.max(1),
            height: height.max(1),
        },
        presentOptions: if retain_contents {
            D2D1_PRESENT_OPTIONS_RETAIN_CONTENTS
        } else {
            Default::default()
        },
    };
    let props = D2D1_RENDER_TARGET_PROPERTIES {
        r#type: target_type(),
        ..Default::default()
    };
    unsafe {
        factory
            .CreateHwndRenderTarget(&props, &hwnd_props)
            .or_else(|_| {
                let fallback = D2D1_RENDER_TARGET_PROPERTIES::default();
                factory.CreateHwndRenderTarget(&fallback, &hwnd_props)
            })
    }
}

#[inline]
pub fn c4(r: f32, g: f32, b: f32, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r, g, b, a }
}

#[inline]
pub fn col_hex(s: &str) -> D2D1_COLOR_F {
    let (a, r, g, b) = parse_color(s);
    D2D1_COLOR_F { r, g, b, a }
}

#[inline]
pub fn col_hex_opaque(s: &str) -> D2D1_COLOR_F {
    let (_, r, g, b) = parse_color(s);
    D2D1_COLOR_F { r, g, b, a: 1.0 }
}

#[inline]
pub fn mk_brush(rt: &ID2D1RenderTarget, c: D2D1_COLOR_F) -> Result<ID2D1SolidColorBrush> {
    unsafe { rt.CreateSolidColorBrush(&c, None) }
}

#[inline]
pub fn mk_ell(x: f32, y: f32, rx: f32, ry: f32) -> D2D1_ELLIPSE {
    let mut e = D2D1_ELLIPSE {
        radiusX: rx,
        radiusY: ry,
        ..Default::default()
    };
    e.point.X = x;
    e.point.Y = y;
    e
}

#[inline]
pub unsafe fn draw_line(
    rt: &ID2D1RenderTarget,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    brush: &ID2D1SolidColorBrush,
    w: f32,
) {
    let mut p0 = D2D1_ELLIPSE::default().point;
    p0.X = x0;
    p0.Y = y0;
    let mut p1 = p0;
    p1.X = x1;
    p1.Y = y1;
    unsafe {
        rt.DrawLine(p0, p1, brush, w, None);
    }
}

/// Zero-heap-allocation fast path for strings up to 128 UTF-16 code units.
#[inline]
pub unsafe fn draw_str(
    rt: &ID2D1RenderTarget,
    fmt: &IDWriteTextFormat,
    s: &str,
    l: f32,
    t: f32,
    r: f32,
    b: f32,
    brush: &ID2D1SolidColorBrush,
) {
    if r <= l || s.is_empty() {
        return;
    }
    let rc = D2D_RECT_F {
        left: l,
        top: t,
        right: r,
        bottom: b,
    };
    let mut stack_buf = [0u16; 128];
    let mut len = 0usize;
    let mut fits = true;
    for u in s.encode_utf16() {
        if len < stack_buf.len() {
            stack_buf[len] = u;
            len += 1;
        } else {
            fits = false;
            break;
        }
    }
    unsafe {
        if fits {
            rt.DrawText(
                &stack_buf[..len],
                fmt,
                &rc,
                brush,
                D2D1_DRAW_TEXT_OPTIONS_NONE,
                DWRITE_MEASURING_MODE_NATURAL,
            );
        } else {
            let heap: Vec<u16> = s.encode_utf16().collect();
            rt.DrawText(
                &heap,
                fmt,
                &rc,
                brush,
                D2D1_DRAW_TEXT_OPTIONS_NONE,
                DWRITE_MEASURING_MODE_NATURAL,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub unsafe fn draw_weather_icon(
    rt: &ID2D1RenderTarget,
    cx: f32,
    cy: f32,
    s: f32,
    kind: WeatherKind,
    is_day: bool,
    sun: &ID2D1SolidColorBrush,
    cloud: &ID2D1SolidColorBrush,
    accent: &ID2D1SolidColorBrush,
    bolt: &ID2D1SolidColorBrush,
) {
    let draw_cloud_s = |ox: f32, oy: f32| unsafe {
        rt.FillEllipse(&mk_ell(ox - 2.6 * s, oy + 0.6 * s, 3.1 * s, 2.7 * s), cloud);
        rt.FillEllipse(&mk_ell(ox + 0.6 * s, oy - 1.1 * s, 3.6 * s, 3.3 * s), cloud);
        rt.FillEllipse(&mk_ell(ox + 3.6 * s, oy + 0.9 * s, 2.6 * s, 2.4 * s), cloud);
        rt.FillRectangle(
            &D2D_RECT_F {
                left: ox - 3.1 * s,
                top: oy + 0.6 * s,
                right: ox + 4.1 * s,
                bottom: oy + 3.3 * s,
            },
            cloud,
        );
    };

    unsafe {
        match kind {
            WeatherKind::Clear => {
                let b = if is_day { sun } else { accent };
                rt.FillEllipse(&mk_ell(cx, cy, 4.6 * s, 4.6 * s), b);
            }
            WeatherKind::PartlyCloudy => {
                let b = if is_day { sun } else { accent };
                rt.FillEllipse(&mk_ell(cx - 2.2 * s, cy - 2.3 * s, 3.5 * s, 3.5 * s), b);
                draw_cloud_s(cx + 1.0 * s, cy + 1.3 * s);
            }
            WeatherKind::Cloudy | WeatherKind::Fog => {
                draw_cloud_s(cx, cy);
            }
            WeatherKind::Drizzle | WeatherKind::Rain => {
                draw_cloud_s(cx, cy - 1.4 * s);
                let lw = if s > 1.2 {
                    (1.4 * (s * 0.55)).max(1.3)
                } else {
                    1.4
                };
                for dx in [-2.8f32, 0.0, 2.8] {
                    draw_line(
                        rt,
                        cx + dx * s,
                        cy + 3.5 * s,
                        cx + (dx - 0.9) * s,
                        cy + 6.4 * s,
                        accent,
                        lw,
                    );
                }
            }
            WeatherKind::Storm => {
                draw_cloud_s(cx, cy - 1.4 * s);
                let lw = if s > 1.2 {
                    (1.6 * (s * 0.55)).max(1.5)
                } else {
                    1.6
                };
                draw_line(
                    rt,
                    cx + 0.9 * s,
                    cy + 2.5 * s,
                    cx - 1.4 * s,
                    cy + 6.5 * s,
                    bolt,
                    lw,
                );
            }
        }
    }
}
