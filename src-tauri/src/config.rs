//! User-editable settings, persisted as JSON in `%APPDATA%\Rmemo`.
//!
//! The notes themselves never live here — only the small amount of app
//! configuration that has nowhere else to go (hotkey, expiry threshold, the
//! notes folder location itself).

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Loopback port for the read-only "R経済圏" API (see `api.rs`). The scheme
/// across the suite is `&lt;vite dev port&gt; + 40000`: Rfinder 41420, Rclip 41430,
/// Rmemo 41440, Rhub 41450.
pub const DEFAULT_API_PORT: u16 = 41440;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Status {
    Keep,
    Scratch,
}

impl Status {
    pub fn dirname(self) -> &'static str {
        match self {
            Status::Keep => "keep",
            Status::Scratch => "scratch",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct Settings {
    /// Where `keep/` and `scratch/` live. Explorer-visible on purpose — the
    /// whole point is that this folder is useful with the app not running.
    pub notes_dir: PathBuf,
    /// Global hotkey, in Tauri accelerator syntax.
    pub hotkey: String,
    pub hide_on_blur: bool,
    /// Days a scratch note sits before the list marks it as expiring. Never
    /// triggers a deletion by itself — only the badge.
    pub expiry_days: u32,
    /// Which side of the Keep/Scratch switch the compose box remembers.
    pub last_status: Status,
    /// Serve the read-only local HTTP API other R-suite apps read from.
    pub api_enabled: bool,
    /// Loopback port for that API. `0` also disables it.
    pub api_port: u16,
    /// Spaces inserted/removed per Ctrl+]/Ctrl+[ level in the compose box.
    pub indent_width: u32,
    /// Launch (hidden, in the tray) when Windows signs in. On by default —
    /// a capture tool is only useful if it's already running.
    pub autostart: bool,
    /// UI zoom (1.0 = 100%), changed with Ctrl +/-/0 and Ctrl+wheel.
    pub zoom: f64,
    /// In-app shortcuts the user rebound, action id → combo (`""` = none).
    /// Only the changed ones are stored; the defaults live in the frontend.
    pub keybindings: BTreeMap<String, String>,
    /// "light" / "dark"; empty until picked, which follows the OS.
    pub theme: String,
    /// Keep/Scratch colour pair id (see `theme.ts`).
    pub palette: String,
}

/// Bounds of the zoom the UI offers.
pub const ZOOM_MIN: f64 = 0.5;
pub const ZOOM_MAX: f64 = 2.5;

impl Default for Settings {
    fn default() -> Self {
        Self {
            notes_dir: default_notes_dir(),
            hotkey: DEFAULT_HOTKEY.into(),
            hide_on_blur: true,
            expiry_days: 14,
            last_status: Status::Keep,
            api_enabled: true,
            api_port: DEFAULT_API_PORT,
            indent_width: 4,
            autostart: true,
            zoom: 1.0,
            keybindings: BTreeMap::new(),
            theme: String::new(),
            palette: "orange-aqua".into(),
        }
    }
}

/// The global hotkey out of the box. Ctrl+N on Windows: unclaimed by Windows
/// and distinct from Rclip's Ctrl+Shift+V / Rfinder's Ctrl+Shift+Space. On
/// macOS "Ctrl" means ⌘ (see `lib::os_accelerator`), and ⌘N is every app's
/// "New", so it is ⌘⌥N there. Mirrored by `DEFAULT_HOTKEY` in the frontend.
pub const DEFAULT_HOTKEY: &str = if cfg!(target_os = "macos") { "Ctrl+Alt+N" } else { "Ctrl+N" };

fn home_dir() -> PathBuf {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(var).map(PathBuf::from).unwrap_or_else(std::env::temp_dir)
}

/// `%USERPROFILE%\Documents\Rmemo` (`~/Documents/Rmemo` on macOS) — not the
/// app data folder, so the folder is where a user browsing in Explorer or
/// Finder would actually look for their notes.
pub fn default_notes_dir() -> PathBuf {
    home_dir().join("Documents").join("Rmemo")
}

/// Where apps keep their own files: `%APPDATA%` on Windows,
/// `~/Library/Application Support` on macOS.
pub fn app_data_base() -> PathBuf {
    if cfg!(windows) {
        std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir)
    } else if cfg!(target_os = "macos") {
        home_dir().join("Library").join("Application Support")
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir().join(".config"))
    }
}

pub fn data_dir() -> PathBuf {
    app_data_base().join("Rmemo")
}

pub fn config_path() -> PathBuf {
    data_dir().join("config.json")
}

pub fn load() -> Settings {
    match std::fs::read_to_string(config_path()) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_else(|e| {
            eprintln!("[config] malformed, falling back to defaults: {e}");
            Settings::default()
        }),
        Err(_) => Settings::default(),
    }
}

/// Where the window last was, in physical pixels — kept in its own file
/// beside `config.json` because it changes on every move, not on purpose.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct WindowGeometry {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

fn window_geometry_path() -> PathBuf {
    data_dir().join("window.json")
}

pub fn load_window_geometry() -> Option<WindowGeometry> {
    let text = std::fs::read_to_string(window_geometry_path()).ok()?;
    serde_json::from_str(&text).ok()
}

pub fn save_window_geometry(geometry: &WindowGeometry) -> std::io::Result<()> {
    std::fs::create_dir_all(data_dir())?;
    std::fs::write(window_geometry_path(), serde_json::to_string(geometry)?)
}

pub fn save(settings: &Settings) -> std::io::Result<()> {
    std::fs::create_dir_all(data_dir())?;
    let text = serde_json::to_string_pretty(settings)?;
    std::fs::write(config_path(), text)
}
