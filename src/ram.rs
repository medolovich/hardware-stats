//! RAM load, and the hottest DIMM's temperature read over SMBus.
//!
//! The bus also carries the modules' SPD EEPROMs, where a stray write can brick
//! a DIMM. So everything here goes through `Smbus`, which can only read, and
//! only at the addresses in `HUBS` and `JC42S`. In particular a DDR5 hub's
//! register page is never changed: a hub left on the wrong page is just missing.

use crate::pawnio::{BusMutex, Module};
use crate::types::{Reading, plausible_temp};
use std::fmt::Write;
use std::ops::RangeInclusive;
use std::time::{Duration, Instant};
use std::{io, mem};
use windows_sys::Win32::Foundation::{ERROR_BUSY, ERROR_IO_DEVICE, ERROR_RETRY, ERROR_SEM_TIMEOUT};
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

/// DDR5 SPD5118 hubs.
const HUBS: RangeInclusive<u8> = 0x50..=0x57;
/// DDR4 JC42.4 sensors.
const JC42S: RangeInclusive<u8> = 0x18..=0x1F;

/// DIMMs heat up over tens of seconds, and each read makes the driver spin for
/// about half a millisecond, so a good value is kept for this long. A failed
/// read clears it at once.
const PERIOD: Duration = Duration::from_secs(5);
const LOCK_MS: u32 = 20;
/// Failed scans are retried; one that completes is final.
const SCAN_ATTEMPTS: u8 = 3;

pub struct Ram {
    /// None while DIMM temperatures are off.
    dimms: Option<io::Result<Dimms<Smbus>>>,
}

impl Ram {
    pub fn new() -> Self {
        Self { dimms: None }
    }

    /// Starts or stops DIMM temperature reads over SMBus (off at start).
    pub fn set_dimm_temps(&mut self, on: bool) {
        if on != self.dimms.is_some() {
            self.dimms = on.then(|| Ok(Dimms::new(Smbus::open()?, BusMutex::smbus()?)));
        }
    }

    pub fn sample(&mut self) -> Reading {
        let temp = match &mut self.dimms {
            Some(Ok(d)) => d.sample(Instant::now()),
            _ => None,
        };
        Reading { temp, load: memory().map(|(used, total)| load(used, total)) }
    }

    /// Plain text for the diagnostics file.
    pub fn describe(&self) -> String {
        let mut s = match memory() {
            Some((used, total)) => format!("Memory in use: {} of {} MiB (GlobalMemoryStatusEx)\r\n", used >> 20, total >> 20),
            None => "Memory in use: GlobalMemoryStatusEx failed\r\n".into(),
        };
        match &self.dimms {
            None => s += "DIMM temperatures: off",
            Some(Err(e)) => _ = write!(s, "DIMM temperatures: unavailable: {e}"),
            Some(Ok(d)) => _ = write!(s, "DIMM temperatures over SMBus: {}\r\n{}", d.bus.name, d.describe()),
        }
        s
    }
}

/// Used and total physical bytes, counted the way Task Manager does.
fn memory() -> Option<(u64, u64)> {
    let mut m = MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..unsafe { mem::zeroed() } };
    let ok = unsafe { GlobalMemoryStatusEx(&mut m) } != 0 && m.ullTotalPhys != 0;
    ok.then(|| (m.ullTotalPhys.saturating_sub(m.ullAvailPhys), m.ullTotalPhys))
}

/// `dwMemoryLoad` is truncated to a whole percent; this is not.
fn load(used: u64, total: u64) -> f32 {
    (used as f64 * 100.0 / total as f64) as f32
}

trait Bus {
    /// Fails unless the bus is routed to the DIMMs.
    fn ready(&self) -> io::Result<()>;
    fn byte(&self, addr: u8, reg: u8) -> io::Result<u8>;
    /// Registers `reg` (low byte) and `reg + 1` (high byte), in one transaction.
    fn word(&self, addr: u8, reg: u8) -> io::Result<u16>;
}

