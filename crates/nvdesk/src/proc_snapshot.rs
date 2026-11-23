//! Top-process CPU snapshot for the `proctop` desktop widget.
//!
//! One `NtQuerySystemInformation(SystemProcessInformation)` call per tick gives
//! every process's cumulative user/kernel CPU time, working-set size, thread and
//! handle counts plus I/O transfer bytes. We diff those against the previous tick
//! to get per-process rates, keep a short system history and render the panel as
//! plain text — the engine only paints strings, so the Taskinformer-style graphs
//! are Unicode sparklines / block bars (see `sparkline`, `bar_cell`).
//!
//! Deliberately light: no Raw Input probe, no PDH, no DWM timing. Those belong
//! to taskinformer's full diagnosis page, not a glance-at-the-desktop digest.

use std::collections::HashMap;
use std::time::Instant;

#[cfg(windows)]
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

/// Samples kept per sparkline (one per refresh tick).
pub const CHART_CELLS: usize = 30;

/// One process row rendered by the widget.
#[derive(Debug, Clone)]
pub struct ProcRow {
    pub name: String,
    pub cpu: f64,
    /// read+written bytes per second, diffed between ticks
    pub io: f64,
    pub ws: u64,
    /// Taskinformer-style class; the engine prints its short label.
    pub category: ProcCategory,
    /// Ranking value: cpu% + memory% of physical RAM + disk MB/s.
    pub score: f64,
    /// OS thread / handle counts of that image, shown as extra table columns.
    pub threads: u32,
    pub handles: u32,
    /// OS process id — the card's context menu acts on it (end task).
    pub pid: u32,
    /// Full image path (empty when it could not be resolved).
    pub image_path: String,
}

/// Taskinformer's big-hitters categories, in the engine's label order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcCategory {
    User = 0,
    Service = 1,
    Desktop = 2,
    Kernel = 3,
    Compressed = 4,
}

/// Name → category, following taskinformer's mapping (only the frequent
/// images are enumerated; everything else is a user process).
pub fn category_of(name: &str) -> ProcCategory {
    const KERNEL: &[&str] = &[
        "system", "registry", "idle", "secure system", "memory compression", "memcompression",
        "csrss.exe", "smss.exe", "wininit.exe", "ntoskrnl.exe", "system idle process",
    ];
    const SERVICE: &[&str] = &[
        "services.exe", "lsass.exe", "winlogon.exe", "svchost.exe", "spoolsv.exe",
        "searchindexer.exe", "msmpeng.exe", "audiodg.exe", "fontdrvhost.exe", "dllhost.exe",
        "wudfhost.exe", "securityhealthservice.exe", "runtimebroker.exe", "nissrv.exe",
    ];
    const DESKTOP: &[&str] = &[
        "explorer.exe", "dwm.exe", "startmenuexperiencehost.exe", "shellexperiencehost.exe",
        "searchhost.exe", "textinputhost.exe", "nvdesk.exe", "wallpaper-engine.exe",
        "taskinformer.exe", "sihost.exe", "ctfmon.exe",
    ];
    let lower = name.to_ascii_lowercase();
    if lower.starts_with("memory compression") || lower == "memcompression" {
        return ProcCategory::Compressed;
    }
    if KERNEL.contains(&lower.as_str()) {
        return ProcCategory::Kernel;
    }
    if DESKTOP.contains(&lower.as_str()) {
        return ProcCategory::Desktop;
    }
    if SERVICE.contains(&lower.as_str()) {
        return ProcCategory::Service;
    }
    ProcCategory::User
}

/// One table row as sent to the engine (NV_PROCTOP_ROW). The engine owns the
/// painting, so the daemon only ships numbers plus a category id.
#[derive(Debug, Clone)]
pub struct ProcTopRow {
    pub name: String,
    pub category: i32,
    /// Top row of the ranking gets the hot-row tint.
    pub hot: bool,
    pub cpu: f64,
    pub mem_mb: f64,
    pub disk_kbps: f64,
    pub score: f64,
    pub threads: u32,
    pub handles: u32,
    /// OS process id + full image path: the card's detail line shows them and
    /// the context menu acts on them (end task / open file location).
    pub pid: u32,
    pub image_path: String,
}

