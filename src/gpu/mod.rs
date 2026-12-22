//! Temperature and load of the main GPU.
//!
//! The vendor library is preferred for both numbers: it reports the GPU's own
//! sensors and busy counters, which is also what the vendor's app and tools
//! such as Afterburner show. The kernel's figures (what Task Manager shows)
//! are the fallback, and the only load source for Intel.

mod adl;
mod d3dkmt;
mod igcl;
mod library;
mod nvml;

use crate::types::Reading;
use d3dkmt::{Adapter, Engines};
use std::fmt::Write;
use std::time::{Duration, Instant};

/// The device or driver is gone; only reopening everything can help.
#[derive(Debug, PartialEq)]
struct Lost;

const REOPEN_AFTER: Duration = Duration::from_secs(15);
/// After this many reads in a row without any vendor value the library is
/// closed, and opened again `VENDOR_RETRY` later.
const MAX_MISSES: u8 = 5;
const VENDOR_RETRY: Duration = Duration::from_secs(60);

const VENDOR_NVIDIA: u32 = 0x10DE;
const VENDOR_AMD: u32 = 0x1002;
const VENDOR_INTEL: u32 = 0x8086;

enum Vendor {
    Nvidia(nvml::Nvml),
    Amd(adl::Adl),
    Intel(igcl::Igcl),
}

impl Vendor {
    fn open(adapter: &Adapter) -> Option<Self> {
        match adapter.vendor {
            VENDOR_NVIDIA => nvml::Nvml::open(adapter).map(Self::Nvidia),
            VENDOR_AMD => adl::Adl::open(adapter).map(Self::Amd),
            VENDOR_INTEL => igcl::Igcl::open(adapter).map(Self::Intel),
            _ => None,
        }
    }

    fn read(&self) -> Result<Reading, Lost> {
        match self {
            Self::Nvidia(v) => v.read(),
            Self::Amd(v) => Ok(v.read()),
            Self::Intel(v) => Ok(v.read()),
        }
    }

    fn describe(&self) -> String {
        match self {
            Self::Nvidia(v) => v.describe(),
            Self::Amd(v) => v.describe(),
            Self::Intel(v) => v.describe(),
        }
    }
}

/// Lets a laptop's discrete GPU power down. Reading its sensors wakes it or
/// keeps it awake, so they are read only while it works or drives a display.
#[derive(Default)]
struct Parking {
    active_at: Option<Instant>,
    /// When the display state was last looked up, which is slower than the rest.
    checked_at: Option<Instant>,
}

impl Parking {
    /// Load below this percentage counts as idle.
    const IDLE: f32 = 0.1;
    const PARK_AFTER: Duration = Duration::from_secs(5);

    fn may_read(&mut self, load: Option<f32>, now: Instant, drives_display: impl FnOnce() -> bool) -> bool {
        let recent = |t: Option<Instant>| t.is_some_and(|t| now.duration_since(t) < Self::PARK_AFTER);
        if load.is_some_and(|l| l >= Self::IDLE) {
            self.active_at = Some(now);
        } else if !recent(self.active_at) && !recent(self.checked_at) {
            self.checked_at = Some(now);
            if drives_display() {
                self.active_at = Some(now);
            }
        }
        recent(self.active_at)
    }
}

struct Device {
    /// Declared first so the library closes before the adapter handle.
    vendor: Option<Vendor>,
    vendor_tried: bool,
    retry_at: Option<Instant>,
    misses: u8,
    parking: Option<Parking>,
    parked: bool,
    engines: Engines,
    adapter: Adapter,
}

impl Device {
    fn open(adapter: Adapter, hybrid: bool) -> Self {
        let mut device = Self {
            vendor: None,
            vendor_tried: false,
            retry_at: None,
            misses: 0,
            parking: hybrid.then_some(Parking::default()),
            parked: hybrid,
            engines: Engines::new(&adapter),
            adapter,
        };
        // Opening a vendor library wakes the GPU too, so there it waits for the first read.
        if !hybrid {
            device.open_vendor();
        }
        device
    }

