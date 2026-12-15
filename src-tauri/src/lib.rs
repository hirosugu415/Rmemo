pub mod api;
pub mod commands;
pub mod config;
pub mod notes;
#[cfg(windows)]
pub mod packaged;
pub mod state;
pub mod watcher;

use crate::config::Settings;
use crate::state::AppState;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, RunEvent, WebviewWindow, WindowEvent};
use tauri_plugin_autostart::MacosLauncher;
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutState};

/// Emitted when the window is summoned, so the UI can focus the compose box.
const FOCUS_COMPOSE: &str = "focus-compose";

/// Emitted right before every `hide()`, so the UI gets one last chance to
/// flush an unsaved draft to disk. Hiding does not tear down the webview —
/// its JS keeps running in the background — so the async save this triggers
/// completes fine even though the window is no longer visible by the time it
/// resolves. (The webview is only torn down much later — see
/// `WEBVIEW_RELEASE_AFTER`.)
const WINDOW_HIDING: &str = "window-hiding";

/// How long the window may stay hidden before its webview is destroyed.
/// WebView2 holds ~100 MB (Task Manager) across its processes even while
/// hidden; destroying it leaves only this process (~7 MB). Rebuilding takes
/// ~0.4 s versus ~0.04 s for a plain show, so a burst of quick notes stays
/// instant and only the first summon after a long break pays for it.
const WEBVIEW_RELEASE_AFTER: Duration = Duration::from_secs(10 * 60);

/// Passed by the autostart entry so a login does not throw a window in your
/// face. Any launch without it is someone asking for the window.
pub const MINIMIZED_FLAG: &str = "--minimized";

/// The single path every hide goes through — the hotkey/tray toggle,
/// hide-on-blur, the close button, and the frontend's own `hide_window`
/// command all call this rather than `window.hide()` directly, so the
/// `WINDOW_HIDING` notice can never be skipped.
pub fn hide_window(app: &AppHandle) {
    let _ = app.emit(WINDOW_HIDING, ());
    save_window_geometry(app);
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.hide();
        *app.state::<AppState>().hidden_at.lock() = Some(Instant::now());
    }
    // Hiding the window alone leaves Rmemo the active app with nothing on
    // screen; hiding the app hands the focus back to whatever was in front.
    #[cfg(target_os = "macos")]
    let _ = app.hide();
}

/// Records where the window is, so the next launch puts it back there.
/// Called on every hide (which covers hotkey, blur, close, Esc) and on exit.
fn save_window_geometry(app: &AppHandle) {
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    if !window.is_visible().unwrap_or(false) || window.is_minimized().unwrap_or(false) {
        return;
    }
    let (Ok(pos), Ok(size)) = (window.outer_position(), window.inner_size()) else {
        return;
    };
    if size.width == 0 || size.height == 0 {
        return;
    }
    let geometry = config::WindowGeometry { x: pos.x, y: pos.y, width: size.width, height: size.height };
    if let Err(e) = config::save_window_geometry(&geometry) {
        eprintln!("[window] could not save geometry: {e}");
    }
}

/// Puts the window back where it was last time — unless that spot is no
/// longer on any monitor (a display was unplugged, resolution changed), in
/// which case the default centred placement stays, so it can't open
/// somewhere invisible.
fn restore_window_geometry(app: &AppHandle) {
    let (Some(window), Some(g)) = (app.get_webview_window("main"), config::load_window_geometry())
    else {
        return;
    };
    // Require a reasonable chunk of the window (its top strip, where it's
    // grabbed from) to land on some monitor.
    const MIN_VISIBLE: i32 = 80;
    let visible = window.available_monitors().unwrap_or_default().iter().any(|m| {
        let (mp, ms) = (m.position(), m.size());
        let overlap_x = (g.x + g.width as i32).min(mp.x + ms.width as i32) - g.x.max(mp.x);
        let top_on_screen = g.y >= mp.y && g.y + 20 <= mp.y + ms.height as i32;
        overlap_x >= MIN_VISIBLE && top_on_screen
    });
    if !visible {
        return;
    }
    let _ = window.set_size(tauri::PhysicalSize::new(g.width, g.height));
    let _ = window.set_position(tauri::PhysicalPosition::new(g.x, g.y));
}

/// Applies a UI zoom level, clamped to the supported range.
pub(crate) fn apply_zoom(app: &AppHandle, zoom: f64) -> f64 {
    let zoom = ((zoom.clamp(config::ZOOM_MIN, config::ZOOM_MAX)) * 100.0).round() / 100.0;
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.set_zoom(zoom);
    }
    zoom
}

