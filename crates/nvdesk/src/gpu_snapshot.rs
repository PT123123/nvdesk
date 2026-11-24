//! GPU utilisation + dedicated memory for the `proctop` widget.
//!
//! Uses the WDDM performance counters PDH ships with (keeping the "no
//! runtime" budget):
//!   * `\GPU Engine(*)\Utilization Percentage` — per-instance names look like
//!     `pid_1234_luid_0x..._phys_0_eng_0_engtype_3D`. The card's whole-GPU
//!     series sums per (adapter, engine) and takes the busiest engine, while
//!     the per-process column takes the busiest engine per PID.
//!   * `\GPU Adapter Memory(*)\Dedicated Usage` — dedicated segment in use.
//!   * `\GPU Adapter Memory(*)\Shared Usage` — shared segment in use.
//!   * `\GPU Process Memory(*)\(Dedicated|Shared) Usage` — the same two,
//!     per-process.
//!
//! The widget's memory series reports **system-wide GPU memory = dedicated +
//! shared**, summed over the adapter instances. Reason (measured on Win11
//! 25H2 + Intel Arc): the dedicated counters read 0 for every instance on
//! that stack, while shared carries the real desktop traffic (~2.5 GB); on
//! NVIDIA cards dedicated dominates, so the sum matches the usual “VRAM”
//! reading. IDXGIAdapter3::QueryVideoMemoryInfo was evaluated as an
//! alternative and rejected: it reports the **calling process's** usage, not
//! the system-wide number a monitor needs (verified live: 0 while the shared
//! counter showed 2.5 GB).
//!
//! When a machine has no WDDM counters the widget simply renders without the
//! GPU series / column instead of failing.

use std::collections::HashMap;

use windows_sys::Win32::System::Performance::{
    PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW,
    PdhOpenQueryW, PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY,
};

/// PDH_MORE_DATA — the sizing call succeeded but the caller must allocate.
/// (0x800007D0 would be PDH_CSTATUS_NO_MACHINE — the old, wrong value that
/// kept every sample at 0 on this machine.)
const PDH_MORE_DATA: u32 = 0x8000_07D2;

/// One GPU sample: whole-GPU utilisation for the chart, per-PID utilisation
/// for the table column, and system-wide GPU memory totals/per-PID when
/// available.
#[derive(Debug, Default, Clone)]
pub struct GpuSample {
    /// Busiest (adapter, engine) 3D utilisation, 0..100.
    pub gpu_pct: f64,
    /// pid -> busiest engine utilisation (0..100), GPU-active processes only.
    pub per_pid_pct: HashMap<u32, f64>,
    /// System-wide GPU memory in use (dedicated + shared, MB); `None` when
    /// every memory source is unavailable.
    pub gpu_mem_used_mb: Option<f64>,
    /// pid -> GPU memory in use (dedicated + shared, MB).
    pub per_pid_gpu_mem_mb: HashMap<u32, f64>,
}

pub struct GpuSampler {
    query: PDH_HQUERY,
    util: PDH_HCOUNTER,
    adapter_mem: Option<PDH_HCOUNTER>,
    adapter_shared: Option<PDH_HCOUNTER>,
    proc_mem: Option<PDH_HCOUNTER>,
    proc_shared: Option<PDH_HCOUNTER>,
    /// NVIDIA-only memory source (totals + per-PID); preferred when present
    /// because the PDH dedicated counters read 0 on Win11 24H2 + NVIDIA.
    nvml: Option<crate::nvml_snapshot::NvmlSampler>,
}

