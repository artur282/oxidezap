#[cfg(target_os = "linux")]
use std::collections::HashMap;
#[cfg(target_os = "linux")]
use std::thread::JoinHandle;

#[cfg(target_os = "linux")]
use crossbeam_channel::{Sender, bounded};
#[cfg(target_os = "linux")]
use tracing::{debug, warn};
#[cfg(target_os = "linux")]
use zbus::Variant;

#[cfg(target_os = "linux")]
pub const LAUNCHER_ENTRY_PATH: &str = "/com/canonical/Unity/LauncherEntry";
#[cfg(target_os = "linux")]
pub const LAUNCHER_ENTRY_INTERFACE: &str = "com.canonical.Unity.LauncherEntry";
#[cfg(target_os = "linux")]
pub const APP_URI: &str = "application://oxidezap.desktop";

/// Publishes the unread count through the Unity LauncherEntry D-Bus API, which
/// is understood by Unity, KDE, and several other Linux desktops. Failures are
/// non-fatal: the tray tooltip is always available.
#[cfg(target_os = "linux")]
pub struct Badge {
    tx: Sender<u32>,
    _thread: JoinHandle<()>,
}

#[cfg(target_os = "linux")]
impl Badge {
    pub fn start() -> Self {
        let (tx, rx) = bounded::<u32>(8);
        let thread = std::thread::Builder::new()
            .name("oxidezap-badge".into())
            .spawn(move || {
                let connection = match zbus::block_on(zbus::Connection::session()) {
                    Ok(connection) => connection,
                    Err(error) => {
                        warn!(%error, "launcher badge unavailable: no session bus");
                        return;
                    }
                };

                for count in rx {
                    let mut properties: HashMap<&str, Variant<'_>> = HashMap::new();
                    properties.insert("count", Variant::from(count));
                    properties.insert("count-visible", Variant::from(count > 0));
                    let body = (APP_URI, properties);
                    if let Err(error) = zbus::block_on(connection.emit_signal(
                        None::<&str>,
                        LAUNCHER_ENTRY_PATH,
                        LAUNCHER_ENTRY_INTERFACE,
                        "Update",
                        &body,
                    )) {
                        debug!(%error, "could not update the launcher badge");
                    }
                }
            })
            .expect("could not start the launcher badge thread");

        Self {
            tx,
            _thread: thread,
        }
    }

    pub fn set(&self, count: u32) {
        let _ = self.tx.try_send(count);
    }
}

/// Windows taskbar badges need an HWND owned by the shell integration layer;
/// the tray icon and tooltip already carry unread state, so this stays a no-op.
#[cfg(target_os = "windows")]
pub struct Badge;

#[cfg(target_os = "windows")]
impl Badge {
    pub fn start() -> Self {
        Self
    }

    pub fn set(&self, _count: u32) {}
}
