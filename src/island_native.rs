//! Cross-platform native window shim for the floating island viewport.
//!
//! On Windows this wraps the small set of Win32 calls the island needs
//! (enumeration by process/title, extended styles, topmost positioning, work
//! areas and mouse capture). Other platforms get no-op stubs so callers stay
//! platform-agnostic.

#![allow(dead_code)] // Consumed by the island viewport UI in Task 11.

/// `WS_EX_NOACTIVATE` (numeric so the pure helper stays cross-platform).
pub(crate) const WS_EX_NOACTIVATE_BITS: u32 = 0x0800_0000;
/// `WS_EX_TOOLWINDOW`.
pub(crate) const WS_EX_TOOLWINDOW_BITS: u32 = 0x0000_0080;

/// Adds `WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW` to `current` without clearing any
/// other extended window style bits. Pure and idempotent.
pub(crate) fn with_island_ex_style(current: u32) -> u32 {
    current | WS_EX_NOACTIVATE_BITS | WS_EX_TOOLWINDOW_BITS
}

#[cfg(target_os = "windows")]
mod imp {
    use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
    use windows::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTOPRIMARY, MONITORINFO,
        MonitorFromPoint, MonitorFromWindow,
    };
    use windows::Win32::System::Threading::GetCurrentProcessId;
    use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GWL_EXSTYLE, GetCursorPos, GetDesktopWindow, GetWindowLongPtrW, GetWindowRect,
        GetWindowTextW, GetWindowThreadProcessId, HWND_TOPMOST, IsWindow, SWP_FRAMECHANGED,
        SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SetWindowLongPtrW,
        SetWindowPos,
    };
    use windows::core::BOOL;

    use crate::island::ISLAND_VIEWPORT_TITLE;

    use super::with_island_ex_style;

    fn hwnd_handle(hwnd: isize) -> HWND {
        HWND(hwnd as *mut core::ffi::c_void)
    }

    fn work_area_of(monitor: HMONITOR) -> Option<[i32; 4]> {
        if monitor.is_invalid() {
            return None;
        }
        let mut info = MONITORINFO {
            cbSize: core::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: `info` is initialized with `cbSize` and outlives the call.
        let ok = unsafe { GetMonitorInfoW(monitor, &mut info) };
        if !ok.as_bool() {
            return None;
        }
        let rc: RECT = info.rcWork;
        Some([rc.left, rc.top, rc.right - rc.left, rc.bottom - rc.top])
    }

    pub(crate) fn window_exists(hwnd: isize) -> bool {
        if hwnd == 0 {
            return false;
        }
        // SAFETY: `IsWindow` is safe to call on any HWND value (including stale ones).
        unsafe { IsWindow(Some(hwnd_handle(hwnd))).as_bool() }
    }

    struct FindContext {
        pid: u32,
        found: Option<isize>,
    }

    unsafe extern "system" fn find_island_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        if lparam.0 == 0 {
            return BOOL(0);
        }
        // SAFETY: `lparam` carries `&mut FindContext` for the duration of `EnumWindows`.
        let ctx = unsafe { &mut *(lparam.0 as *mut FindContext) };
        let mut pid: u32 = 0;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        if pid != ctx.pid {
            return BOOL(1);
        }
        let mut buf = [0u16; 256];
        let len = unsafe { GetWindowTextW(hwnd, &mut buf) };
        if len > 0 && String::from_utf16_lossy(&buf[..len as usize]) == ISLAND_VIEWPORT_TITLE {
            ctx.found = Some(hwnd.0 as isize);
            return BOOL(0); // Match found: stop enumerating.
        }
        BOOL(1)
    }

    pub(crate) fn find_island_window() -> Option<isize> {
        let mut ctx = FindContext {
            // SAFETY: `GetCurrentProcessId` has no preconditions.
            pid: unsafe { GetCurrentProcessId() },
            found: None,
        };
        // Stopping enumeration early makes `EnumWindows` return `Err` with a
        // stale last-error; we only care about `ctx.found`.
        let lparam = LPARAM((&mut ctx as *mut FindContext) as isize);
        let _ = unsafe { EnumWindows(Some(find_island_proc), lparam) };
        ctx.found
    }

    pub(crate) fn apply_island_styles(hwnd: isize) {
        if !window_exists(hwnd) {
            return;
        }
        let h = hwnd_handle(hwnd);
        unsafe {
            let current = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32;
            SetWindowLongPtrW(h, GWL_EXSTYLE, with_island_ex_style(current) as isize);
            let flags = SWP_FRAMECHANGED
                | SWP_NOACTIVATE
                | SWP_NOMOVE
                | SWP_NOSIZE
                | SWP_NOZORDER
                | SWP_NOOWNERZORDER;
            let _ = SetWindowPos(h, None, 0, 0, 0, 0, flags);
        }
    }

    pub(crate) fn assert_topmost(hwnd: isize) {
        if !window_exists(hwnd) {
            return;
        }
        let flags = SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOOWNERZORDER;
        // SAFETY: valid top-level HWND checked above; failure is non-fatal.
        let _ = unsafe { SetWindowPos(hwnd_handle(hwnd), Some(HWND_TOPMOST), 0, 0, 0, 0, flags) };
    }

    pub(crate) fn window_rect(hwnd: isize) -> Option<[i32; 4]> {
        if !window_exists(hwnd) {
            return None;
        }
        let mut rect = RECT::default();
        // SAFETY: `rect` is a valid out-pointer and `hwnd` is a live window.
        unsafe { GetWindowRect(hwnd_handle(hwnd), &mut rect) }.ok()?;
        Some([
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top,
        ])
    }

    pub(crate) fn window_position(hwnd: isize) -> Option<[i32; 2]> {
        window_rect(hwnd).map(|rect| [rect[0], rect[1]])
    }

    pub(crate) fn set_window_position(hwnd: isize, pos: [i32; 2]) {
        if !window_exists(hwnd) {
            return;
        }
        let flags = SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOOWNERZORDER;
        // SAFETY: valid top-level HWND checked above; failure is non-fatal.
        let _ = unsafe {
            SetWindowPos(
                hwnd_handle(hwnd),
                Some(HWND_TOPMOST),
                pos[0],
                pos[1],
                0,
                0,
                flags,
            )
        };
    }

    pub(crate) fn cursor_position() -> Option<[i32; 2]> {
        let mut pt = POINT::default();
        // SAFETY: `pt` is a valid out-pointer.
        unsafe { GetCursorPos(&mut pt) }.ok()?;
        Some([pt.x, pt.y])
    }

    pub(crate) fn begin_mouse_capture(hwnd: isize) {
        if !window_exists(hwnd) {
            return;
        }
        // SAFETY: capturing the mouse for a live HWND on this thread.
        unsafe { SetCapture(hwnd_handle(hwnd)) };
    }

    pub(crate) fn end_mouse_capture() {
        // SAFETY: releases mouse capture owned by this thread, if any.
        let _ = unsafe { ReleaseCapture() };
    }

    unsafe extern "system" fn enum_monitors_proc(
        monitor: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        if lparam.0 == 0 {
            return BOOL(0);
        }
        // SAFETY: `lparam` carries `&mut Vec<[i32; 4]>` for the enumeration call.
        let areas = unsafe { &mut *(lparam.0 as *mut Vec<[i32; 4]>) };
        if let Some(area) = work_area_of(monitor) {
            areas.push(area);
        }
        BOOL(1)
    }

    pub(crate) fn work_areas() -> Vec<[i32; 4]> {
        let mut areas: Vec<[i32; 4]> = Vec::new();
        let lparam = LPARAM((&mut areas as *mut Vec<[i32; 4]>) as isize);
        // SAFETY: callback only touches `areas` while `EnumDisplayMonitors` runs.
        let _ = unsafe { EnumDisplayMonitors(None, None, Some(enum_monitors_proc), lparam) };
        areas
    }

    pub(crate) fn primary_work_area() -> Option<[i32; 4]> {
        // SAFETY: pure monitor lookup; desktop window is owned by the OS.
        let monitor = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) };
        if !monitor.is_invalid() {
            return work_area_of(monitor);
        }
        // Fallback: monitor of the desktop window.
        let fallback = unsafe { MonitorFromWindow(GetDesktopWindow(), MONITOR_DEFAULTTOPRIMARY) };
        work_area_of(fallback)
    }
}

