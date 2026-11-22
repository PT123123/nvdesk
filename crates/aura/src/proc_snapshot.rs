//! Top-process CPU snapshot for the `proctop` desktop widget.
//!
//! One `NtQuerySystemInformation(SystemProcessInformation)` call per tick gives
//! every process's cumulative user/kernel CPU time and working-set size. We diff
//! those counters against the previous tick to get per-process CPU%, aggregate
//! same-named processes (chrome has a dozen) and return the top N as plain text.
//!
//! Deliberately light: no Raw Input probe, no PDH, no DWM timing. Those belong
//! to taskinformer's full diagnosis page, not a glance-at-the-desktop digest.

use std::collections::HashMap;
use std::time::Instant;

/// (cumulative user+kernel CPU time in 100ns ticks, working set in bytes)
type ProcCounters = HashMap<String, (u64, u64)>;

pub struct ProcTopSampler {
    prev: Option<ProcCounters>,
    prev_at: Option<Instant>,
}

impl ProcTopSampler {
    pub fn new() -> Self {
        Self { prev: None, prev_at: None }
    }

    /// Drop the baseline so the next `sample()` re-warms instead of diffing
    /// against a snapshot taken before a long disable/idle period.
    pub fn reset(&mut self) {
        self.prev = None;
        self.prev_at = None;
    }

    /// Sample and render at most `max_rows` processes. First call only builds
    /// the baseline and returns a warm-up line (CPU delta needs two snapshots).
    pub fn sample(&mut self, max_rows: usize) -> Option<String> {
        let now = Instant::now();
        let curr = query_process_counters()?;
        if curr.is_empty() {
            return None;
        }

        let (Some(prev), Some(prev_at)) = (self.prev.take(), self.prev_at.take()) else {
            self.prev = Some(curr);
            self.prev_at = Some(now);
            return Some("资源热点：采样中…".to_string());
        };

        let elapsed = now.duration_since(prev_at).as_secs_f64();
        self.prev = Some(curr.clone());
        self.prev_at = Some(now);
        if elapsed < 0.2 {
            return None;
        }

        let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).max(1) as f64;
        let mut rows: Vec<(String, f64, u64)> = Vec::new();
        for (name, &(cpu_ticks, ws)) in &curr {
            let prev_ticks = prev.get(name).map(|v| v.0).unwrap_or(0);
            let delta = cpu_ticks.saturating_sub(prev_ticks);
            // 100ns units → seconds → fraction of total system CPU capacity.
            let pct = (delta as f64 / 10_000_000.0) / elapsed / cores * 100.0;
            rows.push((name.clone(), pct, ws));
        }
        rows.sort_by(|a, b| b.1.total_cmp(&a.1));
        rows.truncate(max_rows);

        Some(format_proctop(&rows))
    }
}

impl Default for ProcTopSampler {
    fn default() -> Self {
        Self::new()
    }
}

/// Pure formatter — unit-testable without Win32. Each row: `name  NN%  working-set`.
pub fn format_proctop(rows: &[(String, f64, u64)]) -> String {
    if rows.is_empty() {
        return "资源热点：无进程数据".to_string();
    }
    let mut lines = Vec::with_capacity(rows.len() + 1);
    lines.push("资源热点 · CPU".to_string());
    for (name, pct, ws) in rows {
        let short: String = name.chars().take(18).collect();
        lines.push(format!("{}  {:.0}%  {}", short, pct, format_mem(*ws)));
    }
    lines.join("\n")
}

/// Bytes → compact human size (`830M`, `1.2G`). `0` when unknown.
pub fn format_mem(bytes: u64) -> String {
    if bytes == 0 {
        return "0".to_string();
    }
    let mb = bytes as f64 / (1024.0 * 1024.0);
    if mb >= 1024.0 {
        format!("{:.1}G", mb / 1024.0)
    } else {
        format!("{mb:.0}M")
    }
}

