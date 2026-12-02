//! Claude + Google Gemini (Antigravity) quota widget embedded directly in the Windows taskbar.
#![cfg_attr(windows, windows_subsystem = "windows")]
#![cfg_attr(not(windows), allow(dead_code))]

mod config;
mod model;
mod state;

#[cfg(windows)]
mod claude_api;
#[cfg(windows)]
mod google_api;
#[cfg(windows)]
mod render;

#[cfg(windows)]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--probe") {
        cli_probe();
        return;
    }
    if let Some(idx) = args.iter().position(|a| a == "--render-preview") {
        let out = args
            .get(idx + 1)
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from("preview.bmp"));
        cli_render_preview(&out);
        return;
    }
    app::run();
}

#[cfg(not(windows))]
fn main() {
    eprintln!("llm-quota-taskbar only runs on Windows");
}

#[cfg(windows)]
fn attach_parent_console() {
    unsafe {
        let _ = windows_sys::Win32::System::Console::AttachConsole(u32::MAX);
    }
}

#[cfg(windows)]
fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(windows)]
fn cli_probe() {
    attach_parent_console();
    let now = now_secs();
    let t_claude = std::thread::spawn(|| {
        let t0 = std::time::Instant::now();
        let r = claude_api::fetch_usage();
        (r, t0.elapsed())
    });
    let t_google = std::thread::spawn(|| {
        let t0 = std::time::Instant::now();
        let r = google_api::fetch_usage();
        (r, t0.elapsed())
    });

    match t_claude.join().unwrap() {
        (Ok(u), dt) => println!(
            "[Claude] OK in {}ms | 5h: {} | 7d: {}",
            dt.as_millis(),
            model::format_limit(&u.session, now, model::DisplayMode::Used),
            model::format_limit(&u.weekly, now, model::DisplayMode::Used),
        ),
        (Err(e), dt) => println!("[Claude] ERR in {}ms: {}", dt.as_millis(), e.message()),
    }

    match t_google.join().unwrap() {
        (Ok(u), dt) => println!(
            "[Google] OK in {}ms | 5h: {} ({:.0}% left) | 7d: {} ({:.0}% left)",
            dt.as_millis(),
            model::format_limit(&u.session, now, model::DisplayMode::Used),
            u.session.displayed_percent(model::DisplayMode::Remaining),
            model::format_limit(&u.weekly, now, model::DisplayMode::Used),
            u.weekly.displayed_percent(model::DisplayMode::Remaining),
        ),
        (Err(e), dt) => println!("[Google] ERR in {}ms: {e}", dt.as_millis()),
    }
}

#[cfg(windows)]
fn cli_render_preview(path: &std::path::Path) {
    attach_parent_console();
    let now = now_secs();
    let t_claude = std::thread::spawn(claude_api::fetch_usage);
    let t_google = std::thread::spawn(google_api::fetch_usage);

    let mut snap = state::AppSnapshot::default();
    match t_claude.join().unwrap() {
        Ok(u) => {
            snap.claude.usage = Some(u);
            snap.claude.last_ok_epoch = Some(now);
        }
        Err(e) => snap.claude.error = Some(e.message()),
    }
    match t_google.join().unwrap() {
        Ok(u) => {
            snap.google.usage = Some(u);
            snap.google.last_ok_epoch = Some(now);
        }
        Err(e) => snap.google.error = Some(e),
    }

    match render::render_preview_bmp(path, &snap, now, 1.0) {
        Ok(()) => println!("Rendered preview to {}", path.display()),
        Err(e) => eprintln!("Render preview failed: {e}"),
    }
}

