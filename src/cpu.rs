//! CPU load from Windows' own time counters, temperature from the processor's
//! registers through PawnIO.

use crate::pawnio::{BusMutex, Module};
use crate::types::{Reading, plausible_temp};
use std::arch::x86_64::__cpuid;
use std::{fmt, io, mem, ptr};
use windows_sys::Win32::Foundation::FILETIME;
use windows_sys::Win32::System::Threading::{
    GetActiveProcessorGroupCount, GetCurrentProcess, GetCurrentThread, GetProcessAffinityMask, GetSystemTimes, SetThreadAffinityMask,
};

const IA32_THERM_STATUS: u64 = 0x19C;
const MSR_TEMPERATURE_TARGET: u64 = 0x1A2;
const IA32_PACKAGE_THERM_STATUS: u64 = 0x1B1;
const ZEN_REPORTED_TEMP_CTRL: u64 = 0x59800;
const PCI_TIMEOUT_MS: u32 = 20;

pub struct Cpu {
    id: CpuId,
    /// The error says why there is no temperature.
    sensor: Result<Sensor, String>,
    prev: Option<Times>,
}

impl Cpu {
    pub fn new() -> Self {
        let id = CpuId::read();
        let sensor = Sensor::open(&id);
        Self { id, sensor, prev: None }
    }

    pub fn sample(&mut self) -> Reading {
        let now = Times::read();
        let prev = mem::replace(&mut self.prev, now);
        Reading {
            temp: self.sensor.as_ref().ok().and_then(|s| s.read().ok()?.celsius()),
            load: prev.zip(now).and_then(|(prev, now)| now.load_since(prev)),
        }
    }

    pub fn describe(&self) -> String {
        let temp = match &self.sensor {
            Err(why) => format!("none: {why}"),
            Ok(sensor) => match sensor.read() {
                Err(e) => format!("none: {} read failed: {e}", sensor.name()),
                Ok(raw) => match raw.celsius() {
                    Some(t) => format!("{t:.1} C\r\nSource: {}\r\nRaw: {raw}", sensor.name()),
                    None => format!("none: the sensor reports no valid value\r\nSource: {}\r\nRaw: {raw}", sensor.name()),
                },
            },
        };
        let groups = unsafe { GetActiveProcessorGroupCount() };
        let load = if groups > 1 { "NtQuerySystemInformationEx" } else { "GetSystemTimes" };
        format!("{}\r\nTemperature: {temp}\r\nLoad source: {load}, {groups} processor group(s)", self.id)
    }
}

// --- Identification

struct CpuId {
    vendor: String,
    name: String,
    family: u32,
    model: u32,
    stepping: u32,
    core_sensor: bool,
    package_sensor: bool,
}

impl CpuId {
    fn read() -> Self {
        let text = |regs: &[u32]| {
            let bytes: Vec<u8> = regs.iter().flat_map(|r| r.to_le_bytes()).take_while(|&b| b != 0).collect();
            String::from_utf8_lossy(&bytes).trim().to_owned()
        };
        let leaf0 = __cpuid(0);
        let (family, model, stepping) = family_model_stepping(__cpuid(1).eax);
        let thermal = if leaf0.eax >= 6 { __cpuid(6).eax } else { 0 };
        let name = if __cpuid(0x8000_0000).eax >= 0x8000_0004 {
            let regs = [0x8000_0002, 0x8000_0003, 0x8000_0004].map(|leaf| {
                let r = __cpuid(leaf);
                [r.eax, r.ebx, r.ecx, r.edx]
            });
            text(regs.as_flattened())
        } else {
            String::new()
        };
        Self {
            vendor: text(&[leaf0.ebx, leaf0.edx, leaf0.ecx]),
            name,
            family,
            model,
            stepping,
            core_sensor: thermal & 1 != 0,
            package_sensor: thermal & (1 << 6) != 0,
        }
    }
}

impl fmt::Display for CpuId {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let Self { vendor, name, family, model, stepping, .. } = self;
        write!(f, "{name}\r\nVendor: {vendor}, family {family:#x}, model {model:#x}, stepping {stepping}")
    }
}

/// Decodes CPUID leaf 1 EAX.
fn family_model_stepping(eax: u32) -> (u32, u32, u32) {
    let base = eax >> 8 & 0xF;
    let family = if base == 0xF { base + (eax >> 20 & 0xFF) } else { base };
    let extended_model = if base == 0xF || base == 6 { eax >> 16 & 0xF } else { 0 };
    (family, extended_model << 4 | eax >> 4 & 0xF, eax & 0xF)
}

// --- Temperature

enum Sensor {
    Intel { module: Module, package: bool },
    Zen { module: Module, pci: BusMutex, offset: f32 },
}