pub fn toggle_window(app: &AppHandle) {
    // No window means it was released (see `spawn_webview_reaper`) or is
    // being rebuilt — either way it's hidden, so this is a summon.
    // `show_window` rebuilds it (or leaves a rebuild under way alone).
    let Some(window) = app.get_webview_window("main") else {
        show_window(app);
        return;
    };
    let visible = window.is_visible().unwrap_or(false);
    let focused = app.state::<AppState>().focused.load(Ordering::Relaxed);
    if visible && focused {
        hide_window(app);
    } else {
        show_window(app);
    }
}

pub fn show_window(app: &AppHandle) {
    let state = app.state::<AppState>();
    *state.hidden_at.lock() = None;
    if state.released.swap(false, Ordering::SeqCst) {
        // Off this thread: callers include the hotkey and tray handlers, and
        // building a webview from inside the event loop's callbacks can
        // deadlock on Windows.
        let app = app.clone();
        std::thread::spawn(move || match recreate_main_window(&app) {
            Some(window) => reveal(&app, &window),
            None => app.state::<AppState>().released.store(true, Ordering::SeqCst),
        });
        return;
    }
    // `None` while a rebuild is under way; that summon is already coming.
    if let Some(window) = app.get_webview_window("main") {
        reveal(app, &window);
    }
}

fn reveal(app: &AppHandle, window: &WebviewWindow) {
    // Undoes `app.hide()` in `hide_window`.
    #[cfg(target_os = "macos")]
    let _ = app.show();
    let _ = window.show();
    let _ = window.set_focus();
    let _ = app.emit(FOCUS_COMPOSE, ());
}

/// Builds the main window again from its tauri.conf.json entry (hidden, as
/// configured there), with everything `setup` gave the first one.
fn recreate_main_window(app: &AppHandle) -> Option<WebviewWindow> {
    // `destroy` completes on the event loop; wait for the old window to be
    // gone so its label is free.
    let deadline = Instant::now() + Duration::from_secs(2);
    while app.get_webview_window("main").is_some() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let conf = app.config().app.windows.iter().find(|w| w.label == "main")?.clone();
    let window = match tauri::WebviewWindowBuilder::from_config(app, &conf).and_then(|b| b.build()) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("[window] could not rebuild: {e}");
            return None;
        }
    };
    prepare_main_window(app, &window);
    Some(window)
}

/// Per-window setup, shared by the first window and every rebuilt one.
fn prepare_main_window(app: &AppHandle, window: &WebviewWindow) {
    restore_window_geometry(app);
    let zoom = app.state::<AppState>().config.read().zoom;
    if zoom != 1.0 {
        apply_zoom(app, zoom);
    }
    #[cfg(windows)]
    match window.hwnd() {
        Ok(handle) => app.state::<AppState>().our_hwnd.store(handle.0 as isize, Ordering::SeqCst),
        Err(_) => eprintln!("[focus] no window handle; hide-on-blur disabled"),
    }
    let handle = app.clone();
    window.on_window_event(move |event| match event {
        // Closing must not tear the process down: the tray icon,
        // hotkey, and watcher all need the process to stay alive.
        WindowEvent::CloseRequested { api, .. } => {
            api.prevent_close();
            hide_window(&handle);
        }
        // Reliable outside Windows (see `spawn_focus_watch`).
        #[cfg(not(windows))]
        WindowEvent::Focused(focused) => focus_changed(&handle, *focused),
        _ => {}
    });
}

/// Destroys the window once it has been hidden for `WEBVIEW_RELEASE_AFTER`,
/// taking WebView2's processes with it; `show_window` builds a new one.
fn spawn_webview_reaper(app: AppHandle) {
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(30));
        let state = app.state::<AppState>();
        let Some(window) = app.get_webview_window("main") else {
            continue;
        };
        {
            // Only the check runs under the lock: window calls wait on the
            // main thread, which may itself be waiting for this lock in
            // `show_window`. Once `released` is set, a summon that comes
            // before the destroy lands simply waits for it and rebuilds.
            let mut hidden_at = state.hidden_at.lock();
            let due = hidden_at.is_some_and(|t| t.elapsed() >= WEBVIEW_RELEASE_AFTER);
            if !due || state.dialog_open.load(Ordering::SeqCst) {
                continue;
            }
            *hidden_at = None;
            state.released.store(true, Ordering::SeqCst);
        }
        state.our_hwnd.store(0, Ordering::SeqCst);
        if let Err(e) = window.destroy() {
            eprintln!("[window] could not release the webview: {e}");
            state.released.store(false, Ordering::SeqCst);
        }
    });
}

