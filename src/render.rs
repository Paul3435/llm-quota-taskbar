//! Resource-cached GDI renderer for side-by-side Claude + Google Gemini + ChatGPT quota bars.
//!
//! Layout per provider (~256 px at 100% DPI):
//! ```text
//! ▎ 5h  ▮▮▮▮▮▯▯▯▯▯  51% · 3h24m   ▎ 5h  ▮▯▯▯▯▯▯▯▯▯  14% · 4h45m   ▎ 7d  ▮▯▯▯▯▯▯▯▯▯  3% · 6d23h
//! ▎ 7d  ▮▯▯▯▯▯▯▯▯▯   9% · 6d      ▎ 7d  ▮▮▮▯▯▯▯▯▯▯  31% · 4d20h   ▎
//! ```
//! Uses theme-matched color keys so anti-aliased text blends seamlessly into the Windows
//! taskbar with zero dark-halo fringes.

use crate::claude_api::wide;
use crate::model::{self, DisplayMode, Level, Limit, Provider, SEGMENTS};
use crate::state::{AppSnapshot, ProviderSnapshot};
use windows_sys::Win32::Foundation::RECT;
use windows_sys::Win32::Graphics::Gdi::*;

const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    r as u32 | (g as u32) << 8 | (b as u32) << 16
}

// Theme-matched transparent color keys: matches Windows 10/11 taskbar surface closely so
// anti-aliased glyph edges blend cleanly instead of creating dark halos.
pub const KEY_DARK: u32 = rgb(28, 28, 28);
pub const KEY_LIGHT: u32 = rgb(242, 242, 242);

// Provider & severity colors
const CLAUDE_ACCENT: u32 = rgb(232, 132, 92); // Warm terracotta
const CLAUDE_RAIL: u32 = rgb(196, 112, 78);
const GOOGLE_ACCENT: u32 = rgb(91, 155, 248); // Gemini blue
const GOOGLE_RAIL: u32 = rgb(78, 132, 212);
const CHATGPT_ACCENT: u32 = rgb(44, 192, 155); // OpenAI emerald
const CHATGPT_RAIL: u32 = rgb(34, 154, 124);
const AMBER: u32 = rgb(224, 160, 48);
const RED: u32 = rgb(217, 71, 63);

const EMPTY_DARK: u32 = rgb(58, 58, 58);
const LABEL_DARK: u32 = rgb(154, 154, 154);
const VALUE_DARK: u32 = rgb(198, 198, 198);

const EMPTY_LIGHT: u32 = rgb(206, 206, 206);
const LABEL_LIGHT: u32 = rgb(96, 96, 96);
const VALUE_LIGHT: u32 = rgb(44, 44, 44);

const BLOCK_WIDTH: f32 = 256.0;
const BLOCK_GAP: f32 = 10.0;

pub fn color_key(light_theme: bool) -> u32 {
    if light_theme {
        KEY_LIGHT
    } else {
        KEY_DARK
    }
}

pub fn total_width(scale: f32, visible_providers: usize) -> i32 {
    let n = visible_providers.clamp(1, 3);
    let logical = BLOCK_WIDTH * (n as f32) + BLOCK_GAP * ((n - 1) as f32);
    (logical * scale).round() as i32
}

/// Cached GDI font and solid brushes — avoids allocating/freeing GDI objects per paint.
pub struct RenderCache {
    scale: f32,
    light: bool,
    font_regular: HFONT,
    br_bg: HBRUSH,
    br_empty: HBRUSH,
    br_claude: HBRUSH,
    br_claude_rail: HBRUSH,
    br_google: HBRUSH,
    br_google_rail: HBRUSH,
    br_chatgpt: HBRUSH,
    br_chatgpt_rail: HBRUSH,
    br_amber: HBRUSH,
    br_red: HBRUSH,
}

impl RenderCache {
    pub unsafe fn new(scale: f32, light: bool) -> Self {
        let face = wide("Segoe UI");
        let font_regular = CreateFontW(
            -((12.5 * scale).round() as i32),
            0,
            0,
            0,
            400,
            0,
            0,
            0,
            1,
            0,
            0,
            ANTIALIASED_QUALITY as u32,
            0,
            face.as_ptr(),
        );
        Self {
            scale,
            light,
            font_regular,
            br_bg: CreateSolidBrush(color_key(light)),
            br_empty: CreateSolidBrush(if light { EMPTY_LIGHT } else { EMPTY_DARK }),
            br_claude: CreateSolidBrush(CLAUDE_ACCENT),
            br_claude_rail: CreateSolidBrush(CLAUDE_RAIL),
            br_google: CreateSolidBrush(GOOGLE_ACCENT),
            br_google_rail: CreateSolidBrush(GOOGLE_RAIL),
            br_chatgpt: CreateSolidBrush(CHATGPT_ACCENT),
            br_chatgpt_rail: CreateSolidBrush(CHATGPT_RAIL),
            br_amber: CreateSolidBrush(AMBER),
            br_red: CreateSolidBrush(RED),
        }
    }

