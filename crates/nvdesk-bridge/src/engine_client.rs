//! Named-pipe client to wallpaper-engine.exe plus its process lifecycle.
//!
//! Design (report route B): the daemon owns the engine as a child process.
//! Commands are fixed-size `NvCmd` messages; `NV_QUERY_STATS` gets one
//! `NvStats` back. Broken pipes are transparently reconnected once before an
//! error surfaces.

#![cfg(windows)]

use crate::abi::{NvCmd, NvStats, NV_EXIT};
use anyhow::{anyhow, bail, Context, Result};
use std::fs::File;
use std::io::{Read, Write};
use std::os::windows::io::{FromRawHandle, RawHandle};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{CreateFileW, OPEN_EXISTING};
use windows_sys::Win32::System::Threading::{
    CreateProcessW, OpenProcess, PROCESS_CREATION_FLAGS, PROCESS_INFORMATION,
    PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, STARTUPINFOW, STARTF_USESHOWWINDOW,
    TerminateProcess, WaitForSingleObject, CREATE_NO_WINDOW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

const PIPE_NAME: &[u16] = &[
    b'\\' as u16, b'\\' as u16, b'.' as u16, b'\\' as u16, b'p' as u16, b'i' as u16,
    b'p' as u16, b'e' as u16, b'\\' as u16, b'n' as u16, b'v' as u16, b'd' as u16,
    b'e' as u16, b's' as u16, b'k' as u16, b'-' as u16, b'e' as u16, b'n' as u16,
    b'g' as u16, b'i' as u16, b'n' as u16, b'e' as u16, 0,
];

/// Where the engine executable is expected: next to the daemon binary.
pub fn engine_executable() -> PathBuf {
    if let Ok(override_path) = std::env::var("NVDESK_ENGINE_PATH") {
        return PathBuf::from(override_path);
    }
    let mut path = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("."));
    path.set_file_name("wallpaper-engine.exe");
    path
}

struct PipeFile(File);

impl PipeFile {
    fn connect() -> Result<Self> {
        Self::try_connect().map_err(|_| anyhow!("engine pipe not available"))
    }

    /// Connect and report the raw Win32 error instead of a generic failure.
    /// The caller needs to tell "no engine at all" (ERROR_FILE_NOT_FOUND) from
    /// "the engine is alive but busy" (ERROR_PIPE_BUSY).
    fn try_connect() -> Result<Self, u32> {
        let handle = unsafe {
            CreateFileW(
                PIPE_NAME.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                                0,
                std::ptr::null(),
                OPEN_EXISTING,
                                0,
                std::ptr::null_mut(),
            )
        };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(unsafe { GetLastError() });
        }
        // SAFETY: handle is an owned pipe handle from CreateFileW.
        Ok(PipeFile(unsafe { File::from_raw_handle(handle as RawHandle) }))
    }

    fn send(&mut self, cmd: &NvCmd) -> Result<()> {
        let bytes = unsafe {
            std::slice::from_raw_parts(cmd as *const NvCmd as *const u8, size_of::<NvCmd>())
        };
        // A single `write` = a single WriteFile = a single pipe message.
        let n = self.0.write(bytes)?;
        if n != size_of::<NvCmd>() {
            bail!("short pipe write: {n}/{}", size_of::<NvCmd>());
        }
        Ok(())
    }

    fn recv_stats(&mut self) -> Result<NvStats> {
        let mut buf = [0u8; size_of::<NvStats>()];
        self.0.read_exact(&mut buf)?;
        // SAFETY: NvStats is POD and buf is exactly size_of::<NvStats>.
        Ok(unsafe { std::ptr::read(buf.as_ptr() as *const NvStats) })
    }
}

/// Handle to the (optional) engine child process + its current pipe session.
pub struct EngineClient {
    engine_path: PathBuf,
    pipe: Option<PipeFile>,
    child_pid: Option<u32>,
    /// `shutdown()` already ran; keeps the exit path idempotent.
    shut_down: bool,
}

impl EngineClient {
    pub fn new() -> Self {
        Self {
            engine_path: engine_executable(),
            pipe: None,
            child_pid: None,
            shut_down: false,
        }
    }

