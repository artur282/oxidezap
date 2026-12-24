//! Windows WebView2 integration backed by wry.
//!
//! The public API mirrors Linux webview.rs so the GPUI model and CLI stay
//! platform-neutral. Each account receives its own child container HWND under
//! the GPUI window and an isolated WebView2 profile directory.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::num::NonZeroIsize;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex, Once, OnceLock};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, anyhow};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use crossbeam_channel::{Receiver, Sender, TryRecvError, unbounded};
use raw_window_handle::{
    HandleError, HasWindowHandle, RawWindowHandle, Win32WindowHandle, WindowHandle,
};
use tracing::{debug, info, warn};
use uuid::Uuid;
use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, MSG,
    MoveWindow, MsgWaitForMultipleObjects, PM_NOREMOVE, PM_REMOVE, PeekMessageW, QS_ALLINPUT,
    RegisterClassExW, SW_HIDE, SW_SHOW, ShowWindow, TranslateMessage, WNDCLASSEXW, WS_CHILD,
    WS_CLIPCHILDREN, WS_CLIPSIBLINGS, WS_VISIBLE,
};
use wry::dpi::{LogicalPosition, LogicalSize};
use wry::{
    DragDropEvent, NewWindowResponse, PageLoadEvent, PermissionKind, PermissionResponse,
    ProxyConfig, ProxyEndpoint, Rect, WebContext, WebView, WebViewBuilder,
    WebViewBuilderExtWindows,
};

use crate::app::downloads::{DownloadLayout, discard_empty_reservation, sanitize_filename};
use crate::links::{self, LinkAction};
use crate::paths::{self, Paths};
use crate::platform::NativeWindow;
use crate::settings::performance::PerformanceCadence;
use crate::settings::storage::{self, StorageOperation};
use crate::settings::{
    AppearanceSettings, ProxyMode, ProxyProtocol, ProxySettings, WritingSettings,
    reduce_motion_active, validate_custom_css,
};
use crate::sound_stickers::{self, MESSAGE_HANDLER};
use crate::unread::parse_unread;

const OXIDEZAP_WAKE: u32 = 0x8000;
const CONNECTION_POLL_PLACEHOLDER: &str = "__OXIDEZAP_CONNECTION_POLL_MS__";

/// The height of the native GPUI titlebar, in logical pixels. The WebKit
/// overlay is positioned below it using the window scale factor.
pub const TITLEBAR_HEIGHT: f32 = 42.0;
/// Exposed GPUI pixels around the WebKit overlay so the window edge-resize
/// handles remain reachable instead of being covered by the GTK window.
pub const OVERLAY_MARGIN: f32 = 4.0;
pub const WHATSAPP_URL: &str = "https://web.whatsapp.com/";
/// At most this many ffmpeg sticker conversions may run at once.
const MAX_CONCURRENT_STICKER_CONVERSIONS: u32 = 2;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadState {
    Started,
    Redirected,
    Committed,
    Finished,
}

/// What the browser itself reports through `navigator.onLine`. This is only
/// the primary signal; load failures and the native load timeout in the
/// application layer are the fallback when the page cannot report at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionState {
    Online,
    Offline,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConnectionReport {
    pub state: ConnectionState,
    pub login_page: bool,
    /// Whether the browser exposes `RTCPeerConnection`. `None` until the page
    /// reports it; a WebKit build without WebRTC cannot place WhatsApp calls.
    pub webrtc_available: Option<bool>,
    /// Whether the browser exposes `SharedArrayBuffer`. WhatsApp's calling
    /// gating requires it in addition to WebRTC and `Atomics`.
    pub shared_array_buffer: Option<bool>,
}

#[derive(Clone, Debug)]
pub enum GtkEvent {
    Ready {
        account_id: String,
        xid: NativeWindow,
    },
    LoadState {
        account_id: String,
        state: LoadState,
    },
    LoadFailed {
        account_id: String,
        uri: String,
        message: String,
    },
    ConnectionState {
        account_id: String,
        report: ConnectionReport,
    },
    /// The GTK thread found a WebKitGTK older than the required minimum.
    /// Startup continues so the user sees the warning instead of a silent exit.
    UnsupportedWebKit {
        version: String,
    },
    ReloadBlocked {
        account_id: String,
    },
    Title {
        account_id: String,
        title: String,
        unread: u32,
    },
    Notification {
        account_id: String,
        title: String,
        body: String,
    },
    DownloadStarted {
        id: String,
        account_id: String,
        filename: String,
        path: PathBuf,
        source_url: Option<String>,
        total_bytes: Option<u64>,
    },
    DownloadProgress {
        id: String,
        received: u64,
        total: Option<u64>,
    },
    DownloadFinished {
        id: String,
        success: bool,
        cancelled: bool,
    },
    DownloadRejected {
        account_id: String,
        filename: String,
        reason: String,
    },
    DownloadRetryFailed {
        id: String,
        message: String,
    },
    OpenExternal {
        url: String,
    },
    WhatsAppUrl {
        account_id: String,
        url: String,
    },
    Crashed {
        account_id: String,
    },
    /// The window manager asked the WebKit overlay to close, for example when
    /// Alt+F4 is pressed while the web content has focus. The app applies the
    /// same close policy as the native titlebar instead of letting GTK destroy
    /// the WebView behind its back.
    CloseRequested {
        account_id: String,
    },
    /// Any of the camera, microphone, or display capture states changed. A
    /// muted stream still counts as an active call or recording.
    CaptureState {
        account_id: String,
        active: bool,
    },
    /// The GTK thread confirmed that the view was destroyed and its web process
    /// released.
    Suspended {
        account_id: String,
    },
    /// The GTK thread refused to release a view that started a download or a
    /// call between the policy check and the command.
    SuspendRefused {
        account_id: String,
        reason: SuspendRefusal,
    },
    /// Window composition could not embed WebKit for this account, so the GTK
    /// thread fell back to the transient overlay.
    CompositionUnavailable {
        account_id: String,
    },
    Error {
        account_id: String,
        message: String,
    },
    /// A storage operation finished after the GTK thread closed the account's
    /// webview. `result` is the number of freed bytes or a user-facing error.
    StorageFinished {
        account_id: String,
        operation: StorageOperation,
        result: Result<u64, String>,
    },
    /// An explicit media action could not be completed. `message` is a short,
    /// user-facing explanation; the media URL and payload are never included.
    MediaFailed {
        account_id: String,
        message: String,
    },
    /// An image was placed on the clipboard after an explicit copy action.
    MediaCopied {
        account_id: String,
    },
    /// One or more shared or dropped files were queued for the attachment
    /// preview. The payload never contains paths or file names.
    ShareAttached {
        account_id: String,
        count: usize,
    },
    /// A shared or dropped file was rejected before it reached WhatsApp.
    ShareRejected {
        account_id: String,
        message: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SuspendRefusal {
    DownloadActive,
    CaptureActive,
}

impl SuspendRefusal {
    pub fn label(self) -> &'static str {
        match self {
            SuspendRefusal::DownloadActive => "a download is active",
            SuspendRefusal::CaptureActive => "a call or recording is active",
        }
    }
}

#[derive(Clone, Debug)]
pub enum GtkCommand {
    Create {
        account_id: String,
        /// GPUI window the overlay is anchored to. `None` means discovery
        /// failed and the account tag will be used once as a fallback.
        parent_xid: Option<NativeWindow>,
        /// GPUI Fast composition surface XID. When set, the GTK window is
        /// reparented into this child surface instead of using WM transients.
        composition_xid: Option<NativeWindow>,
        data_dir: PathBuf,
        cache_dir: PathBuf,
        url: String,
        html: Option<String>,
        show: bool,
        scale: f32,
        zoom: f64,
        writing: WritingSettings,
        proxy: ProxySettings,
        appearance: AppearanceSettings,
        /// Whether the injected media action menu is enabled for this account.
        media_actions: bool,
        /// Whether the independent reduced-motion preference is active. The
        /// GTK thread also knows the battery-saver state.
        reduce_motion: bool,
    },
    Show {
        account_id: String,
    },
    Hide {
        account_id: String,
    },
    /// Applies GPUI window focus to the embedded page. Composition windows
    /// use a foreign GdkWindow wrapper, so GDK ignores their X11 focus events
    /// and WebKit has to be notified explicitly.
    SetContentFocus {
        account_id: String,
        focused: bool,
    },
    SetEmbeddedBounds {
        account_id: String,
        width: i32,
        height: i32,
    },
    SetZoom {
        account_id: String,
        zoom: f64,
    },
    SetWriting {
        writing: WritingSettings,
    },
    SetProxy {
        proxy: ProxySettings,
    },
    SetAppearance {
        appearance: AppearanceSettings,
    },
    /// Enables or disables the injected media action menu in every open page.
    SetMediaActions {
        enabled: bool,
    },
    /// Applies the resolved performance policy. The stylesheet and the injected
    /// connection poll change immediately; no restart or reload is needed.
    SetPerformance {
        battery_saver: bool,
        cadence: PerformanceCadence,
    },
    /// Applies the native accessibility preference that affects web content.
    /// Reduce motion is independent of battery saver: either source activates
    /// the same stylesheet, but turning one off never changes the other.
    SetAccessibility {
        reduce_motion: bool,
    },
    SetDownloadLayout(DownloadLayout),
    CancelDownload {
        id: String,
    },
    RetryDownload {
        id: String,
        account_id: String,
        url: String,
    },
    SetScale {
        account_id: String,
        scale: f32,
    },
    LoadUrl {
        account_id: String,
        url: String,
    },
    Reload {
        account_id: String,
    },
    /// Closes the account's webview and then deletes or clears its profile
    /// directories on a worker thread.
    ClearStorage {
        account_id: String,
        operation: StorageOperation,
        paths: Paths,
    },
    /// Destroys the account's GTK window and WebKit view, releasing the web
    /// process. The profile directories and the WhatsApp session stay on disk.
    Suspend {
        account_id: String,
    },
    /// Validates and queues local files for the account's attachment preview.
    /// Used by the CLI, the desktop drop target, and the native titlebar drop.
    PastePaths {
        account_id: String,
        paths: Vec<PathBuf>,
    },
    /// Keeps the WebKit overlay above its parent when the account window is
    /// always-on-top.
    SetAlwaysOnTop {
        account_id: String,
        enabled: bool,
    },
    /// Result of an off-thread sound sticker conversion, delivered back to
    /// the GTK main thread so JavaScript runs on the right thread.
    StickerConverted {
        account_id: String,
        id: String,
        result: Result<sound_stickers::ConvertedMedia, String>,
    },
    /// Internal: a page finished loading; refresh injected styles and poll settings.
    RefreshPage {
        account_id: String,
    },
    /// Internal: deliver a sound sticker error generated on the IPC thread.
    StickerError {
        account_id: String,
        id: String,
        message: String,
    },
    Close {
        account_id: String,
    },
    Quit,
}

#[derive(Clone)]
pub struct GtkHandle {
    tx: Sender<GtkCommand>,
    thread_id: u32,
}

impl GtkHandle {
    pub fn send(&self, command: GtkCommand) {
        let _ = self.tx.send(command);
        // SAFETY: posting a private wake message to the webview thread queue.
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::PostThreadMessageW(
                self.thread_id,
                OXIDEZAP_WAKE,
                0,
                0,
            );
        }
    }