/// pid -> (image name, cumulative user+kernel CPU 100ns, working set, threads,
/// handles, cumulative read+write transfer bytes)
type ProcCounters = HashMap<u32, (String, u64, u64, u32, u32, u64)>;

/// Chart series handed to the engine (0..1000 = fraction of the chart height,
/// oldest first), plus a severity per series (0 = normal, 1 = over the warn
/// threshold, 2 = critical). The engine draws them as vector area charts and
/// recolours line/label by severity, so thresholds live only here.
#[derive(Debug, Default, Clone)]
pub struct ProcTopGraphs {
    pub cpu: Vec<u16>,
    pub mem: Vec<u16>,
    pub gpu: Vec<u16>,
    pub disk: Vec<u16>,
    /// Indexed like the series above: CPU, MEM, GPU, DSK.
    pub levels: [i32; 4],
    /// Ranking rows, hot row first (the engine paints the table).
    pub rows: Vec<ProcTopRow>,
    /// Header strip: everything the engine paints as icons + gauges instead
    /// of text lines.
    pub stat: ProcTopStat,
    /// Per-core CPU load in percent (one entry per logical processor).
    pub core_load: Vec<u8>,
}

/// Header numbers for the icon/gauge strip (NV_PROCTOP_STAT).
#[derive(Debug, Default, Clone)]
pub struct ProcTopStat {
    pub procs: u32,
    pub threads: u32,
    pub handles: u32,
    pub cpu: f64,
    pub mem_used_mb: f64,
    pub mem_total_mb: f64,
    pub gpu_pct: Option<f64>,
    pub disk_kbps: f64,
    pub net_in_kbps: f64,
    pub net_out_kbps: f64,
    pub levels: [i32; 3],
    pub disk_total_mb: u64,
    pub disk_free_mb: u64,
    pub commit_used_mb: u64,
    pub commit_total_mb: u64,
    pub uptime_sec: u64,
}

// Warn/critical thresholds in percent. Keep the CPU bar and the chart colour
// in sync by deriving both from the same numbers.
const CPU_WARN: f64 = 60.0;
const CPU_CRIT: f64 = 85.0;
const MEM_WARN: f64 = 80.0;
const MEM_CRIT: f64 = 92.0;
const GPU_WARN: f64 = 70.0;
const GPU_CRIT: f64 = 90.0;

fn severity(value: f64, warn: f64, crit: f64) -> i32 {
    if value >= crit {
        2
    } else if value >= warn {
        1
    } else {
        0
    }
}

/// Scales a history window to 0..1000. `absolute_max` keeps CPU/memory on a
/// fixed 0..100% axis; `None` auto-scales to the window peak (disk I/O, which
/// has no meaningful ceiling).
fn graph_values(hist: &[f64], absolute_max: Option<f64>) -> Vec<u16> {
    let scale = match absolute_max {
        Some(m) => m,
        None => hist.iter().cloned().fold(0.0_f64, f64::max),
    };
    hist.iter()
        .map(|v| {
            if scale <= 0.0 {
                0
            } else {
                ((v / scale).clamp(0.0, 1.0) * 1000.0).round() as u16
            }
        })
        .collect()
}

pub struct ProcTopSampler {
    prev: Option<ProcCounters>,
    prev_at: Option<Instant>,
    net: Option<(u64, u64)>,
    gpu: Option<crate::gpu_snapshot::GpuSampler>,
    /// Previous per-core kernel/user/idle counters for the per-core graph.
    core_prev: Option<Vec<(i64, i64, i64)>>,
    cpu_hist: Vec<f64>,
    mem_hist: Vec<f64>,
    gpu_hist: Vec<f64>,
    disk_hist: Vec<f64>,
    /// (PID, process name) → full image path. `NtQuerySystemInformation` only
    /// exposes the file NAME, so the card's detail line and "打开文件位置"
    /// need the full path — resolved once per process and cached. The name is
    /// part of the key because Windows recycles PIDs: a reused PID must not
    /// inherit the previous process's path.
    image_paths: HashMap<(u32, String), String>,
}

impl ProcTopSampler {
    pub fn new() -> Self {
        Self {
            prev: None,
            prev_at: None,
            net: None,
            gpu: crate::gpu_snapshot::GpuSampler::new(),
            core_prev: None,
            cpu_hist: Vec::new(),
            mem_hist: Vec::new(),
            gpu_hist: Vec::new(),
            disk_hist: Vec::new(),
            image_paths: HashMap::new(),
        }
    }

