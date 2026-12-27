#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! perf-monitor — lightweight always-on-top performance overlay for Windows.
//!
//! * UI: eframe/egui with the OpenGL (glow) backend only (no wgpu / tokio / bevy).
//! * Metrics: sysinfo (CPU/RAM), DXGI + NVML/WMI (GPU), WMI thermal zones (CPU temp),
//!   and a bundled PresentMon (FPS / 1% Low / 0.1% Low) that runs in both modes.

mod gpu;
mod monitor;

use std::ffi::c_void;
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, pos2, vec2, Align2, Color32, CornerRadius, CursorIcon, FontData, FontDefinitions,
    FontFamily, FontId, Key, Painter, Pos2, Rect, Sense, Stroke, StrokeKind, Ui, UiBuilder, Vec2,
    ViewportCommand,
};
use monitor::{Cmd, Mode, Snapshot, Worker};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetWindowRect, SetWindowPos, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOSIZE,
    SWP_NOOWNERZORDER,
};

// ---------------------------------------------------------------------------------------
// Layout constants (in logical points)
// ---------------------------------------------------------------------------------------

const APP_TITLE: &str = "Perf Monitor";
const SIMPLE_W: f32 = 304.0;
const ADV_W: f32 = 388.0;
const MIN_W: f32 = 220.0;
const THIN_H: f32 = 30.0;
const MIN_H: f32 = THIN_H;
const THIN_THRESHOLD: f32 = 52.0;
const HEADER_H: f32 = 30.0;
const PAD_X: f32 = 14.0;
const TOP_PAD: f32 = 10.0;
const BOT_PAD: f32 = 10.0;
const ROW_H: f32 = 24.0;
const RADIUS: u8 = 10;
/// Magnet distance (physical pixels) when dragging the window near a work-area corner.
const SNAP_PX: i32 = 28;
const HINT_TEXT: &str = "Tab / ПКМ — режим · 2× клик — свернуть";

// ---------------------------------------------------------------------------------------
// Palette
// ---------------------------------------------------------------------------------------

const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Color32 {
    Color32::from_rgba_unmultiplied_const(r, g, b, a)
}

const COL_BG: Color32 = rgba(13, 15, 21, 214);
const COL_BORDER: Color32 = rgba(255, 255, 255, 24);
const COL_SEP: Color32 = rgba(255, 255, 255, 18);
const COL_TEXT: Color32 = Color32::from_rgb(241, 245, 249);
const COL_DIM: Color32 = Color32::from_rgb(148, 158, 176);
const COL_FAINT: Color32 = Color32::from_rgb(98, 108, 126);
const COL_TRACK: Color32 = rgba(255, 255, 255, 22);
const COL_CPU: Color32 = Color32::from_rgb(96, 165, 250);
const COL_GPU: Color32 = Color32::from_rgb(74, 222, 128);
const COL_RAM: Color32 = Color32::from_rgb(251, 191, 36);
const COL_VRAM: Color32 = Color32::from_rgb(192, 132, 252);
const COL_FPS: Color32 = Color32::from_rgb(94, 234, 212);
const COL_CLOSE_HOVER: Color32 = rgba(239, 68, 68, 64);
const COL_GRIP: Color32 = rgba(148, 158, 176, 150);

fn mode_accent(mode: Mode) -> Color32 {
    match mode {
        Mode::Simple => COL_CPU,
        Mode::Advanced => COL_FPS,
    }
}

fn mode_width(mode: Mode) -> f32 {
    match mode {
        Mode::Simple => SIMPLE_W,
        Mode::Advanced => ADV_W,
    }
}

fn mode_idx(mode: Mode) -> usize {
    match mode {
        Mode::Simple => 0,
        Mode::Advanced => 1,
    }
}

fn with_alpha(c: Color32, a: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), a)
}

// ---------------------------------------------------------------------------------------
// Fonts
// ---------------------------------------------------------------------------------------

fn f_reg(size: f32) -> FontId {
    FontId::new(size, FontFamily::Proportional)
}
fn f_sb(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("sb".into()))
}
fn f_mono(size: f32) -> FontId {
    FontId::new(size, FontFamily::Monospace)
}
fn f_monob(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("mb".into()))
}

/// Loads Segoe UI / Segoe UI Semibold / Consolas / Consolas Bold from the Windows font
/// directory.  egui's bundled fonts are not pulled in, which keeps the memory footprint
/// small; Consolas and Segoe UI cover Latin, Cyrillic and the punctuation used by the UI.
fn setup_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::empty();
    let dir = std::path::Path::new(r"C:\Windows\Fonts");
    let load = |fonts: &mut FontDefinitions, name: &str, file: &str| -> Option<String> {
        let bytes = std::fs::read(dir.join(file)).ok()?;
        fonts
            .font_data
            .insert(name.to_owned(), Arc::new(FontData::from_owned(bytes)));
        Some(name.to_owned())
    };

    let reg = load(&mut fonts, "pm_segoe", "segoeui.ttf");
    let sb = load(&mut fonts, "pm_segoe_sb", "seguisb.ttf");
    let mono = load(&mut fonts, "pm_consola", "consola.ttf");
    let monob = load(&mut fonts, "pm_consola_b", "consolab.ttf");

    let mut prop = Vec::new();
    if let Some(n) = &reg {
        prop.push(n.clone());
    }

    let mut sb_family = Vec::new();
    if let Some(n) = &sb {
        sb_family.push(n.clone());
    }
    sb_family.extend(prop.iter().cloned());

    let mut mono_family = Vec::new();
    if let Some(n) = &mono {
        mono_family.push(n.clone());
    }

    let mut mb_family = Vec::new();
    if let Some(n) = &monob {
        mb_family.push(n.clone());
    }
    mb_family.extend(mono_family.iter().cloned());

    fonts
        .families
        .insert(FontFamily::Proportional, prop);
    fonts
        .families
        .insert(FontFamily::Monospace, mono_family);
    fonts
        .families
        .insert(FontFamily::Name("sb".into()), sb_family);
    fonts
        .families
        .insert(FontFamily::Name("mb".into()), mb_family);

    ctx.set_fonts(fonts);
}

