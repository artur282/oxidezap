#[cfg(target_os = "linux")]
use std::io::{ErrorKind, Read, Write};
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
#[cfg(target_os = "linux")]
use std::os::unix::net::UnixStream;
use std::thread::{self, JoinHandle};

use crossbeam_channel::{Receiver, Sender, unbounded};
#[cfg(target_os = "linux")]
use tracing::{debug, info, warn};
#[cfg(target_os = "windows")]
use tracing::{debug, info, warn};
#[cfg(target_os = "linux")]
use x11rb::connection::Connection;
#[cfg(target_os = "linux")]
use x11rb::protocol::Event;
#[cfg(target_os = "linux")]
use x11rb::protocol::xproto::{ConnectionExt as _, GrabMode, Keycode, ModMask, Window};

use crate::shortcut::Shortcut;
#[cfg(target_os = "windows")]
use crate::shortcut::{NamedKey, ShortcutKey};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HotkeyAction {
    Toggle,
    BossKey,
    CommandPalette,
}

/// The global shortcuts the hotkey thread grabs. A shortcut that duplicates a
/// higher-priority binding is dropped because the actions would be
/// indistinguishable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HotkeyBindings {
    pub toggle: Shortcut,
    pub boss_key: Option<Shortcut>,
    pub command_palette: Option<Shortcut>,
}

impl HotkeyBindings {
    pub fn new(
        toggle: Shortcut,
        boss_key: Option<Shortcut>,
        command_palette: Option<Shortcut>,
    ) -> Self {
        let boss_key = boss_key.filter(|boss_key| *boss_key != toggle);
        let command_palette =
            command_palette.filter(|shortcut| *shortcut != toggle && Some(*shortcut) != boss_key);
        Self {
            toggle,
            boss_key,
            command_palette,
        }
    }

    fn entries(self) -> impl Iterator<Item = (Shortcut, HotkeyAction)> {
        std::iter::once((self.toggle, HotkeyAction::Toggle))
            .chain(
                self.boss_key
                    .map(|shortcut| (shortcut, HotkeyAction::BossKey)),
            )
            .chain(
                self.command_palette
                    .map(|shortcut| (shortcut, HotkeyAction::CommandPalette)),
            )
    }
}

enum Command {
    Set(HotkeyBindings),
    Stop,
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
struct Grab {
    keycode: Keycode,
    mask: u16,
    action: HotkeyAction,
}

#[cfg(target_os = "linux")]
impl Grab {
    fn variants(self) -> [u16; 4] {
        let lock = u16::from(ModMask::LOCK);
        let num_lock = u16::from(ModMask::M2);
        [
            self.mask,
            self.mask | lock,
            self.mask | num_lock,
            self.mask | lock | num_lock,
        ]
    }
}

#[cfg(target_os = "linux")]
pub struct HotkeyHandle {
    tx: Sender<Command>,
    wake: UnixStream,
    _thread: JoinHandle<()>,
}

#[cfg(target_os = "linux")]
impl HotkeyHandle {
    fn wake_thread(&self) {
        if let Ok(mut wake) = self.wake.try_clone() {
            let _ = wake.write(&[1]);
        }
    }

    pub fn set(&self, bindings: HotkeyBindings) {
        let _ = self.tx.send(Command::Set(bindings));
        self.wake_thread();
    }

    pub fn stop(&self) {
        let _ = self.tx.send(Command::Stop);
        self.wake_thread();
    }
}

#[cfg(target_os = "linux")]
pub fn start(shortcut: Shortcut, actions: Sender<HotkeyAction>) -> HotkeyHandle {
    let (tx, rx) = unbounded();
    let (wake_reader, wake_writer) = UnixStream::pair().expect("could not create a wake pipe");
    let _ = wake_reader.set_nonblocking(true);
    let thread = thread::Builder::new()
        .name("oxidezap-hotkey".into())
        .spawn(move || run(rx, actions, wake_reader))
        .expect("could not start the global shortcut thread");
    let handle = HotkeyHandle {
        tx,
        wake: wake_writer,
        _thread: thread,
    };
    handle.set(HotkeyBindings::new(shortcut, None, None));
    handle
}

#[cfg(target_os = "windows")]
pub struct HotkeyHandle {
    tx: Sender<Command>,
    thread_id: u32,
    _thread: JoinHandle<()>,
}

#[cfg(target_os = "windows")]
impl HotkeyHandle {
    fn wake_thread(&self) {
        // SAFETY: posting a private wake message to the hotkey thread's queue.
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::PostThreadMessageW(
                self.thread_id,
                WINDOWS_HOTKEY_WAKE,
                0,
                0,
            );
        }
    }

