//! Cross-platform native window shim for the floating island viewport.
//!
//! On Windows this wraps the small set of Win32 calls the island needs
//! (enumeration by process/title, extended styles, topmost positioning, work
//! areas and mouse capture). Other platforms get no-op stubs so callers stay
//! platform-agnostic.

#![cfg_attr(not(target_os = "windows"), allow(dead_code))]

/// `WS_EX_NOACTIVATE` (numeric so the pure helper stays cross-platform).
pub(crate) const WS_EX_NOACTIVATE_BITS: u32 = 0x0800_0000;
/// `WS_EX_TOOLWINDOW`.
pub(crate) const WS_EX_TOOLWINDOW_BITS: u32 = 0x0000_0080;
/// `WS_EX_APPWINDOW` (winit adds it on creation; it forces taskbar/Alt+Tab).
pub(crate) const WS_EX_APPWINDOW_BITS: u32 = 0x0004_0000;

/// Adds `WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW` to `current` and clears
/// `WS_EX_APPWINDOW`, preserving every other extended window style bit. Pure
/// and idempotent.
pub(crate) fn with_island_ex_style(current: u32) -> u32 {
    (current & !WS_EX_APPWINDOW_BITS) | WS_EX_NOACTIVATE_BITS | WS_EX_TOOLWINDOW_BITS
}

