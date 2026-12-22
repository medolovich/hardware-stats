//! Vendor-neutral data from the Windows graphics kernel, as in Task Manager.

use super::Lost;
use super::library::Library;
use crate::types::plausible_temp;
use std::fmt;
use std::time::Instant;
use windows_sys::Wdk::Graphics::Direct3D::*;
use windows_sys::Win32::Devices::Display::{
    DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO, QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
};
use windows_sys::Win32::Foundation::LUID;

// Bits of D3DKMT_ADAPTERTYPE.
pub const RENDER: u32 = 1 << 0;
pub const SOFTWARE: u32 = 1 << 2;
const HYBRID_INTEGRATED: u32 = 1 << 5;
pub const COMPUTE_ONLY: u32 = 1 << 11;

pub const VENDOR_MICROSOFT: u32 = 0x1414;

#[derive(Default)]
pub struct Adapter {
    handle: u32,
    pub luid: LUID,
    pub name: String,
    pub vendor: u32,
    pub device: u32,
    /// PCI bus and device number.
    pub pci: Option<(u32, u32)>,
    pub flags: u32,
    pub integrated: bool,
    /// Dedicated video memory in bytes.
    pub vram: u64,
    nodes: u32,
}

impl Adapter {
    fn open(info: &D3DKMT_ADAPTERINFO) -> Self {
        let mut a = Self::default();
        (a.handle, a.luid) = (info.hAdapter, info.AdapterLuid);
        unsafe {
            a.flags = a.query::<u32>(KMTQAITYPE_ADAPTERTYPE).unwrap_or(0);
            if let Some(ids) = a.query::<D3DKMT_QUERY_DEVICE_IDS>(KMTQAITYPE_PHYSICALADAPTERDEVICEIDS) {
                (a.vendor, a.device) = (ids.DeviceIds.VendorID, ids.DeviceIds.DeviceID);
            }
            a.pci = a.query::<D3DKMT_ADAPTERADDRESS>(KMTQAITYPE_ADAPTERADDRESS).map(|p| (p.BusNumber, p.DeviceNumber));
            a.vram = a.query::<D3DKMT_SEGMENTSIZEINFO>(KMTQAITYPE_GETSEGMENTSIZE).map_or(0, |s| s.DedicatedVideoMemorySize);
            if let Some(r) = a.query::<D3DKMT_ADAPTERREGISTRYINFO>(KMTQAITYPE_ADAPTERREGISTRYINFO) {
                let end = r.AdapterString.iter().position(|&c| c == 0).unwrap_or(r.AdapterString.len());
                a.name = String::from_utf16_lossy(&r.AdapterString[..end]);
            }
            if let Some(r) = a.statistics(D3DKMT_QUERYSTATISTICS_ADAPTER, 0) {
                a.nodes = r.AdapterInformation.NodeCount;
            }
        }
        // Not every driver sets the flag, but only on-die GPUs sit on the root bus.
        a.integrated = a.flags & HYBRID_INTEGRATED != 0 || a.pci.is_some_and(|(bus, _)| bus == 0);
        a
    }

    /// # Safety
    /// `T` must be the plain structure that belongs to `kind`.
    unsafe fn query<T>(&self, kind: KMTQUERYADAPTERINFOTYPE) -> Option<T> {
        unsafe {
            let mut data: T = std::mem::zeroed();
            let mut q = D3DKMT_QUERYADAPTERINFO {
                hAdapter: self.handle,
                Type: kind,
                pPrivateDriverData: (&raw mut data).cast(),
                PrivateDriverDataSize: size_of::<T>() as u32,
            };
            (D3DKMTQueryAdapterInfo(&mut q) == 0).then_some(data)
        }
    }

    fn statistics(&self, kind: D3DKMT_QUERYSTATISTICS_TYPE, node: u32) -> Option<D3DKMT_QUERYSTATISTICS_RESULT> {
        unsafe {
            let mut q: D3DKMT_QUERYSTATISTICS = std::mem::zeroed();
            q.Type = kind;
            q.AdapterLuid = self.luid;
            q.Anonymous.QueryNode.NodeId = node;
            // Declared const, but the result is written into the same structure.
            (D3DKMTQueryStatistics(&raw mut q) == 0).then_some(q.QueryResult)
        }
    }

    pub fn usable(&self) -> bool {
        self.flags & (RENDER | SOFTWARE | COMPUTE_ONLY) == RENDER && self.vendor != VENDOR_MICROSOFT
    }

    pub fn same_as(&self, other: &Self) -> bool {
        same_luid(&self.luid, &other.luid)
    }

    pub fn temp(&self) -> Option<f32> {
        let data = unsafe { self.query::<D3DKMT_ADAPTER_PERFDATA>(KMTQAITYPE_ADAPTERPERFDATA) }?;
        plausible_temp(data.Temperature as f32 / 10.0)
    }

