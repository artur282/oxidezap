//! Windows taskbar badge through `ITaskbarList3::SetOverlayIcon`.
//!
//! Linux publishes the Unity LauncherEntry D-Bus signal; Windows draws a
//! 32×32 overlay icon with the unread count on every account window's taskbar
//! button. The COM object is cached per thread because GPUI calls `set` on its
//! main thread.

use std::cell::RefCell;

use windows::Win32::Foundation::HWND as WinHwnd;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::UI::Shell::ITaskbarList3;
use windows::Win32::UI::WindowsAndMessaging::HICON as WinIcon;
use windows::core::{GUID, PCWSTR};
use windows_sys::Win32::Foundation::{HWND, LPARAM};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetWindowThreadProcessId, HICON,
};
use windows_sys::core::BOOL;

/// CLSID_TaskbarList.
const CLSID_TASKBAR_LIST: GUID = GUID::from_u128(0x56FDF344_FD6D_11d0_958A_006097C9A090);

const DIGITS: [[&str; 5]; 10] = [
    ["111", "101", "101", "101", "111"],
    ["010", "110", "010", "010", "111"],
    ["111", "001", "111", "100", "111"],
    ["111", "001", "111", "001", "111"],
    ["101", "101", "111", "001", "001"],
    ["111", "100", "111", "001", "111"],
    ["111", "100", "111", "101", "111"],
    ["111", "001", "010", "010", "010"],
    ["111", "101", "111", "101", "111"],
    ["111", "101", "111", "001", "111"],
];

thread_local! {
    static BADGE: RefCell<BadgeState> = RefCell::new(BadgeState::default());
}

struct BadgeState {
    taskbar: Option<ITaskbarList3>,
    icon: HICON,
    count: u32,
}

impl Default for BadgeState {
    fn default() -> Self {
        Self {
            taskbar: None,
            icon: std::ptr::null_mut(),
            count: 0,
        }
    }
}

pub struct Badge;

impl Badge {
    pub fn start() -> Self {
        Self
    }

    pub fn set(&self, count: u32) {
        BADGE.with(|state| {
            let mut state = state.borrow_mut();
            if state.taskbar.is_none() {
                let Ok(taskbar) = (unsafe {
                    CoCreateInstance::<_, ITaskbarList3>(
                        &CLSID_TASKBAR_LIST,
                        None,
                        CLSCTX_INPROC_SERVER,
                    )
                }) else {
                    return;
                };
                if unsafe { taskbar.HrInit() }.is_err() {
                    return;
                }
                state.taskbar = Some(taskbar);
            }

            if state.count != count {
                crate::win_icon::destroy_icon(state.icon);
                state.icon = if count == 0 {
                    std::ptr::null_mut()
                } else {
                    badge_icon(count).unwrap_or(std::ptr::null_mut())
                };
                state.count = count;
            }

            let taskbar = state.taskbar.as_ref().expect("taskbar initialized above");
            let mut windows: Vec<HWND> = Vec::new();
            unsafe {
                EnumWindows(
                    Some(collect_account_window),
                    &mut windows as *mut Vec<HWND> as LPARAM,
                );
            }
            let description = wide(&format!("{count} unread"));
            for hwnd in windows {
                let icon = WinIcon(state.icon);
                let text = if count == 0 {
                    PCWSTR::null()
                } else {
                    PCWSTR(description.as_ptr())
                };
                let _ = unsafe { taskbar.SetOverlayIcon(WinHwnd(hwnd), icon, text) };
            }
        });
    }
}

unsafe extern "system" fn collect_account_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let windows = unsafe { &mut *(lparam as *mut Vec<HWND>) };
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
    if pid != std::process::id() {
        return 1;
    }
    let mut class = [0u16; 64];
    let len = unsafe { GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32) };
    if len > 0 && String::from_utf16_lossy(&class[..len as usize]) == "GpuiFast::Window" {
        windows.push(hwnd);
    }
    1
}

fn badge_icon(count: u32) -> Option<HICON> {
    let mut image = image::RgbaImage::new(32, 32);
    draw_disc(&mut image, 16, 16, 15, [255, 255, 255, 255]);
    draw_disc(&mut image, 16, 16, 13, [229, 57, 53, 255]);

    let text = if count > 99 {
        "99".to_string()
    } else {
        count.to_string()
    };
    let scale = if text.len() == 1 { 3 } else { 2 };
    let digit_width = 3 * scale;
    let gap = scale;
    let total = text.len() as i32 * digit_width + (text.len() as i32 - 1) * gap;
    let start_x = 16 - total / 2;
    let start_y = 16 - (5 * scale) / 2;
    for (index, character) in text.chars().enumerate() {
        let Some(digit) = character.to_digit(10) else {
            continue;
        };
        let glyph = DIGITS[digit as usize];
        let origin_x = start_x + index as i32 * (digit_width + gap);
        for (row, line) in glyph.iter().enumerate() {
            for (column, bit) in line.chars().enumerate() {
                if bit == '1' {
                    let x = origin_x + column as i32 * scale;
                    let y = start_y + row as i32 * scale;
                    for dy in 0..scale {
                        for dx in 0..scale {
                            let px = x + dx;
                            let py = y + dy;
                            if px >= 0 && py >= 0 && px < 32 && py < 32 {
                                image.put_pixel(
                                    px as u32,
                                    py as u32,
                                    image::Rgba([255, 255, 255, 255]),
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    crate::win_icon::icon_from_rgba(32, 32, image.as_raw())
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

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}