struct Smbus {
    module: Module,
    piix4: bool,
    name: String,
}

impl Smbus {
    fn open() -> io::Result<Self> {
        // Each module refuses to load on the other vendor's chipset.
        let (module, piix4) = match Module::load(include_bytes!("../modules/SmbusI801.bin")) {
            Ok(m) => (m, false),
            // The driver itself is missing or off limits.
            Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied) => return Err(e),
            Err(intel) => match Module::load(include_bytes!("../modules/SmbusPIIX4.bin")) {
                Ok(m) => (m, true),
                Err(amd) => return Err(io::Error::other(format!("no supported controller (Intel i801: {intel}; AMD PIIX4: {amd})"))),
            },
        };
        let mut id = [0; 3];
        let ids = match module.call("ioctl_identity", &[], &mut id) {
            Ok(()) => format!("PCI {:04x}:{:04x}, I/O base {:#x}", id[2] as u16, (id[2] >> 16) as u16, id[1]),
            Err(e) => format!("identity unknown: {e}"),
        };
        Ok(Self { module, piix4, name: format!("{}, {ids}", if piix4 { "AMD PIIX4" } else { "Intel i801" }) })
    }

    /// The only transfer in the program.
    fn read(&self, addr: u8, reg: u8, protocol: u64) -> io::Result<u64> {
        const READ: u64 = 1;
        if !HUBS.contains(&addr) && !JC42S.contains(&addr) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut out = [0];
        self.module.call("ioctl_smbus_xfer", &[addr.into(), READ, reg.into(), protocol], &mut out)?;
        Ok(out[0])
    }
}

impl Bus for Smbus {
    fn ready(&self) -> io::Result<()> {
        if self.piix4 {
            // -1 asks which port the controller's mux is on without moving it.
            let mut port = [0];
            self.module.call("ioctl_piix4_port_sel", &[u64::MAX], &mut port)?;
            if port[0] != 0 {
                return Err(io::Error::other(format!("another program left the bus on port {}", port[0] as i64)));
            }
        }
        Ok(())
    }

    fn byte(&self, addr: u8, reg: u8) -> io::Result<u8> {
        self.read(addr, reg, 2).map(|v| v as u8)
    }

    fn word(&self, addr: u8, reg: u8) -> io::Result<u16> {
        self.read(addr, reg, 3).map(|v| v as u16)
    }
}

/// The bus itself is in trouble, as opposed to nobody answering at an address.
fn bus_fault(e: &io::Error) -> bool {
    e.raw_os_error().is_some_and(|c| matches!(c as u32, ERROR_BUSY | ERROR_IO_DEVICE | ERROR_RETRY | ERROR_SEM_TIMEOUT))
}

struct Dimms<B> {
    bus: B,
    mutex: BusMutex,
    scans_left: u8,
    found: Vec<Dimm>,
    /// What answered during the last scan.
    log: String,
    fault: Option<io::Error>,
    value: Option<f32>,
    next: Option<Instant>,
}

impl<B: Bus> Dimms<B> {
    fn new(bus: B, mutex: BusMutex) -> Self {
        Self { bus, mutex, scans_left: SCAN_ATTEMPTS, found: Vec::new(), log: String::new(), fault: None, value: None, next: None }
    }

    fn sample(&mut self, now: Instant) -> Option<f32> {
        if self.next.is_some_and(|t| now < t) {
            return self.value;
        }
        self.value = None;
        if self.found.is_empty() && self.scans_left == 0 {
            return None;
        }
        let round = self.mutex.with(LOCK_MS, || {
            self.bus.ready()?;
            if self.found.is_empty() {
                self.scans_left -= 1;
                self.log.clear();
                self.found = scan(&self.bus, &mut self.log)?;
                self.scans_left = 0;
            }
            hottest(&self.bus, &mut self.found)
        });
        // A busy bus is tried again on the next tick, a failing one is left alone for a while.
        let result = match round {
            Some(r) => {
                self.next = Some(now + PERIOD);
                r
            }
            None => Err(io::Error::other("SMBus is in use by another program")),
        };
        match result {
            Ok(t) => (self.value, self.fault) = (t, None),
            Err(e) => self.fault = Some(e),
        }
        self.value
    }

