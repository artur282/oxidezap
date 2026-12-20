//! Windows stand-in for the Linux X11 integration.
//!
//! The module keeps the same surface as `src/x11.rs` so the shared application
//! code is identical on both platforms. On Windows the value stored in
//! `Window` is an `HWND` (a handle table index, not an X11 id). Only the
//! operations the application actually needs are implemented with Win32; the
//! X11-specific queries (root position, stack order, transients) stay neutral.
//!
//! See docs/windows-port.md.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use anyhow::Result;

use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetParent, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, IsIconic,
    IsWindowVisible, IsZoomed, SW_HIDE, SW_RESTORE, SW_SHOW, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SetForegroundWindow, SetWindowPos,
    ShowWindow,
};

/// Windows window identifier: the raw `HWND` as an integer. X11 uses `u32`.
pub type Window = usize;

/// Returns the native `HWND` behind a GPUI window.
///
/// `gpui::Window` has an inherent `window_handle()` that returns a logical
/// `AnyWindowHandle`, so the `raw_window_handle::HasWindowHandle` trait method
/// has to be called explicitly.
pub fn native_window(window: &gpui::Window) -> Option<Window> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let handle = <gpui::Window as HasWindowHandle>::window_handle(window).ok()?;
    match handle.as_raw() {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get() as Window),
        _ => None,
    }
}

fn hwnd(window: Window) -> HWND {
    window as HWND
}

