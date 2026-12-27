use crate::cli_paths::is_local_file;
use crate::models::TaskbarMetrics;
use crate::settings::SettingsError;
use crate::theme::{Reading, SystemColors};

pub const DEFAULT_TASKBAR_HEIGHT: i32 = 48;
pub const SMALL_TASKBAR_HEIGHT: i32 = 36;
pub const DEFAULT_BAR_HEIGHT_RATIO: f64 = 1.0;
pub const SMALL_BAR_HEIGHT_RATIO: f64 = 0.95;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DisplayInfo {
    pub bounds: Rect,
    pub work_area: Rect,
    pub scale_factor: f64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TaskbarRegistry {
    pub taskbar_size: Option<u32>,
    pub taskbar_small_icons: Option<u32>,
    pub taskbar_si: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrayRectPx {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// State of this app's own value under the current user's Run key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunEntry {
    Absent,
    Own,
    Other,
}

/// The value as it is stored. No `Debug`: it holds a path.
#[derive(Clone, PartialEq, Eq)]
pub struct RunValue {
    pub kind: u32,
    pub data: Vec<u8>,
}

/// What the value named `tokusa` means for this copy of the program.
#[derive(Clone, PartialEq, Eq)]
pub enum RunMatch {
    Absent,
    Own,
    /// It starts a `tokusa.exe` somewhere else on this PC, probably where this one was before.
    Moved(String),
    Other,
    Unreadable,
}

/// What the user wants to do with an entry of the kind `RunMatch::Moved`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunChoice {
    MoveHere,
    Remove,
}

/// `current` is the command of this copy: its own path in quotes. Nothing that is registered is
/// ever run or looked for, so an old file that is gone makes no difference.
pub fn classify_run(value: Result<Option<&RunValue>, SettingsError>, current: &str) -> RunMatch {
    const REG_SZ: u32 = 1;
    let value = match value {
        Ok(Some(value)) => value,
        Ok(None) => return RunMatch::Absent,
        Err(_) => return RunMatch::Unreadable,
    };
    let (pairs, half) = value.data.as_chunks::<2>();
    let units: Vec<u16> = pairs.iter().map(|&pair| u16::from_le_bytes(pair)).collect();
    let text = match String::from_utf16(&units) {
        Ok(text) if value.kind == REG_SZ && half.is_empty() => text,
        _ => return RunMatch::Other,
    };
    let text = text.strip_suffix('\0').unwrap_or(&text);
    if text.to_lowercase() == current.to_lowercase() {
        return RunMatch::Own;
    }
    // One path and nothing else. Without quotes, a space could begin an argument.
    let quoted = text.strip_prefix('"').and_then(|t| t.strip_suffix('"'));
    let path = quoted.unwrap_or(text);
    if (quoted.is_some() || !text.contains(' ')) && is_local_file(path, "tokusa.exe") {
        RunMatch::Moved(path.to_string())
    } else {
        RunMatch::Other
    }
}

/// This app's own value under the Run key, opened once for a whole change.
pub trait RunKey {
    fn read(&self) -> Result<RunEntry, SettingsError>;
    fn write(&self, enabled: bool) -> Result<(), SettingsError>;
}

/// Succeeds only if the wanted state is really there afterwards. Never touches another program's entry.
pub fn change_run_entry(key: &impl RunKey, enabled: bool) -> Result<(), SettingsError> {
    let wanted = if enabled {
        RunEntry::Own
    } else {
        RunEntry::Absent
    };
    let found = key.read()?;
    if found == RunEntry::Other {
        return Err(SettingsError::RunConflict);
    }
    if found == wanted {
        return Ok(());
    }
    // Accepted risk: another program may still change the value between this last check and the write.
    if key.read()? != found {
        return Err(SettingsError::RunConflict);
    }
    key.write(enabled)?;
    match key.read()? {
        entry if entry == wanted => Ok(()),
        RunEntry::Other => Err(SettingsError::RunConflict),
        _ => Err(SettingsError::RunFailed),
    }
}

pub fn measure_taskbar_from_display(display: &DisplayInfo) -> (&'static str, i32) {
    let b = display.bounds;
    let w = display.work_area;
    let bottom_h = (b.y + b.height) - (w.y + w.height);
    let top_h = w.y - b.y;
    let right_w = (b.x + b.width) - (w.x + w.width);
    let left_w = w.x - b.x;

    if bottom_h >= 24 {
        ("bottom", bottom_h)
    } else if top_h >= 24 {
        ("top", top_h)
    } else if right_w >= 32 {
        ("right", right_w)
    } else if left_w >= 32 {
        ("left", left_w)
    } else {
        ("none", 0)
    }
}

pub fn resolve_taskbar_metrics(display: &DisplayInfo, reg: &TaskbarRegistry) -> TaskbarMetrics {
    let (edge, thickness) = measure_taskbar_from_display(display);
    let is_horizontal = edge == "bottom" || edge == "top";
    let measured_height = if is_horizontal { thickness } else { 0 };

    let is_small = reg.taskbar_size == Some(1)
        || reg.taskbar_small_icons == Some(1)
        || (reg.taskbar_size.is_none() && reg.taskbar_si == Some(0))
        || (measured_height > 0 && measured_height <= 38);

    let size_mode = if is_small { "small" } else { "default" };
    let taskbar_height = if measured_height > 0 {
        measured_height
    } else if is_small {
        SMALL_TASKBAR_HEIGHT
    } else {
        DEFAULT_TASKBAR_HEIGHT
    };

    let ratio = if is_small {
        SMALL_BAR_HEIGHT_RATIO
    } else {
        DEFAULT_BAR_HEIGHT_RATIO
    };
    let bar_height = ((taskbar_height as f64) * ratio).round().max(24.0) as i32;

    TaskbarMetrics {
        size_mode: size_mode.to_string(),
        taskbar_height,
        bar_height,
        edge: edge.to_string(),
    }
}

pub fn compute_aligned_bar_bounds(
    display: &DisplayInfo,
    width: i32,
    height: i32,
    align: &str,
    tray_rect_px: Option<TrayRectPx>,
) -> Rect {
    let b = display.bounds;
    let w = display.work_area;
    let scale = if display.scale_factor > 0.0 {
        display.scale_factor
    } else {
        1.0
    };

    let bottom_h = (b.y + b.height) - (w.y + w.height);
    let top_h = w.y - b.y;
    let right_w = (b.x + b.width) - (w.x + w.width);

    let horizontal_x = || -> i32 {
        if align == "left" {
            return b.x + 6;
        }
        if let Some(tr) = tray_rect_px {
            if tr.right > tr.left {
                let tray_left_dip = ((tr.left as f64) / scale).round() as i32;
                if tray_left_dip > b.x + 120 && tray_left_dip <= b.x + b.width {
                    return tray_left_dip - width - 6;
                }
            }
        }
        b.x + b.width - width - 260
    };

    let (mut x, mut y) = if bottom_h >= 24 {
        (
            horizontal_x(),
            w.y + w.height + ((bottom_h - height) / 2).max(0),
        )
    } else if top_h >= 24 {
        (horizontal_x(), b.y + ((top_h - height) / 2).max(0))
    } else if right_w >= 40 {
        (w.x + w.width - width - 12, w.y + w.height - height - 12)
    } else {
        let ax = if align == "left" {
            w.x + 12
        } else {
            w.x + w.width - width - 16
        };
        (ax, w.y + w.height - height - 8)
    };

    x = x.clamp(b.x, (b.x + b.width - width).max(b.x));
    y = y.clamp(b.y, (b.y + b.height - height).max(b.y));

    Rect {
        x,
        y,
        width,
        height,
    }
}

pub fn clamp_to_rect(x: i32, y: i32, width: i32, height: i32, bounds: Rect) -> (i32, i32) {
    let cx = x.clamp(bounds.x, (bounds.x + bounds.width - width).max(bounds.x));
    let cy = y.clamp(bounds.y, (bounds.y + bounds.height - height).max(bounds.y));
    (cx, cy)
}

pub fn rect_drifted(actual: Rect, expected: Rect, tolerance: i32) -> bool {
    (actual.x - expected.x).abs() > tolerance
        || (actual.y - expected.y).abs() > tolerance
        || (actual.width - expected.width).abs() > tolerance
        || (actual.height - expected.height).abs() > tolerance
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::ffi::{OsStr, OsString};
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::PathBuf;
    use std::ptr::{null, null_mut};

    use windows_sys::core::HRESULT;
    use windows_sys::Win32::Foundation::{
        BOOL, ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
    };
    use windows_sys::Win32::Graphics::Dwm::{
        DwmGetWindowAttribute, DwmSetWindowAttribute, DWMWA_CLOAKED, DWMWA_WINDOW_CORNER_PREFERENCE,
    };
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, GetSysColor, MonitorFromPoint, MonitorFromWindow, COLOR_HIGHLIGHT,
        COLOR_WINDOW, COLOR_WINDOWTEXT, MONITORINFO, MONITOR_DEFAULTTOPRIMARY, SYS_COLOR_INDEX,
    };
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
        HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_READ, KEY_SET_VALUE, REG_DWORD, REG_SZ,
    };
    use windows_sys::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows_sys::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
    use windows_sys::Win32::UI::Controls::Dialogs::{
        GetOpenFileNameW, OFN_DONTADDTORECENT, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_HIDEREADONLY,
        OFN_NONETWORKBUTTON, OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };
    use windows_sys::Win32::UI::Controls::{
        TASKDIALOGCONFIG, TASKDIALOG_BUTTON, TDF_ALLOW_DIALOG_CANCELLATION, TDF_SIZE_TO_CONTENT,
    };
    use windows_sys::Win32::UI::HiDpi::{
        GetDpiForMonitor, GetDpiForSystem, GetDpiForWindow, GetSystemMetricsForDpi,
        MDT_EFFECTIVE_DPI,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, CreateWindowExW, DefWindowProcW, DispatchMessageW, FindWindowExW,
        FindWindowW, GetClassNameW, GetCursorPos, GetForegroundWindow, GetMessageW, GetWindow,
        GetWindowLongPtrW, GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindowVisible,
        PostMessageW, RegisterClassW, SetForegroundWindow, SetWindowLongPtrW, SetWindowPos,
        ShowWindow, SystemParametersInfoW, GWLP_HWNDPARENT, GWL_EXSTYLE, GW_HWNDPREV, HWND_TOPMOST,
        IDCANCEL, SM_CXSMICON, SPI_GETHIGHCONTRAST, SWP_ASYNCWINDOWPOS, SWP_FRAMECHANGED,
        SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SW_HIDE, SW_SHOW, SW_SHOWNOACTIVATE,
        WM_DISPLAYCHANGE, WM_DPICHANGED, WM_NULL, WM_SETTINGCHANGE, WM_SYSCOLORCHANGE,
        WM_THEMECHANGED, WNDCLASSW, WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
        WS_EX_TOPMOST, WS_POPUP,
    };

    fn wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(Some(0)).collect()
    }

    fn query_hkcu_dword(subkey: &str, value_name: &str) -> Option<u32> {
        unsafe {
            let subkey_w = wide(subkey);
            let mut hkey: HKEY = null_mut();
            if RegOpenKeyExW(HKEY_CURRENT_USER, subkey_w.as_ptr(), 0, KEY_READ, &mut hkey) != 0 {
                return None;
            }
            let val_w = wide(value_name);
            let mut data: u32 = 0;
            let mut data_len: u32 = std::mem::size_of::<u32>() as u32;
            let mut reg_type: u32 = 0;
            let status = RegQueryValueExW(
                hkey,
                val_w.as_ptr(),
                null_mut(),
                &mut reg_type,
                (&mut data as *mut u32).cast::<u8>(),
                &mut data_len,
            );
            RegCloseKey(hkey);
            if status == 0 && reg_type == REG_DWORD {
                Some(data)
            } else {
                None
            }
        }
    }

    pub fn read_taskbar_registry() -> TaskbarRegistry {
        const ADV: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced";
        TaskbarRegistry {
            taskbar_size: query_hkcu_dword(ADV, "TaskbarSize"),
            taskbar_small_icons: query_hkcu_dword(ADV, "TaskbarSmallIcons"),
            taskbar_si: query_hkcu_dword(ADV, "TaskbarSi"),
        }
    }

    /// What decides about colors and about the size of the tray icon. Only ever read.
    pub fn read_system_look() -> Reading {
        const PERSONALIZE: &str = r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize";
        let light = |name| match query_hkcu_dword(PERSONALIZE, name) {
            Some(0) => Some(false),
            Some(1) => Some(true),
            _ => None,
        };
        // 0x00bbggrr
        let color = |index: SYS_COLOR_INDEX| {
            let [r, g, b, _] = unsafe { GetSysColor(index) }.to_le_bytes();
            [r, g, b]
        };
        Reading {
            high_contrast: is_high_contrast(),
            colors: SystemColors {
                ground: color(COLOR_WINDOW),
                text: color(COLOR_WINDOWTEXT),
                accent: color(COLOR_HIGHLIGHT),
            },
            taskbar_light: light("SystemUsesLightTheme"),
            apps_light: light("AppsUseLightTheme"),
            tray_size: tray_icon_size(),
        }
    }

    fn is_high_contrast() -> bool {
        let size = std::mem::size_of::<HIGHCONTRASTW>() as u32;
        unsafe {
            let mut state: HIGHCONTRASTW = std::mem::zeroed();
            state.cbSize = size;
            let asked = SystemParametersInfoW(
                SPI_GETHIGHCONTRAST,
                size,
                (&mut state as *mut HIGHCONTRASTW).cast(),
                0,
            );
            asked != 0 && state.dwFlags & HCF_HIGHCONTRASTON != 0
        }
    }

    fn tray_icon_size() -> u32 {
        let size = unsafe {
            let taskbar = FindWindowW(wide("Shell_TrayWnd").as_ptr(), null());
            let dpi = match GetDpiForWindow(taskbar) {
                0 => GetDpiForSystem(),
                dpi => dpi,
            };
            GetSystemMetricsForDpi(SM_CXSMICON, dpi)
        };
        size.clamp(16, 64) as u32
    }

    thread_local! {
        static CHANGED: std::cell::RefCell<Option<Box<dyn Fn()>>> = const { std::cell::RefCell::new(None) };
    }

    /// Calls `changed` whenever Windows tells its windows that colors, settings or the scaling are
    /// different now. That goes to top-level windows only, so there is one that is never shown.
    pub fn watch_system_look(changed: impl Fn() + Send + 'static) {
        std::thread::spawn(move || unsafe {
            on_change(changed);
            if create_listener().is_null() {
                return;
            }
            let mut message = std::mem::zeroed();
            while GetMessageW(&mut message, null_mut(), 0, 0) > 0 {
                DispatchMessageW(&message);
            }
        });
    }

    /// For the windows of this thread.
    pub(super) fn on_change(changed: impl Fn() + 'static) {
        CHANGED.set(Some(Box::new(changed)));
    }

    pub(super) unsafe fn create_listener() -> HWND {
        let name = wide("tokusa-system-look");
        let class = WNDCLASSW {
            lpfnWndProc: Some(listen),
            lpszClassName: name.as_ptr(),
            ..std::mem::zeroed()
        };
        // Fails if it is registered already, which is just as good.
        RegisterClassW(&class);
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            name.as_ptr(),
            null(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            null_mut(),
            null(),
        )
    }

    unsafe extern "system" fn listen(hwnd: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        if matches!(
            message,
            WM_SETTINGCHANGE
                | WM_THEMECHANGED
                | WM_SYSCOLORCHANGE
                | WM_DPICHANGED
                | WM_DISPLAYCHANGE
        ) {
            CHANGED.with_borrow(|changed| changed.iter().for_each(|changed| changed()));
        }
        DefWindowProcW(hwnd, message, w, l)
    }

    pub fn get_primary_display_info(fallback_scale: f64) -> DisplayInfo {
        unsafe {
            let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
            // As it is now. The DPI of the screen as a whole stays as it was at the start.
            let (mut dpi, mut same) = (0, 0);
            let known = GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi, &mut same) >= 0;
            let scale = if known && dpi > 0 {
                f64::from(dpi) / 96.0
            } else if fallback_scale > 0.0 {
                fallback_scale
            } else {
                1.0
            };

            let mut mi: MONITORINFO = std::mem::zeroed();
            mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(hmon, &mut mi) != 0 {
                let to_dip = |px: i32| ((px as f64) / scale).round() as i32;
                let rm = mi.rcMonitor;
                let rw = mi.rcWork;
                return DisplayInfo {
                    bounds: Rect {
                        x: to_dip(rm.left),
                        y: to_dip(rm.top),
                        width: to_dip(rm.right - rm.left),
                        height: to_dip(rm.bottom - rm.top),
                    },
                    work_area: Rect {
                        x: to_dip(rw.left),
                        y: to_dip(rw.top),
                        width: to_dip(rw.right - rw.left),
                        height: to_dip(rw.bottom - rw.top),
                    },
                    scale_factor: scale,
                };
            }
        }
        DisplayInfo {
            bounds: Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            work_area: Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1032,
            },
            scale_factor: 1.0,
        }
    }

    pub fn get_display_nearest_dip_point(x_dip: i32, y_dip: i32, scale: f64) -> DisplayInfo {
        unsafe {
            let px = ((x_dip as f64) * scale).round() as i32;
            let py = ((y_dip as f64) * scale).round() as i32;
            let hmon = MonitorFromPoint(POINT { x: px, y: py }, MONITOR_DEFAULTTOPRIMARY);
            let mut mi: MONITORINFO = std::mem::zeroed();
            mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(hmon, &mut mi) != 0 {
                let to_dip = |v: i32| ((v as f64) / scale).round() as i32;
                let rm = mi.rcMonitor;
                let rw = mi.rcWork;
                return DisplayInfo {
                    bounds: Rect {
                        x: to_dip(rm.left),
                        y: to_dip(rm.top),
                        width: to_dip(rm.right - rm.left),
                        height: to_dip(rm.bottom - rm.top),
                    },
                    work_area: Rect {
                        x: to_dip(rw.left),
                        y: to_dip(rw.top),
                        width: to_dip(rw.right - rw.left),
                        height: to_dip(rw.bottom - rw.top),
                    },
                    scale_factor: scale,
                };
            }
        }
        get_primary_display_info(scale)
    }

    pub fn read_tray_notify_rect() -> Option<TrayRectPx> {
        unsafe {
            let cls_tb = wide("Shell_TrayWnd");
            let tb = FindWindowW(cls_tb.as_ptr(), null());
            if tb.is_null() {
                return None;
            }
            let cls_tn = wide("TrayNotifyWnd");
            let tn = FindWindowExW(tb, null_mut(), cls_tn.as_ptr(), null());
            if tn.is_null() {
                return None;
            }
            let mut r: RECT = std::mem::zeroed();
            if GetWindowRect(tn, &mut r) == 0 || r.right <= r.left || r.bottom <= r.top {
                return None;
            }
            Some(TrayRectPx {
                left: r.left,
                top: r.top,
                right: r.right,
                bottom: r.bottom,
            })
        }
    }

    fn ensure_overlay_exstyle(hwnd: HWND, non_focusable: bool) {
        unsafe {
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            let mut desired = (ex | (WS_EX_TOOLWINDOW as isize)) & !(WS_EX_APPWINDOW as isize);
            if non_focusable {
                desired |= WS_EX_NOACTIVATE as isize;
            }
            if desired != ex {
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, desired);
                SetWindowPos(
                    hwnd,
                    null_mut(),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                );
            }
        }
    }

    pub fn configure_overlay_window(hwnd_val: isize, non_focusable: bool) {
        unsafe {
            let hwnd = hwnd_val as HWND;
            // Disable Windows 11 forced native rounded corners so transparent CSS shapes have zero artifacts
            let pref: u32 = 1; // DWMWCP_DONOTROUND
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE as u32,
                (&pref as *const u32).cast(),
                std::mem::size_of::<u32>() as u32,
            );
            ensure_overlay_exstyle(hwnd, non_focusable);
        }
    }

    fn is_window_cloaked(hwnd: HWND) -> bool {
        unsafe {
            let mut cloaked: u32 = 0;
            let hr = DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED as u32,
                (&mut cloaked as *mut u32).cast(),
                std::mem::size_of::<u32>() as u32,
            );
            hr == 0 && cloaked != 0
        }
    }

    fn is_foreground_fullscreen_on_taskbar_monitor(bar_hwnd: HWND, tb_hwnd: HWND) -> bool {
        unsafe {
            let fg = GetForegroundWindow();
            if fg.is_null()
                || fg == bar_hwnd
                || fg == tb_hwnd
                || IsWindowVisible(fg) == 0
                || IsIconic(fg) != 0
                || is_window_cloaked(fg)
            {
                return false;
            }
            let mut cls = [0u16; 96];
            let len = GetClassNameW(fg, cls.as_mut_ptr(), cls.len() as i32);
            if len > 0 {
                let name = String::from_utf16_lossy(&cls[..len as usize]);
                if matches!(
                    name.as_str(),
                    "Progman"
                        | "WorkerW"
                        | "Shell_TrayWnd"
                        | "Shell_SecondaryTrayWnd"
                        | "Windows.UI.Core.CoreWindow"
                        | "NotifyIconOverflowWindow"
                        | "TopLevelWindowForOverflowXamlIsland"
                        | "XamlExplorerHostIslandWindow_WASDK"
                        | "Shell_InputSwitchTopLevelWindow"
                        | "MultitaskingViewFrame"
                        | "TaskListThumbnailWnd"
                ) {
                    return false;
                }
            }
            let hmon = MonitorFromWindow(tb_hwnd, MONITOR_DEFAULTTOPRIMARY);
            let mut mi: MONITORINFO = std::mem::zeroed();
            mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(hmon, &mut mi) == 0 {
                return false;
            }
            let mut fg_rect: RECT = std::mem::zeroed();
            if GetWindowRect(fg, &mut fg_rect) == 0 {
                return false;
            }
            let rm = mi.rcMonitor;
            let covers_monitor = fg_rect.left <= rm.left
                && fg_rect.top <= rm.top
                && fg_rect.right >= rm.right
                && fg_rect.bottom >= rm.bottom;
            if !covers_monitor {
                return false;
            }
            // Only treat as fullscreen if it is actually covering the taskbar (taskbar hidden or below fg)
            IsWindowVisible(tb_hwnd) == 0 || is_window_above(fg, tb_hwnd)
        }
    }

    fn is_window_above(candidate: HWND, reference: HWND) -> bool {
        unsafe {
            let mut cur = GetWindow(reference, GW_HWNDPREV);
            let mut steps = 0;
            while !cur.is_null() && steps < 4096 {
                if cur == candidate {
                    return true;
                }
                cur = GetWindow(cur, GW_HWNDPREV);
                steps += 1;
            }
            false
        }
    }

    pub fn is_window_shown(hwnd_val: isize) -> bool {
        let hwnd = hwnd_val as HWND;
        unsafe { IsWindowVisible(hwnd) != 0 && IsIconic(hwnd) == 0 }
    }

    /// Never activates the window.
    pub fn set_window_shown(hwnd_val: isize, shown: bool) {
        let hwnd = hwnd_val as HWND;
        unsafe {
            if shown && !is_window_shown(hwnd_val) {
                ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            } else if !shown && IsWindowVisible(hwnd) != 0 {
                ShowWindow(hwnd, SW_HIDE);
            }
        }
    }

    /// Ensures the mini-bar stays properly styled as a tool overlay and above the Windows taskbar
    /// without unnecessary SetWindowPos calls in steady state.
    /// Returns true if the window is not shown or hidden as expected. It is left like that: the
    /// expectation may be outdated, and only the main thread can tell.
    pub fn ensure_bar_above_taskbar(
        bar_hwnd_val: isize,
        popup_hwnd_val: Option<isize>,
        expected_visible: bool,
    ) -> bool {
        let bar_hwnd = bar_hwnd_val as HWND;
        unsafe {
            if !expected_visible {
                return IsWindowVisible(bar_hwnd) != 0;
            }
            let cls_tb = wide("Shell_TrayWnd");
            let tb = FindWindowW(cls_tb.as_ptr(), null());
            if tb.is_null() || IsWindowVisible(tb) == 0 {
                return false;
            }

            if !is_window_shown(bar_hwnd_val) {
                return true;
            }

            // Re-enforce WS_EX_TOOLWINDOW & WS_EX_NOACTIVATE (tao overwrites GWL_EXSTYLE on show())
            ensure_overlay_exstyle(bar_hwnd, true);

            let mut need_raise = false;

            let cur_owner = GetWindowLongPtrW(bar_hwnd, GWLP_HWNDPARENT);
            if cur_owner != tb as isize {
                SetWindowLongPtrW(bar_hwnd, GWLP_HWNDPARENT, tb as isize);
                need_raise = true;
            }

            if is_foreground_fullscreen_on_taskbar_monitor(bar_hwnd, tb) {
                return false;
            }

            let ex = GetWindowLongPtrW(bar_hwnd, GWL_EXSTYLE);
            let has_topmost = (ex & (WS_EX_TOPMOST as isize)) != 0;
            let fg = GetForegroundWindow();
            let popup_hwnd = popup_hwnd_val.map(|v| v as HWND).unwrap_or(null_mut());
            let fg_above_bar = !fg.is_null()
                && fg != bar_hwnd
                && fg != popup_hwnd
                && is_window_above(fg, bar_hwnd);
            if !has_topmost || is_window_above(tb, bar_hwnd) || fg_above_bar {
                need_raise = true;
            }

            if need_raise {
                SetWindowPos(
                    bar_hwnd,
                    HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
                );
                if let Some(p_val) = popup_hwnd_val {
                    let p_hwnd = p_val as HWND;
                    if IsWindowVisible(p_hwnd) != 0 {
                        SetWindowPos(
                            p_hwnd,
                            HWND_TOPMOST,
                            0,
                            0,
                            0,
                            0,
                            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
                        );
                    }
                }
            }

            false
        }
    }

    pub fn set_window_taskbar_owner(hwnd_val: isize, attach: bool) {
        unsafe {
            let hwnd = hwnd_val as HWND;
            let target: HWND = if attach {
                let cls_tb = wide("Shell_TrayWnd");
                let tb = FindWindowW(cls_tb.as_ptr(), null());
                if tb.is_null() {
                    return;
                }
                tb
            } else {
                null_mut()
            };

            let cur = GetWindowLongPtrW(hwnd, GWLP_HWNDPARENT);
            if cur != target as isize {
                SetWindowLongPtrW(hwnd, GWLP_HWNDPARENT, target as isize);
                if attach {
                    SetWindowPos(
                        hwnd,
                        HWND_TOPMOST,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
                    );
                }
            }
        }
    }

    pub fn set_window_bounds_dip(
        hwnd_val: isize,
        x_dip: i32,
        y_dip: i32,
        w_dip: i32,
        h_dip: i32,
        scale: f64,
        topmost: bool,
    ) {
        unsafe {
            let hwnd = hwnd_val as HWND;
            let px = ((x_dip as f64) * scale).round() as i32;
            let py = ((y_dip as f64) * scale).round() as i32;
            let pw = ((w_dip as f64) * scale).round().max(1.0) as i32;
            let ph = ((h_dip as f64) * scale).round().max(1.0) as i32;
            let flags = if topmost {
                SWP_NOACTIVATE
            } else {
                SWP_NOACTIVATE | SWP_NOZORDER
            };
            let after = if topmost { HWND_TOPMOST } else { null_mut() };
            SetWindowPos(hwnd, after, px, py, pw, ph, flags);
        }
    }

    pub fn get_window_rect_dip(hwnd_val: isize, scale: f64) -> Option<Rect> {
        unsafe {
            let mut r: RECT = std::mem::zeroed();
            if GetWindowRect(hwnd_val as HWND, &mut r) == 0 {
                return None;
            }
            let s = if scale > 0.0 { scale } else { 1.0 };
            Some(Rect {
                x: ((r.left as f64) / s).round() as i32,
                y: ((r.top as f64) / s).round() as i32,
                width: (((r.right - r.left) as f64) / s).round() as i32,
                height: (((r.bottom - r.top) as f64) / s).round() as i32,
            })
        }
    }

    pub fn get_cursor_pos_dip(scale: f64) -> Option<(i32, i32)> {
        unsafe {
            let mut pt: POINT = std::mem::zeroed();
            if GetCursorPos(&mut pt) == 0 {
                return None;
            }
            let s = if scale > 0.0 { scale } else { 1.0 };
            Some((
                ((pt.x as f64) / s).round() as i32,
                ((pt.y as f64) / s).round() as i32,
            ))
        }
    }

    pub fn force_focus_window(hwnd_val: isize) {
        unsafe {
            let hwnd = hwnd_val as HWND;
            let fg = GetForegroundWindow();
            let cur_tid = GetCurrentThreadId();
            let fg_tid = if !fg.is_null() {
                GetWindowThreadProcessId(fg, null_mut())
            } else {
                0
            };
            let attached =
                fg_tid != 0 && fg_tid != cur_tid && AttachThreadInput(fg_tid, cur_tid, 1) != 0;
            ShowWindow(hwnd, SW_SHOW);
            SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
            BringWindowToTop(hwnd);
            SetForegroundWindow(hwnd);
            if attached {
                AttachThreadInput(fg_tid, cur_tid, 0);
            }
        }
    }

    pub fn prepare_foreground_for_menu(hwnd_val: isize) {
        unsafe {
            let hwnd = hwnd_val as HWND;
            let fg = GetForegroundWindow();
            let cur_tid = GetCurrentThreadId();
            let fg_tid = if !fg.is_null() {
                GetWindowThreadProcessId(fg, null_mut())
            } else {
                0
            };
            let attached =
                fg_tid != 0 && fg_tid != cur_tid && AttachThreadInput(fg_tid, cur_tid, 1) != 0;
            SetForegroundWindow(hwnd);
            if attached {
                AttachThreadInput(fg_tid, cur_tid, 0);
            }
        }
    }

    pub fn finalize_menu_dismiss(hwnd_val: isize) {
        unsafe {
            PostMessageW(hwnd_val as HWND, WM_NULL, 0, 0);
        }
    }

    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const RUN_VALUE: &str = "tokusa";

    fn run_command() -> Result<String, SettingsError> {
        let exe = std::env::current_exe().map_err(|_| SettingsError::RunFailed)?;
        Ok(format!("\"{}\"", exe.display()))
    }

    /// Asks for one existing file with exactly this name. None if the user cancels. `owner` is the
    /// window that waits for the answer.
    pub fn pick_file(owner: Option<isize>, file_name: &str) -> Option<PathBuf> {
        let filter = wide(&format!("{file_name}\0{file_name}\0"));
        let title = wide(&format!("{file_name} 선택"));
        let mut chosen = vec![0u16; 32768];
        let mut dialog: OPENFILENAMEW = unsafe { std::mem::zeroed() };
        dialog.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
        dialog.hwndOwner = owner.unwrap_or(0) as HWND;
        dialog.lpstrFilter = filter.as_ptr();
        dialog.lpstrTitle = title.as_ptr();
        dialog.lpstrFile = chosen.as_mut_ptr();
        dialog.nMaxFile = chosen.len() as u32;
        dialog.Flags = OFN_EXPLORER
            | OFN_FILEMUSTEXIST
            | OFN_PATHMUSTEXIST
            | OFN_HIDEREADONLY
            | OFN_DONTADDTORECENT
            | OFN_NONETWORKBUTTON;
        // The dialog moves the current folder of the whole process to where the user looked.
        let before = std::env::current_dir();
        let picked = unsafe { GetOpenFileNameW(&mut dialog) } != 0;
        if let Ok(dir) = before {
            let _ = std::env::set_current_dir(dir);
        }
        let len = chosen.iter().position(|&c| c == 0)?;
        picked.then(|| PathBuf::from(OsString::from_wide(&chosen[..len])))
    }

    /// Asks a question with one button for each answer. Cancelling comes last, is the default and
    /// the same as closing the window: None.
    pub fn ask(owner: Option<isize>, title: &str, text: &str, answers: &[&str]) -> Option<usize> {
        type TaskDialog = unsafe extern "system" fn(
            *const TASKDIALOGCONFIG,
            *mut i32,
            *mut i32,
            *mut BOOL,
        ) -> HRESULT;
        const FIRST: i32 = 100;
        // Only the version that the manifest of the app asks for has this function. Linking to it
        // would keep programs without that manifest, such as the tests, from starting.
        let show = unsafe {
            let library = LoadLibraryW(wide("comctl32.dll").as_ptr());
            if library.is_null() {
                return None;
            }
            GetProcAddress(library, c"TaskDialogIndirect".as_ptr().cast())?
        };
        let show: TaskDialog = unsafe { std::mem::transmute(show) };
        let (window, title, text) = (wide("tokusa"), wide(title), wide(text));
        let labels: Vec<_> = answers.iter().map(|answer| wide(answer)).collect();
        let cancel = wide("취소");
        let mut buttons: Vec<_> = labels
            .iter()
            .zip(FIRST..)
            .map(|(label, id)| TASKDIALOG_BUTTON {
                nButtonID: id,
                pszButtonText: label.as_ptr(),
            })
            .collect();
        buttons.push(TASKDIALOG_BUTTON {
            nButtonID: IDCANCEL,
            pszButtonText: cancel.as_ptr(),
        });
        let mut config: TASKDIALOGCONFIG = unsafe { std::mem::zeroed() };
        config.cbSize = std::mem::size_of::<TASKDIALOGCONFIG>() as u32;
        config.hwndParent = owner.unwrap_or(0) as HWND;
        config.dwFlags = TDF_ALLOW_DIALOG_CANCELLATION | TDF_SIZE_TO_CONTENT;
        config.pszWindowTitle = window.as_ptr();
        config.pszMainInstruction = title.as_ptr();
        config.pszContent = text.as_ptr();
        config.cButtons = buttons.len() as u32;
        config.pButtons = buttons.as_ptr();
        config.nDefaultButton = IDCANCEL;
        let mut pressed = IDCANCEL;
        let shown = unsafe { show(&config, &mut pressed, null_mut(), null_mut()) };
        let answer = usize::try_from(pressed - FIRST).ok()?;
        (shown == 0 && answer < answers.len()).then_some(answer)
    }

    pub fn read_run_entry() -> Result<RunEntry, SettingsError> {
        query_run_entry(RUN_KEY, &run_command()?)
    }

    /// The entry for a question to the user: what is registered, and the command of this copy.
    /// The value is needed again to make sure that it is still the one the user has seen.
    pub fn read_run_value() -> Result<(Option<RunValue>, String), SettingsError> {
        let command = run_command()?;
        Ok((query_run_value(RUN_KEY, &command)?, command))
    }

    /// Only after the user has seen `seen` and decided. Any other value is left alone.
    pub fn resolve_run(seen: &RunValue, choice: RunChoice) -> Result<(), SettingsError> {
        resolve_run_entry(RUN_KEY, &run_command()?, seen, choice)
    }

    /// Call only for an explicit user change. Never touches an entry that points elsewhere.
    pub fn apply_auto_launch(enabled: bool) -> Result<(), SettingsError> {
        set_run_entry(RUN_KEY, &run_command()?, enabled)
    }

    struct OpenRunKey<'a> {
        hkey: HKEY,
        command: &'a str,
    }

    impl<'a> OpenRunKey<'a> {
        /// None if the key does not exist.
        fn open(
            subkey: &str,
            command: &'a str,
            access: u32,
        ) -> Result<Option<Self>, SettingsError> {
            let mut hkey: HKEY = null_mut();
            match unsafe {
                RegOpenKeyExW(
                    HKEY_CURRENT_USER,
                    wide(subkey).as_ptr(),
                    0,
                    access,
                    &mut hkey,
                )
            } {
                0 => Ok(Some(Self { hkey, command })),
                ERROR_FILE_NOT_FOUND => Ok(None),
                _ => Err(SettingsError::RunFailed),
            }
        }
    }

    impl Drop for OpenRunKey<'_> {
        fn drop(&mut self) {
            unsafe { RegCloseKey(self.hkey) };
        }
    }

    impl OpenRunKey<'_> {
        fn value(&self) -> Result<Option<RunValue>, SettingsError> {
            let mut data = vec![0u8; 64 * 1024];
            let mut byte_len = data.len() as u32;
            let mut kind: u32 = 0;
            let status = unsafe {
                RegQueryValueExW(
                    self.hkey,
                    wide(RUN_VALUE).as_ptr(),
                    null_mut(),
                    &mut kind,
                    data.as_mut_ptr(),
                    &mut byte_len,
                )
            };
            match status {
                // Longer than any path. Without its data it is only known to be something else.
                ERROR_MORE_DATA => data.clear(),
                0 => data.truncate(byte_len as usize),
                ERROR_FILE_NOT_FOUND => return Ok(None),
                _ => return Err(SettingsError::RunFailed),
            }
            Ok(Some(RunValue { kind, data }))
        }
    }

    impl RunKey for OpenRunKey<'_> {
        fn read(&self) -> Result<RunEntry, SettingsError> {
            let value = self.value()?;
            Ok(match classify_run(Ok(value.as_ref()), self.command) {
                RunMatch::Absent => RunEntry::Absent,
                RunMatch::Own => RunEntry::Own,
                RunMatch::Moved(_) | RunMatch::Other | RunMatch::Unreadable => RunEntry::Other,
            })
        }

        fn write(&self, enabled: bool) -> Result<(), SettingsError> {
            let name_w = wide(RUN_VALUE);
            let status = unsafe {
                if enabled {
                    let cmd_w = wide(self.command);
                    let byte_len = (cmd_w.len() * 2) as u32;
                    RegSetValueExW(
                        self.hkey,
                        name_w.as_ptr(),
                        0,
                        REG_SZ,
                        cmd_w.as_ptr().cast::<u8>(),
                        byte_len,
                    )
                } else {
                    RegDeleteValueW(self.hkey, name_w.as_ptr())
                }
            };
            if status == 0 {
                Ok(())
            } else {
                Err(SettingsError::RunFailed)
            }
        }
    }

    pub(super) fn query_run_entry(subkey: &str, command: &str) -> Result<RunEntry, SettingsError> {
        OpenRunKey::open(subkey, command, KEY_QUERY_VALUE)?
            .map_or(Ok(RunEntry::Absent), |key| key.read())
    }

    pub(super) fn query_run_value(
        subkey: &str,
        command: &str,
    ) -> Result<Option<RunValue>, SettingsError> {
        OpenRunKey::open(subkey, command, KEY_QUERY_VALUE)?.map_or(Ok(None), |key| key.value())
    }

    /// Accepted risk: another program may still change the value between the check and the write.
    pub(super) fn resolve_run_entry(
        subkey: &str,
        command: &str,
        seen: &RunValue,
        choice: RunChoice,
    ) -> Result<(), SettingsError> {
        let key = OpenRunKey::open(subkey, command, KEY_QUERY_VALUE | KEY_SET_VALUE)?
            .ok_or(SettingsError::RunConflict)?;
        if key.value()?.as_ref() != Some(seen) {
            return Err(SettingsError::RunConflict);
        }
        let (enabled, wanted) = match choice {
            RunChoice::MoveHere => (true, RunEntry::Own),
            RunChoice::Remove => (false, RunEntry::Absent),
        };
        key.write(enabled)?;
        (key.read()? == wanted)
            .then_some(())
            .ok_or(SettingsError::RunFailed)
    }

    pub(super) fn set_run_entry(
        subkey: &str,
        command: &str,
        enabled: bool,
    ) -> Result<(), SettingsError> {
        match OpenRunKey::open(subkey, command, KEY_QUERY_VALUE | KEY_SET_VALUE)? {
            Some(key) => change_run_entry(&key, enabled),
            None if enabled => Err(SettingsError::RunFailed),
            None => Ok(()),
        }
    }
}

