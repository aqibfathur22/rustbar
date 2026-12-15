// renderer.rs — Direct2D DCRenderTarget + UpdateLayeredWindow clear 3-container monochrome bar renderer
use std::collections::HashMap;
use std::f32::consts::PI;
use windows::core::*;
use windows::Win32::Foundation::{COLORREF, D2DERR_RECREATE_TARGET, HWND, POINT, RECT, SIZE};
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::{
    ID2D1DCRenderTarget, ID2D1Factory1, ID2D1RenderTarget, ID2D1SolidColorBrush, ID2D1StrokeStyle,
    D2D1_ARC_SEGMENT, D2D1_ARC_SIZE_LARGE, D2D1_ARC_SIZE_SMALL, D2D1_CAP_STYLE_ROUND, D2D1_ELLIPSE,
    D2D1_ROUNDED_RECT, D2D1_STROKE_STYLE_PROPERTIES1, D2D1_SWEEP_DIRECTION_CLOCKWISE,
};
use windows::Win32::Graphics::DirectWrite::{
    IDWriteFactory, IDWriteTextFormat, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
    DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_METRICS,
};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, SelectObject, AC_SRC_ALPHA,
    AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS, HBITMAP, HDC,
    HGDIOBJ,
};
use windows::Win32::UI::WindowsAndMessaging::{UpdateLayeredWindow, ULW_ALPHA};

use crate::config::{BarConfig, Theme};
use crate::downloads::{fmt_speed_short, DlSnapshot};
use crate::gfx::{
    c4, col_hex, create_dc_rt, draw_line, draw_str, draw_weather_icon, factories, mk_brush, mk_ell,
};
use crate::metrics::Metrics;
use crate::weather::{WeatherData, WeatherKind};

const FMT_VAL: usize = 0;
const FMT_LBL: usize = 1;

const CONTAINER_PAD_X: f32 = 12.0;
const ITEM_GAP: f32 = 18.0;

/// Clickable region in client coordinates.
pub struct Hit {
    pub kind: String,
    pub rect: D2D_RECT_F,
}

#[derive(Clone, Copy)]
enum VisualKind {
    Dot,
    Weather(WeatherKind, bool),
    Ring(f32),
    Download(f32, bool, bool),
    Net,
    Volume(f32),
    Plain,
}

struct Widget {
    kind: String,
    label: String,
    text: String,
    sub_text: String,
    visual: VisualKind,
    w: f32,
}

struct Palette {
    key: String,
    fg: ID2D1SolidColorBrush,
    muted: ID2D1SolidColorBrush,
    accent: ID2D1SolidColorBrush,
    silver: ID2D1SolidColorBrush,
    border: ID2D1SolidColorBrush,
    wbg: ID2D1SolidColorBrush,
    track: ID2D1SolidColorBrush,
}

pub struct Renderer {
    hwnd: HWND,
    factory: ID2D1Factory1,
    rt: ID2D1DCRenderTarget,
    dw: IDWriteFactory,
    round_stroke: ID2D1StrokeStyle,
    mem_dc: HDC,
    bmp: HBITMAP,
    old_bmp: HGDIOBJ,
    fmt_val: IDWriteTextFormat,
    fmt_lbl: IDWriteTextFormat,
    font_key: String,
    pal: Option<Palette>,
    width_cache: [HashMap<String, f32>; 2],
    width: u32,
    height: u32,
    /// Strip background chosen by the backdrop state (None = theme background).
    bg_override: Option<D2D1_COLOR_F>,
}

impl Palette {
    fn new(rt: &ID2D1RenderTarget, theme: &Theme) -> Result<Self> {
        let key = format!(
            "{}|{}|{}|{}|{}",
            theme.foreground, theme.accent, theme.separator, theme.widget_bg, theme.background
        );
        Ok(Self {
            key,
            fg: mk_brush(rt, col_hex(&theme.foreground))?,
            muted: mk_brush(rt, c4(0.50, 0.50, 0.52, 1.0))?,
            accent: mk_brush(rt, col_hex(&theme.accent))?,
            silver: mk_brush(rt, c4(0.64, 0.64, 0.66, 1.0))?,
            border: mk_brush(rt, col_hex(&theme.separator))?,
            wbg: mk_brush(rt, col_hex(&theme.widget_bg))?,
            track: mk_brush(rt, c4(0.18, 0.18, 0.20, 1.0))?,
        })
    }
}

