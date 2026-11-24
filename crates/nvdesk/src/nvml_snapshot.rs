//! Dedicated-VRAM totals + per-process graphics memory via NVML.
//!
//! The PDH `\GPU (Process|Adapter) Memory(*)\Dedicated Usage` counters report
//! 0 for every instance on Win11 24H2 + NVIDIA drivers (verified with
//! Get-Counter), so the real numbers come from nvml.dll, which ships with the
//! NVIDIA driver. Everything is dynamically loaded; on machines without
//! NVIDIA (or without the DLL) the sampler is simply `None` and the proctop
//! widget renders without VRAM data — same graceful degradation as the PDH
//! path.

use std::collections::HashMap;

use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, LoadLibraryW};

const NVML_SUCCESS: i32 = 0;
const NVML_ERROR_INSUFFICIENT_SIZE: i32 = 7;

pub struct NvmlSample {
    /// Total dedicated VRAM in use (MB) across the first adapter.
    pub dedicated_used_mb: f64,
    /// pid -> dedicated VRAM in use (MB) for graphics (D3D/DWM) processes.
    pub per_pid_dedicated_mb: HashMap<u32, f64>,
}

pub struct NvmlSampler {
    /// Keep the library alive for the lifetime of the sampler.
    _lib: usize,
    device: usize,
    get_memory_info: usize,
    get_graphics_processes: usize,
}

impl NvmlSampler {
    /// `None` when nvml.dll is missing or NVML init fails.
    pub fn new() -> Option<Self> {
        unsafe {
            // nvml.dll lives in System32 with the driver; also accept a module
            // another component already loaded.
            let lib = load_library("nvml.dll")?;
            let init = get_proc(lib, "nvmlInit_v2")?;
            let handle_by_index = get_proc(lib, "nvmlDeviceGetHandleByIndex_v2")?;
            let get_memory_info = get_proc(lib, "nvmlDeviceGetMemoryInfo")?;
            let get_graphics_processes =
                get_proc(lib, "nvmlDeviceGetGraphicsRunningProcesses_v2")?;
            let shutdown = get_proc(lib, "nvmlShutdown");

            let init_fn: unsafe extern "C" fn() -> i32 = std::mem::transmute(init);
            if init_fn() != NVML_SUCCESS {
                return None;
            }
            let handle_fn: unsafe extern "C" fn(u32, *mut usize) -> i32 =
                std::mem::transmute(handle_by_index);
            let mut device: usize = 0;
            if handle_fn(0, &mut device) != NVML_SUCCESS || device == 0 {
                if let Some(shutdown) = shutdown {
                    let shutdown_fn: unsafe extern "C" fn() -> i32 =
                        std::mem::transmute(shutdown);
                    shutdown_fn();
                }
                return None;
            }
            Some(Self {
                _lib: lib,
                device,
                get_memory_info,
                get_graphics_processes,
            })
        }
    }

    /// Current VRAM snapshot. Returns `None` when NVML calls fail this tick
    /// (callers keep showing the last-known-good chart rather than dropping
    /// the series).
    pub fn sample(&mut self) -> Option<NvmlSample> {
        unsafe {
            // nvmlMemory_t { version, total, free, used } — u64 fields.
            #[repr(C)]
            struct NvmlMemory {
                version: u32,
                _pad: u32,
                total: u64,
                free: u64,
                used: u64,
            }
            let mem_fn: unsafe extern "C" fn(usize, *mut NvmlMemory) -> i32 =
                std::mem::transmute(self.get_memory_info);
            let mut mem = NvmlMemory {
                version: 0,
                _pad: 0,
                total: 0,
                free: 0,
                used: 0,
            };
            if mem_fn(self.device, &mut mem) != NVML_SUCCESS || mem.used == 0 {
                return None;
            }
            let mut out = NvmlSample {
                dedicated_used_mb: mem.used as f64 / (1024.0 * 1024.0),
                per_pid_dedicated_mb: HashMap::new(),
            };

            // nvmlProcessInfo_t { pid: u32, usedGpuMemory: u64 } (padded).
            #[repr(C)]
            #[derive(Clone, Copy)]
            struct NvmlProcessInfo {
                pid: u32,
                _pad: u32,
                used_gpu_memory: u64,
            }
            let proc_fn: unsafe extern "C" fn(usize, *mut u32, *mut NvmlProcessInfo) -> i32 =
                std::mem::transmute(self.get_graphics_processes);
            let mut count: u32 = 0;
            // First call with a null array reports the required count.
            let rc = proc_fn(self.device, &mut count, std::ptr::null_mut());
            if rc == NVML_ERROR_INSUFFICIENT_SIZE && count > 0 {
                let mut infos = vec![
                    NvmlProcessInfo {
                        pid: 0,
                        _pad: 0,
                        used_gpu_memory: 0
                    };
                    count as usize
                ];
                let mut capacity = count;
                if proc_fn(self.device, &mut capacity, infos.as_mut_ptr()) == NVML_SUCCESS {
                    for info in infos.iter().take(capacity as usize) {
                        if info.used_gpu_memory > 0 {
                            *out
                                .per_pid_dedicated_mb
                                .entry(info.pid)
                                .or_insert(0.0) += info.used_gpu_memory as f64 / (1024.0 * 1024.0);
                        }
                    }
                }
            }
            Some(out)
        }
    }
}

impl Drop for NvmlSampler {
    fn drop(&mut self) {
        unsafe {
            if let Some(shutdown) = get_proc(self._lib, "nvmlShutdown") {
                let shutdown_fn: unsafe extern "C" fn() -> i32 = std::mem::transmute(shutdown);
                shutdown_fn();
            }
        }
    }
}

pub(crate) fn load_library(name: &str) -> Option<usize> {
    unsafe {
        // Already loaded into the process (e.g. by the wgpu NV backend)?
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let existing = GetModuleHandleW(wide.as_ptr());
        if !existing.is_null() {
            return Some(existing as usize);
        }
        let loaded = LoadLibraryW(wide.as_ptr());
        if loaded.is_null() {
            None
        } else {
            Some(loaded as usize)
        }
    }
}

pub(crate) fn get_proc(lib: usize, name: &str) -> Option<usize> {
    use windows_sys::Win32::System::LibraryLoader::GetProcAddress;
    unsafe {
        let bytes: Vec<u8> = name.bytes().chain(std::iter::once(0)).collect();
        let ptr = GetProcAddress(lib as windows_sys::Win32::Foundation::HMODULE, bytes.as_ptr());
        if ptr.is_some() {
            Some(ptr.unwrap() as usize)
        } else {
            None
        }
    }
}