    fn describe(&self) -> String {
        let mut s = self.log.clone();
        for d in &self.found {
            _ = match d.temp {
                Some(t) => write!(s, "{:#04x}: {} {t:.2} C\r\n", d.addr, d.kind.name()),
                None => write!(s, "{:#04x}: {} no reading\r\n", d.addr, d.kind.name()),
            };
        }
        if let Some(e) = &self.fault {
            _ = write!(s, "Last read failed: {e}\r\n");
        } else if self.found.is_empty() {
            s += if self.scans_left == 0 { "No module with a readable sensor\r\n" } else { "Not scanned yet\r\n" };
        }
        s
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Spd5118,
    Jc42,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Spd5118 => "DDR5 SPD5118",
            Self::Jc42 => "DDR4 JC42.4",
        }
    }
}

struct Dimm {
    addr: u8,
    kind: Kind,
    /// Raw word that proves the chip is still there and showing its registers.
    id: u16,
    temp: Option<f32>,
}

/// Looks at every address once. Fails on a bus fault, to not keep poking a sick
/// bus, and when one of several DDR5 modules can't be read.
fn scan(bus: &impl Bus, log: &mut String) -> io::Result<Vec<Dimm>> {
    let mut found = Vec::new();
    for (kind, addrs) in [(Kind::Spd5118, HUBS), (Kind::Jc42, JC42S)] {
        let mut skipped = false;
        for addr in addrs {
            let id = match kind {
                Kind::Spd5118 => identify_spd5118(bus, addr),
                Kind::Jc42 => identify_jc42(bus, addr),
            };
            match id {
                Ok(Ok(id)) => {
                    _ = write!(log, "{addr:#04x}: {} found\r\n", kind.name());
                    found.push(Dimm { addr, kind, id, temp: None });
                }
                Ok(Err(why)) => {
                    skipped = true;
                    _ = write!(log, "{addr:#04x}: skipped, {why}\r\n");
                }
                Err(e) if bus_fault(&e) => return Err(e),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {} // nobody there
                Err(e) => {
                    skipped = true;
                    _ = write!(log, "{addr:#04x}: {e}\r\n");
                }
            }
        }
        // DDR5 is never mixed with older modules, so beside a hub every other
        // answer is a hub too, and the skipped one may be the hottest.
        if skipped && !found.is_empty() && kind == Kind::Spd5118 {
            return Err(io::Error::other("a memory module could not be identified"));
        }
        // DDR5 modules have no JC42 sensor, so leave the other addresses alone.
        if !found.is_empty() {
            break;
        }
    }
    Ok(found)
}

/// None if any module fails: the one that failed may be the hottest.
fn hottest(bus: &impl Bus, dimms: &mut [Dimm]) -> io::Result<Option<f32>> {
    dimms.iter_mut().for_each(|d| d.temp = None);
    for d in dimms.iter_mut() {
        d.temp = plausible_temp(read_temp(bus, d)?);
        if d.temp.is_none() {
            return Err(io::Error::other(format!("{:#04x} gave an implausible temperature", d.addr)));
        }
    }
    Ok(dimms.iter().filter_map(|d| d.temp).reduce(f32::max))
}

