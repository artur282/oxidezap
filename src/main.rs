// A release Windows build is a GUI application: double-clicking it must not
// open a console window. CLI invocations still work because `main` attaches to
// the parent terminal when one exists.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[macro_use]
mod i18n;
mod app;
mod assets;
mod autostart;
#[cfg(target_os = "linux")]
mod badge;
#[cfg(not(target_os = "linux"))]
#[path = "badge_windows.rs"]
mod badge;
mod diagnostics;
#[cfg(target_os = "linux")]
mod hotkey;
#[cfg(not(target_os = "linux"))]
#[path = "hotkey_windows.rs"]
mod hotkey;
mod links;
mod lock;
mod notify;
mod paths;
mod secrets;
mod settings;
mod shortcut;
mod single_instance;
mod sound_stickers;
mod theme;
#[cfg(target_os = "linux")]
mod tray;
#[cfg(not(target_os = "linux"))]
#[path = "tray_windows.rs"]
mod tray;

mod ui;
mod unread;
mod updates;
#[cfg(target_os = "linux")]
mod webview;
#[cfg(not(target_os = "linux"))]
#[path = "webview_windows.rs"]
mod webview;

#[cfg(target_os = "linux")]
mod x11;
#[cfg(not(target_os = "linux"))]
#[path = "x11_windows.rs"]
mod x11;

#[cfg(windows)]
mod win_icon;

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Context, Result};
use crossbeam_channel::unbounded;
use gpui::AppContext;
use tracing::info;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::prelude::*;

use crate::app::{AppModel, SmokeState};
use crate::assets::Assets;
use crate::badge::Badge;
use crate::hotkey::HotkeyHandle;
use crate::paths::Paths;
use crate::settings::{Account, Settings};
use crate::shortcut::Shortcut;
use crate::single_instance::{
    ChatTarget, DndMode, ForwardError, InstanceListener, InstanceMessage, InstanceReply,
    InstanceRequest,
};
use crate::tray::TrayHandle;
use crate::webview::GtkHandle;
use crate::x11::X11;

const SMOKE_HTML: &str = r#"<!doctype html>
<html>
<head><meta charset="utf-8"><title>OxideZap smoke test</title></head>
<body style="margin:0;background:#25d366;color:#0b141a;font:600 42px system-ui;display:flex;align-items:center;justify-content:center;height:100vh">
  OxideZap WebKit overlay
</body>
</html>"#;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Action {
    Show,
    Toggle,
    Lock,
    Quit,
    Hide,
    Downloads,
    Status,
    ListAccounts,
    Dnd(DndMode),
    OpenUrl(String),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Cli {
    help: bool,
    version: bool,
    smoke_test: bool,
    autostart: bool,
    print_download_dirs: bool,
    action: Option<Action>,
    account: Option<String>,
    chat: Option<String>,
    share: Vec<PathBuf>,
}

impl Cli {
    fn parse(args: &[String]) -> Result<Self, String> {
        let mut cli = Self::default();
        let mut index = 0;
        while index < args.len() {
            let arg = args[index].as_str();
            match arg {
                "" => {}
                "-h" | "--help" => cli.help = true,
                "-V" | "--version" => cli.version = true,
                "--smoke-test" => cli.smoke_test = true,
                "--autostart" => cli.autostart = true,
                "--print-download-dirs" => cli.print_download_dirs = true,
                "--show" => cli.set_action(Action::Show)?,
                "--toggle" => cli.set_action(Action::Toggle)?,
                "--lock" => cli.set_action(Action::Lock)?,
                "--quit" => cli.set_action(Action::Quit)?,
                "--hide" => cli.set_action(Action::Hide)?,
                "--downloads" => cli.set_action(Action::Downloads)?,
                "--status" => cli.set_action(Action::Status)?,
                "--list-accounts" => cli.set_action(Action::ListAccounts)?,
                "--account" => {
                    index += 1;
                    let value = args
                        .get(index)
                        .filter(|value| !value.starts_with('-'))
                        .ok_or("--account requires an account id or name")?;
                    cli.set_account(value)?;
                }
                "--chat" => {
                    index += 1;
                    let value = args
                        .get(index)
                        .filter(|value| !value.starts_with('-'))
                        .ok_or("--chat requires a phone number or chat id")?;
                    cli.set_chat(value)?;
                }
                "--share" => {
                    index += 1;
                    let value = args
                        .get(index)
                        .filter(|value| !value.is_empty() && !value.starts_with('-'))
                        .ok_or("--share requires a file path")?;
                    cli.add_share(value)?;
                }
                "--dnd" => {
                    let mut mode = DndMode::On;
                    if let Some(value) = args.get(index + 1)
                        && !value.starts_with('-')
                        && !is_url(value)
                    {
                        mode = parse_dnd(value)?;
                        index += 1;
                    }
                    cli.set_action(Action::Dnd(mode))?;
                }
                other if other.starts_with("--account=") => {
                    cli.set_account(&other["--account=".len()..])?;
                }
                other if other.starts_with("--chat=") => {
                    cli.set_chat(&other["--chat=".len()..])?;
                }
                other if other.starts_with("--share=") => {
                    cli.add_share(&other["--share=".len()..])?;
                }
                other if other.starts_with("--dnd=") => {
                    cli.set_action(Action::Dnd(parse_dnd(&other["--dnd=".len()..])?))?;
                }
                other if other.starts_with("--") => {
                    return Err(format!("unknown option: {other}"));
                }
                other if other.starts_with('-') => {
                    return Err(format!("unexpected argument: {other}"));
                }
                other if is_url(other) => {
                    if other.chars().any(char::is_control) {
                        return Err("URL arguments must be a single line".to_string());
                    }
                    cli.set_action(Action::OpenUrl(other.to_string()))?;
                }
                other => cli.add_share(other)?,
            }
            index += 1;
        }

        if cli.action.is_some()
            && (cli.account.is_some() || cli.chat.is_some() || !cli.share.is_empty())
        {
            return Err(
                "--account, --chat, and --share cannot be combined with another action".to_string(),
            );
        }
        if cli.chat.is_some() && !cli.share.is_empty() {
            return Err("--chat and --share cannot be combined".to_string());
        }
        if cli.print_download_dirs
            && (cli.action.is_some()
                || cli.account.is_some()
                || cli.chat.is_some()
                || !cli.share.is_empty()
                || cli.smoke_test
                || cli.autostart)
        {
            return Err("--print-download-dirs cannot be combined with another action".to_string());
        }
        Ok(cli)
    }