    pub fn show(&self, account_id: &str) {
        self.send(GtkCommand::Show {
            account_id: account_id.to_string(),
        });
    }

    pub fn hide(&self, account_id: &str) {
        self.send(GtkCommand::Hide {
            account_id: account_id.to_string(),
        });
    }

    /// Tells an embedded composition view whether its page should be focused.
    /// The parent GPUI window owns the real X11 activation; a foreign GDK
    /// wrapper never receives focus events on its own.
    pub fn set_content_focus(&self, account_id: &str, focused: bool) {
        self.send(GtkCommand::SetContentFocus {
            account_id: account_id.to_string(),
            focused,
        });
    }

    pub fn set_embedded_bounds(&self, account_id: &str, width: i32, height: i32) {
        self.send(GtkCommand::SetEmbeddedBounds {
            account_id: account_id.to_string(),
            width,
            height,
        });
    }

    pub fn set_zoom(&self, account_id: &str, zoom: f64) {
        self.send(GtkCommand::SetZoom {
            account_id: account_id.to_string(),
            zoom,
        });
    }

    pub fn set_writing(&self, writing: WritingSettings) {
        self.send(GtkCommand::SetWriting { writing });
    }

    pub fn set_proxy(&self, proxy: ProxySettings) {
        self.send(GtkCommand::SetProxy { proxy });
    }

    pub fn set_appearance(&self, appearance: AppearanceSettings) {
        self.send(GtkCommand::SetAppearance { appearance });
    }

    pub fn set_media_actions(&self, enabled: bool) {
        self.send(GtkCommand::SetMediaActions { enabled });
    }

    pub fn set_performance(&self, battery_saver: bool, cadence: PerformanceCadence) {
        self.send(GtkCommand::SetPerformance {
            battery_saver,
            cadence,
        });
    }

    pub fn set_accessibility(&self, reduce_motion: bool) {
        self.send(GtkCommand::SetAccessibility { reduce_motion });
    }

    pub fn set_download_layout(&self, layout: DownloadLayout) {
        self.send(GtkCommand::SetDownloadLayout(layout));
    }

    pub fn cancel_download(&self, id: &str) {
        self.send(GtkCommand::CancelDownload { id: id.to_string() });
    }

    pub fn retry_download(&self, id: &str, account_id: &str, url: &str) {
        self.send(GtkCommand::RetryDownload {
            id: id.to_string(),
            account_id: account_id.to_string(),
            url: url.to_string(),
        });
    }

    pub fn set_scale(&self, account_id: &str, scale: f32) {
        self.send(GtkCommand::SetScale {
            account_id: account_id.to_string(),
            scale,
        });
    }

    pub fn load_url(&self, account_id: &str, url: &str) {
        self.send(GtkCommand::LoadUrl {
            account_id: account_id.to_string(),
            url: url.to_string(),
        });
    }

    pub fn reload(&self, account_id: &str) {
        self.send(GtkCommand::Reload {
            account_id: account_id.to_string(),
        });
    }

    pub fn clear_storage(&self, account_id: &str, operation: StorageOperation, paths: Paths) {
        self.send(GtkCommand::ClearStorage {
            account_id: account_id.to_string(),
            operation,
            paths,
        });
    }

    pub fn close(&self, account_id: &str) {
        self.send(GtkCommand::Close {
            account_id: account_id.to_string(),
        });
    }

    pub fn suspend(&self, account_id: &str) {
        self.send(GtkCommand::Suspend {
            account_id: account_id.to_string(),
        });
    }

    pub fn paste_paths(&self, account_id: &str, paths: Vec<PathBuf>) {
        self.send(GtkCommand::PastePaths {
            account_id: account_id.to_string(),
            paths,
        });
    }

    pub fn set_always_on_top(&self, account_id: &str, enabled: bool) {
        self.send(GtkCommand::SetAlwaysOnTop {
            account_id: account_id.to_string(),
            enabled,
        });
    }

    pub fn quit(&self) {
        self.send(GtkCommand::Quit);
    }
}

const REDUCED_MOTION_STYLESHEET: &str = r#"
*, *::before, *::after {
  animation-duration: 0.001ms !important;
  animation-delay: 0ms !important;
  animation-iteration-count: 1 !important;
  transition-duration: 0.001ms !important;
  transition-delay: 0ms !important;
}
"#;

const CONNECTION_SCRIPT: &str = r#"
(function () {
  if (location.hostname !== "web.whatsapp.com") return;
  if (window.__oxidezapConnection) return;
  window.__oxidezapConnection = true;

  var qrSelectors = [
    '[data-testid="qrcode"]',
    'canvas[aria-label*="QR"]',
    'canvas[aria-label*="Scan"]',
    '[aria-label*="Scan this QR"]',
    'div[data-ref] canvas'
  ];

  function loginPage() {
    for (var i = 0; i < qrSelectors.length; i++) {
      if (document.querySelector(qrSelectors[i])) return true;
    }
    return false;
  }

  var last = "";
  function report() {
    var online = navigator.onLine === false ? "0" : "1";
    var login = loginPage() ? "1" : "0";
    var rtc = typeof RTCPeerConnection === "function" ? "1" : "0";
    var sab = typeof SharedArrayBuffer === "function" ? "1" : "0";
    var payload = "online=" + online + "&login=" + login + "&rtc=" + rtc + "&sab=" + sab;
    if (payload === last) return;
    last = payload;
    try {
      window.webkit.messageHandlers.oxidezapConnection.postMessage(payload);
    } catch (error) {
      last = "";
    }
  }

  var defaultPollMs = __OXIDEZAP_CONNECTION_POLL_MS__;
  function schedule() {
    setTimeout(function () {
      report();
      schedule();
    }, window.__oxidezapConnectionPoll || defaultPollMs);
  }

  window.addEventListener("online", report);
  window.addEventListener("offline", report);
  schedule();
  report();
})();
"#;

/// Message handlers are reachable from every page loaded in the WebView, even
/// when the injected script itself is allow-listed. Only the real WhatsApp Web
/// top-level document may drive the native handlers.
fn trusted_whatsapp_page(uri: &str) -> bool {
    let Ok(url) = url::Url::parse(uri.trim()) else {
        return false;
    };
    url.scheme() == "https"
        && url
            .host_str()
            .is_some_and(|host| host.eq_ignore_ascii_case("web.whatsapp.com"))
}

fn parse_connection_report(message: &str) -> Option<ConnectionReport> {
    let mut state = None;
    let mut login_page = None;
    let mut webrtc_available = None;
    let mut shared_array_buffer = None;
    for part in message.split('&') {
        let Some((key, value)) = part.split_once('=') else {
            continue;
        };
        match (key, value) {
            ("online", "0") => state = Some(ConnectionState::Offline),
            ("online", "1") => state = Some(ConnectionState::Online),
            ("login", "0") => login_page = Some(false),
            ("login", "1") => login_page = Some(true),
            ("rtc", "0") => webrtc_available = Some(false),
            ("rtc", "1") => webrtc_available = Some(true),
            ("sab", "0") => shared_array_buffer = Some(false),
            ("sab", "1") => shared_array_buffer = Some(true),
            _ => {}
        }
    }
    Some(ConnectionReport {
        state: state?,
        login_page: login_page?,
        webrtc_available,
        shared_array_buffer,
    })
}

const PASTE_MAX_BYTES: u64 = 64 * 1024 * 1024;
const PASTE_CHUNK_BYTES: usize = 3 * 1024 * 1024;