    /// Drop the baseline so the next `sample()` re-warms instead of diffing
    /// against a snapshot taken before a long disable/idle period.
    pub fn reset(&mut self) {
        self.prev = None;
        self.prev_at = None;
        self.core_prev = None;
        self.net = None;
        self.cpu_hist.clear();
        self.mem_hist.clear();
        self.gpu_hist.clear();
        self.disk_hist.clear();
    }

    /// Full image path of a process, cached per (PID, name).
    ///
    /// `NtQuerySystemInformation` exposes only the file NAME (verified on
    /// Win11: the ImageName is "explorer.exe", not a path), so the card's
    /// detail line and "打开文件位置" need `QueryFullProcessImageNameW`.
    /// The name joins the key because Windows recycles PIDs — a recycled PID
    /// running a different image must re-resolve instead of showing a stale
    /// path.
    #[cfg(windows)]
    fn image_path_of(&mut self, pid: u32, name: &str) -> String {
        let key = (pid, name.to_string());
        if let Some(path) = self.image_paths.get(&key) {
            return path.clone();
        }
        let path = query_image_path(pid).unwrap_or_default();
        self.image_paths.insert(key, path.clone());
        path
    }

    #[cfg(not(windows))]
    fn image_path_of(&mut self, _pid: u32, _name: &str) -> String {
        String::new()
    }

    /// Per-core CPU load (0..100) from the kernel's per-processor counters.
    /// Empty when the query fails; the first call only seeds the baseline.
    fn core_percentages(&mut self) -> Vec<u8> {
        use windows_sys::Wdk::System::SystemInformation::{
            NtQuerySystemInformation, SystemProcessorPerformanceInformation,
        };

        #[repr(C)]
        #[derive(Clone, Copy, Default)]
        struct ProcessorPerf {
            idle: i64,
            kernel: i64,
            user: i64,
            dpc: i64,
            interrupt: i64,
            interrupt_count: u32,
            _pad: u32,
        }

        let mut buf = vec![ProcessorPerf::default(); 256];
        let mut needed = 0u32;
        let status = unsafe {
            NtQuerySystemInformation(
                SystemProcessorPerformanceInformation,
                buf.as_mut_ptr() as *mut core::ffi::c_void,
                (buf.len() * std::mem::size_of::<ProcessorPerf>()) as u32,
                &mut needed,
            )
        };
        if status != 0 {
            return Vec::new();
        }
        let n = ((needed as usize) / std::mem::size_of::<ProcessorPerf>()).min(buf.len());
        if n == 0 {
            return Vec::new();
        }
        let cur: Vec<(i64, i64, i64)> =
            buf[..n].iter().map(|p| (p.idle, p.kernel, p.user)).collect();
        let out = match self.core_prev.as_ref().filter(|prev| prev.len() == n) {
            Some(prev) => cur
                .iter()
                .enumerate()
                .map(|(i, &(idle, kernel, user))| {
                    let (prev_idle, prev_kernel, prev_user) = prev[i];
                    // KernelTime already includes IdleTime.
                    let total = (kernel - prev_kernel) + (user - prev_user);
                    let busy = total - (idle - prev_idle);
                    if total > 0 {
                        ((busy.max(0) as f64) * 100.0 / total as f64).round() as u8
                    } else {
                        0
                    }
                })
                .collect(),
            None => vec![0u8; n],
        };
        self.core_prev = Some(cur);
        out
    }

