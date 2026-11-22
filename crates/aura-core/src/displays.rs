//! Display enumeration and the portrait-first monitor default.
//!
//! The desktop widgets anchor to a monitor index (`1..=N` in the order the OS
//! enumerates them, `0` meaning the whole virtual desktop). Users with a
//! portrait display — a side-mounted panel, a phone-shaped screen — usually
//! want the widgets *there*, not on the primary landscape panel, so
//! [`preferred_monitor`] implements that preference.
//!
//! Every consumer of a monitor index (settings UI, config defaults, the
//! engine's anchor math) must agree on the numbering, so the enumeration lives
//! in one place and both sides read it.

/// One enumerated display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayInfo {
    /// 1-based index, matching the engine's `NvCmd.monitor` convention.
    pub index: u32,
    /// Windows device name, e.g. `\\.\DISPLAY1`.
    pub device: String,
    /// Human-facing label, e.g. `Intel(R) Arc(TM) Graphics`.
    pub name: String,
    pub width: i32,
    pub height: i32,
    /// True when the display is taller than it is wide.
    pub portrait: bool,
    /// True for the primary (taskbar) display.
    pub primary: bool,
}

impl DisplayInfo {
    /// Short label for the monitor picker: `3 · 960×1536 竖屏`.
    pub fn label(&self) -> String {
        let mut label = format!("{} · {}×{}", self.index, self.width, self.height);
        if self.portrait {
            label.push_str(" 竖屏");
        }
        if self.primary {
            label.push_str(" 主屏");
        }
        label
    }
}

