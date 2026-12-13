#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod uninstall;

fn main() {
    // The one admin step behind the Windows prompt when the virtual camera is first turned
    // on: install it and exit, without opening the app.
    #[cfg(target_os = "windows")]
    if std::env::args().nth(1).as_deref() == Some(truongstream_windows::INSTALL_VIRTUAL_CAMERA_ARG)
    {
        std::process::exit(truongstream_windows::install_virtual_camera());
    }
    #[cfg(target_os = "windows")]
    if std::env::args().nth(1).as_deref()
        == Some(truongstream_windows::UNINSTALL_VIRTUAL_CAMERA_ARG)
    {
        std::process::exit(truongstream_windows::uninstall_virtual_camera());
    }
    if let Some(cleanup) = uninstall::requested() {
        uninstall::run(cleanup);
        return;
    }
    truongstream_app_lib::run();
}