    fn set_action(&mut self, action: Action) -> Result<(), String> {
        if self.action.is_some() {
            return Err("only one action can be requested at a time".to_string());
        }
        self.action = Some(action);
        Ok(())
    }

    fn set_account(&mut self, value: &str) -> Result<(), String> {
        let value = value.trim();
        if value.is_empty() {
            return Err("--account requires an account id or name".to_string());
        }
        if value.chars().any(char::is_control) {
            return Err("--account must be a single line".to_string());
        }
        if self.account.is_some() {
            return Err("--account was supplied more than once".to_string());
        }
        self.account = Some(value.to_string());
        Ok(())
    }

    fn set_chat(&mut self, value: &str) -> Result<(), String> {
        let value = value.trim();
        if value.is_empty() {
            return Err("--chat requires a phone number or chat id".to_string());
        }
        if self.chat.is_some() {
            return Err("--chat was supplied more than once".to_string());
        }
        self.chat = Some(value.to_string());
        Ok(())
    }

    fn add_share(&mut self, value: &str) -> Result<(), String> {
        self.share.push(parse_share_argument(value)?);
        Ok(())
    }

    /// Validates all shared paths together and stores their canonical forms,
    /// so a relative path means the same file for the CLI and the running
    /// instance while preserving the requested order.
    fn validate_share(&mut self) -> Result<(), String> {
        if self.share.is_empty() {
            return Ok(());
        }
        crate::webview::validate_share_paths(&self.share)?;
        let mut canonical = Vec::with_capacity(self.share.len());
        for path in &self.share {
            let resolved = path
                .canonicalize()
                .map_err(|error| format!("could not resolve the shared file: {error}"))?;
            if resolved.to_str().is_none() {
                return Err("the shared file path must be valid UTF-8".to_string());
            }
            canonical.push(resolved);
        }
        self.share = canonical;
        Ok(())
    }

    fn requested_message(&self) -> Result<InstanceMessage, String> {
        if !self.share.is_empty() {
            return Ok(InstanceMessage::Share {
                account: self.account.clone(),
                paths: self.share.clone(),
            });
        }
        if let Some(raw) = &self.chat {
            let chat = ChatTarget::parse(raw)?;
            return Ok(InstanceMessage::OpenChat {
                account: self.account.clone(),
                chat,
            });
        }
        if let Some(account) = &self.account {
            return Ok(InstanceMessage::OpenAccount(account.clone()));
        }
        Ok(match self.action.as_ref() {
            None | Some(Action::Show) => InstanceMessage::Show,
            Some(Action::Toggle) => InstanceMessage::Toggle,
            Some(Action::Lock) => InstanceMessage::Lock,
            Some(Action::Quit) => InstanceMessage::Quit,
            Some(Action::Hide) => InstanceMessage::Hide,
            Some(Action::Downloads) => InstanceMessage::OpenDownloads,
            Some(Action::Status) => InstanceMessage::Status,
            Some(Action::ListAccounts) => InstanceMessage::ListAccounts,
            Some(Action::Dnd(mode)) => InstanceMessage::SetDoNotDisturb(*mode),
            Some(Action::OpenUrl(url)) => InstanceMessage::OpenUrl(url.clone()),
        })
    }
}

/// Reconnects stdout/stderr to the terminal that launched the process, when
/// there is one. Explorer launches have no parent console, so the GUI stays
/// windowless; `oxidezap.exe --status` in a terminal still prints its answer.
#[cfg(windows)]
fn attach_parent_console() {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_GENERIC_WRITE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE,
        SetStdHandle,
    };

    unsafe {
        // When the parent passed a console or a pipe, keep it: redirecting to
        // CONOUT$ would break `oxidezap --status | ...` in a terminal.
        let stdout = GetStdHandle(STD_OUTPUT_HANDLE);
        if !stdout.is_null() && stdout != INVALID_HANDLE_VALUE {
            return;
        }
        if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            return;
        }
        let name: Vec<u16> = "CONOUT$\0".encode_utf16().collect();
        let handle = CreateFileW(
            name.as_ptr(),
            FILE_GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        );
        if handle == INVALID_HANDLE_VALUE {
            return;
        }
        SetStdHandle(STD_OUTPUT_HANDLE, handle);
        SetStdHandle(STD_ERROR_HANDLE, handle);
    }
}

/// Writes CLI output without panicking when the parent closed the pipe (for
/// example PowerShell does not wait for GUI-subsystem processes).
fn write_stdout(text: &str) {
    use std::io::Write;
    let mut stdout = std::io::stdout();
    let _ = stdout.write_all(text.as_bytes());
    let _ = stdout.flush();
}

