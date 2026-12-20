//! Auto-start integration.
//!
//! Linux writes a freedesktop `.desktop` entry; Windows writes the executable
//! command under `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.

#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::path::Path;

#[cfg(unix)]
use anyhow::Context;
use anyhow::Result;
use tracing::info;

use crate::paths::Paths;

#[cfg(unix)]
pub fn apply(enabled: bool, paths: &Paths) -> Result<()> {
    apply_to(&paths.autostart_file(), enabled)
}

#[cfg(windows)]
pub fn apply(enabled: bool, _paths: &Paths) -> Result<()> {
    let command = if enabled {
        Some(autostart_command()?)
    } else {
        None
    };
    apply_registry(enabled, "OxideZap", command.as_deref())
}

#[cfg(windows)]
fn apply_registry(enabled: bool, value_name: &str, command: Option<&str>) -> Result<()> {
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey,
        RegCreateKeyExW, RegDeleteValueW, RegSetValueExW,
    };

    let subkey = wide(r"Software\Microsoft\Windows\CurrentVersion\Run");
    let mut key: HKEY = std::ptr::null_mut();
    let mut disposition = 0u32;
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            std::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            std::ptr::null(),
            &mut key,
            &mut disposition,
        )
    };
    if status != 0 {
        return Err(anyhow::anyhow!(
            "could not open the startup registry key (error {status})"
        ));
    }

    let name = wide(value_name);
    let status = if enabled {
        let data = wide(command.unwrap_or_default());
        unsafe {
            RegSetValueExW(
                key,
                name.as_ptr(),
                0,
                REG_SZ,
                data.as_ptr() as *const u8,
                (data.len() * 2) as u32,
            )
        }
    } else {
        unsafe { RegDeleteValueW(key, name.as_ptr()) }
    };
    unsafe {
        RegCloseKey(key);
    }

    // ERROR_FILE_NOT_FOUND is fine when the value was already absent.
    const ERROR_FILE_NOT_FOUND: u32 = 2;
    if status != 0 && !(status == ERROR_FILE_NOT_FOUND && !enabled) {
        return Err(anyhow::anyhow!(
            "could not update the startup registry value (error {status})"
        ));
    }
    info!(enabled, "autostart updated in the registry");
    Ok(())
}

#[cfg(windows)]
fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}

/// Command line stored in the Run key. The executable is quoted so an install
/// path with spaces still starts correctly.
#[cfg(windows)]
pub fn autostart_command() -> Result<String> {
    let executable = std::env::current_exe()?;
    Ok(format!("\"{}\" --autostart", executable.display()))
}

/// Reads a Run value back for the registry round-trip test.
#[cfg(all(windows, test))]
fn registry_value(value_name: &str) -> Option<String> {
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, REG_SZ, RegCloseKey, RegOpenKeyExW,
        RegQueryValueExW,
    };

    let subkey = wide(r"Software\Microsoft\Windows\CurrentVersion\Run");
    let mut key: HKEY = std::ptr::null_mut();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            KEY_QUERY_VALUE,
            &mut key,
        )
    };
    if status != 0 {
        return None;
    }
    let name = wide(value_name);
    let mut kind = 0u32;
    let mut bytes = 0u32;
    let mut status = unsafe {
        RegQueryValueExW(
            key,
            name.as_ptr(),
            std::ptr::null(),
            &mut kind,
            std::ptr::null_mut(),
            &mut bytes,
        )
    };
    let mut data = vec![0u8; bytes as usize];
    if status == 0 {
        status = unsafe {
            RegQueryValueExW(
                key,
                name.as_ptr(),
                std::ptr::null(),
                &mut kind,
                data.as_mut_ptr(),
                &mut bytes,
            )
        };
    }
    unsafe {
        RegCloseKey(key);
    }
    if status != 0 || kind != REG_SZ {
        return None;
    }
    let mut units: Vec<u16> = data
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    while units.last() == Some(&0) {
        units.pop();
    }
    Some(String::from_utf16_lossy(&units))
}

#[cfg(unix)]
pub fn apply_to(path: &Path, enabled: bool) -> Result<()> {
    if enabled {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("could not create {}", parent.display()))?;
        }
        let executable = std::env::current_exe().context("could not locate the executable")?;
        let entry = format!(
            "[Desktop Entry]\n\
             Type=Application\n\
             Name=OxideZap\n\
             Comment=WhatsApp Web desktop client\n\
             Exec={} --autostart\n\
             Icon=oxidezap\n\
             Terminal=false\n\
             Categories=Network;InstantMessaging;\n\
             StartupNotify=false\n\
             X-GNOME-Autostart-enabled=true\n",
            quote_exec(&executable)
        );
        fs::write(path, entry).with_context(|| format!("could not write {}", path.display()))?;
        info!(path = %path.display(), "autostart enabled");
    } else if path.exists() {
        fs::remove_file(path).with_context(|| format!("could not remove {}", path.display()))?;
        info!(path = %path.display(), "autostart disabled");
    }
    Ok(())
}

#[cfg(all(unix, test))]
pub fn is_enabled(path: &Path) -> bool {
    path.exists()
}

#[cfg(unix)]
/// Quotes one executable path for a Desktop Entry Exec line. Always quotes
/// the argument and escapes the characters the spec gives special meaning to
/// inside quotes; `%` becomes `%%` so it is a literal percent, not a field code.
fn quote_exec(path: &Path) -> String {
    let value = path.display().to_string();
    let mut escaped = String::with_capacity(value.len() + 2);
    escaped.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '`' => escaped.push_str("\\`"),
            '$' => escaped.push_str("\\$"),
            '%' => escaped.push_str("%%"),
            '\n' | '\r' => escaped.push(' '),
            other => escaped.push(other),
        }
    }
    escaped.push('"');
    escaped
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn writes_and_removes_the_entry() {
        use super::*;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("autostart/oxidezap.desktop");
        apply_to(&path, true).unwrap();
        let contents = fs::read_to_string(&path).unwrap();
        assert!(contents.contains("Name=OxideZap"));
        assert!(contents.contains("--autostart"));
        assert!(is_enabled(&path));
        apply_to(&path, false).unwrap();
        assert!(!is_enabled(&path));
    }

    #[cfg(unix)]
    #[test]
    fn exec_quoting_escapes_special_characters() {
        use super::*;
        assert_eq!(
            quote_exec(Path::new("/usr/bin/oxidezap")),
            "\"/usr/bin/oxidezap\""
        );
        assert_eq!(quote_exec(Path::new("/tmp/100%/a b")), "\"/tmp/100%%/a b\"");
        assert_eq!(
            quote_exec(Path::new("/tmp/a\\b\"c$d`e")),
            "\"/tmp/a\\\\b\\\"c\\$d\\`e\""
        );
    }

    #[cfg(windows)]
    #[test]
    fn autostart_command_quotes_the_executable() {
        let command = super::autostart_command().unwrap();
        assert!(command.starts_with('"'), "{command}");
        assert!(command.ends_with("--autostart"), "{command}");
    }

    #[cfg(windows)]
    #[test]
    fn registry_autostart_round_trips() {
        use super::{apply_registry, registry_value};
        let name = format!("OxideZapTest-{}", std::process::id());
        let command = "\"C:\\test path\\oxidezap.exe\" --autostart";
        apply_registry(true, &name, Some(command)).unwrap();
        assert_eq!(registry_value(&name).as_deref(), Some(command));
        apply_registry(false, &name, None).unwrap();
        assert_eq!(registry_value(&name), None);
    }
}