/// One validated local file ready for the attachment pipeline. The dialog and
/// notifications use `name`; the full path never reaches a log line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShareFileInfo {
    pub path: PathBuf,
    pub name: String,
    pub mime: String,
    pub image: bool,
    pub video: bool,
    pub bytes: u64,
}

/// Validates local files before they are attached. Only regular, non-empty
/// files under the paste limit are accepted; the batch shares the same 64 MB
/// budget as clipboard pastes so the page never receives an unbounded payload.
pub fn validate_share_paths(paths: &[PathBuf]) -> Result<Vec<ShareFileInfo>, String> {
    if paths.is_empty() {
        return Err("No files to attach.".to_string());
    }
    let mut total = 0u64;
    let mut files = Vec::with_capacity(paths.len());
    for path in paths {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .unwrap_or("file")
            .to_string();
        let metadata = std::fs::metadata(path).map_err(|_| format!("Could not read {name}."))?;
        if !metadata.is_file() {
            return Err(format!("{name} is not a regular file."));
        }
        total = total.saturating_add(metadata.len());
        if metadata.len() > PASTE_MAX_BYTES || total > PASTE_MAX_BYTES {
            return Err(format!(
                "{name} exceeds the 64 MB attachment limit for files."
            ));
        }
        if metadata.len() == 0 {
            return Err(format!("{name} is empty."));
        }
        let mime = mime_for_path(path);
        files.push(ShareFileInfo {
            path: path.clone(),
            name,
            image: mime.starts_with("image/"),
            video: mime.starts_with("video/"),
            mime,
            bytes: metadata.len(),
        });
    }
    Ok(files)
}

/// Extracts local file paths from an XDND/`text/uri-list` payload. Comments,
/// blank lines, non-file schemes, and malformed URIs are ignored.
pub fn parse_file_uri_list(list: &str) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for line in list.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Ok(url) = url::Url::parse(line) else {
            continue;
        };
        if url.scheme() != "file" {
            continue;
        }
        if let Ok(path) = url.to_file_path() {
            paths.push(path);
        }
    }
    paths
}

fn mime_for_path(path: &Path) -> String {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match extension.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "3gp" => "video/3gpp",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "avi" => "video/x-msvideo",
        "pdf" => "application/pdf",
        "txt" => "text/plain",
        "zip" => "application/zip",
        _ => "application/octet-stream",
    }
    .to_string()
}

const PASTE_HELPER: &str = r#"
(function () {
  if (window.__oxidezapPaste) return;

  function decode(b64) {
    if (typeof Uint8Array.fromBase64 === "function") {
      return Uint8Array.fromBase64(b64);
    }
    var bin = atob(b64), n = bin.length, out = new Uint8Array(n);
    for (var i = 0; i < n; i++) out[i] = bin.charCodeAt(i);
    return out;
  }

  function inputFor(kind) {
    var inputs = document.querySelectorAll('input[type="file"]');
    if (kind === "media") {
      // Only the photos/videos input advertises video. Image-only inputs
      // (notably the sticker input) would turn a pasted screenshot into a
      // sticker, so they are never selected here.
      for (var m = 0; m < inputs.length; m++) {
        var media = inputs[m];
        if (media.isConnected === false) continue;
        if (/video/i.test((media.accept || "").trim())) return media;
      }
      return null;
    }
    for (var i = 0; i < inputs.length; i++) {
      var input = inputs[i];
      if (input.isConnected === false) continue;
      var accept = (input.accept || "").trim();
      if (accept === "" || accept === "*" || accept === "*/*") return input;
      if (!/image/i.test(accept) && !/video/i.test(accept)) return input;
    }
    return null;
  }

  function clickAttach() {
    var selectors = [
      '[data-icon="plus"]',
      '[data-icon="attach-menu-plus"]',
      '[data-icon="clip"]',
      '[data-testid="clip"]',
      '[data-testid*="attach"]',
      'button[title="Attach"]',
      'button[title="Adjuntar"]',
      '[aria-label="Attach"]',
      '[aria-label="Adjuntar"]',
      '[title="Attach"]',
      '[title="Adjuntar"]',
      '[aria-label*="Attach"]',
      '[aria-label*="Adjuntar"]',
      '[title*="Attach"]',
      '[title*="Adjuntar"]'
    ];
    for (var i = 0; i < selectors.length; i++) {
      var button = document.querySelector(selectors[i]);
      if (!button) continue;
      (button.closest('button,[role="button"],div[role="button"]') || button).click();
      return true;
    }
    return false;
  }

  function clickItem(kind) {
    var selectors = kind === "media"
      ? ['[data-testid="attach-image"]', '[data-icon="media-multiple"]', '[aria-label*="Photos"]', '[aria-label*="hoto"]', '[aria-label*="Fotos"]', '[aria-label*="Imagen"]', '[title*="Photos"]', '[title*="Fotos"]']
      : ['[data-testid="attach-document"]', '[data-icon="document"]', '[aria-label*="Document"]', '[aria-label*="ocument"]', '[aria-label*="Documento"]', '[title*="Document"]', '[title*="Documento"]'];
    for (var i = 0; i < selectors.length; i++) {
      var item = document.querySelector(selectors[i]);
      if (item) {
        (item.closest('li,button,[role="button"],div[role="button"]') || item).click();
        return true;
      }
    }
    return false;
  }

  function inject(input, files) {
    try {
      var dt = new DataTransfer();
      for (var i = 0; i < files.length; i++) dt.items.add(files[i]);
      input.value = "";
      input.files = dt.files;
      input.dispatchEvent(new Event("change", { bubbles: true }));
      input.dispatchEvent(new Event("input", { bubbles: true }));
      return true;
    } catch (error) {
      console.warn("OxideZap paste: " + error);
      return false;
    }
  }

  function waModule(name) {
    try {
      return typeof window.require === "function" ? window.require(name) : null;
    } catch (error) {
      return null;
    }
  }

  function isGif(file) {
    var type = (file.type || "").split(";")[0].toLowerCase();
    return type === "image/gif" || /\.gif$/i.test(file.name || "");
  }

  function bytesOf(file) {
    if (typeof file.arrayBuffer === "function") return file.arrayBuffer();
    return new Promise(function (resolve, reject) {
      var reader = new FileReader();
      reader.onload = function () { resolve(reader.result); };
      reader.onerror = function () { reject(reader.error); };
      reader.readAsArrayBuffer(file);
    });
  }

  function gifFlow() {
    return {
      addAnnotations: function () {},
      addPoint: function () {},
      flowDetails: {}
    };
  }

  function attachGif(file) {
    var worker = waModule("WAWebMediaWorkerProxy");
    var compose = waModule("WAWebComposeBoxUtils");
    var chats = waModule("WAWebChatCollection");
    var cmd = waModule("WAWebCmd");
    var origins = waModule("WAWebWamEnumMediaPickerOriginType");
    if (!worker || !compose || !chats || !cmd || !origins) return Promise.resolve(false);
    var chat = chats.ChatCollection && chats.ChatCollection.getActive && chats.ChatCollection.getActive();
    if (!chat) return Promise.resolve(false);
    var name = file.name || "animation.gif";
    return bytesOf(file)
      .then(function (buffer) {
        return worker.transcodeToMp4InWorker({
          input: new Uint8Array(buffer),
          mimeType: "image/gif",
          supportsHevc: false,
          eventFlow: gifFlow()
        });
      })
      .then(function (result) {
        if (!result || !result.success || !result.value) throw new Error("gif transcode failed");
        var mp4 = new File(
          [new Uint8Array(result.value)],
          name.replace(/\.gif$/i, ".mp4"),
          { type: "video/mp4" }
        );
        var url = URL.createObjectURL(mp4);
        return compose
          .fetchGif({ gifUrl: url, filename: name, attribution: 0, accessibilityLabel: name })
          .then(function (attachment) {
            cmd.Cmd.attachMediaDrawer({
              chat: chat,
              attachments: [attachment],
              bot3pMediaInputAuthorized: true,
              fileOrigin: origins.MEDIA_PICKER_ORIGIN_TYPE.CHAT_GIF_INAPP,
              onComplete: function () {}
            });
            return true;
          })
          .finally(function () { URL.revokeObjectURL(url); });
      })
      .catch(function (error) {
        console.warn("OxideZap paste: could not send GIF as GIF", error);
        return false;
      });
  }

  function attachGifs(files) {
    Promise.all(files.map(function (file) { return attachGif(file); })).then(function (results) {
      var pending = files.filter(function (file, index) { return results[index] !== true; });
      if (pending.length) attach(pending);
    });
  }

  function attach(files) {
    if (!files.length) return;
    if (files.every(isGif)) {
      attachGifs(files);
      return;
    }
    var media = files.every(function (file) {
      return /^image\//.test(file.type || "") ||
        file.type === "video/mp4" || file.type === "video/3gpp" || file.type === "video/quicktime";
    });
    var kind = media ? "media" : "doc";
    var existing = inputFor(kind);
    if (existing) {
      inject(existing, files);
      return;
    }

    if (!clickAttach()) {
      var fallback = inputFor("doc");
      if (fallback) {
        inject(fallback, files);
        return;
      }
    }
    var tries = 0;
    function poll() {
      var input = inputFor(kind);
      if (input) {
        inject(input, files);
        return;
      }
      if (tries++ === 2) clickItem(kind);
      if (tries < 40) {
        setTimeout(poll, 75);
        return;
      }
      // A photo/video input is not always mounted; the document input accepts
      // every file and is a safe fallback so the paste is never lost.
      var fallback = inputFor("doc");
      if (fallback) {
        inject(fallback, files);
      } else {
        console.warn("OxideZap paste: attach input not found");
      }
    }
    setTimeout(poll, 75);
  }

  window.__oxidezapPaste = {
    files: [],
    begin: function (metadata) {
      this.files = metadata.map(function (item) {
        return { name: item.name, type: item.type, parts: [] };
      });
    },
    chunk: function (index, b64) {
      if (this.files[index]) this.files[index].parts.push(decode(b64));
    },
    commit: function () {
      var files = this.files.map(function (file) {
        return new File(file.parts, file.name, { type: file.type || "application/octet-stream" });
      });
      this.files = [];
      attach(files);
    }
  };
})();
"#;