fn setup_style(ctx: &egui::Context) {
    ctx.all_styles_mut(|style| {
        style.spacing.scroll.floating = true;
        style.spacing.scroll.bar_width = 6.0;
        style.spacing.scroll.floating_width = 3.0;
        style.spacing.scroll.bar_inner_margin = 3.0;
        style.visuals.widgets.inactive.fg_stroke.color = rgba(226, 232, 240, 150);
        style.visuals.widgets.hovered.fg_stroke.color = rgba(241, 245, 249, 225);
        style.visuals.widgets.active.fg_stroke.color = rgba(241, 245, 249, 255);
    });
}

// ---------------------------------------------------------------------------------------
// Formatting helpers
// ---------------------------------------------------------------------------------------

const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

fn na(ready: bool) -> &'static str {
    if ready {
        "N/A"
    } else {
        "—"
    }
}

fn fmt_pct(v: f32) -> String {
    format!("{:.0}%", v.clamp(0.0, 100.0))
}

/// Frame rate: whole numbers from 10 fps up, one decimal below so low 1%/0.1% values
/// never collapse to "0".
fn fmt_rate(v: f32) -> String {
    if !v.is_finite() || v <= 0.0 {
        "0.0".to_owned()
    } else if v >= 9.95 {
        format!("{:.0}", v)
    } else {
        format!("{:.1}", v)
    }
}

fn fmt_mem(used: u64, total: u64) -> String {
    format!(
        "{:.1} / {:.1} GB",
        used as f64 / GIB,
        total as f64 / GIB
    )
}

fn fmt_ghz(mhz: u64) -> String {
    format!("{:.2} GHz", mhz as f64 / 1000.0)
}

fn fmt_uptime(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    format!("{:02}:{:02}:{:02}", h, m, s)
}