    pub unsafe fn ensure(&mut self, scale: f32, light: bool) {
        if (self.scale - scale).abs() > 0.01 || self.light != light {
            *self = Self::new(scale, light);
        }
    }

    fn s(&self, v: f32) -> i32 {
        (v * self.scale).round() as i32
    }

    fn label_color(&self) -> u32 {
        if self.light {
            LABEL_LIGHT
        } else {
            LABEL_DARK
        }
    }

    fn value_color(&self) -> u32 {
        if self.light {
            VALUE_LIGHT
        } else {
            VALUE_DARK
        }
    }

    unsafe fn round_rect(
        &self,
        hdc: HDC,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        brush: HBRUSH,
        radius: i32,
    ) {
        let old_b = SelectObject(hdc, brush);
        let old_p = SelectObject(hdc, GetStockObject(NULL_PEN));
        RoundRect(hdc, x, y, x + w + 1, y + h + 1, radius * 2, radius * 2);
        SelectObject(hdc, old_p);
        SelectObject(hdc, old_b);
    }

    unsafe fn text(
        &self,
        hdc: HDC,
        font: HFONT,
        s: &str,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        color: u32,
        align: u32,
    ) {
        let old_f = SelectObject(hdc, font);
        let w16 = wide(s);
        let mut r = RECT {
            left: x,
            top: y,
            right: x + w,
            bottom: y + h,
        };
        SetTextColor(hdc, color);
        DrawTextW(
            hdc,
            w16.as_ptr(),
            (w16.len() - 1) as i32,
            &mut r,
            align | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
        SelectObject(hdc, old_f);
    }

    unsafe fn draw_row(
        &self,
        hdc: HDC,
        ox: i32,
        provider: Provider,
        label: &str,
        limit: &Limit,
        mode: DisplayMode,
        now: i64,
        y: i32,
        row_h: i32,
    ) {
        let fill_brush = match model::level(limit.percent_used) {
            Level::Normal => match provider {
                Provider::Claude => self.br_claude,
                Provider::Google => self.br_google,
                Provider::ChatGpt => self.br_chatgpt,
            },
            Level::Warn => self.br_amber,
            Level::Critical => self.br_red,
        };

        self.text(
            hdc,
            self.font_regular,
            label,
            ox + self.s(10.0),
            y,
            self.s(20.0),
            row_h,
            self.label_color(),
            DT_LEFT,
        );

        let x0 = ox + self.s(31.0);
        let seg_w = self.s(11.0);
        let gap = self.s(3.0);
        let seg_h = self.s(12.0).min((row_h - 4).max(4));
        let sy = y + (row_h - seg_h) / 2;
        let r = self.s(3.0);

        let display_pct = limit.displayed_percent(mode);
        for (i, f) in model::segment_fills(display_pct).iter().enumerate() {
            let x = x0 + i as i32 * (seg_w + gap);
            self.round_rect(hdc, x, sy, seg_w, seg_h, self.br_empty, r);
            if *f > 0.0 {
                let fw = ((seg_w as f64 * f).round() as i32).max(2);
                let fr = if fw < seg_w { 1 } else { r };
                self.round_rect(hdc, x, sy, fw, seg_h, fill_brush, fr);
            }
        }

        let tx = x0 + SEGMENTS as i32 * (seg_w + gap) + self.s(5.0);
        self.text(
            hdc,
            self.font_regular,
            &model::format_limit(limit, now, mode),
            tx,
            y,
            self.s(82.0),
            row_h,
            self.value_color(),
            DT_LEFT,
        );
    }

    unsafe fn draw_provider(
        &self,
        hdc: HDC,
        ox: i32,
        h: i32,
        provider: Provider,
        snap: &ProviderSnapshot,
        mode: DisplayMode,
        now: i64,
    ) {
        // Left accent rail: provider color normally, amber on stale error, red if failing with no data.
        let rail_brush = if snap.error.is_some() {
            if snap.usage.is_some() {
                self.br_amber
            } else {
                self.br_red
            }
        } else {
            match provider {
                Provider::Claude => self.br_claude_rail,
                Provider::Google => self.br_google_rail,
                Provider::ChatGpt => self.br_chatgpt_rail,
            }
        };
        let rail_y = h * 16 / 100;
        let rail_h = (h * 68 / 100).max(4);
        self.round_rect(
            hdc,
            ox + self.s(2.0),
            rail_y,
            self.s(2.0).max(2),
            rail_h,
            rail_brush,
            1,
        );

        let pad_v = self.s(2.0);
        let row_h = ((h - pad_v * 2) / 2).max(12);
        let y0 = pad_v;
        let y1 = y0 + row_h;

        match &snap.usage {
            Some(u) => match (u.session, u.weekly) {
                (Some(s), Some(w)) => {
                    self.draw_row(hdc, ox, provider, "5h", &s, mode, now, y0, row_h);
                    self.draw_row(hdc, ox, provider, "7d", &w, mode, now, y1, row_h);
                }
                (Some(s), None) => {
                    let cy = (h - row_h) / 2;
                    self.draw_row(hdc, ox, provider, "5h", &s, mode, now, cy, row_h);
                }
                (None, Some(w)) => {
                    let cy = (h - row_h) / 2;
                    self.draw_row(hdc, ox, provider, "7d", &w, mode, now, cy, row_h);
                }
                (None, None) => {
                    let avail_w = self.s(BLOCK_WIDTH - 12.0);
                    self.text(
                        hdc,
                        self.font_regular,
                        provider.name(),
                        ox + self.s(10.0),
                        y0,
                        avail_w,
                        row_h,
                        self.label_color(),
                        DT_LEFT,
                    );
                    self.text(
                        hdc,
                        self.font_regular,
                        "no active window",
                        ox + self.s(10.0),
                        y1,
                        avail_w,
                        row_h,
                        self.value_color(),
                        DT_LEFT,
                    );
                }
            },
            None => {
                let msg = snap.error.as_deref().unwrap_or("loading…");
                let title = format!("{} usage", provider.name());
                let avail_w = self.s(BLOCK_WIDTH - 12.0);
                self.text(
                    hdc,
                    self.font_regular,
                    &title,
                    ox + self.s(10.0),
                    y0,
                    avail_w,
                    row_h,
                    self.label_color(),
                    DT_LEFT,
                );
                self.text(
                    hdc,
                    self.font_regular,
                    msg,
                    ox + self.s(10.0),
                    y1,
                    avail_w,
                    row_h,
                    self.value_color(),
                    DT_LEFT,
                );
            }
        }
    }

    pub unsafe fn paint(
        &mut self,
        target: HDC,
        w: i32,
        h: i32,
        scale: f32,
        light: bool,
        snap: &AppSnapshot,
        now: i64,
    ) {
        self.ensure(scale, light);

        let hdc = CreateCompatibleDC(target);
        let bmp = CreateCompatibleBitmap(target, w, h);
        let old_bmp = SelectObject(hdc, bmp);

        FillRect(
            hdc,
            &RECT {
                left: 0,
                top: 0,
                right: w,
                bottom: h,
            },
            self.br_bg,
        );
        SetBkMode(hdc, TRANSPARENT as i32);

        let mut ox = 0;
        let step = self.s(BLOCK_WIDTH + BLOCK_GAP);
        if snap.config.show_claude {
            self.draw_provider(
                hdc,
                ox,
                h,
                Provider::Claude,
                &snap.claude,
                snap.config.display_mode,
                now,
            );
            ox += step;
        }
        if snap.config.show_google {
            self.draw_provider(
                hdc,
                ox,
                h,
                Provider::Google,
                &snap.google,
                snap.config.display_mode,
                now,
            );
            ox += step;
        }
        if snap.config.show_chatgpt {
            self.draw_provider(
                hdc,
                ox,
                h,
                Provider::ChatGpt,
                &snap.chatgpt,
                snap.config.display_mode,
                now,
            );
        }

        BitBlt(target, 0, 0, w, h, hdc, 0, 0, SRCCOPY);
        SelectObject(hdc, old_bmp);
        DeleteObject(bmp);
        DeleteDC(hdc);
    }
}

impl Drop for RenderCache {
    fn drop(&mut self) {
        unsafe {
            DeleteObject(self.font_regular);
            DeleteObject(self.br_bg);
            DeleteObject(self.br_empty);
            DeleteObject(self.br_claude);
            DeleteObject(self.br_claude_rail);
            DeleteObject(self.br_google);
            DeleteObject(self.br_google_rail);
            DeleteObject(self.br_chatgpt);
            DeleteObject(self.br_chatgpt_rail);
            DeleteObject(self.br_amber);
            DeleteObject(self.br_red);
        }
    }
}

/// Renders the live widget onto a 24-bit BMP file over a realistic Windows 10 dark taskbar
/// background (`#1D1D1D`) so layout and typography can be visually verified offline.
pub fn render_preview_bmp(
    path: &std::path::Path,
    snap: &AppSnapshot,
    now: i64,
    scale: f32,
) -> Result<(), String> {
    unsafe {
        let w = total_width(scale, snap.config.visible_count()) + (16.0 * scale).round() as i32;
        let h = (40.0 * scale).round() as i32;

        let screen = GetDC(std::ptr::null_mut());
        let hdc = CreateCompatibleDC(screen);

        let mut bmi: BITMAPINFO = std::mem::zeroed();
        bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = w;
        bmi.bmiHeader.biHeight = -h; // top-down
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB;

        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let dib = CreateDIBSection(
            hdc,
            &bmi,
            DIB_RGB_COLORS,
            &mut bits,
            std::ptr::null_mut(),
            0,
        );
        if dib.is_null() || bits.is_null() {
            DeleteDC(hdc);
            ReleaseDC(std::ptr::null_mut(), screen);
            return Err("CreateDIBSection failed".into());
        }
        let old = SelectObject(hdc, dib);

        // Fill with actual Windows 10 dark taskbar color rgb(29, 29, 29).
        let tb_bg = CreateSolidBrush(rgb(29, 29, 29));
        FillRect(
            hdc,
            &RECT {
                left: 0,
                top: 0,
                right: w,
                bottom: h,
            },
            tb_bg,
        );
        DeleteObject(tb_bg);

        let ww = total_width(scale, snap.config.visible_count());
        let mut cache = RenderCache::new(scale, false);
        let wdc = CreateCompatibleDC(screen);
        let wbmp = CreateCompatibleBitmap(screen, ww, h);
        let wold = SelectObject(wdc, wbmp);
        cache.paint(wdc, ww, h, scale, false, snap, now);

        let pad = (8.0 * scale).round() as i32;
        BitBlt(hdc, pad, 0, ww, h, wdc, 0, 0, SRCCOPY);
        let px_slice = std::slice::from_raw_parts_mut(bits as *mut u8, (w * h * 4) as usize);
        for chunk in px_slice.chunks_exact_mut(4) {
            if chunk[0] == 28 && chunk[1] == 28 && chunk[2] == 28 {
                chunk[0] = 29;
                chunk[1] = 29;
                chunk[2] = 29;
            }
        }

        let row_bytes = (w as usize * 3 + 3) & !3;
        let img_size = row_bytes * h as usize;
        let file_size = 54 + img_size;
        let mut out = Vec::with_capacity(file_size);
        out.extend_from_slice(b"BM");
        out.extend_from_slice(&(file_size as u32).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&54u32.to_le_bytes());
        out.extend_from_slice(&40u32.to_le_bytes());
        out.extend_from_slice(&(w as i32).to_le_bytes());
        out.extend_from_slice(&(h as i32).to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&24u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(img_size as u32).to_le_bytes());
        out.extend_from_slice(&2835u32.to_le_bytes());
        out.extend_from_slice(&2835u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());

        let pad_bytes = row_bytes - (w as usize * 3);
        for y in (0..h as usize).rev() {
            for x in 0..w as usize {
                let i = (y * w as usize + x) * 4;
                out.push(px_slice[i]);
                out.push(px_slice[i + 1]);
                out.push(px_slice[i + 2]);
            }
            for _ in 0..pad_bytes {
                out.push(0);
            }
        }

        SelectObject(wdc, wold);
        DeleteObject(wbmp);
        DeleteDC(wdc);
        SelectObject(hdc, old);
        DeleteObject(dib);
        DeleteDC(hdc);
        ReleaseDC(std::ptr::null_mut(), screen);

        std::fs::write(path, out).map_err(|e| format!("write bmp: {e}"))
    }
}