fn ffmpeg_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        let mut command = std::process::Command::new("ffmpeg");
        command
            .arg("-version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        crate::platform::no_console_window(&mut command);
        command
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    })
}

fn shim_script(rust_sticker: bool) -> String {
    if rust_sticker {
        return SHIM_SCRIPT.to_string();
    }
    SHIM_SCRIPT
        .replace(
            "window.__oxidezapHost = { rustSticker: true };",
            "window.__oxidezapHost = { rustSticker: false };",
        )
        .replace(
            "  if (!window.webkit.messageHandlers.oxidezapSoundSticker) {\n    window.webkit.messageHandlers.oxidezapSoundSticker = { postMessage: function (message) { post('oxidezapSoundSticker', message); } };\n  }\n",
            "",
        )
}

const SHIM_SCRIPT: &str = r#"
(function () {
  function post(handler, message) {
    try {
      window.ipc.postMessage(JSON.stringify({
        handler: handler,
        message: typeof message === 'string' ? message : JSON.stringify(message)
      }));
    } catch (error) {}
  }
  window.__oxidezapHost = { rustSticker: true };
  window.webkit = window.webkit || {};
  window.webkit.messageHandlers = window.webkit.messageHandlers || {};
  if (!window.webkit.messageHandlers.oxidezapConnection) {
    window.webkit.messageHandlers.oxidezapConnection = { postMessage: function (message) { post('oxidezapConnection', message); } };
  }
  if (!window.webkit.messageHandlers.oxidezapSoundSticker) {
    window.webkit.messageHandlers.oxidezapSoundSticker = { postMessage: function (message) { post('oxidezapSoundSticker', message); } };
  }
  if (location.hostname === 'web.whatsapp.com' && !window.__oxidezapNotificationShim) {
    window.__oxidezapNotificationShim = true;
    function OxideNotification(title, options) {
      options = options || {};
      var payload = { title: String(title == null ? '' : title), body: String(options.body == null ? '' : options.body) };
      post('oxidezapNotification', JSON.stringify(payload));
      this.title = payload.title;
      this.body = payload.body;
      this.tag = options.tag || '';
      this.icon = options.icon || '';
      this.silent = !!options.silent;
      this.onclick = null;
      this.onclose = null;
      this.onerror = null;
      this.onshow = null;
    }
    OxideNotification.permission = 'granted';
    OxideNotification.maxActions = 0;
    OxideNotification.requestPermission = function (callback) {
      if (typeof callback === 'function') callback('granted');
      return Promise.resolve('granted');
    };
    OxideNotification.prototype.close = function () {};
    OxideNotification.prototype.addEventListener = function (type, handler) {
      if (type === 'click') this.onclick = handler;
      if (type === 'close') this.onclose = handler;
      if (type === 'show') this.onshow = handler;
      if (type === 'error') this.onerror = handler;
    };
    OxideNotification.prototype.removeEventListener = function () {};
    try { window.Notification = OxideNotification; } catch (error) {}
  }
})();
"#;

fn connection_poll_script(poll: Duration) -> String {
    format!(
        "window.__oxidezapConnectionPoll = {};",
        poll.as_millis().max(1)
    )
}

fn css_for(appearance: &AppearanceSettings, reduce_motion: bool) -> String {
    let mut css = String::new();
    if let Some(custom) = appearance.active_css() {
        if let Err(error) = validate_custom_css(custom) {
            warn!(%error, "refusing to inject invalid experimental CSS");
        } else {
            css.push_str(custom);
            css.push('\n');
            info!(bytes = custom.len(), "applied experimental custom CSS");
        }
    }
    if reduce_motion {
        css.push_str(REDUCED_MOTION_STYLESHEET);
    }
    css
}

fn style_setup_script(css: &str) -> String {
    let value = serde_json::to_string(css).unwrap_or_else(|_| "\"\"".to_string());
    let mut script = String::new();
    script.push_str(
        "(function(){var host=location.hostname==='web.whatsapp.com';var pendingCss='';\
         function apply(){if(!host)return;var target=document.head||document.documentElement;\
         if(!target)return;var style=document.getElementById('oxidezap-user-style');\
         if(!style){style=document.createElement('style');style.id='oxidezap-user-style';\
         target.appendChild(style);}style.textContent=pendingCss;}\
         window.__oxidezapSetStyle=function(css){pendingCss=typeof css==='string'?css:'';apply();};\
         document.addEventListener('DOMContentLoaded',apply);window.__oxidezapSetStyle(",
    );
    script.push_str(&value);
    script.push_str(");})();");
    script
}

fn style_update_script(css: &str) -> String {
    let value = serde_json::to_string(css).unwrap_or_else(|_| "\"\"".to_string());
    format!("window.__oxidezapSetStyle && window.__oxidezapSetStyle({value});")
}

fn proxy_config(proxy: &ProxySettings) -> Option<ProxyConfig> {
    if proxy.mode != ProxyMode::Manual || !proxy.manual.is_configured() {
        return None;
    }
    if !proxy.manual.username.is_empty() || !proxy.manual.password.is_empty() {
        warn!("proxy authentication is not supported by the Windows webview");
    }
    let endpoint = ProxyEndpoint {
        host: proxy.manual.host.trim().to_string(),
        port: proxy.manual.port.to_string(),
    };
    if matches!(proxy.manual.protocol, ProxyProtocol::Socks) {
        Some(ProxyConfig::Socks5(endpoint))
    } else {
        Some(ProxyConfig::Http(endpoint))
    }
}

fn as_hwnd(window: NativeWindow) -> HWND {
    window as usize as HWND
}

fn from_hwnd(hwnd: HWND) -> NativeWindow {
    hwnd as usize as NativeWindow
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

fn ensure_content_class() -> Vec<u16> {
    static ONCE: Once = Once::new();
    let class_name = wide("OxideZapWebContent");
    ONCE.call_once(|| {
        let class_name = wide("OxideZapWebContent");
        // SAFETY: standard module handle for this process.
        let hinstance = unsafe { GetModuleHandleW(std::ptr::null()) };
        let class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(DefWindowProcW),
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
        // SAFETY: valid class descriptor; duplicate registration is harmless.
        unsafe {
            RegisterClassExW(&class);
        }
    });
    class_name
}

struct RawHwnd(HWND);

impl HasWindowHandle for RawHwnd {
    fn window_handle(&self) -> std::result::Result<WindowHandle<'_>, HandleError> {
        let raw = self.0 as isize;
        let Some(raw) = NonZeroIsize::new(raw) else {
            return Err(HandleError::Unavailable);
        };
        let handle = Win32WindowHandle::new(raw);
        // SAFETY: the HWND is a live child window owned by this thread.
        Ok(unsafe { WindowHandle::borrow_raw(RawWindowHandle::Win32(handle)) })
    }
}

struct PasteQueue {
    jobs: Sender<PasteJob>,
    results: Receiver<PasteResult>,
    stopped: bool,
    active: bool,
}

impl PasteQueue {
    fn start() -> Self {
        let (jobs, job_rx) = unbounded::<PasteJob>();
        let (result_tx, results) = unbounded::<PasteResult>();
        let thread = std::thread::Builder::new()
            .name("oxidezap-paste".to_string())
            .spawn(move || {
                for job in job_rx {
                    if result_tx.send(process_paste_job(job)).is_err() {
                        break;
                    }
                }
            });
        if let Err(error) = thread {
            warn!(%error, "could not start the paste worker");
        }
        Self {
            jobs,
            results,
            stopped: false,
            active: false,
        }
    }

    fn submit(&self, account_id: &str, files: Vec<PasteFile>, image: bool) {
        let job = PasteJob {
            account_id: account_id.to_string(),
            image,
            files,
        };
        if let Err(error) = self.jobs.send(job) {
            warn!(%error, "could not queue an attachment");
        }
    }

    fn next_ready(&mut self) -> Option<PasteReady> {
        loop {
            if self.stopped {
                return None;
            }
            let result = match self.results.try_recv() {
                Ok(result) => result,
                Err(TryRecvError::Empty) => return None,
                Err(TryRecvError::Disconnected) => {
                    self.stopped = true;
                    warn!("the paste worker stopped");
                    return None;
                }
            };
            match result.outcome {
                PasteOutcome::Ready(files) => return Some((result.account_id, files)),
                PasteOutcome::Empty => debug!("clipboard paste produced no readable files"),
                PasteOutcome::TooLarge { image } => {
                    if image {
                        crate::notify::notify(
                            "Image too large",
                            "Use the attach button for images over 64 MB.",
                            None,
                        );
                    } else {
                        crate::notify::notify(
                            "File too large",
                            "Use the attach button for files over 64 MB.",
                            None,
                        );
                    }
                }
            }
        }
    }
}