fn alloc_dib(width: u32, height: u32) -> Result<(HDC, HBITMAP, HGDIOBJ)> {
    unsafe {
        let dc = CreateCompatibleDC(None);
        if dc.0.is_null() {
            return Err(Error::from_win32());
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width.max(1) as i32,
                biHeight: -(height.max(1) as i32), // top-down BGRA
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let bmp = match CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(b) => b,
            Err(e) => {
                let _ = DeleteDC(dc);
                return Err(e);
            }
        };
        let old = SelectObject(dc, bmp.into());
        Ok((dc, bmp, old))
    }
}

impl Renderer {
    pub fn new(hwnd: HWND, width: u32, height: u32) -> Result<Self> {
        unsafe {
            let (factory, dw) = factories()?;
            let rt = create_dc_rt(&factory)?;
            let w = width.max(1);
            let h = height.max(1);
            let (mem_dc, bmp, old_bmp) = alloc_dib(w, h)?;

            let stroke_props = D2D1_STROKE_STYLE_PROPERTIES1 {
                startCap: D2D1_CAP_STYLE_ROUND,
                endCap: D2D1_CAP_STYLE_ROUND,
                ..Default::default()
            };
            let round_stroke: ID2D1StrokeStyle =
                factory.CreateStrokeStyle(&stroke_props, None)?.into();
            let (fmt_val, fmt_lbl) = create_formats(&dw, "Segoe UI", 12.0)?;

            Ok(Self {
                hwnd,
                factory,
                rt,
                dw,
                round_stroke,
                mem_dc,
                bmp,
                old_bmp,
                fmt_val,
                fmt_lbl,
                font_key: "Segoe UI|12".into(),
                pal: None,
                width_cache: [HashMap::new(), HashMap::new()],
                width: w,
                height: h,
                bg_override: None,
            })
        }
    }

    /// Paint the strip behind the containers with a straight-alpha 0xAARRGGBB color (None = theme).
    pub fn set_background(&mut self, argb: Option<u32>) {
        self.bg_override = argb.map(|v| {
            let ch = |shift: u32| ((v >> shift) & 0xFF) as f32 / 255.0;
            c4(ch(16), ch(8), ch(0), ch(24))
        });
    }

    fn free_dib(&mut self) {
        unsafe {
            if !self.mem_dc.0.is_null() {
                if !self.old_bmp.0.is_null() {
                    let _ = SelectObject(self.mem_dc, self.old_bmp);
                    self.old_bmp = HGDIOBJ::default();
                }
                if !self.bmp.0.is_null() {
                    let _ = DeleteObject(self.bmp.into());
                    self.bmp = HBITMAP::default();
                }
                let _ = DeleteDC(self.mem_dc);
                self.mem_dc = HDC::default();
            }
        }
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        let nw = width.max(1);
        let nh = height.max(1);
        if nw == self.width && nh == self.height {
            return;
        }
        self.width = nw;
        self.height = nh;
        self.free_dib();
        if let Ok((dc, bmp, old)) = alloc_dib(nw, nh) {
            self.mem_dc = dc;
            self.bmp = bmp;
            self.old_bmp = old;
        }
    }

    fn recreate_target(&mut self, theme: &Theme) -> Result<()> {
        self.rt = create_dc_rt(&self.factory)?;
        let base: &ID2D1RenderTarget = &self.rt;
        self.pal = Some(Palette::new(base, theme)?);
        Ok(())
    }

    fn ensure_resources(&mut self, cfg: &BarConfig) -> Result<()> {
        let fkey = format!("{}|{}", cfg.bar.font_family, cfg.bar.font_size);
        if self.font_key != fkey {
            let (fv, fl) = create_formats(&self.dw, &cfg.bar.font_family, cfg.bar.font_size)?;
            self.fmt_val = fv;
            self.fmt_lbl = fl;
            self.font_key = fkey;
            for c in &mut self.width_cache {
                c.clear();
            }
        }
        let pkey = format!(
            "{}|{}|{}|{}|{}",
            cfg.theme.foreground,
            cfg.theme.accent,
            cfg.theme.separator,
            cfg.theme.widget_bg,
            cfg.theme.background
        );
        if self.pal.as_ref().map(|p| p.key != pkey).unwrap_or(true) {
            let base: &ID2D1RenderTarget = &self.rt;
            self.pal = Some(Palette::new(base, &cfg.theme)?);
        }
        Ok(())
    }

    fn measure_cached(&mut self, fmt_idx: usize, s: &str) -> f32 {
        if s.is_empty() {
            return 0.0;
        }
        if let Some(&w) = self.width_cache[fmt_idx].get(s) {
            return w;
        }
        let fmt = if fmt_idx == FMT_VAL {
            &self.fmt_val
        } else {
            &self.fmt_lbl
        };
        let w = measure_dwrite(&self.dw, fmt, s);
        if self.width_cache[fmt_idx].len() > 256 {
            self.width_cache[fmt_idx].clear();
        }
        self.width_cache[fmt_idx].insert(s.to_string(), w);
        w
    }

