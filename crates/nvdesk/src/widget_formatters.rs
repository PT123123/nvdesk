//! Desktop widget text formatters (calendar / countdown / uptime / network /
//! disk / battery).
//!
//! Extracted from the daemon's `main.rs` so the criterion benches can measure
//! the real formatting path. Every function here is pure CPU + a cheap Win32
//! query; the engine only receives the resulting strings.

use windows_sys::Win32::Foundation::SYSTEMTIME;

/// Format a `SYSTEMTIME` as `YYYY年M月D日 星期X`.
pub fn calendar_date_line(st: &SYSTEMTIME) -> String {
    const WEEKDAYS: [&str; 7] = ["日", "一", "二", "三", "四", "五", "六"];
    let wd = (st.wDayOfWeek % 7) as usize;
    format!(
        "{}年{}月{}日  星期{}",
        st.wYear, st.wMonth, st.wDay, WEEKDAYS[wd]
    )
}

/// Monday-first column (0=Mon .. 6=Sun) of the 1st day of a month.
///
/// `today_weekday` uses Win32's convention (0=Sunday .. 6=Saturday) and
/// `today_day` is 1-based. Deriving the 1st's weekday from *today's* weekday
/// is essential: using `wDayOfWeek` directly puts every date in the wrong
/// column except on months that happen to start on the same weekday as today.
pub fn first_weekday_of_month(today_weekday: u16, today_day: u16) -> usize {
    let days_since_first = today_day.saturating_sub(1) % 7;
    // Walk backwards from today to the 1st in the Sunday-based week.
    let first_sunday_based = (today_weekday + 7 - days_since_first) % 7;
    // Sunday-based 0=Sun .. 6=Sat -> Monday-first 0=Mon .. 6=Sun.
    ((first_sunday_based + 6) % 7) as usize
}

/// Build a month grid for the current month: header + 7-column calendar with
/// `today` highlighted via `[ ]`. Monday-first like the Windows calendar.
///
/// Every cell is exactly 4 columns wide (`"  1 "`, `"[22]"`, or the `"    "`
/// padding cell) so the joined rows keep their columns aligned in a monospace
/// font; a 3-wide pad would shift every column after it left by one.
pub fn calendar_month_grid(st: &SYSTEMTIME) -> String {
    let first_wd = first_weekday_of_month(st.wDayOfWeek, st.wDay);
    let days_in_month = days_in_month(st.wYear, st.wMonth);

    let mut lines = Vec::new();
    lines.push(calendar_date_line(st));
    lines.push("  一  二  三  四  五  六  日".to_string());

    let mut cells: Vec<String> = vec![String::from("    "); first_wd];
    for day in 1..=days_in_month {
        let is_today = day == st.wDay as u32;
        let marker = if is_today { "[" } else { " " };
        let closer = if is_today { "]" } else { " " };
        cells.push(format!("{marker}{day:>2}{closer}"));
    }
    for row in cells.chunks(7) {
        lines.push(row.join(" "));
    }
    lines.join("\n")
}

pub fn days_in_month(year: u16, month: u16) -> u32 {
    let leap = (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0);
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => if leap { 29 } else { 28 },
        _ => 30,
    }
}

/// Parse `YYYY-MM-DD [label]` from the countdown widget's `value` and produce
/// a "还有 N 天" line, or an explanatory line when the value is empty/invalid.
pub fn countdown_line(value: &str, today: &SYSTEMTIME) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return "倒计时：在配置中设置 countdown.value = \"YYYY-MM-DD 事件名\"".to_string();
    }
    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let date = parts.next().unwrap_or("");
    let label = parts.next().unwrap_or("").trim();
    let date_parts: Vec<&str> = date.split('-').collect();
    if date_parts.len() != 3 {
        return format!("倒计时：日期格式应为 YYYY-MM-DD（当前 {trimmed}）");
    }
    let (Ok(ty), Ok(tm), Ok(td)) = (
        date_parts[0].parse::<i32>(),
        date_parts[1].parse::<u32>(),
        date_parts[2].parse::<u32>(),
    ) else {
        return format!("倒计时：日期无效（当前 {trimmed}）");
    };
    if tm == 0 || tm > 12 || td == 0 || td > days_in_month(ty as u16, tm as u16) {
        return format!("倒计时：日期无效（当前 {trimmed}）");
    }
    let target = days_from_civil(ty, tm, td);
    let now = days_from_civil(today.wYear as i32, today.wMonth as u32, today.wDay as u32);
    let delta = target - now;
    let name = if label.is_empty() { "目标" } else { label };
    if delta > 0 {
        format!("距{name}还有 {delta} 天")
    } else if delta == 0 {
        format!("今天就是{name}！")
    } else {
        format!("{name}已过去 {} 天", -delta)
    }
}

/// Days since 1970-01-01 for a Gregorian date (Howard Hinnant's algorithm).
pub fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let y = year - i32::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = month as i32 + if month > 2 { -3 } else { 9 };
    let doy = (153 * mp + 2) / 5 + day as i32 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    (era * 146097 + doe - 719468) as i64
}

/// Format milliseconds into `N天 HH:MM:SS`.
pub fn format_uptime(ms: u64) -> String {
    let total_secs = ms / 1000;
    let days = total_secs / 86400;
    let hours = (total_secs % 86400) / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    if days > 0 {
        format!("已开机 {days}天 {hours:02}:{mins:02}:{secs:02}")
    } else {
        format!("已开机 {hours:02}:{mins:02}:{secs:02}")
    }
}

