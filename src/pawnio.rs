//! Minimal client for the PawnIO driver: load a signed module, call its functions.

use std::{io, ptr};
use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, WAIT_ABANDONED, WAIT_OBJECT_0};
use windows_sys::Win32::Storage::FileSystem::{CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};
use windows_sys::w;

const DEVICE_TYPE: u32 = 41394 << 16;
const IOCTL_LOAD_BINARY: u32 = DEVICE_TYPE | (0x821 << 2);
const IOCTL_EXECUTE_FN: u32 = DEVICE_TYPE | (0x841 << 2);
const NAME_LEN: usize = 32;
const MAX_ARGS: usize = 9;

/// A PawnIO executor with one module loaded.
pub struct Module(HANDLE);

// The handle is only a kernel object reference; any thread may use it.
unsafe impl Send for Module {}

impl Module {
    /// Fails with NotFound when the driver is not installed, PermissionDenied
    /// when not elevated, and an OS error when the module rejects this hardware.
    pub fn load(blob: &[u8]) -> io::Result<Self> {
        unsafe {
            let h = CreateFileW(
                w!(r"\\?\GLOBALROOT\Device\PawnIO"),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                ptr::null(),
                OPEN_EXISTING,
                0,
                ptr::null_mut(),
            );
            if h == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            let module = Module(h);
            let mut n = 0;
            if DeviceIoControl(h, IOCTL_LOAD_BINARY, blob.as_ptr().cast(), blob.len() as u32, ptr::null_mut(), 0, &mut n, ptr::null_mut()) == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(module)
        }
    }

    /// Calls `name`; errors unless the module filled all of `output`.
    pub fn call(&self, name: &str, input: &[u64], output: &mut [u64]) -> io::Result<()> {
        assert!(name.len() < NAME_LEN && input.len() <= MAX_ARGS);
        let mut buf = [0u64; NAME_LEN / 8 + MAX_ARGS];
        let args = NAME_LEN / 8;
        buf[args..args + input.len()].copy_from_slice(input);
        let mut n = 0;
        unsafe {
            ptr::copy_nonoverlapping(name.as_ptr(), buf.as_mut_ptr().cast(), name.len());
            if DeviceIoControl(
                self.0,
                IOCTL_EXECUTE_FN,
                buf.as_ptr().cast(),
                (NAME_LEN + size_of_val(input)) as u32,
                output.as_mut_ptr().cast(),
                size_of_val(output) as u32,
                &mut n,
                ptr::null_mut(),
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        if n as usize != size_of_val(output) {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        Ok(())
    }
}

impl Drop for Module {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

/// Named mutex that monitoring tools share so they don't interleave bus access.
pub struct BusMutex(HANDLE);

unsafe impl Send for BusMutex {}

impl BusMutex {
    pub fn pci() -> io::Result<Self> {
        Self::open(w!(r"Global\Access_PCI"))
    }

    pub fn smbus() -> io::Result<Self> {
        Self::open(w!(r"Global\Access_SMBUS.HTP.Method"))
    }

    fn open(name: *const u16) -> io::Result<Self> {
        let h = unsafe { CreateMutexW(ptr::null(), 0, name) };
        if h.is_null() { Err(io::Error::last_os_error()) } else { Ok(Self(h)) }
    }

    /// Runs `f` holding the mutex, or returns None if it stays busy for `timeout_ms`.
    pub fn with<T>(&self, timeout_ms: u32, f: impl FnOnce() -> T) -> Option<T> {
        match unsafe { WaitForSingleObject(self.0, timeout_ms) } {
            WAIT_OBJECT_0 | WAIT_ABANDONED => {
                let r = f();
                unsafe { ReleaseMutex(self.0) };
                Some(r)
            }
            _ => None,
        }
    }
}

impl Drop for BusMutex {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}