    pub fn set(&self, bindings: HotkeyBindings) {
        let _ = self.tx.send(Command::Set(bindings));
        self.wake_thread();
    }

    pub fn stop(&self) {
        let _ = self.tx.send(Command::Stop);
        self.wake_thread();
    }
}

#[cfg(target_os = "windows")]
const WINDOWS_HOTKEY_WAKE: u32 = 0x8000;

#[cfg(target_os = "windows")]
pub fn start(shortcut: Shortcut, actions: Sender<HotkeyAction>) -> HotkeyHandle {
    use crossbeam_channel::bounded;
    use std::time::Duration;

    let (tx, rx) = unbounded();
    let (thread_id_tx, thread_id_rx) = bounded::<u32>(1);
    let thread = thread::Builder::new()
        .name("oxidezap-hotkey".into())
        .spawn(move || run_windows(rx, actions, thread_id_tx))
        .expect("could not start the global shortcut thread");
    let thread_id = thread_id_rx
        .recv_timeout(Duration::from_secs(2))
        .unwrap_or(0);
    let handle = HotkeyHandle {
        tx,
        thread_id,
        _thread: thread,
    };
    handle.set(HotkeyBindings::new(shortcut, None, None));
    handle
}

#[cfg(target_os = "windows")]
fn run_windows(rx: Receiver<Command>, actions: Sender<HotkeyAction>, thread_id_tx: Sender<u32>) {
    use crossbeam_channel::TryRecvError;
    use std::collections::HashMap;
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, MsgWaitForMultipleObjects, PM_NOREMOVE, PM_REMOVE, PeekMessageW,
        QS_ALLINPUT, TranslateMessage, WM_HOTKEY,
    };

    let mut msg: windows_sys::Win32::UI::WindowsAndMessaging::MSG = unsafe { std::mem::zeroed() };
    // Force creation of this thread's message queue before publishing its id.
    // SAFETY: valid out pointer and PM_NOREMOVE peeks without dispatching.
    unsafe {
        PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_NOREMOVE);
    }
    // SAFETY: GetCurrentThreadId has no preconditions.
    let thread_id = unsafe { GetCurrentThreadId() };
    let _ = thread_id_tx.send(thread_id);

    let mut registered: HashMap<i32, HotkeyAction> = HashMap::new();
    loop {
        match rx.try_recv() {
            Ok(command) => match command {
                Command::Set(bindings) => {
                    for id in registered.keys() {
                        // SAFETY: unregistering ids previously registered on this thread.
                        unsafe {
                            let _ = UnregisterHotKey(std::ptr::null_mut(), *id);
                        }
                    }
                    registered.clear();
                    let mut next_id: i32 = 1;
                    for (shortcut, action) in bindings.entries() {
                        let Some((modifiers, vk)) = windows_hotkey(shortcut) else {
                            continue;
                        };
                        let id = next_id;
                        // SAFETY: registering a hotkey on this thread's message queue.
                        let ok = unsafe { RegisterHotKey(std::ptr::null_mut(), id, modifiers, vk) };
                        if ok == 0 {
                            warn!(
                                shortcut = %shortcut,
                                "could not register the global shortcut; another application may own it"
                            );
                            continue;
                        }
                        registered.insert(id, action);
                        next_id += 1;
                        info!(shortcut = %shortcut, "global shortcut registered");
                    }
                }
                Command::Stop => {
                    for id in registered.keys() {
                        // SAFETY: unregistering ids previously registered on this thread.
                        unsafe {
                            let _ = UnregisterHotKey(std::ptr::null_mut(), *id);
                        }
                    }
                    return;
                }
            },
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                for id in registered.keys() {
                    // SAFETY: unregistering ids previously registered on this thread.
                    unsafe {
                        let _ = UnregisterHotKey(std::ptr::null_mut(), *id);
                    }
                }
                return;
            }
        }

        // SAFETY: pumping this thread's message queue; WM_HOTKEY carries the
        // registered id in wParam.
        unsafe {
            while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                if msg.message == WM_HOTKEY {
                    let id = msg.wParam as i32;
                    if let Some(action) = registered.get(&id) {
                        debug!(id, ?action, "global shortcut pressed");
                        let _ = actions.try_send(*action);
                    }
                } else {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            MsgWaitForMultipleObjects(0, std::ptr::null(), 0, 1000, QS_ALLINPUT);
        }
    }
}

