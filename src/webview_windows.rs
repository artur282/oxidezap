//! Windows webview backend: WhatsApp Web in WebView2.
//!
//! The Linux backend (`src/webview.rs`) embeds WebKitGTK in a GTK window and
//! reparents it into the GPUI window through X11. WebKitGTK has no Windows
//! target, so on Windows the same seam is implemented with WebView2 through
//! `wry`: every account gets one WebView2 view created as a Win32 child of its
//! GPUI window, with its own user data folder.
//!
//! # Threading
//!
//! WebView2 objects must be created and used on a single thread that pumps
//! Win32 messages. This backend owns one dedicated "OxideZap WebView2" thread
//! with its own message loop, mirroring the Linux GTK thread: commands arrive
//! through a channel, every WebView2 call happens on that thread, and GPUI is
//! never re-entered while WebView2 pumps messages. The views are hosted as
//! child windows of the GPUI account windows, whose HWNDs the shared code
//! captures in `finish_open_account`.
//!
//! See docs/windows-port.md for the staged port plan and what is still a
//! stub (downloads layout, notification forwarding, proxy, storage clearing
//! parity, tray/hotkeys).

use std::cell::RefCell;
use std::collections::HashMap;
use std::num::NonZeroIsize;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use anyhow::Result;
use crossbeam_channel::{Receiver, Sender, TryRecvError, unbounded};
use raw_window_handle::{
    HandleError, HasWindowHandle, RawWindowHandle, Win32WindowHandle, WindowHandle as RawHandle,
};
use tracing::{info, warn};
use wry::{
    NewWindowResponse, PermissionKind, PermissionResponse, ProxyConfig, ProxyEndpoint, WebContext,
    WebView, WebViewBuilder, WebViewBuilderExtWindows, WebViewExtWindows,
};

use crate::app::downloads::DownloadLayout;
use crate::paths::Paths;
use crate::settings::performance::PerformanceCadence;
use crate::settings::storage::StorageOperation;
use crate::settings::{
    AppearanceSettings, ProxyMode, ProxyProtocol, ProxySettings, ThemeMode, WritingSettings,
};
use crate::sound_stickers::{self, ConversionJobs, MESSAGE_HANDLER};