    /// Sample and render at most `max_rows` processes. First call only builds
    /// the baseline and returns a warm-up line (CPU delta needs two snapshots).
    pub fn sample(&mut self, max_rows: usize, refresh_sec: u64) -> Option<(String, ProcTopGraphs)> {
        let now = Instant::now();
        let curr = query_process_counters()?;
        if curr.is_empty() {
            return None;
        }
        let total = curr.len();

        let (Some(prev), Some(prev_at)) = (self.prev.take(), self.prev_at.take()) else {
            self.prev = Some(curr);
            self.prev_at = Some(now);
            self.net = network_counters();
            return Some((
                format!("资源热点 · {total} 进程\n采样中…"),
                ProcTopGraphs::default(),
            ));
        };

        let elapsed = now.duration_since(prev_at).as_secs_f64();
        self.prev = Some(curr.clone());
        self.prev_at = Some(now);
        if elapsed < 0.2 {
            return None;
        }

        let (mem_used, mem_total) = system_memory();
        let core_load = self.core_percentages();

        let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).max(1) as f64;
        let mut rows: Vec<ProcRow> = Vec::new();
        let mut busy_ticks = 0u64;
        let mut io_bytes = 0u64;
        let mut threads_total = 0u64;
        let mut handles_total = 0u64;
        for (pid, &(ref name, cpu_ticks, ws, threads, handles, io_ticks)) in &curr {
            threads_total = threads_total.saturating_add(threads as u64);
            handles_total = handles_total.saturating_add(handles as u64);
            // Only diff against a previous sample of the same process. PIDs can
            // be recycled, so a name mismatch restarts the baseline instead of
            // reporting a bogus CPU spike.
            let prev_entry = prev.get(pid).filter(|(prev_name, ..)| prev_name == name);
            let prev_ticks = prev_entry.map(|v| v.1).unwrap_or(0);
            let prev_io = prev_entry.map(|v| v.5).unwrap_or(0);
            let delta = cpu_ticks.saturating_sub(prev_ticks);
            let io_delta = io_ticks.saturating_sub(prev_io);
            busy_ticks = busy_ticks.saturating_add(delta);
            io_bytes = io_bytes.saturating_add(io_delta);
            // 100ns units → seconds → fraction of total system CPU capacity.
            let pct = (delta as f64 / 10_000_000.0) / elapsed / cores * 100.0;
            let io_bps = io_delta as f64 / elapsed;
            // Taskinformer's ranking: one CPU percent and one percent of
            // physical memory each count 1 point; disk MB/s also counts 1 per
            // MB/s, so a 40 MB/s process outranks an idle one like a 40% row.
            let mem_share = if mem_total > 0 {
                ws as f64 * 100.0 / mem_total as f64
            } else {
                0.0
            };
            rows.push(ProcRow {
                name: name.clone(),
                cpu: pct,
                io: io_bps,
                ws,
                category: category_of(name),
                score: pct + mem_share + io_bps / (1024.0 * 1024.0),
                threads,
                handles,
                pid: *pid,
                image_path: String::new(),
            });
        }
        rows.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| b.cpu.total_cmp(&a.cpu)));
        rows.truncate(max_rows);
        // Full image paths for the rows that are actually shown: resolving
        // them for all 350 processes would be 350 OpenProcess calls per tick.
        self.image_paths
            .retain(|(pid, name), _| curr.get(pid).is_some_and(|(curr_name, ..)| curr_name == name));
        for row in rows.iter_mut() {
            if row.image_path.is_empty() {
                row.image_path = self.image_path_of(row.pid, &row.name);
            }
        }

        // Sum of all process deltas / total capacity ≈ system CPU busy. This
        // avoids another kernel query and stays consistent with the rows.
        let sys_cpu = (busy_ticks as f64 / 10_000_000.0) / elapsed / cores * 100.0;
        let mem_pct = if mem_total > 0 {
            mem_used as f64 * 100.0 / mem_total as f64
        } else {
            0.0
        };
        let disk_bps = io_bytes as f64 / elapsed;
        let (disk_total, disk_free) = system_storage();
        let (commit_used, commit_total) = commit_charge();

        let net_now = network_counters();
        let (net_in, net_out) = match (net_now, self.net) {
            (Some((i, o)), Some((prev_in, prev_out))) => (
                i.saturating_sub(prev_in) as f64 / elapsed,
                o.saturating_sub(prev_out) as f64 / elapsed,
            ),
            _ => (0.0, 0.0),
        };
        self.net = net_now;

        push_history(&mut self.cpu_hist, sys_cpu);
        push_history(&mut self.mem_hist, mem_pct);
        push_history(&mut self.disk_hist, disk_bps);
        // PDH samples are their own baseline/delta; `None` only when the
        // machine has no WDDM GPU counters at all (the series is hidden then).
        let gpu_pct = self.gpu.as_mut().map(|g| g.sample());
        if let Some(v) = gpu_pct {
            push_history(&mut self.gpu_hist, v);
        }

        let cpu_level = severity(sys_cpu, CPU_WARN, CPU_CRIT);
        let mem_level = severity(mem_pct, MEM_WARN, MEM_CRIT);
        let gpu_level = gpu_pct.map(|v| severity(v, GPU_WARN, GPU_CRIT)).unwrap_or(0);

        let snapshot = ProcTopSnapshot {
            rows: &rows,
            total,
            sys_cpu,
            mem_used,
            mem_total,
            gpu_pct,
            threads: threads_total,
            handles: handles_total,
            disk_bps,
            disk_total_mb: disk_total / (1024 * 1024),
            disk_free_mb: disk_free / (1024 * 1024),
            commit_used_mb: commit_used / (1024 * 1024),
            commit_total_mb: commit_total / (1024 * 1024),
            uptime_sec: system_uptime_sec(),
            net_in_bps: net_in,
            net_out_bps: net_out,
            refresh_sec,
            levels: [cpu_level, mem_level, gpu_level, 0],
        };
        let graphs = ProcTopGraphs {
            cpu: graph_values(&self.cpu_hist, Some(100.0)),
            mem: graph_values(&self.mem_hist, Some(100.0)),
            gpu: if gpu_pct.is_some() {
                graph_values(&self.gpu_hist, Some(100.0))
            } else {
                Vec::new()
            },
            disk: graph_values(&self.disk_hist, None),
            levels: [cpu_level, mem_level, gpu_level, 0],
            core_load,
            rows: rows
                .iter()
                .enumerate()
                .map(|(i, r)| ProcTopRow {
                    name: r.name.clone(),
                    category: r.category as i32,
                    hot: i == 0,
                    cpu: r.cpu,
                    mem_mb: r.ws as f64 / (1024.0 * 1024.0),
                    disk_kbps: r.io / 1024.0,
                    score: r.score,
                    threads: r.threads,
                    handles: r.handles,
                    pid: r.pid,
                    image_path: r.image_path.clone(),
                })
                .collect(),
            stat: ProcTopStat {
                procs: total as u32,
                threads: threads_total as u32,
                handles: handles_total as u32,
                cpu: sys_cpu,
                mem_used_mb: mem_used as f64 / (1024.0 * 1024.0),
                mem_total_mb: mem_total as f64 / (1024.0 * 1024.0),
                gpu_pct,
                disk_kbps: disk_bps / 1024.0,
                net_in_kbps: net_in / 1024.0,
                net_out_kbps: net_out / 1024.0,
                levels: [cpu_level, mem_level, gpu_level],
                disk_total_mb: disk_total / (1024 * 1024),
                disk_free_mb: disk_free / (1024 * 1024),
                commit_used_mb: commit_used / (1024 * 1024),
                commit_total_mb: commit_total / (1024 * 1024),
                uptime_sec: system_uptime_sec(),
            },
        };
        Some((format_proctop(&snapshot), graphs))
    }
}

