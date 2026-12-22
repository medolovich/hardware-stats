//! NVIDIA Management Library. Layouts and constants are from NVIDIA's nvml.h.

use super::d3dkmt::Adapter;
use super::library::{Library, text};
use super::{Lost, VENDOR_NVIDIA};
use crate::types::{Reading, plausible_temp};
use std::ffi::c_void;
use std::ptr::null_mut;

type Handle = *mut c_void;

const SUCCESS: i32 = 0;
const ERROR_UNINITIALIZED: i32 = 1;
const ERROR_DRIVER_NOT_LOADED: i32 = 9;
const ERROR_GPU_IS_LOST: i32 = 15;
const ERROR_RESET_REQUIRED: i32 = 16;

const TEMPERATURE_GPU: i32 = 0;
const FI_DEV_GPU_TEMP: u32 = 308;
const VALUE_TYPE_DOUBLE: i32 = 0;

#[repr(C)]
#[derive(Default)]
struct PciInfo {
    bus_id_legacy: [u8; 16],
    domain: u32,
    bus: u32,
    device: u32,
    /// Device id in the high half, vendor id in the low half.
    pci_device_id: u32,
    pci_subsystem_id: u32,
    bus_id: [u8; 32],
}

#[repr(C)]
#[derive(Default)]
struct Utilization {
    gpu: u32,
    memory: u32,
}

#[repr(C)]
#[derive(Default)]
struct FieldValue {
    field_id: u32,
    scope_id: u32,
    timestamp: i64,
    latency_usec: i64,
    value_type: i32,
    result: i32,
    /// A union in C; only its `double` is used here.
    value: f64,
}

pub struct Nvml {
    device: Handle,
    /// The driver offers the temperature with fractions of a degree.
    precise: bool,
    temperature: Option<unsafe extern "C" fn(Handle, i32, *mut u32) -> i32>,
    utilization: Option<unsafe extern "C" fn(Handle, *mut Utilization) -> i32>,
    field_values: Option<unsafe extern "C" fn(Handle, i32, *mut FieldValue) -> i32>,
    session: Session,
}

/// An initialized library.
struct Session {
    shutdown: unsafe extern "C" fn() -> i32,
    lib: Library,
}

impl Drop for Session {
    fn drop(&mut self) {
        unsafe { (self.shutdown)() };
    }
}

impl Session {
    fn open() -> Option<Self> {
        let lib = Library::system("nvml.dll").or_else(|| Library::program_files(r"NVIDIA Corporation\NVSMI\nvml.dll"))?;
        unsafe {
            let init: unsafe extern "C" fn() -> i32 = lib.get(c"nvmlInit_v2")?;
            let shutdown = lib.get(c"nvmlShutdown")?;
            (init() == SUCCESS).then_some(Self { shutdown, lib })
        }
    }

    fn find(&self, adapter: &Adapter) -> Option<Handle> {
        let mut same_model = Vec::new();
        unsafe {
            let count: unsafe extern "C" fn(*mut u32) -> i32 = self.lib.get(c"nvmlDeviceGetCount_v2")?;
            let by_index: unsafe extern "C" fn(u32, *mut Handle) -> i32 = self.lib.get(c"nvmlDeviceGetHandleByIndex_v2")?;
            let pci_info: unsafe extern "C" fn(Handle, *mut PciInfo) -> i32 = self.lib.get(c"nvmlDeviceGetPciInfo_v3")?;
            let mut n = 0;
            if count(&mut n) != SUCCESS {
                return None;
            }
            for i in 0..n {
                let (mut device, mut pci) = (null_mut(), PciInfo::default());
                if by_index(i, &mut device) != SUCCESS || pci_info(device, &mut pci) != SUCCESS {
                    continue;
                }
                if adapter.pci == Some((pci.bus, pci.device)) {
                    return Some(device);
                }
                if pci.pci_device_id == adapter.device << 16 | VENDOR_NVIDIA {
                    same_model.push(device);
                }
            }
        }
        // Windows and NVML may number buses differently; one candidate is still unambiguous.
        match same_model[..] {
            [device] => Some(device),
            _ => None,
        }
    }
}

