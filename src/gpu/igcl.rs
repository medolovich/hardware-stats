//! Intel Graphics Control Library, for the temperature that Intel drivers do
//! not always give Windows. Layouts and constants are from Intel's igcl_api.h.

use super::d3dkmt::{Adapter, same_luid};
use super::library::{Library, text};
use crate::types::{Reading, plausible_temp};
use std::ffi::c_void;
use std::ptr::null_mut;
use windows_sys::Win32::Foundation::LUID;

type Handle = *mut c_void;

const SUCCESS: i32 = 0;
const API_VERSION: u32 = 1 << 16 | 1;
/// Needed for telemetry.
const INIT_USE_LEVEL_ZERO: u32 = 1;
const SENSORS_GLOBAL: i32 = 0;
const SENSORS_GPU: i32 = 1;

/// ctl_init_args_t
#[repr(C)]
#[derive(Default)]
struct InitArgs {
    size: u32,
    version: u8,
    app_version: u32,
    flags: u32,
    supported_version: u32,
    application_uid: [u32; 4],
}

/// ctl_device_adapter_properties_t; the fields not used here are lumped together.
#[repr(C)]
struct DeviceProperties {
    size: u32,
    version: u8,
    device_id: *mut LUID,
    device_id_size: u32,
    device_type: u32,
    other: [u64; 8],
    name: [u8; 100],
    other2: [u32; 33],
}

/// ctl_temp_properties_t
#[repr(C)]
#[derive(Default)]
struct TempProperties {
    size: u32,
    version: u8,
    kind: i32,
    max: f64,
}

pub struct Igcl {
    sensor: Handle,
    name: String,
    state: unsafe extern "C" fn(Handle, *mut f64) -> i32,
    _session: Session,
}

struct Session {
    api: Handle,
    close: unsafe extern "C" fn(Handle) -> i32,
    lib: Library,
}

impl Drop for Session {
    fn drop(&mut self) {
        unsafe { (self.close)(self.api) };
    }
}

impl Session {
    fn open() -> Option<Self> {
        let lib = Library::system("ControlLib.dll")?;
        unsafe {
            let init: unsafe extern "C" fn(*mut InitArgs, *mut Handle) -> i32 = lib.get(c"ctlInit")?;
            let close = lib.get(c"ctlClose")?;
            let mut args = InitArgs {
                size: size_of::<InitArgs>() as u32,
                app_version: API_VERSION,
                flags: INIT_USE_LEVEL_ZERO,
                ..Default::default()
            };
            let mut api = null_mut();
            (init(&mut args, &mut api) == SUCCESS).then_some(Self { api, close, lib })
        }
    }

    /// Runs one of the library's "list the handles below this one" functions.
    unsafe fn list(&self, function: &std::ffi::CStr, parent: Handle) -> Option<Vec<Handle>> {
        unsafe {
            let list: unsafe extern "C" fn(Handle, *mut u32, *mut Handle) -> i32 = self.lib.get(function)?;
            let mut n = 0;
            if list(parent, &mut n, null_mut()) != SUCCESS {
                return None;
            }
            let mut handles = vec![null_mut(); n as usize];
            if n == 0 || list(parent, &mut n, handles.as_mut_ptr()) != SUCCESS {
                return None;
            }
            handles.truncate(n as usize);
            Some(handles)
        }
    }

    fn find(&self, adapter: &Adapter) -> Option<(Handle, String)> {
        unsafe {
            let properties: unsafe extern "C" fn(Handle, *mut DeviceProperties) -> i32 = self.lib.get(c"ctlGetDeviceProperties")?;
            self.list(c"ctlEnumerateDevices", self.api)?.into_iter().find_map(|device| {
                let mut luid = LUID::default();
                let mut p: DeviceProperties = std::mem::zeroed();
                p.size = size_of::<DeviceProperties>() as u32;
                p.version = 2;
                p.device_id = &mut luid;
                p.device_id_size = size_of::<LUID>() as u32;
                (properties(device, &mut p) == SUCCESS && same_luid(&luid, &adapter.luid)).then(|| (device, text(&p.name)))
            })
        }
    }

    fn sensor(&self, device: Handle) -> Option<Handle> {
        unsafe {
            let properties: unsafe extern "C" fn(Handle, *mut TempProperties) -> i32 = self.lib.get(c"ctlTemperatureGetProperties")?;
            let sensors = self.list(c"ctlEnumTemperatureSensors", device)?;
            let kind = |s: Handle| {
                let mut p = TempProperties { size: size_of::<TempProperties>() as u32, kind: -1, ..Default::default() };
                (properties(s, &mut p) == SUCCESS).then_some(p.kind)
            };
            [SENSORS_GPU, SENSORS_GLOBAL].iter().find_map(|&k| sensors.iter().copied().find(|&s| kind(s) == Some(k)))
        }
    }
}

impl Igcl {
    pub fn open(adapter: &Adapter) -> Option<Self> {
        let session = Session::open()?;
        let (device, name) = session.find(adapter)?;
        let igcl = Self {
            sensor: session.sensor(device)?,
            name,
            state: unsafe { session.lib.get(c"ctlTemperatureGetState") }?,
            _session: session,
        };
        igcl.temp().is_some().then_some(igcl)
    }

    fn temp(&self) -> Option<f32> {
        let mut t = 0.0;
        let status = unsafe { (self.state)(self.sensor, &mut t) };
        if status == SUCCESS { plausible_temp(t as f32) } else { None }
    }

    pub fn read(&self) -> Reading {
        Reading { temp: self.temp(), load: None }
    }

    pub fn describe(&self) -> String {
        format!("Temperature comes from Intel IGCL ({}): {:?}\nLoad comes from the Windows kernel\n", self.name, self.temp())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::offset_of;

    // Expected values printed by a C program built with Intel's igcl_api.h.
    #[test]
    fn layouts() {
        assert_eq!((size_of::<InitArgs>(), offset_of!(InitArgs, app_version)), (36, 8));
        assert_eq!(size_of::<DeviceProperties>(), 320);
        assert_eq!((offset_of!(DeviceProperties, device_id), offset_of!(DeviceProperties, device_type), offset_of!(DeviceProperties, name)), (8, 20, 88));
        assert_eq!((size_of::<TempProperties>(), offset_of!(TempProperties, kind)), (24, 8));
    }
}