fn read_temp(bus: &impl Bus, d: &Dimm) -> io::Result<f32> {
    let (running, id_reg, temp_reg) = match d.kind {
        Kind::Spd5118 => (hub_running(bus.byte(d.addr, HUB_TEMP_CONFIG)?), HUB_TYPE, HUB_TEMP),
        Kind::Jc42 => (jc42_running(bus.word(d.addr, JC42_CONFIG)?), JC42_DEVICE, JC42_TEMP),
    };
    if !running {
        return Err(io::Error::other(format!("{:#04x} has its sensor switched off", d.addr)));
    }
    if bus.word(d.addr, id_reg)? != d.id {
        return Err(io::Error::other(format!("{:#04x} no longer identifies itself", d.addr)));
    }
    let raw = bus.word(d.addr, temp_reg)?;
    // The AMD module can report success for a transfer that never ran and
    // return what the previous one left behind, which here is the id.
    if raw == d.id {
        return Err(io::Error::other(format!("{:#04x} returned stale data", d.addr)));
    }
    Ok(match d.kind {
        Kind::Spd5118 => spd5118_temp(raw),
        Kind::Jc42 => jc42_temp(raw),
    })
}

// SPD5118 registers (JESD300-5), little-endian except for the type.
const HUB_TYPE: u8 = 0x00;
const HUB_REVISION: u8 = 0x02;
const HUB_VENDOR: u8 = 0x03;
const HUB_CAPABILITY: u8 = 0x05;
const HUB_LEGACY_MODE: u8 = 0x0B;
const HUB_TEMP_CONFIG: u8 = 0x1A;
const HUB_TEMP: u8 = 0x31;

/// The inner error says why something that answered is not usable.
type Identity = io::Result<Result<u16, String>>;

fn identify_spd5118(bus: &impl Bus, addr: u8) -> Identity {
    // Some hubs read as 0 here while another program has them on an EEPROM page.
    let id = bus.word(addr, HUB_TYPE)?;
    if id.swap_bytes() != 0x5118 {
        return Ok(Err(format!("type {:#06x} is not a DDR5 hub on register page 0", id.swap_bytes())));
    }
    if bus.byte(addr, HUB_LEGACY_MODE)? & 0x08 != 0 {
        return Ok(Err("hub uses 16-bit addressing".into()));
    }
    let vendor = bus.word(addr, HUB_VENDOR)?;
    let (capability, revision) = (bus.byte(addr, HUB_CAPABILITY)?, bus.byte(addr, HUB_REVISION)?);
    if !jedec_vendor(vendor) || capability & 0xFC != 0 || revision & 0xC1 != 0 {
        return Ok(Err(format!("inconsistent hub: vendor {vendor:#06x}, capability {capability:#04x}, revision {revision:#04x}")));
    }
    if capability & 0x02 == 0 || !hub_running(bus.byte(addr, HUB_TEMP_CONFIG)?) {
        return Ok(Err("hub has no active temperature sensor".into()));
    }
    Ok(Ok(id))
}

/// JEP106 bank (low byte) and code (high byte), each with odd parity.
fn jedec_vendor(v: u16) -> bool {
    let [bank, code] = v.to_le_bytes();
    bank.count_ones() % 2 == 1 && code.count_ones() % 2 == 1 && !matches!(code & 0x7F, 0 | 0x7F)
}

fn hub_running(config: u8) -> bool {
    config == 0
}

/// 0.25 C steps in bits 11:2, two's complement with the sign in bit 12.
fn spd5118_temp(raw: u16) -> f32 {
    f32::from((raw << 3) as i16 >> 5) * 0.25
}

// JC42.4 registers. They are big-endian, while SMBus words are little-endian.
const JC42_CAPABILITY: u8 = 0x00;
const JC42_CONFIG: u8 = 0x01;
const JC42_TEMP: u8 = 0x05;
const JC42_VENDOR: u8 = 0x06;
const JC42_DEVICE: u8 = 0x07;