/// Truncates `text` with an ellipsis so that it fits into `max_w` points.
fn fit_text(p: &Painter, text: &str, font: &FontId, max_w: f32) -> String {
    if max_w <= 0.0 || text.is_empty() {
        return String::new();
    }
    if p.layout_no_wrap(text.to_owned(), font.clone(), Color32::WHITE)
        .size()
        .x
        <= max_w
    {
        return text.to_owned();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut lo = 0usize;
    let mut hi = chars.len();
    while lo < hi {
        let mid = (lo + hi + 1) / 2;
        let mut s: String = chars[..mid].iter().collect();
        s.push('…');
        if p.layout_no_wrap(s, font.clone(), Color32::WHITE)
            .size()
            .x
            <= max_w
        {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let mut out: String = chars[..lo].iter().collect();
    let keep = out.trim_end().len();
    out.truncate(keep);
    out.push('…');
    out
}

// ---------------------------------------------------------------------------------------
// Painting primitives
// ---------------------------------------------------------------------------------------

fn draw_bar(p: &Painter, rect: Rect, frac: f32, color: Color32) {
    let r = CornerRadius::same(1);
    p.rect_filled(rect, r, COL_TRACK);
    let f = if frac.is_finite() { frac.clamp(0.0, 1.0) } else { 0.0 };
    if f > 0.0 {
        let w = (rect.width() * f).max(2.0).min(rect.width());
        let fill = Rect::from_min_size(rect.min, vec2(w, rect.height()));
        p.rect_filled(fill, r, color);
    }
}

fn stat_row(
    p: &Painter,
    x: f32,
    y: f32,
    w: f32,
    label: &str,
    value: &str,
    frac: f32,
    color: Color32,
    avail: bool,
) -> f32 {
    p.text(pos2(x, y + 8.5), Align2::LEFT_CENTER, label, f_sb(9.0), COL_DIM);
    p.text(
        pos2(x + w, y + 8.5),
        Align2::RIGHT_CENTER,
        value,
        f_mono(11.0),
        if avail { COL_TEXT } else { COL_FAINT },
    );
    draw_bar(
        p,
        Rect::from_min_size(pos2(x, y + ROW_H - 4.0), vec2(w, 3.0)),
        frac,
        color,
    );
    ROW_H
}

/// CPU / GPU / RAM / VRAM rows shared by Simple and Advanced layouts.
fn draw_metric_rows(p: &Painter, x: f32, y0: f32, w: f32, snap: &Snapshot) -> f32 {
    let ready = snap.ready;
    let mut y = y0;

    let cpu_val = if ready {
        fmt_pct(snap.cpu_usage)
    } else {
        na(false).to_owned()
    };
    y += stat_row(
        p, x, y, w, "CPU", &cpu_val,
        if ready { snap.cpu_usage / 100.0 } else { 0.0 },
        COL_CPU, ready,
    );

    let gpu_avail = ready && snap.gpu_usage.is_some();
    let gpu_val = match (ready, snap.gpu_usage) {
        (true, Some(v)) => fmt_pct(v),
        _ => na(ready).to_owned(),
    };
    y += stat_row(
        p, x, y, w, "GPU", &gpu_val,
        snap.gpu_usage.unwrap_or(0.0) / 100.0,
        COL_GPU, gpu_avail,
    );

    let ram_avail = ready && snap.ram_total > 0;
    let ram_frac = if snap.ram_total > 0 {
        snap.ram_used as f32 / snap.ram_total as f32
    } else {
        0.0
    };
    let ram_val = if ram_avail {
        format!(
            "{} · {}",
            fmt_mem(snap.ram_used, snap.ram_total),
            fmt_pct(ram_frac * 100.0)
        )
    } else {
        na(ready).to_owned()
    };
    y += stat_row(p, x, y, w, "RAM", &ram_val, ram_frac, COL_RAM, ram_avail);

    let vram_total = snap.vram_total.filter(|&t| t > 0);
    let vram_avail = ready && snap.vram_used.is_some() && vram_total.is_some();
    let vram_used = snap.vram_used.unwrap_or(0);
    let vram_total_v = vram_total.unwrap_or(0);
    let vram_frac = if vram_total_v > 0 {
        vram_used as f32 / vram_total_v as f32
    } else {
        0.0
    };
    let vram_val = if vram_avail {
        format!(
            "{} · {}",
            fmt_mem(vram_used, vram_total_v),
            fmt_pct(vram_frac * 100.0)
        )
    } else {
        na(ready).to_owned()
    };
    y += stat_row(p, x, y, w, "VRAM", &vram_val, vram_frac, COL_VRAM, vram_avail);

    y - y0
}

fn sep(p: &Painter, x: f32, y: f32, w: f32) -> f32 {
    let yy = y + 8.0;
    p.hline(x..=x + w, yy, Stroke::new(1.0, COL_SEP));
    yy + 10.0
}

fn section_label(p: &Painter, x: f32, y: f32, text: &str) {
    p.text(pos2(x, y + 5.0), Align2::LEFT_CENTER, text, f_sb(8.5), COL_FAINT);
}

fn kv2(
    p: &Painter,
    x: f32,
    y: f32,
    col_w: f32,
    l1: &str,
    v1: &str,
    ok1: bool,
    l2: &str,
    v2: &str,
    ok2: bool,
) {
    p.text(pos2(x, y + 6.0), Align2::LEFT_CENTER, l1, f_sb(8.0), COL_FAINT);
    p.text(
        pos2(x + col_w, y + 6.0),
        Align2::RIGHT_CENTER,
        v1,
        f_mono(9.5),
        if ok1 { COL_TEXT } else { COL_FAINT },
    );
    let x2 = x + col_w + 14.0;
    p.text(pos2(x2, y + 6.0), Align2::LEFT_CENTER, l2, f_sb(8.0), COL_FAINT);
    p.text(
        pos2(x + 2.0 * col_w + 14.0, y + 6.0),
        Align2::RIGHT_CENTER,
        v2,
        f_mono(9.5),
        if ok2 { COL_TEXT } else { COL_FAINT },
    );
}

fn clock_texts(snap: &Snapshot) -> (String, bool, String, bool) {
    let ready = snap.ready;
    let (cpu, cpu_ok) = if ready && snap.cpu_freq_mhz > 0 {
        (fmt_ghz(snap.cpu_freq_mhz), true)
    } else {
        (na(ready).to_owned(), false)
    };
    let (gpu, gpu_ok) = match (ready, snap.gpu_freq_mhz) {
        (true, Some(m)) if m > 0 => (format!("{:.2} GHz", m as f64 / 1000.0), true),
        _ => (na(ready).to_owned(), false),
    };
    (cpu, cpu_ok, gpu, gpu_ok)
}

fn draw_cross(p: &Painter, c: Pos2, s: f32, col: Color32, width: f32) {
    let st = Stroke::new(width, col);
    p.line(vec![pos2(c.x - s, c.y - s), pos2(c.x + s, c.y + s)], st);
    p.line(vec![pos2(c.x - s, c.y + s), pos2(c.x + s, c.y - s)], st);
}

// ---------------------------------------------------------------------------------------
// Mode layouts
// ---------------------------------------------------------------------------------------

fn draw_header(
    p: &Painter,
    full: Rect,
    mode: Mode,
    pill_rect: Rect,
    pill_text: &str,
    pill_hover: bool,
    close_rect: Rect,
    close_hover: bool,
) {
    let accent = mode_accent(mode);
    let cy = full.top() + HEADER_H * 0.5;
    p.circle_filled(pos2(full.left() + PAD_X + 3.5, cy), 3.5, accent);
    p.text(
        pos2(full.left() + PAD_X + 13.0, cy),
        Align2::LEFT_CENTER,
        "PERF MONITOR",
        f_sb(11.0),
        COL_TEXT,
    );

    p.rect_filled(
        pill_rect,
        CornerRadius::same(6),
        with_alpha(accent, if pill_hover { 54 } else { 28 }),
    );
    p.text(
        pill_rect.center(),
        Align2::CENTER_CENTER,
        pill_text,
        f_sb(8.5),
        accent,
    );

    if close_hover {
        p.rect_filled(close_rect, CornerRadius::same(6), COL_CLOSE_HOVER);
    }
    draw_cross(
        p,
        close_rect.center(),
        4.0,
        if close_hover { Color32::WHITE } else { COL_DIM },
        1.5,
    );

    p.hline(
        full.left() + PAD_X..=full.right() - PAD_X,
        full.top() + HEADER_H + 0.5,
        Stroke::new(1.0, COL_SEP),
    );
}

fn draw_grip(p: &Painter, full: Rect) {
    let gx = full.right() - 11.0;
    let gy = full.bottom() - 11.0;
    p.circle_filled(pos2(gx, gy), 1.2, COL_GRIP);
    p.circle_filled(pos2(gx - 3.2, gy), 1.2, COL_GRIP);
    p.circle_filled(pos2(gx, gy - 3.2), 1.2, COL_GRIP);
}

/// Big FPS readout ("60 FPS") with 1% / 0.1% Low columns on the right.
/// The header line shows the active application, plus uptime when `show_uptime` is set.
/// Returns the height of the block.
fn draw_framerate(p: &Painter, x: f32, y: f32, w: f32, snap: &Snapshot, show_uptime: bool) -> f32 {
    let ready = snap.ready;
    section_label(p, x, y, "FRAMERATE");
    let mut info = String::new();
    if !snap.fps_app.is_empty() {
        info.push_str(&snap.fps_app);
    }
    if show_uptime && ready {
        if !info.is_empty() {
            info.push_str(" · ");
        }
        info.push_str("up ");
        info.push_str(&fmt_uptime(snap.uptime_s));
    }
    if !info.is_empty() {
        let f = f_mono(8.5);
        let txt = fit_text(p, &info, &f, (w - 78.0).max(24.0));
        p.text(pos2(x + w, y + 5.0), Align2::RIGHT_CENTER, txt, f, COL_FAINT);
    }
    let mut yy = y + 13.0;

    let has_fps = ready && snap.fps.is_some();
    let (fps_s, l1_s, l01_s) = match (ready, snap.fps) {
        (true, Some(f)) => (fmt_rate(f.fps), fmt_rate(f.low1), fmt_rate(f.low01)),
        _ => (na(ready).to_owned(), na(ready).to_owned(), na(ready).to_owned()),
    };
    let r = p.text(
        pos2(x, yy + 17.0),
        Align2::LEFT_CENTER,
        &fps_s,
        f_monob(26.0),
        if has_fps { COL_FPS } else { COL_FAINT },
    );
    p.text(
        pos2(r.right() + 6.0, yy + 27.0),
        Align2::LEFT_BOTTOM,
        "FPS",
        f_sb(8.5),
        COL_FAINT,
    );
    let r2 = x + w;
    let r1 = r2 - 86.0;
    let low_col = if has_fps { COL_TEXT } else { COL_FAINT };
    p.text(pos2(r1, yy + 7.0), Align2::RIGHT_CENTER, "1% LOW", f_sb(8.0), COL_FAINT);
    p.text(pos2(r1, yy + 22.0), Align2::RIGHT_CENTER, &l1_s, f_monob(13.5), low_col);
    p.text(pos2(r2, yy + 7.0), Align2::RIGHT_CENTER, "0.1% LOW", f_sb(8.0), COL_FAINT);
    p.text(pos2(r2, yy + 22.0), Align2::RIGHT_CENTER, &l01_s, f_monob(13.5), low_col);
    yy += 36.0;
    yy - y
}

/// Returns the height of the body content (from `origin.y`, excluding the bottom gap).
fn draw_simple_body(p: &Painter, origin: Pos2, w: f32, snap: &Snapshot) -> f32 {
    let x = origin.x;
    let mut y = origin.y;
    y += draw_framerate(p, x, y, w, snap, false);
    y = sep(p, x, y, w);

    y += draw_metric_rows(p, x, y, w, snap);
    y = sep(p, x, y, w);

    let gw = ((w - 14.0) * 0.5).floor();
    let (cpu_txt, cpu_ok, gpu_txt, gpu_ok) = clock_texts(snap);
    kv2(p, x, y, gw, "CPU CLOCK", &cpu_txt, cpu_ok, "GPU CLOCK", &gpu_txt, gpu_ok);
    y += 15.0;

    y += 10.0;
    p.text(pos2(x, y + 5.0), Align2::LEFT_CENTER, HINT_TEXT, f_reg(8.5), COL_FAINT);
    y += 12.0;
    y - origin.y
}

fn draw_adv_body(p: &Painter, origin: Pos2, w: f32, snap: &Snapshot) -> f32 {
    let x = origin.x;
    let mut y = origin.y;
    let ready = snap.ready;

    // ---------- FRAMERATE --------------------------------------------------------------
    y += draw_framerate(p, x, y, w, snap, true);
    y = sep(p, x, y, w);

    // ---------- SYSTEM -----------------------------------------------------------------
    section_label(p, x, y, "SYSTEM");
    y += 13.0;
    let model_font = f_sb(10.5);
    let cpu_model = if snap.cpu_brand.is_empty() {
        "Unknown CPU".to_owned()
    } else {
        snap.cpu_brand.clone()
    };
    let cpu_txt = fit_text(p, &cpu_model, &model_font, w);
    p.text(pos2(x, y + 7.0), Align2::LEFT_CENTER, cpu_txt, model_font.clone(), COL_TEXT);
    y += 15.0;
    let cores_txt = format!("{} cores · {} threads", snap.cpu_cores, snap.cpu_threads);
    p.text(pos2(x, y + 6.0), Align2::LEFT_CENTER, cores_txt, f_reg(9.0), COL_DIM);
    y += 13.0;
    let gpu_model = if snap.gpu_name.is_empty() {
        "Unknown GPU".to_owned()
    } else {
        snap.gpu_name.clone()
    };
    let gpu_txt = fit_text(p, &gpu_model, &model_font, w);
    p.text(pos2(x, y + 7.0), Align2::LEFT_CENTER, gpu_txt, model_font.clone(), COL_TEXT);
    y += 16.0;
    y += 6.0;

    y += draw_metric_rows(p, x, y, w, snap);
    y += 3.0;

    let gw = ((w - 14.0) * 0.5).floor();
    let (cpu_clk, cpu_clk_ok, gpu_clk, gpu_clk_ok) = clock_texts(snap);
    kv2(p, x, y, gw, "CPU CLOCK", &cpu_clk, cpu_clk_ok, "GPU CLOCK", &gpu_clk, gpu_clk_ok);
    y += 18.0;

    let (cpu_t, cpu_t_ok) = match (ready, snap.cpu_temp_c) {
        (true, Some(t)) => (format!("{:.0}°C", t), true),
        _ => (na(ready).to_owned(), false),
    };
    let (gpu_t, gpu_t_ok) = match (ready, snap.gpu_temp_c) {
        (true, Some(t)) => (format!("{:.0}°C", t), true),
        _ => (na(ready).to_owned(), false),
    };
    kv2(p, x, y, gw, "CPU TEMP", &cpu_t, cpu_t_ok, "GPU TEMP", &gpu_t, gpu_t_ok);
    y += 18.0;

    y = sep(p, x, y, w);

    // ---------- PER-CORE LOAD ----------------------------------------------------------
    section_label(p, x, y, "PER-CORE LOAD");
    y += 13.0;
    let n = snap.per_core.len();
    if n == 0 {
        p.text(pos2(x, y + 6.0), Align2::LEFT_CENTER, na(ready), f_mono(9.5), COL_FAINT);
        y += 16.0;
    } else {
        let base_cols = if n <= 4 { n.max(1) } else if n <= 12 { 6 } else { 8 };
        let max_cols = (((w + 8.0) / 38.0).floor() as usize).clamp(1, 8);
        let cols = base_cols.min(max_cols).max(1);
        let gap_x = 8.0;
        let gap_y = 5.0;
        let cell_w = (w - gap_x * (cols as f32 - 1.0)) / cols as f32;
        let cell_h = 23.0;
        for (i, &v) in snap.per_core.iter().enumerate() {
            let row = i / cols;
            let col = i % cols;
            let cx = x + col as f32 * (cell_w + gap_x);
            let cy = y + row as f32 * (cell_h + gap_y);
            p.text(pos2(cx, cy + 5.0), Align2::LEFT_CENTER, format!("T{}", i), f_sb(8.0), COL_FAINT);
            let (vtxt, vcol) = if ready {
                (format!("{:.0}%", v), COL_DIM)
            } else {
                (na(false).to_owned(), COL_FAINT)
            };
            p.text(pos2(cx + cell_w, cy + 5.0), Align2::RIGHT_CENTER, vtxt, f_mono(8.5), vcol);
            draw_bar(
                p,
                Rect::from_min_size(pos2(cx, cy + 13.0), vec2(cell_w, 3.0)),
                if ready { v / 100.0 } else { 0.0 },
                COL_CPU,
            );
        }
        let rows = (n + cols - 1) / cols;
        y += rows as f32 * cell_h + rows.saturating_sub(1) as f32 * gap_y;
    }

    y += 10.0;
    p.text(pos2(x, y + 5.0), Align2::LEFT_CENTER, HINT_TEXT, f_reg(8.5), COL_FAINT);
    y += 12.0;
    y - origin.y
}

fn draw_thin(
    p: &Painter,
    full: Rect,
    snap: &Snapshot,
    close_rect: Rect,
    close_hover: bool,
) {
    let cy = full.center().y;
    let ready = snap.ready;
    let mut items: Vec<(&str, String, Color32, bool)> = Vec::with_capacity(5);

    let (fps_v, fps_ok) = match (ready, snap.fps) {
        (true, Some(f)) => (fmt_rate(f.fps), true),
        _ => (na(ready).to_owned(), false),
    };
    items.push(("FPS", fps_v, COL_FPS, fps_ok));
    items.push((
        "CPU",
        if ready { fmt_pct(snap.cpu_usage) } else { na(false).to_owned() },
        COL_CPU,
        ready,
    ));
    let (gpu_v, gpu_ok) = match (ready, snap.gpu_usage) {
        (true, Some(v)) => (fmt_pct(v), true),
        _ => (na(ready).to_owned(), false),
    };
    items.push(("GPU", gpu_v, COL_GPU, gpu_ok));

    let (ram_v, ram_ok) = if ready && snap.ram_total > 0 {
        let pct = snap.ram_used as f32 / snap.ram_total as f32 * 100.0;
        (fmt_pct(pct), true)
    } else {
        (na(ready).to_owned(), false)
    };
    items.push(("RAM", ram_v, COL_RAM, ram_ok));

    let (vram_v, vram_ok) = match (ready, snap.vram_used, snap.vram_total) {
        (true, Some(u), Some(t)) if t > 0 => (fmt_pct(u as f32 / t as f32 * 100.0), true),
        _ => (na(ready).to_owned(), false),
    };
    items.push(("VRAM", vram_v, COL_VRAM, vram_ok));

    let label_font = f_sb(8.5);
    let value_font = f_monob(10.5);
    let mut x = full.left() + PAD_X;
    let x_end = close_rect.left() - 4.0;
    for (label, value, color, ok) in &items {
        let lw = p
            .layout_no_wrap((*label).to_owned(), label_font.clone(), *color)
            .size()
            .x;
        let vw = p
            .layout_no_wrap(value.clone(), value_font.clone(), COL_TEXT)
            .size()
            .x;
        let total = lw + 4.0 + vw;
        if x + total > x_end {
            break;
        }
        p.text(pos2(x, cy + 0.5), Align2::LEFT_CENTER, *label, label_font.clone(), *color);
        p.text(
            pos2(x + lw + 4.0, cy + 0.5),
            Align2::LEFT_CENTER,
            value,
            value_font.clone(),
            if *ok { COL_TEXT } else { COL_FAINT },
        );
        x += total + 11.0;
    }

    if close_hover {
        p.rect_filled(close_rect, CornerRadius::same(6), COL_CLOSE_HOVER);
    }
    draw_cross(
        p,
        close_rect.center(),
        3.4,
        if close_hover { Color32::WHITE } else { COL_DIM },
        1.4,
    );
}

// ---------------------------------------------------------------------------------------
// Window interactions (manual drag with live corner magnet, manual edge resize)
// ---------------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RDir {
    N,
    S,
    E,
    W,
    NE,
    NW,
    SE,
    SW,
}

impl RDir {
    fn cursor(self) -> CursorIcon {
        match self {
            RDir::N | RDir::S => CursorIcon::ResizeVertical,
            RDir::E | RDir::W => CursorIcon::ResizeHorizontal,
            RDir::NE | RDir::SW => CursorIcon::ResizeNeSw,
            RDir::NW | RDir::SE => CursorIcon::ResizeNwSe,
        }
    }
    fn left(self) -> bool {
        matches!(self, RDir::W | RDir::NW | RDir::SW)
    }
    fn right(self) -> bool {
        matches!(self, RDir::E | RDir::NE | RDir::SE)
    }
    fn top(self) -> bool {
        matches!(self, RDir::N | RDir::NE | RDir::NW)
    }
    fn bottom(self) -> bool {
        matches!(self, RDir::S | RDir::SE | RDir::SW)
    }
}

struct DragState {
    cursor0: (i32, i32),
    win0: (i32, i32),
    size: (i32, i32),
    last: (i32, i32),
    moved: bool,
}

struct ResizeState {
    dir: RDir,
    cursor0: (i32, i32),
    rect0: (i32, i32, i32, i32),
    last: (i32, i32, i32, i32),
    ppp: f32,
}

fn edge_dir_at(local: Vec2, size: Vec2, allow_grip: bool) -> Option<RDir> {
    const E: f32 = 5.0;
    let w = size.x;
    let h = size.y;
    if local.x < 0.0 || local.y < 0.0 || local.x > w || local.y > h {
        return None;
    }
    if allow_grip && local.x > w - 17.0 && local.y > h - 17.0 {
        return Some(RDir::SE);
    }
    let l = local.x < E;
    let r = local.x > w - E;
    let t = local.y < E;
    let b = local.y > h - E;
    match (l, r, t, b) {
        (true, _, true, _) => Some(RDir::NW),
        (_, true, true, _) => Some(RDir::NE),
        (true, _, _, true) => Some(RDir::SW),
        (_, true, _, true) => Some(RDir::SE),
        (true, _, _, _) => Some(RDir::W),
        (_, true, _, _) => Some(RDir::E),
        (_, _, true, _) => Some(RDir::N),
        (_, _, _, true) => Some(RDir::S),
        _ => None,
    }
}

fn work_area(hwnd: HWND) -> Option<(i32, i32, i32, i32)> {
    unsafe {
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if mon.0.is_null() {
            return None;
        }
        let mut mi = MONITORINFO::default();
        mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(mon, &mut mi).as_bool() {
            Some((mi.rcWork.left, mi.rcWork.top, mi.rcWork.right, mi.rcWork.bottom))
        } else {
            None
        }
    }
}

fn lmb_down() -> bool {
    unsafe { (GetAsyncKeyState(VK_LBUTTON.0 as i32) as u16 & 0x8000) != 0 }
}

fn cursor_pos() -> Option<(i32, i32)> {
    unsafe {
        let mut pt = POINT { x: 0, y: 0 };
        if GetCursorPos(&mut pt).is_ok() {
            Some((pt.x, pt.y))
        } else {
            None
        }
    }
}

fn window_rect(hwnd: HWND) -> Option<(i32, i32, i32, i32)> {
    unsafe {
        let mut rc = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        if GetWindowRect(hwnd, &mut rc).is_ok() {
            Some((rc.left, rc.top, rc.right, rc.bottom))
        } else {
            None
        }
    }
}

// ---------------------------------------------------------------------------------------
// App
// ---------------------------------------------------------------------------------------

struct Overlay {
    worker: Worker,
    ctx: egui::Context,
    mode: Mode,
    hwnd: Option<HWND>,
    // sizing / auto-fit
    auto_fit: bool,
    pending_fit_mode: bool,
    fit_pending: Option<(Vec2, Instant)>,
    fit_after_expand: bool,
    last_size: Option<Vec2>,
    ideal_by_mode: [f32; 2],
    // interactions
    drag: Option<DragState>,
    resize: Option<ResizeState>,
}

impl Overlay {
    fn new(cc: &eframe::CreationContext<'_>, mode: Mode) -> Self {
        let ctx = cc.egui_ctx.clone();
        setup_fonts(&ctx);
        setup_style(&ctx);
        let worker = Worker::spawn(ctx.clone(), mode);

        // Ctrl+C (and console close / logoff / shutdown with the "termination" feature):
        // ask the viewport to close; PresentMon is stopped in on_exit / Worker::drop.
        let ctrl_ctx = ctx.clone();
        let _ = ctrlc::set_handler(move || {
            ctrl_ctx.send_viewport_cmd(ViewportCommand::Close);
            ctrl_ctx.request_repaint();
        });

        Self {
            worker,
            ctx,
            mode,
            hwnd: None,
            auto_fit: true,
            pending_fit_mode: true,
            fit_pending: None,
            fit_after_expand: false,
            last_size: None,
            // First estimate; refined from the measured content on the first frame.
            ideal_by_mode: [264.0, 437.0],
            drag: None,
            resize: None,
        }
    }

    fn toggle_mode(&mut self, ctx: &egui::Context) {
        if self.drag.is_some() || self.resize.is_some() {
            return;
        }
        self.mode = match self.mode {
            Mode::Simple => Mode::Advanced,
            Mode::Advanced => Mode::Simple,
        };
        self.worker.send(Cmd::SetMode(self.mode));
        if self.auto_fit {
            self.pending_fit_mode = true;
        }
        ctx.request_repaint();
    }

    fn begin_drag(&mut self) {
        let Some(hwnd) = self.hwnd else { return };
        if let (Some((cx, cy)), Some((l, t, r, b))) = (cursor_pos(), window_rect(hwnd)) {
            self.drag = Some(DragState {
                cursor0: (cx, cy),
                win0: (l, t),
                size: (r - l, b - t),
                last: (l, t),
                moved: false,
            });
        }
    }

    fn update_drag(&mut self, ctx: &egui::Context) {
        let Some(hwnd) = self.hwnd else {
            self.drag = None;
            return;
        };
        let Some(d) = self.drag.as_mut() else { return };
        if !lmb_down() {
            self.drag = None;
            return;
        }
        let Some((cx, cy)) = cursor_pos() else { return };
        let dx = cx - d.cursor0.0;
        let dy = cy - d.cursor0.1;
        // Small threshold so double-clicks (collapse / expand) never nudge the window.
        if !d.moved && dx.abs() + dy.abs() >= 3 {
            d.moved = true;
        }
        if d.moved {
            let mut x = d.win0.0 + dx;
            let mut y = d.win0.1 + dy;
            if let Some((wl, wt, wr, wb)) = work_area(hwnd) {
                let (w, h) = d.size;
                if (x - wl).abs() <= SNAP_PX {
                    x = wl;
                } else if ((x + w) - wr).abs() <= SNAP_PX {
                    x = wr - w;
                }
                if (y - wt).abs() <= SNAP_PX {
                    y = wt;
                } else if ((y + h) - wb).abs() <= SNAP_PX {
                    y = wb - h;
                }
            }
            if (x, y) != d.last {
                d.last = (x, y);
                unsafe {
                    let _ = SetWindowPos(
                        hwnd,
                        Some(HWND_TOPMOST),
                        x,
                        y,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                    );
                }
            }
        }
        ctx.set_cursor_icon(CursorIcon::Grabbing);
        ctx.request_repaint();
    }

    fn begin_resize(&mut self, dir: RDir, ppp: f32) {
        let Some(hwnd) = self.hwnd else { return };
        if let (Some((cx, cy)), Some(rc)) = (cursor_pos(), window_rect(hwnd)) {
            self.auto_fit = false;
            self.pending_fit_mode = false;
            self.fit_pending = None;
            self.resize = Some(ResizeState {
                dir,
                cursor0: (cx, cy),
                rect0: rc,
                last: rc,
                ppp,
            });
        }
    }

    fn update_resize(&mut self, ctx: &egui::Context) {
        let Some(hwnd) = self.hwnd else {
            self.resize = None;
            return;
        };
        let Some(r) = self.resize.as_mut() else { return };
        if !lmb_down() {
            self.resize = None;
            return;
        }
        let Some((cx, cy)) = cursor_pos() else { return };
        let dx = cx - r.cursor0.0;
        let dy = cy - r.cursor0.1;
        let (mut l, mut t, mut rr, mut b) = r.rect0;
        if r.dir.left() {
            l += dx;
        }
        if r.dir.right() {
            rr += dx;
        }
        if r.dir.top() {
            t += dy;
        }
        if r.dir.bottom() {
            b += dy;
        }
        let min_w = (MIN_W * r.ppp).round() as i32;
        let min_h = (MIN_H * r.ppp).round() as i32;
        if r.dir.left() && l > rr - min_w {
            l = rr - min_w;
        }
        if r.dir.right() && rr < l + min_w {
            rr = l + min_w;
        }
        if r.dir.top() && t > b - min_h {
            t = b - min_h;
        }
        if r.dir.bottom() && b < t + min_h {
            b = t + min_h;
        }
        let cur = (l, t, rr, b);
        if cur != r.last {
            r.last = cur;
            unsafe {
                let _ = SetWindowPos(
                    hwnd,
                    Some(HWND_TOPMOST),
                    l,
                    t,
                    rr - l,
                    b - t,
                    SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                );
            }
        }
        ctx.set_cursor_icon(r.dir.cursor());
        ctx.request_repaint();
    }

    fn apply_cursor(
        &self,
        ctx: &egui::Context,
        edge: Option<RDir>,
        button_hover: bool,
        drag_hover: bool,
        interacting: bool,
    ) {
        if interacting {
            return;
        }
        if let Some(e) = edge {
            ctx.set_cursor_icon(e.cursor());
        } else if button_hover {
            ctx.set_cursor_icon(CursorIcon::PointingHand);
        } else if drag_hover {
            ctx.set_cursor_icon(CursorIcon::Grab);
        }
    }

    /// Double click on the title bar / thin line: collapse to the thin line or expand back.
    fn toggle_collapse(&mut self, cur: Vec2) {
        if self.drag.as_ref().is_some_and(|d| d.moved) || self.resize.is_some() {
            return;
        }
        let thin = cur.y < THIN_THRESHOLD;
        let target = if thin {
            let h = self.ideal_by_mode[mode_idx(self.mode)].max(120.0);
            self.fit_after_expand = true;
            vec2(cur.x, h)
        } else {
            self.fit_after_expand = false;
            vec2(cur.x, THIN_H)
        };
        self.auto_fit = false;
        self.pending_fit_mode = false;
        self.fit_pending = Some((target, Instant::now()));
        self.ctx.send_viewport_cmd(ViewportCommand::InnerSize(target));
        self.ctx.request_repaint();
    }

    fn request_fit(&mut self, ctx: &egui::Context, cur: Vec2, w: Option<f32>, h: f32) {
        let target = vec2(w.unwrap_or(cur.x), h);
        if (target - cur).abs().max_elem() <= 0.5 {
            return;
        }
        ctx.send_viewport_cmd(ViewportCommand::InnerSize(target));
        self.fit_pending = Some((target, Instant::now()));
    }

    fn handle_sizing(&mut self, ctx: &egui::Context, cur: Vec2, ideal_h: Option<f32>, now: Instant) {
        let mut skip_detect = false;
        if let Some((exp, t0)) = self.fit_pending {
            if (cur - exp).abs().max_elem() <= 1.5
                || now.saturating_duration_since(t0) > Duration::from_millis(900)
            {
                self.fit_pending = None;
                skip_detect = true;
            }
        }
        // Any size change that we did not request ourselves means the user resized the
        // window (edge drag, grip, Win+arrow, ...).  Stop auto-fitting after that.
        if !skip_detect
            && self.fit_pending.is_none()
            && self.drag.is_none()
            && self.resize.is_none()
        {
            if let Some(prev) = self.last_size {
                if (cur - prev).abs().max_elem() > 1.5 {
                    self.auto_fit = false;
                    self.pending_fit_mode = false;
                }
            }
        }
        self.last_size = Some(cur);

        if self.auto_fit && self.pending_fit_mode {
            if let Some(ih) = ideal_h {
                self.pending_fit_mode = false;
                let w = mode_width(self.mode);
                self.request_fit(ctx, cur, Some(w), ih);
            }
        }
        if self.fit_after_expand {
            if let Some(ih) = ideal_h {
                self.fit_after_expand = false;
                self.request_fit(ctx, cur, None, ih);
            }
        }
    }
}

impl eframe::App for Overlay {
    fn ui(&mut self, ui: &mut Ui, frame: &mut eframe::Frame) {
        if self.hwnd.is_none() {
            if let Some(win) = frame.winit_window() {
                if let Ok(h) = win.window_handle() {
                    if let RawWindowHandle::Win32(w) = h.as_raw() {
                        self.hwnd = Some(HWND(w.hwnd.get() as *mut c_void));
                    }
                }
            }
        }

        let ctx = ui.ctx().clone();
        let full = ui.max_rect();
        let painter = ui.painter().clone();
        let snap = self.worker.snapshot();
        let ppp = ctx.pixels_per_point();
        let now = Instant::now();
        let thin = full.height() < THIN_THRESHOLD;

        // Global shortcuts: Tab or right click toggles Simple <-> Advanced.
        let (tab, rclick) = ui.input(|i| (i.key_pressed(Key::Tab), i.pointer.secondary_clicked()));
        if tab || rclick {
            self.toggle_mode(&ctx);
        }

        // Active manual drag / resize loop.
        self.update_drag(&ctx);
        self.update_resize(&ctx);
        let interacting = self.drag.is_some() || self.resize.is_some();

        // Window background (rounded, semi-transparent; the corners outside stay transparent).
        painter.rect(
            full,
            CornerRadius::same(RADIUS),
            COL_BG,
            Stroke::new(1.0, COL_BORDER),
            StrokeKind::Inside,
        );

        let pointer = ui.input(|i| i.pointer.hover_pos());
        let primary_pressed = ui.input(|i| i.pointer.primary_pressed());
        let edge = if interacting {
            None
        } else {
            pointer
                .filter(|p| full.contains(*p))
                .and_then(|p| edge_dir_at(p - full.min, full.size(), !thin))
        };

        let mut ideal_h: Option<f32> = None;

        if thin {
            // ---- thin single-line layout
            let close_rect = Rect::from_min_size(
                pos2(
                    full.right() - 6.0 - 20.0,
                    full.top() + (full.height() - 20.0) * 0.5,
                ),
                vec2(20.0, 20.0),
            );
            let close_resp = ui.interact(close_rect, ui.scope_id().with("thin_close"), Sense::click());
            let drag_rect = Rect::from_min_max(full.min, pos2(close_rect.left() - 2.0, full.bottom()));
            let drag_resp = ui.interact(drag_rect, ui.scope_id().with("thin_drag"), Sense::click_and_drag());

            if close_resp.clicked() {
                ctx.send_viewport_cmd(ViewportCommand::Close);
            }
            if drag_resp.double_clicked() {
                self.toggle_collapse(full.size());
            }
            if primary_pressed && edge.is_none() && drag_resp.is_pointer_button_down_on() {
                self.begin_drag();
            }

            draw_thin(&painter, full, &snap, close_rect, close_resp.hovered());
            self.apply_cursor(
                &ctx,
                edge,
                close_resp.hovered(),
                drag_resp.hovered(),
                interacting,
            );
        } else {
            // ---- full layout: header + scrollable body
            let pill_text = match self.mode {
                Mode::Simple => "SIMPLE",
                Mode::Advanced => "ADVANCED",
            };
            let pill_font = f_sb(8.5);
            let pill_tw = painter
                .layout_no_wrap(pill_text.to_owned(), pill_font.clone(), COL_TEXT)
                .size()
                .x;
            let close_rect = Rect::from_min_size(
                pos2(full.right() - 8.0 - 20.0, full.top() + 5.0),
                vec2(20.0, 20.0),
            );
            let pill_rect = Rect::from_min_size(
                pos2(
                    close_rect.left() - 6.0 - (pill_tw + 14.0),
                    full.top() + 6.0,
                ),
                vec2(pill_tw + 14.0, 18.0),
            );
            let drag_rect = Rect::from_min_max(full.min, pos2(pill_rect.left() - 4.0, full.top() + HEADER_H));

            let close_resp = ui.interact(close_rect, ui.scope_id().with("close"), Sense::click());
            let pill_resp = ui.interact(pill_rect, ui.scope_id().with("pill"), Sense::click());
            let drag_resp = ui.interact(drag_rect, ui.scope_id().with("drag"), Sense::click_and_drag());

            if close_resp.clicked() {
                ctx.send_viewport_cmd(ViewportCommand::Close);
            }
            if pill_resp.clicked() {
                self.toggle_mode(&ctx);
            }
            if drag_resp.double_clicked() {
                self.toggle_collapse(full.size());
            }
            if primary_pressed && edge.is_none() && drag_resp.is_pointer_button_down_on() {
                self.begin_drag();
            }

            draw_header(
                &painter,
                full,
                self.mode,
                pill_rect,
                pill_text,
                pill_resp.hovered(),
                close_rect,
                close_resp.hovered(),
            );

            let body_rect = Rect::from_min_max(
                pos2(full.left(), full.top() + HEADER_H + 1.0),
                pos2(full.right(), full.bottom() - 1.0),
            );
            if body_rect.height() > 4.0 {
                let mode = self.mode;
                let total = ui
                    .scope_builder(UiBuilder::new().max_rect(body_rect), |ui| {
                        egui::ScrollArea::vertical()
                            .id_salt("pm_body")
                            .max_height(body_rect.height())
                            .max_width(body_rect.width())
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                let origin = ui.cursor().min;
                                let content_w = ui.available_width();
                                let w = (content_w - 2.0 * PAD_X).max(10.0);
                                let top = origin.y + TOP_PAD;
                                let used = match mode {
                                    Mode::Simple => draw_simple_body(ui.painter(), pos2(origin.x + PAD_X, top), w, &snap),
                                    Mode::Advanced => draw_adv_body(ui.painter(), pos2(origin.x + PAD_X, top), w, &snap),
                                };
                                let total = TOP_PAD + used + BOT_PAD;
                                ui.allocate_exact_size(vec2(content_w, total), Sense::hover());
                                total
                            })
                            .inner
                    })
                    .inner;
                ideal_h = Some(HEADER_H + 1.0 + total);
                self.ideal_by_mode[mode_idx(mode)] = HEADER_H + 1.0 + total;
            }

            draw_grip(&painter, full);
            self.apply_cursor(
                &ctx,
                edge,
                close_resp.hovered() || pill_resp.hovered(),
                drag_resp.hovered(),
                interacting,
            );
        }

        // Pressing inside an edge / corner zone starts a manual resize.
        if let Some(dir) = edge {
            if primary_pressed && !interacting {
                self.begin_resize(dir, ppp);
            }
        }

        self.handle_sizing(&ctx, full.size(), ideal_h, now);
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        // Fully transparent back buffer: only the pixels we paint are visible.
        [0.0, 0.0, 0.0, 0.0]
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        // Stop PresentMon and join the worker thread before the process ends.
        self.worker.shutdown();
    }
}

