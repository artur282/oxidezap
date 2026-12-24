//! Platform-specific native window and desktop integration.

#[cfg(target_os = "linux")]
pub type NativeWindow = u32;
#[cfg(target_os = "windows")]
pub type NativeWindow = u64;

#[cfg(target_os = "linux")]
pub use crate::x11::{WindowInfo, X11 as Native, select_account_window};

#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
pub use windows::{Native, no_console_window, start_system_lock_watchers, toggle_window_maximized};

/// Prevents a console window from flashing when a GUI process spawns a
/// console program such as `curl`, `wget` or `ffmpeg` on Windows.
#[cfg(not(target_os = "windows"))]
pub fn no_console_window(_command: &mut std::process::Command) {}

#[cfg(target_os = "linux")]
pub type RestartGuard = std::os::unix::net::UnixStream;
#[cfg(target_os = "windows")]
pub type RestartGuard = ();

/// Starts the replacement executable once this process exits. On Unix a pipe
/// keeps the new process waiting for EOF; on Windows the child starts with
/// `--wait-pid` and waits for the old process to disappear before taking the
/// single-instance lock.
#[cfg(target_os = "linux")]
pub fn relaunch_after_exit(path: &std::path::Path) -> std::io::Result<RestartGuard> {
    use std::os::unix::net::UnixStream;
    use std::process::{Command, Stdio};

    let (reader, writer) = UnixStream::pair()?;
    let reader = std::os::fd::OwnedFd::from(reader);
    Command::new("sh")
        .arg("-c")
        .arg("cat >/dev/null; exec \"$0\"")
        .arg(path)
        .stdin(Stdio::from(reader))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(writer)
}

#[cfg(target_os = "windows")]
pub fn relaunch_after_exit(path: &std::path::Path) -> std::io::Result<RestartGuard> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    Command::new(path)
        .arg("--wait-pid")
        .arg(std::process::id().to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
        .spawn()?;
    Ok(())
}

#[cfg(target_os = "windows")]
pub fn wait_for_process_exit(pid: u32) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };

    // SAFETY: OpenProcess only requests synchronization rights on the PID.
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        return;
    }
    // SAFETY: wait up to 30 s for the previous instance to exit, then close.
    unsafe {
        WaitForSingleObject(handle, 30_000);
        CloseHandle(handle);
    }
}
