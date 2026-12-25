// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    ble_notification_core::crash_log::install_panic_hook();
    desktop_lib::run()
}