fn app_icon() -> egui::IconData {
    let n = 32usize;
    let mut rgba = vec![0u8; n * n * 4];
    let bars = [(7.0f32, 19.0f32), (14.0, 12.0), (21.0, 6.0)];
    for y in 0..n {
        for x in 0..n {
            let fx = x as f32 + 0.5;
            let fy = y as f32 + 0.5;
            let in_rr = |l: f32, t: f32, r: f32, b: f32, rad: f32| -> bool {
                if fx < l || fx > r || fy < t || fy > b {
                    return false;
                }
                let cx = fx.clamp(l + rad, r - rad);
                let cy = fy.clamp(t + rad, b - rad);
                let dx = fx - cx;
                let dy = fy - cy;
                dx * dx + dy * dy <= rad * rad + 0.001
            };
            if in_rr(1.0, 1.0, 31.0, 31.0, 7.0) {
                let mut col = [16u8, 19, 27, 255];
                for (bl, bt) in bars {
                    if in_rr(bl, bt, bl + 4.0, 26.0, 2.0) {
                        col = [74, 222, 128, 255];
                    }
                }
                let px = &mut rgba[(y * n + x) * 4..(y * n + x) * 4 + 4];
                px.copy_from_slice(&col);
            }
        }
    }
    egui::IconData {
        rgba,
        width: n as u32,
        height: n as u32,
    }
}