/// Makes the Windows sign-in entry (`HKCU\...\Run`, written by the autostart
/// plugin with `--minimized`) match the setting. Enabling is redone on every
/// boot rather than only when missing, so the entry follows the exe if the
/// app was reinstalled somewhere else.
///
/// Skipped in debug builds: `npm run tauri dev` would otherwise register the
/// throwaway `target\debug` binary to start at every sign-in.
pub(crate) fn sync_autostart(app: &AppHandle, wanted: bool) -> Result<(), String> {
    if cfg!(debug_assertions) {
        return Ok(());
    }
    #[cfg(windows)]
    if packaged::is_packaged() {
        return packaged::set_startup_task(wanted);
    }
    use tauri_plugin_autostart::ManagerExt;
    let launcher = app.autolaunch();
    if wanted {
        launcher.enable().map_err(|e| format!("could not enable autostart: {e}"))
    } else if launcher.is_enabled().unwrap_or(false) {
        launcher.disable().map_err(|e| format!("could not disable autostart: {e}"))
    } else {
        Ok(())
    }
}

/// Lets the webview load the notes folder's `assets/` images through the
/// asset protocol. Granted at runtime (not in tauri.conf.json) because the
/// notes folder is user-configurable; called again when it changes.
pub(crate) fn allow_assets(app: &AppHandle, settings: &Settings) {
    let dir = crate::notes::images::assets_dir(settings);
    let _ = std::fs::create_dir_all(&dir);
    if let Err(e) = app.asset_protocol_scope().allow_directory(&dir, false) {
        eprintln!("[assets] could not allow {}: {e}", dir.display());
    }
}

/// Combos are stored with `Ctrl` for the platform's main modifier — the
/// frontend records ⌘ as `Ctrl` on macOS (see `comboFromEvent`), so notes
/// folders and settings read the same everywhere. Tauri reads `Ctrl` as the
/// Control key, so on macOS it becomes `Cmd` here.
fn os_accelerator(combo: &str) -> String {
    if cfg!(target_os = "macos") {
        combo.split('+').map(|p| if p == "Ctrl" { "Cmd" } else { p }).collect::<Vec<_>>().join("+")
    } else {
        combo.to_string()
    }
}

pub(crate) fn register_hotkey(app: &AppHandle, accelerator: &str) -> Result<(), String> {
    let accelerator = &os_accelerator(accelerator);
    let shortcut: Shortcut = accelerator
        .parse()
        .map_err(|e| format!("{accelerator:?} is not a valid shortcut: {e:?}"))?;

    let manager = app.global_shortcut();
    let _ = manager.unregister_all();
    manager
        .on_shortcut(shortcut, |app, _shortcut, event| {
            // The handler fires on press *and* release; acting on both would
            // toggle twice per keystroke and leave the window where it started.
            if event.state() == ShortcutState::Pressed {
                toggle_window(app);
            }
        })
        .map_err(|e| format!("could not register {accelerator:?}: {e}"))
}

/// Track focus by asking the OS which window is in front.
///
/// `WindowEvent::Focused` cannot carry this: with WebView2 the keyboard focus
/// lives in a child HWND, so the event fires only sometimes and
/// `Window::is_focused` answers `false` for a window you are typing into.
/// Hide-on-blur depends on knowing the truth here, so this polls for it
/// instead. One syscall every 200 ms. The HWND it compares against is set by
/// `prepare_main_window`.
#[cfg(windows)]
fn spawn_focus_watch(app: AppHandle) {
    use windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

    std::thread::spawn(move || {
        let mut was_focused = true;
        loop {
            std::thread::sleep(std::time::Duration::from_millis(200));
            // Re-read each time: a rebuilt window has a new HWND, and there
            // is none while it is released.
            let ours = app.state::<AppState>().our_hwnd.load(Ordering::SeqCst);
            if ours == 0 {
                continue;
            }
            // SAFETY: no arguments; returns the foreground HWND.
            let foreground = unsafe { GetForegroundWindow() } as isize;
            let focused = foreground == ours;
            if focused == was_focused {
                continue;
            }
            was_focused = focused;
            focus_changed(&app, focused);
        }
    });
}