fn tagged_windows() -> &'static Mutex<HashMap<Window, String>> {
    static TAGS: OnceLock<Mutex<HashMap<Window, String>>> = OnceLock::new();
    TAGS.get_or_init(|| Mutex::new(HashMap::new()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geometry {
    pub x: i16,
    pub y: i16,
    pub width: u16,
    pub height: u16,
}

/// One top-level window seen while discovering a newly opened account window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowInfo {
    pub window: Window,
    pub title: Option<String>,
    pub account_tag: Option<String>,
}

/// Windows account tagging is done directly from the GPUI window handle; there
/// is no window tree to scan, so selection never runs.
pub fn select_account_window(
    _known_windows: &[Window],
    _candidates: &[WindowInfo],
    _account_id: &str,
    _expected_title: &str,
) -> Option<Window> {
    None
}

/// Minimal Win32 window operations. `root` is unused on Windows.
pub struct X11 {
    pub root: Window,
}

impl X11 {
    pub fn connect() -> Result<Self> {
        Ok(Self { root: 0 })
    }

    pub fn find_account_window(&self, account_id: &str) -> Result<Option<Window>> {
        Ok(tagged_windows().lock().ok().and_then(|tags| {
            tags.iter()
                .find_map(|(window, tag)| (tag == account_id).then_some(*window))
        }))
    }

    /// The shared tagging flow only scans platform windows on X11. On Windows
    /// the HWND is registered in `AppModel::finish_open_account`, so there is
    /// nothing to enumerate here.
    pub fn account_window_candidates(&self) -> Result<Vec<Window>> {
        Ok(Vec::new())
    }

    pub fn tag_account(&self, window: Window, account_id: &str) -> Result<()> {
        if let Ok(mut tags) = tagged_windows().lock() {
            tags.insert(window, account_id.to_string());
        }
        Ok(())
    }

    pub fn account_for(&self, window: Window) -> Option<String> {
        tagged_windows().lock().ok()?.get(&window).cloned()
    }

    pub fn title_of(&self, window: Window) -> Option<String> {
        let mut buffer = [0u16; 512];
        let len = unsafe { GetWindowTextW(hwnd(window), buffer.as_mut_ptr(), buffer.len() as i32) };
        if len <= 0 {
            return None;
        }
        Some(String::from_utf16_lossy(&buffer[..len as usize]))
    }

    pub fn pid_of(&self, window: Window) -> Option<u32> {
        let mut pid = 0u32;
        let thread = unsafe { GetWindowThreadProcessId(hwnd(window), &mut pid) };
        (thread != 0).then_some(pid)
    }

    pub fn class_of(&self, window: Window) -> Option<String> {
        let mut buffer = [0u16; 256];
        let len = unsafe { GetClassNameW(hwnd(window), buffer.as_mut_ptr(), buffer.len() as i32) };
        if len <= 0 {
            return None;
        }
        Some(String::from_utf16_lossy(&buffer[..len as usize]))
    }

    pub fn root_position(&self, window: Window) -> Result<(i32, i32)> {
        let mut rect = RECT::default();
        if unsafe { GetWindowRect(hwnd(window), &mut rect) } == 0 {
            return Ok((0, 0));
        }
        Ok((rect.left, rect.top))
    }

    pub fn geometry(&self, window: Window) -> Result<Geometry> {
        let mut rect = RECT::default();
        if unsafe { GetWindowRect(hwnd(window), &mut rect) } == 0 {
            return Ok(Geometry {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            });
        }
        Ok(Geometry {
            x: rect.left.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
            y: rect.top.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
            width: (rect.right - rect.left).clamp(0, u16::MAX as i32) as u16,
            height: (rect.bottom - rect.top).clamp(0, u16::MAX as i32) as u16,
        })
    }

    pub fn parent_of(&self, window: Window) -> Result<Window> {
        let parent = unsafe { GetParent(hwnd(window)) };
        Ok(if parent.is_null() {
            window
        } else {
            parent as Window
        })
    }

    pub fn is_viewable(&self, window: Window) -> Result<bool> {
        Ok(unsafe { IsWindowVisible(hwnd(window)) } != 0)
    }

    /// Ownership/transient hints are an X11 concept; the embedded webview is a
    /// child of the GPUI window and does not need one.
    pub fn transient_for(&self, _window: Window) -> Option<Window> {
        None
    }

    /// Idle time arrives from the Windows session listener; the X11 idle query
    /// has no direct equivalent here.
    pub fn idle_ms(&self) -> Option<u32> {
        None
    }

    pub fn set_transient(&self, _window: Window, _parent: Window) -> Result<()> {
        Ok(())
    }

    pub fn configure(&self, window: Window, x: i32, y: i32, width: u32, height: u32) -> Result<()> {
        let hwnd = hwnd(window) as isize;
        // Resize from a separate thread so the resulting WM_SIZE/WM_MOVE is
        // queued to GPUI after the current update instead of re-entering its
        // borrowed state (which produced "RefCell already borrowed" errors).
        std::thread::Builder::new()
            .name("oxidezap-window-resize".into())
            .spawn(move || unsafe {
                let hwnd = hwnd as HWND;
                // A maximized or minimized window ignores a plain SetWindowPos
                // for its restore bounds; restore it first so mini mode works.
                if IsZoomed(hwnd) != 0 || IsIconic(hwnd) != 0 {
                    ShowWindow(hwnd, SW_RESTORE);
                }
                SetWindowPos(
                    hwnd,
                    std::ptr::null_mut(),
                    x,
                    y,
                    width as i32,
                    height as i32,
                    SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                );
            })
            .map_err(|error| {
                anyhow::anyhow!("could not start the window resize thread: {error}")
            })?;
        Ok(())
    }

    pub fn raise(&self, window: Window) -> Result<()> {
        let _ = unsafe {
            SetWindowPos(
                hwnd(window),
                std::ptr::null_mut(),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            )
        };
        Ok(())
    }

    pub fn unmap(&self, window: Window) -> Result<()> {
        unsafe {
            ShowWindow(hwnd(window), SW_HIDE);
        }
        Ok(())
    }

    pub fn map(&self, window: Window) -> Result<()> {
        let _ = unsafe {
            SetWindowPos(
                hwnd(window),
                std::ptr::null_mut(),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            )
        };
        Ok(())
    }

    /// Windows resolves physical monitors through GPUI; the X11 RandR path is
    /// not available, so app code falls back to `display_monitor_areas`.
    pub fn monitor_areas(&self) -> Vec<crate::settings::MonitorArea> {
        Vec::new()
    }

    /// No X11 class matching on Windows; palette focus uses the GPUI window.
    pub fn find_window_by_class(&self, _class: &str) -> Result<Option<Window>> {
        Ok(None)
    }

    pub fn focus_window(&self, _window: Window) -> Result<()> {
        Ok(())
    }

    pub fn activate(&self, window: Window) -> Result<()> {
        unsafe {
            ShowWindow(hwnd(window), SW_SHOW);
        }
        let _ = unsafe { SetForegroundWindow(hwnd(window)) };
        Ok(())
    }
}