fn main() -> eframe::Result {
    // Release builds use the Windows GUI subsystem, so no console window appears when the
    // app is started from Explorer or a shortcut.  When it is started from an existing
    // terminal, attach to that console so Ctrl+C / close events and error messages work.
    #[cfg(not(debug_assertions))]
    unsafe {
        let _ = windows::Win32::System::Console::AttachConsole(
            windows::Win32::System::Console::ATTACH_PARENT_PROCESS,
        );
    }

    let viewport = egui::ViewportBuilder::default()
        .with_title(APP_TITLE)
        .with_inner_size([SIMPLE_W, 197.0])
        .with_min_inner_size([MIN_W, MIN_H])
        .with_position([40.0, 40.0])
        .with_decorations(false)
        .with_transparent(true)
        .with_resizable(true)
        .with_taskbar(false)
        .with_minimize_button(false)
        .with_maximize_button(false)
        .with_window_level(egui::WindowLevel::AlwaysOnTop)
        .with_icon(app_icon());

    let options = eframe::NativeOptions {
        viewport,
        renderer: eframe::Renderer::Glow,
        centered: false,
        persist_window: false,
        ..Default::default()
    };

    eframe::run_native(
        APP_TITLE,
        options,
        Box::new(move |cc| Ok(Box::new(Overlay::new(cc, Mode::Simple)))),
    )
}