    fn open_vendor(&mut self) {
        if !std::mem::replace(&mut self.vendor_tried, true) {
            self.vendor = Vendor::open(&self.adapter);
        }
    }

    fn retry_vendor(&mut self) {
        self.retry_at = None;
        self.vendor_tried = false;
        self.open_vendor();
    }

    fn read(&mut self) -> Result<Reading, Lost> {
        let mut kernel_load = None;
        if let Some(parking) = &mut self.parking {
            kernel_load = self.engines.load(&self.adapter)?;
            self.parked = !parking.may_read(kernel_load, Instant::now(), || self.adapter.drives_display());
            if self.parked {
                return Ok(Reading { temp: None, load: kernel_load });
            }
            self.open_vendor();
        }
        if self.retry_at.is_some_and(|t| Instant::now() >= t) {
            self.retry_vendor();
        }

        let mut reading = Reading::default();
        if let Some(vendor) = &self.vendor {
            reading = vendor.read()?;
            self.misses = if reading == Reading::default() { self.misses + 1 } else { 0 };
            if self.misses >= MAX_MISSES {
                self.vendor = None;
                self.misses = 0;
                self.retry_at = Some(Instant::now() + VENDOR_RETRY);
            }
        }
        if reading.temp.is_none() {
            reading.temp = self.adapter.temp();
        }
        if reading.load.is_some() {
            if self.parking.is_none() {
                self.engines.forget();
            }
        } else if self.parking.is_some() {
            reading.load = kernel_load;
        } else {
            reading.load = self.engines.load(&self.adapter)?;
        }
        Ok(reading)
    }
}

pub struct Gpu {
    /// `None` while there is no usable GPU, e.g. during a driver update.
    device: Option<Device>,
    opened: Instant,
}

impl Gpu {
    pub fn new() -> Self {
        let mut adapters = d3dkmt::enumerate();
        let device = choose(&adapters).map(|i| {
            let hybrid = !adapters[i].integrated && adapters.iter().any(|a| a.usable() && a.integrated);
            Device::open(adapters.swap_remove(i), hybrid)
        });
        Self { device, opened: Instant::now() }
    }

    /// Devices changed: the best GPU may have appeared, returned or gone.
    pub fn recheck(&mut self) {
        let adapters = d3dkmt::enumerate();
        let best = choose(&adapters).map(|i| &adapters[i]);
        match (&mut self.device, best) {
            (Some(device), Some(best)) if device.adapter.same_as(best) => {
                if device.vendor.is_none() && !device.parked {
                    device.retry_vendor();
                }
            }
            _ => *self = Self::new(),
        }
    }

    pub fn sample(&mut self) -> Reading {
        match &mut self.device {
            Some(device) => device.read().unwrap_or_else(|Lost| {
                self.device = None;
                self.opened = Instant::now();
                Reading::default()
            }),
            None => {
                if self.opened.elapsed() >= REOPEN_AFTER {
                    *self = Self::new();
                }
                Reading::default()
            }
        }
    }