#[cfg(windows)]
pub use platform::*;

#[cfg(not(windows))]
mod platform {
    use super::*;
    pub fn read_taskbar_registry() -> TaskbarRegistry {
        TaskbarRegistry::default()
    }
    pub fn get_primary_display_info(_fallback_scale: f64) -> DisplayInfo {
        DisplayInfo {
            bounds: Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            work_area: Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1032,
            },
            scale_factor: 1.0,
        }
    }
    pub fn get_display_nearest_dip_point(_x: i32, _y: i32, s: f64) -> DisplayInfo {
        get_primary_display_info(s)
    }
    pub fn read_tray_notify_rect() -> Option<TrayRectPx> {
        None
    }
    pub fn configure_overlay_window(_hwnd: isize, _non_focusable: bool) {}
    pub fn set_window_taskbar_owner(_hwnd: isize, _attach: bool) {}
    pub fn ensure_bar_above_taskbar(
        _bar_hwnd: isize,
        _popup_hwnd: Option<isize>,
        _expected_visible: bool,
    ) -> bool {
        false
    }
    pub fn is_window_shown(_hwnd: isize) -> bool {
        false
    }
    pub fn set_window_shown(_hwnd: isize, _shown: bool) {}
    pub fn set_window_bounds_dip(
        _hwnd: isize,
        _x: i32,
        _y: i32,
        _w: i32,
        _h: i32,
        _s: f64,
        _t: bool,
    ) {
    }
    pub fn get_window_rect_dip(_hwnd: isize, _s: f64) -> Option<Rect> {
        None
    }
    pub fn get_cursor_pos_dip(_s: f64) -> Option<(i32, i32)> {
        None
    }
    pub fn force_focus_window(_hwnd: isize) {}
    pub fn prepare_foreground_for_menu(_hwnd: isize) {}
    pub fn finalize_menu_dismiss(_hwnd: isize) {}
    pub fn read_run_entry() -> Result<RunEntry, SettingsError> {
        Ok(RunEntry::Absent)
    }
    pub fn apply_auto_launch(_enabled: bool) -> Result<(), SettingsError> {
        Err(SettingsError::RunFailed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn taskbar_metrics_and_alignment_bounds() {
        let display48 = DisplayInfo {
            bounds: Rect {
                x: 0,
                y: 0,
                width: 1200,
                height: 800,
            },
            work_area: Rect {
                x: 0,
                y: 0,
                width: 1200,
                height: 752,
            },
            scale_factor: 1.0,
        };
        let reg_default = TaskbarRegistry {
            taskbar_size: Some(0),
            taskbar_small_icons: Some(0),
            taskbar_si: None,
        };
        let m_def = resolve_taskbar_metrics(&display48, &reg_default);
        assert_eq!(m_def.size_mode, "default");
        assert_eq!(m_def.bar_height, 48);

        let display36 = DisplayInfo {
            bounds: Rect {
                x: 0,
                y: 0,
                width: 1200,
                height: 800,
            },
            work_area: Rect {
                x: 0,
                y: 0,
                width: 1200,
                height: 764,
            },
            scale_factor: 1.0,
        };
        let reg_small = TaskbarRegistry {
            taskbar_size: Some(1),
            taskbar_small_icons: Some(0),
            taskbar_si: None,
        };
        let m_small = resolve_taskbar_metrics(&display36, &reg_small);
        assert_eq!(m_small.size_mode, "small");
        assert_eq!(m_small.bar_height, 34);

        let tray = Some(TrayRectPx {
            left: 1000,
            top: 752,
            right: 1200,
            bottom: 800,
        });
        let right = compute_aligned_bar_bounds(&display48, 500, 48, "right", tray);
        assert_eq!(
            right,
            Rect {
                x: 494,
                y: 752,
                width: 500,
                height: 48
            }
        );

        let left = compute_aligned_bar_bounds(&display48, 500, 48, "left", tray);
        assert_eq!(
            left,
            Rect {
                x: 6,
                y: 752,
                width: 500,
                height: 48
            }
        );

        assert!(!rect_drifted(
            left,
            Rect {
                x: 7,
                y: 752,
                width: 501,
                height: 48
            },
            2
        ));
        assert!(rect_drifted(
            Rect {
                x: 2000,
                y: 500,
                width: 500,
                height: 48
            },
            left,
            2
        ));
        assert!(rect_drifted(
            Rect {
                x: -32000,
                y: -32000,
                width: 160,
                height: 28
            },
            left,
            2
        ));
    }

    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyW, RegDeleteKeyW, RegGetValueW, RegSetValueExW, HKEY,
        HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ,
    };
    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }
    /// A temporary key, never the real Run key. Only this key is removed afterwards.
    struct TempKey(String, HKEY);
    impl TempKey {
        fn set(&self, name: &str, value: &str) {
            let v = wide(value);
            let len = (v.len() * 2) as u32;
            let status = unsafe {
                RegSetValueExW(
                    self.1,
                    wide(name).as_ptr(),
                    0,
                    REG_SZ,
                    v.as_ptr().cast(),
                    len,
                )
            };
            assert_eq!(status, 0);
        }
        fn get(&self, name: &str) -> Option<String> {
            let mut buf = [0u16; 512];
            let mut len = 1024u32;
            let status = unsafe {
                RegGetValueW(
                    self.1,
                    std::ptr::null(),
                    wide(name).as_ptr(),
                    RRF_RT_REG_SZ,
                    std::ptr::null_mut(),
                    buf.as_mut_ptr().cast(),
                    &mut len,
                )
            };
            (status == 0).then(|| String::from_utf16_lossy(&buf[..len as usize / 2 - 1]))
        }
    }
    impl Drop for TempKey {
        fn drop(&mut self) {
            unsafe {
                RegCloseKey(self.1);
                RegDeleteKeyW(HKEY_CURRENT_USER, wide(&self.0).as_ptr());
            }
        }
    }
    fn temp_key(subkey: &str) -> TempKey {
        let mut hkey: HKEY = std::ptr::null_mut();
        let status = unsafe { RegCreateKeyW(HKEY_CURRENT_USER, wide(subkey).as_ptr(), &mut hkey) };
        assert_eq!(status, 0);
        TempKey(subkey.to_string(), hkey)
    }

    #[test]
    fn every_change_that_windows_tells_is_heard() {
        use std::sync::mpsc::channel;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            CallWindowProcW, DestroyWindow, GetWindowLongPtrW, IsWindowVisible, SendMessageW,
            GWLP_WNDPROC, WM_DISPLAYCHANGE, WM_DPICHANGED, WM_MOUSEMOVE, WM_SETTINGCHANGE,
            WM_SYSCOLORCHANGE, WM_THEMECHANGED, WNDPROC,
        };
        let (tell, heard) = channel();
        platform::on_change(move || tell.send(()).unwrap());
        unsafe {
            let window = platform::create_listener();
            assert!(!window.is_null() && IsWindowVisible(window) == 0);
            heard.try_iter().count();
            for message in [
                WM_SETTINGCHANGE,
                WM_THEMECHANGED,
                WM_SYSCOLORCHANGE,
                WM_DISPLAYCHANGE,
            ] {
                SendMessageW(window, message, 0, 0);
                assert_eq!(heard.try_iter().count(), 1, "{message:#x}");
            }
            // Only Windows itself may send this one: it drops it now and then if a program does.
            let listen =
                std::mem::transmute::<isize, WNDPROC>(GetWindowLongPtrW(window, GWLP_WNDPROC));
            CallWindowProcW(listen, window, WM_DPICHANGED, 0, 0);
            assert_eq!(heard.try_iter().count(), 1);
            SendMessageW(window, WM_MOUSEMOVE, 0, 0);
            assert_eq!(heard.try_iter().count(), 0);
            DestroyWindow(window);
        }
        assert!((16..=64).contains(&read_system_look().tray_size));
    }

    /// A hidden window of one pixel, far outside of every screen.
    struct TestWindow(isize);
    impl TestWindow {
        fn new() -> Self {
            use windows_sys::Win32::UI::WindowsAndMessaging::{
                CreateWindowExW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
            };
            let none = std::ptr::null_mut();
            let window = unsafe {
                CreateWindowExW(
                    WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                    wide("STATIC").as_ptr(),
                    std::ptr::null(),
                    WS_POPUP,
                    -30000,
                    -30000,
                    1,
                    1,
                    none,
                    none,
                    none,
                    std::ptr::null(),
                )
            };
            assert!(!window.is_null());
            Self(window as isize)
        }
        fn show(&self, how: i32) {
            use windows_sys::Win32::UI::WindowsAndMessaging::ShowWindow;
            unsafe { ShowWindow(self.0 as _, how) };
        }
        fn is_visible(&self) -> bool {
            use windows_sys::Win32::UI::WindowsAndMessaging::IsWindowVisible;
            unsafe { IsWindowVisible(self.0 as _) != 0 }
        }
    }
    impl Drop for TestWindow {
        fn drop(&mut self) {
            use windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow;
            unsafe { DestroyWindow(self.0 as _) };
        }
    }

    /// The setting is read first, and then the watch waits for as long as a menu is open. The user
    /// has switched the bar off in that menu when it goes on.
    #[test]
    fn an_outdated_setting_does_not_bring_the_bar_back() {
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNOACTIVATE;
        let bar = TestWindow::new();
        ensure_bar_above_taskbar(bar.0, None, true);
        assert!(!bar.is_visible(), "shown again");

        // The other way round it is told, so that the main thread looks at the setting again.
        bar.show(SW_SHOWNOACTIVATE);
        assert!(ensure_bar_above_taskbar(bar.0, None, false));
        bar.show(0);
        assert!(!ensure_bar_above_taskbar(bar.0, None, false));
    }

    #[test]
    fn a_window_is_shown_and_hidden_whatever_it_was_before() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            SW_HIDE, SW_SHOWMINNOACTIVE, SW_SHOWNOACTIVATE,
        };
        let window = TestWindow::new();
        for before in [SW_HIDE, SW_SHOWNOACTIVATE, SW_SHOWMINNOACTIVE] {
            for shown in [true, false] {
                window.show(before);
                assert_eq!(is_window_shown(window.0), before == SW_SHOWNOACTIVATE);
                set_window_shown(window.0, shown);
                assert_eq!(window.is_visible(), shown, "{before}");
                assert_eq!(is_window_shown(window.0), shown, "{before}");
            }
        }
    }

    #[test]
    fn run_entry_touches_only_its_own_value() {
        let subkey = format!(r"Software\tokusa-test-{}", std::process::id());
        let own = r#""C:\Synthetic Folder\tokusa.exe""#;
        let old = r#""C:\Synthetic Folder\ai-usage-taskbar.exe""#;
        assert_eq!(query_run_entry(&subkey, own), Ok(RunEntry::Absent));
        assert_eq!(
            set_run_entry(&subkey, own, true),
            Err(SettingsError::RunFailed)
        );

        let key = temp_key(&subkey);
        key.set("AIUsageMonitor", old);

        assert_eq!(set_run_entry(&subkey, own, false), Ok(()));
        assert_eq!(set_run_entry(&subkey, own, true), Ok(()));
        assert_eq!(key.get("tokusa").as_deref(), Some(own));
        assert_eq!(
            query_run_entry(&subkey, &own.to_uppercase()),
            Ok(RunEntry::Own)
        );
        assert_eq!(set_run_entry(&subkey, own, false), Ok(()));
        assert_eq!(key.get("tokusa"), None);

        let other = r#""D:\Other\tokusa.exe""#;
        key.set("tokusa", other);
        assert_eq!(query_run_entry(&subkey, own), Ok(RunEntry::Other));
        for enabled in [true, false] {
            assert_eq!(
                set_run_entry(&subkey, own, enabled),
                Err(SettingsError::RunConflict)
            );
            assert_eq!(key.get("tokusa").as_deref(), Some(other));
        }
        assert_eq!(key.get("AIUsageMonitor").as_deref(), Some(old));
    }

    fn stored(kind: u32, text: &str) -> RunValue {
        let data = wide(text).into_iter().flat_map(u16::to_le_bytes);
        RunValue {
            kind,
            data: data.collect(),
        }
    }

    #[test]
    fn only_a_plain_path_to_another_copy_can_have_been_ours() {
        let current = r#""C:\Program Files\도구\tokusa.exe""#;
        let classify = |text: &str| classify_run(Ok(Some(&stored(1, text))), current);
        assert!(classify_run(Ok(None), current) == RunMatch::Absent);
        assert!(classify_run(Err(SettingsError::RunFailed), current) == RunMatch::Unreadable);
        assert!(classify(current) == RunMatch::Own);
        assert!(classify(&current.to_uppercase()) == RunMatch::Own);
        for path in [
            r"D:\옛 폴더\tokusa.exe",
            r"C:\x\TOKUSA.EXE",
            r"Z:\gone\Tokusa.exe",
        ] {
            assert!(classify(&format!("\"{path}\"")) == RunMatch::Moved(path.to_string()));
            if !path.contains(' ') {
                assert!(classify(path) == RunMatch::Moved(path.to_string()));
            }
        }
        for other in [
            "",
            "tokusa.exe",
            r"bin\tokusa.exe",
            r"\tokusa.exe",
            r"C:tokusa.exe",
            r"\\server\share\tokusa.exe",
            r#""\\?\C:\x\tokusa.exe""#,
            r"C:\x\tokusa.exe --hidden",
            r"C:\my tools\tokusa.exe",
            r#""C:\x\tokusa.exe" --hidden"#,
            r#""C:\x\tokusa.exe"#,
            r#"C:\x\tokusa.exe""#,
            r#"""C:\x\tokusa.exe"""#,
            r#""C:\x\a.exe" & "C:\x\tokusa.exe""#,
            r"C:\x\cmd.exe",
            r"C:\x\my-tokusa.exe",
            r"C:\x\tokusa.exe.bat",
            r"C:\x\tokusa.exe\",
            r"C:\x\..\tokusa.exe",
            r"%APPDATA%\tokusa.exe",
        ] {
            assert!(classify(other) == RunMatch::Other, "{other}");
        }
        // REG_EXPAND_SZ, half a character, and more than fits.
        let moved = r"D:\x\tokusa.exe";
        let mut odd = stored(1, moved);
        odd.data.push(0);
        let empty = RunValue {
            kind: 1,
            data: vec![],
        };
        for value in [stored(2, moved), odd, empty] {
            assert!(classify_run(Ok(Some(&value)), current) == RunMatch::Other);
        }
    }

    #[test]
    fn a_moved_entry_changes_only_as_the_user_has_seen_it() {
        let subkey = format!(r"Software\tokusa-test-moved-{}", std::process::id());
        let own = r#""C:\New Place\tokusa.exe""#;
        let old = r#""D:\옛 자리\Tokusa.exe""#;
        let key = temp_key(&subkey);
        key.set("AIUsageMonitor", old);
        key.set("tokusa2", old);
        for (choice, after, entry) in [
            (RunChoice::MoveHere, Some(own), RunEntry::Own),
            (RunChoice::Remove, None, RunEntry::Absent),
        ] {
            key.set("tokusa", old);
            let seen = query_run_value(&subkey, own).unwrap().unwrap();
            assert!(matches!(
                classify_run(Ok(Some(&seen)), own),
                RunMatch::Moved(_)
            ));
            assert_eq!(
                key.get("tokusa").as_deref(),
                Some(old),
                "looking changes nothing"
            );
            // Changed or removed while the user was deciding.
            for now in [r#""D:\옛 자리\tokusa.exe""#, r"C:\other.exe", own] {
                key.set("tokusa", now);
                let refused = resolve_run_entry(&subkey, own, &seen, choice);
                assert_eq!(refused, Err(SettingsError::RunConflict));
                assert_eq!(key.get("tokusa").as_deref(), Some(now));
            }
            assert_eq!(set_run_entry(&subkey, own, false), Ok(()));
            let refused = resolve_run_entry(&subkey, own, &seen, choice);
            assert_eq!(
                (refused, key.get("tokusa")),
                (Err(SettingsError::RunConflict), None)
            );

            key.set("tokusa", old);
            assert_eq!(resolve_run_entry(&subkey, own, &seen, choice), Ok(()));
            assert_eq!(key.get("tokusa").as_deref(), after);
            assert_eq!(query_run_entry(&subkey, own), Ok(entry));
        }
        for name in ["AIUsageMonitor", "tokusa2"] {
            assert_eq!(key.get(name).as_deref(), Some(old));
        }
        let gone = format!("{subkey}-none");
        let seen = stored(1, old);
        let refused = resolve_run_entry(&gone, own, &seen, RunChoice::MoveHere);
        assert_eq!(refused, Err(SettingsError::RunConflict));
    }

    /// Another program changes the value right before the read with number `at`.
    struct Contested {
        entry: std::cell::Cell<RunEntry>,
        reads: std::cell::Cell<usize>,
        at: usize,
        writes: std::cell::Cell<usize>,
        becomes: RunEntry,
    }
    impl RunKey for Contested {
        fn read(&self) -> Result<RunEntry, SettingsError> {
            self.reads.set(self.reads.get() + 1);
            if self.reads.get() == self.at {
                self.entry.set(self.becomes);
            }
            Ok(self.entry.get())
        }
        fn write(&self, enabled: bool) -> Result<(), SettingsError> {
            self.writes.set(self.writes.get() + 1);
            self.entry.set(if enabled {
                RunEntry::Own
            } else {
                RunEntry::Absent
            });
            Ok(())
        }
    }

    #[test]
    fn run_entry_is_checked_right_before_and_after_a_change() {
        for enabled in [true, false] {
            let (before, wanted) = if enabled {
                (RunEntry::Absent, RunEntry::Own)
            } else {
                (RunEntry::Own, RunEntry::Absent)
            };
            let change = |at, becomes| {
                let key = Contested {
                    entry: before.into(),
                    reads: 0.into(),
                    at,
                    writes: 0.into(),
                    becomes,
                };
                (
                    change_run_entry(&key, enabled),
                    key.writes.get(),
                    key.entry.get(),
                )
            };
            assert_eq!(change(0, RunEntry::Other), (Ok(()), 1, wanted));
            for at in [1, 2] {
                let kept = (Err(SettingsError::RunConflict), 0, RunEntry::Other);
                assert_eq!(
                    change(at, RunEntry::Other),
                    kept,
                    "changed before read {at}: must not be overwritten"
                );
            }
            assert_eq!(
                change(3, RunEntry::Other).0,
                Err(SettingsError::RunConflict)
            );
            assert_eq!(
                change(3, before).0,
                Err(SettingsError::RunFailed),
                "not there afterwards: not a success"
            );
        }
    }
}
