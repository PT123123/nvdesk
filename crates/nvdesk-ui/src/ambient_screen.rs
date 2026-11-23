//! The wallpaper-backed keep-awake overlay - a lock screen in looks only.
//!
//! This is deliberately **not** a Windows lock screen: it never asks for a
//! password, never runs on the secure desktop and never blocks the session.
//! paints the current wallpapers over the entire virtual desktop, covers the
//! taskbars and other windows, and keeps the machine and displays awake while
//! it is open. It is not a secure desktop and does not lock the Windows
//! session.
//!
//! Everything typed into the overlay stays inside the Slint component: it is
//! never written to the config, the state file, the log or the daemon's
//! socket, and it is wiped as soon as the overlay closes.

use anyhow::{Context, Result};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::{CloseRequestResponse, ComponentHandle, ModelRc, VecModel};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Duration;
use windows_sys::Win32::Foundation::{FALSE, HWND, POINT, SYSTEMTIME, TRUE};
use windows_sys::Win32::Globalization::{GetDateFormatEx, GetTimeFormatEx, TIME_NOSECONDS};
use windows_sys::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows_sys::Win32::System::Power::{
    SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
};
use windows_sys::Win32::System::SystemInformation::GetLocalTime;
use windows_sys::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetForegroundWindow, GetSystemMetrics, GetWindowLongPtrW,
    GetWindowThreadProcessId, SetForegroundWindow, SetWindowLongPtrW, SetWindowPos, GWL_STYLE,
    HWND_TOPMOST, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    SWP_FRAMECHANGED, SWP_SHOWWINDOW, WS_CAPTION, WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_POPUP,
    WS_SYSMENU, WS_THICKFRAME,
};

include!(concat!(env!("OUT_DIR"), "/ambient_screen.rs"));

/// How often the overlay checks whether the native window is up.
const SETUP_INTERVAL: Duration = Duration::from_millis(50);
/// After this many checks the overlay stops polling for the native window.
/// The wallpaper may still arrive later; it is applied whenever it does.
const SETUP_ATTEMPTS: u32 = 1200;
/// How long the overlay tries to take the foreground before it gives up and
/// leaves the focus where it is.
const FOCUS_ATTEMPTS: u32 = 40;

/// Keeps the system and the displays awake for as long as this guard lives.
struct KeepAwake;

impl KeepAwake {
    /// Asks Windows to keep both the display and the system awake.
    ///
    /// The request is bound to the calling thread, so this has to happen on
    /// the thread that owns the event loop.
    fn acquire() -> Result<Self> {
        let state = unsafe {
            SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED)
        };
        anyhow::ensure!(state != 0, "SetThreadExecutionState failed");
        Ok(Self)
    }
}

impl Drop for KeepAwake {
    fn drop(&mut self) {
        unsafe {
            SetThreadExecutionState(ES_CONTINUOUS);
        }
    }
}

/// Restores the default output device's previous mute state when this guard is
/// dropped. The volume level itself is left alone.
struct AudioMuteGuard {
    endpoint: windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume,
    was_muted: bool,
    apartment: ComApartment,
}

/// Owns one successful `CoInitializeEx` call when this thread needed one.
struct ComApartment {
    uninitialize_on_drop: bool,
}

impl ComApartment {
    fn initialize() -> Result<Self> {
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};

        let result = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if result.is_ok() {
            // S_OK and S_FALSE both require one matching CoUninitialize.
            Ok(Self {
                uninitialize_on_drop: true,
            })
        } else if result.0 == 0x8001_0106u32 as i32 {
            // The UI thread was already initialized in a different COM mode.
            // COM remains usable on that thread, but this call owns no count.
            Ok(Self {
                uninitialize_on_drop: false,
            })
        } else {
            anyhow::bail!("CoInitializeEx failed: HRESULT 0x{:08X}", result.0 as u32)
        }
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        if self.uninitialize_on_drop {
            unsafe { windows::Win32::System::Com::CoUninitialize() };
        }
    }
}

impl AudioMuteGuard {
    /// Mutes the default speakers/headphones while preserving the prior mute
    /// state. Failure to access an audio endpoint does not prevent the
    /// keep-awake overlay from opening.
    fn acquire() -> Result<Self> {
        use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
        use windows::Win32::Media::Audio::{
            eConsole, eRender, IMMDeviceEnumerator, MMDeviceEnumerator,
        };
        use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};