#[derive(Debug)]
struct PasteFile {
    name: String,
    mime: String,
    path: PathBuf,
}

#[derive(Debug)]
struct PasteJob {
    account_id: String,
    image: bool,
    files: Vec<PasteFile>,
}

type PastedFile = (String, String, Vec<String>);
type PasteReady = (String, Vec<PastedFile>);

#[derive(Debug, PartialEq, Eq)]
enum PasteOutcome {
    Ready(Vec<PastedFile>),
    Empty,
    TooLarge { image: bool },
}

#[derive(Debug)]
struct PasteResult {
    account_id: String,
    outcome: PasteOutcome,
}

#[derive(Debug, Default)]
struct PasteBudget {
    used: u64,
}

impl PasteBudget {
    fn add(&mut self, bytes: u64) -> bool {
        self.used = self.used.saturating_add(bytes);
        self.used <= PASTE_MAX_BYTES
    }
}

fn process_paste_job(job: PasteJob) -> PasteResult {
    let mut budget = PasteBudget::default();
    let mut files = Vec::new();
    for file in job.files {
        let Ok(metadata) = std::fs::metadata(&file.path) else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        if !budget.add(metadata.len()) {
            return PasteResult {
                account_id: job.account_id,
                outcome: PasteOutcome::TooLarge { image: job.image },
            };
        }
        match read_file_chunks(&file.path) {
            Ok(chunks) if !chunks.is_empty() => {
                files.push((file.name, file.mime, chunks));
            }
            Ok(_) => {}
            Err(error) => warn!(%error, "could not read a pasted file"),
        }
    }
    let outcome = if files.is_empty() {
        PasteOutcome::Empty
    } else {
        PasteOutcome::Ready(files)
    };
    PasteResult {
        account_id: job.account_id,
        outcome,
    }
}

fn read_file_chunks(path: &Path) -> std::io::Result<Vec<String>> {
    use std::io::Read;

    let mut handle = std::fs::File::open(path)?;
    let mut chunks = Vec::new();
    let mut buffer = vec![0u8; PASTE_CHUNK_BYTES];
    loop {
        match handle.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => chunks.push(STANDARD.encode(&buffer[..read])),
            Err(error) => return Err(error),
        }
    }
    Ok(chunks)
}

fn paste_begin_script(files: &[PastedFile]) -> String {
    let metadata: Vec<serde_json::Value> = files
        .iter()
        .map(|(name, mime, _)| serde_json::json!({ "name": name, "type": mime }))
        .collect();
    format!(
        "{PASTE_HELPER}\n__oxidezapPaste.begin({});",
        serde_json::to_string(&metadata).unwrap_or_else(|_| "[]".to_string())
    )
}

struct PendingDownload {
    id: String,
    path: PathBuf,
    uri: String,
}

struct WebEntry {
    webview: Option<WebView>,
    container: HWND,
    parent: HWND,
    xid: NativeWindow,
    visible: bool,
    scale: f32,
    zoom: f64,
    width: i32,
    height: i32,
    downloads: Rc<Cell<u32>>,
    pending_downloads: Rc<RefCell<HashMap<String, PendingDownload>>>,
}

impl WebEntry {
    fn webview(&self) -> Result<&WebView> {
        self.webview
            .as_ref()
            .ok_or_else(|| anyhow!("the account webview is closed"))
    }

    fn apply_bounds(&mut self, width: i32, height: i32) {
        let width = width.max(1);
        let height = height.max(1);
        let scale = if self.scale.is_finite() && self.scale > 0.0 {
            self.scale
        } else {
            1.0
        };
        let titlebar = (TITLEBAR_HEIGHT * scale).round().max(0.0) as i32;
        // SAFETY: container is a child HWND owned by this thread.
        unsafe {
            MoveWindow(self.container, 0, titlebar, width, height, 1);
        }
        let bounds = Rect {
            position: LogicalPosition::new(0.0, 0.0).into(),
            size: LogicalSize::new(
                width as f64 / f64::from(scale),
                height as f64 / f64::from(scale),
            )
            .into(),
        };
        if let Ok(webview) = self.webview() {
            if let Err(error) = webview.set_bounds(bounds) {
                debug!(%error, "could not resize the WebView2 content");
            }
        }
        self.width = width;
        self.height = height;
    }

    fn set_visible(&mut self, show: bool) {
        self.visible = show;
        // SAFETY: container is a live child HWND owned by this thread.
        unsafe {
            ShowWindow(self.container, if show { SW_SHOW } else { SW_HIDE });
        }
        if let Ok(webview) = self.webview() {
            let _ = webview.set_visible(show);
        }
    }

    fn set_content_focus(&mut self, focused: bool) {
        if focused {
            if let Ok(webview) = self.webview() {
                let _ = webview.focus();
            }
        } else {
            // SAFETY: focusing the owning GPUI window is safe.
            unsafe {
                let _ = windows_sys::Win32::UI::Input::KeyboardAndMouse::SetFocus(self.parent);
            }
        }
    }
}

impl Drop for WebEntry {
    fn drop(&mut self) {
        self.webview.take();
        // SAFETY: container is a live or recently destroyed child HWND.
        unsafe {
            DestroyWindow(self.container);
        }
    }
}

struct WindowsState {
    events: Sender<GtkEvent>,
    command_tx: Sender<GtkCommand>,
    entries: HashMap<String, WebEntry>,
    download_layout: Rc<RefCell<DownloadLayout>>,
    paste: Rc<RefCell<PasteQueue>>,
    proxy: ProxySettings,
    appearance: AppearanceSettings,
    media_actions: bool,
    cadence: PerformanceCadence,
    battery_saver: bool,
    reduce_motion: bool,
    pending_bounds: HashMap<String, (i32, i32)>,
    sticker_conversions: Rc<Cell<u32>>,
}

pub fn spawn(events: Sender<GtkEvent>, downloads_dir: PathBuf) -> Result<GtkHandle> {
    let (command_tx, command_rx) = unbounded::<GtkCommand>();
    let handle_tx = command_tx.clone();
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<u32>>(1);
    std::thread::Builder::new()
        .name("oxidezap-webview".into())
        .spawn(move || run_thread(events, downloads_dir, command_rx, command_tx, ready_tx))
        .context("could not start the WebView2 thread")?;
    let thread_id = ready_rx
        .recv_timeout(Duration::from_secs(30))
        .context("WebView2 thread did not start in time")??;
    Ok(GtkHandle {
        tx: handle_tx,
        thread_id,
    })
}

fn run_thread(
    events: Sender<GtkEvent>,
    downloads_dir: PathBuf,
    command_rx: Receiver<GtkCommand>,
    command_tx: Sender<GtkCommand>,
    ready_tx: std::sync::mpsc::SyncSender<Result<u32>>,
) {
    let mut msg: MSG = unsafe { std::mem::zeroed() };
    // SAFETY: create this thread's Win32 message queue before publishing its id.
    unsafe {
        PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_NOREMOVE);
    }
    // SAFETY: GetCurrentThreadId has no preconditions.
    let thread_id = unsafe { GetCurrentThreadId() };
    let state = WindowsState {
        events,
        command_tx,
        entries: HashMap::new(),
        download_layout: Rc::new(RefCell::new(DownloadLayout::new(downloads_dir))),
        paste: Rc::new(RefCell::new(PasteQueue::start())),
        proxy: ProxySettings::default(),
        appearance: AppearanceSettings::default(),
        media_actions: true,
        cadence: PerformanceCadence::NORMAL,
        battery_saver: false,
        reduce_motion: false,
        pending_bounds: HashMap::new(),
        sticker_conversions: Rc::new(Cell::new(0)),
    };
    let mut state = state;
    let _ = ready_tx.send(Ok(thread_id));
    info!("WebView2 thread ready");

    loop {
        let mut quit = false;
        while let Ok(command) = command_rx.try_recv() {
            if handle_command(command, &mut state) {
                quit = true;
            }
        }
        if quit {
            break;
        }
        dispatch_paste(&mut state);
        // SAFETY: standard Win32 message pump for WebView2 callbacks.
        unsafe {
            while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            MsgWaitForMultipleObjects(0, std::ptr::null(), 0, 50, QS_ALLINPUT);
        }
    }
    state.entries.clear();
}

fn queue_share_paths(
    account_id: &str,
    paths: &[PathBuf],
    paste: &Rc<RefCell<PasteQueue>>,
    events: &Sender<GtkEvent>,
    view_ready: bool,
) {
    if !view_ready {
        let _ = events.send(GtkEvent::ShareRejected {
            account_id: account_id.to_string(),
            message: "The account window is not ready. Try again in a moment.".to_string(),
        });
        return;
    }
    let files = match validate_share_paths(paths) {
        Ok(files) => files,
        Err(message) => {
            let _ = events.send(GtkEvent::ShareRejected {
                account_id: account_id.to_string(),
                message,
            });
            return;
        }
    };
    let image = files.iter().all(|file| file.image);
    let count = files.len();
    let files = files
        .into_iter()
        .map(|file| PasteFile {
            name: file.name,
            mime: file.mime,
            path: file.path,
        })
        .collect();
    paste.borrow().submit(account_id, files, image);
    let _ = events.send(GtkEvent::ShareAttached {
        account_id: account_id.to_string(),
        count,
    });
}