fn push_history(hist: &mut Vec<f64>, value: f64) {
    if hist.len() == CHART_CELLS {
        hist.remove(0);
    }
    hist.push(value);
}

/// Full image path of a process via `QueryFullProcessImageNameW`.
#[cfg(windows)]
fn query_image_path(pid: u32) -> Option<String> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let mut buffer = [0u16; 1024];
        let mut len = buffer.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, 0, buffer.as_mut_ptr(), &mut len);
        CloseHandle(handle);
        if ok == 0 || len == 0 {
            return None;
        }
        Some(String::from_utf16_lossy(&buffer[..len as usize]))
    }
}

/// Network counters live at the crate root (shared with the network widget).
#[cfg(windows)]
fn network_counters() -> Option<(u64, u64)> {
    crate::network_counters()
}

#[cfg(not(windows))]
fn network_counters() -> Option<(u64, u64)> {
    None
}

impl Default for ProcTopSampler {
    fn default() -> Self {
        Self::new()
    }
}

/// Everything one panel update needs: rows, system totals and chart history.
pub struct ProcTopSnapshot<'a> {
    pub rows: &'a [ProcRow],
    pub total: usize,
    pub sys_cpu: f64,
    pub mem_used: u64,
    pub mem_total: u64,
    /// `None` when the machine has no WDDM GPU counters.
    pub gpu_pct: Option<f64>,
    pub threads: u64,
    pub handles: u64,
    pub disk_bps: f64,
    /// System-drive capacity in MB: (total, free). 0 when unavailable.
    pub disk_total_mb: u64,
    pub disk_free_mb: u64,
    /// Commit charge in MB: (used, limit). 0 when unavailable.
    pub commit_used_mb: u64,
    pub commit_total_mb: u64,
    /// System uptime in seconds.
    pub uptime_sec: u64,
    pub net_in_bps: f64,
    pub net_out_bps: f64,
    pub refresh_sec: u64,
    /// Severity per series (CPU, MEM, GPU, DSK): 0 normal, 1 warn, 2 critical.
    pub levels: [i32; 4],
}