        let apartment = ComApartment::initialize()?;
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
                .context("failed to create the Windows audio device enumerator")?;
        let device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
            .context("failed to find the default audio output")?;
        let endpoint: IAudioEndpointVolume = unsafe { device.Activate(CLSCTX_ALL, None) }
            .context("failed to access the default audio volume")?;
        let was_muted = unsafe { endpoint.GetMute() }
            .context("failed to read the default audio mute state")?
            .0
            != 0;
        unsafe { endpoint.SetMute(true, std::ptr::null()) }
            .context("failed to mute the default audio output")?;

        Ok(Self {
            endpoint,
            was_muted,
            apartment,
        })
    }
}

impl Drop for AudioMuteGuard {
    fn drop(&mut self) {
        if let Err(error) = unsafe { self.endpoint.SetMute(self.was_muted, std::ptr::null()) } {
            eprintln!("nvdesk: failed to restore the previous audio mute state: {error}");
        }
        // `endpoint` is dropped before `apartment`, so COM stays initialized
        // until its interface has been released.
        let _ = &self.apartment;
    }
}

/// The rectangle of the virtual desktop the overlay covers, in physical pixels.
#[derive(Clone, Copy, Debug)]
struct Desktop {
    left: i32,
    top: i32,
    width: i32,
    height: i32,
}

impl Desktop {
    fn current() -> Self {
        unsafe {
            Self {
                left: GetSystemMetrics(SM_XVIRTUALSCREEN),
                top: GetSystemMetrics(SM_YVIRTUALSCREEN),
                width: GetSystemMetrics(SM_CXVIRTUALSCREEN),
                height: GetSystemMetrics(SM_CYVIRTUALSCREEN),
            }
        }
    }

    /// The display beneath the pointer that invoked the overlay.
    ///
    /// The tray context menu opens at the pointer, and the global shortcut
    /// uses the pointer as the user's active display choice as well.
    fn under_cursor() -> Option<Self> {
        unsafe {
            let mut point = POINT { x: 0, y: 0 };
            if GetCursorPos(&mut point) == 0 {
                return None;
            }
            let monitor = MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST);
            if monitor.is_null() {
                return None;
            }
            let mut info = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if GetMonitorInfoW(monitor, &mut info) == 0 {
                return None;
            }
            Some(Self {
                left: info.rcMonitor.left,
                top: info.rcMonitor.top,
                width: info.rcMonitor.right - info.rcMonitor.left,
                height: info.rcMonitor.bottom - info.rcMonitor.top,
            })
        }
    }
}

/// The system clock, already formatted with the user's own locale.
///
/// `GetTimeFormatEx`/`GetDateFormatEx` respect the region settings, so the
/// overlay shows the same clock format the rest of Windows shows. The
/// seconds are suppressed so the clock only changes when its face says it
/// should.
struct ClockReading {
    clock: String,
    date: String,
}

impl ClockReading {
    fn now() -> Self {
        let mut local = SYSTEMTIME::default();
        unsafe { GetLocalTime(&mut local) };
        Self {
            clock: format_locale(
                |buffer, capacity| unsafe {
                    GetTimeFormatEx(
                        std::ptr::null(),
                        TIME_NOSECONDS,
                        &local,
                        std::ptr::null(),
                        buffer as *mut _,
                        capacity,
                    )
                },
                32,
            )
            .unwrap_or_default(),
            date: format_locale(
                |buffer, capacity| unsafe {
                    GetDateFormatEx(
                        std::ptr::null(),
                        0,
                        &local,
                        std::ptr::null(),
                        buffer as *mut _,
                        capacity,
                        std::ptr::null(),
                    )
                },
                64,
            )
            .unwrap_or_default(),
        }
    }
}

/// Runs a locale formatter once with room for its null terminator, then
/// trims whatever Windows actually wrote.
fn format_locale(format: impl Fn(*mut u16, i32) -> i32, capacity: i32) -> Option<String> {
    let mut buffer = vec![0u16; capacity as usize + 1];
    let written = format(buffer.as_mut_ptr(), capacity);
    if written <= 0 {
        return None;
    }
    let text = String::from_utf16(&buffer[..written as usize]).ok()?;
    Some(text.trim_matches('\0').to_string())
}

/// Pushes the current clock into the overlay's clock and date labels.
fn set_clock_text(ui: &AmbientScreen) {
    let reading = ClockReading::now();
    ui.set_clock_text(reading.clock.into());
    ui.set_date_text(reading.date.into());
}

