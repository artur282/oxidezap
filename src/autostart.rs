#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::path::Path;

use anyhow::{Context, Result};
use tracing::info;

use crate::paths::Paths;

#[cfg(unix)]
pub fn apply(enabled: bool, paths: &Paths) -> Result<()> {
    apply_to(&paths.autostart_file(), enabled)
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

#[cfg(all(test, unix))]
pub fn is_enabled(path: &Path) -> bool {
    path.exists()
}

/// Quotes one executable path for a Desktop Entry Exec line. Always quotes
/// the argument and escapes the characters the spec gives special meaning to
/// inside quotes; `%` becomes `%%` so it is a literal percent, not a field code.
#[cfg(unix)]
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

#[cfg(target_os = "windows")]
pub fn apply(enabled: bool, paths: &Paths) -> Result<()> {
    use winreg::RegKey;
    use winreg::enums::{HKEY_CURRENT_USER, KEY_SET_VALUE};

    let _ = paths;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let run_key = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
    let key = hkcu
        .open_subkey_with_flags(run_key, KEY_SET_VALUE)
        .or_else(|_| hkcu.create_subkey(run_key).map(|(key, _)| key))
        .context("could not open the Windows startup registry key")?;
    if enabled {
        let executable = std::env::current_exe().context("could not locate the executable")?;
        let command = format!("\"{}\" --autostart", executable.display());
        key.set_value("OxideZap", &command)
            .context("could not write the Windows startup entry")?;
        info!("autostart enabled");
    } else {
        let _ = key.delete_value("OxideZap");
        info!("autostart disabled");
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn writes_and_removes_the_entry() {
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

    #[test]
    fn exec_quoting_escapes_special_characters() {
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
}