/// Instance names look like
///   pid_1234_luid_0x00000000_0x0000E000_phys_0_eng_0_engtype_3D
/// Process-memory instances are `pid_..._luid_...`; adapter-memory instances
/// have no pid (they start at `luid_`).
fn parse_pid(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("pid_")?;
    let digits = rest.split('_').next()?;
    digits.parse().ok()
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
            let add = |path: &str| -> Option<PDH_HCOUNTER> {
                let wide: Vec<u16> = format!("\\{path}\0").encode_utf16().collect();
                let mut counter: PDH_HCOUNTER = std::ptr::null_mut();
                if PdhAddEnglishCounterW(query, wide.as_ptr(), 0, &mut counter) != 0 {
                    None
                } else {
                    Some(counter)
                }
            };
            let util = match add("GPU Engine(*)\\Utilization Percentage") {
                Some(c) => c,
                None => {
                    PdhCloseQuery(query);
                    return None;
                }
            };
            if PdhCollectQueryData(query) != 0 {
                PdhCloseQuery(query);
                return None;
            }
            // Memory counters are optional: obscure GPU stacks may ship the
            // engine counters but not the memory ones. Both segments are
            // needed — Intel Arc reports dedicated as 0 and puts everything
            // in shared.
            let adapter_mem = add("GPU Adapter Memory(*)\\Dedicated Usage");
            let adapter_shared = add("GPU Adapter Memory(*)\\Shared Usage");
            let proc_mem = add("GPU Process Memory(*)\\Dedicated Usage");
            let proc_shared = add("GPU Process Memory(*)\\Shared Usage");
            let nvml = crate::nvml_snapshot::NvmlSampler::new();
            Some(Self {
                query,
                util,
                adapter_mem,
                adapter_shared,
                proc_mem,
                proc_shared,
                nvml,
            })
        }
    }

    fn read_values(counter: PDH_HCOUNTER) -> Vec<(String, f64)> {
        unsafe {
            let mut size: u32 = 0;
            let mut count: u32 = 0;
            let rc = PdhGetFormattedCounterArrayW(
                counter,
                PDH_FMT_DOUBLE,
                &mut size,
                &mut count,
                std::ptr::null_mut(),
            );
            if rc != PDH_MORE_DATA || size == 0 || count == 0 {
                return Vec::new();
            }
            // u64 backing keeps the PDH_FMT_COUNTERVALUE_ITEM_W array 8-byte
            // aligned (a Vec<u8> only guarantees 1).
            let mut buf = vec![0u64; (size as usize).div_ceil(8)];
            let items = buf.as_mut_ptr() as *mut PDH_FMT_COUNTERVALUE_ITEM_W;
            let rc = PdhGetFormattedCounterArrayW(
                counter,
                PDH_FMT_DOUBLE,
                &mut size,
                &mut count,
                items,
            );
            if rc != 0 {
                return Vec::new();
            }
            let mut out = Vec::with_capacity(count as usize);
            for i in 0..count as usize {
                let item = &*items.add(i);
                if item.szName.is_null() || item.FmtValue.CStatus != 0 {
                    continue;
                }
                out.push((wide_to_string(item.szName), item.FmtValue.Anonymous.doubleValue));
            }
            out
        }
    }

    /// Current GPU snapshot. Returns 0 utilisation when no 3D instance is
    /// active this tick (an idle desktop has no engine counters at all, which
    /// must not be confused with "GPU unsupported" or the chart would blink in
    /// and out).
    pub fn sample(&mut self) -> GpuSample {
        unsafe {
            if PdhCollectQueryData(self.query) != 0 {
                return GpuSample::default();
            }
        }

        let mut out = GpuSample::default();
        // Whole-GPU series: sum every process instance of one (adapter,
        // engine), then take the busiest engine — adding every process
        // instance would double count.
        let mut groups: HashMap<String, f64> = HashMap::new();
        for (name, value) in Self::read_values(self.util) {
            if !name.contains("engtype_3D") {
                continue;
            }
            let key = name.splitn(3, '_').nth(2).unwrap_or(&name).to_string();
            *groups.entry(key).or_insert(0.0) += value;
            if let Some(pid) = parse_pid(&name) {
                let slot = out.per_pid_pct.entry(pid).or_insert(0.0);
                if value > *slot {
                    *slot = value; // busiest engine per process
                }
            }
        }
        out.gpu_pct = groups
            .values()
            .cloned()
            .fold(0.0f64, f64::max)
            .clamp(0.0, 100.0);

        // GPU memory, in order of preference:
        //   1. NVML — dedicated totals + per-PID, NVIDIA only (the PDH
        //      dedicated counters read 0 on Win11 24H2 + NVIDIA drivers).
        //   2. PDH dedicated + shared counters, summed per adapter — the
        //      system-wide number. On Intel Arc the dedicated half is 0 and
        //      shared carries everything, so the sum is what stays alive.
        if let Some(nvml) = self.nvml.as_mut() {
            if let Some(sample) = nvml.sample() {
                out.gpu_mem_used_mb = Some(sample.dedicated_used_mb);
                out.per_pid_gpu_mem_mb = sample.per_pid_dedicated_mb;
                return out;
            }
        }
        if let Some(counter) = self.adapter_mem {
            let dedicated: f64 = Self::read_values(counter)
                .into_iter()
                .map(|(_, v)| v)
                .sum();
            if dedicated > 0.0 {
                out.gpu_mem_used_mb = Some(dedicated / (1024.0 * 1024.0));
            }
        }
        if let Some(counter) = self.adapter_shared {
            let shared: f64 = Self::read_values(counter)
                .into_iter()
                .map(|(_, v)| v)
                .sum();
            if shared > 0.0 {
                *out.gpu_mem_used_mb.get_or_insert(0.0) += shared / (1024.0 * 1024.0);
            }
        }
        for counter in [self.proc_mem, self.proc_shared] {
            if let Some(counter) = counter {
                for (name, value) in Self::read_values(counter) {
                    if value <= 0.0 {
                        continue;
                    }
                    if let Some(pid) = parse_pid(&name) {
                        *out.per_pid_gpu_mem_mb.entry(pid).or_insert(0.0) +=
                            value / (1024.0 * 1024.0);
                    }
                }
            }
        }
        out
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
    fn parse_pid_from_instance_names() {
        assert_eq!(
            super::parse_pid("pid_1234_luid_0x00000000_0x0000E000_phys_0_eng_0_engtype_3D"),
            Some(1234)
        );
        assert_eq!(super::parse_pid("luid_0x00000000_0x0000E000_phys_0"), None);
        assert_eq!(super::parse_pid("pid_"), None);
    }

    #[test]
    #[ignore = "requires a GPU exposing WDDM performance counters"]
    fn counter_opens_and_samples() {
        let mut s = super::GpuSampler::new().expect("GPU counters unavailable");
        // First collect only sets the PDH baseline; sample twice so the
        // utilisation delta is real.
        let _baseline = s.sample();
        let v = s.sample();
        assert!((0.0..=100.0).contains(&v.gpu_pct), "out of range: {v:?}");
        // On Intel Arc (Win11 25H2) dedicated reads 0 but shared carries the
        // desktop; system-wide GPU memory must be present and plausible.
        if let Some(mb) = v.gpu_mem_used_mb {
            println!("system-wide GPU memory in use: {mb:.1} MB");
            assert!(mb > 0.0, "shared segment should be alive: {mb}");
            assert!(mb < 65536.0, "implausible: {mb} MB");
        }
    }
}