impl Nvml {
    pub fn open(adapter: &Adapter) -> Option<Self> {
        let session = Session::open()?;
        let device = session.find(adapter)?;
        let mut nvml = unsafe {
            Self {
                device,
                precise: false,
                temperature: session.lib.get(c"nvmlDeviceGetTemperature"),
                utilization: session.lib.get(c"nvmlDeviceGetUtilizationRates"),
                field_values: session.lib.get(c"nvmlDeviceGetFieldValues"),
                session,
            }
        };
        let precise = nvml.precise_temp();
        let whole = nvml.whole_temp().ok().flatten();
        nvml.precise = match (precise, whole) {
            (Some(p), Some(w)) => (p - w).abs() <= 2.0,
            (p, _) => p.is_some(),
        };
        (nvml.read() != Ok(Reading::default())).then_some(nvml)
    }

    pub fn read(&self) -> Result<Reading, Lost> {
        let precise = if self.precise { self.precise_temp() } else { None };
        let temp = match precise {
            Some(t) => Some(t),
            None => self.whole_temp()?,
        };
        Ok(Reading { temp, load: self.utilization()?.map(|u| u.gpu.min(100) as f32) })
    }

    fn whole_temp(&self) -> Result<Option<f32>, Lost> {
        let Some(get) = self.temperature else { return Ok(None) };
        let mut t = 0;
        let ok = check(unsafe { get(self.device, TEMPERATURE_GPU, &mut t) })?;
        Ok(if ok { plausible_temp(t as f32) } else { None })
    }

    fn precise_temp(&self) -> Option<f32> {
        let mut v = FieldValue { field_id: FI_DEV_GPU_TEMP, value_type: -1, result: -1, ..FieldValue::default() };
        let status = unsafe { self.field_values?(self.device, 1, &mut v) };
        ((status, v.result, v.value_type) == (SUCCESS, SUCCESS, VALUE_TYPE_DOUBLE)).then(|| plausible_temp(v.value as f32))?
    }

    fn utilization(&self) -> Result<Option<Utilization>, Lost> {
        let Some(get) = self.utilization else { return Ok(None) };
        let mut u = Utilization::default();
        Ok(check(unsafe { get(self.device, &mut u) })?.then_some(u))
    }

    pub fn describe(&self) -> String {
        let mut name = [0u8; 96];
        unsafe {
            if let Some(get) = self.session.lib.get::<unsafe extern "C" fn(Handle, *mut u8, u32) -> i32>(c"nvmlDeviceGetName") {
                get(self.device, name.as_mut_ptr(), name.len() as u32);
            }
        }
        let u = self.utilization().ok().flatten();
        format!(
            "Temperature and load come from NVIDIA NVML: {}\n    temperature: fine {:?}, whole degrees {:?}, using {}\n    load: GPU {:?} %, memory bus {:?} %\n",
            text(&name),
            self.precise_temp(),
            self.whole_temp().ok().flatten(),
            if self.precise { "fine" } else { "whole degrees" },
            u.as_ref().map(|u| u.gpu),
            u.as_ref().map(|u| u.memory),
        )
    }
}

/// Whether the call gave a value.
fn check(status: i32) -> Result<bool, Lost> {
    match status {
        ERROR_UNINITIALIZED | ERROR_DRIVER_NOT_LOADED | ERROR_GPU_IS_LOST | ERROR_RESET_REQUIRED => Err(Lost),
        s => Ok(s == SUCCESS),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::offset_of;

    // Expected values printed by a C program built with NVIDIA's nvml.h.
    #[test]
    fn layouts() {
        assert_eq!((size_of::<PciInfo>(), offset_of!(PciInfo, pci_device_id)), (68, 28));
        assert_eq!(size_of::<Utilization>(), 8);
        assert_eq!((size_of::<FieldValue>(), offset_of!(FieldValue, value_type), offset_of!(FieldValue, value)), (40, 24, 32));
    }

    #[test]
    fn a_lost_gpu_differs_from_an_unsupported_query() {
        assert_eq!(check(0), Ok(true));
        assert_eq!(check(3), Ok(false));
        assert_eq!(check(15), Err(Lost));
    }
}