#[cfg(target_os = "windows")]
mod imp {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTOPRIMARY, MONITORINFO,
        MonitorFromPoint, MonitorFromWindow,
    };
    use windows::Win32::System::Threading::GetCurrentProcessId;
    use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
    use windows::Win32::UI::WindowsAndMessaging::{
        CallWindowProcW, DefWindowProcW, EnumWindows, GWL_EXSTYLE, GWLP_WNDPROC, GetCursorPos,
        GetDesktopWindow, GetWindowLongPtrW, GetWindowRect, GetWindowTextW,
        GetWindowThreadProcessId, HWND_TOPMOST, IsWindow, MA_NOACTIVATE, SWP_FRAMECHANGED,
        SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SetWindowLongPtrW,
        SetWindowPos, WM_MOUSEACTIVATE, WM_NCDESTROY, WNDPROC,
    };
    use windows::core::BOOL;

    use crate::island::ISLAND_VIEWPORT_TITLE;

    use super::with_island_ex_style;

    fn hwnd_handle(hwnd: isize) -> HWND {
        HWND(hwnd as *mut core::ffi::c_void)
    }

    /// Previous window procedures of island windows we subclassed, keyed by
    /// HWND. Kept as `isize` so the map stays plain data.
    static PREV_PROCS: OnceLock<Mutex<HashMap<isize, isize>>> = OnceLock::new();

    fn prev_procs() -> &'static Mutex<HashMap<isize, isize>> {
        PREV_PROCS.get_or_init(|| Mutex::new(HashMap::new()))
    }

    fn lock_prev_procs() -> std::sync::MutexGuard<'static, HashMap<isize, isize>> {
        prev_procs()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    unsafe extern "system" fn island_wndproc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_MOUSEACTIVATE {
            // Keep the click for our controls but never activate the window.
            return LRESULT(MA_NOACTIVATE as isize);
        }

        let key = hwnd.0 as isize;
        // Never hold the map lock while calling into the previous proc: the
        // call may re-enter this hook with the same window.
        let prev = lock_prev_procs().get(&key).copied();
        let result = match prev {
            Some(prev) => {
                // SAFETY: `prev` came from `SetWindowLongPtrW` on this window.
                let prev_proc: WNDPROC = unsafe { core::mem::transmute(prev) };
                // SAFETY: forwarding the message unchanged to the saved proc.
                unsafe { CallWindowProcW(prev_proc, hwnd, msg, wparam, lparam) }
            }
            // SAFETY: fallback only when no previous proc is recorded.
            None => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        };

        if msg == WM_NCDESTROY {
            lock_prev_procs().remove(&key);
        }
        result
    }

    /// Subclasses the island window in-process so `WM_MOUSEACTIVATE` never
    /// activates it. Idempotent per HWND; only this window's proc is replaced.
    pub(crate) fn install_noactivate_hook(hwnd: isize) {
        if hwnd == 0 {
            return;
        }
        let mut procs = lock_prev_procs();
        if procs.contains_key(&hwnd) {
            return;
        }
        let hook = island_wndproc as *const () as isize;
        // SAFETY: replacing the wndproc of the live island window. A real
        // previous wndproc is never 0, so 0 means failure and we do not record it.
        let prev = unsafe { SetWindowLongPtrW(hwnd_handle(hwnd), GWLP_WNDPROC, hook) };
        if prev != 0 {
            procs.insert(hwnd, prev);
        }
    }

    /// Test-only inspection of the in-process hook registry.
    #[cfg(test)]
    pub(crate) fn noactivate_hook_installed(hwnd: isize) -> bool {
        lock_prev_procs().contains_key(&hwnd)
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
        install_noactivate_hook(hwnd);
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

pub(crate) use imp::*;

#[cfg(test)]
mod tests {
    use super::{
        WS_EX_APPWINDOW_BITS, WS_EX_NOACTIVATE_BITS, WS_EX_TOOLWINDOW_BITS, with_island_ex_style,
    };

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

        let with_appwindow = with_island_ex_style(0x1 | WS_EX_APPWINDOW_BITS);
        assert_ne!(with_appwindow & 0x1, 0);
        assert_eq!(with_appwindow & WS_EX_APPWINDOW_BITS, 0);
        assert_eq!(
            with_appwindow & (WS_EX_NOACTIVATE_BITS | WS_EX_TOOLWINDOW_BITS),
            WS_EX_NOACTIVATE_BITS | WS_EX_TOOLWINDOW_BITS
        );

        assert_eq!(with_island_ex_style(from_zero), from_zero);
        assert_eq!(with_island_ex_style(with_existing), with_existing);
        assert_eq!(with_island_ex_style(with_appwindow), with_appwindow);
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
            WS_EX_APPWINDOW_BITS, apply_island_styles, assert_topmost, find_island_window,
            set_window_position, window_exists, window_position, window_rect,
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
        assert_eq!(ex_style & WS_EX_APPWINDOW_BITS, 0);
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

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_noactivate_hook_returns_ma_noactivate_and_forwards() {
        use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, MA_NOACTIVATE, SendMessageW, WINDOW_EX_STYLE,
            WM_MOUSEACTIVATE, WM_NULL, WS_POPUP,
        };
        use windows::core::{PCWSTR, w};

        use super::apply_island_styles;

        struct TestWindow(HWND);

        impl Drop for TestWindow {
            fn drop(&mut self) {
                // SAFETY: this test owns the window on this thread.
                unsafe {
                    let _ = DestroyWindow(self.0);
                }
            }
        }

        // SAFETY: top-level hidden STATIC window owned by this process/thread,
        // with a title distinct from the real island viewport title.
        let make_window = || unsafe {
            let instance = GetModuleHandleW(None).expect("module handle");
            let title: Vec<u16> = "RusTidal Hook Test"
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
                200,
                80,
                None,
                None,
                Some(instance.into()),
                None,
            )
            .expect("create hidden STATIC hook test window")
        };
        let hwnd = make_window();
        let guard = TestWindow(hwnd);
        let raw = hwnd.0 as isize;

        // Twice to prove the hook is idempotent per HWND.
        apply_island_styles(raw);
        apply_island_styles(raw);
        assert!(super::noactivate_hook_installed(raw));

        // SAFETY: `hwnd` is alive and owned by this thread, so `SendMessageW`
        // runs the subclassed wndproc synchronously.
        let mouse_activate =
            unsafe { SendMessageW(hwnd, WM_MOUSEACTIVATE, Some(WPARAM(0)), Some(LPARAM(0))) };
        assert_eq!(mouse_activate, LRESULT(MA_NOACTIVATE as isize));

        // SAFETY: same live window; forwarding to the previous proc is alive.
        let null_result = unsafe { SendMessageW(hwnd, WM_NULL, Some(WPARAM(0)), Some(LPARAM(0))) };
        assert_eq!(null_result, LRESULT(0));

        // Destroying the window must remove its map entry (WM_NCDESTROY), so a
        // recreated HWND can be hooked cleanly again.
        drop(guard);
        assert!(!super::noactivate_hook_installed(raw));

        let hwnd2 = make_window();
        let guard2 = TestWindow(hwnd2);
        let raw2 = hwnd2.0 as isize;
        apply_island_styles(raw2);
        assert!(super::noactivate_hook_installed(raw2));
        // SAFETY: `hwnd2` is alive and owned by this thread.
        let mouse_activate2 =
            unsafe { SendMessageW(hwnd2, WM_MOUSEACTIVATE, Some(WPARAM(0)), Some(LPARAM(0))) };
        assert_eq!(mouse_activate2, LRESULT(MA_NOACTIVATE as isize));
        drop(guard2);
        assert!(!super::noactivate_hook_installed(raw2));
    }
}