/// Enumerate the attached displays in OS order (`EnumDisplayMonitors`).
pub fn displays() -> Vec<DisplayInfo> {
    #[cfg(windows)]
    {
        windows_impl::enumerate()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

/// The monitor a widget should default to: the first portrait display, else
/// the primary one, else the first enumerated display.
///
/// Returns a 1-based index; `0` when no display could be enumerated (which
/// the engine treats as "whole virtual desktop").
pub fn preferred_monitor() -> u32 {
    let list = displays();
    if list.is_empty() {
        return 0;
    }
    if let Some(portrait) = list.iter().find(|d| d.portrait) {
        return portrait.index;
    }
    if let Some(primary) = list.iter().find(|d| d.primary) {
        return primary.index;
    }
    list[0].index
}

/// The label list for a monitor picker: index 0 is "whole desktop", then one
/// entry per display. The returned vector is parallel to the monitor index,
/// so `labels[i]` describes monitor `i`.
pub fn monitor_labels() -> Vec<String> {
    let mut labels = vec!["整个桌面（跨所有显示器）".to_string()];
    for display in displays() {
        labels.push(display.label());
    }
    labels
}

/// True when `monitor` points at a display that exists right now. Used to
/// drop a stale index when the user unplugged a screen.
pub fn monitor_exists(monitor: u32) -> bool {
    monitor == 0 || displays().iter().any(|d| d.index == monitor)
}

#[cfg(windows)]
mod windows_impl {
    use super::DisplayInfo;
    use windows_sys::Win32::Foundation::{LPARAM, RECT};
    use windows_sys::Win32::Graphics::Gdi::{
        EnumDisplayDevicesW, EnumDisplayMonitors, GetMonitorInfoW, DISPLAY_DEVICEW, HMONITOR,
        MONITORINFO,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;

    pub fn enumerate() -> Vec<DisplayInfo> {
        let mut rects: Vec<(i32, i32, i32, i32, bool)> = Vec::new();
        unsafe {
            unsafe extern "system" fn cb(
                hmon: HMONITOR,
                _hdc: windows_sys::Win32::Graphics::Gdi::HDC,
                _rc: *mut RECT,
                lp: LPARAM,
            ) -> i32 {
                let out = &mut *(lp as *mut Vec<(i32, i32, i32, i32, bool)>);
                let mut mi = MONITORINFO {
                    cbSize: size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                if GetMonitorInfoW(hmon, &mut mi) != 0 {
                    out.push((
                        mi.rcMonitor.left,
                        mi.rcMonitor.top,
                        mi.rcMonitor.right,
                        mi.rcMonitor.bottom,
                        mi.dwFlags & MONITORINFOF_PRIMARY != 0,
                    ));
                }
                1
            }
            EnumDisplayMonitors(
                std::ptr::null_mut(),
                std::ptr::null(),
                Some(cb),
                &mut rects as *mut _ as LPARAM,
            );
        }

        rects
            .into_iter()
            .enumerate()
            .map(|(i, (left, top, right, bottom, primary))| {
                let width = right - left;
                let height = bottom - top;
                let (device, name) = device_identity(i as u32);
                DisplayInfo {
                    index: i as u32 + 1,
                    device,
                    name,
                    width,
                    height,
                    // A rotated panel reports a rect taller than it is wide.
                    portrait: height > width,
                    primary,
                }
            })
            .collect()
    }

    /// Device name and friendly name for the n-th display adapter.
    fn device_identity(index: u32) -> (String, String) {
        let mut dev = DISPLAY_DEVICEW {
            cb: size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        if unsafe { EnumDisplayDevicesW(std::ptr::null(), index, &mut dev, 0) } == 0 {
            return (String::new(), String::new());
        }
        let device = utf16_field(&dev.DeviceName);
        let name = utf16_field(&dev.DeviceString);
        (device, name)
    }

    fn utf16_field(field: &[u16]) -> String {
        let chars: Vec<u16> = field.iter().copied().take_while(|c| *c != 0).collect();
        String::from_utf16_lossy(&chars)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn display(index: u32, w: i32, h: i32, primary: bool) -> DisplayInfo {
        DisplayInfo {
            index,
            device: format!("\\\\.\\DISPLAY{index}"),
            name: "Test".to_string(),
            width: w,
            height: h,
            portrait: h > w,
            primary,
        }
    }

    #[test]
    fn label_marks_portrait_and_primary() {
        let d = display(3, 960, 1536, false);
        assert_eq!(d.label(), "3 · 960×1536 竖屏");
        let d = display(2, 2560, 1440, true);
        assert_eq!(d.label(), "2 · 2560×1440 主屏");
    }

    #[test]
    fn preferred_prefers_portrait_then_primary() {
        // The pure decision over a candidate list, mirroring preferred_monitor.
        let pick = |list: &[DisplayInfo]| -> u32 {
            if list.is_empty() {
                return 0;
            }
            if let Some(p) = list.iter().find(|d| d.portrait) {
                return p.index;
            }
            if let Some(p) = list.iter().find(|d| d.primary) {
                return p.index;
            }
            list[0].index
        };
        let mixed = vec![display(1, 1600, 1000, false), display(2, 2560, 1440, true), display(3, 960, 1536, false)];
        assert_eq!(pick(&mixed), 3, "portrait wins over primary");
        let landscape = vec![display(1, 1600, 1000, false), display(2, 2560, 1440, true)];
        assert_eq!(pick(&landscape), 2, "primary wins when no portrait");
        let none_primary = vec![display(1, 1600, 1000, false)];
        assert_eq!(pick(&none_primary), 1, "first display is the last resort");
        assert_eq!(pick(&[]), 0, "no display means the whole virtual desktop");
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    #[test]
    fn enumerates_the_attached_displays() {
        let list = displays();
        // A test machine always has at least one display; the enumeration must
        // find it and the indices must be contiguous and 1-based.
        assert!(!list.is_empty(), "no display enumerated");
        for (i, d) in list.iter().enumerate() {
            assert_eq!(d.index as usize, i + 1, "monitor indices must be 1-based and contiguous");
            assert!(d.width > 0 && d.height > 0, "degenerate rect: {:?}", d);
            assert_eq!(d.portrait, d.height > d.width, "portrait must follow the rect");
        }
    }

    #[test]
    fn preferred_monitor_points_at_a_real_display() {
        let pref = preferred_monitor();
        let list = displays();
        if list.is_empty() {
            assert_eq!(pref, 0);
        } else {
            assert!(list.iter().any(|d| d.index == pref), "preferred monitor {} not in the list", pref);
            // When a portrait display exists, that is what we must pick.
            if let Some(p) = list.iter().find(|d| d.portrait) {
                assert_eq!(pref, p.index);
            }
        }
    }

    #[test]
    fn monitor_labels_line_up_with_the_indices() {
        let labels = monitor_labels();
        let list = displays();
        assert_eq!(labels.len(), list.len() + 1, "one label per display plus the whole desktop");
        assert!(labels[0].contains("整个桌面"));
        for (i, d) in list.iter().enumerate() {
            assert_eq!(labels[i + 1], d.label());
        }
    }
}