pub const TITLEBAR_HEIGHT: f32 = 42.0;
pub const OVERLAY_MARGIN: f32 = 4.0;
pub const WHATSAPP_URL: &str = "https://web.whatsapp.com/";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadState {
    Started,
    Redirected,
    Committed,
    Finished,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionState {
    Online,
    Offline,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConnectionReport {
    pub state: ConnectionState,
    pub login_page: bool,
    pub webrtc_available: Option<bool>,
    pub shared_array_buffer: Option<bool>,
}

#[derive(Clone, Debug)]
pub enum GtkEvent {
    Ready {
        account_id: String,
        xid: u32,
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
    CloseRequested {
        account_id: String,
    },
    CaptureState {
        account_id: String,
        active: bool,
    },
    Suspended {
        account_id: String,
    },
    SuspendRefused {
        account_id: String,
        reason: SuspendRefusal,
    },
    CompositionUnavailable {
        account_id: String,
    },
    Error {
        account_id: String,
        message: String,
    },
    StorageFinished {
        account_id: String,
        operation: StorageOperation,
        result: Result<u64, String>,
    },
    MediaFailed {
        account_id: String,
        message: String,
    },
    MediaCopied {
        account_id: String,
    },
    ShareAttached {
        account_id: String,
        count: usize,
    },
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
        parent_xid: Option<usize>,
        composition_xid: Option<u32>,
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
        media_actions: bool,
        reduce_motion: bool,
    },
    Show {
        account_id: String,
    },
    Hide {
        account_id: String,
    },
    SetContentFocus {
        account_id: String,
        focused: bool,
    },
    SetEmbeddedBounds {
        account_id: String,
        width: i32,
        height: i32,
        scale: f32,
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
    SetTheme {
        account_id: String,
        theme: ThemeMode,
    },
    SetAppearance {
        appearance: AppearanceSettings,
    },
    SetMediaActions {
        enabled: bool,
    },
    SetPerformance {
        battery_saver: bool,
        cadence: PerformanceCadence,
    },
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
    ClearStorage {
        account_id: String,
        operation: StorageOperation,
        paths: Paths,
    },
    Suspend {
        account_id: String,
    },
    PastePaths {
        account_id: String,
        paths: Vec<PathBuf>,
    },
    SetAlwaysOnTop {
        account_id: String,
        enabled: bool,
    },
    Close {
        account_id: String,
    },
    Quit,
}

#[derive(Clone)]
pub struct GtkHandle {
    tx: Sender<GtkCommand>,
}

impl GtkHandle {
    pub fn send(&self, command: GtkCommand) {
        let _ = self.tx.send(command);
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
    pub fn set_content_focus(&self, account_id: &str, focused: bool) {
        self.send(GtkCommand::SetContentFocus {
            account_id: account_id.to_string(),
            focused,
        });
    }
    pub fn set_embedded_bounds(&self, account_id: &str, width: i32, height: i32, scale: f32) {
        self.send(GtkCommand::SetEmbeddedBounds {
            account_id: account_id.to_string(),
            width,
            height,
            scale,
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
    pub fn set_theme(&self, account_id: &str, theme: ThemeMode) {
        self.send(GtkCommand::SetTheme {
            account_id: account_id.to_string(),
            theme,
        });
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

/// A WebView2 view hosted as a Win32 child of one GPUI account window.
struct Entry {
    webview: WebView,
    parent: usize,
    bounds: (i32, i32),
    scale: f32,
    visible: bool,
    zoom: f64,
    spec: CreateSpec,
}

/// Everything needed to (re)create one account view. A proxy change recreates
/// the WebView2 environment, so the spec is kept for the lifetime of the view.
#[derive(Clone)]
struct CreateSpec {
    account_id: String,
    parent: Option<usize>,
    data_dir: PathBuf,
    url: String,
    html: Option<String>,
    show: bool,
    zoom: f64,
}

struct StickerDelivery {
    account_id: String,
    script: String,
}

struct State {
    commands: Receiver<GtkCommand>,
    events: Sender<GtkEvent>,
    entries: HashMap<String, Entry>,
    pending: HashMap<String, CreateSpec>,
    bounds: HashMap<String, (i32, i32)>,
    proxy: ProxySettings,
    download_layout: DownloadLayout,
    scales: HashMap<String, f32>,
    themes: HashMap<String, ThemeMode>,
    sticker_tx: Sender<StickerDelivery>,
    sticker_rx: Receiver<StickerDelivery>,
    quit: bool,
}

/// Starts the dedicated WebView2 thread and returns the command handle.
/// WebView2 itself is created lazily when the first `Create` arrives.
pub fn spawn(events: Sender<GtkEvent>, downloads_dir: PathBuf) -> Result<GtkHandle> {
    let (tx, rx) = unbounded();
    let (sticker_tx, sticker_rx) = unbounded();
    std::thread::Builder::new()
        .name("oxidezap-webview2".to_string())
        .spawn(move || {
            use windows_sys::Win32::UI::WindowsAndMessaging::{
                DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
            };

            let mut state = State {
                commands: rx,
                events,
                entries: HashMap::new(),
                pending: HashMap::new(),
                bounds: HashMap::new(),
                proxy: ProxySettings::default(),
                download_layout: DownloadLayout::new(downloads_dir),
                scales: HashMap::new(),
                themes: HashMap::new(),
                sticker_tx,
                sticker_rx,
                quit: false,
            };
            let mut message = MSG::default();
            loop {
                loop {
                    match state.commands.try_recv() {
                        Ok(command) => state.handle(command),
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => return,
                    }
                }
                while let Ok(delivery) = state.sticker_rx.try_recv() {
                    if let Some(entry) = state.entries.get(&delivery.account_id) {
                        let _ = entry.webview.evaluate_script(&delivery.script);
                    }
                }
                if state.quit {
                    return;
                }
                // WebView2 event and async-completion callbacks are Win32
                // messages on this thread; dispatch them without blocking so
                // queued commands are picked up on the next tick.
                while unsafe { PeekMessageW(&mut message, std::ptr::null_mut(), 0, 0, PM_REMOVE) }
                    != 0
                {
                    unsafe {
                        TranslateMessage(&message);
                        DispatchMessageW(&message);
                    }
                }
                std::thread::sleep(Duration::from_millis(4));
            }
        })
        .map_err(|error| anyhow::anyhow!("could not start the WebView2 thread: {error}"))?;
    Ok(GtkHandle { tx })
}

impl State {
    fn handle(&mut self, command: GtkCommand) {
        match command {
            GtkCommand::Create {
                account_id,
                parent_xid,
                data_dir,
                url,
                html,
                show,
                zoom,
                proxy,
                ..
            } => {
                self.proxy = proxy;
                self.entries.remove(&account_id);
                let spec = CreateSpec {
                    account_id: account_id.clone(),
                    parent: parent_xid,
                    data_dir,
                    url,
                    html,
                    show,
                    zoom,
                };
                if spec.parent.is_none() {
                    self.pending.insert(account_id, spec);
                    return;
                }
                self.create(spec);
            }
            GtkCommand::Show { account_id } => {
                if let Some(pending) = self.pending.get_mut(&account_id) {
                    pending.show = true;
                }
                if let Some(entry) = self.entries.get_mut(&account_id) {
                    entry.visible = true;
                    entry.spec.show = true;
                    let _ = entry.webview.set_visible(true);
                }
            }
            GtkCommand::Hide { account_id } => {
                if let Some(pending) = self.pending.get_mut(&account_id) {
                    pending.show = false;
                }
                if let Some(entry) = self.entries.get_mut(&account_id) {
                    entry.visible = false;
                    entry.spec.show = false;
                    let _ = entry.webview.set_visible(false);
                }
            }
            GtkCommand::SetContentFocus {
                account_id,
                focused,
            } => {
                if focused {
                    if let Some(entry) = self.entries.get(&account_id) {
                        unsafe {
                            windows_sys::Win32::UI::Input::KeyboardAndMouse::SetFocus(
                                entry.webview.hwnd().0,
                            );
                        }
                    }
                }
            }
            GtkCommand::SetEmbeddedBounds {
                account_id,
                width,
                height,
                scale,
            } => {
                let width = width.max(1);
                let height = height.max(1);
                self.bounds.insert(account_id.clone(), (width, height));
                self.scales.insert(account_id.clone(), scale);
                if let Some(entry) = self.entries.get_mut(&account_id) {
                    entry.bounds = (width, height);
                    entry.scale = scale;
                    apply_bounds(entry);
                }
                // A pending view picks the size and scale up from the shared
                // maps when it is finally created.
            }
            GtkCommand::SetZoom { account_id, zoom } => {
                if let Some(pending) = self.pending.get_mut(&account_id) {
                    pending.zoom = zoom;
                }
                if let Some(entry) = self.entries.get_mut(&account_id) {
                    entry.zoom = zoom;
                    entry.spec.zoom = zoom;
                    let _ = entry.webview.zoom(zoom);
                }
            }
            GtkCommand::LoadUrl { account_id, url } => {
                if let Some(entry) = self.entries.get_mut(&account_id) {
                    entry.spec.url = url.clone();
                    let _ = entry.webview.load_url(&url);
                }
                if let Some(pending) = self.pending.get_mut(&account_id) {
                    pending.url = url;
                }
            }
            GtkCommand::Reload { account_id } => {
                if let Some(entry) = self.entries.get(&account_id) {
                    let _ = entry.webview.reload();
                }
            }
            GtkCommand::ClearStorage {
                account_id,
                operation,
                ..
            } => {
                let result = match self.entries.get(&account_id) {
                    Some(entry) => entry
                        .webview
                        .clear_all_browsing_data()
                        .map(|()| 0u64)
                        .map_err(|error| error.to_string()),
                    None => Ok(0u64),
                };
                let _ = self.events.send(GtkEvent::StorageFinished {
                    account_id,
                    operation,
                    result,
                });
            }
            GtkCommand::Suspend { account_id } => {
                self.entries.remove(&account_id);
                self.pending.remove(&account_id);
                let _ = self.events.send(GtkEvent::Suspended { account_id });
            }
            GtkCommand::PastePaths { account_id, .. } => {
                let _ = self.events.send(GtkEvent::ShareRejected {
                    account_id,
                    message: "Pasting files into WhatsApp Web is not implemented on Windows yet."
                        .to_string(),
                });
            }
            GtkCommand::SetAlwaysOnTop {
                account_id,
                enabled,
            } => {
                if let Some(entry) = self.entries.get(&account_id) {
                    set_topmost(entry.parent, enabled);
                }
            }
            GtkCommand::Close { account_id } => {
                self.entries.remove(&account_id);
                self.pending.remove(&account_id);
                self.bounds.remove(&account_id);
                self.scales.remove(&account_id);
            }
            GtkCommand::Quit => {
                self.entries.clear();
                self.pending.clear();
                self.quit = true;
            }
            GtkCommand::SetTheme { account_id, theme } => {
                self.themes.insert(account_id.clone(), theme);
                if let Some(entry) = self.entries.get(&account_id) {
                    let _ = entry.webview.set_theme(theme_to_wry(theme));
                }
            }
            GtkCommand::SetProxy { proxy } => {
                if self.proxy == proxy {
                    return;
                }
                self.proxy = proxy;
                // WebView2 reads the proxy when its environment is created, so
                // existing views are recreated with the new configuration.
                self.recreate_views();
            }
            GtkCommand::SetDownloadLayout(layout) => {
                self.download_layout = layout;
                // The download handlers captured the previous layout.
                self.recreate_views();
            }
            GtkCommand::CancelDownload { id } => {
                tracing::warn!(%id, "cancelling a download is not implemented on Windows yet");
            }
            GtkCommand::RetryDownload { id, .. } => {
                let _ = self.events.send(GtkEvent::DownloadRetryFailed {
                    id,
                    message: "Retrying downloads is not implemented on Windows yet.".to_string(),
                });
            }
            GtkCommand::SetScale { .. }
            | GtkCommand::SetWriting { .. }
            | GtkCommand::SetAppearance { .. }
            | GtkCommand::SetMediaActions { .. }
            | GtkCommand::SetPerformance { .. }
            | GtkCommand::SetAccessibility { .. } => {
                // Accepted so the shared app code needs no platform branches;
                // these WebView2 equivalents are parity follow-ups.
            }
        }
    }

    fn recreate_views(&mut self) {
        let specs: Vec<CreateSpec> = self
            .entries
            .values()
            .map(|entry| entry.spec.clone())
            .collect();
        self.entries.clear();
        for spec in specs {
            self.create(spec);
        }
    }

    fn create(&mut self, spec: CreateSpec) {
        let account_id = spec.account_id.clone();
        let Some(parent) = spec.parent else {
            self.pending.insert(account_id, spec);
            return;
        };
        if let Err(error) = crate::paths::create_private_dir(&spec.data_dir) {
            let _ = self.events.send(GtkEvent::Error {
                account_id,
                message: format!("could not create the WebView2 profile: {error}"),
            });
            return;
        }

        let bounds = self.bounds.get(&account_id).copied().unwrap_or((800, 600));
        let scale = self.scales.get(&account_id).copied().unwrap_or(1.0);
        let window = RawHwnd(parent);
        let events = self.events.clone();
        let title_events = self.events.clone();
        let nav_events = self.events.clone();
        let popup_events = self.events.clone();
        let load_events = self.events.clone();
        let account_for_title = account_id.clone();
        let account_for_nav = account_id.clone();
        let account_for_popup = account_id.clone();
        let account_for_load = account_id.clone();
        let url = spec.url.clone();
        let html = spec.html.clone();
        let show = spec.show;

        let download_layout = self.download_layout.clone();
        let download_account = account_id.clone();
        let download_events = self.events.clone();
        let completed_events = self.events.clone();

        let sticker_jobs = Rc::new(RefCell::new(ConversionJobs::default()));
        let sticker_deliveries = self.sticker_tx.clone();
        let sticker_account = account_id.clone();
        let sticker_script = sticker_initialization_script();

        let mut context = WebContext::new(Some(spec.data_dir.clone()));
        let mut builder = WebViewBuilder::new_with_web_context(&mut context)
            .with_visible(show)
            .with_focused(show)
            .with_devtools(true)
            .with_background_color((11, 20, 26, 255))
            .with_permission_handler(|kind| match kind {
                PermissionKind::Microphone
                | PermissionKind::Camera
                | PermissionKind::DisplayCapture
                | PermissionKind::Notifications => PermissionResponse::Allow,
                _ => PermissionResponse::Deny,
            })
            .with_document_title_changed_handler(move |title| {
                let unread = crate::unread::parse_unread(&title);
                let _ = title_events.send(GtkEvent::Title {
                    account_id: account_for_title.clone(),
                    title,
                    unread,
                });
            })
            .with_navigation_handler(move |url| {
                navigate_policy(&nav_events, &account_for_nav, &url)
            })
            .with_new_window_req_handler(move |url, _features| {
                open_popup(&popup_events, &account_for_popup, &url);
                NewWindowResponse::Deny
            })
            .with_on_page_load_handler(move |event, _url| {
                let state = match event {
                    wry::PageLoadEvent::Started => LoadState::Started,
                    wry::PageLoadEvent::Finished => LoadState::Finished,
                };
                let _ = load_events.send(GtkEvent::LoadState {
                    account_id: account_for_load.clone(),
                    state,
                });
            })
            .with_download_started_handler(move |url, path| {
                let filename = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("download")
                    .to_string();
                match download_layout.reserve(
                    &download_account,
                    &filename,
                    std::time::SystemTime::now(),
                ) {
                    Ok(reserved) => {
                        *path = reserved.clone();
                        let _ = download_events.send(GtkEvent::DownloadStarted {
                            id: reserved.display().to_string(),
                            account_id: download_account.clone(),
                            filename,
                            path: reserved,
                            source_url: Some(url),
                            total_bytes: None,
                        });
                        true
                    }
                    Err(error) => {
                        let _ = download_events.send(GtkEvent::DownloadRejected {
                            account_id: download_account.clone(),
                            filename,
                            reason: error.to_string(),
                        });
                        false
                    }
                }
            })
            .with_download_completed_handler(move |_url, path, success| {
                if let Some(path) = path {
                    let _ = completed_events.send(GtkEvent::DownloadFinished {
                        id: path.display().to_string(),
                        success,
                        cancelled: false,
                    });
                }
            })
            .with_initialization_script(sticker_script)
            .with_ipc_handler(move |request: wry::http::Request<String>| {
                handle_sticker_message(
                    request.body(),
                    &sticker_account,
                    &sticker_jobs,
                    &sticker_deliveries,
                );
            });

        match self.proxy.mode {
            ProxyMode::NoProxy => {
                builder = builder.with_additional_browser_args("--no-proxy-server");
            }
            ProxyMode::Manual if self.proxy.manual.is_configured() => {
                if !self.proxy.manual.username.is_empty() {
                    tracing::warn!(
                        "proxy authentication is not supported by the Windows backend yet; \
                         using the proxy endpoint without credentials"
                    );
                }
                let endpoint = ProxyEndpoint {
                    host: self.proxy.manual.host.clone(),
                    port: self.proxy.manual.port.to_string(),
                };
                let config = match self.proxy.manual.protocol {
                    ProxyProtocol::Socks => ProxyConfig::Socks5(endpoint),
                    ProxyProtocol::Http | ProxyProtocol::Https => ProxyConfig::Http(endpoint),
                };
                builder = builder.with_proxy_config(config);
            }
            _ => {}
        }

        // Test hook for debug builds only: lets the maintainer drive the page
        // through CDP while reproducing sticker bugs. Release builds never
        // expose a remote debugging port.
        #[cfg(debug_assertions)]
        if std::env::var_os("OXIDEZAP_CDP").is_some() {
            builder = builder.with_additional_browser_args(
                "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection \
                 --autoplay-policy=no-user-gesture-required \
                 --remote-debugging-port=9222",
            );
        }

        if let Some(html) = html.as_deref() {
            builder = builder.with_html(html);
        } else {
            builder = builder.with_url(&url);
        }

        match builder.build_as_child(&window) {
            Ok(webview) => {
                let _ = webview.zoom(spec.zoom);
                let theme = self
                    .themes
                    .get(&account_id)
                    .copied()
                    .unwrap_or(ThemeMode::System);
                let _ = webview.set_theme(theme_to_wry(theme));
                apply_physical_bounds(&webview, parent, scale);
                install_notification_forwarding(&webview, account_id.clone(), self.events.clone());
                let entry = Entry {
                    webview,
                    parent,
                    bounds,
                    scale,
                    visible: show,
                    zoom: spec.zoom,
                    spec,
                };
                self.entries.insert(account_id.clone(), entry);
                let _ = events.send(GtkEvent::Ready { account_id, xid: 0 });
            }
            Err(error) => {
                tracing::warn!(%error, "could not create the WebView2 view");
                let _ = self.events.send(GtkEvent::Error {
                    account_id,
                    message: format!("WebView2 could not start: {error}"),
                });
            }
        }
    }
}

/// Bridges the WebKit-style message handler used by `sound_sticker_script.js`
/// to wry's `window.ipc` bridge, then installs the sticker script itself.
fn sticker_initialization_script() -> String {
    // WebView2 ships WebCodecs, so the sticker script can convert media in the
    // page (WebP + Opus) without ffmpeg. Only expose the WebKit-style bridge,
    // which routes conversion through the Rust/ffmpeg fallback, when WebCodecs
    // is unavailable.
    let shim = format!(
        r#"(function () {{
  if (typeof AudioEncoder !== 'undefined'
      && typeof VideoEncoder !== 'undefined'
      && typeof ImageDecoder !== 'undefined') {{
    return;
  }}
  window.webkit = window.webkit || {{}};
  window.webkit.messageHandlers = window.webkit.messageHandlers || {{}};
  if (!window.webkit.messageHandlers.{handler}) {{
    window.webkit.messageHandlers.{handler} = {{
      postMessage: function (message) {{
        if (window.ipc && window.ipc.postMessage) {{
          window.ipc.postMessage(String(message));
        }}
      }}
    }};
  }}
}})();
"#,
        handler = MESSAGE_HANDLER
    );
    format!(
        "{shim}\n{}\nsetTimeout(function () {{\n  try {{\n    if (!window.ipc || !window.ipc.postMessage) return;\n    var api = window.__oxidezapSoundSticker;\n    window.ipc.postMessage(JSON.stringify({{\n      kind: 'probe',\n      event: 'sticker-script-loaded',\n      webkit: !!window.webkit,\n      capabilities: api && api.capabilities ? api.capabilities() : null\n    }}));\n  }} catch (_error) {{}}\n}}, 2500);\n",
        sound_stickers::INJECTED_SCRIPT
    )
}

/// Handles sticker conversion messages from the page. Conversion (ffmpeg) runs
/// on a worker thread; the resulting delivery script is evaluated on the
/// WebView2 thread by the state loop.
fn handle_sticker_message(
    message: &str,
    account_id: &str,
    jobs: &Rc<RefCell<ConversionJobs>>,
    deliveries: &Sender<StickerDelivery>,
) {
    if message.contains("\"kind\":\"probe\"") {
        tracing::debug!(detail = %message, "sticker script probe");
        return;
    }
    let Some(event) = sound_stickers::parse_message(message) else {
        return;
    };
    match event {
        sound_stickers::PageMessage::Report(report) => match report.level.as_str() {
            "error" => warn!(
                account_id = %account_id,
                event = %report.event,
                message = ?report.message,
                detail = %message,
                "sound sticker operation failed"
            ),
            "warn" => warn!(
                account_id = %account_id,
                event = %report.event,
                detail = %message,
                "sound sticker warning"
            ),
            _ => info!(
                account_id = %account_id,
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
            });
            if accepted {
                info!(account_id = %account_id, id = %id, "sound sticker conversion started");
            } else {
                warn!(account_id = %account_id, id = %id, "rejected a sound sticker conversion");
            }
        }
        sound_stickers::PageMessage::ConvertChunk { id, field, data } => {
            if jobs.borrow_mut().add_chunk(&id, &field, &data).is_none() {
                warn!(
                    account_id = %account_id,
                    id = %id,
                    field = %field,
                    "invalid sound sticker conversion chunk"
                );
            }
        }
        sound_stickers::PageMessage::ConvertEnd { id } => {
            let Some(job) = jobs.borrow_mut().finish(&id) else {
                return;
            };
            let account_id = account_id.to_string();
            let deliveries = deliveries.clone();
            let spawned = std::thread::Builder::new()
                .name("oxidezap-sticker".into())
                .spawn(move || {
                    let empty = sound_stickers::ConvertedMedia {
                        webp_base64: String::new(),
                        ogg_base64: String::new(),
                        mime: String::new(),
                        seconds: 0.0,
                    };
                    let script = match sound_stickers::convert(&job) {
                        Ok(media) => {
                            info!(account_id = %account_id, id = %id, "sound sticker media converted");
                            sound_stickers::delivery_script(&id, &media, None)
                        }
                        Err(error) => {
                            warn!(account_id = %account_id, id = %id, %error,
                                "sound sticker conversion failed");
                            sound_stickers::delivery_script(&id, &empty, Some(&error.to_string()))
                        }
                    };
                    sound_stickers::cleanup(&id);
                    let _ = deliveries.send(StickerDelivery {
                        account_id,
                        script,
                    });
                });
            if let Err(error) = spawned {
                warn!(%error, "could not start the sticker conversion thread");
            }
        }
    }
}

/// Forwards WhatsApp Web notifications to the native notification pipeline.
///
/// WebView2 raises `NotificationReceived` for the page's Notification API calls
/// (including service-worker notifications); marking the event handled stops
/// the WebView2 UI and lets `notify.rs` show the Windows toast with the app's
/// privacy and Do Not Disturb rules. Older WebView2 runtimes without the
/// `ICoreWebView2_24` interface simply keep the page's default behavior.
fn install_notification_forwarding(
    webview: &WebView,
    account_id: String,
    events: Sender<GtkEvent>,
) {
    use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_24;
    use webview2_com::NotificationReceivedEventHandler;
    use windows::core::{Interface, PWSTR};
    use wry::WebViewExtWindows;

    let controller = webview.controller();
    let Ok(core) = (unsafe { controller.CoreWebView2() }) else {
        return;
    };
    let Ok(notifications) = core.cast::<ICoreWebView2_24>() else {
        return;
    };

    let handler = NotificationReceivedEventHandler::create(Box::new(move |_sender, args| {
        let Some(args) = args else {
            return Ok(());
        };
        let Ok(notification) = (unsafe { args.Notification() }) else {
            return Ok(());
        };
        let mut title = PWSTR::null();
        let mut body = PWSTR::null();
        unsafe {
            let _ = notification.Title(&mut title);
            let _ = notification.Body(&mut body);
        }
        let title = take_pwstr(title);
        let body = take_pwstr(body);
        if !title.is_empty() || !body.is_empty() {
            let _ = events.send(GtkEvent::Notification {
                account_id: account_id.clone(),
                title,
                body,
            });
        }
        // The host shows the toast; WebView2 must not draw its own UI.
        let _ = unsafe { args.SetHandled(true) };
        Ok(())
    }));

    let mut token = 0i64;
    let _ = unsafe { notifications.add_NotificationReceived(&handler, &mut token) };
}

/// Copies a WebView2 `PWSTR` and frees the COM allocation.
fn take_pwstr(value: windows::core::PWSTR) -> String {
    if value.is_null() {
        return String::new();
    }
    let text = unsafe { value.to_string() }.unwrap_or_default();
    unsafe {
        windows::Win32::System::Com::CoTaskMemFree(Some(value.0 as *const core::ffi::c_void));
    }
    text
}

/// Positions the WebView2 container with physical pixels. GPUI reports the
/// viewport in physical pixels and its scale factor; doing the conversion here
/// avoids wry's DPI-aware `set_bounds`, which used the wrong scale for the
/// titlebar offset on HiDPI displays.
fn apply_physical_bounds(webview: &WebView, parent: usize, scale: f32) {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::UI::WindowsAndMessaging::{SWP_NOACTIVATE, SWP_NOZORDER, SetWindowPos};
    use windows_sys::Win32::Foundation::RECT as SysRect;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetClientRect;

    let mut client = SysRect::default();
    let ok = unsafe { GetClientRect(parent as *mut core::ffi::c_void, &mut client) };
    if ok == 0 {
        return;
    }
    let client_width = (client.right - client.left).max(1);
    let client_height = (client.bottom - client.top).max(1);
    let margin = (OVERLAY_MARGIN * scale).round().max(1.0) as i32;
    let titlebar = (TITLEBAR_HEIGHT * scale).round().max(1.0) as i32;
    let width = (client_width - margin * 2).max(1);
    let height = (client_height - titlebar - margin).max(1);
    let controller = webview.controller();
    let result = unsafe {
        let bounds = controller.SetBounds(RECT {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        });
        let moved = SetWindowPos(
            webview.hwnd(),
            None,
            margin,
            titlebar,
            width,
            height,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
        (bounds, moved)
    };
    tracing::debug!(
        hwnd = webview.hwnd().0 as isize,
        parent,
        scale,
        client = %format!("{client_width}x{client_height}"),
        rect = %format!("{margin},{titlebar},{width},{height}"),
        bounds_ok = result.0.is_ok(),
        moved_ok = result.1.is_ok(),
        "windows webview physical bounds"
    );
}

fn apply_bounds(entry: &Entry) {
    apply_physical_bounds(&entry.webview, entry.parent, entry.scale);
}

fn theme_to_wry(theme: ThemeMode) -> wry::Theme {
    match theme {
        ThemeMode::Light => wry::Theme::Light,
        ThemeMode::Dark => wry::Theme::Dark,
        ThemeMode::System => wry::Theme::Auto,
    }
}

/// Routes a top-level navigation: WhatsApp stays in the view, everything the
/// desktop should handle is handed to the default browser and blocked here.
fn navigate_policy(events: &Sender<GtkEvent>, account_id: &str, url: &str) -> bool {
    use crate::links::{LinkAction, classify, is_internal_url};

    match classify(url) {
        LinkAction::Allow => true,
        LinkAction::WhatsApp(web) => {
            let _ = events.send(GtkEvent::WhatsAppUrl {
                account_id: account_id.to_string(),
                url: web,
            });
            false
        }
        LinkAction::External(external) => {
            if is_internal_url(url) {
                // WhatsApp utility pages must not open a browser tab; the view
                // stays where it is, matching the Linux new-window policy.
                false
            } else {
                let _ = events.send(GtkEvent::OpenExternal { url: external });
                false
            }
        }
        LinkAction::Ignore => false,
    }
}

/// Popups (links clicked inside a chat, WhatsApp flows) never become WebView2
/// windows: external URLs go to the browser and internal pages are ignored.
fn open_popup(events: &Sender<GtkEvent>, account_id: &str, url: &str) {
    use crate::links::{LinkAction, classify, is_internal_url};

    if is_internal_url(url) {
        return;
    }
    match classify(url) {
        LinkAction::Allow => {}
        LinkAction::WhatsApp(web) => {
            let _ = events.send(GtkEvent::WhatsAppUrl {
                account_id: account_id.to_string(),
                url: web,
            });
        }
        LinkAction::External(external) => {
            let _ = events.send(GtkEvent::OpenExternal { url: external });
        }
        LinkAction::Ignore => {}
    }
}

/// Small `HasWindowHandle` adapter so a raw HWND captured from GPUI can be
/// handed to wry without keeping a borrow of the GPUI window alive.
struct RawHwnd(usize);

impl HasWindowHandle for RawHwnd {
    fn window_handle(&self) -> std::result::Result<RawHandle<'_>, HandleError> {
        let Some(hwnd) = NonZeroIsize::new(self.0 as isize) else {
            return Err(HandleError::Unavailable);
        };
        let handle = Win32WindowHandle::new(hwnd);
        Ok(unsafe { RawHandle::borrow_raw(RawWindowHandle::Win32(handle)) })
    }
}

fn set_topmost(parent: usize, enabled: bool) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        HWND_NOTOPMOST, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos,
    };

    let insert_after = if enabled {
        HWND_TOPMOST
    } else {
        HWND_NOTOPMOST
    };
    let _ = unsafe {
        SetWindowPos(
            parent as *mut core::ffi::c_void,
            insert_after,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        )
    };
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShareFileInfo {
    pub path: PathBuf,
    pub name: String,
    pub mime: String,
    pub image: bool,
    pub video: bool,
    pub bytes: u64,
}

pub const PASTE_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// Minimal Windows-side share validation (Linux keeps full mime detection).
pub fn validate_share_paths(paths: &[PathBuf]) -> Result<Vec<ShareFileInfo>, String> {
    if paths.is_empty() {
        return Err("No files to attach.".to_string());
    }
    let mut total = 0u64;
    let mut files = Vec::with_capacity(paths.len());
    for path in paths {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| !n.is_empty())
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
        files.push(ShareFileInfo {
            path: path.clone(),
            name,
            mime: "application/octet-stream".to_string(),
            image: false,
            video: false,
            bytes: metadata.len(),
        });
    }
    Ok(files)
}

/// Extracts local file paths from a text/uri-list payload (Windows no-op parity).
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whatsapp_navigation_stays_inside_the_view() {
        let (tx, rx) = unbounded();
        assert!(navigate_policy(&tx, "a", "https://web.whatsapp.com/"));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn external_navigation_is_blocked_and_handed_to_the_browser() {
        let (tx, rx) = unbounded();
        assert!(!navigate_policy(&tx, "a", "https://example.com/page"));
        match rx.try_recv() {
            Ok(GtkEvent::OpenExternal { url }) => assert_eq!(url, "https://example.com/page"),
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn whatsapp_protocol_navigation_is_translated_instead_of_opened() {
        let (tx, rx) = unbounded();
        assert!(!navigate_policy(
            &tx,
            "a",
            "whatsapp://send?phone=5491100000000"
        ));
        match rx.try_recv() {
            Ok(GtkEvent::WhatsAppUrl { account_id, url }) => {
                assert_eq!(account_id, "a");
                assert!(url.starts_with("https://web.whatsapp.com/send"));
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn internal_utility_pages_never_open_a_browser_tab() {
        let (tx, rx) = unbounded();
        assert!(!navigate_policy(
            &tx,
            "a",
            "https://flows.whatsapp.net/flows/cache_management/"
        ));
        assert!(rx.try_recv().is_err());
    }
}
