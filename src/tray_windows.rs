//! Windows system tray through `Shell_NotifyIconW`.
//!
//! Linux uses StatusNotifierItem over D-Bus; Windows owns a hidden message
//! window on a dedicated thread. The thread keeps the latest tray state, builds
//! the popup menu on demand, and forwards the same `TrayAction` values the
//! Linux tray already produces, so the application model needs no changes.

use std::collections::HashSet;
use std::mem::size_of;
use std::ptr;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crossbeam_channel::{Sender, unbounded};
use tracing::{info, warn};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION, NIN_SELECT,
    NOTIFYICON_VERSION_4, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, GetCursorPos, GetWindowLongPtrW, MF_CHECKED, MF_GRAYED, MF_POPUP,
    MF_SEPARATOR, MF_STRING, MSG, PM_REMOVE, PeekMessageW, PostMessageW, RegisterClassW,
    SetForegroundWindow, SetWindowLongPtrW, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    TrackPopupMenu, TranslateMessage, WM_APP, WM_CONTEXTMENU, WM_DESTROY, WM_LBUTTONUP, WM_NULL,
    WM_RBUTTONUP, WNDCLASSW, WS_OVERLAPPED,
};

use crate::settings::Account;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrayAction {
    ShowHide,
    OpenAccount(String),
    ResumeAll,
    AddAccount,
    Downloads,
    Settings,
    Lock,
    DoNotDisturbOff,
    DoNotDisturbOneHour,
    DoNotDisturbTomorrow,
    DoNotDisturbIndefinite,
    DoNotDisturbSchedule,
    DoNotDisturbSkip,
    ToggleAlwaysOnTop(String),
    ToggleMiniMode(String),
    Quit,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrayWindowState {
    pub account_id: String,
    pub name: String,
    pub always_on_top: bool,
    pub mini_mode: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrayDndState {
    pub active: bool,
    pub status: String,
    pub follows_schedule: bool,
    pub schedule_active: bool,
    pub wake_time: String,
}

#[derive(Clone, Debug)]
struct TrayAccount {
    id: String,
    name: String,
    unread: u32,
    suspended: bool,
}

#[derive(Clone, Debug, Default)]
struct TrayState {
    accounts: Vec<TrayAccount>,
    unread: u32,
    visible: bool,
    dnd: TrayDndState,
    window: Option<TrayWindowState>,
}

impl TrayState {
    fn tooltip(&self) -> String {
        let mut text = if self.unread > 0 {
            format!("OxideZap ({})", self.unread)
        } else {
            "OxideZap".to_string()
        };
        if self.dnd.active {
            text.push_str(" · ");
            text.push_str(t!("Do not disturb"));
        }
        text
    }
}

enum Command {
    Update(TrayState),
    Shutdown,
}

const TRAY_ICON_ID: u32 = 1;
const WM_TRAY: u32 = WM_APP + 1;
const MENU_ITEM_START: u32 = 100;

struct Context {
    actions: Sender<TrayAction>,
    state: TrayState,
    hwnd: HWND,
    icon: *mut core::ffi::c_void,
    icon_unread: u32,
    added: bool,
}

pub struct TrayHandle {
    tx: Sender<Command>,
    _thread: JoinHandle<()>,
}

impl TrayHandle {
    pub fn start(tx: Sender<TrayAction>) -> Option<Self> {
        let (command_tx, command_rx) = unbounded();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<bool>();
        let thread = thread::Builder::new()
            .name("oxidezap-tray".into())
            .spawn(move || run(command_rx, tx, ready_tx))
            .ok()?;
        match ready_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(true) => Some(Self {
                tx: command_tx,
                _thread: thread,
            }),
            _ => {
                warn!("could not create the Windows tray icon");
                None
            }
        }
    }

    pub fn update(
        &self,
        accounts: &[Account],
        unread: u32,
        visible: bool,
        dnd: TrayDndState,
        suspended: &HashSet<String>,
        window: Option<TrayWindowState>,
    ) {
        let state = TrayState {
            accounts: accounts
                .iter()
                .map(|account| TrayAccount {
                    id: account.id.clone(),
                    name: account.name.clone(),
                    unread: account.unread,
                    suspended: suspended.contains(&account.id),
                })
                .collect(),
            unread,
            visible,
            dnd,
            window,
        };
        let _ = self.tx.try_send(Command::Update(state));
    }

    pub fn shutdown(&self) {
        let _ = self.tx.try_send(Command::Shutdown);
    }
}

fn run(
    rx: crossbeam_channel::Receiver<Command>,
    actions: Sender<TrayAction>,
    ready: std::sync::mpsc::Sender<bool>,
) {
    use windows_sys::Win32::UI::WindowsAndMessaging::UnregisterClassW;

    let class_name = wide("OxideZapTrayWindow");
    let window_title = wide("OxideZap tray");
    let hinstance = unsafe { GetModuleHandleW(ptr::null()) };
    let wnd_class = WNDCLASSW {
        style: 0,
        lpfnWndProc: Some(wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinstance,
        hIcon: ptr::null_mut(),
        hCursor: ptr::null_mut(),
        hbrBackground: ptr::null_mut(),
        lpszMenuName: ptr::null(),
        lpszClassName: class_name.as_ptr(),
    };
    unsafe {
        RegisterClassW(&wnd_class);
    }

    let icon = match tray_icon(0) {
        Some(icon) => icon,
        None => {
            let _ = ready.send(false);
            return;
        }
    };
    let mut context = Box::new(Context {
        actions,
        state: TrayState::default(),
        hwnd: ptr::null_mut(),
        icon,
        icon_unread: 0,
        added: false,
    });

    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            window_title.as_ptr(),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            hinstance,
            ptr::null_mut(),
        )
    };
    if hwnd.is_null() {
        let _ = ready.send(false);
        return;
    }
    context.hwnd = hwnd;
    let initial_icon = context.icon;
    unsafe {
        SetWindowLongPtrW(
            hwnd,
            -21, /* GWLP_USERDATA */
            Box::into_raw(context) as isize,
        );
    }
    let context_ptr = unsafe { GetWindowLongPtrW(hwnd, -21) } as *mut Context;

    let mut nid = notify_data(hwnd, initial_icon);
    copy_wide(&mut nid.szTip, "OxideZap");
    if unsafe { Shell_NotifyIconW(NIM_ADD, &nid) } == 0 {
        let _ = ready.send(false);
        unsafe {
            DestroyWindow(hwnd);
            let _ = Box::from_raw(context_ptr);
        }
        return;
    }
    nid.Anonymous.uVersion = NOTIFYICON_VERSION_4;
    unsafe {
        Shell_NotifyIconW(NIM_SETVERSION, &nid);
        (*context_ptr).added = true;
    }
    let _ = ready.send(true);
    info!("Windows tray icon started");

    let mut message = MSG::default();
    loop {
        while let Ok(command) = rx.try_recv() {
            match command {
                Command::Update(next) => {
                    let ctx = unsafe { &mut *context_ptr };
                    ctx.state = next;
                    if ctx.state.unread != ctx.icon_unread {
                        ctx.icon_unread = ctx.state.unread;
                        if let Some(new_icon) = tray_icon(ctx.state.unread) {
                            let mut update = notify_data(ctx.hwnd, new_icon);
                            copy_wide(&mut update.szTip, &ctx.state.tooltip());
                            update.uFlags = NIF_ICON | NIF_TIP;
                            if unsafe { Shell_NotifyIconW(NIM_MODIFY, &update) } != 0 {
                                crate::win_icon::destroy_icon(ctx.icon);
                                ctx.icon = new_icon;
                            } else {
                                crate::win_icon::destroy_icon(new_icon);
                            }
                        }
                    } else {
                        let mut update = notify_data(ctx.hwnd, ctx.icon);
                        copy_wide(&mut update.szTip, &ctx.state.tooltip());
                        update.uFlags = NIF_TIP;
                        unsafe {
                            Shell_NotifyIconW(NIM_MODIFY, &update);
                        }
                    }
                }
                Command::Shutdown => {
                    let ctx = unsafe { &mut *context_ptr };
                    let mut data = notify_data(ctx.hwnd, ptr::null_mut());
                    unsafe {
                        Shell_NotifyIconW(NIM_DELETE, &data);
                        crate::win_icon::destroy_icon(ctx.icon);
                        DestroyWindow(ctx.hwnd);
                        let _ = Box::from_raw(context_ptr);
                        UnregisterClassW(class_name.as_ptr(), hinstance);
                    }
                    return;
                }
            }
        }

        while unsafe { PeekMessageW(&mut message, ptr::null_mut(), 0, 0, PM_REMOVE) } != 0 {
            unsafe {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        thread::sleep(Duration::from_millis(30));
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let context = unsafe { GetWindowLongPtrW(hwnd, -21) } as *const Context;
    if context.is_null() {
        return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
    }
    let context = unsafe { &*context };
    match message {
        WM_TRAY => {
            let event = (lparam as u32) & 0xFFFF;
            match event {
                NIN_SELECT | WM_LBUTTONUP => {
                    let _ = context.actions.try_send(TrayAction::ShowHide);
                }
                WM_CONTEXTMENU | WM_RBUTTONUP => {
                    unsafe { show_menu(context) };
                }
                _ => {}
            }
            0
        }
        WM_DESTROY => 0,
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

unsafe fn show_menu(context: &Context) {
    let menu = unsafe { CreatePopupMenu() };
    if menu.is_null() {
        return;
    }
    let mut builder = MenuBuilder::default();

    let label = if context.state.visible {
        t!("Hide OxideZap").to_string()
    } else {
        t!("Show OxideZap").to_string()
    };
    builder.item(menu, &label, TrayAction::ShowHide, false, true);
    builder.item(menu, t!("Lock OxideZap"), TrayAction::Lock, false, true);
    builder.separator(menu);

    let accounts = builder.submenu();
    let active = context
        .state
        .window
        .as_ref()
        .map(|window| window.account_id.as_str());
    for account in &context.state.accounts {
        let mut label = if active == Some(account.id.as_str()) {
            format!("✓ {}", account.name)
        } else {
            account.name.clone()
        };
        if account.unread > 0 {
            label.push_str(&format!(" ({})", account.unread));
        }
        if account.suspended {
            label.push_str(" ·");
        }
        builder.item(
            accounts,
            &label,
            TrayAction::OpenAccount(account.id.clone()),
            false,
            true,
        );
    }
    builder.append_submenu(menu, t!("Accounts"), accounts);
    if context
        .state
        .accounts
        .iter()
        .any(|account| account.suspended)
    {
        builder.item(
            menu,
            t!("Resume all suspended accounts"),
            TrayAction::ResumeAll,
            false,
            true,
        );
    }

    if let Some(window) = &context.state.window {
        let window_menu = builder.submenu();
        builder.item(
            window_menu,
            "Always on top",
            TrayAction::ToggleAlwaysOnTop(window.account_id.clone()),
            window.always_on_top,
            true,
        );
        builder.item(
            window_menu,
            "Mini mode",
            TrayAction::ToggleMiniMode(window.account_id.clone()),
            window.mini_mode,
            true,
        );
        builder.append_submenu(menu, &format!("Window: {}", window.name), window_menu);
    }

    builder.item(
        menu,
        t!("Add account…"),
        TrayAction::AddAccount,
        false,
        true,
    );
    builder.item(menu, t!("Downloads…"), TrayAction::Downloads, false, true);

    let dnd = builder.submenu();
    builder.item(
        dnd,
        t!("Off"),
        TrayAction::DoNotDisturbOff,
        false,
        context.state.dnd.active,
    );
    builder.item(
        dnd,
        t!("On for 1 hour"),
        TrayAction::DoNotDisturbOneHour,
        false,
        true,
    );
    let wake = if context.state.dnd.wake_time.is_empty() {
        "07:00"
    } else {
        context.state.dnd.wake_time.as_str()
    };
    builder.item(
        dnd,
        &tr!("Until tomorrow ({wake})", wake = wake),
        TrayAction::DoNotDisturbTomorrow,
        false,
        true,
    );
    builder.item(
        dnd,
        t!("Until I turn it off"),
        TrayAction::DoNotDisturbIndefinite,
        false,
        true,
    );
    builder.separator(dnd);
    let schedule = if context.state.dnd.follows_schedule {
        format!("✓ {}", t!("Follow quiet hours"))
    } else {
        t!("Follow quiet hours").to_string()
    };
    builder.item(
        dnd,
        &schedule,
        TrayAction::DoNotDisturbSchedule,
        false,
        true,
    );
    builder.item(
        dnd,
        t!("Skip this quiet period"),
        TrayAction::DoNotDisturbSkip,
        false,
        context.state.dnd.schedule_active,
    );
    let dnd_label = if context.state.dnd.active {
        tr!(
            "Do not disturb: {status}",
            status = context.state.dnd.status
        )
    } else {
        t!("Do not disturb").to_string()
    };
    builder.append_submenu(menu, &dnd_label, dnd);

    builder.item(menu, t!("Settings…"), TrayAction::Settings, false, true);
    builder.separator(menu);
    builder.item(menu, t!("Quit OxideZap"), TrayAction::Quit, false, true);

    let mut point = POINT { x: 0, y: 0 };
    unsafe {
        GetCursorPos(&mut point);
        SetForegroundWindow(context.hwnd);
    }
    let command = unsafe {
        TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY,
            point.x,
            point.y,
            0,
            context.hwnd,
            ptr::null(),
        )
    };
    unsafe {
        PostMessageW(context.hwnd, WM_NULL, 0, 0);
        DestroyMenu(menu);
    }
    if command > 0 {
        if let Some(action) = builder.action(command as u32) {
            let _ = context.actions.try_send(action);
        }
    }
}

#[derive(Default)]
struct MenuBuilder {
    next_id: u32,
    actions: Vec<(u32, TrayAction)>,
}

impl MenuBuilder {
    fn submenu(&mut self) -> windows_sys::Win32::UI::WindowsAndMessaging::HMENU {
        unsafe { CreatePopupMenu() }
    }

    fn item(
        &mut self,
        menu: windows_sys::Win32::UI::WindowsAndMessaging::HMENU,
        label: &str,
        action: TrayAction,
        checked: bool,
        enabled: bool,
    ) {
        let id = MENU_ITEM_START + self.next_id;
        self.next_id += 1;
        self.actions.push((id, action));
        let mut flags = MF_STRING;
        if checked {
            flags |= MF_CHECKED;
        }
        if !enabled {
            flags |= MF_GRAYED;
        }
        let text = wide(label);
        unsafe {
            AppendMenuW(menu, flags, id as usize, text.as_ptr());
        }
    }

    fn separator(&self, menu: windows_sys::Win32::UI::WindowsAndMessaging::HMENU) {
        unsafe {
            AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
        }
    }

    fn append_submenu(
        &self,
        parent: windows_sys::Win32::UI::WindowsAndMessaging::HMENU,
        label: &str,
        submenu: windows_sys::Win32::UI::WindowsAndMessaging::HMENU,
    ) {
        let text = wide(label);
        unsafe {
            AppendMenuW(parent, MF_POPUP, submenu as usize, text.as_ptr());
        }
    }

    fn action(&self, command: u32) -> Option<TrayAction> {
        self.actions
            .iter()
            .find(|(id, _)| *id == command)
            .map(|(_, action)| action.clone())
    }
}

fn notify_data(hwnd: HWND, icon: *mut core::ffi::c_void) -> NOTIFYICONDATAW {
    let mut data = NOTIFYICONDATAW::default();
    data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
    data.hWnd = hwnd;
    data.uID = TRAY_ICON_ID;
    data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    data.uCallbackMessage = WM_TRAY;
    data.hIcon = icon;
    data
}

fn copy_wide(buffer: &mut [u16], value: &str) {
    let encoded: Vec<u16> = value.encode_utf16().collect();
    let count = encoded.len().min(buffer.len().saturating_sub(1));
    buffer[..count].copy_from_slice(&encoded[..count]);
    buffer[count] = 0;
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}

/// Loads the application icon and draws an unread badge when needed.
fn tray_icon(unread: u32) -> Option<*mut core::ffi::c_void> {
    let mut image = image::load_from_memory(include_bytes!("../assets/oxidezap-64.png"))
        .ok()?
        .to_rgba8();
    if unread > 0 {
        let center = (image.width() as i32 - 16, 16);
        draw_disc(&mut image, center.0, center.1, 13, [255, 255, 255, 255]);
        draw_disc(&mut image, center.0, center.1, 10, [229, 57, 53, 255]);
    }
    let (width, height) = image.dimensions();
    crate::win_icon::icon_from_rgba(width, height, image.as_raw())
}

fn draw_disc(
    image: &mut image::RgbaImage,
    center_x: i32,
    center_y: i32,
    radius: i32,
    color: [u8; 4],
) {
    for y in (center_y - radius)..=(center_y + radius) {
        for x in (center_x - radius)..=(center_x + radius) {
            let dx = x - center_x;
            let dy = y - center_y;
            if dx * dx + dy * dy <= radius * radius
                && x >= 0
                && y >= 0
                && (x as u32) < image.width()
                && (y as u32) < image.height()
            {
                image.put_pixel(x as u32, y as u32, image::Rgba(color));
            }
        }
    }
}