fn identify_jc42(bus: &impl Bus, addr: u8) -> Identity {
    let get = |reg| bus.word(addr, reg).map(u16::swap_bytes);
    let (capability, config, vendor, device) = (get(JC42_CAPABILITY)?, get(JC42_CONFIG)?, get(JC42_VENDOR)?, get(JC42_DEVICE)?);
    if capability & 0xFF00 != 0 || config & 0xF820 != 0 || !ddr4_sensor(vendor, device, capability) {
        return Ok(Err(format!("unknown chip: vendor {vendor:#06x}, device {device:#06x}, capability {capability:#06x}, config {config:#06x}")));
    }
    if !jc42_running(config.swap_bytes()) {
        return Ok(Err("sensor is switched off".into()));
    }
    Ok(Ok(device.swap_bytes()))
}

/// TSE2004 parts, which DDR4 requires, from the makers known to Linux.
fn ddr4_sensor(vendor: u16, device: u16, capability: u16) -> bool {
    // Atmel, Giantec, IDT/Renesas, Microchip, ON, Seiko, ST.
    const VENDORS: [u16; 7] = [0x1114, 0x1C68, 0x00B3, 0x0054, 0x1B09, 0x1C85, 0x104A];
    match device & 0xFF00 {
        0x2200 => VENDORS.contains(&vendor) && capability & 0x62 == 0x62,
        0x3300 => vendor == 0x132D, // Giantec GT34TS02
        _ => false,
    }
}

/// In shutdown the temperature register keeps its last value forever.
fn jc42_running(raw_config: u16) -> bool {
    raw_config.swap_bytes() & 0x0100 == 0
}