fn dispatch_paste(state: &mut WindowsState) {
    let ready = {
        let mut queue = state.paste.borrow_mut();
        if queue.active {
            return;
        }
        queue.next_ready()
    };
    let Some((account_id, files)) = ready else {
        return;
    };
    let Some(entry) = state.entries.get(&account_id) else {
        return;
    };
    let Ok(webview) = entry.webview() else {
        return;
    };
    state.paste.borrow_mut().active = true;
    let _ = webview.evaluate_script(&paste_begin_script(&files));
    for (index, (_, _, chunks)) in files.iter().enumerate() {
        for chunk in chunks {
            let _ =
                webview.evaluate_script(&format!("__oxidezapPaste.chunk({index}, \"{chunk}\");"));
        }
    }
    let _ = webview.evaluate_script("__oxidezapPaste.commit();");
    // The WebView2 script queue executes in order; allow the next batch.
    state.paste.borrow_mut().active = false;
}

fn handle_command(command: GtkCommand, state: &mut WindowsState) -> bool {
    match command {
        GtkCommand::Create {
            account_id,
            parent_xid,
            composition_xid: _composition_xid,
            data_dir,
            cache_dir,
            url,
            html,
            show,
            scale,
            zoom,
            writing: _writing,
            proxy,
            appearance,
            media_actions,
            reduce_motion,
        } => {
            if let Some(previous) = state.entries.remove(&account_id) {
                drop(previous);
            }
            let pending = state.pending_bounds.remove(&account_id);
            match create_entry(
                state,
                &account_id,
                parent_xid,
                &data_dir,
                &cache_dir,
                &url,
                html.as_deref(),
                show,
                scale,
                zoom,
                pending,
                &proxy,
                &appearance,
                media_actions,
                reduce_motion,
            ) {
                Ok(mut entry) => {
                    entry.visible = show;
                    if let Some((width, height)) = pending {
                        entry.apply_bounds(width, height);
                    }
                    let xid = entry.xid;
                    state.entries.insert(account_id.clone(), entry);
                    state.proxy = proxy;
                    state.appearance = appearance;
                    state.media_actions = media_actions;
                    state.reduce_motion = reduce_motion;
                    let _ = state.events.send(GtkEvent::Ready { account_id, xid });
                }
                Err(error) => {
                    warn!(%error, "could not create a WebView2 view");
                    let _ = state.events.send(GtkEvent::Error {
                        account_id,
                        message: error.to_string(),
                    });
                }
            }
        }
        GtkCommand::Show { account_id } => {
            if let Some(entry) = state.entries.get_mut(&account_id) {
                entry.set_visible(true);
            }
        }
        GtkCommand::Hide { account_id } => {
            if let Some(entry) = state.entries.get_mut(&account_id) {
                entry.set_content_focus(false);
                entry.set_visible(false);
            }
        }
        GtkCommand::SetContentFocus {
            account_id,
            focused,
        } => {
            if let Some(entry) = state.entries.get_mut(&account_id) {
                entry.set_content_focus(focused);
            }
        }
        GtkCommand::SetEmbeddedBounds {
            account_id,
            width,
            height,
        } => match state.entries.get_mut(&account_id) {
            Some(entry) => entry.apply_bounds(width, height),
            None => {
                state.pending_bounds.insert(account_id, (width, height));
            }
        },
        GtkCommand::SetZoom { account_id, zoom } => {
            if let Some(entry) = state.entries.get_mut(&account_id) {
                entry.zoom = zoom;
                if let Ok(webview) = entry.webview() {
                    let _ = webview.zoom(zoom);
                }
            }
        }
        GtkCommand::SetWriting { .. } => {
            debug!("spell checking preferences are not applied to WebView2");
        }
        GtkCommand::SetProxy { proxy } => {
            state.proxy = proxy;
            debug!("proxy changes apply to accounts reopened on Windows");
        }
        GtkCommand::SetAppearance { appearance } => {
            state.appearance = appearance;
            apply_style_to_all(state);
        }
        GtkCommand::SetPerformance {
            battery_saver,
            cadence,
        } => {
            let saver_changed = state.battery_saver != battery_saver;
            let poll_changed = state.cadence.connection_report != cadence.connection_report;
            state.battery_saver = battery_saver;
            state.cadence = cadence;
            if saver_changed {
                apply_style_to_all(state);
            }
            if poll_changed {
                let script = connection_poll_script(cadence.connection_report);
                for entry in state.entries.values() {
                    if let Ok(webview) = entry.webview() {
                        let _ = webview.evaluate_script(&script);
                    }
                }
            }
        }
        GtkCommand::SetAccessibility { reduce_motion } => {
            if state.reduce_motion == reduce_motion {
                return false;
            }
            state.reduce_motion = reduce_motion;
            apply_style_to_all(state);
        }
        GtkCommand::SetMediaActions { enabled } => {
            state.media_actions = enabled;
            debug!("in-page media actions are not injected on Windows");
        }
        GtkCommand::SetDownloadLayout(layout) => {
            *state.download_layout.borrow_mut() = layout;
        }
        GtkCommand::CancelDownload { id } => {
            let mut finished = false;
            for entry in state.entries.values() {
                let pending = entry.pending_downloads.borrow_mut().remove(&id);
                if let Some(pending) = pending {
                    entry.downloads.set(entry.downloads.get().saturating_sub(1));
                    discard_empty_reservation(&pending.path);
                    let _ = state.events.send(GtkEvent::DownloadFinished {
                        id: pending.id,
                        success: false,
                        cancelled: true,
                    });
                    finished = true;
                    break;
                }
            }
            if !finished {
                debug!(%id, "download is not tracked by WebView2");
            }
        }
        GtkCommand::RetryDownload { id, .. } => {
            let _ = state.events.send(GtkEvent::DownloadRetryFailed {
                id,
                message: "Retrying downloads is not supported on Windows yet; open that account and start the download again."
                    .to_string(),
            });
        }
        GtkCommand::SetScale { account_id, scale } => {
            if let Some(entry) = state.entries.get_mut(&account_id)
                && (entry.scale - scale).abs() > f32::EPSILON
            {
                entry.scale = scale;
                let (width, height) = (entry.width, entry.height);
                entry.apply_bounds(width, height);
            }
        }
        GtkCommand::LoadUrl { account_id, url } => {
            if let Some(entry) = state.entries.get(&account_id)
                && let Ok(webview) = entry.webview()
            {
                let _ = webview.load_url(&url);
            }
        }
        GtkCommand::Reload { account_id } => {
            if let Some(entry) = state.entries.get(&account_id) {
                if entry.downloads.get() > 0 {
                    warn!(%account_id, "skipped a reload while a download is active");
                    let _ = state.events.send(GtkEvent::ReloadBlocked { account_id });
                } else if let Ok(webview) = entry.webview() {
                    let _ = webview.reload();
                }
            }
        }
        GtkCommand::ClearStorage {
            account_id,
            operation,
            paths,
        } => {
            if let Some(entry) = state.entries.remove(&account_id) {
                drop(entry);
            }
            let events = state.events.clone();
            let worker_account = account_id.clone();
            let spawned = std::thread::Builder::new()
                .name("oxidezap-storage".to_string())
                .spawn(move || {
                    std::thread::sleep(Duration::from_millis(600));
                    let result = storage::perform(&paths, &worker_account, operation)
                        .map(|outcome| outcome.freed_bytes)
                        .map_err(|error| error.to_string());
                    let _ = events.send(GtkEvent::StorageFinished {
                        account_id: worker_account,
                        operation,
                        result,
                    });
                });
            if let Err(error) = spawned {
                warn!(%error, "could not start the storage worker");
                let _ = state.events.send(GtkEvent::StorageFinished {
                    account_id,
                    operation,
                    result: Err(error.to_string()),
                });
            }
        }
        GtkCommand::Suspend { account_id } => {
            let active = state
                .entries
                .get(&account_id)
                .map(|entry| entry.downloads.get())
                .unwrap_or(0);
            if active > 0 {
                let _ = state.events.send(GtkEvent::SuspendRefused {
                    account_id,
                    reason: SuspendRefusal::DownloadActive,
                });
                return false;
            }
            if let Some(entry) = state.entries.remove(&account_id) {
                drop(entry);
            }
            info!(%account_id, "suspended the WebView2 view");
            let _ = state.events.send(GtkEvent::Suspended { account_id });
        }
        GtkCommand::PastePaths { account_id, paths } => {
            queue_share_paths(
                &account_id,
                &paths,
                &state.paste,
                &state.events,
                state.entries.contains_key(&account_id),
            );
        }
        GtkCommand::SetAlwaysOnTop { .. } => {}
        GtkCommand::StickerConverted {
            account_id,
            id,
            result,
        } => {
            state
                .sticker_conversions
                .set(state.sticker_conversions.get().saturating_sub(1));
            let Some(entry) = state.entries.get(&account_id) else {
                return false;
            };
            let (media, error) = match result {
                Ok(media) => {
                    info!(account_id = %account_id, id = %id, "sound sticker media converted");
                    (media, None)
                }
                Err(error) => {
                    warn!(account_id = %account_id, id = %id, %error, "sound sticker conversion failed");
                    (sound_stickers::ConvertedMedia::default(), Some(error))
                }
            };
            if let Ok(webview) = entry.webview() {
                let script = sound_stickers::delivery_script(&id, &media, error.as_deref());
                let _ = webview.evaluate_script(&script);
            }
        }
        GtkCommand::StickerError {
            account_id,
            id,
            message,
        } => {
            let Some(entry) = state.entries.get(&account_id) else {
                return false;
            };
            let error_media = sound_stickers::ConvertedMedia::default();
            let script = sound_stickers::delivery_script(&id, &error_media, Some(&message));
            if let Ok(webview) = entry.webview() {
                let _ = webview.evaluate_script(&script);
            }
        }
        GtkCommand::RefreshPage { account_id } => {
            let Some(entry) = state.entries.get(&account_id) else {
                return false;
            };
            let Ok(webview) = entry.webview() else {
                return false;
            };
            let css = css_for(
                &state.appearance,
                reduce_motion_active(state.battery_saver, state.reduce_motion),
            );
            let _ = webview.evaluate_script(&style_update_script(&css));
            let _ =
                webview.evaluate_script(&connection_poll_script(state.cadence.connection_report));
            let _ = webview.zoom(entry.zoom);
        }
        GtkCommand::Close { account_id } => {
            if let Some(entry) = state.entries.remove(&account_id) {
                drop(entry);
            }
        }
        GtkCommand::Quit => {
            state.entries.clear();
            state.pending_bounds.clear();
            return true;
        }
    }
    false
}