/// A wallpaper that is about to be decoded.
#[derive(Debug)]
struct WallpaperSource {
    path: PathBuf,
    /// The display's rectangle on the virtual desktop: left, top, right, bottom.
    rect: (i32, i32, i32, i32),
}

/// A wallpaper that has been decoded, with the display it belongs to.
///
/// The pixels travel as plain bytes: a Slint image may not be sent to
/// another thread, so the image is built on the event loop thread.
struct DecodedWallpaper {
    pixels: Vec<u8>,
    width: u32,
    height: u32,
    /// The display's rectangle on the virtual desktop: left, top, right, bottom.
    rect: (i32, i32, i32, i32),
}

/// Brings the native window into place and hands it the wallpapers.
///
/// The native window only exists once the event loop has run at least one
/// iteration, so everything that needs the window handle has to wait for it:
/// asking for the handle right after `show()` always fails.
struct Setup {
    decoder: Receiver<Vec<DecodedWallpaper>>,
    images: Option<Vec<DecodedWallpaper>>,
    window: Option<(HWND, Desktop)>,
    focused: bool,
    tiles_set: bool,
    attempts: u32,
}

impl Setup {
    fn new(decoder: Receiver<Vec<DecodedWallpaper>>) -> Self {
        Self {
            decoder,
            images: None,
            window: None,
            focused: false,
            tiles_set: false,
            attempts: 0,
        }
    }

    fn tick(&mut self, ui: &AmbientScreen) {
        self.attempts += 1;

        if self.window.is_none() {
            let Some(hwnd) = native_window(ui) else {
                return;
            };
            let desktop = Desktop::current();
            place_window(hwnd, desktop);
            let scale = ui.window().scale_factor();
            if scale > 0.0 {
                set_panel_layout(
                    ui,
                    desktop,
                    Desktop::under_cursor().unwrap_or(desktop),
                    scale,
                );
            }
            self.window = Some((hwnd, desktop));
        }
        let Some((hwnd, desktop)) = self.window else {
            return;
        };

        // The overlay only receives the keystrokes while it owns the
        // foreground, so this is retried until it sticks.
        if !self.focused && self.attempts <= FOCUS_ATTEMPTS {
            self.focused = focus_window(hwnd);
        }

        if self.images.is_none() {
            match self.decoder.try_recv() {
                Ok(images) => self.images = Some(images),
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => self.images = Some(Vec::new()),
            }
        }

        // The tiles live in the window's logical pixels, so they need the
        // window's scale factor, which is only known once the window exists.
        if !self.tiles_set {
            if let Some(images) = self.images.as_ref() {
                let scale = ui.window().scale_factor();
                if scale > 0.0 {
                    ui.set_wallpaper_tiles(tiles_for(images, desktop, scale));
                    self.tiles_set = true;
                }
            }
        }
    }

    /// Whether the polling can stop.
    fn is_finished(&self) -> bool {
        self.tiles_set || self.attempts >= SETUP_ATTEMPTS
    }
}

/// Lays the decoded wallpapers out over the displays they belong to.
fn tiles_for(images: &[DecodedWallpaper], desktop: Desktop, scale: f32) -> ModelRc<WallpaperTile> {
    let tiles = images
        .iter()
        .map(|wallpaper| {
            let (left, top, right, bottom) = wallpaper.rect;
            WallpaperTile {
                image: slint_image(wallpaper),
                x: (left - desktop.left) as f32 / scale,
                y: (top - desktop.top) as f32 / scale,
                width: (right - left) as f32 / scale,
                height: (bottom - top) as f32 / scale,
            }
        })
        .collect::<Vec<_>>();
    ModelRc::from(Rc::new(VecModel::from(tiles)))
}