/// Bytes/s → `1.2G/s` / `830K/s`, for compact log/format helpers.
pub fn format_rate(bytes_per_sec: f64) -> String {
    format_rate_bare(bytes_per_sec) + "/s"
}

/// Bytes/s → compact cell-friendly `1.2G` / `830K`, for table columns.
fn format_rate_bare(bytes_per_sec: f64) -> String {
    const K: f64 = 1024.0;
    const M: f64 = K * 1024.0;
    const G: f64 = M * 1024.0;
    let b = bytes_per_sec.max(0.0);
    if b >= G {
        format!("{:.1}G", b / G)
    } else if b >= M {
        format!("{:.1}M", b / M)
    } else if b >= K {
        let k = b / K;
        // Keep one decimal for sub-10K rates so 1536 B/s reads 1.5K, not 2K.
        if k >= 10.0 {
            format!("{k:.0}K")
        } else {
            format!("{k:.1}K")
        }
    } else if b >= 1.0 {
        format!("{b:.0}B")
    } else {
        "0".to_string()
    }
}

/// `4812` → `4,812`; thread/handle totals are large enough to be unreadable
/// without grouping.
fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// The engine paints the whole panel from `ProcTopGraphs`: only the title
/// stays text, everything else is icons, gauges, the ranking table and charts.
pub fn format_proctop(_s: &ProcTopSnapshot<'_>) -> String {
    "资源热点".to_string()
}

/// (used, total) physical memory in bytes. (0, 0) when unavailable.
#[cfg(windows)]
fn system_memory() -> (u64, u64) {
    let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    if unsafe { GlobalMemoryStatusEx(&mut status) } == 0 {
        return (0, 0);
    }
    (
        status.ullTotalPhys.saturating_sub(status.ullAvailPhys),
        status.ullTotalPhys,
    )
}

/// System-drive capacity in bytes: (total, free). (0, 0) when unavailable.
#[cfg(windows)]
fn system_storage() -> (u64, u64) {
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let root: Vec<u16> = "C:\\\0".encode_utf16().collect();
    let (mut free_to_caller, mut total, mut free) = (0u64, 0u64, 0u64);
    let ok = unsafe {
        GetDiskFreeSpaceExW(root.as_ptr(), &mut free_to_caller, &mut total, &mut free)
    };
    if ok == 0 {
        (0, 0)
    } else {
        (total, free)
    }
}

/// Commit charge in bytes: (used, limit). (0, 0) when unavailable.
#[cfg(windows)]
fn commit_charge() -> (u64, u64) {
    let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    if unsafe { GlobalMemoryStatusEx(&mut status) } == 0 {
        return (0, 0);
    }
    let used = status
        .ullTotalPageFile
        .saturating_sub(status.ullAvailPageFile);
    (used, status.ullTotalPageFile)
}