fn write_stderr(text: &str) {
    use std::io::Write;
    let mut stderr = std::io::stderr();
    let _ = stderr.write_all(text.as_bytes());
    let _ = stderr.flush();
}

fn is_url(value: &str) -> bool {
    value.starts_with("whatsapp://")
        || value.starts_with("http://")
        || value.starts_with("https://")
}

/// Converts one share CLI argument (a plain path or a `file://` URL) into a
/// local path. URLs with another scheme are rejected: only local files can be
/// attached.
#[cfg(windows)]
fn looks_like_windows_path(value: &str) -> bool {
    let bytes = value.as_bytes();
    (bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/'))
        || value.starts_with(r"\\")
}

#[cfg(not(windows))]
fn looks_like_windows_path(_value: &str) -> bool {
    false
}

/// `Url::to_file_path` on Windows requires a drive letter or UNC host, so a
/// local `file:///tmp/...` URL would otherwise be rejected before the control
/// character check. Keep the decoded URL path as a local path in that case.
#[cfg(windows)]
fn file_url_to_path(url: &url::Url) -> Option<PathBuf> {
    let host = url.host_str().unwrap_or("");
    // Windows would treat `file://server/share` as a UNC path; share arguments
    // only accept local files, so remote hosts stay rejected like on Unix.
    if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
        return None;
    }
    if let Ok(path) = url.to_file_path() {
        return Some(path);
    }
    let decoded = percent_encoding::percent_decode_str(url.path())
        .decode_utf8()
        .ok()?;
    if decoded.starts_with('/') {
        return Some(PathBuf::from(decoded.into_owned()));
    }
    None
}

#[cfg(not(windows))]
fn file_url_to_path(url: &url::Url) -> Option<PathBuf> {
    url.to_file_path().ok()
}

fn parse_share_argument(value: &str) -> Result<PathBuf, String> {
    if value.is_empty() {
        return Err("--share requires a file path".to_string());
    }
    if value.chars().any(char::is_control) {
        return Err("the shared file path must be a single line".to_string());
    }
    let is_file_uri = value
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file:"));
    let path = if is_file_uri {
        let url = url::Url::parse(value)
            .map_err(|error| format!("invalid file URL '{value}': {error}"))?;
        if url.scheme() != "file" {
            return Err(format!("only file:// URLs can be shared: {value}"));
        }
        file_url_to_path(&url)
            .ok_or_else(|| format!("file:// URLs must refer to a local absolute path: {value}"))?
    } else if !looks_like_windows_path(value) && url::Url::parse(value).is_ok() {
        return Err(format!("only file:// URLs can be shared: {value}"));
    } else {
        PathBuf::from(value)
    };
    if path.to_string_lossy().chars().any(char::is_control) {
        return Err("the shared file path must be a single line".to_string());
    }
    Ok(path)
}

fn parse_dnd(value: &str) -> Result<DndMode, String> {
    DndMode::parse(value)
        .ok_or_else(|| format!("invalid --dnd value '{value}'; expected on, off, 1h, or tomorrow"))
}

