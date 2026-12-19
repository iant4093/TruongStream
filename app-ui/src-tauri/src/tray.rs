//! Tray icon on Windows and menu bar icon on macOS, so TruongStream keeps the camera,
//! the feed and the virtual camera running after its window is closed. A left click opens the
//! mini view, a right click the menu.

use std::sync::Arc;

use parking_lot::Mutex;
use tauri::{
    image::Image,
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Manager, Wry,
};

use crate::AppState;

pub fn show_main_window(app: &AppHandle) {
    #[cfg(target_os = "macos")]
    {
        let _ = app.show();
    }
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

/// The two status lines in the tray menu, kept so they're only redrawn when they change.
pub struct TrayStatus {
    camera: MenuItem<Wry>,
    viewers: MenuItem<Wry>,
    shown: Mutex<(String, String)>,
}

impl TrayStatus {
    pub fn refresh(&self, state: &AppState) {
        let lines = state.tray_status_lines();
        let mut shown = self.shown.lock();
        if *shown == lines {
            return;
        }
        if shown.0 != lines.0 {
            let _ = self.camera.set_text(&lines.0);
        }
        if shown.1 != lines.1 {
            let _ = self.viewers.set_text(&lines.1);
        }
        *shown = lines;
    }
}

pub fn setup_system_tray(app: &AppHandle) -> tauri::Result<()> {
    let open_item = MenuItem::with_id(app, "open", "Open TruongStream", true, None::<&str>)?;
    let camera_item = MenuItem::with_id(app, "status_camera", "No camera", false, None::<&str>)?;
    let viewers_item = MenuItem::with_id(
        app,
        "status_viewers",
        "Nothing is using the camera",
        false,
        None::<&str>,
    )?;
    let sep_a = PredefinedMenuItem::separator(app)?;
    let sep_b = PredefinedMenuItem::separator(app)?;
    let quit_item = MenuItem::with_id(app, "quit", "Quit TruongStream", true, None::<&str>)?;

    let menu = Menu::with_items(
        app,
        &[
            &open_item,
            &sep_a,
            &camera_item,
            &viewers_item,
            &sep_b,
            &quit_item,
        ],
    )?;

    #[cfg(target_os = "macos")]
    let icon_bytes = include_bytes!("../icons/tray-icon.png");
    #[cfg(not(target_os = "macos"))]
    let icon_bytes = include_bytes!("../icons/32x32.png");
    let icon = Image::from_bytes(icon_bytes)?;

    #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
    let mut builder = TrayIconBuilder::with_id("main-tray")
        .icon(icon)
        .tooltip("TruongStream")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "open" => show_main_window(app),
            "quit" => crate::quit::ask_to_quit(app),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                rect,
                ..
            } = event
            {
                crate::tray_popover::toggle_tray_popover(tray.app_handle(), rect);
            }
        });

    #[cfg(target_os = "macos")]
    {
        builder = builder.icon_as_template(true);
    }

    builder.build(app)?;
    app.manage(Arc::new(TrayStatus {
        camera: camera_item,
        viewers: viewers_item,
        shown: Mutex::new((
            String::from("No camera"),
            String::from("Nothing is using the camera"),
        )),
    }));
    Ok(())
}

/// Closes the camera session off the main thread, then exits.
pub fn quit(app: &AppHandle) {
    let app = app.clone();
    std::thread::spawn(move || {
        if let Some(state) = app.try_state::<Arc<AppState>>() {
            state.shutdown_camera();
        }
        app.exit(0);
    });
}