/// Elsewhere `WindowEvent::Focused` is trustworthy, and `prepare_main_window`
/// feeds it to `focus_changed` directly.
#[cfg(not(windows))]
fn spawn_focus_watch(_app: AppHandle) {}

/// Records whether the window has the focus, and hides it on losing it when
/// the setting asks for that.
fn focus_changed(app: &AppHandle, focused: bool) {
    let state = app.state::<AppState>();
    state.focused.store(focused, Ordering::Relaxed);

    // Suppressed in debug builds, where opening devtools would otherwise
    // hide the window being inspected. A window that is already hidden (its
    // own hide is what took the focus away) is left alone.
    let visible = app
        .get_webview_window("main")
        .is_some_and(|w| w.is_visible().unwrap_or(false));
    if !focused
        && visible
        && !cfg!(debug_assertions)
        && !state.dialog_open.load(Ordering::SeqCst)
        && state.config.read().hide_on_blur
    {
        hide_window(app);
    }
}

fn build_tray(app: &AppHandle) -> tauri::Result<()> {
    let menu = Menu::with_items(
        app,
        &[
            &MenuItem::with_id(app, "show", "Rmemo を開く", true, None::<&str>)?,
            &MenuItem::with_id(app, "open_folder", "メモのフォルダを開く", true, None::<&str>)?,
            &PredefinedMenuItem::separator(app)?,
            &MenuItem::with_id(app, "quit", "終了", true, None::<&str>)?,
        ],
    )?;

    let mut builder = TrayIconBuilder::with_id("main")
        .tooltip("Rmemo")
        // Left click should summon the window, not pop the menu.
        .show_menu_on_left_click(false)
        .menu(&menu)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "show" => show_window(app),
            "open_folder" => {
                if let Err(e) = commands::open_notes_folder(app.clone()) {
                    eprintln!("[tray] could not open notes folder: {e}");
                }
            }
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                toggle_window(tray.app_handle());
            }
        });

    if let Some(icon) = tray_icon().or_else(|| app.default_window_icon().cloned()) {
        builder = builder.icon(icon);
    }
    // The menu bar draws a template image in its own colour (dark or light,
    // dimmed when inactive) — see `tray_icon`.
    #[cfg(target_os = "macos")]
    {
        builder = builder.icon_as_template(true);
    }
    builder.build(app)?;
    Ok(())
}

/// The tray gets the small-size artwork (`icons/tray/`, from
/// `icon-small.svg`) at the size the display scale calls for. The window icon
/// is drawn for 32px and up; shrunk to 16px its cursor turns to noise that
/// reads as a volume slider.
fn tray_icon() -> Option<tauri::image::Image<'static>> {
    #[cfg(windows)]
    // SAFETY: no pointers; returns the small-icon width for the system DPI.
    let size = unsafe {
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSMICON};
        GetSystemMetrics(SM_CXSMICON)
    };
    // The menu bar is 22pt tall; the 32px artwork covers 2x displays and is
    // scaled for 1x.
    #[cfg(not(windows))]
    let size = 32;
    let png: &[u8] = match size {
        ..=16 => include_bytes!("../icons/tray/16.png"),
        17..=20 => include_bytes!("../icons/tray/20.png"),
        21..=24 => include_bytes!("../icons/tray/24.png"),
        _ => include_bytes!("../icons/tray/32.png"),
    };
    #[allow(unused_mut)]
    let mut rgba = image::load_from_memory_with_format(png, image::ImageFormat::Png).ok()?.into_rgba8();
    // A template image is read for its shape alone: black, with the alpha
    // channel saying where.
    #[cfg(target_os = "macos")]
    for px in rgba.pixels_mut() {
        px.0[0] = 0;
        px.0[1] = 0;
        px.0[2] = 0;
    }
    let (width, height) = rgba.dimensions();
    Some(tauri::image::Image::new_owned(rgba.into_raw(), width, height))
}

