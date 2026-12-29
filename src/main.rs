#![windows_subsystem = "windows"]

mod app;
mod archive;
mod chrome;
mod everything;
mod extensions;
mod favorites;
mod file_actions;
mod file_menu;
mod frame;
mod list;
mod loader;
mod model;
mod open_with;
mod session;
mod settings;
mod shell;
mod snapshot;

fn main() {
    if let Err(message) = unsafe { app::run() } {
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::MessageBoxW(
                std::ptr::null_mut(),
                app::wide(&message).as_ptr(),
                windows_sys::core::w!("Locus"),
                0x10,
            );
        }
    }
}
