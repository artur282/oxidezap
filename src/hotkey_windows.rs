//! Windows global shortcuts through `RegisterHotKey`.
//!
//! The Linux backend grabs X11 keycodes; on Windows a dedicated thread owns
//! the registrations and pumps `WM_HOTKEY` messages from the thread queue.
//! Bindings are re-registered whenever the settings change.

use std::thread::{self, JoinHandle};
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender, bounded};
use tracing::{debug, warn};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, RegisterHotKey, UnregisterHotKey,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{MSG, PM_REMOVE, PeekMessageW};

use crate::shortcut::{NamedKey, Shortcut, ShortcutKey};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HotkeyAction {
    Toggle,
    BossKey,
    CommandPalette,
}

/// The global shortcuts the hotkey thread registers. A shortcut that
/// duplicates a higher-priority binding is dropped because the actions would
/// be indistinguishable.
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

const WM_HOTKEY: u32 = 0x0312;
const TOGGLE_ID: i32 = 1;
const BOSS_KEY_ID: i32 = 2;
const PALETTE_ID: i32 = 3;

pub struct HotkeyHandle {
    tx: Sender<Command>,
    _thread: JoinHandle<()>,
}

impl HotkeyHandle {
    pub fn set(&self, bindings: HotkeyBindings) {
        let _ = self.tx.try_send(Command::Set(bindings));
    }

    pub fn stop(&self) {
        let _ = self.tx.try_send(Command::Stop);
    }
}

pub fn start(shortcut: Shortcut, actions: Sender<HotkeyAction>) -> HotkeyHandle {
    let (tx, rx) = bounded(4);
    let thread = thread::Builder::new()
        .name("oxidezap-hotkey".into())
        .spawn(move || run(rx, actions))
        .expect("could not start the global shortcut thread");
    let handle = HotkeyHandle {
        tx,
        _thread: thread,
    };
    handle.set(HotkeyBindings::new(shortcut, None, None));
    handle
}

fn run(rx: Receiver<Command>, actions: Sender<HotkeyAction>) {
    let mut message = MSG::default();
    loop {
        while let Ok(command) = rx.try_recv() {
            match command {
                Command::Set(bindings) => register(bindings),
                Command::Stop => {
                    unregister_all();
                    return;
                }
            }
        }

        while unsafe { PeekMessageW(&mut message, std::ptr::null_mut(), 0, 0, PM_REMOVE) } != 0 {
            if message.message == WM_HOTKEY {
                let action = match message.wParam as i32 {
                    TOGGLE_ID => Some(HotkeyAction::Toggle),
                    BOSS_KEY_ID => Some(HotkeyAction::BossKey),
                    PALETTE_ID => Some(HotkeyAction::CommandPalette),
                    _ => None,
                };
                if let Some(action) = action {
                    debug!(?action, "global shortcut pressed");
                    let _ = actions.try_send(action);
                }
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn register(bindings: HotkeyBindings) {
    unregister_all();
    for (shortcut, action) in bindings.entries() {
        let id = match action {
            HotkeyAction::Toggle => TOGGLE_ID,
            HotkeyAction::BossKey => BOSS_KEY_ID,
            HotkeyAction::CommandPalette => PALETTE_ID,
        };
        let Some((modifiers, virtual_key)) = to_windows(shortcut) else {
            warn!(shortcut = %shortcut, "this shortcut has no Windows virtual key");
            continue;
        };
        let ok = unsafe { RegisterHotKey(std::ptr::null_mut(), id, modifiers, virtual_key) };
        if ok == 0 {
            warn!(shortcut = %shortcut, "could not register the global shortcut");
        } else {
            debug!(shortcut = %shortcut, ?action, "global shortcut registered");
        }
    }
}

fn unregister_all() {
    for id in [TOGGLE_ID, BOSS_KEY_ID, PALETTE_ID] {
        unsafe {
            UnregisterHotKey(std::ptr::null_mut(), id);
        }
    }
}

fn to_windows(shortcut: Shortcut) -> Option<(u32, u32)> {
    let mut modifiers = MOD_NOREPEAT;
    if shortcut.ctrl {
        modifiers |= MOD_CONTROL;
    }
    if shortcut.alt {
        modifiers |= MOD_ALT;
    }
    if shortcut.shift {
        modifiers |= MOD_SHIFT;
    }
    if shortcut.super_key {
        modifiers |= MOD_WIN;
    }
    Some((modifiers, virtual_key(shortcut.key)?))
}

fn virtual_key(key: ShortcutKey) -> Option<u32> {
    match key {
        ShortcutKey::Char(ch) => {
            let upper = ch.to_ascii_uppercase();
            if upper.is_ascii_alphanumeric() {
                Some(u32::from(upper))
            } else {
                None
            }
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_shortcut_maps_to_control_shift_w() {
        let shortcut = Shortcut::parse("Ctrl+Shift+W").unwrap();
        let (modifiers, key) = to_windows(shortcut).unwrap();
        assert_eq!(modifiers, MOD_NOREPEAT | MOD_CONTROL | MOD_SHIFT);
        assert_eq!(key, u32::from(b'W'));
    }

    #[test]
    fn named_and_function_keys_use_their_windows_codes() {
        assert_eq!(virtual_key(ShortcutKey::Function(5)), Some(0x70 + 4));
        assert_eq!(virtual_key(ShortcutKey::Named(NamedKey::Enter)), Some(0x0D));
    }

    #[test]
    fn duplicate_bindings_are_dropped_in_priority_order() {
        let toggle = Shortcut::parse("Ctrl+Shift+W").unwrap();
        let bindings = HotkeyBindings::new(toggle, Some(toggle), Some(toggle));
        assert_eq!(bindings.boss_key, None);
        assert_eq!(bindings.command_palette, None);
    }
}