fn main() -> Result<()> {
    #[cfg(windows)]
    attach_parent_console();
    restrict_process_umask();

    // WhatsApp Web's calling stack needs SharedArrayBuffer. JavaScriptCore
    // exposes it only when this option is enabled; pages still need COOP/COEP
    // isolation, which web.whatsapp.com already provides.
    // SAFETY: called at the start of main, before any thread or WebKit process
    // exists, so no other code can observe a changing environment.
    unsafe {
        std::env::set_var("JSC_useSharedArrayBuffer", "true");
    }

    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut cli = match Cli::parse(&args) {
        Ok(cli) => cli,
        Err(error) => {
            write_stderr(&format!(
                "oxidezap: {error}\nTry 'oxidezap --help' for more information.\n"
            ));
            std::process::exit(2);
        }
    };
    if cli.help {
        print_help();
        return Ok(());
    }
    if cli.version {
        write_stdout(&format!("oxidezap {}\n", env!("CARGO_PKG_VERSION")));
        return Ok(());
    }

    let smoke = cli.smoke_test;
    let autostart = cli.autostart;
    if let Err(error) = cli.validate_share() {
        write_stderr(&format!("oxidezap: {error}\n"));
        std::process::exit(2);
    }

    let paths = if smoke {
        smoke_paths()?
    } else {
        Paths::discover()?
    };

    if cli.print_download_dirs {
        let settings = local_settings(&paths);
        print!(
            "{}",
            crate::app::downloads::dirs_text(
                &paths.downloads_dir,
                settings.downloads_directory.as_deref()
            )
        );
        std::io::stdout().flush()?;
        return Ok(());
    }

    let message = match cli.requested_message() {
        Ok(message) => message,
        Err(error) => fail(error),
    };

    if !smoke && message.is_query() {
        init_tracing(None);
        return print_query(&paths, &message);
    }

    paths.ensure()?;
    diagnostics::install_panic_hook(paths.logs_dir().join("crash.log"));
    init_tracing((!smoke).then(|| paths.log_file()));
    paths.write_runtime_assets()?;

    let _instance_lock = if !smoke {
        match single_instance::acquire_lock(&paths.lock_file)? {
            Some(lock) => {
                // An older build may still own the socket without taking the
                // lock file; forward to it before becoming the primary instance.
                match single_instance::send_request(&paths.socket_file, &message) {
                    Ok(reply) => return apply_reply(reply),
                    Err(ForwardError::NotRunning) => {}
                    Err(ForwardError::Rejected(error)) => fail(error),
                    Err(ForwardError::Io(error)) => {
                        tracing::warn!(%error, "discarding a stale single-instance socket");
                    }
                }
                validate_initial_action(&message, &paths);
                Some(lock)
            }
            None => {
                // Another process is starting or running. Wait briefly for its
                // socket instead of starting a second application window.
                return match single_instance::send_request_with_retry(
                    &paths.socket_file,
                    &message,
                    50,
                ) {
                    Ok(reply) => apply_reply(reply),
                    Err(ForwardError::NotRunning) => fail(
                        "another OxideZap instance is running but is not answering; \
                         remove the stale socket or wait for it to start",
                    ),
                    Err(ForwardError::Rejected(error)) => fail(error),
                    Err(ForwardError::Io(error)) => fail(error),
                };
            }
        }
    } else {
        None
    };

    if message == InstanceMessage::Quit {
        return Ok(());
    }

    let settings_existed = paths.settings_file.exists();
    let mut settings = if smoke {
        smoke_settings()
    } else {
        Settings::load_or_default(&paths.settings_file)
    };
    let mut proxy_secret_error = None;
    if !smoke
        && (!settings.network.proxy.manual.username.is_empty()
            || !settings.network.proxy.manual.password.is_empty())
    {
        let legacy_password = !settings.network.proxy.manual.password.is_empty();
        let store = secrets::KeyringSecretStore::new();
        match secrets::load_proxy_password(&mut settings, &store) {
            Ok(secrets::ProxyPasswordLoad::MigratedLegacy) => {
                if let Err(error) = settings.save(&paths.settings_file) {
                    tracing::warn!(%error, "could not rewrite settings after migrating the proxy password");
                }
            }
            Ok(secrets::ProxyPasswordLoad::None | secrets::ProxyPasswordLoad::FromKeyring) => {}
            Err(error) => {
                tracing::warn!(
                    %error,
                    "could not load the proxy password from the system keyring"
                );
                proxy_secret_error = Some(tr!(
                    "Could not access the system keyring: {error}",
                    error = error
                ));
                if legacy_password {
                    // The password stays in memory for this session, but the
                    // legacy plaintext must disappear from disk.
                    if let Err(save_error) = settings.save(&paths.settings_file) {
                        tracing::warn!(%save_error, "could not rewrite settings after removing the legacy proxy password");
                    }
                }
            }
        }
    }
    let start_hidden = autostart && settings.start_at_login;
    let first_run = !smoke && !settings_existed;

    let (gtk_events_tx, gtk_events_rx) = unbounded();
    let gtk: GtkHandle = webview::spawn(gtk_events_tx, paths.downloads_dir.clone())
        .context("WebKit could not start")?;

    let (instance_tx, instance_rx) = unbounded::<InstanceRequest>();
    let instance_listener: Option<InstanceListener> = if smoke {
        None
    } else {
        match single_instance::listen(&paths.socket_file, instance_tx) {
            Ok(listener) => Some(listener),
            Err(error) => {
                tracing::warn!(%error, "single-instance socket unavailable");
                None
            }
        }
    };

    let (tray_tx, tray_rx) = unbounded();
    let tray: Option<TrayHandle> = if smoke {
        None
    } else {
        TrayHandle::start(tray_tx)
    };

    let (hotkey_tx, hotkey_rx) = unbounded();
    let shortcut = Shortcut::parse(&settings.shortcut).unwrap_or_default();
    let hotkey: HotkeyHandle = hotkey::start(shortcut, hotkey_tx);
    let badge = Badge::start();
    let x11 = X11::connect().context("OxideZap requires an X11 or XWayland session")?;

    let startup_url = args.iter().find(|arg| is_url(arg.as_str())).cloned();
    let startup_html = if smoke {
        Some(SMOKE_HTML.to_string())
    } else {
        None
    };
    let initial_action = if smoke { None } else { Some(message) };
    let smoke_state = if smoke {
        Some(SmokeState {
            account_id: "smoke".to_string(),
            started: Instant::now(),
            gtk_xid: None,
            loaded_at: None,
            verified: false,
        })
    } else {
        None
    };

    let settings_for_model = settings.clone();
    gpui_platform::application()
        .with_assets(Assets)
        .run(move |cx| {
            let model = cx.new(|cx| {
                AppModel::new(
                    cx,
                    paths.clone(),
                    settings_for_model.clone(),
                    gtk.clone(),
                    gtk_events_rx,
                    x11,
                    tray,
                    tray_rx,
                    hotkey,
                    hotkey_rx,
                    instance_listener,
                    instance_rx,
                    badge,
                    smoke_state,
                    startup_html,
                    startup_url,
                    initial_action,
                    start_hidden,
                    first_run,
                )
            });
            model.update(cx, |model, cx| {
                model.set_proxy_secret_error(proxy_secret_error);
                model.start_pump(cx);
                model.start(cx);
            });
            info!("OxideZap started");
        });

    Ok(())
}

fn print_query(paths: &Paths, message: &InstanceMessage) -> Result<()> {
    match single_instance::send_request_with_retry(&paths.socket_file, message, 20) {
        Ok(reply) => apply_reply(reply),
        Err(ForwardError::NotRunning) => {
            let settings = local_settings(paths);
            let text = match message {
                InstanceMessage::Status => app::status_text(&settings, false, 0),
                InstanceMessage::ListAccounts => app::account_list_text(&settings),
                _ => unreachable!("print_query is only used for query messages"),
            };
            write_stdout(&text);
            Ok(())
        }
        Err(ForwardError::Rejected(error)) => fail(error),
        Err(ForwardError::Io(error)) => fail(error),
    }
}