/// Seconds since boot.
#[cfg(windows)]
fn system_uptime_sec() -> u64 {
    unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount64() / 1000 }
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
            let pid = spi.UniqueProcessId as usize as u32;
            if pid != 0 && !name.is_empty() && name != "System Idle Process" {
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
                // Reserved7 mirrors the documented tail of the struct:
                //   [0..3] read/write/other operation counts,
                //   [3..6] read/write/other transfer counts (bytes).
                let io = spi.Reserved7[3].max(0) as u64 + spi.Reserved7[4].max(0) as u64;
                out.insert(
                    pid,
                    (
                        name,
                        cpu,
                        spi.WorkingSetSize as u64,
                        spi.NumberOfThreads,
                        spi.HandleCount,
                        io,
                    ),
                );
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

    fn row(name: &str, cpu: f64, ws: u64, score: f64) -> ProcRow {
        ProcRow {
            name: name.to_string(),
            cpu,
            io: 0.0,
            ws,
            category: category_of(name),
            score,
            threads: 8,
            handles: 120,
            pid: 1234,
            image_path: String::new(),
        }
    }

    const CPU_HIST: [f64; 4] = [10.0, 20.0, 30.0, 20.0];

    fn snapshot<'a>(rows: &'a [ProcRow]) -> ProcTopSnapshot<'a> {
        ProcTopSnapshot {
            rows,
            total: rows.len(),
            sys_cpu: 23.0,
            mem_used: 18 * 1024 * 1024 * 1024,
            mem_total: 32 * 1024 * 1024 * 1024,
            gpu_pct: Some(41.0),
            threads: 4812,
            handles: 21003,
            disk_bps: 1.5 * 1024.0 * 1024.0,
            disk_total_mb: 953_674,
            disk_free_mb: 341_220,
            commit_used_mb: 28_600,
            commit_total_mb: 65_536,
            uptime_sec: 3 * 86_400 + 4 * 3600,
            net_in_bps: 2.1 * 1024.0 * 1024.0,
            net_out_bps: 180.0 * 1024.0,
            refresh_sec: 5,
            levels: [0, 0, 0, 0],
        }
    }

    #[test]
    fn proctop_text_is_only_the_title_now() {
        let rows = vec![row("chrome.exe", 41.6, 830 * 1024 * 1024, 52.2)];
        assert_eq!(format_proctop(&snapshot(&rows)), "资源热点");
        assert_eq!(format_proctop(&snapshot(&[])), "资源热点");
    }

    #[test]
    fn severity_thresholds() {
        assert_eq!(severity(10.0, 60.0, 85.0), 0);
        assert_eq!(severity(60.0, 60.0, 85.0), 1);
        assert_eq!(severity(84.9, 60.0, 85.0), 1);
        assert_eq!(severity(85.0, 60.0, 85.0), 2);
    }

    #[test]
    fn graph_series_are_scaled_to_the_engine_axis() {
        // CPU/memory use a fixed 0..100 axis, disk auto-scales to the window.
        assert_eq!(graph_values(&CPU_HIST, Some(100.0)), vec![100, 200, 300, 200]);
        assert_eq!(graph_values(&[0.0; 3], Some(100.0)), vec![0, 0, 0]);
        assert_eq!(graph_values(&[10.0, 40.0, 20.0], None), vec![250, 1000, 500]);
        assert_eq!(graph_values(&[], None), Vec::<u16>::new());
    }

    #[test]
    #[ignore = "requires a live Windows process list"]
    fn live_process_query_returns_rows() {
        let curr = query_process_counters().expect("process query");
        assert!(curr.len() > 10, "only {} processes", curr.len());
        assert!(curr.values().any(|(name, ..)| !name.is_empty()));
        let (used, total) = system_memory();
        assert!(total > 0 && used <= total);
    }

    #[test]
    fn categories_follow_taskinformer() {
        assert_eq!(category_of("System"), ProcCategory::Kernel);
        assert_eq!(category_of("csrss.exe"), ProcCategory::Kernel);
        assert_eq!(category_of("Memory Compression"), ProcCategory::Compressed);
        assert_eq!(category_of("explorer.exe"), ProcCategory::Desktop);
        assert_eq!(category_of("wallpaper-engine.exe"), ProcCategory::Desktop);
        assert_eq!(category_of("svchost.exe"), ProcCategory::Service);
        assert_eq!(category_of("chrome.exe"), ProcCategory::User);
    }

    #[test]
    fn rates_and_totals_format_compactly() {
        assert_eq!(format_rate(0.0), "0/s");
        assert_eq!(format_rate(1536.0), "1.5K/s");
        assert_eq!(format_rate(12.0 * 1024.0 * 1024.0), "12.0M/s");
        assert_eq!(format_rate_bare(2.2 * 1024.0 * 1024.0), "2.2M");
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(21003), "21,003");
    }

    #[test]
    fn mem_units() {
        assert_eq!(format_mem(0), "0");
        assert_eq!(format_mem(512 * 1024 * 1024), "512M");
        assert_eq!(format_mem(1536 * 1024 * 1024), "1.5G");
    }
}