/// Sample aggregate bytes across all physical (non-loopback) interfaces.
/// Returns (in_octets, out_octets) or None on API failure.
pub fn network_counters() -> Option<(u64, u64)> {
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        FreeMibTable, GetIfTable2, MIB_IF_TYPE_LOOPBACK, MIB_IF_TABLE2,
    };
    // MIB_IF_TYPE_SOFTWARE_LOOPBACK (= 27) is not exported by windows-sys; the
    // numeric value is part of the Win32 ABI (ifa_type.h).
    const MIB_IF_TYPE_SOFTWARE_LOOPBACK: u32 = 27;
    let mut table: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
    let status = unsafe { GetIfTable2(&mut table) };
    if status != 0 || table.is_null() {
        return None;
    }
    let rows =
        unsafe { std::slice::from_raw_parts((*table).Table.as_ptr(), (*table).NumEntries as usize) };
    let mut in_total = 0u64;
    let mut out_total = 0u64;
    for row in rows {
        // Skip loopback/software interfaces and anything explicitly down.
        if row.Type == MIB_IF_TYPE_LOOPBACK || row.Type == MIB_IF_TYPE_SOFTWARE_LOOPBACK {
            continue;
        }
        if row.OperStatus != 1 {
            // IfOperStatusUp
            continue;
        }
        in_total = in_total.saturating_add(row.InOctets);
        out_total = out_total.saturating_add(row.OutOctets);
    }
    unsafe { FreeMibTable(table as *const std::ffi::c_void) };
    Some((in_total, out_total))
}

/// Render a throughput line from cumulative counters and elapsed seconds.
pub fn network_line(curr: (u64, u64), prev: (u64, u64), secs: f64) -> String {
    if secs <= 0.0 {
        return "网络：采样中…".to_string();
    }
    let din = curr.0.saturating_sub(prev.0) as f64 / secs;
    let dout = curr.1.saturating_sub(prev.1) as f64 / secs;
    let fmt = |bps: f64| -> String {
        if bps >= 1024.0 * 1024.0 {
            format!("{:.1} MB/s", bps / (1024.0 * 1024.0))
        } else if bps >= 1024.0 {
            format!("{:.0} KB/s", bps / 1024.0)
        } else {
            format!("{bps:.0} B/s")
        }
    };
    format!("↓ {}   ↑ {}", fmt(din), fmt(dout))
}

/// Sample fixed drives. `filter` is a comma-separated list of drive letters
/// (`C:,D:`); empty means all fixed drives. One line per volume.
pub fn disk_lines(filter: &str) -> Option<String> {
    use windows_sys::Win32::Storage::FileSystem::{GetDiskFreeSpaceExW, GetDriveTypeW};
    let wanted: Vec<char> = filter
        .split(',')
        .filter_map(|s| {
            let s = s.trim().trim_end_matches(':').chars().next()?;
            Some(s.to_ascii_uppercase())
        })
        .collect();

    let mut lines = Vec::new();
    for letter in b'A'..=b'Z' {
        if !wanted.is_empty() && !wanted.contains(&(letter as char)) {
            continue;
        }
        let root: Vec<u16> = [letter as u16, b':' as u16, b'\\' as u16, 0].to_vec();
        let drive_type = unsafe { GetDriveTypeW(root.as_ptr()) };
        if drive_type != 3 {
            // DRIVE_FIXED
            continue;
        }
        let mut free_avail = 0u64;
        let mut total = 0u64;
        let mut free_total = 0u64;
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                root.as_ptr(),
                &mut free_avail,
                &mut total,
                &mut free_total,
            )
        };
        if ok == 0 || total == 0 {
            continue;
        }
        // A volume can change between calls or a driver can report a bogus
        // free_total > total; a bare subtraction would panic in debug and
        // wrap to a huge number in release.
        let used = total.saturating_sub(free_total);
        let used_pct = ((used as f64 / total as f64 * 100.0).round() as u32).clamp(0, 100);
        let gb = 1024.0 * 1024.0 * 1024.0;
        lines.push(format!(
            "{}: {used_pct}%  {:.0}/{:.0} GB",
            letter as char,
            used as f64 / gb,
            total as f64 / gb
        ));
    }
    if lines.is_empty() {
        None
    } else {
        Some(lines.join("\n"))
    }
}

/// Render battery state. Returns None when the machine has no battery (desktop).
pub fn battery_line() -> Option<String> {
    use windows_sys::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    let mut status = SYSTEM_POWER_STATUS {
        ACLineStatus: 0,
        BatteryFlag: 0,
        BatteryLifePercent: 0,
        SystemStatusFlag: 0,
        BatteryLifeTime: 0,
        BatteryFullLifeTime: 0,
    };
    if unsafe { GetSystemPowerStatus(&mut status) } == 0 {
        return None;
    }
    // BatteryFlag 128 = BATTERY_FLAG_NO_BATTERY, or percent sentinel 255.
    if status.BatteryFlag == 128 || status.BatteryLifePercent == 255 {
        return None;
    }
    let pct = status.BatteryLifePercent.min(100);
    let charging = status.ACLineStatus == 1;
    let state = if charging { "充电中" } else { "放电中" };
    let time = if !charging && status.BatteryLifeTime != u32::MAX && status.BatteryLifeTime > 0 {
        let mins = status.BatteryLifeTime / 60;
        format!("  剩余约 {mins} 分钟")
    } else {
        String::new()
    };
    Some(format!("电量 {pct}%  {state}{time}"))
}