fn apply_reply(reply: InstanceReply) -> Result<()> {
    match reply {
        InstanceReply::Ok => Ok(()),
        InstanceReply::Output(text) => {
            write_stdout(&text);
            if !text.ends_with('\n') {
                write_stdout("\n");
            }
            Ok(())
        }
        InstanceReply::Error(error) => fail(error),
    }
}

fn validate_initial_action(message: &InstanceMessage, paths: &Paths) {
    let settings = local_settings(paths);
    let result = match message {
        InstanceMessage::OpenAccount(query) => app::resolve_account(&settings, query).map(|_| ()),
        InstanceMessage::OpenChat {
            account: Some(query),
            ..
        } => app::resolve_account(&settings, query).map(|_| ()),
        InstanceMessage::OpenChat { account: None, .. } => {
            if settings.active_account_id().is_some() {
                Ok(())
            } else {
                Err("no active account; pass --account".to_string())
            }
        }
        InstanceMessage::Share {
            account: Some(query),
            ..
        } => app::resolve_account(&settings, query).map(|_| ()),
        InstanceMessage::Share { account: None, .. } => {
            if settings.active_account_id().is_some() {
                Ok(())
            } else {
                Err("no active account; pass --account".to_string())
            }
        }
        InstanceMessage::Lock => {
            if settings.lock.enabled && settings.lock.hash.is_some() {
                Ok(())
            } else {
                Err("the application lock is not configured".to_string())
            }
        }
        _ => Ok(()),
    };
    if let Err(error) = result {
        fail(error);
    }
}

fn local_settings(paths: &Paths) -> Settings {
    Settings::load(&paths.settings_file).unwrap_or_default()
}

fn fail(message: impl std::fmt::Display) -> ! {
    write_stderr(&format!("oxidezap: {message}\n"));
    std::process::exit(1);
}

fn init_tracing(log_file: Option<PathBuf>) {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("oxidezap=info"));
    let console = tracing_subscriber::fmt::layer()
        .with_target(false)
        .with_filter(filter.clone());
    let subscriber = tracing_subscriber::registry().with(console);
    match log_file {
        Some(path) => match LogWriter::open(path) {
            Ok(writer) => {
                let file = tracing_subscriber::fmt::layer()
                    .with_ansi(false)
                    .with_target(false)
                    .with_writer(writer)
                    .with_filter(filter);
                let _ = subscriber.with(file).try_init();
            }
            Err(error) => {
                let _ = subscriber.try_init();
                write_stderr(&format!("oxidezap: could not open the log file: {error}\n"));
            }
        },
        None => {
            let _ = subscriber.try_init();
        }
    }
}

/// Upper bound for one log file. When it is reached, the current file is moved
/// to `oxidezap.log.1` (replacing the previous backup) and a new file starts.
const MAX_LOG_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Clone)]
struct LogWriter {
    state: Arc<Mutex<LogState>>,
}

struct LogState {
    path: PathBuf,
    file: File,
    written: u64,
}

impl LogWriter {
    fn open(path: PathBuf) -> io::Result<Self> {
        let file = open_log_file(&path, MAX_LOG_BYTES)?;
        let written = file.metadata()?.len();
        Ok(Self {
            state: Arc::new(Mutex::new(LogState {
                path,
                file,
                written,
            })),
        })
    }
}

impl Write for LogWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.written.saturating_add(bytes.len() as u64) > MAX_LOG_BYTES
            && let Ok(file) = open_log_file(&state.path, MAX_LOG_BYTES)
        {
            state.file = file;
            state.written = 0;
        }
        let written = state.file.write(bytes)?;
        state.written = state.written.saturating_add(written as u64);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.file.flush()
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogWriter {
    type Writer = LogWriter;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

fn open_log_file(path: &Path, max_bytes: u64) -> io::Result<File> {
    if let Some(parent) = path.parent() {
        crate::paths::create_private_dir(parent).map_err(io::Error::other)?;
    }
    if max_bytes > 0
        && let Ok(metadata) = fs::symlink_metadata(path)
        && metadata.is_file()
        && metadata.len() >= max_bytes
    {
        let rotated = path.with_extension("log.1");
        let _ = fs::rename(path, rotated);
    }
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(crate::paths::PRIVATE_FILE_MODE)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = file.set_permissions(fs::Permissions::from_mode(crate::paths::PRIVATE_FILE_MODE));
    }
    Ok(file)
}

/// Apply a restrictive file creation mask before any thread or file is
/// created, so WebKitGTK's cookies, localStorage, IndexedDB and cache files
/// inherit private permissions instead of the desktop default `0644`/`0755`.
#[cfg(unix)]
fn restrict_process_umask() {
    // SAFETY: `umask` only modifies the process-wide mode creation mask. It is
    // called at the start of `main`, before any worker thread exists.
    unsafe {
        libc::umask(0o077);
    }
}

#[cfg(not(unix))]
fn restrict_process_umask() {}