/// Enlarges the input panel and centers it on the display that invoked the
/// overlay, while keeping it within that display at any resolution or scale.
fn set_panel_layout(ui: &AmbientScreen, desktop: Desktop, screen: Desktop, scale: f32) {
    const MAX_PANEL_WIDTH: f32 = 900.0;
    const MAX_PANEL_HEIGHT: f32 = 620.0;
    let screen_width = screen.width as f32 / scale;
    let screen_height = screen.height as f32 / scale;
    let panel_width = MAX_PANEL_WIDTH.min(screen_width * 0.78);
    let panel_height = MAX_PANEL_HEIGHT.min(screen_height * 0.78);
    let input_width = panel_width * 0.76;
    let screen_x = (screen.left - desktop.left) as f32 / scale;
    let screen_y = (screen.top - desktop.top) as f32 / scale;

    ui.set_panel_x((screen_x + (screen_width - panel_width) / 2.0).into());
    ui.set_panel_y((screen_y + (screen_height - panel_height) / 2.0).into());
    ui.set_panel_width(panel_width.into());
    ui.set_panel_height(panel_height.into());
    ui.set_input_width(input_width.into());
    ui.set_input_x(((panel_width - input_width) / 2.0).into());
}

/// Wraps the decoded pixels into an image the overlay can paint.
fn slint_image(wallpaper: &DecodedWallpaper) -> slint::Image {
    let mut buffer =
        slint::SharedPixelBuffer::<slint::Rgb8Pixel>::new(wallpaper.width, wallpaper.height);
    buffer.make_mut_bytes().copy_from_slice(&wallpaper.pixels);
    slint::Image::from_rgb8(buffer)
}

/// The native window behind the overlay, once the backend has created it.
fn native_window(ui: &AmbientScreen) -> Option<HWND> {
    let handle = ui.window().window_handle();
    let handle = handle.window_handle().ok()?;
    let RawWindowHandle::Win32(win32) = handle.as_raw() else {
        return None;
    };
    Some(win32.hwnd.get() as HWND)
}

/// Stretches the overlay over the whole virtual desktop.
fn place_window(hwnd: HWND, desktop: Desktop) {
    unsafe {
        // Slint creates a regular overlapped window on Windows even when its
        // decoration is disabled. Make it a true popup so no resize frame or
        // invisible caption can leave the taskbar exposed at an edge.
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
        let style = (style
            & !(WS_CAPTION | WS_THICKFRAME | WS_MINIMIZEBOX | WS_MAXIMIZEBOX | WS_SYSMENU)
                as isize)
            | WS_POPUP as isize;
        SetWindowLongPtrW(hwnd, GWL_STYLE, style);
        SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            desktop.left,
            desktop.top,
            desktop.width,
            desktop.height,
            SWP_FRAMECHANGED | SWP_SHOWWINDOW,
        );
    }
}

/// Puts the overlay in the foreground so it receives the keystrokes.
///
/// Windows only lets the foreground process take the focus, so the overlay's
/// input queue is attached to the foreground thread's for the duration of the
/// call: the standard way for a background process to borrow the focus.
fn focus_window(hwnd: HWND) -> bool {
    unsafe {
        let foreground = GetForegroundWindow();
        if foreground == hwnd {
            return true;
        }

        let current_thread = GetCurrentThreadId();
        let foreground_thread = if foreground.is_null() {
            0
        } else {
            GetWindowThreadProcessId(foreground, std::ptr::null_mut())
        };
        let attached = foreground_thread != 0 && foreground_thread != current_thread;
        if attached {
            AttachThreadInput(current_thread, foreground_thread, TRUE);
        }
        SetForegroundWindow(hwnd);
        SetFocus(hwnd);
        if attached {
            AttachThreadInput(current_thread, foreground_thread, FALSE);
        }
        GetForegroundWindow() == hwnd
    }
}

/// The wallpapers the displays currently show.
fn wallpaper_sources() -> Vec<WallpaperSource> {
    nvdesk_core::wallpaper::desktop_wallpapers()
        .into_iter()
        .map(|wallpaper| WallpaperSource {
            path: wallpaper.path,
            rect: (
                wallpaper.rect.left,
                wallpaper.rect.top,
                wallpaper.rect.right,
                wallpaper.rect.bottom,
            ),
        })
        .collect()
}