/// 1/16 C steps in bits 11:0, sign in bit 12, alarm flags in bits 15:13.
fn jc42_temp(raw: u16) -> f32 {
    f32::from((raw.swap_bytes() << 3) as i16 >> 3) / 16.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;

    /// Chips as register bytes in wire order, words being two consecutive ones.
    #[derive(Default)]
    struct Fake {
        chips: RefCell<HashMap<u8, HashMap<u8, [u8; 2]>>>,
        reads: RefCell<Vec<u8>>,
        fault: Cell<Option<u32>>,
    }

    impl Fake {
        fn set(&self, addr: u8, reg: u8, bytes: [u8; 2]) {
            self.chips.borrow_mut().entry(addr).or_default().insert(reg, bytes);
        }

        fn ddr5(self, addr: u8, temp: [u8; 2]) -> Self {
            for (reg, v) in [(0x00, [0x51, 0x18]), (0x02, [0x04, 0]), (0x03, [0x80, 0xB3]), (0x05, [0x03, 0]), (0x0B, [0, 0]), (0x1A, [0, 0]), (0x31, temp)] {
                self.set(addr, reg, v);
            }
            self
        }

        fn ddr4(self, addr: u8, temp: [u8; 2]) -> Self {
            for (reg, v) in [(0, [0x00, 0xF7]), (1, [0, 0]), (5, temp), (6, [0x10, 0x4A]), (7, [0x22, 0x01])] {
                self.set(addr, reg, v);
            }
            self
        }
    }

    impl Bus for Fake {
        fn ready(&self) -> io::Result<()> {
            Ok(())
        }
        fn byte(&self, addr: u8, reg: u8) -> io::Result<u8> {
            self.word(addr, reg).map(|w| w as u8)
        }
        fn word(&self, addr: u8, reg: u8) -> io::Result<u16> {
            self.reads.borrow_mut().push(addr);
            if let Some(code) = self.fault.get() {
                return Err(io::Error::from_raw_os_error(code as i32));
            }
            let chips = self.chips.borrow();
            let chip = chips.get(&addr).ok_or(io::ErrorKind::NotFound)?;
            Ok(u16::from_le_bytes(chip.get(&reg).copied().unwrap_or_default()))
        }
    }

    fn scan_found(bus: &Fake) -> Vec<(u8, Kind)> {
        scan(bus, &mut String::new()).unwrap().iter().map(|d| (d.addr, d.kind)).collect()
    }

    #[test]
    fn spd5118_decoding() {
        for (raw, t) in [(0x0000, 0.0), (0x0004, 0.25), (0x0190, 25.0), (0x02D4, 45.25), (0x0FFC, 255.75), (0x1FFC, -0.25), (0x1E70, -25.0), (0x1000, -256.0)] {
            assert_eq!(spd5118_temp(raw), t, "{raw:#06x}");
            assert_eq!(spd5118_temp(raw | 0xE003), t, "reserved bits, {raw:#06x}");
        }
    }

    #[test]
    fn jc42_decoding() {
        for (reg, t) in [(0x0000u16, 0.0), (0x0001, 0.0625), (0x0190, 25.0), (0x02D4, 45.25), (0x1FFF, -0.0625), (0x1E70, -25.0), (0x1000, -256.0)] {
            assert_eq!(jc42_temp(reg.swap_bytes()), t, "{reg:#06x}");
            assert_eq!(jc42_temp((reg | 0xE000).swap_bytes()), t, "alarm flags, {reg:#06x}");
        }
        assert_eq!(jc42_temp(u16::from_le_bytes([0xC2, 0xD4])), 45.25); // as on the wire
    }

    #[test]
    fn vendors() {
        assert!(jedec_vendor(u16::from_le_bytes([0x80, 0xB3])));
        assert!(!jedec_vendor(u16::from_le_bytes([0x00, 0xB3]))); // bank parity
        assert!(!jedec_vendor(u16::from_le_bytes([0x80, 0x33]))); // code parity
        assert!(!jedec_vendor(0) && !jedec_vendor(0xFFFF));
        assert!(ddr4_sensor(0x104A, 0x2201, 0xF7));
        assert!(!ddr4_sensor(0x104A, 0x2201, 0x05));
        assert!(!ddr4_sensor(0x1234, 0x2201, 0xF7));
    }

    #[test]
    fn ddr5_found_without_touching_jc42_range() {
        let bus = Fake::default().ddr5(0x51, [0xD4, 0x02]).ddr5(0x53, [0x90, 0x01]);
        assert_eq!(scan_found(&bus), [(0x51, Kind::Spd5118), (0x53, Kind::Spd5118)]);
        assert!(bus.reads.borrow().iter().all(|a| HUBS.contains(a)));
    }

    #[test]
    fn ddr4_found_beside_spd_eeproms() {
        let bus = Fake::default().ddr4(0x18, [0xC2, 0xD4]);
        bus.set(0x50, 0, [0x23, 0x11]);
        assert_eq!(scan_found(&bus), [(0x18, Kind::Jc42)]);
        assert!(bus.reads.borrow().iter().all(|a| HUBS.contains(a) || JC42S.contains(a)));
    }

    #[test]
    fn unusable_chips_are_skipped() {
        for (reg, v) in [(0x00, [0, 0]), (0x0B, [0x08, 0]), (0x03, [0, 0]), (0x05, [0x01, 0]), (0x1A, [0x01, 0])] {
            let bus = Fake::default().ddr5(0x50, [0xD4, 0x02]);
            bus.set(0x50, reg, v);
            assert_eq!(scan_found(&bus), [], "hub register {reg:#04x}");
        }
        for (reg, v) in [(0, [0xFF, 0xFF]), (1, [0x01, 0x00]), (6, [0, 0]), (7, [0, 0])] {
            let bus = Fake::default().ddr4(0x18, [0xC2, 0xD4]);
            bus.set(0x18, reg, v);
            assert_eq!(scan_found(&bus), [], "JC42 register {reg}");
        }
    }

    #[test]
    fn one_unreadable_ddr5_module_fails_the_scan() {
        let bus = Fake::default().ddr5(0x51, [0xD4, 0x02]).ddr5(0x53, [0x90, 0x01]);
        bus.set(0x53, 0x00, [0, 0]);
        assert!(scan(&bus, &mut String::new()).is_err());
    }

    #[test]
    fn address_ranges() {
        for addr in 0..=0x7F {
            assert_eq!(HUBS.contains(&addr) || JC42S.contains(&addr), matches!(addr, 0x18..=0x1F | 0x50..=0x57));
        }
    }

    /// One test for everything that takes the system-wide mutex, so tests don't compete for it.
    #[test]
    fn sampling() {
        let t0 = Instant::now();
        let at = |s| t0 + Duration::from_secs(s);
        let dimms = |bus| Dimms::new(bus, BusMutex::smbus().unwrap());

        let mut d = dimms(Fake::default().ddr5(0x50, [0x90, 0x01]).ddr5(0x51, [0xD4, 0x02]));
        assert_eq!(d.sample(at(0)), Some(45.25));
        // Kept for the period without any bus traffic, then read again.
        let reads = d.bus.reads.borrow().len();
        d.bus.set(0x50, 0x31, [0x20, 0x03]);
        assert_eq!(d.sample(at(4)), Some(45.25));
        assert_eq!(d.bus.reads.borrow().len(), reads);
        assert_eq!(d.sample(at(5)), Some(50.0));
        assert_eq!(d.bus.reads.borrow().len(), reads + 6);
        // The hub was moved to another page, came back, returned a stale word, then an unusable one.
        for (s, reg, v, want) in [
            (10, 0x00, [0, 0], None),
            (15, 0x00, [0x51, 0x18], Some(50.0)),
            (20, 0x31, [0x51, 0x18], None),
            (25, 0x31, [0, 0], None),
            (30, 0x31, [0x90, 0x01], Some(45.25)),
            (35, 0x1A, [0x01, 0], None),
        ] {
            d.bus.set(0x50, reg, v);
            assert_eq!(d.sample(at(s)), want, "at {s}");
        }
        assert!(d.describe().contains("switched off"), "{}", d.describe());

        // Busy: nothing at all is shown or read, and the next tick tries again.
        let mut d = dimms(Fake::default().ddr4(0x19, [0xC2, 0xD4]));
        let (locked, wait_locked) = std::sync::mpsc::channel();
        let (release, wait_release) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            BusMutex::smbus().unwrap().with(1000, || {
                locked.send(()).unwrap();
                wait_release.recv().unwrap();
            })
        });
        wait_locked.recv().unwrap();
        assert_eq!(d.sample(at(0)), None);
        assert!(d.bus.reads.borrow().is_empty());
        release.send(()).unwrap();
        holder.join().unwrap().unwrap();
        assert_eq!(d.sample(at(1)), Some(45.25));

        // An empty bus is scanned once.
        let mut d = dimms(Fake::default());
        assert_eq!(d.sample(at(0)), None);
        assert_eq!(d.bus.reads.borrow().len(), 16);
        assert_eq!(d.sample(at(60)), None);
        assert_eq!(d.bus.reads.borrow().len(), 16);

        // A faulty bus gets one transaction per attempt, and few attempts.
        let mut d = dimms(Fake::default().ddr5(0x50, [0x90, 0x01]));
        d.bus.fault.set(Some(ERROR_SEM_TIMEOUT));
        for i in 0..10 {
            assert_eq!(d.sample(at(i * 5)), None);
        }
        assert_eq!(d.bus.reads.borrow().len(), SCAN_ATTEMPTS as usize);
    }

    #[test]
    fn load_is_fractional() {
        assert_eq!(load(1, 8), 12.5);
        let r = Ram::new().sample();
        assert!(r.temp.is_none() && r.load.is_some_and(|l| l > 0.0 && l < 100.0), "{r:?}");
    }

    #[test]
    fn without_driver() {
        let mut ram = Ram::new();
        assert!(ram.describe().contains("off"));
        ram.set_dimm_temps(true);
        assert_eq!(ram.sample().temp, None);
        assert!(ram.describe().contains("unavailable"), "{}", ram.describe());
        println!("{}", ram.describe());
        ram.set_dimm_temps(false);
        assert!(ram.dimms.is_none());
    }
}
