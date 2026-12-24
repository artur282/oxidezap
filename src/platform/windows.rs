//! Win32 native window helpers and session watchers.

use std::sync::OnceLock;

use anyhow::Result;
use crossbeam_channel::Sender;
use tracing::{debug, warn};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::RemoteDesktop::{
    NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification, WTSUnRegisterSessionNotification,
};
use windows_sys::Win32::System::SystemInformation::GetTickCount;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GetMessageW, HWND_NOTOPMOST, HWND_TOPMOST, IsWindowVisible, IsZoomed, MSG, RegisterClassExW,
    SW_HIDE, SW_MAXIMIZE, SW_RESTORE, SW_SHOW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SetForegroundWindow, SetWindowPos, ShowWindow, ShowWindowAsync, TranslateMessage, WNDCLASSEXW,
    WS_POPUP,
};

use crate::app::SystemLockEvent;
use crate::platform::NativeWindow;
use crate::settings::MonitorArea;

const WM_DESTROY: u32 = 0x0002;
const WM_POWERBROADCAST: u32 = 0x0218;
const WM_WTSSESSION_CHANGE: u32 = 0x02B1;
const PBT_APMSUSPEND: usize = 0x0004;
const PBT_APMRESUMESUSPEND: usize = 0x0007;
const PBT_APMRESUMEAUTOMATIC: usize = 0x0012;
const WTS_SESSION_LOCK: usize = 0x7;

#[derive(Default)]
pub struct Native;

fn hwnd(window: NativeWindow) -> HWND {
    window as usize as HWND
}

/// Keeps Windows from opening a console window for a console-subsystem child
/// process spawned by this GUI app.
pub fn no_console_window(command: &mut std::process::Command) {
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    command.creation_flags(CREATE_NO_WINDOW);
}

/// Maximizes or restores a GPUI window, like the title bar button and
/// double-click do on the other platforms. `ShowWindowAsync` keeps the
/// resulting move/size callbacks out of the current GPUI input dispatch.
pub fn toggle_window_maximized(window: NativeWindow) {
    // SAFETY: the HWND belongs to the GPUI window tracked by the model.
    unsafe {
        let hwnd = hwnd(window);
        if IsZoomed(hwnd) != 0 {
            ShowWindowAsync(hwnd, SW_RESTORE);
        } else {
            ShowWindowAsync(hwnd, SW_MAXIMIZE);
        }
    }
}

impl Native {
    pub fn connect() -> Result<Self> {
        Ok(Self)
    }

    pub fn account_window_candidates(&self) -> Result<Vec<NativeWindow>> {
        Ok(Vec::new())
    }

    pub fn find_account_window(&self, _account_id: &str) -> Result<Option<NativeWindow>> {
        Ok(None)
    }

    pub fn tag_account(&self, _window: NativeWindow, _account_id: &str) -> Result<()> {
        Ok(())
    }

    pub fn account_for(&self, _window: NativeWindow) -> Option<String> {
        None
    }

    pub fn title_of(&self, _window: NativeWindow) -> Option<String> {
        None
    }

    pub fn activate(&self, window: NativeWindow) -> Result<()> {
        let hwnd = hwnd(window);
        // SAFETY: the HWND comes from the GPUI window tracked by the model.
        unsafe {
            ShowWindow(hwnd, SW_SHOW);
            BringWindowToTop(hwnd);
            let _ = SetForegroundWindow(hwnd);
        }
        Ok(())
    }

    pub fn focus_window(&self, window: NativeWindow) -> Result<()> {
        self.activate(window)
    }

    pub fn configure(
        &self,
        _window: NativeWindow,
        _x: i32,
        _y: i32,
        _width: u32,
        _height: u32,
    ) -> Result<()> {
        // GPUI creates and places Windows windows from the saved WindowBounds
        // and resizes them through its executor. Calling SetWindowPos here
        // would synchronously deliver WM_MOVE while the model still borrows
        // the app, re-entering GPUI's async move callback and panicking.
        Ok(())
    }

    pub fn is_viewable(&self, window: NativeWindow) -> Result<bool> {
        // SAFETY: querying a process-owned HWND.
        Ok(unsafe { IsWindowVisible(hwnd(window)) != 0 })
    }

    pub fn transient_for(&self, _window: NativeWindow) -> Option<NativeWindow> {
        None
    }

    pub fn find_window_by_class(&self, _class: &str) -> Result<Option<NativeWindow>> {
        Ok(None)
    }

    pub fn monitor_areas(&self) -> Vec<MonitorArea> {
        // GPUI exposes logical per-monitor bounds on Windows; an empty list
        // makes the app fall back to them.
        Vec::new()
    }

    pub fn idle_ms(&self) -> Option<u32> {
        let mut info = LASTINPUTINFO {
            cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
            dwTime: 0,
        };
        // SAFETY: valid LASTINPUTINFO structure.
        if unsafe { GetLastInputInfo(&mut info) } == 0 {
            return None;
        }
        // SAFETY: GetTickCount has no preconditions.
        let now = unsafe { GetTickCount() };
        Some(now.wrapping_sub(info.dwTime))
    }