    pub fn describe(&self) -> String {
        let mut out = String::new();
        let chosen = self.device.as_ref();
        let adapters = d3dkmt::enumerate();
        let mut engines: Vec<_> = adapters.iter().map(Engines::new).collect();
        for (e, a) in engines.iter_mut().zip(&adapters) {
            _ = e.load(a);
        }
        std::thread::sleep(Duration::from_millis(500));
        for (e, a) in engines.iter_mut().zip(&adapters) {
            let main = chosen.is_some_and(|d| d.adapter.same_as(a));
            _ = writeln!(out, "{} {a}", if main { "[shown]" } else { "[other]" });
            let load = e.load(a).ok().flatten();
            // A discrete GPU that is not in use may be asleep: do not wake it.
            let temp = match chosen {
                Some(d) if main && !d.parked => format!("{:?}", a.temp()),
                _ if a.integrated => format!("{:?}", a.temp()),
                _ => "not read, it could wake the GPU".into(),
            };
            _ = writeln!(out, "    Windows kernel: temperature {temp}, busiest engine {load:?} over 0.5 s, all engines {:.1?}", e.each());
        }
        out += "Choice: a discrete GPU before an integrated one, then the most dedicated memory\n";
        match chosen {
            None => out += "No usable GPU found\n",
            Some(d) => match &d.vendor {
                _ if d.parked => out += "The GPU is idle and drives no display: sensors are not read so that it can sleep; load comes from the Windows kernel\n",
                Some(v) => out += &v.describe(),
                None => out += "No vendor library works for it: temperature and load come from the Windows kernel\n",
            },
        }
        out.replace('\n', "\r\n")
    }
}

fn choose(adapters: &[Adapter]) -> Option<usize> {
    let rank = |a: &Adapter| (!a.integrated, a.vram);
    // max_by_key keeps the last of equals; Windows lists the primary GPU first.
    (0..adapters.len()).rev().filter(|&i| adapters[i].usable()).max_by_key(|&i| rank(&adapters[i]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn adapter(integrated: bool, vram_mb: u64, flags: u32) -> Adapter {
        let mut a = Adapter::default();
        (a.integrated, a.vram, a.flags) = (integrated, vram_mb << 20, flags);
        a
    }

    const HARDWARE: u32 = d3dkmt::RENDER;

    #[test]
    fn discrete_beats_integrated_then_memory_decides() {
        let igpu = || adapter(true, 16384, HARDWARE);
        let small = || adapter(false, 4096, HARDWARE);
        let big = || adapter(false, 8192, HARDWARE);
        assert_eq!(choose(&[igpu(), small(), big()]), Some(2));
        assert_eq!(choose(&[igpu(), small()]), Some(1));
        assert_eq!(choose(&[igpu()]), Some(0));
        assert_eq!(choose(&[big(), big()]), Some(0));
        assert_eq!(choose(&[]), None);
    }

    #[test]
    fn software_and_display_only_adapters_are_ignored() {
        let software = adapter(false, 9999, HARDWARE | d3dkmt::SOFTWARE);
        let display_only = adapter(false, 9999, 0);
        let npu = adapter(false, 9999, HARDWARE | d3dkmt::COMPUTE_ONLY);
        let mut warp = adapter(false, 9999, HARDWARE);
        warp.vendor = d3dkmt::VENDOR_MICROSOFT;
        assert_eq!(choose(&[software, display_only, npu, warp]), None);
    }

    #[test]
    fn parks_only_when_idle_without_a_display() {
        let mut p = Parking::default();
        let t = Instant::now();
        let after = |s| t + Duration::from_secs(s);
        assert!(!p.may_read(None, t, || false), "never woken at start");
        assert!(p.may_read(Some(30.0), after(1), || false));
        assert!(p.may_read(Some(0.0), after(4), || false), "short pauses do not park");
        assert!(!p.may_read(Some(0.0), after(7), || false));
        assert!(!p.may_read(Some(0.0), after(8), || panic!("display state is cached")));
        assert!(p.may_read(Some(0.0), after(60), || true));
        assert!(p.may_read(Some(0.0), after(61), || panic!("display state is cached")));
        assert!(p.may_read(Some(0.0), after(65), || true), "stays readable while it drives a display");
    }

    #[test]
    fn works_on_this_machine() {
        let mut gpu = Gpu::new();
        for _ in 0..2 {
            let r = gpu.sample();
            assert!(r.load.is_none_or(|l| (0.0..=100.0).contains(&l)));
        }
        println!("{:?}\n{}", gpu.sample(), gpu.describe());
    }
}