#[cfg(target_os = "windows")]
const WINDOWS_MOD_ALT: u32 = 0x0001;
#[cfg(target_os = "windows")]
const WINDOWS_MOD_CONTROL: u32 = 0x0002;
#[cfg(target_os = "windows")]
const WINDOWS_MOD_SHIFT: u32 = 0x0004;
#[cfg(target_os = "windows")]
const WINDOWS_MOD_WIN: u32 = 0x0008;
#[cfg(target_os = "windows")]
const WINDOWS_MOD_NOREPEAT: u32 = 0x4000;

#[cfg(target_os = "windows")]
fn windows_virtual_key(key: ShortcutKey) -> Option<u32> {
    match key {
        ShortcutKey::Char(ch) if ch.is_ascii_alphabetic() => {
            Some(u32::from(ch.to_ascii_uppercase() as u8))
        }
        ShortcutKey::Char(ch) if ch.is_ascii_digit() => Some(u32::from(ch as u8)),
        ShortcutKey::Char(ch) => match ch {
            '-' => Some(0xBD),
            '=' => Some(0xBB),
            '[' => Some(0xDB),
            ']' => Some(0xDD),
            ';' => Some(0xBA),
            '\'' => Some(0xDE),
            ',' => Some(0xBC),
            '.' => Some(0xBE),
            '/' => Some(0xBF),
            '\\' => Some(0xDC),
            '`' => Some(0xC0),
            _ => None,
        },
        ShortcutKey::Function(number) if (1..=24).contains(&number) => {
            Some(0x70 + u32::from(number) - 1)
        }
        ShortcutKey::Function(_) => None,
        ShortcutKey::Named(key) => Some(match key {
            NamedKey::Space => 0x20,
            NamedKey::Enter => 0x0D,
            NamedKey::Escape => 0x1B,
            NamedKey::Tab => 0x09,
            NamedKey::Backspace => 0x08,
            NamedKey::Delete => 0x2E,
            NamedKey::Insert => 0x2D,
            NamedKey::Home => 0x24,
            NamedKey::End => 0x23,
            NamedKey::PageUp => 0x21,
            NamedKey::PageDown => 0x22,
            NamedKey::Left => 0x25,
            NamedKey::Up => 0x26,
            NamedKey::Right => 0x27,
            NamedKey::Down => 0x28,
        }),
    }
}

#[cfg(target_os = "windows")]
fn windows_hotkey(shortcut: Shortcut) -> Option<(u32, u32)> {
    let mut modifiers = WINDOWS_MOD_NOREPEAT;
    if shortcut.ctrl {
        modifiers |= WINDOWS_MOD_CONTROL;
    }
    if shortcut.alt {
        modifiers |= WINDOWS_MOD_ALT;
    }
    if shortcut.shift {
        modifiers |= WINDOWS_MOD_SHIFT;
    }
    if shortcut.super_key {
        modifiers |= WINDOWS_MOD_WIN;
    }
    Some((modifiers, windows_virtual_key(shortcut.key)?))
}