    pub fn unmap(&self, window: NativeWindow) -> Result<()> {
        // SAFETY: hiding a process-owned window.
        unsafe {
            ShowWindow(hwnd(window), SW_HIDE);
        }
        Ok(())
    }

    pub fn map(&self, window: NativeWindow) -> Result<()> {
        // SAFETY: showing a process-owned window.
        unsafe {
            ShowWindow(hwnd(window), SW_SHOW);
        }
        Ok(())
    }

    pub fn raise(&self, window: NativeWindow) -> Result<()> {
        // SAFETY: raising a process-owned window.
        unsafe {
            BringWindowToTop(hwnd(window));
        }
        Ok(())
    }

    pub fn set_always_on_top(&self, window: NativeWindow, enabled: bool) -> Result<()> {
        // SAFETY: changing the Z order of a process-owned window.
        let ok = unsafe {
            SetWindowPos(
                hwnd(window),
                if enabled {
                    HWND_TOPMOST
                } else {
                    HWND_NOTOPMOST
                },
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            )
        };
        if ok == 0 {
            warn!("SetWindowPos failed while updating always-on-top");
        }
        Ok(())
    }

    pub fn leave_maximized(&self, window: NativeWindow) -> Result<()> {
        // SAFETY: restoring a process-owned window without re-entering GPUI's
        // move/size callbacks during the current app borrow.
        unsafe {
            if IsZoomed(hwnd(window)) != 0 {
                ShowWindowAsync(hwnd(window), SW_RESTORE);
            }
        }
        Ok(())
    }

    pub fn set_window_min_size(
        &self,
        _window: NativeWindow,
        _width: f32,
        _height: f32,
    ) -> Result<()> {
        // GPUI sets the initial minimum size from WindowOptions. Dynamic
        // WM_GETMINMAXINFO subclassing is not implemented on Windows yet.
        Ok(())
    }
}

static LOCK_NOTIFY_TX: OnceLock<Sender<SystemLockEvent>> = OnceLock::new();

unsafe extern "system" fn lock_window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_WTSSESSION_CHANGE => {
            if wparam == WTS_SESSION_LOCK
                && let Some(tx) = LOCK_NOTIFY_TX.get()
            {
                let _ = tx.send(SystemLockEvent::ScreenLocked);
            }
            0
        }
        WM_POWERBROADCAST => {
            if let Some(tx) = LOCK_NOTIFY_TX.get() {
                if wparam == PBT_APMSUSPEND {
                    let _ = tx.send(SystemLockEvent::Suspend);
                } else if wparam == PBT_APMRESUMESUSPEND || wparam == PBT_APMRESUMEAUTOMATIC {
                    let _ = tx.send(SystemLockEvent::Resume);
                }
            }
            1
        }
        WM_DESTROY => 0,
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// Starts the Windows session watcher on a dedicated thread. It receives
/// WM_WTSSESSION_CHANGE (desktop lock) and WM_POWERBROADCAST (suspend/resume)
/// through a hidden top-level window. Failures are logged and ignored.
pub fn start_system_lock_watchers(tx: Sender<SystemLockEvent>) {
    if LOCK_NOTIFY_TX.set(tx).is_err() {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("oxidezap-session-watcher".to_string())
        .spawn(|| {
            let class_name: Vec<u16> = "OxideZapSessionWatcher\0".encode_utf16().collect();
            // SAFETY: GetModuleHandleW(null) returns the current module handle.
            let hinstance = unsafe { GetModuleHandleW(std::ptr::null()) };
            let class = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: 0,
                lpfnWndProc: Some(lock_window_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance,
                hIcon: std::ptr::null_mut(),
                hCursor: std::ptr::null_mut(),
                hbrBackground: std::ptr::null_mut(),
                lpszMenuName: std::ptr::null(),
                lpszClassName: class_name.as_ptr(),
                hIconSm: std::ptr::null_mut(),
            };
            // SAFETY: class is a valid WNDCLASSEXW for the duration of the call.
            if unsafe { RegisterClassExW(&class) } == 0 {
                warn!("could not register the session watcher window class");
                return;
            }
            // SAFETY: creating a hidden top-level window used only for broadcasts.
            let window = unsafe {
                CreateWindowExW(
                    0,
                    class_name.as_ptr(),
                    class_name.as_ptr(),
                    WS_POPUP,
                    0,
                    0,
                    0,
                    0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    hinstance,
                    std::ptr::null(),
                )
            };
            if window.is_null() {
                warn!("could not create the session watcher window");
                return;
            }
            // SAFETY: register the window for WTS session notifications.
            let registered =
                unsafe { WTSRegisterSessionNotification(window, NOTIFY_FOR_THIS_SESSION) };
            if registered == 0 {
                debug!("WTS session notifications unavailable");
            }
            let mut msg: MSG = unsafe { std::mem::zeroed() };
            // SAFETY: standard Win32 message loop for this thread's window.
            while unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) } > 0 {
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            unsafe {
                if registered != 0 {
                    let _ = WTSUnRegisterSessionNotification(window);
                }
                DestroyWindow(window);
            }
        });
    if let Err(error) = spawned {
        warn!(%error, "could not start the Windows session watcher");
    }
}