#[cfg(not(target_os = "windows"))]
mod imp {
    pub(crate) fn window_exists(_hwnd: isize) -> bool {
        false
    }

    pub(crate) fn find_island_window() -> Option<isize> {
        None
    }

    pub(crate) fn apply_island_styles(_hwnd: isize) {}

    pub(crate) fn assert_topmost(_hwnd: isize) {}

    pub(crate) fn window_rect(_hwnd: isize) -> Option<[i32; 4]> {
        None
    }

    pub(crate) fn window_position(_hwnd: isize) -> Option<[i32; 2]> {
        None
    }

    pub(crate) fn set_window_position(_hwnd: isize, _pos: [i32; 2]) {}

    pub(crate) fn cursor_position() -> Option<[i32; 2]> {
        None
    }

    pub(crate) fn begin_mouse_capture(_hwnd: isize) {}

    pub(crate) fn end_mouse_capture() {}

    pub(crate) fn work_areas() -> Vec<[i32; 4]> {
        Vec::new()
    }

    pub(crate) fn primary_work_area() -> Option<[i32; 4]> {
        None
    }
}

#[allow(unused_imports)] // Re-exported for the island UI in Task 11.
pub(crate) use imp::*;

#[cfg(test)]
mod tests {
    use super::{WS_EX_NOACTIVATE_BITS, WS_EX_TOOLWINDOW_BITS, with_island_ex_style};

