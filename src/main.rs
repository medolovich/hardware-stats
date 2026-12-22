#![windows_subsystem = "windows"]

mod autostart;
mod cpu;
mod draw;
mod gpu;
mod overlay;
mod pawnio;
mod ram;
mod sampler;
mod settings;
mod system;
mod text;
mod tray;
mod types;

use windows_sys::Win32::System::LibraryLoader::{LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories};

fn main() {
    // Elevated, and usually started from a folder anyone can write to: never
    // look for DLLs beside the exe.
    unsafe { SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32) };
    if std::env::args().any(|a| a == "--diag") {
        if let Err(e) = save_diagnostics() {
            eprintln!("cannot write the diagnostics: {e}");
            std::process::exit(1);
        }
        return;
    }
    overlay::run();
}

/// Writes the report next to the exe, or to %TEMP% when that folder is read-only.
fn save_diagnostics() -> std::io::Result<std::path::PathBuf> {
    const NAME: &str = "sys-stats-diag.txt";
    let text = sampler::diagnostics(5, settings::Settings::load().dimm_temps);
    let path = std::env::current_exe()?.with_file_name(NAME);
    if std::fs::write(&path, &text).is_ok() {
        return Ok(path);
    }
    let path = std::env::temp_dir().join(NAME);
    std::fs::write(&path, text)?;
    Ok(path)
}