fn apply_style_to_all(state: &WindowsState) {
    let css = css_for(
        &state.appearance,
        reduce_motion_active(state.battery_saver, state.reduce_motion),
    );
    let script = style_update_script(&css);
    for entry in state.entries.values() {
        if let Ok(webview) = entry.webview() {
            let _ = webview.evaluate_script(&script);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn create_entry(
    state: &WindowsState,
    account_id: &str,
    parent_xid: Option<NativeWindow>,
    data_dir: &Path,
    cache_dir: &Path,
    url: &str,
    html: Option<&str>,
    show: bool,
    scale: f32,
    zoom: f64,
    pending: Option<(i32, i32)>,
    proxy: &ProxySettings,
    appearance: &AppearanceSettings,
    _media_actions: bool,
    reduce_motion: bool,
) -> Result<WebEntry> {
    paths::create_private_dir(data_dir)?;
    paths::create_private_dir(cache_dir)?;
    if let Some(account_dir) = data_dir.parent() {
        paths::create_private_dir(account_dir)?;
    }
    let parent_handle = parent_xid.ok_or_else(|| anyhow!("the account window is not ready"))?;
    let parent = as_hwnd(parent_handle);

    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let (width, height) = match pending {
        Some((width, height)) => (width.max(1), height.max(1)),
        None => {
            let mut rect = RECT::default();
            // SAFETY: parent is the live GPUI HWND.
            let ok = unsafe { GetClientRect(parent, &mut rect) };
            let titlebar = (TITLEBAR_HEIGHT * scale).round().max(0.0) as i32;
            if ok != 0 {
                (
                    (rect.right - rect.left).max(1),
                    (rect.bottom - rect.top - titlebar).max(1),
                )
            } else {
                (800, 600)
            }
        }
    };

    let class_name = ensure_content_class();
    let title = wide("");
    // SAFETY: standard child window creation on the UI thread.
    let hinstance = unsafe { GetModuleHandleW(std::ptr::null()) };
    let mut style = WS_CHILD | WS_CLIPCHILDREN | WS_CLIPSIBLINGS;
    if show {
        style |= WS_VISIBLE;
    }
    let titlebar = (TITLEBAR_HEIGHT * scale).round().max(0.0) as i32;
    // SAFETY: class_name and title are valid null-terminated UTF-16 strings.
    let container = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            title.as_ptr(),
            style,
            0,
            titlebar,
            width,
            height,
            parent,
            std::ptr::null_mut(),
            hinstance,
            std::ptr::null(),
        )
    };
    if container.is_null() {
        return Err(anyhow!("could not create the WebView2 container window"));
    }

    let current_url = Arc::new(Mutex::new(if html.is_some() {
        "about:blank".to_string()
    } else {
        url.to_string()
    }));
    let downloads = Rc::new(Cell::new(0u32));
    let pending_downloads: Rc<RefCell<HashMap<String, PendingDownload>>> =
        Rc::new(RefCell::new(HashMap::new()));
    let sticker_conversions = state.sticker_conversions.clone();
    let layout = state.download_layout.clone();
    let events = state.events.clone();
    let command_tx = state.command_tx.clone();

    let css = css_for(
        appearance,
        reduce_motion_active(state.battery_saver, reduce_motion),
    );
    let connection_script = CONNECTION_SCRIPT.replace(
        CONNECTION_POLL_PLACEHOLDER,
        &state
            .cadence
            .connection_report
            .as_millis()
            .max(1)
            .to_string(),
    );

    let shim = shim_script(ffmpeg_available());
    let mut context = WebContext::new(Some(data_dir.to_path_buf()));
    let mut builder = WebViewBuilder::new_with_web_context(&mut context)
        .with_initialization_script_for_main_only(&shim, true)
        .with_initialization_script_for_main_only(connection_script, true)
        .with_initialization_script_for_main_only(sound_stickers::INJECTED_SCRIPT, true)
        .with_initialization_script_for_main_only(style_setup_script(&css), true)
        .with_clipboard(true)
        .with_hotkeys_zoom(false)
        .with_autoplay(true)
        .with_visible(show)
        .with_focused(false)
        .with_background_color((11, 20, 26, 255));

    if let Some(config) = proxy_config(proxy) {
        builder = builder.with_proxy_config(config);
    } else if proxy.mode == ProxyMode::NoProxy {
        builder = builder.with_additional_browser_args("--no-proxy-server");
    }

    let ipc_account = account_id.to_string();
    let ipc_events = events.clone();
    let ipc_commands = command_tx.clone();
    let ipc_current_url = current_url.clone();
    let ipc_conversions = sticker_conversions.clone();
    let ipc_jobs = Rc::new(RefCell::new(sound_stickers::ConversionJobs::default()));
    builder = builder.with_ipc_handler(move |request: wry::http::Request<String>| {
        handle_ipc(
            &ipc_account,
            &request,
            &ipc_events,
            &ipc_commands,
            &ipc_current_url,
            &ipc_conversions,
            &ipc_jobs,
        );
    });

    let nav_account = account_id.to_string();
    let nav_events = events.clone();
    builder = builder.with_navigation_handler(move |uri: String| {
        handle_navigation(&nav_account, &uri, &nav_events)
    });

    let new_window_account = account_id.to_string();
    let new_window_events = events.clone();
    builder = builder.with_new_window_req_handler(move |uri: String, _features| {
        match links::new_window_action(&uri) {
            links::NewWindowAction::Ignore => {
                debug!(%uri, "canceled a new-window request");
            }
            links::NewWindowAction::LoadInView(url) => {
                let _ = new_window_events.send(GtkEvent::WhatsAppUrl {
                    account_id: new_window_account.clone(),
                    url,
                });
            }
            links::NewWindowAction::OpenExternal(url) => {
                let _ = new_window_events.send(GtkEvent::OpenExternal { url });
            }
        }
        NewWindowResponse::Deny
    });

    let permission_url = current_url.clone();
    builder = builder.with_permission_handler(move |kind: PermissionKind| {
        let trusted = permission_url
            .lock()
            .map(|url| trusted_whatsapp_page(url.as_str()))
            .unwrap_or(false);
        if !trusted {
            return PermissionResponse::Deny;
        }
        match kind {
            PermissionKind::Microphone
            | PermissionKind::Camera
            | PermissionKind::Notifications
            | PermissionKind::ClipboardRead
            | PermissionKind::AutomaticDownloads
            | PermissionKind::Autoplay => PermissionResponse::Allow,
            _ => PermissionResponse::Deny,
        }
    });

    let download_account = account_id.to_string();
    let download_events = events.clone();
    let download_layout = layout.clone();
    let download_pending = pending_downloads.clone();
    let download_count = downloads.clone();
    builder = builder.with_download_started_handler(move |uri, path: &mut PathBuf| {
        let suggested = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "download".to_string());
        let destination =
            match download_layout
                .borrow()
                .reserve(&download_account, &suggested, SystemTime::now())
            {
                Ok(path) => path,
                Err(error) => {
                    warn!(%error, %suggested, "could not reserve a download destination");
                    let _ = download_events.send(GtkEvent::DownloadRejected {
                        account_id: download_account.clone(),
                        filename: sanitize_filename(&suggested),
                        reason: error.to_string(),
                    });
                    return false;
                }
            };
        let id = Uuid::new_v4().to_string();
        let filename = destination
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| sanitize_filename(&suggested));
        *path = destination.clone();
        download_pending.borrow_mut().insert(
            id.clone(),
            PendingDownload {
                id: id.clone(),
                path: destination.clone(),
                uri: uri.clone(),
            },
        );
        download_count.set(download_count.get().saturating_add(1));
        let _ = download_events.send(GtkEvent::DownloadStarted {
            id,
            account_id: download_account.clone(),
            filename,
            path: destination,
            source_url: Some(uri),
            total_bytes: None,
        });
        true
    });
    let completed_pending = pending_downloads.clone();
    let completed_events = events.clone();
    let completed_count = downloads.clone();
    builder = builder.with_download_completed_handler(move |uri, path, success| {
        let mut map = completed_pending.borrow_mut();
        let path_match = path.as_ref().and_then(|target| {
            map.values()
                .find(|pending| pending.path == *target)
                .map(|pending| pending.id.clone())
        });
        let id = path_match.or_else(|| {
            map.values()
                .find(|pending| pending.uri == uri)
                .map(|pending| pending.id.clone())
        });
        let Some(id) = id else {
            debug!(%uri, "completed an untracked download");
            return;
        };
        if let Some(pending) = map.remove(&id) {
            completed_count.set(completed_count.get().saturating_sub(1));
            if !success {
                discard_empty_reservation(&pending.path);
            }
        }
        drop(map);
        let _ = completed_events.send(GtkEvent::DownloadFinished {
            id,
            success,
            cancelled: false,
        });
    });

    let title_account = account_id.to_string();
    let title_events = events.clone();
    builder = builder.with_document_title_changed_handler(move |title: String| {
        let unread = parse_unread(&title);
        let _ = title_events.send(GtkEvent::Title {
            account_id: title_account.clone(),
            title,
            unread,
        });
    });

    let load_account = account_id.to_string();
    let load_events = events.clone();
    let load_commands = command_tx.clone();
    let load_url = current_url.clone();
    builder =
        builder.with_on_page_load_handler(move |event: PageLoadEvent, uri: String| match event {
            PageLoadEvent::Started => {
                if let Ok(mut current) = load_url.lock() {
                    *current = uri;
                }
                let _ = load_events.send(GtkEvent::LoadState {
                    account_id: load_account.clone(),
                    state: LoadState::Started,
                });
            }
            PageLoadEvent::Finished => {
                if let Ok(mut current) = load_url.lock() {
                    *current = uri;
                }
                let _ = load_events.send(GtkEvent::LoadState {
                    account_id: load_account.clone(),
                    state: LoadState::Finished,
                });
                let _ = load_commands.send(GtkCommand::RefreshPage {
                    account_id: load_account.clone(),
                });
            }
        });

    let drop_account = account_id.to_string();
    let drop_commands = command_tx.clone();
    builder = builder.with_drag_drop_handler(move |event: DragDropEvent| {
        if let DragDropEvent::Drop { paths, .. } = event {
            let _ = drop_commands.send(GtkCommand::PastePaths {
                account_id: drop_account.clone(),
                paths,
            });
        }
        true
    });

    if let Some(html) = html {
        builder = builder.with_html(html.to_string());
    } else {
        builder = builder.with_url(url.to_string());
    }

    let raw_parent = RawHwnd(container);
    let webview = match builder.build_as_child(&raw_parent) {
        Ok(webview) => webview,
        Err(error) => {
            // SAFETY: container was created above and is not owned elsewhere yet.
            unsafe {
                DestroyWindow(container);
            }
            return Err(anyhow!("could not build the WebView2 view: {error}"));
        }
    };
    drop(context);
    let _ = webview.zoom(zoom);
    if !show {
        let _ = webview.set_visible(false);
        // SAFETY: hiding the freshly created container window.
        unsafe {
            ShowWindow(container, SW_HIDE);
        }
    }

    let mut entry = WebEntry {
        webview: Some(webview),
        container,
        parent,
        xid: from_hwnd(container),
        visible: show,
        scale,
        zoom,
        width,
        height,
        downloads,
        pending_downloads,
    };
    entry.apply_bounds(width, height);
    Ok(entry)
}