#[cfg(target_os = "linux")]
fn run(rx: Receiver<Command>, actions: Sender<HotkeyAction>, mut wake: UnixStream) {
    let (conn, screen_num) = match x11rb::connect(None) {
        Ok(connection) => connection,
        Err(error) => {
            warn!(%error, "global shortcut unavailable: could not connect to X11");
            return;
        }
    };
    let root = conn.setup().roots[screen_num].root;
    let min_keycode = conn.setup().min_keycode;
    let max_keycode = conn.setup().max_keycode;
    let mut grabs: Vec<Grab> = Vec::new();
    let mut current = HotkeyBindings::new(Shortcut::default(), None, None);
    let x_fd = conn.stream().as_raw_fd();
    let wake_fd = wake.as_raw_fd();

    loop {
        while let Ok(command) = rx.try_recv() {
            match command {
                Command::Set(bindings) => {
                    ungrab_all(&conn, root, &grabs);
                    current = bindings;
                    grabs = register_all(&conn, root, min_keycode, max_keycode, current);
                }
                Command::Stop => {
                    ungrab_all(&conn, root, &grabs);
                    return;
                }
            }
        }

        // Wait in poll(2) until X11 delivers an event or set/stop wakes the
        // pipe, instead of waking every 40 ms for the lifetime of the process.
        let mut fds = [
            libc::pollfd {
                fd: x_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
        if ready < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == ErrorKind::Interrupted {
                continue;
            }
            warn!(%error, "global shortcut event loop stopped");
            return;
        }
        if fds[1].revents != 0 {
            let mut drain = [0u8; 64];
            loop {
                match wake.read(&mut drain) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }
        }
        if fds[0].revents == 0 {
            continue;
        }
        loop {
            match conn.poll_for_event() {
                Ok(Some(Event::KeyPress(event))) => {
                    if let Some(action) =
                        action_for_event(&grabs, event.detail, u16::from(event.state))
                    {
                        debug!(keycode = event.detail, ?action, "global shortcut pressed");
                        let _ = actions.try_send(action);
                    }
                }
                Ok(Some(Event::MappingNotify(_))) => {
                    ungrab_all(&conn, root, &grabs);
                    grabs = register_all(&conn, root, min_keycode, max_keycode, current);
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(error) => {
                    warn!(%error, "global shortcut event loop stopped");
                    return;
                }
            }
        }
    }
}

/// Selects the action for a KeyPress. Only the four shortcuts modifiers are
/// compared, so CapsLock and NumLock variants do not change the action, and an
/// extra modifier never falls back to a less specific binding.
#[cfg(target_os = "linux")]
fn action_for_event(grabs: &[Grab], keycode: Keycode, state: u16) -> Option<HotkeyAction> {
    let relevant = state
        & (u16::from(ModMask::CONTROL)
            | u16::from(ModMask::M1)
            | u16::from(ModMask::SHIFT)
            | u16::from(ModMask::M4));
    grabs
        .iter()
        .find(|grab| grab.keycode == keycode && relevant == grab.mask)
        .map(|grab| grab.action)
}

#[cfg(target_os = "linux")]
fn register_all(
    conn: &x11rb::rust_connection::RustConnection,
    root: Window,
    min_keycode: Keycode,
    max_keycode: Keycode,
    bindings: HotkeyBindings,
) -> Vec<Grab> {
    bindings
        .entries()
        .filter_map(|(shortcut, action)| {
            register(conn, root, min_keycode, max_keycode, shortcut, action)
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn ungrab_all(conn: &x11rb::rust_connection::RustConnection, root: Window, grabs: &[Grab]) {
    for grab in grabs {
        ungrab(conn, root, *grab);
    }
}

#[cfg(target_os = "linux")]
fn register(
    conn: &x11rb::rust_connection::RustConnection,
    root: Window,
    min_keycode: Keycode,
    max_keycode: Keycode,
    shortcut: Shortcut,
    action: HotkeyAction,
) -> Option<Grab> {
    let Some(keysym) = shortcut.keysym() else {
        warn!(%shortcut, "global shortcut has no X11 keysym");
        return None;
    };
    let count = max_keycode - min_keycode + 1;
    let mapping = match conn.get_keyboard_mapping(min_keycode, count) {
        Ok(cookie) => match cookie.reply() {
            Ok(reply) => reply,
            Err(error) => {
                warn!(%error, "could not read the keyboard mapping");
                return None;
            }
        },
        Err(error) => {
            warn!(%error, "could not request the keyboard mapping");
            return None;
        }
    };
    let per_keycode = usize::from(mapping.keysyms_per_keycode);
    let Some(keycode) = mapping
        .keysyms
        .chunks(per_keycode.max(1))
        .position(|symbols| symbols.contains(&keysym))
        .map(|index| min_keycode + index as Keycode)
    else {
        warn!(%shortcut, "could not find the keycode for the global shortcut");
        return None;
    };

    let mask = modifier_mask(shortcut);
    let grab = Grab {
        keycode,
        mask,
        action,
    };
    let mut successes = 0;
    for variant in grab.variants() {
        let cookie = conn.grab_key(
            false,
            root,
            ModMask::from(variant),
            keycode,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
        );
        if let Ok(cookie) = cookie
            && cookie.check().is_ok()
        {
            successes += 1;
        }
    }
    if successes == 0 {
        warn!(
            shortcut = %shortcut,
            "could not grab the global shortcut; another application may own it"
        );
        return None;
    }
    let _ = conn.flush();
    info!(shortcut = %shortcut, keycode, "global shortcut registered");
    Some(grab)
}

#[cfg(target_os = "linux")]
fn ungrab(conn: &x11rb::rust_connection::RustConnection, root: Window, grab: Grab) {
    for variant in grab.variants() {
        let _ = conn.ungrab_key(grab.keycode, root, ModMask::from(variant));
    }
    let _ = conn.flush();
}

#[cfg(target_os = "linux")]
fn modifier_mask(shortcut: Shortcut) -> u16 {
    let mut mask = 0u16;
    if shortcut.ctrl {
        mask |= u16::from(ModMask::CONTROL);
    }
    if shortcut.alt {
        mask |= u16::from(ModMask::M1);
    }
    if shortcut.shift {
        mask |= u16::from(ModMask::SHIFT);
    }
    if shortcut.super_key {
        mask |= u16::from(ModMask::M4);
    }
    mask
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    fn shortcut(input: &str) -> Shortcut {
        Shortcut::parse(input).unwrap()
    }

    fn grab(keycode: Keycode, mask: u16, action: HotkeyAction) -> Grab {
        Grab {
            keycode,
            mask,
            action,
        }
    }

    #[test]
    fn bindings_map_each_shortcut_to_its_action() {
        let bindings = HotkeyBindings::new(
            shortcut("Ctrl+Shift+W"),
            Some(shortcut("Ctrl+Shift+H")),
            Some(shortcut("Ctrl+Shift+K")),
        );
        let entries: Vec<(Shortcut, HotkeyAction)> = bindings.entries().collect();

        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0], (shortcut("Ctrl+Shift+W"), HotkeyAction::Toggle));
        assert_eq!(
            entries[1],
            (shortcut("Ctrl+Shift+H"), HotkeyAction::BossKey)
        );
        assert_eq!(
            entries[2],
            (shortcut("Ctrl+Shift+K"), HotkeyAction::CommandPalette)
        );
    }

    #[test]
    fn a_boss_key_equal_to_the_show_hide_shortcut_is_ignored() {
        let toggle = shortcut("Ctrl+Shift+W");
        let bindings = HotkeyBindings::new(toggle, Some(toggle), None);

        assert_eq!(bindings.boss_key, None);
        assert_eq!(bindings.entries().count(), 1);
    }

    #[test]
    fn a_palette_shortcut_that_duplicates_another_binding_is_ignored() {
        let toggle = shortcut("Ctrl+Shift+W");
        let boss = shortcut("Ctrl+Shift+H");

        let bindings = HotkeyBindings::new(toggle, Some(boss), Some(toggle));
        assert_eq!(bindings.command_palette, None);
        assert_eq!(bindings.entries().count(), 2);

        let bindings = HotkeyBindings::new(toggle, Some(boss), Some(boss));
        assert_eq!(bindings.command_palette, None);
        assert_eq!(bindings.entries().count(), 2);
    }

    #[test]
    fn the_global_palette_shortcut_is_optional() {
        let bindings = HotkeyBindings::new(shortcut("Ctrl+Shift+W"), None, None);

        assert_eq!(bindings.command_palette, None);
        assert_eq!(bindings.entries().count(), 1);
    }

    #[test]
    fn keycode_and_mask_select_the_matching_action() {
        let control = u16::from(ModMask::CONTROL);
        let shift = u16::from(ModMask::SHIFT);
        let grabs = vec![
            grab(10, control | shift, HotkeyAction::Toggle),
            grab(20, control | shift, HotkeyAction::BossKey),
        ];

        assert_eq!(
            action_for_event(&grabs, 10, control | shift),
            Some(HotkeyAction::Toggle)
        );
        assert_eq!(
            action_for_event(&grabs, 20, control | shift),
            Some(HotkeyAction::BossKey)
        );
        assert_eq!(action_for_event(&grabs, 10, control), None);
        assert_eq!(action_for_event(&grabs, 30, control | shift), None);
    }

    #[test]
    fn extra_modifiers_do_not_trigger_a_binding() {
        let control = u16::from(ModMask::CONTROL);
        let shift = u16::from(ModMask::SHIFT);
        let alt = u16::from(ModMask::M1);
        let grabs = vec![grab(10, control | shift, HotkeyAction::Toggle)];

        assert_eq!(action_for_event(&grabs, 10, control | shift | alt), None);
        assert_eq!(
            action_for_event(&grabs, 10, control | shift),
            Some(HotkeyAction::Toggle)
        );
    }

    #[test]
    fn caps_lock_and_num_lock_are_ignored() {
        let control = u16::from(ModMask::CONTROL);
        let shift = u16::from(ModMask::SHIFT);
        let lock = u16::from(ModMask::LOCK);
        let num_lock = u16::from(ModMask::M2);
        let grabs = vec![grab(10, control | shift, HotkeyAction::BossKey)];

        assert_eq!(
            action_for_event(&grabs, 10, control | shift | lock | num_lock),
            Some(HotkeyAction::BossKey)
        );
    }
}