    pub fn engine_path(&self) -> &std::path::Path {
        &self.engine_path
    }

    /// Try the pipe; if it is not up, spawn the engine and poll for it.
    pub fn ensure_running(&mut self) -> Result<()> {
        if self.pipe.is_some() {
            return Ok(());
        }
        if let Ok(pipe) = PipeFile::connect() {
            self.pipe = Some(pipe);
            return Ok(());
        }
        if !self.engine_path.is_file() {
            bail!(
                "engine executable not found at {}",
                self.engine_path.display()
            );
        }
        self.spawn_engine()?;
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            if let Ok(pipe) = PipeFile::connect() {
                self.pipe = Some(pipe);
                info!(pid = ?self.child_pid, "engine pipe connected");
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(150));
        }
        bail!("engine pipe did not come up within 8s");
    }

    fn spawn_engine(&mut self) -> Result<()> {
        if self.child_pid.is_some() {
            return Ok(()); // we already started one this session; it owns the mutex
        }
        let mut exe_w = wide(&self.engine_path.as_os_str().to_string_lossy());
        let mut cmdline = wide(&format!("\"{}\"", self.engine_path.display()));
        let mut si = unsafe { std::mem::zeroed::<STARTUPINFOW>() };
        si.cb = size_of::<STARTUPINFOW>() as u32;
        si.wShowWindow = SW_HIDE as u16;
        si.dwFlags = STARTF_USESHOWWINDOW;
        let mut pi = unsafe { std::mem::zeroed::<PROCESS_INFORMATION>() };
        let ok = unsafe {
            CreateProcessW(
                exe_w.as_mut_ptr(),
                cmdline.as_mut_ptr(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                                0,
                CREATE_NO_WINDOW as PROCESS_CREATION_FLAGS,
                std::ptr::null_mut(),
                std::ptr::null(),
                &mut si,
                &mut pi,
            )
        };
        if ok == 0 {
            bail!(
                "CreateProcess({}) failed win32={}",
                self.engine_path.display(),
                unsafe { GetLastError() }
            );
        }
        unsafe {
            CloseHandle(pi.hProcess);
            CloseHandle(pi.hThread);
        }
        self.child_pid = Some(pi.dwProcessId);
        info!(pid = pi.dwProcessId, "spawned wallpaper-engine");
        Ok(())
    }

    /// Send one command; `want_stats` reads and returns the NvStats reply.
    pub fn send(&mut self, cmd: &NvCmd, want_stats: bool) -> Result<Option<NvStats>> {
        if let Err(first) = self.write_through(cmd, want_stats) {
            debug!(error = %first, "pipe write failed; reconnecting once");
            self.pipe = None;
            self.ensure_running()
                .context("engine reconnect after broken pipe")?;
            self.write_through(cmd, want_stats)
                .map_err(|e| anyhow!("pipe write after reconnect failed: {e}"))
        } else {
            Ok(None)
        }
    }

    fn write_through(&mut self, cmd: &NvCmd, want_stats: bool) -> Result<Option<NvStats>> {
        let pipe = self
            .pipe
            .as_mut()
            .ok_or_else(|| anyhow!("no pipe session"))?;
        pipe.send(cmd)?;
        if want_stats {
            Ok(Some(pipe.recv_stats()?))
        } else {
            Ok(None)
        }
    }

    /// One-shot stats query (used by scripts and diagnostics).
    pub fn query_stats(&mut self) -> Result<NvStats> {
        self.ensure_running()?;
        let cmd = NvCmd::new(crate::abi::NV_QUERY_STATS);
        self.write_through(&cmd, true)?
            .ok_or_else(|| anyhow!("stats reply missing"))
    }

    /// Ask the engine to exit gracefully, then verify it actually did.
    ///
    /// The engine normally frees itself on `NV_EXIT`; the single-instance
    /// mutex frees either way. But a live takeover showed the graceful
    /// message can be missed, leaving the engine running as an orphan that
    /// still owns the desktop layers and the pipe — so wait a moment and
    /// hard-kill a child that ignores the request. An engine this process
    /// did not spawn (adopted over the pipe) has no PID to kill, so it is
    /// only asked to leave; the engine's own orphan watchdog stops it when
    /// it does not.
    ///
    /// Idempotent: calling it twice does not send a second `NV_EXIT`.
    pub fn shutdown(&mut self) {
        self.shutdown_with(ENGINE_EXIT_GRACE);
    }

    /// Same as [`EngineClient::shutdown`], with an explicit grace window.
    pub fn shutdown_with(&mut self, grace: Duration) {
        if self.shut_down {
            return;
        }
        self.shut_down = true;
        let exit = NvCmd::new(NV_EXIT);
        if let Err(error) = self.write_through(&exit, false) {
            warn!(error = %error, "NV_EXIT failed (engine already gone?)");
        }
        self.pipe = None;
        match self.child_pid.take() {
            Some(pid) => {
                if !wait_for_process_exit(pid, grace) {
                    warn!(pid, "engine ignored NV_EXIT; killing it so it cannot orphan");
                    kill_process(pid);
                }
            }
            None => {
                // Adopted engine: no PID to kill. Wait for its pipe to go
                // away — the pipe instance lives and dies with the engine, so
                // a missing pipe means the engine let go of the desktop.
                if !wait_for_engine_pipe_gone(grace) {
                    warn!("adopted engine still holds the engine pipe; leaving it to its orphan watchdog");
                }
            }
        }
    }
}

