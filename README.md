# llm-quota-taskbar

Single-process native Rust Windows 10/11 taskbar widget showing **Claude** (terracotta), **Google Gemini / Antigravity** (blue), and **ChatGPT / Codex** (emerald) plan usage side by side. Built around auto-hide.

```text
| 5h  ▮▮▮▮▮▯▯▯▯▯  51% · 3h58m   | 5h  ▮▮▯▯▯▯▯▯▯▯  20% · 4h26m   | 7d  ▮▯▯▯▯▯▯▯▯▯  3% · 6d23h
| 7d  ▮▯▯▯▯▯▯▯▯▯   9% · 6d      | 7d  ▮▮▮▯▯▯▯▯▯▯  33% · 4d19h   |
```

## Features

- **Single ~305 KB native `.exe`**: zero runtime, zero console window. Embeds directly as a manifested `WS_CHILD | WS_EX_LAYERED` window inside `Shell_TrayWnd`, so it slides smoothly with auto-hide taskbars and stays visible when the Start menu opens.
- **Auto-docking left of Weather / System Tray**: continuously tracks direct right-side children of `Shell_TrayWnd` (such as News & Interests / Weather and `TrayNotifyWnd`) and stays docked 8 px to their left. Holds its position safely when Start elevates the taskbar's UIPI z-band. Drag horizontally >3 px to unpin to a custom position, or right-click and select **Pin left of Weather / Tray** to re-enable.
- **Safe Google Gemini (Antigravity) integration**: discovers the official Google-signed `agy.exe`, verifies its `Google LLC` Authenticode signature via `WinVerifyTrust`, and invokes `agy -p "/usage" --output-format json --log-file NUL` hidden inside a kill-on-close Job Object. Never reads or extracts Google OAuth tokens from Windows Credential Manager and consumes zero model tokens.
- **ChatGPT / Codex integration**: reads `%USERPROFILE%\.codex\auth.json` read-only and queries `https://chatgpt.com/backend-api/wham/usage` over WinHTTP. Classifies windows by `limit_window_seconds` so both dual-window plans (5h + 7d) and weekly-only plans (such as Pro Lite / Pro) render cleanly.
- **Theme-aware, halo-free GDI rendering**: caches fonts and brushes across paints and uses a theme-matched transparent color key (`#1C1C1C` dark / `#F2F2F2` light) that updates live on `WM_SETTINGCHANGE` and `WM_DPICHANGED`.
- **Event-driven, low-overhead polling**: independent `Condvar`-driven worker threads per provider (no busy-wait sleep loops), auto-refreshes 5 s after a window reset boundary passes, watches credential file mtimes on auth errors for instant recovery, respects HTTP `Retry-After` on 429s, and skips guard work while an auto-hide taskbar is off-screen.
- **Hover tooltip & context menu**: hover for exact local reset times, used and remaining percentages, plan tier, last update age, and any error details; right-click to refresh any provider, toggle Claude / Google / ChatGPT visibility independently, toggle Used % vs Remaining %, or re-pin left of Weather / Tray.

## Requirements

- Windows 10 or Windows 11
- **Claude**: [Claude Code](https://claude.com/claude-code) installed and signed in (`%USERPROFILE%\.claude\.credentials.json`). Reads the token read-only and contacts only `api.anthropic.com/api/oauth/usage`.
- **Google Gemini**: [Antigravity CLI (`agy`)](https://antigravity.google) installed and signed in.
- **ChatGPT**: [Codex CLI](https://github.com/openai/codex) installed and signed in with a ChatGPT subscription (`%USERPROFILE%\.codex\auth.json`). Reads the token read-only and contacts only `chatgpt.com/backend-api/wham/usage`.

## Build & test

Requires Rust (MSVC toolchain on Windows):

```powershell
cargo test
cargo build --release
.\target\release\llm-quota-taskbar.exe --probe
```

CLI helpers:
- `--probe`: runs a one-shot live fetch for all three providers and prints results and latencies to the console.
- `--render-preview <path.bmp>`: fetches live data and renders the GDI widget onto a `#1D1D1D` taskbar strip bitmap.

## Install

Run `.\install.ps1` from a Windows PowerShell window to build (if needed), install to `%LOCALAPPDATA%\Programs\llm-quota-taskbar\llm-quota-taskbar.exe`, add a Startup shortcut, and launch the widget:

```powershell
powershell -ExecutionPolicy Bypass -File .\install.ps1
```

Settings are saved atomically in `%APPDATA%\llm-quota-taskbar\config.json`.

## Architecture

| File | Role |
|---|---|
| `src/model.rs` | Platform-independent data models, Claude / Antigravity / ChatGPT JSON parsers, RFC 3339, countdown formatting, unit tests |
| `src/claude_api.rs` | WinHTTP client for `api.anthropic.com/api/oauth/usage`, `Retry-After` handling, `.credentials.json` mtime check |
| `src/chatgpt_api.rs` | WinHTTP client for `chatgpt.com/backend-api/wham/usage`, `Retry-After` handling, `.codex/auth.json` mtime check |
| `src/google_api.rs` | `agy.exe` discovery, `Google LLC` Authenticode verification, hidden Job-Object runner |
| `src/render.rs` | Cached GDI renderer, dark/light theme support, offline BMP preview generator |
| `src/state.rs` | Thread-safe snapshot state and `Condvar` wakeup signals |
| `src/config.rs` | Atomic JSON configuration persistence |
| `src/main.rs` | Native taskbar child window, auto-docking, hover tooltip, context menu, CLI probe |

## Credits & License

MIT License (see [LICENSE](LICENSE)). Inspired by and initially derived from [Bagansio/claude-quota-taskbar](https://github.com/Bagansio/claude-quota-taskbar) (MIT).
