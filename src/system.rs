//! Trusted locations and the shell. Paths come from the system, not from the
//! environment: a user's own variables could redirect this elevated process.

use std::ffi::{OsStr, OsString};
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::{io, ptr};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::SystemInformation::{GetSystemDirectoryW, GetSystemWindowsDirectoryW};
use windows_sys::Win32::UI::Shell::{FOLDERID_ProgramFiles, SHGetKnownFolderPath};

pub fn system_dir() -> PathBuf {
    directory(GetSystemDirectoryW)
}

fn directory(get: unsafe extern "system" fn(*mut u16, u32) -> u32) -> PathBuf {
    let mut buf = [0u16; 260];
    let n = unsafe { get(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    OsString::from_wide(&buf[..n]).into()
}

pub fn program_files() -> io::Result<PathBuf> {
    unsafe {
        let mut path = ptr::null_mut();
        let hr = SHGetKnownFolderPath(&FOLDERID_ProgramFiles, 0, ptr::null_mut(), &mut path);
        if hr < 0 {
            return Err(io::Error::from_raw_os_error(hr));
        }
        let len = (0..).take_while(|&i| *path.add(i) != 0).count();
        let result = OsString::from_wide(std::slice::from_raw_parts(path, len));
        CoTaskMemFree(path.cast());
        Ok(result.into())
    }
}

/// Opens a file or URL through Explorer, which hands it to the user's own
/// unelevated shell instead of starting a browser as administrator.
pub fn open_in_shell(target: impl AsRef<OsStr>) -> io::Result<()> {
    std::process::Command::new(directory(GetSystemWindowsDirectoryW).join("explorer.exe")).arg(target).spawn().map(drop)
}