fn handle_navigation(account_id: &str, uri: &str, events: &Sender<GtkEvent>) -> bool {
    if links::is_internal_url(uri) {
        debug!(%uri, "allowed an internal WhatsApp navigation");
        return true;
    }
    match links::classify(uri) {
        LinkAction::Allow => true,
        LinkAction::External(url) => {
            let _ = events.send(GtkEvent::OpenExternal { url });
            false
        }
        LinkAction::WhatsApp(url) => {
            let _ = events.send(GtkEvent::WhatsAppUrl {
                account_id: account_id.to_string(),
                url,
            });
            false
        }
        LinkAction::Ignore => {
            debug!(%uri, "ignored a disallowed navigation scheme");
            false
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_ipc(
    account_id: &str,
    request: &wry::http::Request<String>,
    events: &Sender<GtkEvent>,
    commands: &Sender<GtkCommand>,
    current_url: &Arc<Mutex<String>>,
    conversions: &Rc<Cell<u32>>,
    jobs: &Rc<RefCell<sound_stickers::ConversionJobs>>,
) {
    let source = request.uri().to_string();
    let current = current_url
        .lock()
        .map(|url| url.clone())
        .unwrap_or_default();
    if !trusted_whatsapp_page(&source) || !trusted_whatsapp_page(&current) {
        debug!(account_id, "ignored a message from an untrusted page");
        return;
    }
    let Ok(payload) = serde_json::from_str::<serde_json::Value>(request.body()) else {
        debug!(account_id, "ignored a malformed IPC envelope");
        return;
    };
    let Some(handler) = payload.get("handler").and_then(serde_json::Value::as_str) else {
        return;
    };
    let message = match payload.get("message") {
        Some(serde_json::Value::String(message)) => message.clone(),
        Some(other) => other.to_string(),
        None => return,
    };
    match handler {
        "oxidezapConnection" => {
            let Some(report) = parse_connection_report(&message) else {
                debug!(account_id, %message, "ignored an unknown connection report");
                return;
            };
            let _ = events.send(GtkEvent::ConnectionState {
                account_id: account_id.to_string(),
                report,
            });
        }
        "oxidezapNotification" => {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&message)
                && let (Some(title), Some(body)) = (
                    value.get("title").and_then(serde_json::Value::as_str),
                    value.get("body").and_then(serde_json::Value::as_str),
                )
            {
                let _ = events.send(GtkEvent::Notification {
                    account_id: account_id.to_string(),
                    title: title.to_string(),
                    body: body.to_string(),
                });
            }
        }
        handler if handler == MESSAGE_HANDLER => {
            let Some(event) = sound_stickers::parse_message(&message) else {
                return;
            };
            match event {
                sound_stickers::PageMessage::Report(report) => match report.level.as_str() {
                    "error" => warn!(
                        account_id,
                        event = %report.event,
                        message = ?report.message,
                        detail = %message,
                        "sound sticker operation failed"
                    ),
                    "warn" => warn!(
                        account_id,
                        event = %report.event,
                        detail = %message,
                        "sound sticker warning"
                    ),
                    _ => info!(
                        account_id,
                        event = %report.event,
                        detail = %message,
                        "sound sticker progress"
                    ),
                },
                sound_stickers::PageMessage::ConvertBegin {
                    id,
                    visual_name,
                    visual_mime,
                    audio_name,
                    audio_mime,
                    seconds,
                    pack,
                    author,
                    edit,
                } => {
                    let accepted = jobs.borrow_mut().begin(sound_stickers::ConversionJobInput {
                        id: id.clone(),
                        visual_name,
                        visual_mime,
                        audio_name,
                        audio_mime,
                        seconds,
                        pack,
                        author,
                        edit,
                    });
                    if accepted {
                        info!(account_id, id = %id, "sound sticker conversion started");
                    } else {
                        warn!(account_id, id = %id, "rejected a sound sticker conversion");
                        let _ = commands.send(GtkCommand::StickerError {
                            account_id: account_id.to_string(),
                            id,
                            message: "Too many pending sound sticker conversions. Wait for one to finish and try again."
                                .to_string(),
                        });
                    }
                }
                sound_stickers::PageMessage::ConvertChunk { id, field, data } => {
                    let mut pending = jobs.borrow_mut();
                    let failed =
                        pending.is_pending(&id) && pending.add_chunk(&id, &field, &data).is_none();
                    if failed {
                        let _ = pending.finish(&id);
                    }
                    drop(pending);
                    if failed {
                        warn!(
                            account_id,
                            id = %id,
                            field = %field,
                            "invalid sound sticker conversion chunk"
                        );
                        let _ = commands.send(GtkCommand::StickerError {
                            account_id: account_id.to_string(),
                            id,
                            message:
                                "Could not receive the media file (it may be larger than 128 MB)."
                                    .to_string(),
                        });
                    }
                }
                sound_stickers::PageMessage::ConvertEnd { id } => {
                    let Some(job) = jobs.borrow_mut().finish(&id) else {
                        return;
                    };
                    if conversions.get() >= MAX_CONCURRENT_STICKER_CONVERSIONS {
                        warn!(account_id, id = %id, "sound sticker conversion limit reached");
                        sound_stickers::cleanup(&id);
                        let _ = commands.send(GtkCommand::StickerError {
                            account_id: account_id.to_string(),
                            id,
                            message: "Too many sound sticker conversions are already running. Wait for one to finish and try again."
                                .to_string(),
                        });
                        return;
                    }
                    conversions.set(conversions.get().saturating_add(1));
                    let worker_commands = commands.clone();
                    let worker_account = account_id.to_string();
                    let worker_id = id.clone();
                    let spawned = std::thread::Builder::new()
                        .name("oxidezap-sticker".into())
                        .spawn(move || {
                            let result =
                                sound_stickers::convert(&job).map_err(|error| error.to_string());
                            sound_stickers::cleanup(&job.id);
                            let _ = worker_commands.send(GtkCommand::StickerConverted {
                                account_id: worker_account,
                                id: worker_id,
                                result,
                            });
                        });
                    if let Err(error) = spawned {
                        conversions.set(conversions.get().saturating_sub(1));
                        warn!(account_id, id = %id, %error, "could not start the sound sticker worker");
                        let _ = commands.send(GtkCommand::StickerError {
                            account_id: account_id.to_string(),
                            id,
                            message: "Could not start the sound sticker conversion.".to_string(),
                        });
                    }
                }
            }
        }
        other => debug!(
            account_id,
            handler = other,
            "ignored an unknown IPC handler"
        ),
    }
}