/// The macOS menu bar menu. Never seen — Rmemo runs as an accessory app with
/// no menu bar of its own — but its key equivalents are what make ⌘C / ⌘V /
/// ⌘X / ⌘A reach the webview at all. Tauri's default menu would also bring
/// ⌘H (Hide), ⌘W (Close) and Undo/Redo, which would beat Rmemo's own ⌘H
/// (replace) and CodeMirror's history to the key, so it gets only these.
#[cfg(target_os = "macos")]
fn mac_menu(app: &AppHandle) -> tauri::Result<Menu<tauri::Wry>> {
    use tauri::menu::Submenu;
    Menu::with_items(
        app,
        &[
            &Submenu::with_items(
                app,
                "Rmemo",
                true,
                &[&PredefinedMenuItem::quit(app, Some("Rmemo を終了"))?],
            )?,
            &Submenu::with_items(
                app,
                "編集",
                true,
                &[
                    &PredefinedMenuItem::cut(app, None)?,
                    &PredefinedMenuItem::copy(app, None)?,
                    &PredefinedMenuItem::paste(app, None)?,
                    &PredefinedMenuItem::select_all(app, None)?,
                ],
            )?,
        ],
    )
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let cfg: Settings = config::load();
    let notes = notes::scan::scan_all(&cfg);
    eprintln!("[boot] loaded {} notes from {:?}", notes.len(), cfg.notes_dir);
    let (ocr_wake, ocr_wakeups) = std::sync::mpsc::channel();

    let builder = tauri::Builder::default();
    #[cfg(target_os = "macos")]
    let builder = builder.menu(mac_menu);
    builder
        // Must come first: this plugin only wins the race for the lock if it
        // is registered before anything else can start doing work.
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            show_window(app);
        }))
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            Some(vec![MINIMIZED_FLAG]),
        ))
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_dialog::init())
        .manage(AppState::new(cfg, notes, ocr_wake))
        .invoke_handler(tauri::generate_handler![
            commands::list_notes,
            commands::search_needles,
            commands::list_tags,
            commands::backlinks,
            commands::save_image,
            commands::cleanup_images,
            commands::set_pinned,
            commands::rename_links,
            commands::rename_tag,
            commands::set_zoom,
            commands::get_note,
            commands::create_note,
            commands::update_note,
            commands::rewrite_note,
            commands::list_history,
            commands::read_history,
            commands::keep_note_version,
            commands::set_status,
            commands::delete_note,
            commands::open_notes_folder,
            commands::pick_import,
            commands::import_txt,
            commands::get_settings,
            commands::set_settings,
            commands::pause_hotkey,
            commands::hide_window,
        ])
        .setup(|app| {
            // A menu bar app: no Dock icon, no app menu, never in ⌘Tab.
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);
            let handle = app.handle().clone();

            let (hotkey, autostart) = {
                let state = app.state::<AppState>();
                let cfg = state.config.read();
                (cfg.hotkey.clone(), cfg.autostart)
            };
            if let Some(window) = app.get_webview_window("main") {
                prepare_main_window(&handle, &window);
            }
            allow_assets(&handle, &app.state::<AppState>().config.read().clone());
            if let Err(e) = register_hotkey(&handle, &hotkey) {
                eprintln!("[boot] {e}");
            }
            if let Err(e) = sync_autostart(&handle, autostart) {
                eprintln!("[boot] {e}");
            }
            build_tray(&handle)?;

            spawn_focus_watch(handle.clone());
            spawn_webview_reaper(handle.clone());
            watcher::spawn(handle.clone());
            notes::ocr::spawn(handle.clone(), ocr_wakeups);
            // Old versions and the history of long-deleted notes go (see
            // `history::sweep`), off the startup path.
            let names: std::collections::HashSet<String> =
                app.state::<AppState>().notes.read().iter().map(|n| n.filename.to_lowercase()).collect();
            std::thread::spawn(move || {
                let t = std::time::Instant::now();
                let swept = notes::history::sweep(&notes::history::root(), &names);
                eprintln!("[history] swept {} folders ({} removed) in {:?}", swept.folders, swept.removed_folders, t.elapsed());
            });
            api::spawn(handle.clone());
            let at_sign_in = std::env::args().any(|arg| arg == MINIMIZED_FLAG);
            #[cfg(windows)]
            let at_sign_in = at_sign_in || (packaged::is_packaged() && packaged::launched_by_startup_task());
            if !at_sign_in {
                show_window(&handle);
            }

            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building Rmemo")
        .run(|app, event| match event {
            // Notes are persisted on every write; on the way out only the
            // window's spot (if it's showing) and the API registry entry
            // need handling.
            // Without a code, this is the last window going away — the
            // reaper releasing the webview, not a request to quit.
            RunEvent::ExitRequested { api, code: None, .. } => api.prevent_exit(),
            RunEvent::ExitRequested { .. } => save_window_geometry(app),
            RunEvent::Exit => api::remove_service_file(),
            _ => {}
        });
}