    pub fn drives_display(&self) -> bool {
        unsafe {
            let mut paths: [DISPLAYCONFIG_PATH_INFO; 16] = std::mem::zeroed();
            let mut modes: [DISPLAYCONFIG_MODE_INFO; 48] = std::mem::zeroed();
            let (mut np, mut nm) = (paths.len() as u32, modes.len() as u32);
            let status = QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS, &mut np, paths.as_mut_ptr(), &mut nm, modes.as_mut_ptr(), std::ptr::null_mut(),
            );
            status == 0 && paths[..np as usize].iter().any(|p| same_luid(&p.sourceInfo.adapterId, &self.luid))
        }
    }
}

impl Drop for Adapter {
    fn drop(&mut self) {
        if self.handle != 0 {
            unsafe { D3DKMTCloseAdapter(&D3DKMT_CLOSEADAPTER { hAdapter: self.handle }) };
        }
    }
}

impl fmt::Display for Adapter {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(
            f,
            "{} (PCI {:04X}:{:04X} at {:?}), {}, {} MB dedicated memory, {} engines, type flags {:#x}{}",
            self.name, self.vendor, self.device, self.pci,
            if self.integrated { "integrated" } else { "discrete" },
            self.vram >> 20, self.nodes, self.flags,
            if self.usable() { "" } else { ", ignored: not a hardware GPU" },
        )
    }
}

pub fn same_luid(a: &LUID, b: &LUID) -> bool {
    (a.LowPart, a.HighPart) == (b.LowPart, b.HighPart)
}

pub fn enumerate() -> Vec<Adapter> {
    unsafe {
        // Looked up at run time because Wine lacks it: that is then simply "no GPU".
        type Enumerate = unsafe extern "system" fn(*mut D3DKMT_ENUMADAPTERS2) -> i32;
        let Some(gdi) = Library::system("gdi32.dll") else { return Vec::new() };
        let Some(enumerate) = gdi.get::<Enumerate>(c"D3DKMTEnumAdapters2") else { return Vec::new() };
        let mut e = D3DKMT_ENUMADAPTERS2::default();
        if enumerate(&mut e) != 0 || e.NumAdapters == 0 {
            return Vec::new();
        }
        let mut infos = vec![D3DKMT_ADAPTERINFO::default(); e.NumAdapters as usize];
        e.pAdapters = infos.as_mut_ptr();
        if enumerate(&mut e) != 0 {
            return Vec::new();
        }
        infos.iter().take(e.NumAdapters as usize).map(Adapter::open).collect()
    }
}

/// Load from the growth of each engine's running time between two reads.
pub struct Engines {
    /// Running time and percentage of each engine at the last read.
    last: Vec<(i64, f32)>,
    at: Option<Instant>,
}

impl Engines {
    pub fn new(adapter: &Adapter) -> Self {
        Self { last: vec![(0, 0.0); adapter.nodes as usize], at: None }
    }

    /// The busiest engine's load since the previous call; `None` on the first.
    pub fn load(&mut self, adapter: &Adapter) -> Result<Option<f32>, Lost> {
        let now = Instant::now();
        // Running times are in units of 100 ns.
        let elapsed = self.at.replace(now).map(|t| now.duration_since(t).as_nanos() as f64 / 100.0);
        let mut max = None;
        for (node, (last, percent)) in self.last.iter_mut().enumerate() {
            let r = adapter.statistics(D3DKMT_QUERYSTATISTICS_NODE, node as u32).ok_or(Lost)?;
            let running = unsafe { r.NodeInformation.GlobalInformation.RunningTime };
            let before = std::mem::replace(last, running);
            if let Some(p) = elapsed.and_then(|e| busy_percent(before, running, e)) {
                *percent = p;
                max = Some(p.max(max.unwrap_or(0.0)));
            }
        }
        Ok(max)
    }

    /// Drops the baseline, so that a later load is not an average over a long gap.
    pub fn forget(&mut self) {
        self.at = None;
    }

    pub fn each(&self) -> impl fmt::Debug {
        self.last.iter().map(|&(_, p)| p).collect::<Vec<_>>()
    }
}

/// `None` if no time passed or the counter went back, as after a driver reset.
fn busy_percent(before: i64, now: i64, elapsed: f64) -> Option<f32> {
    let busy = now.checked_sub(before).filter(|&d| d >= 0)?;
    (elapsed > 0.0).then(|| (busy as f64 / elapsed * 100.0).min(100.0) as f32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_time_becomes_percent() {
        let second = 1e7;
        assert_eq!(busy_percent(5_000_000, 7_500_000, second), Some(25.0));
        assert_eq!(busy_percent(5, 5, second), Some(0.0));
        assert_eq!(busy_percent(0, 10_100_000, second), Some(100.0));
        assert_eq!(busy_percent(100, 50, second), None);
        assert_eq!(busy_percent(0, 50, 0.0), None);
    }

    // Sizes from d3dkmthk.h, x64: the kernel rejects a wrong one.
    #[test]
    fn struct_sizes() {
        assert_eq!(size_of::<D3DKMT_ADAPTER_PERFDATA>(), 64);
        assert_eq!(size_of::<D3DKMT_ADAPTERTYPE>(), 4);
        assert_eq!(size_of::<D3DKMT_QUERY_DEVICE_IDS>(), 28);
        assert_eq!(size_of::<D3DKMT_QUERYSTATISTICS>(), 0x328);
    }
}