    pub fn draw(
        &mut self,
        cfg: &BarConfig,
        m: &Metrics,
        note: &str,
        weather: &WeatherData,
        dl: &DlSnapshot,
    ) -> Result<Vec<Hit>> {
        if self.mem_dc.0.is_null() {
            return Ok(Vec::new());
        }
        self.ensure_resources(cfg)?;

        let left = self.build_widgets(m, &cfg.widgets.left, note, weather, dl);
        let center = self.build_widgets(m, &cfg.widgets.center, note, weather, dl);
        let right = self.build_widgets(m, &cfg.widgets.right, note, weather, dl);

        let left_w = group_width(&left);
        let center_w = group_width(&center);
        let right_w = group_width(&right);

        let hits = match self.draw_to_dib(cfg, m, &left, &center, &right, left_w, center_w, right_w) {
            Ok(h) => h,
            Err(e) if e.code() == D2DERR_RECREATE_TARGET => {
                self.recreate_target(&cfg.theme)?;
                self.draw_to_dib(cfg, m, &left, &center, &right, left_w, center_w, right_w)?
            }
            Err(e) => return Err(e),
        };

        // Push premultiplied BGRA DIB to Windows DWM layered window (pptdst = None preserves SetWindowPos placement)
        unsafe {
            let size = SIZE {
                cx: self.width as i32,
                cy: self.height as i32,
            };
            let pt_src = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let _ = UpdateLayeredWindow(
                self.hwnd,
                None,
                None,
                Some(&size),
                Some(self.mem_dc),
                Some(&pt_src),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
        }

        Ok(hits)
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_to_dib(
        &self,
        cfg: &BarConfig,
        m: &Metrics,
        left: &[Widget],
        center: &[Widget],
        right: &[Widget],
        left_w: f32,
        center_w: f32,
        right_w: f32,
    ) -> Result<Vec<Hit>> {
        let h = self.height as f32;
        let w = self.width as f32;
        let pad = cfg.bar.padding;
        let group_gap = (pad * 0.75).max(6.0);
        let radius = cfg.theme.widget_radius;

        let mut hits = Vec::with_capacity(left.len() + center.len() + right.len());

        let bind_rc = RECT {
            left: 0,
            top: 0,
            right: self.width as i32,
            bottom: self.height as i32,
        };

        let pal = self.pal.as_ref().expect("palette initialized");
        let cache = &self.width_cache;
        let dw = &self.dw;
        let lookup = |fmt_idx: usize, fmt: &IDWriteTextFormat, s: &str| -> f32 {
            if s.is_empty() {
                return 0.0;
            }
            if let Some(&val) = cache[fmt_idx].get(s) {
                val
            } else {
                measure_dwrite(dw, fmt, s)
            }
        };

        unsafe {
            self.rt.BindDC(self.mem_dc, &bind_rc)?;
            self.rt.BeginDraw();
            let bg = self.bg_override.unwrap_or_else(|| col_hex(&cfg.theme.background));
            self.rt.Clear(Some(&bg));

            let base_rt: &ID2D1RenderTarget = &self.rt;

            // Container 1: Left (Time & Weather)
            let lx = pad;
            if !left.is_empty() {
                draw_group_container(
                    &self.factory,
                    base_rt,
                    &self.round_stroke,
                    &self.fmt_val,
                    &self.fmt_lbl,
                    pal,
                    m.volume_muted,
                    lx,
                    left_w,
                    h,
                    radius,
                    left,
                    &lookup,
                    &mut hits,
                )?;
            }

            // Container 3: Right (Disk | Network | Volume)
            let rx = if right_w > 0.0 {
                w - pad - right_w
            } else {
                w - pad
            };
            if !right.is_empty() {
                draw_group_container(
                    &self.factory,
                    base_rt,
                    &self.round_stroke,
                    &self.fmt_val,
                    &self.fmt_lbl,
                    pal,
                    m.volume_muted,
                    rx,
                    right_w,
                    h,
                    radius,
                    right,
                    &lookup,
                    &mut hits,
                )?;
            }

            // Container 2: Center (CPU | GPU | RAM)
            if !center.is_empty() {
                let left_end = if left_w > 0.0 { lx + left_w } else { pad };
                let right_start = if right_w > 0.0 { rx } else { w - pad };
                let mut cx = (w / 2.0 - center_w / 2.0).max(left_end + group_gap);
                if cx + center_w > right_start - group_gap {
                    cx = (right_start - group_gap - center_w).max(left_end + 4.0);
                }
                draw_group_container(
                    &self.factory,
                    base_rt,
                    &self.round_stroke,
                    &self.fmt_val,
                    &self.fmt_lbl,
                    pal,
                    m.volume_muted,
                    cx,
                    center_w,
                    h,
                    radius,
                    center,
                    &lookup,
                    &mut hits,
                )?;
            }

            self.rt.EndDraw(None, None)?;
        }

        Ok(hits)
    }

    fn build_widgets(
        &mut self,
        m: &Metrics,
        names: &[String],
        note: &str,
        weather: &WeatherData,
        dl: &DlSnapshot,
    ) -> Vec<Widget> {
        names
            .iter()
            .map(|n| {
                let mut sub_text = String::new();
                let (label, text, visual) = match n.as_str() {
                    "clock" => {
                        sub_text = m.date.clone();
                        (String::new(), m.clock.clone(), VisualKind::Dot)
                    }
                    "weather" => {
                        let temp = match weather.temp_c {
                            Some(t) => format!("{:.0}°C", t),
                            None => "--°".to_string(),
                        };
                        let mut city: String = weather.city.chars().take(14).collect();
                        if weather.city.chars().count() > 14 {
                            city.push('…');
                        }
                        sub_text = city;
                        (
                            String::new(),
                            temp,
                            VisualKind::Weather(weather.kind, weather.is_day),
                        )
                    }
                    "notepad" => ("NOTE".into(), note.to_string(), VisualKind::Plain),
                    "cpu" => {
                        let txt = match m.cpu_temp_c {
                            Some(t) => format!("{:.0}%  {:.0}°C", m.cpu_pct, t),
                            None => format!("{:.0}%", m.cpu_pct),
                        };
                        ("CPU".into(), txt, VisualKind::Ring(m.cpu_pct / 100.0))
                    }
                    "gpu" => (
                        "GPU".into(),
                        format!("{:.0}%", m.gpu_pct),
                        VisualKind::Ring(m.gpu_pct / 100.0),
                    ),
                    "ram" => (
                        "RAM".into(),
                        format!("{:.1}/{:.1}G", m.ram_used_gb, m.ram_total_gb),
                        VisualKind::Ring(m.ram_pct / 100.0),
                    ),
                    "disk" => {
                        let summary = format_disks_summary(&m.disks_info);
                        let max_pct = m
                            .disks_info
                            .iter()
                            .map(|d| d.pct / 100.0)
                            .fold(0.0f32, f32::max);
                        (String::new(), summary, VisualKind::Ring(max_pct))
                    }
                    "network" => {
                        let dn = fmt_rate(m.net_rx_kbps);
                        let up = fmt_rate(m.net_tx_kbps);
                        sub_text = up;
                        (String::new(), dn, VisualKind::Net)
                    }
                    "volume" => {
                        let val = if m.volume_muted {
                            "MUTE".to_string()
                        } else {
                            format!("{:.0}%", m.volume_pct)
                        };
                        (String::new(), val, VisualKind::Volume(m.volume_pct))
                    }
                    "downloads" => {
                        if !dl.connected {
                            (
                                "DL".into(),
                                "Off".into(),
                                VisualKind::Download(0.0, false, false),
                            )
                        } else if dl.active > 0 {
                            let val = format!(
                                "{:.0}% · {}",
                                dl.avg_pct,
                                fmt_speed_short(dl.total_speed_bps)
                            );
                            (
                                "DL".into(),
                                val,
                                VisualKind::Download(
                                    (dl.avg_pct / 100.0).clamp(0.0, 1.0),
                                    true,
                                    true,
                                ),
                            )
                        } else {
                            (
                                "DL".into(),
                                "Idle".into(),
                                VisualKind::Download(0.0, false, true),
                            )
                        }
                    }
                    other => (other.to_string(), "?".into(), VisualKind::Plain),
                };

                let w = self.compute_item_width(&label, &text, &sub_text, visual);
                Widget {
                    kind: n.clone(),
                    label,
                    text,
                    sub_text,
                    visual,
                    w,
                }
            })
            .collect()
    }

    fn compute_item_width(&mut self, label: &str, text: &str, sub: &str, visual: VisualKind) -> f32 {
        let lbl_w = if label.is_empty() {
            0.0
        } else {
            self.measure_cached(FMT_LBL, label) + 6.0
        };
        let val_w = self.measure_cached(FMT_VAL, text);
        let sub_w = if sub.is_empty() {
            0.0
        } else {
            self.measure_cached(FMT_LBL, sub) + 6.0
        };

        match visual {
            VisualKind::Dot => 10.0 + val_w + sub_w,
            VisualKind::Weather(_, _) => 20.0 + val_w + sub_w,
            VisualKind::Ring(_) => 21.0 + lbl_w + val_w,
            VisualKind::Download(_, active, _) => {
                let icon_w = if active { 21.0 } else { 14.0 };
                icon_w + lbl_w + val_w
            }
            VisualKind::Net => {
                let arr_dn = self.measure_cached(FMT_LBL, "↓") + 3.0;
                let arr_up = self.measure_cached(FMT_LBL, "↑") + 3.0;
                let up_w = self.measure_cached(FMT_VAL, sub);
                arr_dn + val_w + 10.0 + arr_up + up_w
            }
            VisualKind::Volume(_) => 20.0 + val_w,
            VisualKind::Plain => lbl_w + val_w,
        }
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        self.free_dib();
    }
}

fn group_width(items: &[Widget]) -> f32 {
    if items.is_empty() {
        return 0.0;
    }
    let items_sum: f32 = items.iter().map(|w| w.w).sum();
    let gaps = ITEM_GAP * (items.len().saturating_sub(1) as f32);
    CONTAINER_PAD_X * 2.0 + items_sum + gaps
}

pub fn format_disks_summary(disks: &[crate::metrics::DiskEntry]) -> String {
    match disks.len() {
        0 => "N/A".to_string(),
        1 => {
            let d = &disks[0];
            format!("{}: {:.0}%", short_drive(&d.mount), d.pct)
        }
        2 => {
            let d0 = &disks[0];
            let d1 = &disks[1];
            format!(
                "{}: {:.0}% · {}: {:.0}%",
                short_drive(&d0.mount),
                d0.pct,
                short_drive(&d1.mount),
                d1.pct
            )
        }
        k => {
            let d0 = &disks[0];
            let d1 = &disks[1];
            format!(
                "{}: {:.0}% · {}: {:.0}% +{}",
                short_drive(&d0.mount),
                d0.pct,
                short_drive(&d1.mount),
                d1.pct,
                k - 2
            )
        }
    }
}

fn short_drive(mount: &str) -> &str {
    mount.trim_end_matches(['\\', '/', ':'])
}

pub fn fmt_rate(kbps: f64) -> String {
    if kbps >= 1024.0 * 1024.0 {
        format!("{:.2} GB/s", kbps / (1024.0 * 1024.0))
    } else if kbps >= 1024.0 {
        format!("{:.1} MB/s", kbps / 1024.0)
    } else {
        format!("{:.0} KB/s", kbps)
    }
}

fn measure_dwrite(dw: &IDWriteFactory, fmt: &IDWriteTextFormat, s: &str) -> f32 {
    if s.is_empty() {
        return 0.0;
    }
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
        let heap: Vec<u16>;
        let slice = if fits {
            &stack_buf[..len]
        } else {
            heap = s.encode_utf16().collect();
            &heap
        };
        let Ok(layout) = dw.CreateTextLayout(slice, fmt, 600.0, 40.0) else {
            return s.chars().count() as f32 * 7.2;
        };
        let mut tm = DWRITE_TEXT_METRICS::default();
        if layout.GetMetrics(&mut tm).is_ok() {
            tm.widthIncludingTrailingWhitespace.ceil()
        } else {
            s.chars().count() as f32 * 7.2
        }
    }
}

fn create_formats(
    dw: &IDWriteFactory,
    family: &str,
    size: f32,
) -> Result<(IDWriteTextFormat, IDWriteTextFormat)> {
    let fname: Vec<u16> = family.encode_utf16().chain(Some(0)).collect();
    unsafe {
        let fmt_val = dw.CreateTextFormat(
            PCWSTR(fname.as_ptr()),
            None,
            DWRITE_FONT_WEIGHT_SEMI_BOLD,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            size,
            w!("en-us"),
        )?;
        fmt_val.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING)?;
        fmt_val.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;

        let fmt_lbl = dw.CreateTextFormat(
            PCWSTR(fname.as_ptr()),
            None,
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            size - 0.5,
            w!("en-us"),
        )?;
        fmt_lbl.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING)?;
        fmt_lbl.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;