/// How long a child engine gets to honor `NV_EXIT` before being killed.
const ENGINE_EXIT_GRACE: Duration = Duration::from_secs(3);
/// WaitForSingleObject success (WAIT_OBJECT_0 in the SDK headers).
const WAIT_OBJECT_0: u32 = 0;
/// CreateFileW on a named pipe that no server owns.
const ERROR_FILE_NOT_FOUND: u32 = 2;

/// Poll until the engine pipe stops accepting clients.
///
/// The pipe instance is created and destroyed with the engine process, so
/// `ERROR_FILE_NOT_FOUND` means the engine is gone (or on its way out). Any
/// other error (a busy pipe, a transient failure) still means "alive".
fn wait_for_engine_pipe_gone(timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        match PipeFile::try_connect() {
            // The engine accepted us: hang up at once so it does not keep
            // counting us as a live client session.
            Ok(pipe) => drop(pipe),
            Err(ERROR_FILE_NOT_FOUND) => return true,
            Err(_) => {}
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Poll-free wait for `pid` to exit; false when it is still running after
/// `timeout`. A process that cannot be opened counts as gone — it already
/// exited (or the account cannot see it, which means it is not ours to kill).
fn wait_for_process_exit(pid: u32, timeout: Duration) -> bool {
    unsafe {
        let handle = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if handle.is_null() {
            return true;
        }
        let waited = WaitForSingleObject(handle, timeout.as_millis() as u32);
        CloseHandle(handle);
        waited == WAIT_OBJECT_0
    }
}

fn kill_process(pid: u32) {
    unsafe {
        let handle = OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, 0, pid);
        if handle.is_null() {
            warn!(pid, "could not open the engine for termination");
            return;
        }
        TerminateProcess(handle, 0);
        WaitForSingleObject(handle, 2000);
        CloseHandle(handle);
    }
}

impl Drop for EngineClient {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shutdown_is_idempotent() {
        let mut client = EngineClient::new();
        // No engine is attached here, so the first call is a no-op beyond
        // flipping the guard; the second one must not do any work at all.
        client.shutdown_with(Duration::from_millis(50));
        assert!(client.shut_down);
        client.shutdown_with(Duration::from_millis(50));
        assert!(client.shut_down);
    }

    #[test]
    fn engine_pipe_is_reported_gone_only_when_no_engine_listens() {
        match PipeFile::try_connect() {
            Err(ERROR_FILE_NOT_FOUND) => {
                assert!(wait_for_engine_pipe_gone(Duration::from_millis(300)));
            }
            _ => {
                // An engine is up (or busy): the probe must never claim the
                // engine let go of the desktop.
                assert!(!wait_for_engine_pipe_gone(Duration::from_millis(300)));
            }
        }
    }
}