    #[test]
    fn with_island_ex_style_adds_noactivate_and_toolwindow_preserving_bits() {
        let from_zero = with_island_ex_style(0);
        assert_eq!(
            from_zero & (WS_EX_NOACTIVATE_BITS | WS_EX_TOOLWINDOW_BITS),
            WS_EX_NOACTIVATE_BITS | WS_EX_TOOLWINDOW_BITS
        );
        assert_eq!(from_zero, 0x0800_0080);

        let with_existing = with_island_ex_style(0x1);
        assert_ne!(with_existing & 0x1, 0);
        assert_eq!(
            with_existing & (WS_EX_NOACTIVATE_BITS | WS_EX_TOOLWINDOW_BITS),
            WS_EX_NOACTIVATE_BITS | WS_EX_TOOLWINDOW_BITS
        );

        assert_eq!(with_island_ex_style(from_zero), from_zero);
        assert_eq!(with_island_ex_style(with_existing), with_existing);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_shim_styles_and_moves_hidden_window() {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, GWL_EXSTYLE, GetWindowLongPtrW, WINDOW_EX_STYLE,
            WS_EX_TOPMOST, WS_POPUP,
        };
        use windows::core::{PCWSTR, w};

        use crate::island::ISLAND_VIEWPORT_TITLE;

        use super::{
            apply_island_styles, assert_topmost, find_island_window, set_window_position,
            window_exists, window_position, window_rect,
        };

        struct TestWindow(HWND);

        impl Drop for TestWindow {
            fn drop(&mut self) {
                // SAFETY: this test owns the window on this thread.
                unsafe {
                    let _ = DestroyWindow(self.0);
                }
            }
        }

        // SAFETY: top-level hidden STATIC window owned by this process/thread.
        let hwnd = unsafe {
            let instance = GetModuleHandleW(None).expect("module handle");
            let title: Vec<u16> = ISLAND_VIEWPORT_TITLE
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                PCWSTR(title.as_ptr()),
                WS_POPUP,
                10,
                10,
                320,
                120,
                None,
                None,
                Some(instance.into()),
                None,
            )
            .expect("create hidden STATIC test window")
        };
        let guard = TestWindow(hwnd);
        let raw = hwnd.0 as isize;

        assert!(window_exists(raw));
        assert_eq!(find_island_window(), Some(raw));

        apply_island_styles(raw);
        // SAFETY: `hwnd` is alive and owned by this test.
        let ex_style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
        assert_ne!(ex_style & WS_EX_NOACTIVATE_BITS, 0);
        assert_ne!(ex_style & WS_EX_TOOLWINDOW_BITS, 0);

        set_window_position(raw, [123, 456]);
        assert_eq!(window_position(raw), Some([123, 456]));

        let rect = window_rect(raw).expect("window rect");
        assert!(
            rect[2] > 0 && rect[3] > 0,
            "expected non-zero size: {rect:?}"
        );

        assert_topmost(raw);
        // SAFETY: `hwnd` is still alive.
        let ex_style_after = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
        assert_ne!(ex_style_after & WS_EX_TOPMOST.0, 0);

        drop(guard);
        assert!(!window_exists(raw));
    }
}
