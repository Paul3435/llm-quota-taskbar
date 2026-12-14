//! Persistent user configuration stored atomically in `%APPDATA%\llm-quota-taskbar\config.json`.

use crate::model::DisplayMode;
use serde_json::{json, Value};
use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct Config {
    pub offset_x: Option<i32>,
    pub dock_left_of_tray: bool,
    pub show_claude: bool,
    pub show_google: bool,
    pub show_chatgpt: bool,
    pub display_mode: DisplayMode,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            offset_x: None,
            dock_left_of_tray: true,
            show_claude: true,
            show_google: true,
            show_chatgpt: true,
            display_mode: DisplayMode::Used,
        }
    }
}

impl Config {
    pub fn visible_count(&self) -> usize {
        (self.show_claude as usize) + (self.show_google as usize) + (self.show_chatgpt as usize)
    }

    fn path() -> Option<PathBuf> {
        Some(
            PathBuf::from(std::env::var_os("APPDATA")?)
                .join("llm-quota-taskbar")
                .join("config.json"),
        )
    }

    pub fn load() -> Self {
        let Some(path) = Self::path() else {
            return Self::default();
        };
        let Ok(text) = std::fs::read_to_string(&path) else {
            return Self::default();
        };
        let Ok(v) = serde_json::from_str::<Value>(&text) else {
            return Self::default();
        };
        let show_claude = v.get("show_claude").and_then(Value::as_bool).unwrap_or(true);
        let show_google = v.get("show_google").and_then(Value::as_bool).unwrap_or(true);
        let show_chatgpt = v
            .get("show_chatgpt")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        // Never allow all providers to be hidden simultaneously.
        let (show_claude, show_google, show_chatgpt) =
            if !show_claude && !show_google && !show_chatgpt {
                (true, true, true)
            } else {
                (show_claude, show_google, show_chatgpt)
            };
        let display_mode = match v.get("display_mode").and_then(Value::as_str) {
            Some("remaining") => DisplayMode::Remaining,
            _ => DisplayMode::Used,
        };
        let dock_left_of_tray = v
            .get("dock_left_of_tray")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        Self {
            offset_x: v
                .get("offset_x")
                .and_then(Value::as_i64)
                .and_then(|n| i32::try_from(n).ok()),
            dock_left_of_tray,
            show_claude,
            show_google,
            show_chatgpt,
            display_mode,
        }
    }

    /// Atomic write (temp file + rename) so crashes never corrupt settings.
    pub fn save(&self) {
        let Some(path) = Self::path() else {
            return;
        };
        let Some(dir) = path.parent() else {
            return;
        };
        if std::fs::create_dir_all(dir).is_err() {
            return;
        }
        let body = json!({
            "offset_x": self.offset_x,
            "dock_left_of_tray": self.dock_left_of_tray,
            "show_claude": self.show_claude,
            "show_google": self.show_google,
            "show_chatgpt": self.show_chatgpt,
            "display_mode": match self.display_mode {
                DisplayMode::Used => "used",
                DisplayMode::Remaining => "remaining",
            },
        });
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, body.to_string()).is_ok() {
            let _ = std::fs::remove_file(&path);
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}
