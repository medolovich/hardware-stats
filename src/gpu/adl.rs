//! AMD Display Library. Layouts and constants are from AMD's ADL SDK headers.

use super::d3dkmt::Adapter;
use super::library::{Library, text};
use crate::types::{Reading, plausible_temp};
use std::ffi::c_void;
use std::fmt::Write;
use std::ptr::null_mut;

type Context = *mut c_void;

const ADL_OK: i32 = 0;
const MAX_PATH: usize = 256;

// ADLSensorType
const TEMPERATURE_EDGE: usize = 8;
const TEMPERATURE_MEM: usize = 9;
const INFO_ACTIVITY_GFX: usize = 19;
const TEMPERATURE_HOTSPOT: usize = 27;
const TEMPERATURE_GFX: usize = 28;
const TEMPERATURE_SOC: usize = 29;

/// The usual "GPU temperature" first; some APUs have only the later ones.
/// The hot spot is left out: it is a different, much higher figure.
const CORE_TEMPERATURES: [usize; 3] = [TEMPERATURE_EDGE, TEMPERATURE_GFX, TEMPERATURE_SOC];

const ODN_TEMPERATURE_EDGE: i32 = 1;

#[repr(C)]
#[derive(Clone)]
struct AdapterInfo {
    size: i32,
    adapter_index: i32,
    udid: [u8; MAX_PATH],
    bus: i32,
    device: i32,
    function: i32,
    vendor_id: i32,
    adapter_name: [u8; MAX_PATH],
    display_name: [u8; MAX_PATH],
    present: i32,
    exist: i32,
    driver_path: [u8; MAX_PATH],
    driver_path_ext: [u8; MAX_PATH],
    pnp_string: [u8; MAX_PATH],
    os_display_index: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Sensor {
    supported: i32,
    value: i32,
}

#[repr(C)]
struct PmLog {
    size: i32,
    sensors: [Sensor; 256],
}

impl PmLog {
    fn get(&self, sensor: usize) -> Option<f32> {
        let s = self.sensors[sensor];
        (s.supported != 0).then_some(s.value as f32)
    }

