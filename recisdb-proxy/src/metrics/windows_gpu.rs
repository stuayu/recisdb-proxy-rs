//! Windows GPU counters read in-process: DXGI for the adapter list, PDH for
//! usage and memory. Starting PowerShell for these cost about a whole CPU core.

use windows::core::{w, PCWSTR};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE,
};
use windows::Win32::System::Performance::{
    PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW,
    PdhOpenQueryW, PDH_CSTATUS_NEW_DATA, PDH_CSTATUS_VALID_DATA, PDH_FMT_COUNTERVALUE_ITEM_W,
    PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY, PDH_MORE_DATA,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Adapter {
    pub name: String,
    pub vendor_id: u32,
    /// As it appears in PDH instance names: `luid_0x00000000_0x0000d1c3`.
    pub luid: String,
}

/// Hardware adapters, without software renderers.
pub fn adapters() -> Vec<Adapter> {
    let mut found: Vec<Adapter> = Vec::new();
    // SAFETY: plain DXGI enumeration; the COM objects are released on drop.
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else {
            return found;
        };
        for index in 0.. {
            let Ok(adapter) = factory.EnumAdapters1(index) else {
                break;
            };
            let Ok(desc) = adapter.GetDesc1() else {
                continue;
            };
            // 0x1414 is Microsoft (Basic Render / Remote Display).
            if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 || desc.VendorId == 0x1414 {
                continue;
            }
            let len = desc
                .Description
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(desc.Description.len());
            let luid = format!(
                "luid_0x{:08x}_0x{:08x}",
                desc.AdapterLuid.HighPart as u32, desc.AdapterLuid.LowPart
            );
            if found.iter().all(|a| a.luid != luid) {
                found.push(Adapter {
                    name: String::from_utf16_lossy(&desc.Description[..len])
                        .trim()
                        .to_string(),
                    vendor_id: desc.VendorId,
                    luid,
                });
            }
        }
    }
    found
}

/// One reading of every instance of the three GPU counters.
#[derive(Debug, Default)]
pub struct Reading {
    pub engine_usage: Vec<(String, f64)>,
    pub dedicated: Vec<(String, f64)>,
    pub shared: Vec<(String, f64)>,
}

#[derive(Debug)]
pub struct Counters {
    query: PDH_HQUERY,
    engine: Option<PDH_HCOUNTER>,
    dedicated: Option<PDH_HCOUNTER>,
    shared: Option<PDH_HCOUNTER>,
}

// SAFETY: a PDH query is not tied to the thread that opened it, and `Counters`
// is only reached through `&mut self`, so calls never overlap.
unsafe impl Send for Counters {}

impl Counters {
    pub fn open() -> Option<Self> {
        let mut query = PDH_HQUERY::default();
        // SAFETY: `query` receives the handle; it is closed in `Drop`.
        if unsafe { PdhOpenQueryW(PCWSTR::null(), 0, &mut query) } != 0 {
            return None;
        }
        let add = |path: PCWSTR| {
            let mut counter = PDH_HCOUNTER::default();
            // SAFETY: `query` is open and `path` is a static wide string.
            (unsafe { PdhAddEnglishCounterW(query, path, 0, &mut counter) } == 0).then_some(counter)
        };
        Some(Self {
            query,
            engine: add(w!("\\GPU Engine(*)\\Utilization Percentage")),
            dedicated: add(w!("\\GPU Adapter Memory(*)\\Dedicated Usage")),
            shared: add(w!("\\GPU Adapter Memory(*)\\Shared Usage")),
        })
    }

    /// Usage is a rate: it is averaged since the previous call and is empty on
    /// the first one.
    pub fn read(&mut self) -> Reading {
        // SAFETY: `query` stays open for as long as `self` lives.
        if unsafe { PdhCollectQueryData(self.query) } != 0 {
            return Reading::default();
        }
        Reading {
            engine_usage: self.engine.map(values).unwrap_or_default(),
            dedicated: self.dedicated.map(values).unwrap_or_default(),
            shared: self.shared.map(values).unwrap_or_default(),
        }
    }
}

impl Drop for Counters {
    fn drop(&mut self) {
        // SAFETY: opened in `open`, closed once; counters go with the query.
        unsafe {
            PdhCloseQuery(self.query);
        }
    }
}

fn values(counter: PDH_HCOUNTER) -> Vec<(String, f64)> {
    let (mut bytes, mut count) = (0u32, 0u32);
    // SAFETY: a null buffer asks PDH for the required size.
    let status = unsafe {
        PdhGetFormattedCounterArrayW(counter, PDH_FMT_DOUBLE, &mut bytes, &mut count, None)
    };
    if status != PDH_MORE_DATA {
        return Vec::new();
    }
    // The buffer holds the items followed by their names; allocating it as
    // items gives the alignment PDH expects.
    let item = std::mem::size_of::<PDH_FMT_COUNTERVALUE_ITEM_W>();
    let mut buffer = vec![PDH_FMT_COUNTERVALUE_ITEM_W::default(); (bytes as usize).div_ceil(item)];
    // SAFETY: `buffer` is at least `bytes` long.
    let status = unsafe {
        PdhGetFormattedCounterArrayW(
            counter,
            PDH_FMT_DOUBLE,
            &mut bytes,
            &mut count,
            Some(buffer.as_mut_ptr()),
        )
    };
    if status != 0 {
        return Vec::new();
    }
    buffer
        .iter()
        .take(count as usize)
        .filter(|item| {
            let status = item.FmtValue.CStatus;
            status == PDH_CSTATUS_VALID_DATA || status == PDH_CSTATUS_NEW_DATA
        })
        .filter_map(|item| {
            // SAFETY: on success every name points into `buffer`, and the
            // double member is the one PDH_FMT_DOUBLE fills.
            unsafe {
                Some((
                    item.szName.to_string().ok()?,
                    item.FmtValue.Anonymous.doubleValue,
                ))
            }
        })
        .collect()
}