#[cfg(windows)]
mod app {
    use crate::claude_api::{self, wide, FetchError};
    use crate::config::Config;
    use crate::google_api;
    use crate::model::{self, DisplayMode, Limit, Provider};
    use crate::render::{self, RenderCache};
    use crate::state::{self, AppSnapshot, ProviderSnapshot};
    use std::cell::RefCell;
    use std::mem::{size_of, zeroed};
    use std::ptr::{null, null_mut};
    use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicUsize, Ordering::Relaxed};
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::*;
    use windows_sys::Win32::Graphics::Gdi::*;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
    use windows_sys::Win32::System::Threading::CreateMutexW;
    use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
    use windows_sys::Win32::UI::Controls::*;
    use windows_sys::Win32::UI::HiDpi::*;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
    use windows_sys::Win32::UI::WindowsAndMessaging::*;

    const WM_UPDATED: u32 = WM_APP + 1;
    const TIMER_REPAINT: usize = 1;
    const TIMER_GUARD: usize = 2;

    const CMD_REFRESH_ALL: usize = 101;
    const CMD_REFRESH_CLAUDE: usize = 102;
    const CMD_REFRESH_GOOGLE: usize = 103;
    const CMD_VIEW_BOTH: usize = 110;
    const CMD_VIEW_CLAUDE: usize = 111;
    const CMD_VIEW_GOOGLE: usize = 112;
    const CMD_TOGGLE_REMAINING: usize = 120;
    const CMD_SNAP_WEATHER: usize = 130;
    const CMD_QUIT: usize = 199;

    const POLL_OK_SECS: u64 = 180;
    const POLL_RETRY_SECS: u64 = 60;
    const MIN_MANUAL_INTERVAL_SECS: u64 = 10;

    static DRAGGING: AtomicBool = AtomicBool::new(false);
    static DRAG_START_X: AtomicI32 = AtomicI32::new(0);
    static DRAG_DX: AtomicI32 = AtomicI32::new(0);
    static TASKBAR_LEFT: AtomicI32 = AtomicI32::new(0);
    static SCALE_BITS: AtomicU32 = AtomicU32::new(0);
    static HEIGHT: AtomicI32 = AtomicI32::new(40);
    static WIDTH: AtomicI32 = AtomicI32::new(540);
    static LIGHT_THEME: AtomicBool = AtomicBool::new(false);
    static IS_CHILD: AtomicBool = AtomicBool::new(false);
    static HWND_RAW: AtomicUsize = AtomicUsize::new(0);
    static TOOLTIP_RAW: AtomicUsize = AtomicUsize::new(0);
    static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

    thread_local! {
        static CACHE: RefCell<Option<RenderCache>> = const { RefCell::new(None) };
    }

    fn scale() -> f32 {
        f32::from_bits(SCALE_BITS.load(Relaxed)).max(0.5)
    }

    fn detect_light_taskbar() -> bool {
        unsafe {
            let subkey = wide("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize");
            let val = wide("SystemUsesLightTheme");
            let mut data: u32 = 0;
            let mut size = size_of::<u32>() as u32;
            let ok = RegGetValueW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                val.as_ptr(),
                RRF_RT_REG_DWORD,
                null_mut(),
                &mut data as *mut u32 as *mut _,
                &mut size,
            );
            ok == 0 && data != 0
        }
    }

    unsafe fn taskbar_hwnd() -> HWND {
        FindWindowW(wide("Shell_TrayWnd").as_ptr(), null())
    }

    unsafe fn taskbar_dpi_scale(tray: HWND) -> f32 {
        let dpi = if !tray.is_null() {
            let d = GetDpiForWindow(tray);
            if d > 0 {
                d
            } else {
                GetDpiForSystem()
            }
        } else {
            GetDpiForSystem()
        };
        if dpi > 0 {
            dpi as f32 / 96.0
        } else {
            1.0
        }
    }

    unsafe fn taskbar_rect(tray: HWND) -> RECT {
        let mut tb = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        if tray.is_null() || GetWindowRect(tray, &mut tb) == 0 {
            let (sw, sh) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
            tb = RECT {
                left: 0,
                top: sh - (40.0 * scale()) as i32,
                right: sw,
                bottom: sh,
            };
        }
        tb
    }

    /// Detects the left edge (in taskbar client X) of right-side direct taskbar children
    /// (News & Interests / Weather `DynamicContent2`, `TrayNotifyWnd`) so we stay docked cleanly left of them.
    /// Returns `None` when children cannot be enumerated (e.g. while Start menu temporarily elevates
    /// `Shell_TrayWnd`'s UIPI/z-band and hides its children from `EnumChildWindows`), so callers keep
    /// the widget's current position instead of jumping onto the system tray/clock.
    unsafe fn detect_right_anchor(tray: HWND, tb: &RECT, widget_w: i32) -> Option<i32> {
        let tb_w = (tb.right - tb.left).max(widget_w);
        if tray.is_null() {
            return None;
        }

        struct Acc {
            tray: HWND,
            tb_left: i32,
            tb_w: i32,
            min_right_x: i32,
            found: bool,
            self_hwnd: HWND,
        }

        unsafe extern "system" fn enum_cb(child: HWND, lp: LPARAM) -> BOOL {
            let acc = &mut *(lp as *mut Acc);
            // Inspect only direct visible children of Shell_TrayWnd (e.g. DynamicContent2, TrayNotifyWnd).
            if child == acc.self_hwnd || GetParent(child) != acc.tray || IsWindowVisible(child) == 0 {
                return 1;
            }
            let mut r: RECT = zeroed();
            if GetWindowRect(child, &mut r) == 0 {
                return 1;
            }
            let w = r.right - r.left;
            if w <= 0 || w >= acc.tb_w / 2 {
                return 1;
            }
            let cx = r.left - acc.tb_left;
            // Only consider controls anchored in the right half of the taskbar.
            if cx >= acc.tb_w / 2 && cx < acc.min_right_x {
                acc.min_right_x = cx;
                acc.found = true;
            }
            1
        }

        let mut acc = Acc {
            tray,
            tb_left: tb.left,
            tb_w,
            min_right_x: tb_w,
            found: false,
            self_hwnd: HWND_RAW.load(Relaxed) as HWND,
        };
        EnumChildWindows(tray, Some(enum_cb), &mut acc as *mut Acc as LPARAM);

        if !acc.found {
            return None;
        }
        let gap = (8.0 * scale()).round() as i32;
        Some((acc.min_right_x - widget_w - gap).clamp(0, (tb_w - widget_w).max(0)))
    }

    /// Computes initial X: auto-docks left of Weather/Tray when `dock_left_of_tray` is on,
    /// otherwise uses the saved manual offset clamped to taskbar bounds.
    unsafe fn initial_offset(tray: HWND, tb: &RECT, cfg: &Config, widget_w: i32) -> i32 {
        let tb_w = (tb.right - tb.left).max(widget_w);
        if cfg.dock_left_of_tray {
            if let Some(x) = detect_right_anchor(tray, tb, widget_w) {
                return x;
            }
        }
        if let Some(x) = cfg.offset_x {
            return x.clamp(0, (tb_w - widget_w).max(0));
        }
        detect_right_anchor(tray, tb, widget_w)
            .unwrap_or_else(|| (tb_w - widget_w - (480.0 * scale()) as i32).max(0))
    }

    unsafe fn taskbar_above(hwnd: HWND, tray: HWND) -> bool {
        let mut w = GetWindow(hwnd, GW_HWNDPREV);
        while !w.is_null() {
            if w == tray {
                return true;
            }
            w = GetWindow(w, GW_HWNDPREV);
        }
        false
    }

    unsafe fn apply_theme_and_geometry(hwnd: HWND, snap_to_weather: bool) {
        let tray = taskbar_hwnd();
        let sc = taskbar_dpi_scale(tray);
        SCALE_BITS.store(sc.to_bits(), Relaxed);

        let light = detect_light_taskbar();
        let prev_light = LIGHT_THEME.swap(light, Relaxed);
        if light != prev_light {
            SetLayeredWindowAttributes(hwnd, render::color_key(light), 0, LWA_COLORKEY);
        }

        let tb = taskbar_rect(tray);
        let mut tc: RECT = zeroed();
        let (tb_w, h) = if !tray.is_null() && GetClientRect(tray, &mut tc) != 0 && tc.bottom > 0 {
            (tc.right - tc.left, tc.bottom - tc.top)
        } else {
            (tb.right - tb.left, (tb.bottom - tb.top).max((36.0 * sc) as i32))
        };

        let old_w = WIDTH.load(Relaxed);
        let cfg = state::snapshot().config;
        let w = render::total_width(sc, cfg.visible_count());
        WIDTH.store(w, Relaxed);
        HEIGHT.store(h, Relaxed);
        TASKBAR_LEFT.store(tb.left, Relaxed);

        let current_x = {
            let mut wr: RECT = zeroed();
            if GetWindowRect(hwnd, &mut wr) != 0 {
                Some((wr.left - tb.left).clamp(0, (tb_w - w).max(0)))
            } else {
                None
            }
        };

        let offset = if snap_to_weather || cfg.dock_left_of_tray {
            if snap_to_weather {
                state::with_state(|s| {
                    s.config.dock_left_of_tray = true;
                    s.config.offset_x = None;
                    s.config.save();
                });
            }
            detect_right_anchor(tray, &tb, w)
                .or(current_x)
                .unwrap_or_else(|| initial_offset(tray, &tb, &cfg, w))
        } else if let Some(saved) = cfg.offset_x {
            // Keep right edge anchored when toggling between 1 and 2 providers.
            let adjusted = if old_w > 0 && old_w != w {
                saved + old_w - w
            } else {
                saved
            };
            let clamped = adjusted.clamp(0, (tb_w - w).max(0));
            if clamped != saved {
                state::with_state(|s| {
                    s.config.offset_x = Some(clamped);
                    s.config.save();
                });
            }
            clamped
        } else {
            initial_offset(tray, &tb, &cfg, w)
        };

        if !tray.is_null() {
            if !IS_CHILD.load(Relaxed) || GetParent(hwnd) != tray {
                let style = GetWindowLongW(hwnd, GWL_STYLE);
                SetWindowLongW(
                    hwnd,
                    GWL_STYLE,
                    (style & !(WS_POPUP as i32)) | (WS_CHILD | WS_VISIBLE | WS_CLIPSIBLINGS) as i32,
                );
                let ex = GetWindowLongW(hwnd, GWL_EXSTYLE);
                SetWindowLongW(
                    hwnd,
                    GWL_EXSTYLE,
                    (ex & !(WS_EX_TOPMOST as i32)) | (WS_EX_LAYERED | WS_EX_NOACTIVATE) as i32,
                );
                SetParent(hwnd, tray);
                IS_CHILD.store(true, Relaxed);
                SetLayeredWindowAttributes(hwnd, render::color_key(light), 0, LWA_COLORKEY);
            }
            SetWindowPos(
                hwnd,
                HWND_TOP,
                offset,
                0,
                w,
                h,
                SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        } else {
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                tb.left + offset,
                tb.top,
                w,
                h,
                SWP_NOACTIVATE,
            );
        }
        update_tooltip_text(hwnd);
        InvalidateRect(hwnd, null(), 0);
    }

    fn format_local_clock(unix_secs: i64, now: i64) -> String {
        // Windows FILETIME epoch is 1601-01-01 (11644473600 seconds before 1970-01-01).
        let ft_100ns = (unix_secs.saturating_add(11_644_473_600) as u64).saturating_mul(10_000_000);
        let utc_ft = FILETIME {
            dwLowDateTime: ft_100ns as u32,
            dwHighDateTime: (ft_100ns >> 32) as u32,
        };
        unsafe {
            let mut utc_st: SYSTEMTIME = zeroed();
            let mut st: SYSTEMTIME = zeroed();
            if FileTimeToSystemTime(&utc_ft, &mut utc_st) != 0
                && SystemTimeToTzSpecificLocalTime(null(), &utc_st, &mut st) != 0
            {
                let months = [
                    "", "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct",
                    "Nov", "Dec",
                ];
                let diff = unix_secs - now;
                if diff < 20 * 3600 {
                    return format!("{:02}:{:02}", st.wHour, st.wMinute);
                }
                let mon = months.get(st.wMonth as usize).copied().unwrap_or("?");
                return format!("{} {} {:02}:{:02}", mon, st.wDay, st.wHour, st.wMinute);
            }
        }
        String::new()
    }

    fn format_provider_tooltip(name: &str, snap: &ProviderSnapshot, now: i64) -> String {
        let mut lines = Vec::new();
        match snap.usage {
            Some(u) => {
                let fmt_win = |tag: &str, l: &Limit| {
                    let used = l.percent_used.round() as i32;
                    let rem = l.displayed_percent(DisplayMode::Remaining).round() as i32;
                    match l.resets_at {
                        Some(t) => {
                            let clk = format_local_clock(t, now);
                            if clk.is_empty() {
                                format!(
                                    "  {tag}: {used}% used ({rem}% left) · resets in {}",
                                    model::format_remaining(t - now)
                                )
                            } else {
                                format!(
                                    "  {tag}: {used}% used ({rem}% left) · resets {clk} ({})",
                                    model::format_remaining(t - now)
                                )
                            }
                        }
                        None => format!("  {tag}: {used}% used ({rem}% left)"),
                    }
                };
                let age = snap
                    .last_ok_epoch
                    .map(|t| format!(" (updated {})", model::format_age(now - t)))
                    .unwrap_or_default();
                lines.push(format!("{name}{age}"));
                lines.push(fmt_win("5h", &u.session));
                lines.push(fmt_win("7d", &u.weekly));
                if let Some(err) = &snap.error {
                    lines.push(format!("  warning: {err}"));
                }
            }
            None => {
                let status = snap.error.as_deref().unwrap_or("loading…");
                lines.push(format!("{name}: {status}"));
            }
        }
        lines.join("\r\n")
    }

    fn build_tooltip_string(snap: &AppSnapshot, now: i64) -> String {
        let mut parts = Vec::new();
        if snap.config.show_claude {
            parts.push(format_provider_tooltip("Claude", &snap.claude, now));
        }
        if snap.config.show_google {
            parts.push(format_provider_tooltip("Google (Gemini)", &snap.google, now));
        }
        parts.join("\r\n")
    }

    unsafe fn init_tooltip(hwnd: HWND, hinst: HINSTANCE) {
        let icc = INITCOMMONCONTROLSEX {
            dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_BAR_CLASSES,
        };
        InitCommonControlsEx(&icc);

        let tt = CreateWindowExW(
            WS_EX_TOPMOST,
            TOOLTIPS_CLASSW,
            null(),
            WS_POPUP | TTS_ALWAYSTIP | TTS_NOPREFIX,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            hwnd,
            null_mut(),
            hinst,
            null(),
        );
        if tt.is_null() {
            return;
        }
        SendMessageW(tt, TTM_SETMAXTIPWIDTH, 0, 420);

        let mut text = wide("Loading quota…");
        let mut ti: TTTOOLINFOW = zeroed();
        ti.cbSize = size_of::<TTTOOLINFOW>() as u32;
        ti.uFlags = TTF_SUBCLASS | TTF_IDISHWND;
        ti.hwnd = hwnd;
        ti.uId = hwnd as usize;
        ti.lpszText = text.as_mut_ptr();
        SendMessageW(tt, TTM_ADDTOOLW, 0, &ti as *const _ as LPARAM);
        TOOLTIP_RAW.store(tt as usize, Relaxed);
    }

    unsafe fn update_tooltip_text(hwnd: HWND) {
        let tt = TOOLTIP_RAW.load(Relaxed) as HWND;
        if tt.is_null() {
            return;
        }
        let snap = state::snapshot();
        let mut text = wide(&build_tooltip_string(&snap, crate::now_secs()));
        let mut ti: TTTOOLINFOW = zeroed();
        ti.cbSize = size_of::<TTTOOLINFOW>() as u32;
        ti.hwnd = hwnd;
        ti.uId = hwnd as usize;
        ti.lpszText = text.as_mut_ptr();
        SendMessageW(tt, TTM_UPDATETIPTEXTW, 0, &ti as *const _ as LPARAM);
    }

    fn menu_summary_line(name: &str, snap: &ProviderSnapshot, now: i64) -> String {
        match snap.usage {
            Some(u) => {
                let s = model::format_limit(&u.session, now, DisplayMode::Used);
                let w = model::format_limit(&u.weekly, now, DisplayMode::Used);
                if let Some(err) = &snap.error {
                    format!("{name}: 5h {s} | 7d {w}  [! {err}]")
                } else {
                    format!("{name}: 5h {s} | 7d {w}")
                }
            }
            None => format!(
                "{name}: {}",
                snap.error.as_deref().unwrap_or("loading…")
            ),
        }
    }

    pub fn run() {
        unsafe {
            let mutex = CreateMutexW(null(), 0, wide("Local\\llm-quota-taskbar").as_ptr());
            if mutex.is_null() || GetLastError() == ERROR_ALREADY_EXISTS {
                return;
            }
            SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);

            let cfg = Config::load();
            state::init(cfg.clone());

            let tray = taskbar_hwnd();
            let sc = taskbar_dpi_scale(tray);
            SCALE_BITS.store(sc.to_bits(), Relaxed);
            let light = detect_light_taskbar();
            LIGHT_THEME.store(light, Relaxed);

            let tb = taskbar_rect(tray);
            let mut tc: RECT = zeroed();
            let h = if !tray.is_null() && GetClientRect(tray, &mut tc) != 0 && tc.bottom > 0 {
                tc.bottom - tc.top
            } else {
                (tb.bottom - tb.top).max((36.0 * sc) as i32)
            };
            let w = render::total_width(sc, cfg.visible_count());
            WIDTH.store(w, Relaxed);
            HEIGHT.store(h, Relaxed);
            TASKBAR_LEFT.store(tb.left, Relaxed);

            let offset = initial_offset(tray, &tb, &cfg, w);
            let child = !tray.is_null();
            IS_CHILD.store(child, Relaxed);

            let (style, ex, x, y, parent) = if child {
                (
                    WS_CHILD | WS_VISIBLE | WS_CLIPSIBLINGS,
                    WS_EX_LAYERED | WS_EX_NOACTIVATE,
                    offset,
                    0,
                    tray,
                )
            } else {
                (
                    WS_POPUP,
                    WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
                    tb.left + offset,
                    tb.top,
                    null_mut(),
                )
            };

            let hinst = GetModuleHandleW(null());
            let class = wide("LlmQuotaTaskbar");
            let mut wc: WNDCLASSEXW = zeroed();
            wc.cbSize = size_of::<WNDCLASSEXW>() as u32;
            wc.lpfnWndProc = Some(wndproc);
            wc.hInstance = hinst;
            wc.hCursor = LoadCursorW(null_mut(), IDC_ARROW);
            wc.lpszClassName = class.as_ptr();
            RegisterClassExW(&wc);

            let hwnd = CreateWindowExW(
                ex,
                class.as_ptr(),
                wide("LLM usage").as_ptr(),
                style,
                x,
                y,
                w,
                h,
                parent,
                null_mut(),
                hinst,
                null(),
            );
            if hwnd.is_null() {
                return;
            }
            HWND_RAW.store(hwnd as usize, Relaxed);
            SetLayeredWindowAttributes(hwnd, render::color_key(light), 0, LWA_COLORKEY);
            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            init_tooltip(hwnd, hinst);

            // Refresh countdowns every 30s; low-frequency z-order / Explorer guard every 1s (idle when hidden).
            SetTimer(hwnd, TIMER_REPAINT, 30_000, None);
            SetTimer(hwnd, TIMER_GUARD, 1_000, None);
            TASKBAR_CREATED.store(
                RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()),
                Relaxed,
            );

            std::thread::spawn(claude_worker);
            std::thread::spawn(google_worker);

            let mut msg: MSG = zeroed();
            while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    fn post_updated() {
        let hwnd = HWND_RAW.load(Relaxed) as HWND;
        if !hwnd.is_null() {
            unsafe { PostMessageW(hwnd, WM_UPDATED, 0, 0) };
        }
    }

    fn compute_wait_with_reset(base_secs: u64, usage: Option<model::ProviderUsage>, now: i64) -> u64 {
        let Some(u) = usage else {
            return base_secs;
        };
        if let Some(next_reset) = u.next_reset_after(now) {
            let until_reset = (next_reset - now).max(0) as u64 + 5;
            if until_reset < base_secs {
                return until_reset.max(15);
            }
        }
        base_secs
    }

    fn claude_worker() {
        let mut seen_gen = 0u64;
        let mut backoff_429 = 300u64;
        let mut last_attempt = Instant::now() - Duration::from_secs(60);

        loop {
            let enabled = state::snapshot().config.show_claude;
            let wait_secs = if !enabled {
                3600
            } else {
                state::set_fetching(Provider::Claude, true);
                last_attempt = Instant::now();
                let now = crate::now_secs();
                match claude_api::fetch_usage() {
                    Ok(u) => {
                        backoff_429 = 300;
                        state::update_ok(Provider::Claude, u, now);
                        post_updated();
                        compute_wait_with_reset(POLL_OK_SECS, Some(u), now)
                    }
                    Err(e) => {
                        let is_auth = matches!(e, FetchError::Auth(_));
                        let wait = match &e {
                            FetchError::RateLimited { retry_after_secs } => {
                                let w = retry_after_secs.unwrap_or(backoff_429);
                                backoff_429 = (backoff_429 * 2).min(900);
                                w
                            }
                            FetchError::Auth(_) => 90,
                            FetchError::Other(_) => POLL_RETRY_SECS,
                        };
                        state::update_err(Provider::Claude, e.message());
                        post_updated();

                        if is_auth {
                            // Watch `.credentials.json` mtime lightly so recovery is instant after `claude`.
                            let mtime0 = claude_api::credentials_mtime();
                            let deadline = Instant::now() + Duration::from_secs(wait);
                            loop {
                                let rem = deadline.saturating_duration_since(Instant::now());
                                if rem.is_zero() {
                                    break;
                                }
                                let step = rem.min(Duration::from_secs(15));
                                if state::shared()
                                    .wake_claude
                                    .wait_or_timeout(&mut seen_gen, step)
                                {
                                    if last_attempt.elapsed()
                                        >= Duration::from_secs(MIN_MANUAL_INTERVAL_SECS)
                                    {
                                        break;
                                    }
                                }
                                if claude_api::credentials_mtime() != mtime0 {
                                    break;
                                }
                            }
                            continue;
                        }
                        wait
                    }
                }
            };

            let deadline = Instant::now() + Duration::from_secs(wait_secs);
            loop {
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    break;
                }
                let woken = state::shared().wake_claude.wait_or_timeout(&mut seen_gen, rem);
                if woken && last_attempt.elapsed() >= Duration::from_secs(MIN_MANUAL_INTERVAL_SECS)
                {
                    break;
                }
            }
        }
    }

    fn google_worker() {
        let mut seen_gen = 0u64;
        let mut fail_streak = 0u32;
        let mut last_attempt = Instant::now() - Duration::from_secs(60);

        loop {
            let enabled = state::snapshot().config.show_google;
            let wait_secs = if !enabled {
                3600
            } else {
                state::set_fetching(Provider::Google, true);
                last_attempt = Instant::now();
                let now = crate::now_secs();
                match google_api::fetch_usage() {
                    Ok(u) => {
                        fail_streak = 0;
                        state::update_ok(Provider::Google, u, now);
                        post_updated();
                        compute_wait_with_reset(POLL_OK_SECS, Some(u), now)
                    }
                    Err(msg) => {
                        fail_streak = fail_streak.saturating_add(1);
                        state::update_err(Provider::Google, msg);
                        post_updated();
                        match fail_streak {
                            1 => POLL_RETRY_SECS,
                            2 => 180,
                            _ => 300,
                        }
                    }
                }
            };

            let deadline = Instant::now() + Duration::from_secs(wait_secs);
            loop {
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    break;
                }
                let woken = state::shared().wake_google.wait_or_timeout(&mut seen_gen, rem);
                if woken && last_attempt.elapsed() >= Duration::from_secs(MIN_MANUAL_INTERVAL_SECS)
                {
                    break;
                }
            }
        }
    }

    unsafe fn set_view(hwnd: HWND, show_claude: bool, show_google: bool) {
        let prev = state::snapshot().config;
        state::with_state(|s| {
            s.config.show_claude = show_claude;
            s.config.show_google = show_google;
            s.config.save();
        });
        apply_theme_and_geometry(hwnd, false);
        if show_claude && !prev.show_claude {
            state::shared().wake_claude.notify();
        }
        if show_google && !prev.show_google {
            state::shared().wake_google.notify();
        }
    }

    unsafe fn show_context_menu(hwnd: HWND) {
        let snap = state::snapshot();
        let now = crate::now_secs();
        let menu = CreatePopupMenu();

        // Live status summary lines (grayed/disabled header items).
        if snap.config.show_claude {
            let line = menu_summary_line("Claude", &snap.claude, now);
            AppendMenuW(menu, MF_STRING | MF_DISABLED | MF_GRAYED, 0, wide(&line).as_ptr());
        }
        if snap.config.show_google {
            let line = menu_summary_line("Google", &snap.google, now);
            AppendMenuW(menu, MF_STRING | MF_DISABLED | MF_GRAYED, 0, wide(&line).as_ptr());
        }
        AppendMenuW(menu, MF_SEPARATOR, 0, null());

        AppendMenuW(menu, MF_STRING, CMD_REFRESH_ALL, wide("Refresh now").as_ptr());
        AppendMenuW(menu, MF_STRING, CMD_REFRESH_CLAUDE, wide("Refresh Claude").as_ptr());
        AppendMenuW(menu, MF_STRING, CMD_REFRESH_GOOGLE, wide("Refresh Google").as_ptr());
        AppendMenuW(menu, MF_SEPARATOR, 0, null());

        let both_f = if snap.config.show_claude && snap.config.show_google { MF_CHECKED } else { 0 };
        let c_only_f = if snap.config.show_claude && !snap.config.show_google { MF_CHECKED } else { 0 };
        let g_only_f = if !snap.config.show_claude && snap.config.show_google { MF_CHECKED } else { 0 };
        AppendMenuW(menu, MF_STRING | both_f, CMD_VIEW_BOTH, wide("Show Both (Claude + Google)").as_ptr());
        AppendMenuW(menu, MF_STRING | c_only_f, CMD_VIEW_CLAUDE, wide("Show Claude only").as_ptr());
        AppendMenuW(menu, MF_STRING | g_only_f, CMD_VIEW_GOOGLE, wide("Show Google only").as_ptr());
        AppendMenuW(menu, MF_SEPARATOR, 0, null());

        let rem_f = if snap.config.display_mode == DisplayMode::Remaining { MF_CHECKED } else { 0 };
        AppendMenuW(menu, MF_STRING | rem_f, CMD_TOGGLE_REMAINING, wide("Show Remaining % (instead of Used %)").as_ptr());
        let dock_f = if snap.config.dock_left_of_tray { MF_CHECKED } else { 0 };
        AppendMenuW(menu, MF_STRING | dock_f, CMD_SNAP_WEATHER, wide("Pin left of Weather / Tray").as_ptr());
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        AppendMenuW(menu, MF_STRING, CMD_QUIT, wide("Quit").as_ptr());

        let mut pt: POINT = zeroed();
        GetCursorPos(&mut pt);
        SetForegroundWindow(hwnd);
        TrackPopupMenu(
            menu,
            TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
            pt.x,
            pt.y,
            0,
            hwnd,
            null(),
        );
        DestroyMenu(menu);
    }

    unsafe extern "system" fn wndproc(
        hwnd: HWND,
        msg: u32,
        wp: WPARAM,
        lp: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_PAINT => {
                let mut ps: PAINTSTRUCT = zeroed();
                let hdc = BeginPaint(hwnd, &mut ps);
                let w = WIDTH.load(Relaxed);
                let h = HEIGHT.load(Relaxed);
                let sc = scale();
                let light = LIGHT_THEME.load(Relaxed);
                let snap = state::snapshot();
                let now = crate::now_secs();
                CACHE.with(|cell| {
                    let mut slot = cell.borrow_mut();
                    let cache = slot.get_or_insert_with(|| RenderCache::new(sc, light));
                    cache.paint(hdc, w, h, sc, light, &snap, now);
                });
                EndPaint(hwnd, &ps);
                0
            }
            WM_ERASEBKGND => 1,
            WM_UPDATED => {
                update_tooltip_text(hwnd);
                InvalidateRect(hwnd, null(), 0);
                0
            }
            WM_TIMER => {
                if wp == TIMER_REPAINT {
                    update_tooltip_text(hwnd);
                    InvalidateRect(hwnd, null(), 0);
                } else if wp == TIMER_GUARD {
                    let tray = taskbar_hwnd();
                    if tray.is_null() {
                        return 0;
                    }
                    // If Explorer restarted and parent changed, re-attach automatically.
                    if IS_CHILD.load(Relaxed) && GetParent(hwnd) != tray {
                        apply_theme_and_geometry(hwnd, false);
                        return 0;
                    }
                    // Skip z-order and dock nudges completely while an auto-hide taskbar is off-screen.
                    let mut tb: RECT = zeroed();
                    if GetWindowRect(tray, &mut tb) != 0 {
                        let sh = GetSystemMetrics(SM_CYSCREEN);
                        if tb.top >= sh - 4 {
                            return 0;
                        }
                        // Keep docked cleanly left of Weather / Tray if those controls resize.
                        // If right-side children can't be enumerated (e.g. Start menu open), keep current x.
                        if !DRAGGING.load(Relaxed) && state::snapshot().config.dock_left_of_tray {
                            let w = WIDTH.load(Relaxed);
                            if let Some(target_x) = detect_right_anchor(tray, &tb, w) {
                                let mut wr: RECT = zeroed();
                                if GetWindowRect(hwnd, &mut wr) != 0 {
                                    let cur_x = wr.left - tb.left;
                                    if (cur_x - target_x).abs() > 1 {
                                        if IS_CHILD.load(Relaxed) {
                                            SetWindowPos(
                                                hwnd,
                                                null_mut(),
                                                target_x,
                                                0,
                                                0,
                                                0,
                                                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                                            );
                                        } else {
                                            SetWindowPos(
                                                hwnd,
                                                null_mut(),
                                                tb.left + target_x,
                                                tb.top,
                                                0,
                                                0,
                                                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if IS_CHILD.load(Relaxed) {
                        if !GetWindow(hwnd, GW_HWNDPREV).is_null() {
                            SetWindowPos(
                                hwnd,
                                HWND_TOP,
                                0,
                                0,
                                0,
                                0,
                                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                            );
                        }
                    } else if taskbar_above(hwnd, tray) {
                        SetWindowPos(
                            hwnd,
                            HWND_TOPMOST,
                            0,
                            0,
                            0,
                            0,
                            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                        );
                    }
                }
                0
            }
            WM_LBUTTONDOWN => {
                let (mut pt, mut r) = (zeroed::<POINT>(), zeroed::<RECT>());
                GetCursorPos(&mut pt);
                GetWindowRect(hwnd, &mut r);
                DRAG_START_X.store(pt.x, Relaxed);
                DRAG_DX.store(pt.x - r.left, Relaxed);
                DRAGGING.store(true, Relaxed);
                SetCapture(hwnd);
                0
            }
            WM_MOUSEMOVE => {
                if DRAGGING.load(Relaxed) {
                    let mut pt = zeroed::<POINT>();
                    GetCursorPos(&mut pt);
                    let sx = pt.x - DRAG_DX.load(Relaxed);
                    let tray = taskbar_hwnd();
                    let tb = taskbar_rect(tray);
                    let w = WIDTH.load(Relaxed);
                    let tb_w = (tb.right - tb.left).max(w);
                    if IS_CHILD.load(Relaxed) {
                        let cx = (sx - tb.left).clamp(0, (tb_w - w).max(0));
                        SetWindowPos(
                            hwnd,
                            null_mut(),
                            cx,
                            0,
                            0,
                            0,
                            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                        );
                    } else {
                        let mut r = zeroed::<RECT>();
                        GetWindowRect(hwnd, &mut r);
                        let nx = sx.clamp(tb.left, (tb.right - w).max(tb.left));
                        SetWindowPos(
                            hwnd,
                            null_mut(),
                            nx,
                            r.top,
                            0,
                            0,
                            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                        );
                    }
                }
                0
            }
            WM_LBUTTONUP => {
                if DRAGGING.swap(false, Relaxed) {
                    ReleaseCapture();
                    let mut pt: POINT = zeroed();
                    GetCursorPos(&mut pt);
                    if (pt.x - DRAG_START_X.load(Relaxed)).abs() > 3 {
                        let mut r: RECT = zeroed();
                        GetWindowRect(hwnd, &mut r);
                        let off = (r.left - TASKBAR_LEFT.load(Relaxed)).max(0);
                        state::with_state(|s| {
                            s.config.dock_left_of_tray = false;
                            s.config.offset_x = Some(off);
                            s.config.save();
                        });
                    }
                }
                0
            }
            WM_RBUTTONUP => {
                show_context_menu(hwnd);
                0
            }
            WM_COMMAND => {
                match wp & 0xffff {
                    CMD_REFRESH_ALL => {
                        state::shared().wake_claude.notify();
                        state::shared().wake_google.notify();
                    }
                    CMD_REFRESH_CLAUDE => state::shared().wake_claude.notify(),
                    CMD_REFRESH_GOOGLE => state::shared().wake_google.notify(),
                    CMD_VIEW_BOTH => set_view(hwnd, true, true),
                    CMD_VIEW_CLAUDE => set_view(hwnd, true, false),
                    CMD_VIEW_GOOGLE => set_view(hwnd, false, true),
                    CMD_TOGGLE_REMAINING => {
                        state::with_state(|s| {
                            s.config.display_mode = match s.config.display_mode {
                                DisplayMode::Used => DisplayMode::Remaining,
                                DisplayMode::Remaining => DisplayMode::Used,
                            };
                            s.config.save();
                        });
                        update_tooltip_text(hwnd);
                        InvalidateRect(hwnd, null(), 0);
                    }
                    CMD_SNAP_WEATHER => apply_theme_and_geometry(hwnd, true),
                    CMD_QUIT => {
                        DestroyWindow(hwnd);
                    }
                    _ => {}
                }
                0
            }
            WM_DESTROY => {
                CACHE.with(|cell| {
                    let _ = cell.borrow_mut().take();
                });
                PostQuitMessage(0);
                0
            }
            WM_DISPLAYCHANGE | WM_SETTINGCHANGE | WM_DPICHANGED => {
                apply_theme_and_geometry(hwnd, false);
                0
            }
            m if m == TASKBAR_CREATED.load(Relaxed) && m != 0 => {
                apply_theme_and_geometry(hwnd, false);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}