        Ok((fmt_val, fmt_lbl))
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_group_container<F>(
    factory: &ID2D1Factory1,
    rt: &ID2D1RenderTarget,
    round_stroke: &ID2D1StrokeStyle,
    fmt_val: &IDWriteTextFormat,
    fmt_lbl: &IDWriteTextFormat,
    pal: &Palette,
    muted: bool,
    x: f32,
    total_w: f32,
    bar_h: f32,
    radius: f32,
    items: &[Widget],
    measure: &F,
    hits: &mut Vec<Hit>,
) -> Result<()>
where
    F: Fn(usize, &IDWriteTextFormat, &str) -> f32,
{
    let inset = ((bar_h - 28.0) / 2.0).clamp(3.0, 6.0);
    let rect = D2D_RECT_F {
        left: x,
        top: inset,
        right: x + total_w,
        bottom: bar_h - inset,
    };
    let cy = bar_h * 0.5;

    unsafe {
        let rr = D2D1_ROUNDED_RECT {
            rect,
            radiusX: radius,
            radiusY: radius,
        };
        rt.FillRoundedRectangle(&rr, &pal.wbg);
        rt.DrawRoundedRectangle(&rr, &pal.border, 1.0, None);
    }

    let mut cx = x + CONTAINER_PAD_X;
    for (idx, wd) in items.iter().enumerate() {
        let hit_left = if idx == 0 { x } else { cx - ITEM_GAP * 0.5 };
        let hit_right = if idx + 1 == items.len() {
            x + total_w
        } else {
            cx + wd.w + ITEM_GAP * 0.5
        };

        draw_item(
            factory,
            rt,
            round_stroke,
            fmt_val,
            fmt_lbl,
            pal,
            muted,
            cx,
            cx + wd.w,
            bar_h,
            cy,
            wd,
            measure,
        );

        hits.push(Hit {
            kind: wd.kind.clone(),
            rect: D2D_RECT_F {
                left: hit_left,
                top: inset,
                right: hit_right,
                bottom: bar_h - inset,
            },
        });

        cx += wd.w;
        if idx + 1 < items.len() {
            let div_x = cx + ITEM_GAP * 0.5;
            unsafe {
                draw_line(rt, div_x, cy - 7.0, div_x, cy + 7.0, &pal.border, 1.0);
            }
            cx += ITEM_GAP;
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn draw_item<F>(
    factory: &ID2D1Factory1,
    rt: &ID2D1RenderTarget,
    round_stroke: &ID2D1StrokeStyle,
    fmt_val: &IDWriteTextFormat,
    fmt_lbl: &IDWriteTextFormat,
    pal: &Palette,
    muted: bool,
    start_x: f32,
    right_edge: f32,
    bar_h: f32,
    cy: f32,
    wd: &Widget,
    measure: &F,
) where
    F: Fn(usize, &IDWriteTextFormat, &str) -> f32,
{
    let mut cx = start_x;
    unsafe {
        match wd.visual {
            VisualKind::Dot => {
                rt.FillEllipse(&mk_ell(cx + 2.8, cy, 2.8, 2.8), &pal.accent);
                cx += 10.0;
                draw_str(rt, fmt_val, &wd.text, cx, 0.0, right_edge, bar_h, &pal.fg);
                if !wd.sub_text.is_empty() {
                    let vw = measure(FMT_VAL, fmt_val, &wd.text);
                    draw_str(
                        rt,
                        fmt_lbl,
                        &wd.sub_text,
                        cx + vw + 6.0,
                        0.0,
                        right_edge,
                        bar_h,
                        &pal.muted,
                    );
                }
            }
            VisualKind::Weather(kind, is_day) => {
                draw_weather_icon(
                    rt,
                    cx + 7.0,
                    cy,
                    1.0,
                    kind,
                    is_day,
                    &pal.accent,
                    &pal.silver,
                    &pal.accent,
                    &pal.silver,
                );
                cx += 20.0;
                draw_str(rt, fmt_val, &wd.text, cx, 0.0, right_edge, bar_h, &pal.fg);
                if !wd.sub_text.is_empty() {
                    let vw = measure(FMT_VAL, fmt_val, &wd.text);
                    draw_str(
                        rt,
                        fmt_lbl,
                        &wd.sub_text,
                        cx + vw + 6.0,
                        0.0,
                        right_edge,
                        bar_h,
                        &pal.muted,
                    );
                }
            }
            VisualKind::Ring(pct) => {
                draw_ring_gauge(factory, rt, round_stroke, pal, cx + 7.5, cy, 7.2, pct);
                cx += 21.0;
                if !wd.label.is_empty() {
                    draw_str(rt, fmt_lbl, &wd.label, cx, 0.0, right_edge, bar_h, &pal.muted);
                    cx += measure(FMT_LBL, fmt_lbl, &wd.label) + 6.0;
                }
                draw_str(rt, fmt_val, &wd.text, cx, 0.0, right_edge, bar_h, &pal.fg);
            }
            VisualKind::Download(pct, active, connected) => {
                if active {
                    draw_ring_gauge(factory, rt, round_stroke, pal, cx + 7.5, cy, 7.2, pct);
                    cx += 21.0;
                } else {
                    let b = if connected { &pal.accent } else { &pal.muted };
                    draw_str(rt, fmt_val, "↓", cx, 0.0, cx + 14.0, bar_h, b);
                    cx += 14.0;
                }
                if !wd.label.is_empty() {
                    draw_str(rt, fmt_lbl, &wd.label, cx, 0.0, right_edge, bar_h, &pal.muted);
                    cx += measure(FMT_LBL, fmt_lbl, &wd.label) + 6.0;
                }
                let vbrush = if connected { &pal.fg } else { &pal.muted };
                draw_str(rt, fmt_val, &wd.text, cx, 0.0, right_edge, bar_h, vbrush);
            }
            VisualKind::Net => {
                let arr_dn = measure(FMT_LBL, fmt_lbl, "↓");
                let dn_w = measure(FMT_VAL, fmt_val, &wd.text);
                let arr_up = measure(FMT_LBL, fmt_lbl, "↑");

                draw_str(rt, fmt_lbl, "↓", cx, 0.0, right_edge, bar_h, &pal.muted);
                cx += arr_dn + 3.0;
                draw_str(rt, fmt_val, &wd.text, cx, 0.0, right_edge, bar_h, &pal.fg);
                cx += dn_w + 10.0;
                draw_str(rt, fmt_lbl, "↑", cx, 0.0, right_edge, bar_h, &pal.muted);
                cx += arr_up + 3.0;
                draw_str(rt, fmt_val, &wd.sub_text, cx, 0.0, right_edge, bar_h, &pal.fg);
            }
            VisualKind::Volume(vol_pct) => {
                draw_volume_icon(factory, rt, round_stroke, pal, cx, cy, muted, vol_pct);
                cx += 20.0;
                let vbrush = if muted { &pal.muted } else { &pal.fg };
                draw_str(rt, fmt_val, &wd.text, cx, 0.0, right_edge, bar_h, vbrush);
            }
            VisualKind::Plain => {
                if !wd.label.is_empty() {
                    draw_str(rt, fmt_lbl, &wd.label, cx, 0.0, right_edge, bar_h, &pal.muted);
                    cx += measure(FMT_LBL, fmt_lbl, &wd.label) + 6.0;
                }
                draw_str(rt, fmt_val, &wd.text, cx, 0.0, right_edge, bar_h, &pal.fg);
            }
        }
    }
}

unsafe fn draw_ring_gauge(
    factory: &ID2D1Factory1,
    rt: &ID2D1RenderTarget,
    stroke: &ID2D1StrokeStyle,
    pal: &Palette,
    cx: f32,
    cy: f32,
    r: f32,
    pct: f32,
) {
    unsafe {
        let ell = mk_ell(cx, cy, r, r);
        rt.DrawEllipse(&ell, &pal.track, 2.2, None);

        let p = pct.clamp(0.0, 1.0);
        if p <= 0.01 {
            return;
        }
        let sweep = (p * 2.0 * PI).min(2.0 * PI - 0.001);
        let a0 = -PI / 2.0;
        let a1 = a0 + sweep;
        let mut start = ell.point;
        start.X = cx + r * a0.cos();
        start.Y = cy + r * a0.sin();
        let mut seg = D2D1_ARC_SEGMENT {
            size: D2D_SIZE_F { width: r, height: r },
            rotationAngle: 0.0,
            sweepDirection: D2D1_SWEEP_DIRECTION_CLOCKWISE,
            arcSize: if sweep > PI {
                D2D1_ARC_SIZE_LARGE
            } else {
                D2D1_ARC_SIZE_SMALL
            },
            ..Default::default()
        };
        seg.point.X = cx + r * a1.cos();
        seg.point.Y = cy + r * a1.sin();

        if let Ok(geo) = factory.CreatePathGeometry() {
            if let Ok(sink) = geo.Open() {
                sink.BeginFigure(start, D2D1_FIGURE_BEGIN_HOLLOW);
                sink.AddArc(&seg);
                sink.EndFigure(D2D1_FIGURE_END_OPEN);
                let _ = sink.Close();
                rt.DrawGeometry(&geo, &pal.accent, 2.2, Some(stroke));
            }
        }
    }
}

unsafe fn draw_arc_deg(
    factory: &ID2D1Factory1,
    rt: &ID2D1RenderTarget,
    stroke: &ID2D1StrokeStyle,
    brush: &ID2D1SolidColorBrush,
    cx: f32,
    cy: f32,
    r: f32,
    deg_half: f32,
    width: f32,
) {
    let rad = deg_half * PI / 180.0;
    let mut start = D2D1_ELLIPSE::default().point;
    start.X = cx + r * (-rad).cos();
    start.Y = cy + r * (-rad).sin();
    let mut seg = D2D1_ARC_SEGMENT {
        size: D2D_SIZE_F { width: r, height: r },
        rotationAngle: 0.0,
        sweepDirection: D2D1_SWEEP_DIRECTION_CLOCKWISE,
        arcSize: D2D1_ARC_SIZE_SMALL,
        ..Default::default()
    };
    seg.point.X = cx + r * rad.cos();
    seg.point.Y = cy + r * rad.sin();
    unsafe {
        if let Ok(geo) = factory.CreatePathGeometry() {
            if let Ok(sink) = geo.Open() {
                sink.BeginFigure(start, D2D1_FIGURE_BEGIN_HOLLOW);
                sink.AddArc(&seg);
                sink.EndFigure(D2D1_FIGURE_END_OPEN);
                let _ = sink.Close();
                rt.DrawGeometry(&geo, brush, width, Some(stroke));
            }
        }
    }
}

unsafe fn draw_volume_icon(
    factory: &ID2D1Factory1,
    rt: &ID2D1RenderTarget,
    stroke: &ID2D1StrokeStyle,
    pal: &Palette,
    x: f32,
    cy: f32,
    muted: bool,
    vol_pct: f32,
) {
    let icon_brush = if muted { &pal.muted } else { &pal.accent };
    unsafe {
        // Speaker body + flared cone polygon
        if let Ok(geo) = factory.CreatePathGeometry() {
            if let Ok(sink) = geo.Open() {
                let mut pt = D2D1_ELLIPSE::default().point;
                pt.X = x + 1.0;
                pt.Y = cy - 2.3;
                sink.BeginFigure(pt, D2D1_FIGURE_BEGIN_FILLED);

                for (px, py) in [
                    (x + 3.8, cy - 2.3),
                    (x + 7.8, cy - 5.2),
                    (x + 7.8, cy + 5.2),
                    (x + 3.8, cy + 2.3),
                    (x + 1.0, cy + 2.3),
                ] {
                    pt.X = px;
                    pt.Y = py;
                    sink.AddLine(pt);
                }
                sink.EndFigure(D2D1_FIGURE_END_CLOSED);
                let _ = sink.Close();
                rt.FillGeometry(&geo, icon_brush, None);
            }
        }

        if muted || vol_pct <= 0.5 {
            draw_line(rt, x + 10.5, cy - 2.5, x + 14.8, cy + 2.5, &pal.muted, 1.4);
            draw_line(rt, x + 10.5, cy + 2.5, x + 14.8, cy - 2.5, &pal.muted, 1.4);
        } else {
            draw_arc_deg(factory, rt, stroke, &pal.silver, x + 8.5, cy, 3.2, 46.0, 1.3);
            if vol_pct > 45.0 {
                draw_arc_deg(factory, rt, stroke, &pal.silver, x + 8.5, cy, 5.8, 46.0, 1.3);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::DiskEntry;

    #[test]
    fn formats_disk_summary_with_space_and_no_dsk() {
        let one = vec![DiskEntry {
            mount: "C:\\".into(),
            name: "OS".into(),
            fs: "NTFS".into(),
            used_gb: 31.3,
            total_gb: 118.2,
            free_gb: 86.9,
            pct: 27.0,
        }];
        assert_eq!(format_disks_summary(&one), "C: 27%");

        let two = vec![
            one[0].clone(),
            DiskEntry {
                mount: "D:\\".into(),
                name: "Data".into(),
                fs: "NTFS".into(),
                used_gb: 224.4,
                total_gb: 476.9,
                free_gb: 252.6,
                pct: 47.0,
            },
        ];
        assert_eq!(format_disks_summary(&two), "C: 27% · D: 47%");
    }

    #[test]
    fn formats_flexible_network_rate() {
        assert_eq!(fmt_rate(0.0), "0 KB/s");
        assert_eq!(fmt_rate(42.4), "42 KB/s");
        assert_eq!(fmt_rate(1536.0), "1.5 MB/s");
        assert_eq!(fmt_rate(1024.0 * 1024.0 * 1.25), "1.25 GB/s");
    }
}