    fn temp(&self, sensor: usize) -> Option<f32> {
        self.get(sensor).and_then(plausible_temp)
    }
}

/// ADLPMActivity
#[repr(C)]
#[derive(Default)]
struct Activity {
    size: i32,
    engine_clock: i32,
    memory_clock: i32,
    vddc: i32,
    activity_percent: i32,
    performance_level: i32,
    bus_speed: i32,
    bus_lanes: i32,
    max_bus_lanes: i32,
    reserved: i32,
}

/// ADLTemperature
#[repr(C)]
#[derive(Default)]
struct Temperature {
    size: i32,
    millidegrees: i32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum TempSource {
    PmLog(usize),
    OverdriveN,
    Overdrive5,
    Missing,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum LoadSource {
    PmLog,
    Overdrive5,
    Missing,
}

pub struct Adl {
    index: i32,
    name: String,
    temp: TempSource,
    load: LoadSource,
    pmlog: Option<unsafe extern "C" fn(Context, i32, *mut PmLog) -> i32>,
    odn_temperature: Option<unsafe extern "C" fn(Context, i32, i32, *mut i32) -> i32>,
    od5_temperature: Option<unsafe extern "C" fn(Context, i32, i32, *mut Temperature) -> i32>,
    od5_activity: Option<unsafe extern "C" fn(Context, i32, *mut Activity) -> i32>,
    session: Session,
}

struct Session {
    context: Context,
    destroy: unsafe extern "C" fn(Context) -> i32,
    lib: Library,
}

impl Drop for Session {
    fn drop(&mut self) {
        unsafe { (self.destroy)(self.context) };
    }
}

unsafe extern "C" {
    fn malloc(size: usize) -> *mut c_void;
}

unsafe extern "system" fn allocate(size: i32) -> *mut c_void {
    unsafe { malloc(size.max(0) as usize) }
}

impl Session {
    fn open() -> Option<Self> {
        let lib = Library::system("atiadlxx.dll")?;
        unsafe {
            type Allocate = unsafe extern "system" fn(i32) -> *mut c_void;
            let create: unsafe extern "C" fn(Allocate, i32, *mut Context) -> i32 = lib.get(c"ADL2_Main_Control_Create")?;
            let destroy = lib.get(c"ADL2_Main_Control_Destroy")?;
            let mut context = null_mut();
            (create(allocate, 1, &mut context) == ADL_OK).then_some(Self { context, destroy, lib })
        }
    }

    fn adapters(&self) -> Option<Vec<AdapterInfo>> {
        unsafe {
            let count: unsafe extern "C" fn(Context, *mut i32) -> i32 = self.lib.get(c"ADL2_Adapter_NumberOfAdapters_Get")?;
            let info: unsafe extern "C" fn(Context, *mut AdapterInfo, i32) -> i32 = self.lib.get(c"ADL2_Adapter_AdapterInfo_Get")?;
            let mut n = 0;
            if count(self.context, &mut n) != ADL_OK || n <= 0 {
                return None;
            }
            let mut list = vec![std::mem::zeroed::<AdapterInfo>(); n as usize];
            let bytes = size_of_val(&list[..]) as i32;
            (info(self.context, list.as_mut_ptr(), bytes) == ADL_OK).then_some(list)
        }
    }
}

impl Adl {
    pub fn open(adapter: &Adapter) -> Option<Self> {
        let session = Session::open()?;
        let (bus, device) = adapter.pci?;
        let mut adl = unsafe {
            Self {
                index: 0,
                name: String::new(),
                temp: TempSource::Missing,
                load: LoadSource::Missing,
                pmlog: session.lib.get(c"ADL2_New_QueryPMLogData_Get"),
                odn_temperature: session.lib.get(c"ADL2_OverdriveN_Temperature_Get"),
                od5_temperature: session.lib.get(c"ADL2_Overdrive5_Temperature_Get"),
                od5_activity: session.lib.get(c"ADL2_Overdrive5_CurrentActivity_Get"),
                session,
            }
        };
        // ADL lists a GPU once per display output, and not every entry has sensors.
        for info in adl.session.adapters()? {
            if (info.bus as u32, info.device as u32) == (bus, device) {
                adl.index = info.adapter_index;
                adl.probe();
                if adl.temp != TempSource::Missing || adl.load != LoadSource::Missing {
                    adl.name = text(&info.adapter_name);
                    return Some(adl);
                }
            }
        }
        None
    }

    fn probe(&mut self) {
        let log = self.pmlog();
        let log = log.as_ref();
        self.temp = if let Some(&s) = log.and_then(|l| CORE_TEMPERATURES.iter().find(|&&s| l.temp(s).is_some())) {
            TempSource::PmLog(s)
        } else if self.overdrive_n_temp().is_some() {
            TempSource::OverdriveN
        } else if self.overdrive5_temp().is_some() {
            TempSource::Overdrive5
        } else {
            TempSource::Missing
        };
        self.load = if log.is_some_and(|l| l.get(INFO_ACTIVITY_GFX).is_some()) {
            LoadSource::PmLog
        } else if self.overdrive5_load().is_some() {
            LoadSource::Overdrive5
        } else {
            LoadSource::Missing
        };
    }

    pub fn read(&self) -> Reading {
        let uses_log = matches!(self.temp, TempSource::PmLog(_)) || self.load == LoadSource::PmLog;
        let log = if uses_log { self.pmlog() } else { None };
        let log = log.as_ref();
        Reading {
            temp: match self.temp {
                TempSource::PmLog(s) => log.and_then(|l| l.temp(s)),
                TempSource::OverdriveN => self.overdrive_n_temp(),
                TempSource::Overdrive5 => self.overdrive5_temp(),
                TempSource::Missing => None,
            },
            load: match self.load {
                LoadSource::PmLog => log.and_then(|l| l.get(INFO_ACTIVITY_GFX)).and_then(percent),
                LoadSource::Overdrive5 => self.overdrive5_load(),
                LoadSource::Missing => None,
            },
        }
    }

    fn pmlog(&self) -> Option<PmLog> {
        unsafe {
            let mut log: PmLog = std::mem::zeroed();
            log.size = size_of::<PmLog>() as i32;
            (self.pmlog?(self.session.context, self.index, &mut log) == ADL_OK).then_some(log)
        }
    }

    fn overdrive_n_temp(&self) -> Option<f32> {
        let mut t = 0;
        let status = unsafe { self.odn_temperature?(self.session.context, self.index, ODN_TEMPERATURE_EDGE, &mut t) };
        if status == ADL_OK { plausible_temp(t as f32 / 1000.0) } else { None }
    }

    fn overdrive5_temp(&self) -> Option<f32> {
        let mut t = Temperature { size: size_of::<Temperature>() as i32, ..Default::default() };
        let status = unsafe { self.od5_temperature?(self.session.context, self.index, 0, &mut t) };
        if status == ADL_OK { plausible_temp(t.millidegrees as f32 / 1000.0) } else { None }
    }

    fn overdrive5_load(&self) -> Option<f32> {
        let mut a = Activity { size: size_of::<Activity>() as i32, ..Default::default() };
        let status = unsafe { self.od5_activity?(self.session.context, self.index, &mut a) };
        if status == ADL_OK { percent(a.activity_percent as f32) } else { None }
    }

    pub fn describe(&self) -> String {
        let mut out = format!("AMD ADL: {}\n    temperature comes from {:?}, load from {:?}\n", self.name, self.temp, self.load);
        if let Some(log) = self.pmlog() {
            for (name, sensor) in [
                ("edge temperature", TEMPERATURE_EDGE),
                ("graphics temperature", TEMPERATURE_GFX),
                ("SoC temperature", TEMPERATURE_SOC),
                ("hot spot temperature", TEMPERATURE_HOTSPOT),
                ("memory temperature", TEMPERATURE_MEM),
                ("graphics load", INFO_ACTIVITY_GFX),
            ] {
                _ = writeln!(out, "    PMLog {name}: {:?}", log.get(sensor));
            }
        }
        _ = writeln!(out, "    OverdriveN temperature: {:?}", self.overdrive_n_temp());
        _ = writeln!(out, "    Overdrive5 temperature: {:?}, load: {:?}", self.overdrive5_temp(), self.overdrive5_load());
        out
    }
}

fn percent(p: f32) -> Option<f32> {
    (0.0..=100.0).contains(&p).then_some(p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::offset_of;

    // Expected values printed by a C program built with AMD's adl_structures.h.
    #[test]
    fn layouts() {
        assert_eq!(size_of::<AdapterInfo>(), 1572);
        assert_eq!((offset_of!(AdapterInfo, bus), offset_of!(AdapterInfo, adapter_name), offset_of!(AdapterInfo, present)), (264, 280, 792));
        assert_eq!(size_of::<PmLog>(), 2052);
        assert_eq!((size_of::<Activity>(), offset_of!(Activity, activity_percent)), (40, 16));
        assert_eq!(size_of::<Temperature>(), 8);
    }

    #[test]
    fn unsupported_or_dead_sensors_give_nothing() {
        let mut log = PmLog { size: 0, sensors: [Sensor { supported: 0, value: 55 }; 256] };
        assert_eq!(log.temp(TEMPERATURE_EDGE), None);
        log.sensors[TEMPERATURE_EDGE] = Sensor { supported: 1, value: 0 };
        assert_eq!(log.temp(TEMPERATURE_EDGE), None);
        log.sensors[TEMPERATURE_EDGE].value = 61;
        assert_eq!(log.temp(TEMPERATURE_EDGE), Some(61.0));
        assert_eq!((percent(0.0), percent(100.0), percent(65535.0)), (Some(0.0), Some(100.0), None));
    }
}