fn smoke_paths() -> Result<Paths> {
    let root = std::env::temp_dir().join(format!("oxidezap-smoke-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root)?;
    Ok(Paths {
        config_dir: root.join("config"),
        data_dir: root.join("data"),
        cache_dir: root.join("cache"),
        downloads_dir: root.join("downloads"),
        settings_file: root.join("config/settings.json"),
        accounts_dir: root.join("data/accounts"),
        socket_file: root.join("instance.sock"),
        lock_file: root.join("instance.lock"),
    })
}

fn smoke_settings() -> Settings {
    Settings {
        accounts: vec![Account::with_id("smoke", "Smoke test")],
        active_account: Some("smoke".to_string()),
        close_to_tray: false,
        remember_bounds: false,
        ..Settings::default()
    }
}

fn print_help() {
    write_stdout(&format!(
        "OxideZap {}\n\
         A native WhatsApp Web desktop client for Linux and Windows, built with Rust and GPUI.\n\
         \n\
         Usage: oxidezap [OPTIONS] [FILE...] [URL]\n\
         \n\
         Actions:\n\
           (no option)             Show the running instance, or start it\n\
           --toggle                Show or hide the running instance\n\
           --hide                  Hide all account windows without closing them\n\
           --lock                  Lock the running instance\n\
           --quit                  Quit the running instance\n\
           --account <id|name>     Open or focus an account\n\
           --chat <phone|id>       Open a chat in the active account (never sends)\n\
           --share <path>          Attach files to the active account (never sends)\n\
           --dnd [MODE]            Set Do Not Disturb: on, off, 1h, or tomorrow\n\
           --downloads             Open the downloads folder\n\
           --status                Print version, accounts, DND, and window count\n\
           --list-accounts         List accounts as id, name, and active state\n\
           --print-download-dirs   Print the default and active download folders\n\
         \n\
         Other options:\n\
           --autostart             Start hidden when launched at login\n\
           --smoke-test            Run the X11/WebKit embedding smoke test and exit\n\
           -h, --help              Print this help\n\
           -V, --version           Print the version\n\
         \n\
         --dnd 1h enables Do Not Disturb for one hour and --dnd tomorrow until\n\
         the next local midnight. Use Settings or the tray for recurring quiet hours.\n\
         --chat accepts a phone number or <number>@c.us and never sends a message.\n\
         --share and positional files accept local paths or file:// URIs, up to\n\
         64 MB in total, and leave them in WhatsApp's attachment preview. Repeat\n\
         --share or pass several files; combine with --account to choose the\n\
         account. Nothing is sent automatically.\n\
         URLs: whatsapp://send?phone=..., https://wa.me/..., https://chat.whatsapp.com/...\n\
         The application requires WebKitGTK 4.1 and X11/XWayland on Linux,\n\
         or the Microsoft Edge WebView2 runtime on Windows.\n",
        env!("CARGO_PKG_VERSION")
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }

    #[test]
    fn parses_documented_actions() {
        assert_eq!(
            Cli::parse(&args(&["--toggle"])).unwrap().action,
            Some(Action::Toggle)
        );
        assert_eq!(
            Cli::parse(&args(&["--lock"])).unwrap().action,
            Some(Action::Lock)
        );
        assert_eq!(
            Cli::parse(&args(&["--quit"])).unwrap().action,
            Some(Action::Quit)
        );
        assert_eq!(
            Cli::parse(&args(&["--hide"])).unwrap().action,
            Some(Action::Hide)
        );
        assert_eq!(
            Cli::parse(&args(&["--downloads"])).unwrap().action,
            Some(Action::Downloads)
        );
        assert_eq!(
            Cli::parse(&args(&["--status"])).unwrap().action,
            Some(Action::Status)
        );
        assert_eq!(
            Cli::parse(&args(&["--list-accounts"])).unwrap().action,
            Some(Action::ListAccounts)
        );
        assert!(
            Cli::parse(&args(&["--print-download-dirs"]))
                .unwrap()
                .print_download_dirs
        );
        assert!(Cli::parse(&args(&["--autostart"])).unwrap().autostart);
        assert!(Cli::parse(&args(&["--smoke-test"])).unwrap().smoke_test);
    }

    #[test]
    fn parses_account_and_chat_values() {
        let cli = Cli::parse(&args(&["--account", "Work"])).unwrap();
        assert_eq!(cli.account.as_deref(), Some("Work"));
        assert_eq!(cli.action, None);

        let cli = Cli::parse(&args(&["--chat", "+54 9 11 1234-5678"])).unwrap();
        assert_eq!(cli.chat.as_deref(), Some("+54 9 11 1234-5678"));

        let cli = Cli::parse(&args(&["--account=acc-1", "--chat=5491112345678@c.us"])).unwrap();
        assert_eq!(cli.account.as_deref(), Some("acc-1"));
        assert_eq!(cli.chat.as_deref(), Some("5491112345678@c.us"));
    }

    #[test]
    fn share_accepts_a_path_and_an_optional_account() {
        let cli = Cli::parse(&args(&["--share", "/tmp/photo one.png"])).unwrap();
        assert_eq!(cli.share, vec![PathBuf::from("/tmp/photo one.png")]);
        assert_eq!(cli.action, None);

        let cli = Cli::parse(&args(&["--account=Work", "--share=/tmp/report.pdf"])).unwrap();
        assert_eq!(cli.account.as_deref(), Some("Work"));
        assert_eq!(cli.share, vec![PathBuf::from("/tmp/report.pdf")]);

        let cli = Cli::parse(&args(&[
            "--account",
            "Work",
            "/tmp/photo one.png",
            "report.pdf",
        ]))
        .unwrap();
        assert_eq!(cli.account.as_deref(), Some("Work"));
        assert_eq!(
            cli.share,
            vec![
                PathBuf::from("/tmp/photo one.png"),
                PathBuf::from("report.pdf"),
            ]
        );
    }

    #[test]
    fn share_builds_a_share_message_with_the_selected_account() {
        let cli = Cli::parse(&args(&["--account", "Work", "--share", "/tmp/clip.mp4"])).unwrap();

        assert_eq!(
            cli.requested_message().unwrap(),
            InstanceMessage::Share {
                account: Some("Work".to_string()),
                paths: vec![PathBuf::from("/tmp/clip.mp4")],
            }
        );
        let cli = Cli::parse(&args(&["--share", "/tmp/clip.mp4"])).unwrap();
        assert_eq!(
            cli.requested_message().unwrap(),
            InstanceMessage::Share {
                account: None,
                paths: vec![PathBuf::from("/tmp/clip.mp4")],
            }
        );
    }

    #[test]
    fn share_accepts_multiple_files_file_uris_and_plain_paths_in_order() {
        let cli = Cli::parse(&args(&[
            "--share",
            "/tmp/first.png",
            "/tmp/second.pdf",
            "--share=/tmp/third.mp4",
            "file:///tmp/fourth%20file.jpg",
            "relative%20name.txt",
        ]))
        .unwrap();

        assert_eq!(cli.action, None);
        assert_eq!(
            cli.requested_message().unwrap(),
            InstanceMessage::Share {
                account: None,
                paths: vec![
                    PathBuf::from("/tmp/first.png"),
                    PathBuf::from("/tmp/second.pdf"),
                    PathBuf::from("/tmp/third.mp4"),
                    PathBuf::from("/tmp/fourth file.jpg"),
                    PathBuf::from("relative%20name.txt"),
                ],
            }
        );
    }

    #[test]
    fn converts_local_file_uris_to_share_paths() {
        let cli = Cli::parse(&args(&["file:///tmp/photo%20one.png"])).unwrap();
        assert_eq!(
            cli.requested_message().unwrap(),
            InstanceMessage::Share {
                account: None,
                paths: vec![PathBuf::from("/tmp/photo one.png")],
            }
        );

        let cli = Cli::parse(&args(&["--share", "file://localhost/tmp/report.pdf"])).unwrap();
        assert_eq!(cli.share, vec![PathBuf::from("/tmp/report.pdf")]);
    }

    #[test]
    fn share_rejects_non_file_urls_and_remote_file_urls() {
        assert_eq!(
            Cli::parse(&args(&["--share", "https://example.com/photo.png"])).unwrap_err(),
            "only file:// URLs can be shared: https://example.com/photo.png"
        );
        assert_eq!(
            Cli::parse(&args(&["--share=ftp://example.com/report.pdf"])).unwrap_err(),
            "only file:// URLs can be shared: ftp://example.com/report.pdf"
        );
        assert_eq!(
            Cli::parse(&args(&["ftp://example.com/report.pdf"])).unwrap_err(),
            "only file:// URLs can be shared: ftp://example.com/report.pdf"
        );
        assert!(Cli::parse(&args(&["mailto:user@example.com"])).is_err());
        assert_eq!(
            Cli::parse(&args(&["file://remote-host/tmp/photo.png"])).unwrap_err(),
            "file:// URLs must refer to a local absolute path: file://remote-host/tmp/photo.png"
        );
        assert!(Cli::parse(&args(&["--share", "file://remote-host/tmp/photo.png"])).is_err());
    }

    #[test]
    fn share_rejects_control_characters() {
        assert_eq!(
            Cli::parse(&args(&["--share=a\nb"])).unwrap_err(),
            "the shared file path must be a single line"
        );
        assert_eq!(
            Cli::parse(&args(&["--share", "a\tb.png"])).unwrap_err(),
            "the shared file path must be a single line"
        );
        assert_eq!(
            Cli::parse(&args(&["a\nb.png"])).unwrap_err(),
            "the shared file path must be a single line"
        );
        assert_eq!(
            Cli::parse(&args(&["file:///tmp/a%0Ab.png"])).unwrap_err(),
            "the shared file path must be a single line"
        );
    }

    #[test]
    fn share_values_are_validated_before_forwarding() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("photo.png");
        std::fs::write(&file, b"png").unwrap();
        let mut cli = Cli::parse(&args(&["--share", file.to_str().unwrap()])).unwrap();

        cli.validate_share().unwrap();

        assert_eq!(cli.share, vec![file.canonicalize().unwrap()]);
    }

    #[test]
    fn validates_all_share_paths_together_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first.png");
        let second = dir.path().join("second.pdf");
        std::fs::write(&first, b"png").unwrap();
        std::fs::write(&second, b"pdf").unwrap();
        let mut cli = Cli::parse(&args(&[
            "--share",
            first.to_str().unwrap(),
            second.to_str().unwrap(),
        ]))
        .unwrap();

        cli.validate_share().unwrap();

        let first = first.canonicalize().unwrap();
        let second = second.canonicalize().unwrap();
        assert_eq!(cli.share, vec![first.clone(), second.clone()]);
        assert_eq!(
            cli.requested_message().unwrap(),
            InstanceMessage::Share {
                account: None,
                paths: vec![first, second],
            }
        );
    }

    #[test]
    fn share_rejects_missing_files_and_conflicting_actions() {
        let dir = tempfile::tempdir().unwrap();
        let mut missing = Cli::parse(&args(&[
            "--share",
            dir.path().join("missing.png").to_str().unwrap(),
        ]))
        .unwrap();
        assert!(missing.validate_share().is_err());

        let mut directory = Cli::parse(&args(&["--share", dir.path().to_str().unwrap()])).unwrap();
        assert!(directory.validate_share().is_err());

        let existing = dir.path().join("photo.png");
        std::fs::write(&existing, b"png").unwrap();
        let mut partial = Cli::parse(&args(&[
            existing.to_str().unwrap(),
            dir.path().join("missing.pdf").to_str().unwrap(),
        ]))
        .unwrap();
        assert!(partial.validate_share().is_err());

        assert!(Cli::parse(&args(&["--share"])).is_err());
        assert!(Cli::parse(&args(&["--share="])).is_err());
        assert!(Cli::parse(&args(&["--share", "--toggle"])).is_err());
        assert!(Cli::parse(&args(&["--share=a\nb"])).is_err());
    }

    #[test]
    fn share_mixing_rules_match_other_actions() {
        assert_eq!(
            Cli::parse(&args(&["--share", "/tmp/a", "--chat", "123456"])).unwrap_err(),
            "--chat and --share cannot be combined"
        );
        assert_eq!(
            Cli::parse(&args(&["/tmp/a.png", "--chat", "123456"])).unwrap_err(),
            "--chat and --share cannot be combined"
        );
        assert_eq!(
            Cli::parse(&args(&["--toggle", "/tmp/a.png"])).unwrap_err(),
            "--account, --chat, and --share cannot be combined with another action"
        );
        assert_eq!(
            Cli::parse(&args(&["/tmp/a.png", "--status"])).unwrap_err(),
            "--account, --chat, and --share cannot be combined with another action"
        );
        assert_eq!(
            Cli::parse(&args(&["file:///tmp/a.png", "https://wa.me/123456"])).unwrap_err(),
            "--account, --chat, and --share cannot be combined with another action"
        );
        assert_eq!(
            Cli::parse(&args(&["--print-download-dirs", "/tmp/a.png"])).unwrap_err(),
            "--print-download-dirs cannot be combined with another action"
        );
        assert_eq!(
            Cli::parse(&args(&["--share", "/tmp/a.png", "--print-download-dirs"])).unwrap_err(),
            "--print-download-dirs cannot be combined with another action"
        );
    }

    #[test]
    fn combines_account_and_chat_into_one_message() {
        let cli = Cli::parse(&args(&["--account", "Work", "--chat", "5491112345678"])).unwrap();
        let message = cli.requested_message().unwrap();
        assert_eq!(
            message,
            InstanceMessage::OpenChat {
                account: Some("Work".to_string()),
                chat: ChatTarget::parse("5491112345678").unwrap(),
            }
        );
    }

    #[test]
    fn dnd_accepts_an_optional_value() {
        assert_eq!(
            Cli::parse(&args(&["--dnd"])).unwrap().action,
            Some(Action::Dnd(DndMode::On))
        );
        assert_eq!(
            Cli::parse(&args(&["--dnd", "off"])).unwrap().action,
            Some(Action::Dnd(DndMode::Off))
        );
        assert_eq!(
            Cli::parse(&args(&["--dnd=1h"])).unwrap().action,
            Some(Action::Dnd(DndMode::OneHour))
        );
        assert_eq!(
            Cli::parse(&args(&["--dnd", "tomorrow"])).unwrap().action,
            Some(Action::Dnd(DndMode::Tomorrow))
        );
        assert_eq!(
            Cli::parse(&args(&["--dnd", "--hide"])).unwrap_err(),
            "only one action can be requested at a time"
        );
        assert!(Cli::parse(&args(&["--dnd", "later"])).is_err());
    }

    #[test]
    fn rejects_conflicting_actions_and_bad_values() {
        assert!(Cli::parse(&args(&["--toggle", "--hide"])).is_err());
        assert!(Cli::parse(&args(&["--status", "--account", "Work"])).is_err());
        assert!(Cli::parse(&args(&["--print-download-dirs", "--status"])).is_err());
        assert!(Cli::parse(&args(&["--print-download-dirs", "--account", "Work"])).is_err());
        assert!(Cli::parse(&args(&["--chat", "--hide"])).is_err());
        assert!(Cli::parse(&args(&["--account"])).is_err());
        assert!(Cli::parse(&args(&["--chat"])).is_err());
        assert!(Cli::parse(&args(&["--account="])).is_err());
        assert!(Cli::parse(&args(&["--unknown"])).is_err());
        assert!(Cli::parse(&args(&["-x"])).is_err());
        assert_eq!(
            Cli::parse(&args(&["not-a-url"])).unwrap().share,
            vec![PathBuf::from("not-a-url")]
        );
    }

    #[test]
    fn urls_become_open_url_actions() {
        assert_eq!(
            Cli::parse(&args(&["whatsapp://send?phone=123456"]))
                .unwrap()
                .action,
            Some(Action::OpenUrl("whatsapp://send?phone=123456".to_string()))
        );
        assert_eq!(
            Cli::parse(&args(&["https://wa.me/123456"])).unwrap().action,
            Some(Action::OpenUrl("https://wa.me/123456".to_string()))
        );
    }

    #[test]
    fn a_bare_invocation_requests_show() {
        assert_eq!(
            Cli::parse(&args(&[])).unwrap().requested_message().unwrap(),
            InstanceMessage::Show
        );
        assert_eq!(
            Cli::parse(&args(&["--autostart"]))
                .unwrap()
                .requested_message()
                .unwrap(),
            InstanceMessage::Show
        );
    }
}
