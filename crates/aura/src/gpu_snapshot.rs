//! GPU utilisation for the `proctop` widget.
//!
//! Uses the PDH counter `\GPU Engine(*)\Utilization Percentage`, summing every
//! `engtype_3D` instance (all processes, all adapters) and clamping to 100%.
//! PDH ships with Windows, so this keeps the "no runtime" budget; when a
//! machine has no WDDM GPU counters the widget simply renders without the GPU
//! series instead of failing.

use windows_sys::Win32::System::Performance::{
    PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW,
    PdhOpenQueryW, PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY,
};

/// PDH_MORE_DATA — the sizing call succeeded but the caller must allocate.
const PDH_MORE_DATA: u32 = 0x8000_07D0;

pub struct GpuSampler {
    query: PDH_HQUERY,
    counter: PDH_HCOUNTER,
}

impl GpuSampler {
    /// `None` when the counter set is unavailable (no WDDM counters, PDH
    /// disabled, …). The first collect only establishes a baseline.
    pub fn new() -> Option<Self> {
        unsafe {
            let mut query: PDH_HQUERY = std::ptr::null_mut();
            if PdhOpenQueryW(std::ptr::null(), 0, &mut query) != 0 {
                return None;
            }
            let path: Vec<u16> = "\\GPU Engine(*)\\Utilization Percentage\0"
                .encode_utf16()
                .collect();
            let mut counter: PDH_HCOUNTER = std::ptr::null_mut();
            if PdhAddEnglishCounterW(query, path.as_ptr(), 0, &mut counter) != 0 {
                PdhCloseQuery(query);
                return None;
            }
            if PdhCollectQueryData(query) != 0 {
                PdhCloseQuery(query);
                return None;
            }
            Some(Self { query, counter })
        }
    }

    /// Current 3D-engine utilisation in percent. Returns 0 when no 3D
    /// instance is active this tick (an idle desktop has no counters at all,
    /// which must not be confused with "GPU unsupported" or the chart would
    /// blink in and out).
    pub fn sample(&mut self) -> f64 {
        unsafe {
            if PdhCollectQueryData(self.query) != 0 {
                return 0.0;
            }
            let mut size: u32 = 0;
            let mut count: u32 = 0;
            let rc = PdhGetFormattedCounterArrayW(
                self.counter,
                PDH_FMT_DOUBLE,
                &mut size,
                &mut count,
                std::ptr::null_mut(),
            );
            if rc != PDH_MORE_DATA || size == 0 || count == 0 {
                return 0.0;
            }
            // u64 backing keeps the PDH_FMT_COUNTERVALUE_ITEM_W array 8-byte
            // aligned (a Vec<u8> only guarantees 1).
            let mut buf = vec![0u64; (size as usize).div_ceil(8)];
            let items = buf.as_mut_ptr() as *mut PDH_FMT_COUNTERVALUE_ITEM_W;
            let rc = PdhGetFormattedCounterArrayW(
                self.counter,
                PDH_FMT_DOUBLE,
                &mut size,
                &mut count,
                items,
            );
            if rc != 0 {
                return 0.0;
            }
            let mut groups: std::collections::HashMap<String, f64> =
                std::collections::HashMap::new();
            for i in 0..count as usize {
                let item = &*items.add(i);
                if item.szName.is_null() || item.FmtValue.CStatus != 0 {
                    continue;
                }
                // Instance names look like
                //   pid_1234_luid_0x00000000_0x0000E000_phys_0_eng_0_engtype_3D
                // Drop the per-process prefix and sum per (adapter, engine):
                // the busiest engine is the GPU load users expect, whereas
                // adding every process instance would double count.
                let name = wide_to_string(item.szName);
                if !name.contains("engtype_3D") {
                    continue;
                }
                let key = name.splitn(3, '_').nth(2).unwrap_or(&name).to_string();
                *groups.entry(key).or_insert(0.0) += item.FmtValue.Anonymous.doubleValue;
            }
            groups
                .values()
                .cloned()
                .fold(0.0f64, f64::max)
                .clamp(0.0, 100.0)
        }
    }
}

impl Drop for GpuSampler {
    fn drop(&mut self) {
        unsafe { PdhCloseQuery(self.query) };
    }
}

fn wide_to_string(ptr: *const u16) -> String {
    let mut len = 0usize;
    unsafe {
        while *ptr.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    #[ignore = "requires a GPU exposing WDDM performance counters"]
    fn counter_opens_and_samples() {
        let mut s = super::GpuSampler::new().expect("GPU counters unavailable");
        let v = s.sample();
        assert!((0.0..=100.0).contains(&v), "out of range: {v}");
    }
}