/// Walk the system process list once. Aggregates same-named processes so a
/// browser's 15 renderer processes collapse into one row.
#[cfg(windows)]
fn query_process_counters() -> Option<ProcCounters> {
    use windows_sys::Wdk::System::SystemInformation::{
        NtQuerySystemInformation, SystemProcessInformation,
    };
    use windows_sys::Win32::System::WindowsProgramming::SYSTEM_PROCESS_INFORMATION;

    const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC0000004u32 as i32;

    // 8-byte-aligned storage: the SPI structs contain pointers/64-bit fields.
    let mut words: Vec<u64> = vec![0; 256 * 1024 / 8];
    let mut attempts = 0;
    let mut needed: u32;
    loop {
        needed = 0;
        let status = unsafe {
            NtQuerySystemInformation(
                SystemProcessInformation,
                words.as_mut_ptr() as *mut core::ffi::c_void,
                (words.len() * 8) as u32,
                &mut needed,
            )
        };
        if status == 0 {
            break;
        }
        if status != STATUS_INFO_LENGTH_MISMATCH || attempts >= 3 {
            return None;
        }
        attempts += 1;
        // Grow to at least what NT reported, with headroom for a new process.
        let want_words = ((needed as usize).saturating_add(64 * 1024) / 8).max(words.len() * 2);
        words.resize(want_words, 0);
    }

    let base = words.as_ptr() as *const u8;
    let mut offset = 0usize;
    let mut out: ProcCounters = HashMap::new();
    let mut visited = 0usize;

    while offset + std::mem::size_of::<SYSTEM_PROCESS_INFORMATION>() <= words.len() * 8 {
        visited += 1;
        if visited > 4096 {
            break; // defensive: malformed chain must not spin forever
        }
        let spi = unsafe {
            (base.add(offset) as *const SYSTEM_PROCESS_INFORMATION).read_unaligned()
        };

        // ImageName is a UTF-16 buffer inside the same block. Empty name =
        // System Idle / System / Registry pseudo-processes — skip them.
        if spi.ImageName.Length > 0 && !spi.ImageName.Buffer.is_null() {
            let len = spi.ImageName.Length as usize / 2;
            let name_slice = unsafe { std::slice::from_raw_parts(spi.ImageName.Buffer, len) };
            let name = String::from_utf16_lossy(name_slice);
            if !name.is_empty() && name != "System Idle Process" {
                // Reserved1 layout (Win8+):
                //   [0..8]  WorkingSetPrivateSize
                //   [8..12] HardFaultCount, [12..16] ThreadsHighWatermark
                //   [16..24] CycleTime, [24..32] CreateTime
                //   [32..40] UserTime, [40..48] KernelTime   (100ns units)
                let read_i64 = |at: usize| -> u64 {
                    let mut b = [0u8; 8];
                    b.copy_from_slice(&spi.Reserved1[at..at + 8]);
                    u64::from_ne_bytes(b)
                };
                let cpu = read_i64(32).saturating_add(read_i64(40));
                let entry = out.entry(name).or_insert((0, 0));
                entry.0 = entry.0.saturating_add(cpu);
                entry.1 = entry.1.saturating_add(spi.WorkingSetSize as u64);
            }
        }

        if spi.NextEntryOffset == 0 {
            break;
        }
        offset = offset.saturating_add(spi.NextEntryOffset as usize);
    }

    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

#[cfg(not(windows))]
fn query_process_counters() -> Option<ProcCounters> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proctop_rows_are_rendered_in_given_order_with_human_sizes() {
        let rows = vec![
            ("chrome.exe".to_string(), 41.6, 830 * 1024 * 1024),
            ("MsMpEng.exe".to_string(), 12.0, 210 * 1024 * 1024),
            ("code.exe".to_string(), 3.4, 2 * 1024 * 1024 * 1024),
        ];
        let text = format_proctop(&rows);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "资源热点 · CPU");
        assert!(lines[1].starts_with("chrome.exe  42%  830M"));
        assert!(lines[2].starts_with("MsMpEng.exe  12%  210M"));
        assert!(lines[3].starts_with("code.exe  3%  2.0G"));
    }

    #[test]
    fn proctop_empty_and_long_names() {
        assert_eq!(format_proctop(&[]), "资源热点：无进程数据");
        let rows = vec![("a_very_long_process_name.exe".to_string(), 5.0, 0)];
        let text = format_proctop(&rows);
        assert!(text.contains("a_very_long_proces  5%  0"));
    }

    #[test]
    fn mem_units() {
        assert_eq!(format_mem(0), "0");
        assert_eq!(format_mem(512 * 1024 * 1024), "512M");
        assert_eq!(format_mem(1536 * 1024 * 1024), "1.5G");
    }
}
