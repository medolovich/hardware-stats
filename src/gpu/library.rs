//! Run-time loading of driver libraries, from fixed trusted folders only.

use std::ffi::{CStr, OsString, c_void};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use windows_sys::Win32::Foundation::{FreeLibrary, HMODULE};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows_sys::Win32::UI::Shell::{FOLDERID_ProgramFiles, FOLDERID_System, SHGetKnownFolderPath};

pub struct Library(HMODULE);

impl Library {
    pub fn system(name: &str) -> Option<Self> {
        Self::load(&known_folder(&FOLDERID_System)?.join(name))
    }

    // Not %ProgramFiles%: an elevated process inherits the user's environment.
    pub fn program_files(path: &str) -> Option<Self> {
        Self::load(&known_folder(&FOLDERID_ProgramFiles)?.join(path))
    }

    fn load(path: &Path) -> Option<Self> {
        let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let flags = LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32;
        let module = unsafe { LoadLibraryExW(path.as_ptr(), null_mut(), flags) };
        (!module.is_null()).then_some(Self(module))
    }

    /// # Safety
    /// `F` must be the function's real type ("C" and "system" are the same on x64), and must
    /// not be called after this library is dropped.
    pub unsafe fn get<F: Copy>(&self, name: &CStr) -> Option<F> {
        const { assert!(size_of::<F>() == size_of::<usize>()) };
        unsafe { GetProcAddress(self.0, name.as_ptr().cast()).map(|f| std::mem::transmute_copy(&f)) }
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        unsafe { FreeLibrary(self.0) };
    }
}

fn known_folder(id: &windows_sys::core::GUID) -> Option<PathBuf> {
    unsafe {
        let mut path = null_mut();
        let ok = SHGetKnownFolderPath(id, 0, null_mut(), &mut path) >= 0;
        let folder = ok.then(|| {
            let len = (0..).take_while(|&i| *path.add(i) != 0).count();
            OsString::from_wide(std::slice::from_raw_parts(path, len)).into()
        });
        CoTaskMemFree(path as *const c_void);
        folder
    }
}

/// Text up to the first NUL, from a fixed-size C buffer.
pub fn text(buf: &[u8]) -> String {
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).trim().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_library_or_function_is_none() {
        assert!(Library::system("no-such-library.dll").is_none());
        let lib = Library::system("kernel32.dll").unwrap();
        unsafe {
            assert!(lib.get::<unsafe extern "C" fn()>(c"NoSuchFunction").is_none());
            assert!(lib.get::<unsafe extern "C" fn()>(c"GetTickCount").is_some());
        }
    }
}