impl Sensor {
    fn open(id: &CpuId) -> Result<Self, String> {
        let load = |blob| Module::load(blob).map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => "the PawnIO driver is not installed".to_owned(),
            io::ErrorKind::PermissionDenied => "access to PawnIO denied, administrator rights are needed".to_owned(),
            _ => format!("PawnIO did not load the module: {e}"),
        });
        match id.vendor.as_str() {
            "GenuineIntel" if id.core_sensor || id.package_sensor => {
                Ok(Self::Intel { module: load(include_bytes!("../modules/IntelMSR.bin"))?, package: id.package_sensor })
            }
            "AuthenticAMD" if (0x17..=0x1A).contains(&id.family) => Ok(Self::Zen {
                module: load(include_bytes!("../modules/AMDFamily17.bin"))?,
                pci: BusMutex::pci().map_err(|e| format!("cannot open the PCI mutex: {e}"))?,
                offset: tctl_offset(id.family, &id.name),
            }),
            _ => Err("this processor has no supported sensor".to_owned()),
        }
    }

    fn name(&self) -> &'static str {
        match self {
            Self::Intel { package: true, .. } => "Intel package sensor, MSR 0x1B1",
            Self::Intel { package: false, .. } => "Intel core sensors, hottest core, MSR 0x19C",
            Self::Zen { .. } => "AMD Tdie, SMN 0x59800",
        }
    }

    fn read(&self) -> io::Result<Raw> {
        let get = |module: &Module, function, register| {
            let mut out = [0];
            module.call(function, &[register], &mut out).map(|()| out[0] as u32)
        };
        match self {
            Self::Intel { module, package } => {
                let msr = |register| get(module, "ioctl_read_msr", register);
                // Not cached: tuning tools can change TjMax while Windows runs.
                let target = msr(MSR_TEMPERATURE_TARGET)?;
                let status = if *package { msr(IA32_PACKAGE_THERM_STATUS)? } else { hottest_core(|| msr(IA32_THERM_STATUS))? };
                Ok(Raw::Intel { status, target })
            }
            Self::Zen { module, pci, offset } => {
                let reg = pci
                    .with(PCI_TIMEOUT_MS, || get(module, "ioctl_read_smn", ZEN_REPORTED_TEMP_CTRL))
                    .ok_or(io::ErrorKind::TimedOut)??;
                Ok(Raw::Zen { reg, offset: *offset })
            }
        }
    }
}

/// Runs `read` on each core, because IA32_THERM_STATUS is per core, and returns
/// the valid status closest to TjMax. Only CPUs before Sandy Bridge need this.
fn hottest_core(read: impl Fn() -> io::Result<u32>) -> io::Result<u32> {
    unsafe {
        let thread = GetCurrentThread();
        let (mut allowed, mut system) = (0, 0);
        if GetProcessAffinityMask(GetCurrentProcess(), &mut allowed, &mut system) == 0 {
            return Err(io::Error::last_os_error());
        }
        let hottest = (0..usize::BITS)
            .map(|i| 1usize << i)
            .filter(|bit| allowed & bit != 0 && SetThreadAffinityMask(thread, *bit) != 0)
            .filter_map(|_| read().ok())
            .filter(|&status| intel_readout(status).is_some())
            .min_by_key(|&status| intel_readout(status));
        SetThreadAffinityMask(thread, allowed);
        hottest.ok_or_else(|| io::Error::other("no core reports a valid value"))
    }
}

/// Register values of one reading, kept raw for the diagnostics.
enum Raw {
    Intel { status: u32, target: u32 },
    Zen { reg: u32, offset: f32 },
}

impl Raw {
    fn celsius(&self) -> Option<f32> {
        match *self {
            Self::Intel { status, target } => intel_temp(status, target),
            Self::Zen { reg, offset } => zen_tctl(reg).map(|tctl| tctl - offset),
        }
        .and_then(plausible_temp)
    }
}

impl fmt::Display for Raw {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Intel { status, target } => write!(f, "status {status:#010x}, temperature target (0x1A2) {target:#010x}"),
            Self::Zen { reg, offset } => write!(f, "{reg:#010x}, Tctl offset {offset}"),
        }
    }
}

/// Degrees below TjMax, if the "reading valid" bit is set. The SDM documents
/// bits 22:16; Tiger Lake and later also use bit 23, which is 0 on older CPUs.
fn intel_readout(status: u32) -> Option<u32> {
    (status & 1 << 31 != 0).then_some(status >> 16 & 0xFF)
}

fn intel_temp(status: u32, target: u32) -> Option<f32> {
    let tj_max = target >> 16 & 0xFF;
    let below = intel_readout(status)?;
    (tj_max != 0).then_some(tj_max as f32 - below as f32)
}

