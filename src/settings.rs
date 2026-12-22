//! User choices, kept as numbers under HKCU\\Software\\sys-stats. Not in a file:
//! an elevated program shouldn't write where a planted link could redirect it.

use crate::tray::wide;
use std::ptr;
use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, REG_DWORD, RRF_RT_REG_DWORD, RegGetValueW, RegSetKeyValueW};
use windows_sys::core::{PCWSTR, w};

pub const INTERVALS_MS: [u32; 3] = [500, 1000, 2000];
/// Screen pixels per font pixel at 100 % scaling.
pub const UNITS: [u32; 3] = [2, 3, 4];
pub const CORNERS: usize = 4;

const KEY: PCWSTR = w!(r"Software\sys-stats");

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Settings {
    /// Index into INTERVALS_MS.
    pub interval: usize,
    /// Bit 0: right, bit 1: bottom.
    pub corner: usize,
    /// Index into UNITS.
    pub size: usize,
    pub dimm_temps: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self { interval: 1, corner: 0, size: 1, dimm_temps: false }
    }
}

impl Settings {
    pub fn load() -> Self {
        Self::from_values(|name| {
            let (mut value, mut len) = (0u32, 4);
            let status = unsafe {
                RegGetValueW(HKEY_CURRENT_USER, KEY, wide(name).as_ptr(), RRF_RT_REG_DWORD, ptr::null_mut(), (&raw mut value).cast(), &mut len)
            };
            (status == 0).then_some(value)
        })
    }

    /// Best effort: a choice that can't be saved still holds until exit.
    pub fn save(&self) {
        for (name, value) in self.values() {
            unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, KEY, wide(name).as_ptr(), REG_DWORD, (&raw const value).cast(), 4) };
        }
    }

    fn values(&self) -> [(&'static str, u32); 4] {
        [
            ("IntervalMs", INTERVALS_MS[self.interval]),
            ("Corner", self.corner as u32),
            ("Size", self.size as u32),
            ("RamTemperature", self.dimm_temps.into()),
        ]
    }

    /// Missing or out-of-range values become the defaults, one by one.
    fn from_values(get: impl Fn(&str) -> Option<u32>) -> Self {
        let d = Self::default();
        let below = |name, limit| get(name).map(|n| n as usize).filter(|n| *n < limit);
        Self {
            interval: get("IntervalMs").and_then(|ms| INTERVALS_MS.iter().position(|i| *i == ms)).unwrap_or(d.interval),
            corner: below("Corner", CORNERS).unwrap_or(d.corner),
            size: below("Size", UNITS.len()).unwrap_or(d.size),
            dimm_temps: get("RamTemperature") == Some(1),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        let s = Settings { interval: 2, corner: 3, size: 0, dimm_temps: true };
        let values = s.values();
        assert_eq!(Settings::from_values(|name| values.iter().find(|v| v.0 == name).map(|v| v.1)), s);
    }

    #[test]
    fn bad_values_fall_back_one_by_one() {
        let d = Settings::default();
        assert_eq!(Settings::from_values(|_| None), d);
        assert_eq!(Settings::from_values(|_| Some(u32::MAX)), d);
        assert_eq!(Settings::from_values(|name| Some(if name == "Corner" { 2 } else { 9 })), Settings { corner: 2, ..d });
    }
}