/// Decodes one wallpaper into an image the overlay can paint.
///
/// The format is detected from the content, not from the file name: the
/// shell keeps its copy of the desktop wallpaper in a file without an
/// extension, and the picture the engine applies can be any format.
fn decode_wallpaper(source: &WallpaperSource) -> Option<DecodedWallpaper> {
    let reader = match image::ImageReader::open(&source.path) {
        Ok(reader) => reader,
        Err(error) => {
            eprintln!("nvdesk: could not open {}: {error}", source.path.display());
            return None;
        }
    };
    let reader = match reader.with_guessed_format() {
        Ok(reader) => reader,
        Err(error) => {
            eprintln!(
                "nvdesk: could not detect the format of {}: {error}",
                source.path.display()
            );
            return None;
        }
    };
    let picture = match reader.decode() {
        Ok(picture) => picture,
        Err(error) => {
            eprintln!("nvdesk: could not decode {}: {error}", source.path.display());
            return None;
        }
    };

    let (width, height) = (picture.width(), picture.height());
    if width == 0 || height == 0 {
        return None;
    }

    // Shrink the picture to what the display actually needs, keeping the
    // aspect ratio so the overlay crops it exactly like the desktop does.
    let (left, top, right, bottom) = source.rect;
    let target_width = (right - left).max(1) as f32;
    let target_height = (bottom - top).max(1) as f32;
    let scale = (target_width / width as f32)
        .max(target_height / height as f32)
        .min(1.0);
    let picture = if scale < 1.0 {
        let new_width = ((width as f32 * scale).round() as u32).max(1);
        let new_height = ((height as f32 * scale).round() as u32).max(1);
        picture.resize_exact(new_width, new_height, image::imageops::FilterType::Triangle)
    } else {
        picture
    };

    let rgb = picture.to_rgb8();
    Some(DecodedWallpaper {
        width: rgb.width(),
        height: rgb.height(),
        pixels: rgb.into_raw(),
        rect: source.rect,
    })
}

/// Runs the overlay until the user leaves it.
pub fn run() -> Result<()> {
    let ui = AmbientScreen::new().context("failed to create the ambient screen")?;

    let _audio_mute = match AudioMuteGuard::acquire() {
        Ok(guard) => Some(guard),
        Err(error) => {
            eprintln!("nvdesk: could not mute the system audio: {error:#}");
            None
        }
    };

    // A refused keep-awake request must not take the overlay down with it:
    // the lock screen look is still useful, and the failure is recorded only
    // in the log.
    let _keep_awake = match KeepAwake::acquire() {
        Ok(guard) => Some(guard),
        Err(error) => {
            eprintln!("nvdesk: could not keep the system awake: {error:#}");
            None
        }
    };

    // The pictures are decoded on a worker thread so the overlay shows up
    // right away instead of waiting for the files to be read.
    let (image_tx, image_rx) = mpsc::channel::<Vec<DecodedWallpaper>>();
    let decoder = std::thread::Builder::new()
        .name("nvdesk-ambient-wallpaper".to_string())
        .spawn(move || {
            let decoded = wallpaper_sources()
                .iter()
                .map(decode_wallpaper)
                .flatten()
                .collect::<Vec<_>>();
            let _ = image_tx.send(decoded);
        })
        .context("failed to start the wallpaper decoder thread")?;

    ui.on_exit_requested(|| {
        let _ = slint::quit_event_loop();
    });
    ui.window().on_close_requested(|| {
        let _ = slint::quit_event_loop();
        CloseRequestResponse::HideWindow
    });

    ui.show().context("failed to show the ambient screen")?;

    // The clock starts filled in and then refreshes on its own timer; it is
    // independent of the one-shot setup polling below.
    set_clock_text(&ui);
    let clock_timer = Rc::new(slint::Timer::default());
    {
        let ui = ui.clone_strong();
        clock_timer.start(
            slint::TimerMode::Repeated,
            Duration::from_secs(1),
            move || {
                set_clock_text(&ui);
            },
        );
    }

    let setup = Rc::new(std::cell::RefCell::new(Setup::new(image_rx)));
    let timer = Rc::new(slint::Timer::default());
    {
        let setup = Rc::clone(&setup);
        let timer_handle = Rc::downgrade(&timer);
        let ui = ui.clone_strong();
        timer.start(slint::TimerMode::Repeated, SETUP_INTERVAL, move || {
            let finished = {
                let mut setup = setup.borrow_mut();
                setup.tick(&ui);
                setup.is_finished()
            };
            if finished {
                if let Some(timer) = timer_handle.upgrade() {
                    timer.stop();
                }
            }
        });
    }

    ui.run().context("ambient screen event loop failed")?;

    // The scratch text never outlives the overlay: it is dropped here and the
    // component goes away with the process.
    ui.set_temporary_text("".into());
    // Restore audio and sleep state as soon as the window closes instead of
    // waiting for a possibly slow wallpaper decode to finish.
    drop(_audio_mute);
    drop(_keep_awake);
    let _ = decoder.join();
    Ok(())
}