/// Bits 31:21 count 0.125 C steps. The scale starts at -49 C instead of 0 when
/// CurTempRangeSel (bit 19) is set or CurTempTjSel (bits 17:16) is 3.
fn zen_tctl(reg: u32) -> Option<f32> {
    // What a failed SMN or PCI read returns.
    if reg == 0 || reg == u32::MAX {
        return None;
    }
    let shifted = reg & 1 << 19 != 0 || reg >> 16 & 3 == 3;
    Some((reg >> 21) as f32 * 0.125 - if shifted { 49.0 } else { 0.0 })
}

/// How far Tctl is above the real die temperature. AMD raised it on these
/// models, PRO variants included, to unify fan curves.
fn tctl_offset(family: u32, name: &str) -> f32 {
    const OFFSETS: [(&str, f32); 6] =
        [("1600X", 20.0), ("1700X", 20.0), ("1800X", 20.0), ("2700X", 10.0), ("Threadripper 19", 27.0), ("Threadripper 29", 27.0)];
    OFFSETS.iter().find(|(id, _)| family == 0x17 && name.contains(id)).map_or(0.0, |&(_, offset)| offset)
}

// --- Load

/// Time since boot summed over all logical processors, in 100 ns units.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Times {
    idle: u64,
    /// Kernel (which includes idle) plus user time.
    total: u64,
}

impl Times {
    fn read() -> Option<Self> {
        // GetSystemTimes covers only the calling thread's processor group,
        // and a group holds at most 64 logical processors.
        match unsafe { GetActiveProcessorGroupCount() } {
            0 | 1 => Self::one_group(),
            groups => Self::all_groups(groups),
        }
    }

    fn one_group() -> Option<Self> {
        let [mut idle, mut kernel, mut user] = [FILETIME::default(); 3];
        let ticks = |t: FILETIME| u64::from(t.dwHighDateTime) << 32 | u64::from(t.dwLowDateTime);
        (unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } != 0)
            .then(|| Self { idle: ticks(idle), total: ticks(kernel) + ticks(user) })
    }

    fn all_groups(groups: u16) -> Option<Self> {
        let mut sum = Self::default();
        for group in 0..groups {
            let mut cpus = [ProcessorTimes::default(); 64];
            let mut bytes = 0;
            let status = unsafe {
                NtQuerySystemInformationEx(
                    SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION,
                    ptr::from_ref(&group).cast(),
                    size_of::<u16>() as u32,
                    cpus.as_mut_ptr().cast(),
                    size_of_val(&cpus) as u32,
                    &mut bytes,
                )
            };
            if status < 0 {
                return None;
            }
            sum.add(&cpus[..bytes as usize / size_of::<ProcessorTimes>()]);
        }
        Some(sum)
    }

    fn add(&mut self, cpus: &[ProcessorTimes]) {
        for cpu in cpus {
            self.idle += cpu.idle;
            self.total += cpu.kernel + cpu.user;
        }
    }

    fn load_since(self, prev: Self) -> Option<f32> {
        let idle = self.idle.checked_sub(prev.idle)?;
        let total = self.total.checked_sub(prev.total)?;
        (total > 0).then(|| (100.0 * (1.0 - idle as f64 / total as f64)).clamp(0.0, 100.0) as f32)
    }
}

const SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION: i32 = 8;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ProcessorTimes {
    idle: u64,
    /// Includes idle.
    kernel: u64,
    user: u64,
    dpc: u64,
    interrupt: u64,
    interrupts: u32,
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtQuerySystemInformationEx(
        class: i32,
        input: *const core::ffi::c_void,
        input_len: u32,
        output: *mut core::ffi::c_void,
        output_len: u32,
        returned: *mut u32,
    ) -> i32;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpuid_signatures() {
        assert_eq!(family_model_stepping(0x000B_0671), (0x6, 0xB7, 1)); // i9-13900K
        assert_eq!(family_model_stepping(0x0087_0F10), (0x17, 0x71, 0)); // Ryzen 3000
        assert_eq!(family_model_stepping(0x00B4_0F40), (0x1A, 0x44, 0)); // Ryzen 9000
        assert_eq!(family_model_stepping(0x0000_0480), (0x4, 0x8, 0)); // extended fields unused
    }

    #[test]
    fn intel_registers() {
        assert_eq!(intel_temp(0x8840_0000, 0x0064_0000), Some(36.0)); // 64 below 100
        assert_eq!(intel_temp(0x8800_0003, 0x0064_0000), Some(100.0)); // throttling at TjMax
        assert_eq!(intel_temp(0x8840_0000, 0x0A64_0000), Some(36.0)); // the TCC offset does not move the scale
        assert_eq!(intel_temp(0x0840_0000, 0x0064_0000), None); // reading not valid
        assert_eq!(intel_temp(0x8840_0000, 0), None); // TjMax unknown
        // An 8-bit readout must not wrap into a believable temperature.
        assert_eq!(Raw::Intel { status: 0x8881_0000, target: 0x0064_0000 }.celsius(), None);
    }

    #[test]
    fn zen_registers() {
        assert_eq!(zen_tctl(400 << 21), Some(50.0));
        assert_eq!(zen_tctl(401 << 21), Some(50.125));
        assert_eq!(zen_tctl(792 << 21 | 1 << 19), Some(50.0)); // CurTempRangeSel
        assert_eq!(zen_tctl(792 << 21 | 3 << 16), Some(50.0)); // CurTempTjSel
        assert_eq!(zen_tctl(400 << 21 | 2 << 16), Some(50.0));
        assert_eq!(zen_tctl(0), None);
        assert_eq!(zen_tctl(u32::MAX), None);
        assert_eq!(Raw::Zen { reg: 560 << 21, offset: 20.0 }.celsius(), Some(50.0));
    }

    #[test]
    fn tctl_offsets() {
        assert_eq!(tctl_offset(0x17, "AMD Ryzen 7 1700X Eight-Core Processor"), 20.0);
        assert_eq!(tctl_offset(0x17, "AMD Ryzen 7 PRO 2700X Eight-Core Processor"), 10.0);
        assert_eq!(tctl_offset(0x17, "AMD Ryzen Threadripper 2990WX 32-Core Processor"), 27.0);
        assert_eq!(tctl_offset(0x17, "AMD Ryzen 7 1700 Eight-Core Processor"), 0.0);
        assert_eq!(tctl_offset(0x17, "AMD Ryzen Threadripper 3970X 32-Core Processor"), 0.0);
        assert_eq!(tctl_offset(0x19, "AMD Ryzen 7 5800X 8-Core Processor"), 0.0);
    }

    #[test]
    fn load_from_times() {
        let prev = Times { idle: 1000, total: 2000 };
        let load = |idle, total| Times { idle, total }.load_since(prev);
        assert_eq!(load(1750, 3000), Some(25.0));
        assert_eq!(load(2000, 3000), Some(0.0));
        assert_eq!(load(1000, 3000), Some(100.0));
        assert_eq!(load(2001, 3000), Some(0.0)); // idle can run ahead by a tick
        assert_eq!(load(1000, 2000), None); // no time passed
        assert_eq!(load(900, 3000), None); // counters went back
    }

    /// The per-processor counters must add up to what GetSystemTimes reports.
    #[test]
    fn time_sources_agree() {
        #[link(name = "ntdll")]
        unsafe extern "system" {
            fn NtQuerySystemInformation(class: i32, output: *mut core::ffi::c_void, len: u32, returned: *mut u32) -> i32;
        }
        let within = |a: Times, b: Times, c: Times| {
            assert!(a.total <= b.total && b.total <= c.total, "{a:?} {b:?} {c:?}");
            assert!(a.idle <= b.idle && b.idle <= c.idle, "{a:?} {b:?} {c:?}");
        };
        let mut cpus = [ProcessorTimes::default(); 64];
        let mut bytes = 0;
        let before = Times::one_group().unwrap();
        let status = unsafe {
            NtQuerySystemInformation(
                SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION,
                cpus.as_mut_ptr().cast(),
                size_of_val(&cpus) as u32,
                &mut bytes,
            )
        };
        let grouped = Times::all_groups(1);
        let after = Times::one_group().unwrap();
        assert_eq!((status, bytes as usize % size_of::<ProcessorTimes>()), (0, 0));
        let mut sum = Times::default();
        sum.add(&cpus[..bytes as usize / size_of::<ProcessorTimes>()]);
        within(before, sum, after);
        // Wine does not implement the per-group query.
        match grouped {
            Some(grouped) => within(before, grouped, after),
            None => println!("per-group query not available, not tested"),
        }
    }

    #[test]
    fn hottest_core_wins() {
        let next = std::cell::Cell::new(0);
        let status = hottest_core(|| {
            next.set(next.get() + 1);
            Ok(if next.get() == 1 { 0x8830_0000 } else { 0x0810_0000 })
        });
        assert_eq!(status.unwrap(), 0x8830_0000); // the others are cooler or not valid
        assert!(hottest_core(|| Ok(0)).is_err());
    }

    #[test]
    fn live_load() {
        let mut cpu = Cpu::new();
        assert_eq!(cpu.sample().load, None);
        std::thread::sleep(std::time::Duration::from_millis(300));
        let reading = cpu.sample();
        println!("{reading:?}\n{}", cpu.describe());
        assert!(reading.load.is_some_and(|l| (0.0..=100.0).contains(&l)));
    }
}
