use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use crossbeam_channel::{Sender, bounded, unbounded};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};
use unicode_segmentation::UnicodeSegmentation;
use uuid::Uuid;

/// On-disk account storage inspection and cleanup. The implementation lives in
/// `src/storage.rs`; declaring it here keeps the settings window, the app model,
/// and the WebKit thread on the same module without a crate-root declaration.
#[path = "storage.rs"]
pub mod storage;

/// Performance and battery-saver policy. Declared here with an explicit path
/// for the same reason as `storage`: the settings window, the app model, and
/// the WebKit thread share it without touching the crate root.
#[path = "performance.rs"]
pub mod performance;

pub const SETTINGS_VERSION: u32 = 1;
/// Version of the portable `SettingsExport` file format. It is independent
/// from `SETTINGS_VERSION`, so the on-disk settings schema can keep evolving
/// without silently reinterpreted exports.
pub const SETTINGS_EXPORT_VERSION: u32 = 1;
/// Version of the first-run guide. Bumped when a future release needs to show
/// a new page to installations that already completed an older guide.
pub const ONBOARDING_VERSION: u32 = 1;
/// Upper bound for an imported settings file. A real export is a few KiB;
/// anything beyond this is rejected before it is parsed.
pub const MAX_IMPORT_BYTES: u64 = 1024 * 1024;
pub const MIN_ZOOM: f64 = 0.8;
pub const MAX_ZOOM: f64 = 1.5;
/// Zoom presets shared by the settings window and the command palette.
pub const ZOOM_LEVELS: [f64; 6] = [MIN_ZOOM, 0.9, 1.0, 1.1, 1.25, MAX_ZOOM];
pub const DEFAULT_SHORTCUT: &str = "Ctrl+Shift+W";
/// Global shortcut that hides every window for immediate privacy; a second
/// press restores the windows that were visible when it fired.
pub const DEFAULT_BOSS_KEY: &str = "Ctrl+Shift+H";
/// How long a settings change waits before it is written, so that bursts of
/// unread/title events coalesce into a single save.
pub const SETTINGS_SAVE_DEBOUNCE: Duration = Duration::from_millis(300);
/// Hard limit for experimental custom CSS. The stylesheet is parsed by WebKit
/// on every page load, so an unbounded settings value would also make every
/// settings save unnecessarily large.
pub const MAX_CUSTOM_CSS_BYTES: usize = 64 * 1024;
/// Smallest window that still shows the account titlebar and web content
/// comfortably. Normal (non-mini) windows are never restored below this size.
pub const MIN_WINDOW_WIDTH: f32 = 480.0;
pub const MIN_WINDOW_HEIGHT: f32 = 360.0;
/// Mini mode uses a single-pane WhatsApp Web layout below the responsive
/// sidebar breakpoint, so the saved size is smaller than a normal window.
pub const MIN_MINI_WIDTH: f32 = 320.0;
pub const MIN_MINI_HEIGHT: f32 = 320.0;
/// Bounds are remembered per monitor. The cap keeps a settings file tiny even
/// after a user plugs and unplugs many displays over time.
pub const MAX_SAVED_MONITORS: usize = 8;

/// Experimental WhatsApp Web appearance customization.
///
/// The CSS is stored in the private settings file instead of a separate path
/// so a portable profile only has one file to back up. It is deliberately
/// excluded from settings exports: it is a user-managed artifact that can
/// embed large data URIs.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AppearanceSettings {
    /// Global opt-in. A valid stylesheet is still kept while this is off so
    /// the user can toggle it back without loading the file again.
    pub experimental_css: bool,
    /// CSS source. Only present when the user loaded a file.
    pub custom_css: String,
}

impl AppearanceSettings {
    /// Enforces the invariants that make an enabled setting meaningful:
    /// oversized values are dropped instead of being truncated, and an empty
    /// stylesheet can never be active.
    pub fn normalize(&mut self) {
        if self.custom_css.len() > MAX_CUSTOM_CSS_BYTES {
            warn!(
                bytes = self.custom_css.len(),
                limit = MAX_CUSTOM_CSS_BYTES,
                "experimental CSS is too large; disabling it"
            );
            self.custom_css.clear();
            self.experimental_css = false;
        }
        if self.custom_css.trim().is_empty() {
            self.custom_css.clear();
            self.experimental_css = false;
        }
    }

    /// The stylesheet WebKit should inject, or `None` when the feature is off.
    pub fn active_css(&self) -> Option<&str> {
        (self.experimental_css && !self.custom_css.trim().is_empty())
            .then_some(self.custom_css.as_str())
    }
}

/// Validates experimental CSS before it is persisted or injected.
///
/// This is not a CSS parser. It only rejects input that is unsafe for the
/// documented contract: HTML breakout, script-capable URLs, remote stylesheet
/// imports/resources, and oversized files. CSS is never evaluated as
/// JavaScript and is injected through WebKit's user stylesheet API, not a
/// `<style>` element.
pub fn validate_custom_css(css: &str) -> Result<(), String> {
    if css.trim().is_empty() {
        return Err(t!("Add CSS before enabling experimental styles.").to_string());
    }
    if css.len() > MAX_CUSTOM_CSS_BYTES {
        return Err(tr!(
            "The CSS is too large ({bytes} bytes; the limit is {limit} KiB).",
            bytes = css.len(),
            limit = MAX_CUSTOM_CSS_BYTES / 1024
        ));
    }
    if css.contains('\0') {
        return Err(t!("The CSS contains a NUL character.").to_string());
    }
    if css.to_ascii_lowercase().contains("</style") {
        return Err(t!("The CSS must not contain a </style> tag.").to_string());
    }

    // Comments are not part of the cascade. Without removing them, a comment
    // that merely documents `@import` would be rejected as if it were active.
    // CSS escapes are decoded first so `@\69 mport` or `u\72 l(...)` cannot
    // hide keywords from the checks below.
    let code = strip_css_comments(&decode_css_escapes(css)).to_ascii_lowercase();
    if code.contains("@import") {
        return Err(
            t!("The CSS must not use @import. Paste the rules directly instead.").to_string(),
        );
    }
    if code.contains("javascript:") || code.contains("vbscript:") {
        return Err(t!("The CSS must not contain javascript: URLs.").to_string());
    }
    if code.contains("http://")
        || code.contains("https://")
        || css_uses_remote_url(&code)
        || css_uses_protocol_relative_string(&code)
    {
        return Err(t!(
            "The CSS must not load remote resources. Use data: URIs or local rules instead."
        )
        .to_string());
    }
    Ok(())
}

/// Decodes CSS backslash escapes so later checks see the same identifiers and
/// strings the CSS tokenizer will. Hex escapes consume up to six digits and an
/// optional trailing whitespace; a backslash before any other character quotes
/// that character, and a backslash-newline is a line continuation.
fn decode_css_escapes(css: &str) -> String {
    let mut output = String::with_capacity(css.len());
    let mut chars = css.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            output.push(ch);
            continue;
        }
        match chars.peek().copied() {
            None => output.push('\\'),
            Some('\n') => {
                chars.next();
            }
            Some('\r') => {
                chars.next();
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
            }
            Some(next) if next.is_ascii_hexdigit() => {
                let mut value = 0u32;
                let mut digits = 0;
                while digits < 6 {
                    let Some(digit) = chars.peek().and_then(|next| next.to_digit(16)) else {
                        break;
                    };
                    chars.next();
                    value = value * 16 + digit;
                    digits += 1;
                }
                if matches!(chars.peek(), Some(' ' | '\t' | '\n' | '\r')) {
                    chars.next();
                }
                if let Some(decoded) = char::from_u32(value) {
                    output.push(decoded);
                } else {
                    output.push('\u{FFFD}');
                }
            }
            Some(next) => {
                chars.next();
                output.push(next);
            }
        }
    }
    output
}

/// Detects protocol-relative URLs hidden inside quoted CSS strings, such as
/// `image-set("//example.com/a.png" 1x)` or `src: "//example.com/f.woff2"`.
fn css_uses_protocol_relative_string(code: &str) -> bool {
    let bytes = code.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let quote = bytes[index];
        if quote != b'"' && quote != b'\'' {
            index += 1;
            continue;
        }
        let start = index + 1;
        let mut end = start;
        while end < bytes.len() && bytes[end] != quote {
            end += 1;
        }
        if end >= bytes.len() {
            return false;
        }
        if code[start..end].trim_start().starts_with("//") {
            return true;
        }
        index = end + 1;
    }
    false
}

/// Removes `/* ... */` comments before scanning for resource-loading rules.
/// CSS comments do not nest, and an unterminated comment consumes the rest of
/// the input, matching the CSS tokenizer.
fn strip_css_comments(css: &str) -> String {
    let mut result = String::with_capacity(css.len());
    let mut rest = css;
    while let Some(start) = rest.find("/*") {
        result.push_str(&rest[..start]);
        let Some(end) = rest[start + 2..].find("*/") else {
            return result;
        };
        rest = &rest[start + 2 + end + 2..];
    }
    result.push_str(rest);
    result
}

/// Detects `url(http:...)`, `url(https:...)`, and protocol-relative URLs,
/// including quoted and whitespace-padded forms. Data URIs and relative paths
/// are left alone: they cannot download a remote stylesheet.
fn css_uses_remote_url(code: &str) -> bool {
    let bytes = code.as_bytes();
    let mut cursor = 0;
    while let Some(offset) = code[cursor..].find("url(") {
        let mut index = cursor + offset + "url(".len();
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if index < bytes.len() && matches!(bytes[index], b'\'' | b'"') {
            index += 1;
        }
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        let rest = &code[index..];
        if rest.starts_with("http:") || rest.starts_with("https:") || rest.starts_with("//") {
            return true;
        }
        cursor = index;
    }
    false
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemeMode {
    pub fn label(self) -> &'static str {
        match self {
            ThemeMode::System => t!("System"),
            ThemeMode::Light => t!("Light"),
            ThemeMode::Dark => t!("Dark"),
        }
    }
}

/// Optional theme override for one account. `Inherit` follows the global
/// [`Settings::theme`], so an account can keep following the desktop while
/// another account pins its own theme. Older settings files have no appearance
/// field and deserialize to `Inherit`.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AccountTheme {
    #[default]
    Inherit,
    System,
    Light,
    Dark,
}

impl AccountTheme {
    pub fn label(self) -> &'static str {
        match self {
            AccountTheme::Inherit => t!("Use global"),
            AccountTheme::System => ThemeMode::System.label(),
            AccountTheme::Light => ThemeMode::Light.label(),
            AccountTheme::Dark => ThemeMode::Dark.label(),
        }
    }

    pub fn is_inherit(&self) -> bool {
        matches!(self, AccountTheme::Inherit)
    }

    /// The theme this override pins, or `None` when it inherits the global one.
    pub fn theme_mode(self) -> Option<ThemeMode> {
        match self {
            AccountTheme::Inherit => None,
            AccountTheme::System => Some(ThemeMode::System),
            AccountTheme::Light => Some(ThemeMode::Light),
            AccountTheme::Dark => Some(ThemeMode::Dark),
        }
    }
}

/// Per-account appearance overrides. Every field is optional: a missing or
/// cleared value inherits the corresponding global setting.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AccountAppearance {
    #[serde(skip_serializing_if = "AccountTheme::is_inherit")]
    pub theme: AccountTheme,
    /// `None` inherits the global WhatsApp zoom.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zoom: Option<f64>,
}

impl AccountAppearance {
    /// True when the account follows the global appearance in every respect.
    pub fn is_inherit(&self) -> bool {
        self.theme.is_inherit() && self.zoom.is_none()
    }

    /// Clamps a stored override. A non-finite zoom is treated as "inherit"
    /// instead of being written back as a meaningless value.
    pub fn normalize(&mut self) {
        self.zoom = self.zoom.filter(|zoom| zoom.is_finite()).map(clamp_zoom);
    }

    pub fn resolve_theme(&self, global: ThemeMode) -> ThemeMode {
        self.theme.theme_mode().unwrap_or(global)
    }

    pub fn resolve_zoom(&self, global: f64) -> f64 {
        self.zoom
            .map(clamp_zoom)
            .unwrap_or_else(|| clamp_zoom(global))
    }

    pub fn set_theme(&mut self, theme: AccountTheme) -> bool {
        if self.theme == theme {
            return false;
        }
        self.theme = theme;
        true
    }

    pub fn set_zoom(&mut self, zoom: Option<f64>) -> bool {
        let zoom = zoom.filter(|zoom| zoom.is_finite()).map(clamp_zoom);
        match (self.zoom, zoom) {
            (None, None) => false,
            (Some(current), Some(next)) if (current - next).abs() < f64::EPSILON => false,
            _ => {
                self.zoom = zoom;
                true
            }
        }
    }
}

/// Preset native-shell text sizes. The stored value is an integer percentage
/// so `settings.json` stays readable, and deserialization accepts either a
/// number or a string such as `"115"` or `"115%"`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FontScale(u32);

impl Default for FontScale {
    fn default() -> Self {
        Self::PERCENT_100
    }
}

impl FontScale {
    pub const PERCENT_100: Self = Self(100);
    pub const PERCENT_115: Self = Self(115);
    pub const PERCENT_130: Self = Self(130);
    pub const ALL: [Self; 3] = [Self::PERCENT_100, Self::PERCENT_115, Self::PERCENT_130];

    pub const fn percent(self) -> u32 {
        self.0
    }

    pub fn factor(self) -> f32 {
        self.0 as f32 / 100.0
    }

    /// Snaps a percentage to the nearest supported preset. Non-finite values
    /// fall back to 100% and out-of-range values are clamped, so an edited
    /// settings file can never disable the native shell or make its text
    /// unbounded.
    pub fn from_percent(percent: f64) -> Self {
        if !percent.is_finite() {
            return Self::default();
        }
        let clamped = percent.clamp(
            Self::PERCENT_100.percent() as f64,
            Self::PERCENT_130.percent() as f64,
        );
        Self::ALL
            .into_iter()
            .min_by(|left, right| {
                (left.percent() as f64 - clamped)
                    .abs()
                    .total_cmp(&(right.percent() as f64 - clamped).abs())
            })
            .unwrap_or_default()
    }

    pub fn parse(value: &str) -> Self {
        value
            .trim()
            .trim_end_matches('%')
            .parse::<f64>()
            .map(Self::from_percent)
            .unwrap_or_default()
    }
}

impl Serialize for FontScale {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_u32(self.percent())
    }
}

impl<'de> Deserialize<'de> for FontScale {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            Number(f64),
            Text(String),
        }

        Ok(match Repr::deserialize(deserializer)? {
            Repr::Number(percent) => Self::from_percent(percent),
            Repr::Text(value) => Self::parse(&value),
        })
    }
}

/// Native-shell accessibility preferences. Missing fields in older settings
/// files fall back to the pre-accessibility behavior: normal contrast, 100%
/// text, and no extra motion reduction.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AccessibilitySettings {
    pub high_contrast: bool,
    pub font_scale: FontScale,
    pub reduce_motion: bool,
}

impl AccessibilitySettings {
    pub fn normalize(&mut self) {
        self.font_scale = FontScale::from_percent(self.font_scale.percent() as f64);
    }
}

/// Shared motion policy used by the settings window, the GPUI model, and the
/// WebKit thread. The reduced-motion stylesheet is active when either battery
/// saver or the independent Reduce motion preference asks for it. The
/// preference never enables battery saver and battery saver never changes the
/// preference, so the two controls stay independent.
pub fn reduce_motion_active(battery_saver: bool, reduce_motion: bool) -> bool {
    battery_saver || reduce_motion
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct SavedBounds {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl SavedBounds {
    /// Bounds that fit a normal account window.
    pub fn is_valid(&self) -> bool {
        self.is_usable() && self.width >= MIN_WINDOW_WIDTH && self.height >= MIN_WINDOW_HEIGHT
    }

    /// Bounds that can host the titlebar and web content. Mini mode is allowed
    /// to be narrower than a normal window.
    pub fn is_usable(&self) -> bool {
        self.width >= MIN_MINI_WIDTH
            && self.height >= MIN_MINI_HEIGHT
            && self.x.is_finite()
            && self.y.is_finite()
            && self.width.is_finite()
            && self.height.is_finite()
    }

    pub fn intersection_area(&self, other: &Self) -> f32 {
        let left = self.x.max(other.x);
        let top = self.y.max(other.y);
        let right = (self.x + self.width).min(other.x + other.width);
        let bottom = (self.y + self.height).min(other.y + other.height);
        if right <= left || bottom <= top {
            0.0
        } else {
            (right - left) * (bottom - top)
        }
    }

    /// Moves and shrinks the bounds so the window stays inside `area`.
    pub fn clamp_to(&self, area: &Self) -> Self {
        let width = self.width.min(area.width).max(MIN_MINI_WIDTH);
        let height = self.height.min(area.height).max(MIN_MINI_HEIGHT);
        let max_x = area.x + (area.width - width).max(0.0);
        let max_y = area.y + (area.height - height).max(0.0);
        Self {
            x: self.x.clamp(area.x.min(max_x), max_x),
            y: self.y.clamp(area.y.min(max_y), max_y),
            width,
            height,
        }
    }
}

/// A display area reported by the windowing system. `key` is stable across
/// restarts when the platform provides a display UUID; otherwise the index is
/// used and the bounds themselves still place the window on the right monitor.
#[derive(Clone, Debug, PartialEq)]
pub struct MonitorArea {
    pub key: String,
    pub bounds: SavedBounds,
}

/// Returns the monitor that overlaps `bounds` the most, if any.
pub fn monitor_for_bounds<'a>(
    bounds: &SavedBounds,
    monitors: &'a [MonitorArea],
) -> Option<&'a MonitorArea> {
    monitors
        .iter()
        .map(|monitor| (monitor, bounds.intersection_area(&monitor.bounds)))
        .filter(|(_, area)| *area > 0.0)
        .max_by(|(_, left), (_, right)| left.total_cmp(right))
        .map(|(monitor, _)| monitor)
}

/// Picks the saved bounds that belong on the current monitor layout.
///
/// A window is restored on the monitor it last occupied. If that monitor is
/// gone, the nearest saved position is clamped to an available monitor instead
/// of leaving the window off-screen.
pub fn restore_account_bounds(
    account: &Account,
    monitors: &[MonitorArea],
    fallback: &SavedBounds,
) -> SavedBounds {
    if monitors.is_empty() {
        return fallback.clone();
    }
    let primary = &monitors[0].bounds;
    let per_monitor = account
        .bounds_by_monitor
        .values()
        .filter(|bounds| bounds.is_valid())
        .max_by(|left, right| {
            let left_area = monitor_for_bounds(left, monitors)
                .map(|monitor| left.intersection_area(&monitor.bounds))
                .unwrap_or(0.0);
            let right_area = monitor_for_bounds(right, monitors)
                .map(|monitor| right.intersection_area(&monitor.bounds))
                .unwrap_or(0.0);
            left_area.total_cmp(&right_area)
        });
    let candidate = account
        .bounds
        .as_ref()
        .filter(|bounds| bounds.is_valid())
        .or(per_monitor)
        .or(account
            .normal_bounds
            .as_ref()
            .filter(|bounds| bounds.is_valid()));
    match candidate {
        Some(bounds) => {
            let monitor = monitor_for_bounds(bounds, monitors)
                .map(|monitor| &monitor.bounds)
                .unwrap_or(primary);
            bounds.clamp_to(monitor)
        }
        None => fallback.clamp_to(primary),
    }
}

/// Maximum number of grapheme clusters accepted for a custom account avatar.
pub const ACCOUNT_AVATAR_MAX_GRAPHEMES: usize = 2;

/// Accessible accent colors offered in Settings > Accounts. Every entry keeps
/// at least a 4.5:1 contrast ratio with white, the WCAG AA minimum for normal
/// text, so an avatar label stays readable in both themes.
#[allow(dead_code)]
pub const ACCOUNT_COLORS: [&str; 8] = [
    "#0f766e", "#15803d", "#3f6212", "#a16207", "#b91c1c", "#be185d", "#7c3aed", "#1d4ed8",
];

/// A validated per-account accent color. Values are stored in settings as a
/// normalized lowercase `#rrggbb` string so hand-edited files keep a stable
/// shape and are compared in one representation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AccountColor {
    red: u8,
    green: u8,
    blue: u8,
}

impl AccountColor {
    pub const WHITE: Self = Self::new(0xff, 0xff, 0xff);
    /// Black is used as the dark foreground because it guarantees at least a
    /// 4.5:1 ratio with one of the two choices for every possible background.
    pub const INK: Self = Self::new(0x00, 0x00, 0x00);

    pub const fn new(red: u8, green: u8, blue: u8) -> Self {
        Self { red, green, blue }
    }

    /// Parses `#rgb`, `#rrggbb`, or the same values without the leading `#`.
    /// Uppercase input is accepted and normalized by [`Self::to_hex`].
    pub fn parse(value: &str) -> Option<Self> {
        let value = value.trim();
        let value = value.strip_prefix('#').unwrap_or(value);
        if value.is_empty() || !value.chars().all(|ch| ch.is_ascii_hexdigit()) {
            return None;
        }
        match value.len() {
            3 => {
                let mut digits = value.chars().map(hex_digit);
                let red = digits.next()?? * 17;
                let green = digits.next()?? * 17;
                let blue = digits.next()?? * 17;
                Some(Self::new(red, green, blue))
            }
            6 => {
                let red = u8::from_str_radix(&value[0..2], 16).ok()?;
                let green = u8::from_str_radix(&value[2..4], 16).ok()?;
                let blue = u8::from_str_radix(&value[4..6], 16).ok()?;
                Some(Self::new(red, green, blue))
            }
            _ => None,
        }
    }

    pub fn to_hex(self) -> String {
        format!("#{:02x}{:02x}{:02x}", self.red, self.green, self.blue)
    }

    /// `0xRRGGBB`, ready for GPUI's `rgb`.
    pub fn rgb(self) -> u32 {
        let [red, green, blue] = self.channels();
        u32::from(red) << 16 | u32::from(green) << 8 | u32::from(blue)
    }

    pub fn channels(self) -> [u8; 3] {
        [self.red, self.green, self.blue]
    }

    /// WCAG 2.x relative luminance.
    pub fn relative_luminance(self) -> f64 {
        fn linear(channel: u8) -> f64 {
            let channel = f64::from(channel) / 255.0;
            if channel <= 0.04045 {
                channel / 12.92
            } else {
                ((channel + 0.055) / 1.055).powf(2.4)
            }
        }
        0.2126 * linear(self.red) + 0.7152 * linear(self.green) + 0.0722 * linear(self.blue)
    }

    /// WCAG contrast ratio between two colors, from 1.0 to 21.0.
    pub fn contrast_ratio(self, other: Self) -> f64 {
        let left = self.relative_luminance();
        let right = other.relative_luminance();
        let (lighter, darker) = if left >= right {
            (left, right)
        } else {
            (right, left)
        };
        (lighter + 0.05) / (darker + 0.05)
    }

    /// Picks white or black to keep the avatar label readable on this
    /// background, including light custom colors.
    pub fn readable_text(self) -> Self {
        if self.contrast_ratio(Self::WHITE) >= self.contrast_ratio(Self::INK) {
            Self::WHITE
        } else {
            Self::INK
        }
    }
}

fn hex_digit(ch: char) -> Option<u8> {
    ch.to_digit(16).map(|digit| digit as u8)
}

/// Validates a user-supplied avatar label: one emoji, one character, or up to
/// two grapheme clusters. Empty input clears the avatar and uses the name
/// initial instead.
pub fn normalize_avatar_label(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() || value.chars().any(char::is_control) {
        return None;
    }
    if UnicodeSegmentation::graphemes(value, true).count() > ACCOUNT_AVATAR_MAX_GRAPHEMES {
        return None;
    }
    Some(value.to_string())
}

/// The identity rendered for an account everywhere in the native shell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountIdentity {
    pub label: String,
    pub accent: Option<AccountColor>,
}

impl Default for AccountIdentity {
    fn default() -> Self {
        Self {
            label: "?".to_string(),
            accent: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Account {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub unread: u32,
    #[serde(default)]
    pub bounds: Option<SavedBounds>,
    #[serde(default)]
    pub maximized: bool,
    #[serde(default)]
    pub muted: bool,
    #[serde(default = "notification_sound_default")]
    pub notification_sound: bool,
    /// Optional avatar label: one emoji or up to two characters. An absent
    /// value falls back to the deterministic first letter of the name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar: Option<String>,
    /// Optional accent color stored as a normalized lowercase `#rrggbb`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accent: Option<String>,
    /// Keeps this account's window above other windows through the window
    /// manager's `_NET_WM_STATE_ABOVE` state.
    #[serde(default)]
    pub always_on_top: bool,
    /// Compact single-pane window. The normal bounds are kept in
    /// `normal_bounds` so leaving mini mode restores the previous window.
    #[serde(default)]
    pub mini_mode: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub normal_bounds: Option<SavedBounds>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mini_bounds: Option<SavedBounds>,
    /// Last normal-window bounds for each monitor, keyed by the monitor key the
    /// window manager reported when the window was closed.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub bounds_by_monitor: BTreeMap<String, SavedBounds>,
    /// Optional theme and WhatsApp zoom for this account. Older settings files
    /// have no appearance object, so the account inherits the global setting.
    #[serde(default, skip_serializing_if = "AccountAppearance::is_inherit")]
    pub appearance: AccountAppearance,
}

fn notification_sound_default() -> bool {
    true
}

impl Account {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            name: name.into(),
            unread: 0,
            bounds: None,
            maximized: false,
            muted: false,
            notification_sound: true,
            avatar: None,
            accent: None,
            always_on_top: false,
            mini_mode: false,
            normal_bounds: None,
            mini_bounds: None,
            bounds_by_monitor: BTreeMap::new(),
            appearance: AccountAppearance::default(),
        }
    }

    pub fn with_id(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            unread: 0,
            bounds: None,
            maximized: false,
            muted: false,
            notification_sound: true,
            avatar: None,
            accent: None,
            always_on_top: false,
            mini_mode: false,
            normal_bounds: None,
            mini_bounds: None,
            bounds_by_monitor: BTreeMap::new(),
            appearance: AccountAppearance::default(),
        }
    }

    pub fn initial(&self) -> String {
        self.name
            .chars()
            .find(|ch| !ch.is_whitespace())
            .map(|ch| ch.to_uppercase().to_string())
            .unwrap_or_else(|| "?".to_string())
    }

    /// The label rendered inside the account avatar. A user-selected emoji or
    /// characters win; otherwise the deterministic name initial is used.
    pub fn avatar_label(&self) -> String {
        self.avatar.clone().unwrap_or_else(|| self.initial())
    }

    pub fn accent_color(&self) -> Option<AccountColor> {
        self.accent.as_deref().and_then(AccountColor::parse)
    }

    pub fn identity(&self) -> AccountIdentity {
        AccountIdentity {
            label: self.avatar_label(),
            accent: self.accent_color(),
        }
    }

    /// `None` clears the accent. Invalid colors are rejected without changing
    /// the current value.
    pub fn set_accent(&mut self, accent: Option<&str>) -> bool {
        let accent = match accent {
            None => None,
            Some(value) => match AccountColor::parse(value) {
                Some(color) => Some(color.to_hex()),
                None => return false,
            },
        };
        if self.accent == accent {
            return false;
        }
        self.accent = accent;
        true
    }

    /// `None` or an empty value clears the avatar and restores the initial.
    /// Invalid labels are rejected without changing the current value.
    pub fn set_avatar(&mut self, avatar: Option<&str>) -> bool {
        let avatar = match avatar {
            None => None,
            Some(value) if value.trim().is_empty() => None,
            Some(value) => match normalize_avatar_label(value) {
                Some(value) => Some(value),
                None => return false,
            },
        };
        if self.avatar == avatar {
            return false;
        }
        self.avatar = avatar;
        true
    }

    pub fn reset_identity(&mut self) -> bool {
        let changed = self.accent.is_some() || self.avatar.is_some();
        self.accent = None;
        self.avatar = None;
        changed
    }

    /// Remembers the normal bounds on the monitor that contains the window and
    /// keeps only the most recent monitors.
    pub fn remember_bounds_for_monitor(&mut self, monitors: &[MonitorArea], bounds: &SavedBounds) {
        let Some(monitor) = monitor_for_bounds(bounds, monitors) else {
            return;
        };
        if self.bounds_by_monitor.len() >= MAX_SAVED_MONITORS
            && !self.bounds_by_monitor.contains_key(&monitor.key)
            && let Some(oldest) = self.bounds_by_monitor.keys().next().cloned()
        {
            self.bounds_by_monitor.remove(&oldest);
        }
        self.bounds_by_monitor
            .insert(monitor.key.clone(), bounds.clamp_to(&monitor.bounds));
    }

    fn normalize_bounds(&mut self) {
        self.bounds = self.bounds.take().filter(SavedBounds::is_valid);
        self.normal_bounds = self.normal_bounds.take().filter(SavedBounds::is_valid);
        self.mini_bounds = self.mini_bounds.take().filter(SavedBounds::is_usable);
        self.bounds_by_monitor
            .retain(|key, bounds| !key.is_empty() && key.len() <= 64 && bounds.is_valid());
        while self.bounds_by_monitor.len() > MAX_SAVED_MONITORS {
            let Some(oldest) = self.bounds_by_monitor.keys().next().cloned() else {
                break;
            };
            self.bounds_by_monitor.remove(&oldest);
        }
    }

    /// Keeps only identity values that still parse, so a hand-edited or
    /// imported file with an invalid color or a huge avatar falls back to the
    /// default identity instead of breaking rendering.
    fn normalize_identity(&mut self) {
        self.accent = self
            .accent
            .take()
            .and_then(|value| AccountColor::parse(&value))
            .map(AccountColor::to_hex);
        self.avatar = self
            .avatar
            .take()
            .and_then(|value| normalize_avatar_label(&value));
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LockSettings {
    pub enabled: bool,
    pub hash: Option<String>,
    pub lock_on_launch: bool,
    pub lock_on_hide: bool,
    /// Best-effort lock when logind reports `PrepareForSleep`. Enabled by
    /// default because a suspended session exposes the content when resumed.
    pub lock_on_suspend: bool,
    /// Best-effort lock when a desktop ScreenSaver implementation reports an
    /// active lock. Enabled by default; desktops without the interface simply
    /// never send the signal.
    pub lock_on_screen_lock: bool,
    pub idle_minutes: u32,
}

impl Default for LockSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            hash: None,
            lock_on_launch: false,
            lock_on_hide: false,
            lock_on_suspend: true,
            lock_on_screen_lock: true,
            idle_minutes: 0,
        }
    }
}

/// Low-memory mode. Suspending an account destroys its WebKit view and the web
/// process behind it, while the account, its profile directories, and the
/// WhatsApp session stay on disk. It is off by default because reactivating a
/// view reloads WhatsApp Web and takes a few seconds.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MemorySettings {
    /// Master switch for automatic suspension of hidden accounts.
    pub suspend_hidden: bool,
    /// How long an account must stay hidden before its view is released.
    pub suspend_after_minutes: u32,
    /// Keep the account the user opened most recently loaded, even when every
    /// window is hidden. This is the "never unload the last active account"
    /// guard; turning it off lets the sweep release every hidden account.
    pub keep_active_account: bool,
}

/// Delay choices offered by Settings > Performance.
pub const SUSPEND_DELAY_OPTIONS: [u32; 3] = [15, 30, 60];
pub const DEFAULT_SUSPEND_MINUTES: u32 = 30;
pub const MIN_SUSPEND_MINUTES: u32 = 5;
pub const MAX_SUSPEND_MINUTES: u32 = 240;

impl Default for MemorySettings {
    fn default() -> Self {
        Self {
            suspend_hidden: false,
            suspend_after_minutes: DEFAULT_SUSPEND_MINUTES,
            keep_active_account: true,
        }
    }
}

impl MemorySettings {
    pub fn normalize(&mut self) {
        if self.suspend_after_minutes == 0 {
            self.suspend_after_minutes = DEFAULT_SUSPEND_MINUTES;
        }
        self.suspend_after_minutes = self
            .suspend_after_minutes
            .clamp(MIN_SUSPEND_MINUTES, MAX_SUSPEND_MINUTES);
    }

    /// Idle time required before a hidden account may be released. `None`
    /// means the automatic policy is disabled.
    pub fn suspend_after(&self) -> Option<Duration> {
        if !self.suspend_hidden {
            return None;
        }
        Some(Duration::from_secs(
            u64::from(self.suspend_after_minutes) * 60,
        ))
    }
}

/// Languages offered for the WhatsApp composer. `Automatic` delegates to the
/// desktop locale; `Disabled` turns WebKitGTK spell checking off without
/// discarding the other writing preferences.
#[derive(Clone, Copy, Debug, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SpellCheckLanguage {
    #[default]
    Automatic,
    Spanish,
    English,
    Disabled,
}

impl SpellCheckLanguage {
    pub fn label(self) -> &'static str {
        match self {
            SpellCheckLanguage::Automatic => t!("Automatic"),
            SpellCheckLanguage::Spanish => t!("Spanish"),
            SpellCheckLanguage::English => t!("English"),
            SpellCheckLanguage::Disabled => t!("Disabled"),
        }
    }

    /// Parses a persisted or locale-style identifier. Unknown values fall back
    /// to `Automatic` instead of discarding the whole settings file.
    pub fn parse(value: &str) -> Self {
        let normalized = value.trim().to_ascii_lowercase().replace('-', "_");
        let language = normalized.split(['.', '_']).next().unwrap_or_default();
        match language {
            "es" | "spanish" => SpellCheckLanguage::Spanish,
            "en" | "english" => SpellCheckLanguage::English,
            "disabled" | "off" | "none" => SpellCheckLanguage::Disabled,
            _ => SpellCheckLanguage::Automatic,
        }
    }

    /// Locale identifiers passed to WebKitGTK. An empty list means the
    /// desktop locale, which is resolved by `WritingSettings`.
    pub fn codes(self) -> &'static [&'static str] {
        match self {
            SpellCheckLanguage::Automatic | SpellCheckLanguage::Disabled => &[],
            SpellCheckLanguage::Spanish => &["es"],
            SpellCheckLanguage::English => &["en"],
        }
    }
}

impl<'de> Deserialize<'de> for SpellCheckLanguage {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Ok(Self::parse(&value))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct WritingSettings {
    /// The "Correct while I type" toggle. It stays independent from the
    /// language so turning it off does not erase the selected language.
    pub spell_check: bool,
    pub language: SpellCheckLanguage,
}

impl Default for WritingSettings {
    fn default() -> Self {
        Self {
            spell_check: true,
            language: SpellCheckLanguage::Automatic,
        }
    }
}

impl WritingSettings {
    /// Selects a language. Choosing `Disabled` turns checking off; choosing
    /// any other language turns it back on so the two controls cannot leave
    /// the UI in a state where the toggle looks enabled but nothing is
    /// checked.
    pub fn set_language(&mut self, language: SpellCheckLanguage) {
        self.language = language;
        self.spell_check = language != SpellCheckLanguage::Disabled;
    }

    /// Toggles checking. Turning it back on while the language is `Disabled`
    /// falls back to `Automatic` instead of leaving checking silently off.
    pub fn set_enabled(&mut self, enabled: bool) {
        self.spell_check = enabled;
        if enabled && self.language == SpellCheckLanguage::Disabled {
            self.language = SpellCheckLanguage::Automatic;
        }
    }

    pub fn normalize(&mut self) {
        if self.language == SpellCheckLanguage::Disabled {
            self.spell_check = false;
        }
    }

    pub fn spell_checking_enabled(&self) -> bool {
        self.spell_check && self.language != SpellCheckLanguage::Disabled
    }

    /// Resolves the language list for WebKitGTK. Automatic uses the desktop
    /// locale list, filtered to identifiers the platform spell checker can
    /// load; explicit choices use the ISO-639 codes.
    pub fn spell_checking_languages(&self, system_locales: &[String]) -> Vec<String> {
        if !self.spell_checking_enabled() {
            return Vec::new();
        }
        match self.language {
            SpellCheckLanguage::Automatic => normalize_locales(system_locales),
            language => language
                .codes()
                .iter()
                .map(|code| (*code).to_string())
                .collect(),
        }
    }
}

/// How WhatsApp Web reaches the network.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ProxyMode {
    /// Follow the desktop's proxy configuration (WebKitGTK default).
    #[default]
    System,
    /// Ignore the desktop proxy and connect directly.
    #[serde(rename = "none")]
    NoProxy,
    /// Use the endpoint configured in [`ManualProxy`].
    Manual,
}

impl ProxyMode {
    pub fn label(self) -> &'static str {
        match self {
            ProxyMode::System => t!("System proxy"),
            ProxyMode::NoProxy => t!("No proxy"),
            ProxyMode::Manual => t!("Manual proxy"),
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            ProxyMode::System => t!("Use the desktop network settings"),
            ProxyMode::NoProxy => t!("Always connect directly"),
            ProxyMode::Manual => t!("Enter an HTTP, HTTPS, or SOCKS proxy"),
        }
    }
}

/// Protocol spoken between OxideZap and the proxy.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ProxyProtocol {
    #[default]
    Http,
    Https,
    Socks,
}

impl ProxyProtocol {
    pub fn label(self) -> &'static str {
        match self {
            ProxyProtocol::Http => "HTTP",
            ProxyProtocol::Https => "HTTPS",
            ProxyProtocol::Socks => "SOCKS",
        }
    }

    pub fn scheme(self) -> &'static str {
        match self {
            ProxyProtocol::Http => "http",
            ProxyProtocol::Https => "https",
            ProxyProtocol::Socks => "socks",
        }
    }
}

/// A manually configured proxy endpoint. The password is kept only in memory
/// while the app is running and is persisted to the system keyring by
/// `crate::secrets`; `settings.json`, backups, and exports never serialize
/// it. Legacy settings files that still contain `password` are read once and
/// migrated on startup.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ManualProxy {
    pub protocol: ProxyProtocol,
    pub host: String,
    pub port: u16,
    pub username: String,
    #[serde(skip_serializing)]
    pub password: String,
}

impl Default for ManualProxy {
    fn default() -> Self {
        Self {
            protocol: ProxyProtocol::Http,
            host: String::new(),
            port: Self::DEFAULT_PORT,
            username: String::new(),
            password: String::new(),
        }
    }
}

impl ManualProxy {
    pub const DEFAULT_PORT: u16 = 8080;

    pub fn is_configured(&self) -> bool {
        !self.host.trim().is_empty()
    }

    /// Trims the host and username and drops a password that has no username,
    /// so an abandoned edit cannot leave an orphan secret.
    pub fn normalize(&mut self) {
        self.host = self.host.trim().to_string();
        self.username = self.username.trim().to_string();
        if self.username.is_empty() {
            self.password.clear();
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        validate_proxy_host(&self.host)?;
        if self.port == 0 {
            return Err(t!("The proxy port must be between 1 and 65535.").to_string());
        }
        if self.username.is_empty() && !self.password.is_empty() {
            return Err(t!("Enter a proxy username when a password is set.").to_string());
        }
        Ok(())
    }

    /// Builds the URI passed to WebKitGTK. Credentials are percent-encoded and
    /// only ever go to the proxy engine; callers must log
    /// [`Self::redacted_endpoint`] instead.
    pub fn uri(&self) -> Result<String, String> {
        self.validate()?;
        let mut authority = String::new();
        if !self.username.is_empty() {
            authority.push_str(&percent_encode(&self.username));
            authority.push(':');
            authority.push_str(&percent_encode(&self.password));
            authority.push('@');
        }
        authority.push_str(self.host.trim());
        authority.push(':');
        authority.push_str(&self.port.to_string());
        let uri = format!("{}://{authority}", self.protocol.scheme());
        url::Url::parse(&uri)
            .map_err(|_| t!("The proxy address is not a valid URL.").to_string())?;
        Ok(uri)
    }

    pub fn redacted_endpoint(&self) -> String {
        if !self.is_configured() {
            t!("not configured").to_string()
        } else {
            format!("{}:{}", display_host(&self.host), self.port)
        }
    }

    fn endpoint(&self) -> Result<ProxyEndpoint, String> {
        self.validate()?;
        Ok(ProxyEndpoint {
            protocol: self.protocol,
            host: self.host.trim().to_string(),
            port: self.port,
            username: self.username.clone(),
            password: self.password.clone(),
        })
    }
}

/// Redacts credentials so no log statement can accidentally print them.
impl fmt::Debug for ManualProxy {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ManualProxy")
            .field("protocol", &self.protocol)
            .field("host", &self.host)
            .field("port", &self.port)
            .field(
                "username",
                &(!self.username.is_empty()).then_some("<redacted>"),
            )
            .field(
                "password",
                &(!self.password.is_empty()).then_some("<redacted>"),
            )
            .finish()
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct NetworkSettings {
    pub proxy: ProxySettings,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ProxySettings {
    pub mode: ProxyMode,
    pub manual: ManualProxy,
}

impl ProxySettings {
    pub fn validate(&self) -> Result<(), String> {
        if self.mode == ProxyMode::Manual {
            self.manual.validate()?;
        }
        Ok(())
    }

    /// The custom proxy URI for WebKitGTK, or `None` when WebKit should use
    /// the system proxy or no proxy at all.
    pub fn uri(&self) -> Result<Option<String>, String> {
        match self.mode {
            ProxyMode::System | ProxyMode::NoProxy => Ok(None),
            ProxyMode::Manual => self.manual.uri().map(Some),
        }
    }

    /// Safe for logs and UI summaries: never contains a username or password.
    pub fn redacted_summary(&self) -> String {
        match self.mode {
            ProxyMode::System => t!("System proxy").to_string(),
            ProxyMode::NoProxy => t!("No proxy").to_string(),
            ProxyMode::Manual => tr!(
                "{protocol} proxy at {endpoint}",
                protocol = self.manual.protocol.label(),
                endpoint = self.manual.redacted_endpoint()
            ),
        }
    }
}

fn validate_proxy_host(host: &str) -> Result<(), String> {
    let host = host.trim();
    if host.is_empty() {
        return Err(t!("Enter the proxy host.").to_string());
    }
    if host.starts_with('[') || host.ends_with(']') {
        if !(host.starts_with('[') && host.ends_with(']')) {
            return Err(
                t!("Close the IPv6 address with a bracket, for example [::1].").to_string(),
            );
        }
        let inner = &host[1..host.len() - 1];
        let valid = !inner.is_empty()
            && inner
                .chars()
                .all(|character| character.is_ascii_hexdigit() || matches!(character, ':' | '.'));
        if !valid {
            return Err(
                t!("Enter a valid IPv6 address in brackets, for example [::1].").to_string(),
            );
        }
        return Ok(());
    }
    if host.contains(':') {
        return Err(t!("Wrap IPv6 addresses in brackets, for example [::1].").to_string());
    }
    if host.chars().any(|character| {
        character.is_whitespace() || matches!(character, '/' | '\\' | '@' | '?' | '#')
    }) {
        return Err(t!(
            "The proxy host must be a hostname or IP address, without a scheme, path, or credentials."
        )
        .to_string());
    }
    Ok(())
}

fn display_host(host: &str) -> String {
    let host = host.trim();
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

fn percent_encode(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                encoded.push(byte as char);
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(high), Some(low)) =
                (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
        {
            decoded.push(high * 16 + low);
            index += 3;
            continue;
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Endpoint used by the connection probe. This mirrors [`ManualProxy`] and
/// also holds endpoints resolved from the desktop proxy settings.
#[derive(Clone, PartialEq, Eq)]
struct ProxyEndpoint {
    protocol: ProxyProtocol,
    host: String,
    port: u16,
    username: String,
    password: String,
}

impl ProxyEndpoint {
    fn redacted_label(&self) -> String {
        format!(
            "{}://{}:{}",
            self.protocol.scheme(),
            display_host(&self.host),
            self.port
        )
    }
}

fn parse_proxy_uri(uri: &str) -> Result<ProxyEndpoint, String> {
    let url = url::Url::parse(uri)
        .map_err(|_| t!("The desktop proxy settings contain an invalid proxy URI.").to_string())?;
    let protocol = match url.scheme() {
        "http" => ProxyProtocol::Http,
        "https" => ProxyProtocol::Https,
        "socks" | "socks4" | "socks4a" | "socks5" | "socks5h" => ProxyProtocol::Socks,
        scheme => {
            return Err(format!(
                "The desktop proxy uses an unsupported scheme: {scheme}."
            ));
        }
    };
    let host = url
        .host_str()
        .ok_or_else(|| t!("The desktop proxy URI has no host.").to_string())?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    let default_port = match protocol {
        ProxyProtocol::Http => 80,
        ProxyProtocol::Https => 443,
        ProxyProtocol::Socks => 1080,
    };
    let port = url.port().unwrap_or(default_port);
    if port == 0 {
        return Err(t!("The desktop proxy URI uses port 0.").to_string());
    }
    Ok(ProxyEndpoint {
        protocol,
        host,
        port,
        username: percent_decode(url.username()),
        password: percent_decode(url.password().unwrap_or_default()),
    })
}

const PROXY_TEST_HOST: &str = "web.whatsapp.com";
const PROXY_TEST_PORT: u16 = 443;
const PROXY_TEST_TIMEOUT: Duration = Duration::from_secs(6);

/// Exercises the configured proxy with a blocking network probe. Callers must
/// run this on a background thread so the GPUI frame loop is never blocked.
/// The result is safe to show and log: it never contains credentials.
pub fn test_proxy_connection(proxy: &ProxySettings) -> Result<String, String> {
    match proxy.mode {
        ProxyMode::System => {
            let uris = system_proxy_uris()?;
            let endpoint = uris
                .iter()
                .filter(|uri| !uri.as_str().starts_with("direct:"))
                .map(|uri| parse_proxy_uri(uri))
                .next()
                .transpose()?;
            match endpoint {
                Some(endpoint) => Ok(tr!(
                    "{result} Resolved from the desktop system proxy settings.",
                    result = probe_endpoint(&endpoint)?
                )),
                None => {
                    direct_probe()?;
                    Ok(t!(
                        "Connected directly to web.whatsapp.com:443. The desktop has no system proxy configured."
                    )
                    .to_string())
                }
            }
        }
        ProxyMode::NoProxy => {
            direct_probe()?;
            Ok(
                t!("Connected directly to web.whatsapp.com:443. No proxy is configured.")
                    .to_string(),
            )
        }
        ProxyMode::Manual => probe_endpoint(&proxy.manual.endpoint()?),
    }
}

#[cfg(target_os = "linux")]
fn system_proxy_uris() -> Result<Vec<String>, String> {
    use gtk::gio::prelude::ProxyResolverExt;

    let resolver = gtk::gio::ProxyResolver::default();
    let uris = resolver
        .lookup("https://web.whatsapp.com", gtk::gio::Cancellable::NONE)
        .map_err(|error| {
            tr!(
                "Could not read the desktop proxy settings: {error}",
                error = error
            )
        })?;
    Ok(uris.iter().map(ToString::to_string).collect())
}

#[cfg(target_os = "windows")]
fn system_proxy_uris() -> Result<Vec<String>, String> {
    use winreg::RegKey;
    use winreg::enums::HKEY_CURRENT_USER;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let Ok(key) =
        hkcu.open_subkey("Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings")
    else {
        return Ok(Vec::new());
    };
    let enabled: u32 = key.get_value("ProxyEnable").unwrap_or(0);
    if enabled == 0 {
        return Ok(Vec::new());
    }
    let server: String = key.get_value("ProxyServer").unwrap_or_default();
    let server = server.trim();
    if server.is_empty() {
        return Ok(Vec::new());
    }
    let endpoint = server
        .split(';')
        .find_map(|part| {
            let part = part.trim();
            if let Some((scheme, value)) = part.split_once('=')
                && scheme.eq_ignore_ascii_case("https")
            {
                return Some(value.to_string());
            }
            None
        })
        .or_else(|| {
            server.split(';').find_map(|part| {
                let part = part.trim();
                if let Some((scheme, value)) = part.split_once('=') {
                    scheme
                        .eq_ignore_ascii_case("http")
                        .then(|| value.to_string())
                } else if !part.is_empty() {
                    Some(part.to_string())
                } else {
                    None
                }
            })
        });
    match endpoint {
        Some(endpoint) if !endpoint.is_empty() => Ok(vec![format!("http://{endpoint}")]),
        _ => Ok(Vec::new()),
    }
}

fn probe_endpoint(endpoint: &ProxyEndpoint) -> Result<String, String> {
    match endpoint.protocol {
        ProxyProtocol::Http => {
            http_connect_probe(endpoint)?;
            Ok(tr!(
                "The HTTP proxy at {endpoint} accepted a CONNECT tunnel to web.whatsapp.com:443.",
                endpoint = endpoint.redacted_label()
            ))
        }
        ProxyProtocol::Https => {
            tcp_connect(&endpoint.host, endpoint.port, t!("the HTTPS proxy"))?;
            Ok(tr!(
                "The HTTPS proxy at {endpoint} is reachable. The test stops before the TLS handshake; opening an account verifies the full connection.",
                endpoint = endpoint.redacted_label()
            ))
        }
        ProxyProtocol::Socks => {
            socks5_probe(endpoint)?;
            Ok(tr!(
                "The SOCKS proxy at {endpoint} connected to web.whatsapp.com:443.",
                endpoint = endpoint.redacted_label()
            ))
        }
    }
}

fn direct_probe() -> Result<(), String> {
    tcp_connect(PROXY_TEST_HOST, PROXY_TEST_PORT, PROXY_TEST_HOST)?;
    Ok(())
}

fn tcp_connect(host: &str, port: u16, label: &str) -> Result<TcpStream, String> {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let addresses = (host, port).to_socket_addrs().map_err(|error| {
        tr!(
            "Could not resolve {label} ({host}): {error}",
            label = label,
            host = host,
            error = error
        )
    })?;
    let mut last_error = None;
    for address in addresses {
        match TcpStream::connect_timeout(&address, PROXY_TEST_TIMEOUT) {
            Ok(stream) => {
                let _ = stream.set_read_timeout(Some(PROXY_TEST_TIMEOUT));
                let _ = stream.set_write_timeout(Some(PROXY_TEST_TIMEOUT));
                return Ok(stream);
            }
            Err(error) => last_error = Some(error),
        }
    }
    Err(tr!(
        "Could not reach {label} at {host}:{port}: {error}",
        label = label,
        host = host,
        port = port,
        error = last_error
            .map(|error| error.to_string())
            .unwrap_or_else(|| t!("no address was returned").to_string())
    ))
}

fn http_connect_probe(endpoint: &ProxyEndpoint) -> Result<(), String> {
    let mut stream = tcp_connect(&endpoint.host, endpoint.port, t!("the HTTP proxy"))?;
    let mut request = format!(
        "CONNECT {PROXY_TEST_HOST}:{PROXY_TEST_PORT} HTTP/1.1\r\nHost: {PROXY_TEST_HOST}:{PROXY_TEST_PORT}\r\nProxy-Connection: keep-alive\r\n"
    );
    if !endpoint.username.is_empty() {
        let credentials = format!("{}:{}", endpoint.username, endpoint.password);
        request.push_str(&format!(
            "Proxy-Authorization: Basic {}\r\n",
            base64_encode(credentials.as_bytes())
        ));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).map_err(|error| {
        tr!(
            "Could not send the CONNECT request to the proxy: {error}",
            error = error
        )
    })?;

    let mut response = Vec::with_capacity(1024);
    let mut buffer = [0u8; 512];
    while response.len() < 8192 {
        let read = stream.read(&mut buffer).map_err(|error| {
            tr!(
                "The proxy did not answer the CONNECT request: {error}",
                error = error
            )
        })?;
        if read == 0 {
            break;
        }
        response.extend_from_slice(&buffer[..read]);
        if response.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
    }
    let status = parse_http_status(&response)
        .ok_or_else(|| t!("The proxy returned an unexpected response to CONNECT.").to_string())?;
    match status {
        200..=299 => Ok(()),
        407 if endpoint.username.is_empty() => {
            Err(t!("The proxy requires a username and password (HTTP 407).").to_string())
        }
        407 => Err(t!("The proxy rejected the credentials (HTTP 407).").to_string()),
        _ => Err(tr!(
            "The proxy returned HTTP {status} while opening the tunnel to web.whatsapp.com.",
            status = status
        )),
    }
}

fn parse_http_status(response: &[u8]) -> Option<u16> {
    let response = String::from_utf8_lossy(response);
    let line = response.lines().next()?;
    let mut parts = line.split_whitespace();
    if !parts.next()?.starts_with("HTTP/") {
        return None;
    }
    parts.next()?.parse().ok()
}

fn base64_encode(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut encoded = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let first = u32::from(chunk[0]);
        let second = u32::from(chunk.get(1).copied().unwrap_or(0));
        let third = u32::from(chunk.get(2).copied().unwrap_or(0));
        let bits = (first << 16) | (second << 8) | third;
        encoded.push(ALPHABET[(bits >> 18) as usize & 63] as char);
        encoded.push(ALPHABET[(bits >> 12) as usize & 63] as char);
        encoded.push(if chunk.len() > 1 {
            ALPHABET[(bits >> 6) as usize & 63] as char
        } else {
            '='
        });
        encoded.push(if chunk.len() > 2 {
            ALPHABET[bits as usize & 63] as char
        } else {
            '='
        });
    }
    encoded
}

fn socks5_probe(endpoint: &ProxyEndpoint) -> Result<(), String> {
    let mut stream = tcp_connect(&endpoint.host, endpoint.port, t!("the SOCKS proxy"))?;
    let has_credentials = !endpoint.username.is_empty();
    let mut greeting = vec![0x05];
    if has_credentials {
        greeting.extend_from_slice(&[0x02, 0x00]);
    } else {
        greeting.push(0x00);
    }
    stream.write_all(&greeting).map_err(|error| {
        tr!(
            "Could not start the SOCKS negotiation: {error}",
            error = error
        )
    })?;
    let mut selection = [0u8; 2];
    stream
        .read_exact(&mut selection)
        .map_err(|error| tr!("The SOCKS proxy did not answer: {error}", error = error))?;
    if selection[0] != 0x05 {
        return Err(t!("The proxy did not speak SOCKS5.").to_string());
    }
    match selection[1] {
        0x00 => {}
        0x02 if has_credentials => {
            let username = endpoint.username.as_bytes();
            let password = endpoint.password.as_bytes();
            if username.len() > 255 || password.len() > 255 {
                return Err(
                    t!("The SOCKS username and password must each be at most 255 bytes.")
                        .to_string(),
                );
            }
            let mut auth = vec![0x01, username.len() as u8];
            auth.extend_from_slice(username);
            auth.push(password.len() as u8);
            auth.extend_from_slice(password);
            stream.write_all(&auth).map_err(|error| {
                tr!(
                    "Could not authenticate with the SOCKS proxy: {error}",
                    error = error
                )
            })?;
            let mut reply = [0u8; 2];
            stream.read_exact(&mut reply).map_err(|error| {
                tr!(
                    "The SOCKS proxy did not answer the login: {error}",
                    error = error
                )
            })?;
            if reply[1] != 0x00 {
                return Err(t!("The SOCKS proxy rejected the username or password.").to_string());
            }
        }
        0xff => {
            return Err(
                t!("The SOCKS proxy rejected the offered authentication methods.").to_string(),
            );
        }
        _ if has_credentials => {
            return Err(
                t!("The SOCKS proxy did not accept username and password authentication.")
                    .to_string(),
            );
        }
        _ => return Err(t!("The SOCKS proxy requires authentication.").to_string()),
    }

    let host = PROXY_TEST_HOST.as_bytes();
    let mut request = vec![0x05, 0x01, 0x00, 0x03, host.len() as u8];
    request.extend_from_slice(host);
    request.extend_from_slice(&PROXY_TEST_PORT.to_be_bytes());
    stream.write_all(&request).map_err(|error| {
        tr!(
            "Could not send the SOCKS CONNECT request: {error}",
            error = error
        )
    })?;

    let mut header = [0u8; 4];
    stream.read_exact(&mut header).map_err(|error| {
        tr!(
            "The SOCKS proxy did not answer CONNECT: {error}",
            error = error
        )
    })?;
    if header[0] != 0x05 {
        return Err(t!("The proxy did not speak SOCKS5.").to_string());
    }
    if header[1] != 0x00 {
        return Err(socks_error(header[1]));
    }
    let address_length = match header[3] {
        0x01 => 4,
        0x04 => 16,
        0x03 => {
            let mut length = [0u8; 1];
            stream
                .read_exact(&mut length)
                .map_err(|error| tr!("Could not read the SOCKS address: {error}", error = error))?;
            usize::from(length[0])
        }
        _ => {
            return Err(t!("The SOCKS proxy returned an unknown address type.").to_string());
        }
    };
    let mut address_and_port = vec![0u8; address_length + 2];
    stream
        .read_exact(&mut address_and_port)
        .map_err(|error| tr!("Could not read the SOCKS reply: {error}", error = error))?;
    Ok(())
}

fn socks_error(code: u8) -> String {
    match code {
        0x01 => t!("The SOCKS proxy reported a general failure."),
        0x02 => t!("The SOCKS proxy denied the connection."),
        0x03 => t!("The SOCKS proxy could not reach the network."),
        0x04 => t!("The SOCKS proxy could not reach web.whatsapp.com."),
        0x05 => t!("The SOCKS proxy refused the connection to web.whatsapp.com."),
        0x06 => t!("The SOCKS proxy connection timed out."),
        0x07 => t!("The SOCKS proxy does not support CONNECT."),
        0x08 => t!("The SOCKS proxy does not support this address type."),
        _ => t!("The SOCKS proxy returned an unknown error."),
    }
    .to_string()
}

/// Converts GLib locale names such as `es_AR.UTF-8` into the `lang_COUNTRY`
/// identifiers WebKitGTK expects, preserving preference order and dropping
/// the placeholder `C`/`POSIX` locales.
fn normalize_locales(locales: &[String]) -> Vec<String> {
    let mut normalized: Vec<String> = Vec::new();
    for locale in locales {
        let name = locale.split(['.', '@']).next().unwrap_or_default().trim();
        if name.is_empty() || name == "C" || name == "POSIX" {
            continue;
        }
        if !normalized.iter().any(|existing| existing == name) {
            normalized.push(name.to_string());
        }
    }
    normalized
}

/// Default start of the recurring quiet-hours window.
pub const DEFAULT_QUIET_HOURS_START: &str = "22:00";
/// Default end of the recurring quiet-hours window.
pub const DEFAULT_QUIET_HOURS_END: &str = "07:00";
/// Fallback wake-up time used by "until tomorrow" when the quiet-hours end
/// cannot be parsed.
pub const DEFAULT_DND_WAKE_MINUTES: u32 = 8 * 60;
pub const MINUTES_PER_DAY: u32 = 24 * 60;

pub const EVERY_DAY: [bool; 7] = [true; 7];
pub const WEEKDAYS: [bool; 7] = [true, true, true, true, true, false, false];
pub const WEEKENDS: [bool; 7] = [false, false, false, false, false, true, true];

const WEEKDAY_NAMES: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
const MONTH_NAMES: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// Recurring Do Not Disturb window, evaluated in the desktop's local time.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum DoNotDisturbMode {
    #[default]
    Off,
    On,
    Scheduled,
}

impl DoNotDisturbMode {
    pub fn label(self) -> &'static str {
        match self {
            DoNotDisturbMode::Off => t!("Off"),
            DoNotDisturbMode::On => t!("On"),
            DoNotDisturbMode::Scheduled => t!("Scheduled"),
        }
    }
}

/// A weekly quiet-hours window. Times are wall-clock `HH:MM` in the local
/// timezone and are resolved through libc, so DST transitions follow the
/// desktop rules. A period whose end is before its start crosses midnight and
/// belongs to the day it starts: `22:00`-`07:00` on Friday covers Friday night
/// and Saturday morning.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct QuietHours {
    pub start: String,
    pub end: String,
    /// Days the quiet period starts on. Monday is index 0.
    pub days: [bool; 7],
}

impl Default for QuietHours {
    fn default() -> Self {
        Self {
            start: DEFAULT_QUIET_HOURS_START.to_string(),
            end: DEFAULT_QUIET_HOURS_END.to_string(),
            days: EVERY_DAY,
        }
    }
}

impl QuietHours {
    pub fn start_minutes(&self) -> Option<u32> {
        parse_time_of_day(&self.start)
    }

    pub fn end_minutes(&self) -> Option<u32> {
        parse_time_of_day(&self.end)
    }

    /// Canonicalizes the text fields. Invalid values fall back to the defaults
    /// instead of discarding the whole settings file.
    pub fn normalize(&mut self) {
        self.start = format_time_of_day(
            self.start_minutes()
                .unwrap_or_else(|| parse_time_of_day(DEFAULT_QUIET_HOURS_START).unwrap_or(0)),
        );
        self.end = format_time_of_day(
            self.end_minutes()
                .unwrap_or_else(|| parse_time_of_day(DEFAULT_QUIET_HOURS_END).unwrap_or(0)),
        );
    }

    pub fn is_quiet_at(&self, now: SystemTime) -> bool {
        let (Some(start), Some(end)) = (self.start_minutes(), self.end_minutes()) else {
            return false;
        };
        if start == end {
            return false;
        }
        let Some(local) = local_now(now) else {
            return false;
        };
        let minute = local.hour * 60 + local.minute;
        let today = local.weekday;
        let yesterday = (today + 6) % 7;
        if start < end {
            self.days[today] && minute >= start && minute < end
        } else {
            (self.days[today] && minute >= start) || (self.days[yesterday] && minute < end)
        }
    }

    /// The next time this schedule becomes active after `now`.
    pub fn next_start(&self, now: SystemTime) -> Option<SystemTime> {
        let start = self.start_minutes()?;
        let end = self.end_minutes()?;
        if start == end {
            return None;
        }
        let local = local_now(now)?;
        for offset in 0..=8 {
            let day_number = local.day_number + offset;
            let weekday = weekday_for_day(day_number);
            if !self.days[weekday] {
                continue;
            }
            let candidate = local_time_at(day_number, start)?;
            if candidate > now {
                return Some(candidate);
            }
        }
        None
    }

    /// The next time this schedule becomes inactive after `now`. An end time
    /// belongs to the quiet period that started before it, which is what makes
    /// overnight ranges work.
    pub fn next_end(&self, now: SystemTime) -> Option<SystemTime> {
        let start = self.start_minutes()?;
        let end = self.end_minutes()?;
        if start == end {
            return None;
        }
        let local = local_now(now)?;
        for offset in 0..=8 {
            let end_day = local.day_number + offset;
            let start_day = if start > end { end_day - 1 } else { end_day };
            let start_weekday = weekday_for_day(start_day);
            if !self.days[start_weekday] {
                continue;
            }
            let candidate = local_time_at(end_day, end)?;
            if candidate > now {
                return Some(candidate);
            }
        }
        None
    }

    pub fn days_label(&self) -> String {
        if self.days == EVERY_DAY {
            return t!("every day").to_string();
        }
        if self.days == WEEKDAYS {
            return t!("weekdays").to_string();
        }
        if self.days == WEEKENDS {
            return t!("weekends").to_string();
        }
        let names = if crate::i18n::active_language() == crate::i18n::Language::Spanish {
            ["lun", "mar", "mié", "jue", "vie", "sáb", "dom"]
        } else {
            WEEKDAY_NAMES
        };
        let selected: Vec<&str> = self
            .days
            .iter()
            .enumerate()
            .filter(|(_, selected)| **selected)
            .map(|(index, _)| names[index])
            .collect();
        if selected.is_empty() {
            t!("no days").to_string()
        } else {
            selected.join(", ")
        }
    }

    pub fn summary(&self) -> String {
        format!("{}-{} ({})", self.start, self.end, self.days_label())
    }
}

/// Parsed `HH:MM` value, expressed as minutes since local midnight.
pub fn parse_time_of_day(value: &str) -> Option<u32> {
    let (hour, minute) = value.trim().split_once(':')?;
    let hour: u32 = hour.parse().ok()?;
    let minute: u32 = minute.parse().ok()?;
    if hour >= 24 || minute >= 60 {
        return None;
    }
    Some(hour * 60 + minute)
}

pub fn format_time_of_day(minutes: u32) -> String {
    let minutes = minutes.min(MINUTES_PER_DAY - 1);
    format!("{:02}:{:02}", minutes / 60, minutes % 60)
}

/// Persisted Do Not Disturb state.
///
/// `until` and `override_until` are UTC seconds since the Unix epoch. The
/// recurring schedule stays in local wall-clock time; see [`QuietHours`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DoNotDisturbSettings {
    pub mode: DoNotDisturbMode,
    /// End of a timed manual DND period. `None` with `mode == On` is indefinite.
    pub until: Option<u64>,
    /// While set and in the future, a recurring quiet period is skipped. The
    /// schedule resumes at the next start time.
    pub override_until: Option<u64>,
    pub schedule: QuietHours,
}

impl Default for DoNotDisturbSettings {
    fn default() -> Self {
        Self {
            mode: DoNotDisturbMode::Off,
            until: None,
            override_until: None,
            schedule: QuietHours::default(),
        }
    }
}

impl DoNotDisturbSettings {
    pub fn normalize(&mut self) {
        self.schedule.normalize();
        match self.mode {
            DoNotDisturbMode::Off => {
                self.until = None;
                self.override_until = None;
            }
            DoNotDisturbMode::On => {
                self.override_until = None;
            }
            DoNotDisturbMode::Scheduled => {
                self.until = None;
            }
        }
    }

    pub fn is_active(&self, now: SystemTime) -> bool {
        match self.mode {
            DoNotDisturbMode::Off => false,
            DoNotDisturbMode::On => self.until.is_none_or(|until| unix_seconds(now) < until),
            DoNotDisturbMode::Scheduled => {
                if self
                    .override_until
                    .is_some_and(|until| unix_seconds(now) < until)
                {
                    return false;
                }
                self.schedule.is_quiet_at(now)
            }
        }
    }

    /// True while the recurring schedule itself is silencing notifications.
    /// Manual timed DND and quiet-hour overrides both return false.
    pub fn schedule_is_active(&self, now: SystemTime) -> bool {
        self.mode == DoNotDisturbMode::Scheduled && self.is_active(now)
    }

    pub fn follows_schedule(&self) -> bool {
        self.mode == DoNotDisturbMode::Scheduled
    }

    pub fn wake_time(&self) -> &str {
        &self.schedule.end
    }

    pub fn next_transition(&self, now: SystemTime) -> Option<SystemTime> {
        let active = self.is_active(now);
        let mut candidates: Vec<SystemTime> = Vec::new();
        if self.mode == DoNotDisturbMode::On {
            candidates.extend(self.until_time());
        }
        if self.mode == DoNotDisturbMode::Scheduled {
            candidates.extend(self.override_time());
            candidates.extend(self.schedule.next_start(now));
            candidates.extend(self.schedule.next_end(now));
        }
        candidates.retain(|candidate| *candidate > now);
        candidates.sort();
        candidates
            .into_iter()
            .find(|candidate| self.is_active(*candidate) != active)
    }

    pub fn status_text(&self, now: SystemTime) -> String {
        match self.mode {
            DoNotDisturbMode::Off => t!("Off").to_string(),
            DoNotDisturbMode::On => match self.until_time() {
                None => t!("On until you turn it off").to_string(),
                Some(until) if until > now => tr!(
                    "On until {point} ({remaining})",
                    point = format_local_point(until, now),
                    remaining = format_remaining(until, now)
                ),
                Some(_) => t!("Off").to_string(),
            },
            DoNotDisturbMode::Scheduled => {
                if let Some(until) = self.override_time().filter(|until| *until > now) {
                    return tr!(
                        "Quiet hours skipped until {point}",
                        point = format_local_point(until, now)
                    );
                }
                if self.schedule.is_quiet_at(now) {
                    return match self.schedule.next_end(now) {
                        Some(end) => tr!(
                            "Quiet hours until {point} ({remaining})",
                            point = format_local_point(end, now),
                            remaining = format_remaining(end, now)
                        ),
                        None => t!("Quiet hours on").to_string(),
                    };
                }
                match self.schedule.next_start(now) {
                    Some(start) => tr!(
                        "Quiet hours from {point}",
                        point = format_local_point(start, now)
                    ),
                    None => t!("Quiet hours have no active days").to_string(),
                }
            }
        }
    }

    pub fn summary(&self) -> String {
        match self.mode {
            DoNotDisturbMode::Off => t!("off").to_string(),
            DoNotDisturbMode::On => t!("on until turned off").to_string(),
            DoNotDisturbMode::Scheduled => {
                tr!("quiet hours {schedule}", schedule = self.schedule.summary())
            }
        }
    }

    pub fn set_off(&mut self) -> bool {
        if self.mode == DoNotDisturbMode::Off
            && self.until.is_none()
            && self.override_until.is_none()
        {
            return false;
        }
        self.mode = DoNotDisturbMode::Off;
        self.until = None;
        self.override_until = None;
        true
    }

    pub fn set_indefinite(&mut self) -> bool {
        if self.mode == DoNotDisturbMode::On
            && self.until.is_none()
            && self.override_until.is_none()
        {
            return false;
        }
        self.mode = DoNotDisturbMode::On;
        self.until = None;
        self.override_until = None;
        true
    }

    pub fn set_until(&mut self, until: SystemTime) -> bool {
        let until = unix_seconds(until);
        if self.mode == DoNotDisturbMode::On
            && self.until == Some(until)
            && self.override_until.is_none()
        {
            return false;
        }
        self.mode = DoNotDisturbMode::On;
        self.until = Some(until);
        self.override_until = None;
        true
    }

    pub fn set_scheduled(&mut self) -> bool {
        if self.mode == DoNotDisturbMode::Scheduled
            && self.until.is_none()
            && self.override_until.is_none()
        {
            return false;
        }
        self.mode = DoNotDisturbMode::Scheduled;
        self.until = None;
        self.override_until = None;
        true
    }

    /// Skips the currently active quiet period until its next start. Returns
    /// false when no recurring quiet period is active right now.
    pub fn override_current_period(&mut self, now: SystemTime) -> bool {
        if self.mode != DoNotDisturbMode::Scheduled || !self.schedule.is_quiet_at(now) {
            return false;
        }
        let Some(next_start) = self.schedule.next_start(now) else {
            return false;
        };
        let next_start = unix_seconds(next_start);
        if self.override_until == Some(next_start) {
            return false;
        }
        self.override_until = Some(next_start);
        true
    }

    /// Clears expired timers. Returns true when the persisted state changed.
    pub fn expire(&mut self, now: SystemTime) -> bool {
        let now = unix_seconds(now);
        let mut changed = false;
        if self.until.is_some_and(|until| now >= until) {
            self.until = None;
            if self.mode == DoNotDisturbMode::On {
                self.mode = DoNotDisturbMode::Off;
            }
            changed = true;
        }
        if self.override_until.is_some_and(|until| now >= until) {
            self.override_until = None;
            changed = true;
        }
        if self.mode != DoNotDisturbMode::Scheduled && self.override_until.is_some() {
            self.override_until = None;
            changed = true;
        }
        if self.mode != DoNotDisturbMode::On && self.until.is_some() {
            self.until = None;
            changed = true;
        }
        changed
    }

    /// Next occurrence of the quiet-hours end time, used by `--dnd tomorrow`
    /// and the "Until tomorrow" preset. Falls back to tomorrow at the default
    /// wake time when the schedule is malformed.
    pub fn until_tomorrow(&self, now: SystemTime) -> SystemTime {
        if let Some(end) = self.schedule.next_end(now) {
            return end;
        }
        let end = self
            .schedule
            .end_minutes()
            .unwrap_or(DEFAULT_DND_WAKE_MINUTES);
        local_now(now)
            .and_then(|local| local_time_at(local.day_number + 1, end))
            .unwrap_or_else(|| now + Duration::from_secs(24 * 60 * 60))
    }

    fn until_time(&self) -> Option<SystemTime> {
        self.until
            .and_then(|seconds| UNIX_EPOCH.checked_add(Duration::from_secs(seconds)))
    }

    fn override_time(&self) -> Option<SystemTime> {
        self.override_until
            .and_then(|seconds| UNIX_EPOCH.checked_add(Duration::from_secs(seconds)))
    }
}

impl Serialize for DoNotDisturbSettings {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        #[derive(Serialize)]
        struct Persisted<'a> {
            mode: DoNotDisturbMode,
            until: Option<u64>,
            override_until: Option<u64>,
            schedule: &'a QuietHours,
        }
        Persisted {
            mode: self.mode,
            until: self.until,
            override_until: self.override_until,
            schedule: &self.schedule,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for DoNotDisturbSettings {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct Persisted {
            mode: DoNotDisturbMode,
            until: Option<u64>,
            override_until: Option<u64>,
            schedule: QuietHours,
        }

        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            /// Settings written before scheduling landed stored a plain bool.
            Legacy(bool),
            Current(Persisted),
        }

        Ok(match Repr::deserialize(deserializer)? {
            Repr::Legacy(true) => Self {
                mode: DoNotDisturbMode::On,
                ..Self::default()
            },
            Repr::Legacy(false) => Self::default(),
            Repr::Current(persisted) => Self {
                mode: persisted.mode,
                until: persisted.until,
                override_until: persisted.override_until,
                schedule: persisted.schedule,
            },
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LocalDateTime {
    year: i64,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    /// Days since 1970-01-01 in the local calendar.
    day_number: i64,
    /// Monday is 0, Sunday is 6.
    weekday: usize,
}

fn unix_seconds(now: SystemTime) -> u64 {
    now.duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

#[cfg(unix)]
fn local_now(now: SystemTime) -> Option<LocalDateTime> {
    let seconds = i64::try_from(unix_seconds(now)).ok()?;
    let seconds: libc::time_t = seconds as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let result = unsafe { libc::localtime_r(&seconds, &mut tm) };
    if result.is_null() {
        return None;
    }
    let year = i64::from(tm.tm_year) + 1900;
    let month = u32::try_from(tm.tm_mon + 1).ok()?;
    let day = u32::try_from(tm.tm_mday).ok()?;
    Some(LocalDateTime {
        year,
        month,
        day,
        hour: u32::try_from(tm.tm_hour).ok()?,
        minute: u32::try_from(tm.tm_min).ok()?,
        day_number: days_from_civil(year, month, day),
        weekday: (usize::try_from(tm.tm_wday).ok()? + 6) % 7,
    })
}

/// Resolves a local wall-clock instant through libc's `mktime`, which applies
/// the desktop timezone and DST rules. A time that falls in a DST gap is
/// normalized forward by libc; an ambiguous repeated time resolves to the
/// first occurrence.
#[cfg(unix)]
fn local_time_at(day_number: i64, minutes: u32) -> Option<SystemTime> {
    let (year, month, day) = civil_from_days(day_number);
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = i32::try_from(year - 1900).ok()?;
    tm.tm_mon = i32::try_from(month).ok()? - 1;
    tm.tm_mday = i32::try_from(day).ok()?;
    tm.tm_hour = i32::try_from(minutes / 60).ok()?;
    tm.tm_min = i32::try_from(minutes % 60).ok()?;
    tm.tm_sec = 0;
    tm.tm_isdst = -1;
    let seconds = unsafe { libc::mktime(&mut tm) };
    if seconds == -1 {
        return None;
    }
    UNIX_EPOCH.checked_add(Duration::from_secs(u64::try_from(seconds).ok()?))
}

#[cfg(target_os = "windows")]
fn local_now(now: SystemTime) -> Option<LocalDateTime> {
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    use windows_sys::Win32::System::Time::SystemTimeToTzSpecificLocalTime;

    let seconds = unix_seconds(now);
    let day_number = (seconds / 86_400) as i64;
    let remainder = seconds % 86_400;
    let (year, month, day) = civil_from_days(day_number);
    let utc = SYSTEMTIME {
        wYear: u16::try_from(year).ok()?,
        wMonth: u16::try_from(month).ok()?,
        wDayOfWeek: 0,
        wDay: u16::try_from(day).ok()?,
        wHour: u16::try_from(remainder / 3_600).ok()?,
        wMinute: u16::try_from((remainder % 3_600) / 60).ok()?,
        wSecond: u16::try_from(remainder % 60).ok()?,
        wMilliseconds: 0,
    };
    let mut local = SYSTEMTIME::default();
    // SAFETY: both pointers are valid SYSTEMTIME values for the call.
    let converted = unsafe { SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) };
    if converted == 0 {
        return None;
    }
    let year = i64::from(local.wYear);
    let month = u32::from(local.wMonth);
    let day = u32::from(local.wDay);
    let local_day = days_from_civil(year, month, day);
    Some(LocalDateTime {
        year,
        month,
        day,
        hour: u32::from(local.wHour),
        minute: u32::from(local.wMinute),
        day_number: local_day,
        weekday: weekday_for_day(local_day),
    })
}

#[cfg(target_os = "windows")]
fn local_time_at(day_number: i64, minutes: u32) -> Option<SystemTime> {
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    use windows_sys::Win32::System::Time::TzSpecificLocalTimeToSystemTime;

    let (year, month, day) = civil_from_days(day_number);
    let local = SYSTEMTIME {
        wYear: u16::try_from(year).ok()?,
        wMonth: u16::try_from(month).ok()?,
        wDayOfWeek: 0,
        wDay: u16::try_from(day).ok()?,
        wHour: u16::try_from(minutes / 60).ok()?,
        wMinute: u16::try_from(minutes % 60).ok()?,
        wSecond: 0,
        wMilliseconds: 0,
    };
    let mut utc = SYSTEMTIME::default();
    // SAFETY: both pointers are valid SYSTEMTIME values for the call.
    let converted = unsafe { TzSpecificLocalTimeToSystemTime(std::ptr::null(), &local, &mut utc) };
    if converted == 0 {
        return None;
    }
    let days = days_from_civil(
        i64::from(utc.wYear),
        u32::from(utc.wMonth),
        u32::from(utc.wDay),
    );
    if days < 0 {
        return None;
    }
    let seconds = days * 86_400
        + i64::from(utc.wHour) * 3_600
        + i64::from(utc.wMinute) * 60
        + i64::from(utc.wSecond);
    UNIX_EPOCH.checked_add(Duration::from_secs(u64::try_from(seconds).ok()?))
}

fn weekday_for_day(day_number: i64) -> usize {
    (day_number + 3).rem_euclid(7) as usize
}

fn format_local_point(target: SystemTime, now: SystemTime) -> String {
    let (Some(target), Some(now)) = (local_now(target), local_now(now)) else {
        return format_timestamp(target);
    };
    let time = format!("{:02}:{:02}", target.hour, target.minute);
    if target.day_number == now.day_number {
        return time;
    }
    if target.day_number == now.day_number + 1 {
        return tr!("tomorrow {time}", time = time);
    }
    let months = if crate::i18n::active_language() == crate::i18n::Language::Spanish {
        [
            "ene", "feb", "mar", "abr", "may", "jun", "jul", "ago", "sep", "oct", "nov", "dic",
        ]
    } else {
        MONTH_NAMES
    };
    let month = months
        .get(target.month.saturating_sub(1) as usize)
        .copied()
        .unwrap_or("?");
    if target.year == now.year {
        format!("{month} {} {time}", target.day)
    } else {
        format!("{month} {} {} {time}", target.day, target.year)
    }
}

fn format_remaining(target: SystemTime, now: SystemTime) -> String {
    let seconds = target.duration_since(now).unwrap_or_default().as_secs();
    if seconds < 60 {
        return t!("less than 1m left").to_string();
    }
    let minutes = seconds / 60;
    if minutes < 60 {
        return tr!("{minutes}m left", minutes = minutes);
    }
    let hours = minutes / 60;
    let minutes = minutes % 60;
    if hours < 24 {
        if minutes == 0 {
            return tr!("{hours}h left", hours = hours);
        }
        return tr!("{hours}h {minutes}m left", hours = hours, minutes = minutes);
    }
    let days = hours / 24;
    let hours = hours % 24;
    if hours == 0 {
        tr!("{days}d left", days = days)
    } else {
        tr!("{days}d {hours}h left", days = days, hours = hours)
    }
}

/// How much of a WhatsApp message a native notification may reveal.
///
/// The value is persisted as a stable slug. Unknown slugs fall back to `Full`,
/// which keeps settings files written before this option existed readable.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NotificationPrivacy {
    /// Sender and message text, the behavior before this option existed.
    #[default]
    Full,
    /// Sender name only, with a generic body.
    SenderOnly,
    /// A generic message with no sender or content.
    Hidden,
}

impl NotificationPrivacy {
    pub const ALL: [Self; 3] = [Self::Full, Self::SenderOnly, Self::Hidden];

    pub fn slug(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::SenderOnly => "sender_only",
            Self::Hidden => "hidden",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Full => t!("Full preview"),
            Self::SenderOnly => t!("Sender only"),
            Self::Hidden => t!("Hidden"),
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Full => t!("Shows the sender and the message text."),
            Self::SenderOnly => t!("Shows the sender name but hides the message text."),
            Self::Hidden => t!("Shows a generic message with no sender or content."),
        }
    }
}

impl Serialize for NotificationPrivacy {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.slug())
    }
}

impl<'de> Deserialize<'de> for NotificationPrivacy {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Ok(match value.trim().to_ascii_lowercase().as_str() {
            "sender_only" | "sender-only" | "sender" => Self::SenderOnly,
            "hidden" | "minimal" | "none" => Self::Hidden,
            _ => Self::Full,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Settings {
    pub version: u32,
    pub accounts: Vec<Account>,
    pub active_account: Option<String>,
    pub theme: ThemeMode,
    pub zoom: f64,
    pub notifications: bool,
    pub connection_notifications: bool,
    /// Prefixes the window title with the account's unread count, for example
    /// `(3) OxideZap — Work`. Disabling it keeps the tray badge and titlebar
    /// badge unchanged.
    pub show_unread_in_title: bool,
    pub do_not_disturb: DoNotDisturbSettings,
    /// How much of a message a native notification may reveal.
    pub notification_privacy: NotificationPrivacy,
    /// Downgrades every notification to `Hidden` while the app lock is active.
    /// Enabled by default so locking the app never exposes notification text.
    pub hide_notification_previews_when_locked: bool,
    pub close_to_tray: bool,
    pub start_at_login: bool,
    pub automatic_update_checks: bool,
    pub skipped_update_version: Option<String>,
    /// Downloads and installs a new release in the background when one is
    /// published. Off by default. The new version starts on the next launch;
    /// Settings > About offers a restart button in the meantime.
    pub auto_update: bool,
    /// RFC 3339 UTC timestamp of the last successful storage cleanup, shown in
    /// Settings > Storage. `None` means the user has never cleaned anything.
    pub last_storage_cleanup: Option<String>,
    pub downloads_directory: Option<String>,
    pub downloads_account_folders: bool,
    pub downloads_date_folders: bool,
    /// Enables the injected media action menu. It is experimental because it
    /// depends on WhatsApp Web's markup, and it is always limited to media the
    /// signed-in page already decrypted and displayed.
    pub media_actions: bool,
    pub remember_bounds: bool,
    pub shortcut: String,
    pub boss_key: String,
    /// Interface language of the native shell. WhatsApp Web content keeps its
    /// own language and is never translated by OxideZap.
    pub language: crate::i18n::Language,
    /// Optional global shortcut that opens the command palette. Empty means the
    /// palette is only reachable from inside the native window.
    pub command_palette_shortcut: String,
    pub lock: LockSettings,
    pub writing: WritingSettings,
    pub network: NetworkSettings,
    pub memory: MemorySettings,
    /// Battery saver and automatic power-source detection. Older files without
    /// this field deserialize to `Normal`, preserving their behavior.
    pub performance: performance::PerformanceSettings,
    /// Experimental WhatsApp Web CSS. Missing fields in older settings files
    /// fall back to the disabled default.
    pub appearance: AppearanceSettings,
    /// High contrast, native text size, and reduced motion. Missing fields in
    /// older settings files fall back to the pre-accessibility defaults.
    pub accessibility: AccessibilitySettings,
    /// Whether the user finished or skipped the first-run guide. It is
    /// persisted so the guide is shown only once; Settings > General can
    /// reopen it at any time without changing this value.
    pub onboarding_completed: bool,
    /// Version of the guide that was last completed or skipped. Reserved for
    /// future releases that need to present a new page to existing users.
    pub onboarding_version: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            version: SETTINGS_VERSION,
            accounts: Vec::new(),
            active_account: None,
            theme: ThemeMode::System,
            zoom: 1.0,
            notifications: true,
            connection_notifications: true,
            show_unread_in_title: true,
            do_not_disturb: DoNotDisturbSettings::default(),
            notification_privacy: NotificationPrivacy::Full,
            hide_notification_previews_when_locked: true,
            close_to_tray: true,
            start_at_login: false,
            automatic_update_checks: true,
            skipped_update_version: None,
            auto_update: false,
            last_storage_cleanup: None,
            downloads_directory: None,
            downloads_account_folders: true,
            downloads_date_folders: false,
            media_actions: true,
            remember_bounds: true,
            shortcut: DEFAULT_SHORTCUT.to_string(),
            boss_key: DEFAULT_BOSS_KEY.to_string(),
            language: crate::i18n::Language::System,
            command_palette_shortcut: String::new(),
            lock: LockSettings::default(),
            writing: WritingSettings::default(),
            network: NetworkSettings::default(),
            memory: MemorySettings::default(),
            performance: performance::PerformanceSettings::default(),
            appearance: AppearanceSettings::default(),
            accessibility: AccessibilitySettings::default(),
            onboarding_completed: false,
            onboarding_version: 0,
        }
    }
}

impl Settings {
    pub fn load_or_default(path: &Path) -> Self {
        match Self::load(path) {
            Ok(settings) => settings,
            Err(error) => {
                if path.exists() {
                    let backup = path.with_extension("json.broken");
                    match fs::read(path) {
                        Ok(data) => {
                            if let Err(backup_error) =
                                crate::paths::write_private_file(&backup, &data)
                            {
                                warn!(
                                    %backup_error,
                                    "could not write the settings backup"
                                );
                            }
                        }
                        Err(backup_error) => {
                            warn!(%backup_error, "could not read the settings file for backup");
                        }
                    }
                    warn!(
                        path = %path.display(),
                        backup = %backup.display(),
                        %error,
                        "could not read settings; starting from defaults"
                    );
                }
                let mut settings = Self::default();
                settings.ensure_first_account();
                settings
            }
        }
    }

    pub fn load(path: &Path) -> Result<Self> {
        let data = fs::read(path).with_context(|| format!("could not read {}", path.display()))?;
        let mut settings: Self = serde_json::from_slice(&data)
            .with_context(|| format!("could not parse {}", path.display()))?;
        settings.normalize();
        Ok(settings)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            crate::paths::create_private_dir(parent)
                .with_context(|| format!("could not create {}", parent.display()))?;
        }
        let data = serde_json::to_vec_pretty(self).context("could not serialize settings")?;
        let tmp = path.with_extension("json.tmp");
        crate::paths::write_private_file(&tmp, &data)
            .with_context(|| format!("could not write {}", tmp.display()))?;
        fs::rename(&tmp, path).with_context(|| format!("could not replace {}", path.display()))?;
        crate::paths::restrict_file(path)
            .with_context(|| format!("could not restrict {}", path.display()))?;
        info!(path = %path.display(), "settings saved");
        Ok(())
    }

    pub fn normalize(&mut self) {
        self.version = SETTINGS_VERSION;
        self.zoom = clamp_zoom(self.zoom);
        self.shortcut = self.shortcut.trim().to_string();
        self.boss_key = self.boss_key.trim().to_string();
        if self.shortcut.is_empty() || crate::shortcut::Shortcut::parse(&self.shortcut).is_err() {
            self.shortcut = DEFAULT_SHORTCUT.to_string();
        }
        if self.boss_key.is_empty() || crate::shortcut::Shortcut::parse(&self.boss_key).is_err() {
            self.boss_key = DEFAULT_BOSS_KEY.to_string();
        }
        let shortcut = crate::shortcut::Shortcut::parse(&self.shortcut).ok();
        let boss_key = crate::shortcut::Shortcut::parse(&self.boss_key).ok();
        if shortcut.is_some() && shortcut == boss_key {
            self.boss_key = if self.shortcut == DEFAULT_BOSS_KEY {
                DEFAULT_SHORTCUT.to_string()
            } else {
                DEFAULT_BOSS_KEY.to_string()
            };
        }
        self.command_palette_shortcut = self.command_palette_shortcut.trim().to_string();
        if !self.command_palette_shortcut.is_empty()
            && crate::shortcut::Shortcut::parse(&self.command_palette_shortcut).is_err()
        {
            self.command_palette_shortcut.clear();
        }
        self.lock.idle_minutes = self.lock.idle_minutes.min(240);
        if self.lock.hash.is_none() {
            self.lock.enabled = false;
        }
        self.memory.normalize();
        self.writing.normalize();
        self.do_not_disturb.normalize();
        self.appearance.normalize();
        self.accessibility.normalize();
        self.network.proxy.manual.normalize();
        if let Some(directory) = self.downloads_directory.take() {
            self.downloads_directory = crate::paths::valid_directory_setting(&directory)
                .map(|path| path.to_string_lossy().to_string());
        }
        self.ensure_first_account();
        self.normalize_account_ids();
        for account in &mut self.accounts {
            account.appearance.normalize();
            account.normalize_identity();
            account.normalize_bounds();
        }
        if self
            .active_account
            .as_ref()
            .is_none_or(|id| self.account(id).is_none())
        {
            self.active_account = self.accounts.first().map(|account| account.id.clone());
        }
    }

    /// Settings files and exports are untrusted input: account ids become
    /// profile directory names and runtime map keys. Unsafe, empty, or
    /// duplicate ids are replaced with fresh UUIDs instead of ever reaching the
    /// filesystem.
    fn normalize_account_ids(&mut self) {
        let mut seen = HashSet::new();
        for account in &mut self.accounts {
            let original = account.id.clone();
            let safe = crate::settings::storage::is_safe_account_id(&original);
            if safe && seen.insert(original.clone()) {
                continue;
            }
            let mut replacement = Uuid::new_v4().to_string();
            while !seen.insert(replacement.clone()) {
                replacement = Uuid::new_v4().to_string();
            }
            account.id = replacement;
            if !safe && self.active_account.as_deref() == Some(original.as_str()) {
                self.active_account = Some(account.id.clone());
            }
        }
    }

    pub fn ensure_first_account(&mut self) -> bool {
        if self.accounts.is_empty() {
            let account = Account::new("Personal");
            self.active_account = Some(account.id.clone());
            self.accounts.push(account);
            return true;
        }
        false
    }

    /// Records that the first-run guide was finished, skipped, or dismissed.
    /// Every way of leaving the guide goes through this method, so it opens
    /// only once for a new installation.
    pub fn mark_onboarding_completed(&mut self) {
        self.onboarding_completed = true;
        self.onboarding_version = ONBOARDING_VERSION;
    }

    pub fn account(&self, id: &str) -> Option<&Account> {
        self.accounts.iter().find(|account| account.id == id)
    }

    pub fn account_mut(&mut self, id: &str) -> Option<&mut Account> {
        self.accounts.iter_mut().find(|account| account.id == id)
    }

    pub fn add_account(&mut self, name: impl Into<String>) -> String {
        let account = Account::new(name);
        let id = account.id.clone();
        self.accounts.push(account);
        id
    }

    pub fn remove_account(&mut self, id: &str) -> Option<Account> {
        let index = self.accounts.iter().position(|account| account.id == id)?;
        let removed = self.accounts.remove(index);
        if self.active_account.as_deref() == Some(id) {
            self.active_account = self.accounts.first().map(|account| account.id.clone());
        }
        Some(removed)
    }

    pub fn rename_account(&mut self, id: &str, name: impl Into<String>) -> bool {
        let Some(account) = self.account_mut(id) else {
            return false;
        };
        let name = name.into();
        let name = name.trim();
        if name.is_empty() {
            return false;
        }
        account.name = name.to_string();
        true
    }

    pub fn set_account_accent(&mut self, id: &str, accent: Option<&str>) -> bool {
        self.account_mut(id)
            .is_some_and(|account| account.set_accent(accent))
    }

    pub fn set_account_avatar(&mut self, id: &str, avatar: Option<&str>) -> bool {
        self.account_mut(id)
            .is_some_and(|account| account.set_avatar(avatar))
    }

    pub fn reset_account_identity(&mut self, id: &str) -> bool {
        self.account_mut(id)
            .is_some_and(|account| account.reset_identity())
    }

    pub fn set_unread(&mut self, id: &str, unread: u32) -> bool {
        let Some(account) = self.account_mut(id) else {
            return false;
        };
        if account.unread == unread {
            return false;
        }
        account.unread = unread;
        true
    }

    pub fn total_unread(&self) -> u32 {
        self.accounts.iter().map(|account| account.unread).sum()
    }

    pub fn set_muted(&mut self, id: &str, muted: bool) -> bool {
        let Some(account) = self.account_mut(id) else {
            return false;
        };
        if account.muted == muted {
            return false;
        }
        account.muted = muted;
        true
    }

    pub fn set_notification_sound(&mut self, id: &str, enabled: bool) -> bool {
        let Some(account) = self.account_mut(id) else {
            return false;
        };
        if account.notification_sound == enabled {
            return false;
        }
        account.notification_sound = enabled;
        true
    }

    pub fn set_do_not_disturb(&mut self, enabled: bool) -> bool {
        if enabled {
            self.do_not_disturb.set_indefinite()
        } else {
            self.do_not_disturb.set_off()
        }
    }

    pub fn set_notification_privacy(&mut self, privacy: NotificationPrivacy) -> bool {
        if self.notification_privacy == privacy {
            return false;
        }
        self.notification_privacy = privacy;
        true
    }

    pub fn set_hide_notification_previews_when_locked(&mut self, enabled: bool) -> bool {
        if self.hide_notification_previews_when_locked == enabled {
            return false;
        }
        self.hide_notification_previews_when_locked = enabled;
        true
    }

    /// A muted account, the global Do Not Disturb state, or the recurring
    /// quiet-hours schedule suppresses message notifications. Download, crash,
    /// and error notifications use their own gates; the unread counters and the
    /// tray badge keep updating in every case.
    pub fn message_notifications_enabled(&self, account_id: &str) -> bool {
        self.message_notifications_enabled_at(account_id, SystemTime::now())
    }

    pub fn message_notifications_enabled_at(&self, account_id: &str, now: SystemTime) -> bool {
        self.notifications
            && !self.do_not_disturb.is_active(now)
            && self
                .account(account_id)
                .is_some_and(|account| !account.muted)
    }

    pub fn notification_sound_enabled(&self, account_id: &str) -> bool {
        self.notification_sound_enabled_at(account_id, SystemTime::now())
    }

    pub fn notification_sound_enabled_at(&self, account_id: &str, now: SystemTime) -> bool {
        self.message_notifications_enabled_at(account_id, now)
            && self
                .account(account_id)
                .is_some_and(|account| account.notification_sound)
    }

    /// Connection notifications are opt-in on top of the global notification
    /// switch and obey the same Do Not Disturb, quiet-hours, and per-account
    /// mute rules as message notifications.
    pub fn connection_notifications_enabled(&self, account_id: &str) -> bool {
        self.connection_notifications_enabled_at(account_id, SystemTime::now())
    }

    pub fn connection_notifications_enabled_at(&self, account_id: &str, now: SystemTime) -> bool {
        self.connection_notifications && self.message_notifications_enabled_at(account_id, now)
    }

    /// Native notifications that only depend on the global toggle, such as
    /// download progress, use this alongside the Do Not Disturb check in
    /// `notify::notifications_allowed`.
    pub fn native_notifications_enabled_at(&self, now: SystemTime) -> bool {
        self.notifications && !self.do_not_disturb.is_active(now)
    }

    pub fn set_zoom(&mut self, zoom: f64) -> bool {
        let zoom = clamp_zoom(zoom);
        if (self.zoom - zoom).abs() < f64::EPSILON {
            return false;
        }
        self.zoom = zoom;
        true
    }

    pub fn set_high_contrast(&mut self, high_contrast: bool) -> bool {
        if self.accessibility.high_contrast == high_contrast {
            return false;
        }
        self.accessibility.high_contrast = high_contrast;
        true
    }

    pub fn set_font_scale(&mut self, font_scale: FontScale) -> bool {
        if self.accessibility.font_scale == font_scale {
            return false;
        }
        self.accessibility.font_scale = font_scale;
        true
    }

    pub fn set_reduce_motion(&mut self, reduce_motion: bool) -> bool {
        if self.accessibility.reduce_motion == reduce_motion {
            return false;
        }
        self.accessibility.reduce_motion = reduce_motion;
        true
    }

    pub fn set_theme(&mut self, theme: ThemeMode) -> bool {
        if self.theme == theme {
            return false;
        }
        self.theme = theme;
        true
    }

    /// Theme actually used by an account window: its own override wins, then
    /// the global theme.
    pub fn effective_theme(&self, id: &str) -> ThemeMode {
        self.account(id)
            .map(|account| account.appearance.resolve_theme(self.theme))
            .unwrap_or(self.theme)
    }

    /// WhatsApp zoom actually applied to an account: its own override wins,
    /// then the global zoom. Both are clamped to the supported range.
    pub fn effective_zoom(&self, id: &str) -> f64 {
        self.account(id)
            .map(|account| account.appearance.resolve_zoom(self.zoom))
            .unwrap_or_else(|| clamp_zoom(self.zoom))
    }

    pub fn set_account_theme(&mut self, id: &str, theme: AccountTheme) -> bool {
        let Some(account) = self.account_mut(id) else {
            return false;
        };
        account.appearance.set_theme(theme)
    }

    pub fn set_account_zoom(&mut self, id: &str, zoom: Option<f64>) -> bool {
        let Some(account) = self.account_mut(id) else {
            return false;
        };
        account.appearance.set_zoom(zoom)
    }

    /// Copies one account's appearance overrides to every other account. This
    /// is an explicit bulk action; ordinary changes never touch other accounts.
    pub fn apply_account_appearance_to_all(&mut self, source_id: &str) -> bool {
        let Some(appearance) = self
            .account(source_id)
            .map(|account| account.appearance.clone())
        else {
            return false;
        };
        let mut changed = false;
        for account in &mut self.accounts {
            if account.id != source_id && account.appearance != appearance {
                account.appearance = appearance.clone();
                changed = true;
            }
        }
        changed
    }

    pub fn first_account_id(&self) -> Option<String> {
        self.accounts.first().map(|account| account.id.clone())
    }

    pub fn active_account_id(&self) -> Option<String> {
        self.active_account
            .clone()
            .or_else(|| self.first_account_id())
    }
}

pub fn clamp_zoom(zoom: f64) -> f64 {
    if !zoom.is_finite() {
        return 1.0;
    }
    zoom.clamp(MIN_ZOOM, MAX_ZOOM)
}

/// Human-readable effective appearance for the account titlebar and the
/// per-account settings, for example `Dark · 110%`.
pub fn appearance_summary(theme: ThemeMode, zoom: f64) -> String {
    tr!(
        "{theme} · {zoom}%",
        theme = theme.label(),
        zoom = percent(zoom)
    )
}

/// Decides whether the first-run guide should open at startup.
///
/// `fresh_install` is true only when no settings file existed before this
/// launch. It is deliberately separate from the account list: `normalize()`
/// always creates a first account, so an empty list cannot distinguish a new
/// installation from an existing one. Older settings files have neither
/// onboarding field and deserialize to `false`; the missing settings file
/// check keeps them from being interrupted by a guide they never asked for.
pub fn should_show_onboarding(settings: &Settings, fresh_install: bool) -> bool {
    !settings.onboarding_completed && (fresh_install || settings.accounts.is_empty())
}

/// Portable settings document written by "Export settings" and read by
/// "Import settings". It contains only preferences: account sessions, cookies,
/// chat data, runtime state, and the app-lock password hash are never written.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SettingsExport {
    pub version: u32,
    pub exported_at: String,
    pub settings: Settings,
}

impl SettingsExport {
    /// Builds an export from live settings. The lock password hash is removed,
    /// the app lock is disabled, and per-account runtime state (unread counts
    /// and window bounds) is reset so the result is portable and free of
    /// secrets.
    pub fn new(settings: &Settings, now: SystemTime) -> Self {
        Self {
            version: SETTINGS_EXPORT_VERSION,
            exported_at: format_timestamp(now),
            settings: exportable_settings(settings),
        }
    }

    pub fn to_json(&self) -> Result<String> {
        serde_json::to_string_pretty(self).context("could not serialize the settings export")
    }

    /// Parses and validates an export. Unknown fields are tolerated, the
    /// version must match exactly, oversized input is rejected before parsing,
    /// and any lock password hash in the file is discarded.
    pub fn from_bytes(bytes: &[u8]) -> Result<Settings> {
        if bytes.len() as u64 > MAX_IMPORT_BYTES {
            bail!(
                "{}",
                tr!(
                    "The settings export is too large ({bytes} bytes; the limit is {limit} bytes).",
                    bytes = bytes.len(),
                    limit = MAX_IMPORT_BYTES
                )
            );
        }
        let export: Self = serde_json::from_slice(bytes).map_err(|_| {
            anyhow::anyhow!(
                "{}",
                t!("The file is not a valid OxideZap settings export.")
            )
        })?;
        export.into_settings()
    }

    fn into_settings(self) -> Result<Settings> {
        if self.version != SETTINGS_EXPORT_VERSION {
            bail!(
                "{}",
                tr!(
                    "Unsupported settings export version {version}; this build supports version {supported}.",
                    version = self.version,
                    supported = SETTINGS_EXPORT_VERSION
                )
            );
        }
        let mut settings = self.settings;
        scrub_lock_password(&mut settings);
        scrub_proxy_credentials(&mut settings);
        scrub_custom_css(&mut settings);
        scrub_do_not_disturb_runtime(&mut settings);
        settings.normalize();
        Ok(settings)
    }
}

/// Removes every trace of the app-lock password. Exports never carry it and
/// imports never accept one from a file.
fn scrub_lock_password(settings: &mut Settings) {
    settings.lock.hash = None;
    settings.lock.enabled = false;
    settings.lock.lock_on_launch = false;
    settings.lock.lock_on_hide = false;
    settings.lock.lock_on_suspend = false;
    settings.lock.lock_on_screen_lock = false;
    settings.lock.idle_minutes = 0;
}

/// Proxy credentials stay in the main settings file but never travel through
/// an export or an import. Automatic backups still contain them, just like the
/// app-lock hash, and are written with `0600` permissions.
fn scrub_proxy_credentials(settings: &mut Settings) {
    settings.network.proxy.manual.username.clear();
    settings.network.proxy.manual.password.clear();
}

/// Experimental CSS is machine-specific and can embed large data URIs, so it
/// never travels through an export or an import. Keeping the enable flag
/// without the stylesheet would be misleading, so both are cleared.
fn scrub_custom_css(settings: &mut Settings) {
    settings.appearance = AppearanceSettings::default();
}

/// A timed DND countdown and a "skip this period" override are runtime state,
/// not portable preferences. The recurring quiet-hours configuration is kept
/// so an imported export restores the user's schedule without unexpectedly
/// starting a countdown on the new machine.
fn scrub_do_not_disturb_runtime(settings: &mut Settings) {
    settings.do_not_disturb.until = None;
    settings.do_not_disturb.override_until = None;
    if settings.do_not_disturb.mode == DoNotDisturbMode::On {
        settings.do_not_disturb.mode = DoNotDisturbMode::Off;
    }
}

fn exportable_settings(settings: &Settings) -> Settings {
    let mut settings = settings.clone();
    scrub_lock_password(&mut settings);
    scrub_proxy_credentials(&mut settings);
    scrub_custom_css(&mut settings);
    scrub_do_not_disturb_runtime(&mut settings);
    for account in &mut settings.accounts {
        account.unread = 0;
        account.bounds = None;
        account.maximized = false;
        account.normal_bounds = None;
        account.mini_bounds = None;
        account.bounds_by_monitor.clear();
    }
    settings.normalize();
    settings
}

/// A validated, normalized settings file ready to be applied, together with a
/// human-readable list of the preferences that would change.
#[derive(Clone, Debug)]
pub struct ImportPreview {
    pub settings: Settings,
    pub changes: Vec<String>,
}

impl ImportPreview {
    pub fn from_bytes(bytes: &[u8], current: &Settings) -> Result<Self> {
        let settings = SettingsExport::from_bytes(bytes)?;
        let changes = describe_changes(current, &settings);
        Ok(Self { settings, changes })
    }

    /// Reads an export from disk, rejecting files larger than
    /// `MAX_IMPORT_BYTES` before they are allocated or parsed.
    pub fn from_path(path: &Path, current: &Settings) -> Result<Self> {
        let metadata = fs::metadata(path).map_err(|error| {
            anyhow::anyhow!(
                "{}",
                tr!(
                    "Could not inspect {path}: {error}",
                    path = path.display(),
                    error = error
                )
            )
        })?;
        if metadata.len() > MAX_IMPORT_BYTES {
            bail!(
                "{}",
                tr!(
                    "The settings export is too large ({bytes} bytes; the limit is {limit} bytes).",
                    bytes = metadata.len(),
                    limit = MAX_IMPORT_BYTES
                )
            );
        }
        let data = fs::read(path).map_err(|error| {
            anyhow::anyhow!(
                "{}",
                tr!(
                    "Could not read {path}: {error}",
                    path = path.display(),
                    error = error
                )
            )
        })?;
        Self::from_bytes(&data, current)
    }
}

fn describe_changes(current: &Settings, imported: &Settings) -> Vec<String> {
    let mut changes = Vec::new();
    if current.language != imported.language {
        changes.push(tr!(
            "Interface language: {from} -> {to}",
            from = current.language.label(),
            to = imported.language.label()
        ));
    }
    if current.theme != imported.theme {
        changes.push(tr!(
            "Theme: {from} -> {to}",
            from = current.theme.label(),
            to = imported.theme.label()
        ));
    }
    if (current.zoom - imported.zoom).abs() >= 0.001 {
        changes.push(tr!(
            "Zoom: {from}% -> {to}%",
            from = percent(current.zoom),
            to = percent(imported.zoom)
        ));
    }
    if current.accessibility.high_contrast != imported.accessibility.high_contrast {
        changes.push(tr!(
            "High contrast: {state}",
            state = on_off(imported.accessibility.high_contrast)
        ));
    }
    if current.accessibility.font_scale != imported.accessibility.font_scale {
        changes.push(tr!(
            "Text size: {from}% -> {to}%",
            from = current.accessibility.font_scale.percent(),
            to = imported.accessibility.font_scale.percent()
        ));
    }
    if current.accessibility.reduce_motion != imported.accessibility.reduce_motion {
        changes.push(tr!(
            "Reduce motion: {state}",
            state = on_off(imported.accessibility.reduce_motion)
        ));
    }
    if current.appearance != imported.appearance {
        changes.push(tr!(
            "Experimental CSS: {state} (custom CSS is never imported)",
            state = on_off(imported.appearance.experimental_css)
        ));
    }
    if current.notifications != imported.notifications {
        changes.push(tr!(
            "Desktop notifications: {state}",
            state = on_off(imported.notifications)
        ));
    }
    if current.connection_notifications != imported.connection_notifications {
        changes.push(tr!(
            "Connection notifications: {state}",
            state = on_off(imported.connection_notifications)
        ));
    }
    if current.notification_privacy != imported.notification_privacy {
        changes.push(tr!(
            "Notification privacy: {from} -> {to}",
            from = current.notification_privacy.label(),
            to = imported.notification_privacy.label()
        ));
    }
    if current.hide_notification_previews_when_locked
        != imported.hide_notification_previews_when_locked
    {
        changes.push(tr!(
            "Hide previews when locked: {state}",
            state = on_off(imported.hide_notification_previews_when_locked)
        ));
    }
    if current.do_not_disturb.summary() != imported.do_not_disturb.summary() {
        changes.push(tr!(
            "Do not disturb: {state}",
            state = imported.do_not_disturb.summary()
        ));
    }
    if current.close_to_tray != imported.close_to_tray {
        changes.push(tr!(
            "Close to tray: {state}",
            state = on_off(imported.close_to_tray)
        ));
    }
    if current.start_at_login != imported.start_at_login {
        changes.push(tr!(
            "Launch at login: {state}",
            state = on_off(imported.start_at_login)
        ));
    }
    if current.remember_bounds != imported.remember_bounds {
        changes.push(tr!(
            "Remember window bounds: {state}",
            state = on_off(imported.remember_bounds)
        ));
    }
    if current.media_actions != imported.media_actions {
        changes.push(tr!(
            "Media action menu: {state}",
            state = on_off(imported.media_actions)
        ));
    }
    if current.shortcut != imported.shortcut {
        changes.push(tr!(
            "Global shortcut: {from} -> {to}",
            from = current.shortcut,
            to = imported.shortcut
        ));
    }
    if current.boss_key != imported.boss_key {
        changes.push(tr!(
            "Boss key: {from} -> {to}",
            from = current.boss_key,
            to = imported.boss_key
        ));
    }
    if current.command_palette_shortcut != imported.command_palette_shortcut {
        changes.push(tr!(
            "Command palette shortcut: {from} -> {to}",
            from = optional_shortcut(&current.command_palette_shortcut),
            to = optional_shortcut(&imported.command_palette_shortcut)
        ));
    }
    if current.memory != imported.memory {
        changes.push(tr!(
            "Low-memory mode: {state}",
            state = if imported.memory.suspend_hidden {
                tr!(
                    "release hidden accounts after {minutes} min",
                    minutes = imported.memory.suspend_after_minutes
                )
            } else {
                t!("off").to_string()
            }
        ));
    }
    if current.performance != imported.performance {
        changes.push(tr!(
            "Performance mode: {from} -> {to}",
            from = current.performance.mode.label(),
            to = imported.performance.mode.label()
        ));
    }
    if current.network.proxy.redacted_summary() != imported.network.proxy.redacted_summary() {
        changes.push(tr!(
            "Network proxy: {from} -> {to}",
            from = current.network.proxy.redacted_summary(),
            to = imported.network.proxy.redacted_summary()
        ));
    } else if current.network.proxy.manual.username != imported.network.proxy.manual.username
        || current.network.proxy.manual.password != imported.network.proxy.manual.password
    {
        changes.push(t!("Network proxy credentials: removed").to_string());
    }
    let current_accounts = account_names(current);
    let imported_accounts = account_names(imported);
    if current_accounts != imported_accounts {
        changes.push(tr!(
            "Accounts: {from} -> {to}",
            from = account_list(&current_accounts),
            to = account_list(&imported_accounts)
        ));
    }
    if changes.is_empty() {
        changes.push(t!("No preference changes.").to_string());
    }
    changes
}

fn percent(zoom: f64) -> u32 {
    (zoom * 100.0).round() as u32
}

fn on_off(value: bool) -> &'static str {
    if value { t!("on") } else { t!("off") }
}

fn optional_shortcut(value: &str) -> &str {
    if value.is_empty() { t!("off") } else { value }
}

fn account_names(settings: &Settings) -> Vec<String> {
    settings
        .accounts
        .iter()
        .map(|account| account.name.clone())
        .collect()
}

fn account_list(names: &[String]) -> String {
    if names.is_empty() {
        return "(none)".to_string();
    }
    names.join(", ")
}

/// Writes the full current settings (including the lock password hash) to a
/// dated, private backup file. Backups exist so a destructive import or reset
/// can be undone by restoring the file. The parent directory is created as
/// `0700` and the file is written as `0600` on Unix.
pub fn write_settings_backup(dir: &Path, settings: &Settings, now: SystemTime) -> Result<PathBuf> {
    crate::paths::create_private_dir(dir)
        .with_context(|| format!("could not create {}", dir.display()))?;
    let stamp = format_timestamp(now).replace(':', "-");
    let data =
        serde_json::to_vec_pretty(settings).context("could not serialize the settings backup")?;
    for attempt in 0..100 {
        let name = if attempt == 0 {
            format!("settings-{stamp}.json")
        } else {
            format!("settings-{stamp}-{attempt}.json")
        };
        let path = dir.join(name);
        if path.exists() {
            continue;
        }
        crate::paths::write_private_file(&path, &data)
            .with_context(|| format!("could not write {}", path.display()))?;
        return Ok(path);
    }
    bail!("could not choose a unique name for the settings backup")
}

/// Filename offered by the export file chooser, for example
/// `oxidezap-settings-2026-11-07T12-34-56Z.json`.
pub fn export_file_name(now: SystemTime) -> String {
    format!(
        "oxidezap-settings-{}.json",
        format_timestamp(now).replace(':', "-")
    )
}

/// Adds the `.json` extension when the user typed a name without one.
pub fn json_path(path: PathBuf) -> PathBuf {
    let is_json = path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("json"));
    if is_json {
        path
    } else {
        path.with_extension("json")
    }
}

/// Formats a `SystemTime` as an RFC 3339 UTC timestamp with second precision.
/// The conversion is pure so it can be tested without a clock.
pub fn format_timestamp(now: SystemTime) -> String {
    let seconds = now
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let days = (seconds / 86_400) as i64;
    let second_of_day = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    let hour = second_of_day / 3_600;
    let minute = (second_of_day % 3_600) / 60;
    let second = second_of_day % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Converts days since the Unix epoch to a proleptic Gregorian date.
/// Howard Hinnant's `civil_from_days` algorithm.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    let year = if month <= 2 { year + 1 } else { year };
    (year, month as u32, day as u32)
}

/// Converts a proleptic Gregorian date to days since the Unix epoch.
/// Howard Hinnant's `days_from_civil` algorithm; the inverse of
/// [`civil_from_days`].
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = year - if month <= 2 { 1 } else { 0 };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month_prime = if month > 2 {
        i64::from(month) - 3
    } else {
        i64::from(month) + 9
    };
    let day_of_year = (153 * month_prime + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Coalesces many settings changes into one debounced write.
///
/// The caller marks the state dirty, starts one timer when `mark_dirty`
/// returns a generation, and only writes when that generation is reported by
/// `timer_fired`. Later changes reuse the running timer instead of scheduling
/// another one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SaveDebounce {
    dirty: bool,
    scheduled: bool,
    generation: u64,
}

impl SaveDebounce {
    /// Marks the settings dirty. Returns the generation to pass to
    /// `timer_fired` when a new timer must be started, or `None` when a timer
    /// is already pending.
    pub fn mark_dirty(&mut self) -> Option<u64> {
        self.dirty = true;
        if self.scheduled {
            return None;
        }
        self.scheduled = true;
        self.generation = self.generation.wrapping_add(1);
        Some(self.generation)
    }

    /// Reports whether the timer with this generation should write. A stale
    /// timer never consumes a newer dirty state.
    pub fn timer_fired(&mut self, generation: u64) -> bool {
        if !self.scheduled || generation != self.generation {
            return false;
        }
        self.scheduled = false;
        std::mem::take(&mut self.dirty)
    }

    /// Cancels a pending timer, for example when the process is quitting and
    /// the settings are written synchronously.
    pub fn clear(&mut self) {
        self.dirty = false;
        self.scheduled = false;
    }
}

/// Serializes settings writes on a worker thread so JSON serialization and
/// disk I/O never run on the UI thread. A single worker also keeps writes
/// ordered: the last snapshot received is the last one written.
pub struct SettingsWriter {
    tx: Sender<WriteRequest>,
}

struct WriteRequest {
    settings: Settings,
    path: PathBuf,
    done: Option<Sender<()>>,
}

impl SettingsWriter {
    pub fn start() -> Self {
        let (tx, rx) = unbounded::<WriteRequest>();
        let thread = std::thread::Builder::new()
            .name("oxidezap-settings".to_string())
            .spawn(move || {
                while let Ok(request) = rx.recv() {
                    if let Err(error) = request.settings.save(&request.path) {
                        warn!(%error, "could not save settings");
                    }
                    if let Some(done) = request.done {
                        let _ = done.send(());
                    }
                }
            });
        if let Err(error) = thread {
            warn!(%error, "could not start the settings writer thread");
        }
        Self { tx }
    }

    /// Queues a save without blocking. The single worker writes snapshots in
    /// the order they were queued, so the newest state always wins.
    pub fn save(&self, settings: Settings, path: PathBuf) {
        let request = WriteRequest {
            settings,
            path,
            done: None,
        };
        if let Err(error) = self.tx.send(request) {
            let request = error.0;
            let _ = request.settings.save(&request.path);
        }
    }

    /// Queues the final save and waits for the worker to finish it. Used when
    /// quitting so the process does not exit before the last state is stored.
    pub fn save_and_wait(&self, settings: Settings, path: PathBuf) {
        let (done_tx, done_rx) = bounded(1);
        let request = WriteRequest {
            settings,
            path,
            done: Some(done_tx),
        };
        if let Err(error) = self.tx.send(request) {
            let request = error.0;
            let _ = request.settings.save(&request.path);
            return;
        }
        if done_rx.recv_timeout(Duration::from_secs(5)).is_err() {
            warn!("settings writer did not confirm the final save");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(year: i64, month: u32, day: u32, hour: u32, minute: u32) -> SystemTime {
        local_time_at(days_from_civil(year, month, day), hour * 60 + minute)
            .expect("a valid local time")
    }

    fn quiet_hours(start: &str, end: &str, days: [bool; 7]) -> DoNotDisturbSettings {
        DoNotDisturbSettings {
            mode: DoNotDisturbMode::Scheduled,
            until: None,
            override_until: None,
            schedule: QuietHours {
                start: start.to_string(),
                end: end.to_string(),
                days,
            },
        }
    }

    fn indefinite() -> DoNotDisturbSettings {
        DoNotDisturbSettings {
            mode: DoNotDisturbMode::On,
            ..DoNotDisturbSettings::default()
        }
    }

    #[test]
    fn defaults_are_valid() {
        let settings = Settings::default();
        assert_eq!(settings.version, SETTINGS_VERSION);
        assert_eq!(settings.zoom, 1.0);
        assert!(settings.notifications);
        assert!(settings.connection_notifications);
        assert_eq!(settings.do_not_disturb.mode, DoNotDisturbMode::Off);
        assert_eq!(settings.notification_privacy, NotificationPrivacy::Full);
        assert!(settings.hide_notification_previews_when_locked);
        assert_eq!(
            settings.do_not_disturb.schedule.start,
            DEFAULT_QUIET_HOURS_START
        );
        assert_eq!(
            settings.do_not_disturb.schedule.end,
            DEFAULT_QUIET_HOURS_END
        );
        assert!(settings.do_not_disturb.schedule.days.iter().all(|day| *day));
        assert!(settings.close_to_tray);
        assert!(!settings.lock.enabled);
    }

    #[test]
    fn low_memory_mode_is_off_by_default() {
        let settings = Settings::default();
        assert!(!settings.memory.suspend_hidden);
        assert_eq!(
            settings.memory.suspend_after_minutes,
            DEFAULT_SUSPEND_MINUTES
        );
        assert!(settings.memory.keep_active_account);
        assert_eq!(settings.memory.suspend_after(), None);
    }

    #[test]
    fn legacy_settings_without_memory_use_the_conservative_defaults() {
        let json = br#"{"version":1,"accounts":[]}"#;
        let settings: Settings = serde_json::from_slice(json).unwrap();

        assert!(!settings.memory.suspend_hidden);
        assert_eq!(
            settings.memory.suspend_after_minutes,
            DEFAULT_SUSPEND_MINUTES
        );
        assert!(settings.memory.keep_active_account);
    }

    #[test]
    fn memory_delay_is_normalized_to_a_supported_range() {
        let mut memory = MemorySettings {
            suspend_hidden: true,
            suspend_after_minutes: 0,
            keep_active_account: true,
        };
        memory.normalize();
        assert_eq!(memory.suspend_after_minutes, DEFAULT_SUSPEND_MINUTES);

        memory.suspend_after_minutes = 1;
        memory.normalize();
        assert_eq!(memory.suspend_after_minutes, MIN_SUSPEND_MINUTES);

        memory.suspend_after_minutes = 999;
        memory.normalize();
        assert_eq!(memory.suspend_after_minutes, MAX_SUSPEND_MINUTES);
    }

    #[test]
    fn enabled_memory_mode_reports_the_suspend_delay() {
        let memory = MemorySettings {
            suspend_hidden: true,
            suspend_after_minutes: 15,
            keep_active_account: true,
        };

        assert_eq!(memory.suspend_after(), Some(Duration::from_secs(15 * 60)));

        let disabled = MemorySettings {
            suspend_hidden: false,
            ..memory
        };
        assert_eq!(disabled.suspend_after(), None);
    }

    #[test]
    fn memory_settings_round_trip() {
        let memory = MemorySettings {
            suspend_hidden: true,
            suspend_after_minutes: 60,
            keep_active_account: false,
        };

        let json = serde_json::to_string(&memory).unwrap();
        assert!(json.contains("\"suspend_hidden\":true"));
        assert!(json.contains("\"suspend_after_minutes\":60"));
        assert!(json.contains("\"keep_active_account\":false"));

        let loaded: MemorySettings = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded, memory);
    }

    #[test]
    fn lock_on_suspend_and_screen_lock_default_to_enabled() {
        let settings = Settings::default();
        assert!(settings.lock.lock_on_suspend);
        assert!(settings.lock.lock_on_screen_lock);
    }

    #[test]
    fn legacy_lock_settings_enable_suspend_and_screen_lock() {
        let json = br#"{"version":1,"accounts":[],"lock":{"enabled":true,"hash":"$argon2id$v=19$m=19456,t=2,p=1$abc$def"}}"#;
        let settings: Settings = serde_json::from_slice(json).unwrap();

        assert!(settings.lock.lock_on_suspend);
        assert!(settings.lock.lock_on_screen_lock);
    }

    #[test]
    fn boss_key_defaults_and_normalizes() {
        let mut settings = Settings::default();
        assert_eq!(settings.boss_key, DEFAULT_BOSS_KEY);

        settings.boss_key = "   ".to_string();
        settings.normalize();
        assert_eq!(settings.boss_key, DEFAULT_BOSS_KEY);

        settings.boss_key = DEFAULT_SHORTCUT.to_string();
        settings.normalize();
        assert_eq!(settings.boss_key, DEFAULT_BOSS_KEY);

        settings.shortcut = DEFAULT_BOSS_KEY.to_string();
        settings.normalize();
        assert_eq!(settings.boss_key, DEFAULT_SHORTCUT);
    }

    #[test]
    fn the_command_palette_shortcut_is_optional_and_normalized() {
        let mut settings = Settings::default();
        assert!(settings.command_palette_shortcut.is_empty());

        settings.command_palette_shortcut = "  Ctrl+K  ".to_string();
        settings.normalize();
        assert_eq!(settings.command_palette_shortcut, "Ctrl+K");

        settings.command_palette_shortcut = "not a shortcut".to_string();
        settings.normalize();
        assert!(settings.command_palette_shortcut.is_empty());
    }

    #[test]
    fn zoom_levels_keep_the_settings_ui_presets() {
        assert_eq!(ZOOM_LEVELS, [0.8, 0.9, 1.0, 1.1, 1.25, 1.5]);
    }

    #[test]
    fn notification_policy_respects_mute_sound_and_do_not_disturb() {
        let mut settings = Settings::default();
        settings.ensure_first_account();
        let id = settings.accounts[0].id.clone();

        assert!(settings.message_notifications_enabled(&id));
        assert!(settings.notification_sound_enabled(&id));

        assert!(settings.set_muted(&id, true));
        assert!(!settings.message_notifications_enabled(&id));
        assert!(!settings.notification_sound_enabled(&id));
        assert!(!settings.set_muted(&id, true));

        assert!(settings.set_muted(&id, false));
        assert!(settings.set_notification_sound(&id, false));
        assert!(settings.message_notifications_enabled(&id));
        assert!(!settings.notification_sound_enabled(&id));

        assert!(settings.set_notification_sound(&id, true));
        assert!(settings.set_do_not_disturb(true));
        assert!(!settings.message_notifications_enabled(&id));
        assert!(!settings.notification_sound_enabled(&id));
        assert!(!settings.set_do_not_disturb(true));
        assert!(settings.set_do_not_disturb(false));

        settings.notifications = false;
        assert!(!settings.message_notifications_enabled(&id));
        assert!(!settings.notification_sound_enabled(&id));

        assert!(!settings.message_notifications_enabled("missing"));
        assert!(!settings.notification_sound_enabled("missing"));
    }

    #[test]
    fn notification_privacy_persists_as_stable_slugs() {
        let mut settings = Settings::default();
        assert!(settings.set_notification_privacy(NotificationPrivacy::SenderOnly));
        assert!(!settings.set_notification_privacy(NotificationPrivacy::SenderOnly));

        let json = serde_json::to_string(&settings).unwrap();
        assert!(json.contains("\"notification_privacy\":\"sender_only\""));
        let loaded: Settings = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded.notification_privacy, NotificationPrivacy::SenderOnly);

        settings.notification_privacy = NotificationPrivacy::Hidden;
        let json = serde_json::to_string(&settings).unwrap();
        assert!(json.contains("\"notification_privacy\":\"hidden\""));
        let loaded: Settings = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded.notification_privacy, NotificationPrivacy::Hidden);
    }

    #[test]
    fn legacy_settings_default_to_full_previews_and_locked_masking() {
        let json = br#"{"version":1,"accounts":[]}"#;
        let settings: Settings = serde_json::from_slice(json).unwrap();
        assert_eq!(settings.notification_privacy, NotificationPrivacy::Full);
        assert!(settings.hide_notification_previews_when_locked);
    }

    #[test]
    fn unknown_notification_privacy_falls_back_to_full_previews() {
        let json = br#"{"version":1,"accounts":[],"notification_privacy":"future-mode"}"#;
        let settings: Settings = serde_json::from_slice(json).unwrap();
        assert_eq!(settings.notification_privacy, NotificationPrivacy::Full);
    }

    #[test]
    fn notification_privacy_setters_only_report_real_changes() {
        let mut settings = Settings::default();
        assert!(!settings.set_hide_notification_previews_when_locked(true));
        assert!(settings.set_hide_notification_previews_when_locked(false));
        assert!(!settings.hide_notification_previews_when_locked);
        assert!(!settings.set_notification_privacy(NotificationPrivacy::Full));
        assert!(settings.set_notification_privacy(NotificationPrivacy::SenderOnly));
        assert_eq!(
            settings.notification_privacy,
            NotificationPrivacy::SenderOnly
        );
    }

    #[test]
    fn connection_notifications_are_optional_and_respect_quiet_modes() {
        let mut settings = Settings::default();
        settings.ensure_first_account();
        let id = settings.accounts[0].id.clone();

        assert!(settings.connection_notifications_enabled(&id));

        settings.connection_notifications = false;
        assert!(!settings.connection_notifications_enabled(&id));

        settings.connection_notifications = true;
        assert!(settings.set_do_not_disturb(true));
        assert!(!settings.connection_notifications_enabled(&id));

        assert!(settings.set_do_not_disturb(false));
        assert!(settings.set_muted(&id, true));
        assert!(!settings.connection_notifications_enabled(&id));

        assert!(settings.set_muted(&id, false));
        settings.notifications = false;
        assert!(!settings.connection_notifications_enabled(&id));
        assert!(!settings.connection_notifications_enabled("missing"));
    }

    #[test]
    fn legacy_boolean_do_not_disturb_still_loads() {
        let json = br#"{"version":1,"accounts":[{"id":"a","name":"A"}],"do_not_disturb":true}"#;
        let settings: Settings = serde_json::from_slice(json).unwrap();
        assert_eq!(settings.do_not_disturb.mode, DoNotDisturbMode::On);
        assert!(settings.do_not_disturb.until.is_none());

        let json = br#"{"version":1,"accounts":[{"id":"a","name":"A"}],"do_not_disturb":false}"#;
        let settings: Settings = serde_json::from_slice(json).unwrap();
        assert_eq!(settings.do_not_disturb.mode, DoNotDisturbMode::Off);
    }

    #[test]
    fn manual_do_not_disturb_modes_and_expiry() {
        let now = at(2026, 11, 12, 12, 0);

        assert!(!DoNotDisturbSettings::default().is_active(now));

        let dnd = indefinite();
        assert!(dnd.is_active(now));
        assert_eq!(dnd.next_transition(now), None);
        assert!(dnd.status_text(now).contains("turn it off"));

        let until = now + Duration::from_secs(60 * 60);
        let mut dnd = DoNotDisturbSettings::default();
        assert!(dnd.set_until(until));
        assert!(dnd.is_active(now));
        assert_eq!(dnd.next_transition(now), Some(until));
        assert!(dnd.status_text(now).contains("1h left"));
        assert!(!dnd.is_active(until));
        assert!(dnd.expire(until));
        assert_eq!(dnd.mode, DoNotDisturbMode::Off);
        assert!(dnd.until.is_none());
        assert!(!dnd.is_active(until));
    }

    #[test]
    fn same_day_quiet_hours_have_exact_boundaries() {
        let dnd = quiet_hours("09:00", "17:00", EVERY_DAY);
        let day = (2026, 11, 12);

        assert!(!dnd.is_active(at(day.0, day.1, day.2, 8, 59)));
        assert!(dnd.is_active(at(day.0, day.1, day.2, 9, 0)));
        assert!(dnd.is_active(at(day.0, day.1, day.2, 16, 59)));
        assert!(!dnd.is_active(at(day.0, day.1, day.2, 17, 0)));

        let before = at(day.0, day.1, day.2, 8, 59);
        assert_eq!(
            dnd.next_transition(before),
            Some(at(day.0, day.1, day.2, 9, 0))
        );
        let inside = at(day.0, day.1, day.2, 12, 0);
        assert_eq!(
            dnd.next_transition(inside),
            Some(at(day.0, day.1, day.2, 17, 0))
        );
        let at_end = at(day.0, day.1, day.2, 17, 0);
        assert_eq!(
            dnd.next_transition(at_end),
            Some(at(day.0, day.1, day.2 + 1, 9, 0))
        );
    }

    #[test]
    fn overnight_quiet_hours_wrap_midnight() {
        let dnd = quiet_hours("22:00", "07:00", EVERY_DAY);

        assert!(!dnd.is_active(at(2026, 11, 13, 21, 59)));
        assert!(dnd.is_active(at(2026, 11, 13, 22, 0)));
        assert!(dnd.is_active(at(2026, 11, 13, 23, 30)));
        assert!(dnd.is_active(at(2026, 11, 14, 0, 0)));
        assert!(dnd.is_active(at(2026, 11, 14, 6, 59)));
        assert!(!dnd.is_active(at(2026, 11, 14, 7, 0)));

        let late = at(2026, 11, 13, 23, 30);
        assert_eq!(dnd.next_transition(late), Some(at(2026, 11, 14, 7, 0)));
        let morning = at(2026, 11, 14, 7, 0);
        assert_eq!(dnd.next_transition(morning), Some(at(2026, 11, 14, 22, 0)));
    }

    #[test]
    fn quiet_hours_respect_selected_days_and_weekends() {
        let weekend = quiet_hours("09:00", "17:00", WEEKENDS);
        assert!(!weekend.is_active(at(2026, 11, 13, 10, 0)));
        assert!(weekend.is_active(at(2026, 11, 14, 10, 0)));
        assert!(weekend.is_active(at(2026, 11, 15, 10, 0)));
        assert!(!weekend.is_active(at(2026, 11, 16, 10, 0)));
        assert_eq!(
            weekend.next_transition(at(2026, 11, 13, 10, 0)),
            Some(at(2026, 11, 14, 9, 0))
        );

        // An overnight weekday window starts on Friday and reaches Saturday
        // morning; Saturday night is not selected, so Sunday morning is quiet
        // only if Sunday itself is a start day.
        let weekdays = quiet_hours("22:00", "07:00", WEEKDAYS);
        assert!(weekdays.is_active(at(2026, 11, 13, 23, 0)));
        assert!(weekdays.is_active(at(2026, 11, 14, 1, 0)));
        assert!(!weekdays.is_active(at(2026, 11, 14, 23, 0)));
        assert!(!weekdays.is_active(at(2026, 11, 15, 1, 0)));
        assert!(!weekdays.is_active(at(2026, 11, 16, 1, 0)));
        assert!(weekdays.is_active(at(2026, 11, 16, 23, 0)));
    }

    #[test]
    fn a_disabled_schedule_never_activates() {
        let now = at(2026, 11, 13, 23, 0);
        let dnd = DoNotDisturbSettings::default();
        assert!(!dnd.is_active(now));
        assert_eq!(dnd.next_transition(now), None);

        let empty = quiet_hours("22:00", "07:00", [false; 7]);
        assert!(!empty.is_active(now));
        assert_eq!(empty.next_transition(now), None);
        assert!(empty.status_text(now).contains("no active days"));
    }

    #[test]
    fn manual_override_skips_one_quiet_period() {
        let mut dnd = quiet_hours("22:00", "07:00", EVERY_DAY);
        let friday_night = at(2026, 11, 13, 23, 0);

        assert!(dnd.is_active(friday_night));
        assert!(dnd.override_current_period(friday_night));
        assert!(!dnd.is_active(friday_night));
        assert!(dnd.status_text(friday_night).contains("skipped"));
        assert_eq!(
            dnd.next_transition(friday_night),
            Some(at(2026, 11, 14, 22, 0))
        );

        assert!(dnd.is_active(at(2026, 11, 14, 22, 0)));
        assert!(dnd.expire(at(2026, 11, 14, 22, 0)));
        assert!(dnd.override_until.is_none());
    }

    #[test]
    fn until_tomorrow_uses_the_quiet_hours_end_time() {
        let dnd = quiet_hours("22:00", "07:00", EVERY_DAY);
        assert_eq!(
            dnd.until_tomorrow(at(2026, 11, 12, 10, 0)),
            at(2026, 11, 13, 7, 0)
        );
        assert_eq!(
            dnd.until_tomorrow(at(2026, 11, 13, 2, 0)),
            at(2026, 11, 13, 7, 0)
        );

        let fallback = DoNotDisturbSettings::default();
        assert_eq!(
            fallback.until_tomorrow(at(2026, 11, 12, 10, 0)),
            at(2026, 11, 13, 7, 0)
        );
    }

    #[test]
    fn schedule_policy_respects_manual_and_global_notification_switches() {
        let mut settings = Settings::default();
        settings.ensure_first_account();
        let id = settings.accounts[0].id.clone();
        settings.do_not_disturb = quiet_hours("22:00", "07:00", EVERY_DAY);

        let quiet = at(2026, 11, 13, 23, 0);
        let awake = at(2026, 11, 13, 12, 0);

        assert!(!settings.message_notifications_enabled_at(&id, quiet));
        assert!(!settings.notification_sound_enabled_at(&id, quiet));
        assert!(!settings.connection_notifications_enabled_at(&id, quiet));
        assert!(!settings.native_notifications_enabled_at(quiet));

        assert!(settings.message_notifications_enabled_at(&id, awake));
        assert!(settings.notification_sound_enabled_at(&id, awake));
        assert!(settings.connection_notifications_enabled_at(&id, awake));
        assert!(settings.native_notifications_enabled_at(awake));

        settings.set_muted(&id, true);
        assert!(!settings.message_notifications_enabled_at(&id, awake));
        settings.set_muted(&id, false);
        settings.notifications = false;
        assert!(!settings.message_notifications_enabled_at(&id, awake));
        assert!(!settings.native_notifications_enabled_at(awake));
    }

    #[test]
    fn quiet_hours_round_trip_and_legacy_export_scrubs_runtime_state() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let mut settings = Settings {
            do_not_disturb: quiet_hours("23:15", "06:45", WEEKDAYS),
            ..Settings::default()
        };
        settings.do_not_disturb.until = Some(1_700_000_000);

        settings.save(&path).unwrap();
        let loaded = Settings::load(&path).unwrap();
        assert_eq!(loaded.do_not_disturb.schedule.start, "23:15");
        assert_eq!(loaded.do_not_disturb.schedule.end, "06:45");
        assert_eq!(loaded.do_not_disturb.schedule.days, WEEKDAYS);

        let mut timed = quiet_hours("23:15", "06:45", WEEKDAYS);
        timed.mode = DoNotDisturbMode::On;
        timed.until = Some(1_700_000_000);
        timed.override_until = Some(1_700_000_100);
        settings.do_not_disturb = timed;
        let export = SettingsExport::new(&settings, UNIX_EPOCH);
        let json = export.to_json().unwrap();
        assert!(!json.contains("1700000000"), "{json}");
        assert!(!json.contains("1700000100"), "{json}");
        let restored = SettingsExport::from_bytes(json.as_bytes()).unwrap();
        assert_eq!(restored.do_not_disturb.mode, DoNotDisturbMode::Off);
        assert!(restored.do_not_disturb.until.is_none());
        assert!(restored.do_not_disturb.override_until.is_none());
        assert_eq!(restored.do_not_disturb.schedule.days, WEEKDAYS);
    }

    #[test]
    fn time_of_day_parsing_is_strict_but_normalizes_short_hours() {
        assert_eq!(parse_time_of_day("7:05"), Some(7 * 60 + 5));
        assert_eq!(parse_time_of_day(" 22:00 "), Some(22 * 60));
        assert_eq!(parse_time_of_day("24:00"), None);
        assert_eq!(parse_time_of_day("12:60"), None);
        assert_eq!(parse_time_of_day("noon"), None);
        assert_eq!(format_time_of_day(7 * 60 + 5), "07:05");

        let mut quiet = QuietHours {
            start: "7:00".to_string(),
            end: "25:00".to_string(),
            days: EVERY_DAY,
        };
        quiet.normalize();
        assert_eq!(quiet.start, "07:00");
        assert_eq!(quiet.end, DEFAULT_QUIET_HOURS_END);
    }

    #[test]
    fn muting_one_account_keeps_the_others_active() {
        let mut settings = Settings {
            accounts: vec![Account::with_id("a", "A"), Account::with_id("b", "B")],
            ..Settings::default()
        };

        settings.set_muted("a", true);

        assert!(!settings.message_notifications_enabled("a"));
        assert!(settings.message_notifications_enabled("b"));
        assert!(settings.notification_sound_enabled("b"));
    }

    #[test]
    fn legacy_settings_default_to_audible_unmuted_accounts() {
        let json = br#"{"version":1,"accounts":[{"id":"a","name":"A"}],"active_account":"a"}"#;
        let settings: Settings = serde_json::from_slice(json).unwrap();

        assert_eq!(settings.do_not_disturb.mode, DoNotDisturbMode::Off);
        assert!(settings.connection_notifications);
        assert!(!settings.accounts[0].muted);
        assert!(settings.accounts[0].notification_sound);
    }

    #[test]
    fn onboarding_is_shown_once_on_a_fresh_install() {
        let mut settings = Settings::default();
        settings.ensure_first_account();
        assert!(should_show_onboarding(&settings, true));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        settings.mark_onboarding_completed();
        settings.save(&path).unwrap();

        let loaded = Settings::load(&path).unwrap();
        assert!(loaded.onboarding_completed);
        assert_eq!(loaded.onboarding_version, ONBOARDING_VERSION);
        assert!(!should_show_onboarding(&loaded, true));
    }

    #[test]
    fn legacy_settings_have_an_uncompleted_guide_but_are_not_interrupted() {
        let json = br#"{"version":1,"accounts":[{"id":"a","name":"A"}],"active_account":"a"}"#;
        let mut settings: Settings = serde_json::from_slice(json).unwrap();
        settings.normalize();

        assert!(!settings.onboarding_completed);
        assert_eq!(settings.onboarding_version, 0);
        assert!(!should_show_onboarding(&settings, false));
    }

    #[test]
    fn skipping_the_guide_persists_completion() {
        let mut settings = Settings::default();
        settings.ensure_first_account();
        assert!(should_show_onboarding(&settings, true));

        settings.mark_onboarding_completed();

        assert!(settings.onboarding_completed);
        assert_eq!(settings.onboarding_version, ONBOARDING_VERSION);
        assert!(!should_show_onboarding(&settings, true));
        assert!(!should_show_onboarding(&settings, false));
    }

    #[test]
    fn update_checks_are_enabled_by_default() {
        let settings = Settings::default();
        assert!(settings.automatic_update_checks);
        assert!(settings.skipped_update_version.is_none());
    }

    #[test]
    fn automatic_updates_are_off_by_default_and_round_trip() {
        let settings = Settings::default();
        assert!(!settings.auto_update);
        assert!(settings.automatic_update_checks);

        let legacy: Settings = serde_json::from_slice(
            br#"{"version":1,"accounts":[{"id":"a","name":"A"}],"active_account":"a"}"#,
        )
        .unwrap();
        assert!(!legacy.auto_update);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let mut settings = Settings::default();
        settings.ensure_first_account();
        settings.auto_update = true;
        settings.save(&path).unwrap();

        assert!(Settings::load(&path).unwrap().auto_update);
    }

    #[test]
    fn media_actions_default_to_enabled_and_round_trip() {
        let settings = Settings::default();
        assert!(settings.media_actions);

        let legacy: Settings = serde_json::from_slice(
            br#"{"version":1,"accounts":[{"id":"a","name":"A"}],"active_account":"a"}"#,
        )
        .unwrap();
        assert!(legacy.media_actions);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let mut settings = Settings::default();
        settings.ensure_first_account();
        settings.media_actions = false;
        settings.save(&path).unwrap();

        assert!(!Settings::load(&path).unwrap().media_actions);
    }

    #[test]
    fn legacy_settings_enable_update_checks() {
        let json = br#"{"version":1,"accounts":[{"id":"a","name":"A"}],"active_account":"a"}"#;
        let settings: Settings = serde_json::from_slice(json).unwrap();

        assert!(settings.automatic_update_checks);
        assert!(settings.skipped_update_version.is_none());
    }

    #[test]
    fn storage_cleanup_timestamp_defaults_to_none_and_round_trips() {
        let json = br#"{"version":1,"accounts":[{"id":"a","name":"A"}]}"#;
        let settings: Settings = serde_json::from_slice(json).unwrap();
        assert!(settings.last_storage_cleanup.is_none());

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let mut settings = Settings::default();
        settings.ensure_first_account();
        settings.last_storage_cleanup = Some("2026-11-12T10:00:00Z".to_string());
        settings.save(&path).unwrap();

        assert_eq!(
            Settings::load(&path)
                .unwrap()
                .last_storage_cleanup
                .as_deref(),
            Some("2026-11-12T10:00:00Z")
        );
    }

    #[test]
    fn update_preferences_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let mut settings = Settings::default();
        settings.ensure_first_account();
        settings.automatic_update_checks = false;
        settings.skipped_update_version = Some("0.2.0".to_string());

        settings.save(&path).unwrap();
        let loaded = Settings::load(&path).unwrap();

        assert_eq!(loaded, settings);
        assert!(!loaded.automatic_update_checks);
        assert_eq!(loaded.skipped_update_version.as_deref(), Some("0.2.0"));
    }

    #[test]
    fn first_account_is_created_and_active() {
        let mut settings = Settings::default();
        assert!(settings.ensure_first_account());
        assert_eq!(settings.accounts.len(), 1);
        assert_eq!(
            settings.active_account.as_deref(),
            Some(settings.accounts[0].id.as_str())
        );
        assert!(!settings.ensure_first_account());
    }

    #[test]
    fn zoom_is_clamped() {
        let mut settings = Settings::default();
        assert!(settings.set_zoom(0.1));
        assert_eq!(settings.zoom, MIN_ZOOM);
        assert!(settings.set_zoom(9.0));
        assert_eq!(settings.zoom, MAX_ZOOM);
        assert!(!settings.set_zoom(MAX_ZOOM));
    }

    fn appearance_settings() -> Settings {
        Settings {
            accounts: vec![
                Account::with_id("work", "Work"),
                Account::with_id("home", "Home"),
            ],
            active_account: Some("work".to_string()),
            theme: ThemeMode::Light,
            zoom: 1.1,
            ..Settings::default()
        }
    }

    #[test]
    fn account_appearance_overrides_the_global_setting_only_for_that_account() {
        let mut settings = appearance_settings();

        assert_eq!(settings.effective_theme("work"), ThemeMode::Light);
        assert_eq!(settings.effective_zoom("work"), 1.1);

        assert!(settings.set_account_theme("work", AccountTheme::Dark));
        assert!(settings.set_account_zoom("work", Some(0.8)));

        assert_eq!(settings.effective_theme("work"), ThemeMode::Dark);
        assert_eq!(settings.effective_zoom("work"), 0.8);
        assert_eq!(settings.effective_theme("home"), ThemeMode::Light);
        assert_eq!(settings.effective_zoom("home"), 1.1);

        assert!(settings.set_account_theme("work", AccountTheme::Inherit));
        assert!(settings.set_account_zoom("work", None));

        assert_eq!(settings.effective_theme("work"), ThemeMode::Light);
        assert_eq!(settings.effective_zoom("work"), 1.1);
    }

    #[test]
    fn account_zoom_overrides_are_clamped_and_non_finite_values_inherit() {
        let mut settings = appearance_settings();

        assert!(settings.set_account_zoom("work", Some(0.1)));
        assert_eq!(settings.effective_zoom("work"), MIN_ZOOM);

        assert!(settings.set_account_zoom("work", Some(9.0)));
        assert_eq!(settings.effective_zoom("work"), MAX_ZOOM);

        assert!(settings.set_account_zoom("work", Some(f64::NAN)));
        assert!(settings.accounts[0].appearance.zoom.is_none());
        assert_eq!(settings.effective_zoom("work"), 1.1);

        settings.accounts[0].appearance.zoom = Some(2.0);
        settings.normalize();
        assert_eq!(settings.effective_zoom("work"), MAX_ZOOM);
    }

    #[test]
    fn legacy_accounts_without_appearance_inherit_the_global_setting() {
        let json = br#"{
            "version": 1,
            "theme": "dark",
            "zoom": 1.25,
            "accounts": [{"id": "a", "name": "Work"}],
            "active_account": "a"
        }"#;
        let mut settings: Settings = serde_json::from_slice(json).unwrap();

        assert!(settings.accounts[0].appearance.is_inherit());
        assert_eq!(settings.effective_theme("a"), ThemeMode::Dark);
        assert_eq!(settings.effective_zoom("a"), 1.25);

        settings.normalize();
        assert!(settings.accounts[0].appearance.is_inherit());
        assert_eq!(settings.effective_theme("a"), ThemeMode::Dark);
    }

    #[test]
    fn account_appearance_uses_stable_names_and_stays_out_of_default_files() {
        let mut account = Account::with_id("a", "Work");
        account.appearance.theme = AccountTheme::Dark;
        account.appearance.zoom = Some(1.1);

        let json = serde_json::to_string(&account).unwrap();
        assert!(json.contains("\"appearance\""));
        assert!(json.contains("\"theme\":\"dark\""));
        assert!(json.contains("\"zoom\":1.1"));

        let restored: Account = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.appearance, account.appearance);

        let default_json = serde_json::to_string(&Account::with_id("b", "Home")).unwrap();
        assert!(!default_json.contains("appearance"));
    }

    #[test]
    fn applying_one_account_appearance_to_all_keeps_runtime_state() {
        let mut settings = appearance_settings();
        settings.accounts[0].appearance.theme = AccountTheme::Dark;
        settings.accounts[0].appearance.zoom = Some(1.25);
        settings.accounts[1].unread = 4;
        settings.accounts[1].muted = true;

        assert!(settings.apply_account_appearance_to_all("work"));
        assert_eq!(settings.accounts[1].appearance.theme, AccountTheme::Dark);
        assert_eq!(settings.accounts[1].appearance.zoom, Some(1.25));
        assert_eq!(settings.accounts[1].unread, 4);
        assert!(settings.accounts[1].muted);
        assert!(!settings.apply_account_appearance_to_all("work"));
    }

    #[test]
    fn export_and_import_keep_account_appearance_but_not_runtime_state() {
        let mut settings = exported_fixture();
        settings.accounts[0].appearance.theme = AccountTheme::Light;
        settings.accounts[0].appearance.zoom = Some(MIN_ZOOM);

        let export = SettingsExport::new(&settings, UNIX_EPOCH);
        let json = export.to_json().unwrap();
        assert!(json.contains("\"appearance\""));
        assert!(json.contains("\"theme\": \"light\""));
        assert!(json.contains("\"zoom\": 0.8"));

        let restored = SettingsExport::from_bytes(json.as_bytes()).unwrap();
        assert_eq!(restored.accounts[0].appearance.theme, AccountTheme::Light);
        assert_eq!(restored.accounts[0].appearance.zoom, Some(MIN_ZOOM));
        assert_eq!(restored.accounts[0].unread, 0);
        assert!(restored.accounts[0].bounds.is_none());
    }

    #[test]
    fn unread_counts_are_tracked() {
        let mut settings = Settings::default();
        settings.ensure_first_account();
        let id = settings.accounts[0].id.clone();
        assert!(settings.set_unread(&id, 3));
        assert_eq!(settings.total_unread(), 3);
        assert!(!settings.set_unread(&id, 3));
        assert!(settings.set_unread(&id, 0));
        assert_eq!(settings.total_unread(), 0);
    }

    #[test]
    fn removing_the_active_account_selects_the_next_one() {
        let mut settings = Settings {
            accounts: vec![Account::with_id("a", "A"), Account::with_id("b", "B")],
            active_account: Some("a".to_string()),
            ..Settings::default()
        };
        let removed = settings.remove_account("a").expect("removed");
        assert_eq!(removed.id, "a");
        assert_eq!(settings.active_account.as_deref(), Some("b"));
    }

    #[test]
    fn settings_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let settings = Settings {
            accounts: vec![Account::with_id("acc-1", "Work")],
            active_account: Some("acc-1".to_string()),
            theme: ThemeMode::Dark,
            zoom: 1.25,
            notifications: false,
            lock: LockSettings {
                enabled: true,
                hash: Some("$argon2id$v=19$m=19456,t=2,p=1$abc$def".to_string()),
                ..LockSettings::default()
            },
            ..Settings::default()
        };

        settings.save(&path).unwrap();
        let loaded = Settings::load(&path).unwrap();
        assert_eq!(loaded, settings);
    }

    #[test]
    fn interface_language_round_trips_and_invalid_values_fall_back_to_system() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");

        assert_eq!(Settings::default().language, crate::i18n::Language::System);

        let settings = Settings {
            language: crate::i18n::Language::Spanish,
            ..Settings::default()
        };
        settings.save(&path).unwrap();
        let json = fs::read_to_string(&path).unwrap();
        assert!(json.contains("\"language\": \"spanish\""));
        assert_eq!(
            Settings::load(&path).unwrap().language,
            crate::i18n::Language::Spanish
        );

        let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
        value["language"] = serde_json::Value::String("klingon".to_string());
        let parsed: Settings = serde_json::from_value(value).unwrap();
        assert_eq!(parsed.language, crate::i18n::Language::System);
    }

    #[test]
    fn interface_language_is_exported_imported_and_reported() {
        let current = Settings::default();
        let imported = Settings {
            language: crate::i18n::Language::Spanish,
            ..Settings::default()
        };
        let json = SettingsExport::new(&imported, UNIX_EPOCH)
            .to_json()
            .unwrap();
        assert!(json.contains("\"language\": \"spanish\""));

        let restored = SettingsExport::from_bytes(json.as_bytes()).unwrap();
        assert_eq!(restored.language, crate::i18n::Language::Spanish);

        let preview = ImportPreview::from_bytes(json.as_bytes(), &current).unwrap();
        assert!(
            preview
                .changes
                .iter()
                .any(|change| change.starts_with("Interface language:")),
            "{:?}",
            preview.changes
        );
    }

    #[test]
    fn broken_settings_fall_back_to_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(&path, b"{not json").unwrap();
        let settings = Settings::load_or_default(&path);
        assert_eq!(settings.accounts.len(), 1);
        assert!(path.with_extension("json.broken").exists());
    }

    #[cfg(unix)]
    mod unix {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        fn mode(path: &Path) -> u32 {
            fs::metadata(path).unwrap().permissions().mode() & 0o777
        }

        #[test]
        fn saved_settings_are_private() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("oxidezap/settings.json");
            Settings::default().save(&path).unwrap();

            assert_eq!(mode(&path), 0o600);
            assert_eq!(mode(path.parent().unwrap()), 0o700);
            assert!(!path.with_extension("json.tmp").exists());
        }

        #[test]
        fn saving_corrects_existing_permissions() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("settings.json");
            fs::write(&path, b"{}").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

            Settings::default().save(&path).unwrap();

            assert_eq!(mode(&path), 0o600);
        }

        #[test]
        fn broken_settings_backup_is_private() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("settings.json");
            fs::write(&path, b"{not json").unwrap();
            Settings::load_or_default(&path);

            let backup = path.with_extension("json.broken");
            assert_eq!(mode(&backup), 0o600);
        }

        #[test]
        fn saving_replaces_a_symlinked_settings_file_without_touching_the_target() {
            let dir = tempfile::tempdir().unwrap();
            let victim = dir.path().join("victim.json");
            fs::write(&victim, b"do not touch").unwrap();
            fs::set_permissions(&victim, fs::Permissions::from_mode(0o644)).unwrap();
            let path = dir.path().join("settings.json");
            std::os::unix::fs::symlink(&victim, &path).unwrap();

            Settings::default().save(&path).unwrap();

            assert_eq!(mode(&path), 0o600);
            assert!(
                !fs::symlink_metadata(&path)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(mode(&victim), 0o644);
            assert_eq!(fs::read(&victim).unwrap(), b"do not touch");
        }
    }

    #[test]
    fn lock_is_disabled_without_a_hash() {
        let mut settings = Settings::default();
        settings.lock.enabled = true;
        settings.normalize();
        assert!(!settings.lock.enabled);
    }

    #[test]
    fn account_initials_are_derived_from_the_name() {
        assert_eq!(Account::with_id("a", "  work").initial(), "W");
        assert_eq!(Account::with_id("a", "").initial(), "?");
    }

    #[test]
    fn account_colors_parse_and_normalize_hex_values() {
        assert_eq!(
            AccountColor::parse("#1D4ED8").map(AccountColor::to_hex),
            Some("#1d4ed8".to_string())
        );
        assert_eq!(
            AccountColor::parse("1d4ed8").map(AccountColor::to_hex),
            Some("#1d4ed8".to_string())
        );
        assert_eq!(
            AccountColor::parse(" #ABC ").map(AccountColor::to_hex),
            Some("#aabbcc".to_string())
        );
        assert_eq!(
            AccountColor::parse("#1d4ed8").map(AccountColor::rgb),
            Some(0x1d4ed8)
        );
        for invalid in [
            "",
            "#12",
            "#1234",
            "#12345",
            "#12345678",
            "#gggggg",
            "red",
            "##ffffff",
        ] {
            assert_eq!(AccountColor::parse(invalid), None, "{invalid:?}");
        }
    }

    #[test]
    fn account_palette_colors_are_accessible_with_white_text() {
        for hex in ACCOUNT_COLORS {
            let color = AccountColor::parse(hex).expect("every palette entry is a valid color");
            assert_eq!(color.to_hex(), hex);
            assert_eq!(
                color.readable_text(),
                AccountColor::WHITE,
                "{hex} should use white text"
            );
            assert!(
                color.contrast_ratio(AccountColor::WHITE) >= 4.5,
                "{hex} is not accessible with white text"
            );
        }
    }

    #[test]
    fn custom_colors_choose_a_readable_foreground() {
        let light = AccountColor::parse("#f8fafc").expect("a light color");
        assert_eq!(light.readable_text(), AccountColor::INK);

        for value in 0u16..=255 {
            let value = value as u8;
            let color = AccountColor::new(value, value, value);
            let contrast = color.contrast_ratio(color.readable_text());
            assert!(contrast >= 4.5, "grayscale {value} only reaches {contrast}");
        }
    }

    #[test]
    fn account_avatar_falls_back_to_a_deterministic_initial() {
        let account = Account::with_id("a", "  work");
        assert_eq!(account.avatar_label(), "W");
        assert_eq!(Account::with_id("a", "").avatar_label(), "?");
        assert_eq!(Account::with_id("a", "Personal").identity().label, "P");
    }

    #[test]
    fn account_avatar_accepts_one_emoji_or_two_characters() {
        assert_eq!(normalize_avatar_label(" 🦊 ").as_deref(), Some("🦊"));
        assert_eq!(normalize_avatar_label("👨‍👩‍👧‍👦").as_deref(), Some("👨‍👩‍👧‍👦"));
        assert_eq!(normalize_avatar_label("AB").as_deref(), Some("AB"));
        assert_eq!(normalize_avatar_label("ABC"), None);
        assert_eq!(normalize_avatar_label(""), None);
        assert_eq!(normalize_avatar_label("a\nb"), None);
    }

    #[test]
    fn account_identity_setters_normalize_and_reject_invalid_values() {
        let mut account = Account::with_id("a", "Work");
        assert!(account.set_accent(Some("#1D4ED8")));
        assert_eq!(account.accent.as_deref(), Some("#1d4ed8"));
        assert!(!account.set_accent(Some("blue")));
        assert_eq!(account.accent.as_deref(), Some("#1d4ed8"));

        assert!(account.set_avatar(Some("🦊")));
        assert!(!account.set_avatar(Some("ABC")));
        assert_eq!(account.avatar_label(), "🦊");
        assert!(account.set_accent(None));
        assert!(account.set_avatar(None));
        assert!(account.identity().accent.is_none());
        assert_eq!(account.identity().label, "W");
    }

    #[test]
    fn resetting_an_account_identity_clears_color_and_avatar() {
        let mut settings = Settings {
            accounts: vec![Account::with_id("a", "Work")],
            active_account: Some("a".to_string()),
            ..Settings::default()
        };
        assert!(settings.set_account_accent("a", Some("#1d4ed8")));
        assert!(settings.set_account_avatar("a", Some("🦊")));
        assert!(settings.reset_account_identity("a"));
        let account = settings.account("a").expect("the account");
        assert!(account.accent.is_none());
        assert!(account.avatar.is_none());
        assert_eq!(account.identity().label, "W");
        assert!(!settings.reset_account_identity("a"));
    }

    #[test]
    fn legacy_accounts_default_to_the_fallback_identity() {
        let json = br#"{"id":"a","name":"Work","unread":0}"#;
        let account: Account = serde_json::from_slice(json).unwrap();

        assert!(account.accent.is_none());
        assert!(account.avatar.is_none());
        assert_eq!(
            account.identity(),
            AccountIdentity {
                label: "W".to_string(),
                accent: None,
            }
        );
    }

    #[test]
    fn account_identity_round_trips_through_settings_json() {
        let mut account = Account::with_id("a", "Work");
        assert!(account.set_accent(Some("#1d4ed8")));
        assert!(account.set_avatar(Some("🦊")));
        let json = serde_json::to_string(&account).unwrap();

        assert!(json.contains("\"accent\":\"#1d4ed8\""));
        assert!(json.contains("\"avatar\":\"🦊\""));
        let restored: Account = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, account);
    }

    #[test]
    fn untouched_accounts_do_not_write_identity_fields() {
        let json = br#"{"version":1,"accounts":[{"id":"a","name":"Work"}],"active_account":"a"}"#;
        let mut settings: Settings = serde_json::from_slice(json).unwrap();
        settings.normalize();

        let saved = serde_json::to_value(&settings).unwrap();
        assert!(saved["accounts"][0].get("accent").is_none());
        assert!(saved["accounts"][0].get("avatar").is_none());
    }

    #[test]
    fn normalization_discards_invalid_identity_values() {
        let json = br#"{"accounts":[{"id":"a","name":"Work","accent":"nope","avatar":"   "}],"active_account":"a"}"#;
        let mut settings: Settings = serde_json::from_slice(json).unwrap();
        settings.normalize();

        assert!(settings.accounts[0].accent.is_none());
        assert!(settings.accounts[0].avatar.is_none());
    }

    #[test]
    fn normalization_rewrites_identity_values_to_their_canonical_form() {
        let json = r##"{"accounts":[{"id":"a","name":"Work","accent":"#1D4ED8","avatar":" 🦊 "}],"active_account":"a"}"##;
        let mut settings: Settings = serde_json::from_str(json).unwrap();
        settings.normalize();

        assert_eq!(settings.accounts[0].accent.as_deref(), Some("#1d4ed8"));
        assert_eq!(settings.accounts[0].avatar.as_deref(), Some("🦊"));
    }

    #[test]
    fn debounce_coalesces_rapid_changes() {
        let mut debounce = SaveDebounce::default();
        let generation = debounce.mark_dirty().expect("a timer is scheduled");
        assert_eq!(debounce.mark_dirty(), None);
        assert_eq!(debounce.mark_dirty(), None);
        assert!(debounce.timer_fired(generation));
        assert!(!debounce.timer_fired(generation));
    }

    #[test]
    fn debounce_schedules_again_after_a_write() {
        let mut debounce = SaveDebounce::default();
        let first = debounce.mark_dirty().expect("a timer is scheduled");
        assert!(debounce.timer_fired(first));
        let second = debounce.mark_dirty().expect("a new timer is scheduled");
        assert_ne!(first, second);
        assert!(debounce.timer_fired(second));
    }

    #[test]
    fn a_stale_timer_does_not_consume_a_newer_change() {
        let mut debounce = SaveDebounce::default();
        let first = debounce.mark_dirty().expect("a timer is scheduled");
        assert!(debounce.timer_fired(first));
        let second = debounce.mark_dirty().expect("a new timer is scheduled");
        assert!(!debounce.timer_fired(first));
        assert!(debounce.timer_fired(second));
    }

    #[test]
    fn clearing_the_debounce_discards_the_pending_write() {
        let mut debounce = SaveDebounce::default();
        let generation = debounce.mark_dirty().expect("a timer is scheduled");
        debounce.clear();
        assert!(!debounce.timer_fired(generation));
    }

    #[test]
    fn spell_check_language_parses_locale_identifiers() {
        assert_eq!(
            SpellCheckLanguage::parse("automatic"),
            SpellCheckLanguage::Automatic
        );
        assert_eq!(
            SpellCheckLanguage::parse("auto"),
            SpellCheckLanguage::Automatic
        );
        assert_eq!(SpellCheckLanguage::parse("es"), SpellCheckLanguage::Spanish);
        assert_eq!(
            SpellCheckLanguage::parse("es_AR"),
            SpellCheckLanguage::Spanish
        );
        assert_eq!(
            SpellCheckLanguage::parse("es-419"),
            SpellCheckLanguage::Spanish
        );
        assert_eq!(
            SpellCheckLanguage::parse("Spanish"),
            SpellCheckLanguage::Spanish
        );
        assert_eq!(
            SpellCheckLanguage::parse("en_US"),
            SpellCheckLanguage::English
        );
        assert_eq!(
            SpellCheckLanguage::parse("en-GB"),
            SpellCheckLanguage::English
        );
        assert_eq!(
            SpellCheckLanguage::parse("English"),
            SpellCheckLanguage::English
        );
        assert_eq!(
            SpellCheckLanguage::parse("disabled"),
            SpellCheckLanguage::Disabled
        );
        assert_eq!(
            SpellCheckLanguage::parse("off"),
            SpellCheckLanguage::Disabled
        );
        assert_eq!(
            SpellCheckLanguage::parse("klingon"),
            SpellCheckLanguage::Automatic
        );
        assert_eq!(SpellCheckLanguage::parse(""), SpellCheckLanguage::Automatic);
    }

    #[test]
    fn locale_normalization_strips_encodings_and_modifiers() {
        let locales = vec![
            "es_AR.UTF-8".to_string(),
            "es_AR".to_string(),
            "sr_RS@latin".to_string(),
            "C".to_string(),
            "POSIX".to_string(),
            "".to_string(),
            "es_AR".to_string(),
        ];

        assert_eq!(
            normalize_locales(&locales),
            vec!["es_AR".to_string(), "sr_RS".to_string()]
        );
    }

    #[test]
    fn spell_check_language_selection_maps_to_webkit_locales() {
        let system = vec![
            "es_AR.UTF-8".to_string(),
            "es_AR".to_string(),
            "es".to_string(),
            "C".to_string(),
        ];

        let automatic = WritingSettings::default();
        assert_eq!(
            automatic.spell_checking_languages(&system),
            vec!["es_AR".to_string(), "es".to_string()]
        );

        let spanish = WritingSettings {
            language: SpellCheckLanguage::Spanish,
            ..WritingSettings::default()
        };
        assert_eq!(
            spanish.spell_checking_languages(&system),
            vec!["es".to_string()]
        );

        let english = WritingSettings {
            language: SpellCheckLanguage::English,
            ..WritingSettings::default()
        };
        assert_eq!(
            english.spell_checking_languages(&system),
            vec!["en".to_string()]
        );

        let disabled = WritingSettings {
            language: SpellCheckLanguage::Disabled,
            ..WritingSettings::default()
        };
        assert!(!disabled.spell_checking_enabled());
        assert!(disabled.spell_checking_languages(&system).is_empty());
    }

    #[test]
    fn disabling_spell_check_keeps_the_selected_language() {
        let writing = WritingSettings {
            spell_check: false,
            language: SpellCheckLanguage::Spanish,
        };
        let system = vec!["es_ES".to_string()];

        assert!(!writing.spell_checking_enabled());
        assert!(writing.spell_checking_languages(&system).is_empty());
        assert_eq!(writing.language, SpellCheckLanguage::Spanish);
    }

    #[test]
    fn selecting_the_disabled_language_turns_spell_check_off() {
        let mut writing = WritingSettings::default();

        writing.set_language(SpellCheckLanguage::Disabled);

        assert!(!writing.spell_check);
        assert!(!writing.spell_checking_enabled());

        writing.set_enabled(true);

        assert_eq!(writing.language, SpellCheckLanguage::Automatic);
        assert!(writing.spell_checking_enabled());
    }

    #[test]
    fn normalize_turns_off_checking_for_the_disabled_language() {
        let mut writing = WritingSettings {
            spell_check: true,
            language: SpellCheckLanguage::Disabled,
        };

        writing.normalize();

        assert!(!writing.spell_check);
        assert!(!writing.spell_checking_enabled());
    }

    #[test]
    fn legacy_settings_default_to_automatic_spell_check() {
        let json = br#"{"version":1,"accounts":[{"id":"a","name":"A"}],"active_account":"a"}"#;
        let settings: Settings = serde_json::from_slice(json).unwrap();

        assert!(settings.writing.spell_check);
        assert_eq!(settings.writing.language, SpellCheckLanguage::Automatic);
    }

    #[test]
    fn legacy_settings_file_loads_with_default_writing_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(
            &path,
            br#"{"version":1,"accounts":[{"id":"a","name":"A"}],"active_account":"a"}"#,
        )
        .unwrap();

        let settings = Settings::load(&path).unwrap();

        assert!(settings.writing.spell_check);
        assert_eq!(settings.writing.language, SpellCheckLanguage::Automatic);
    }

    #[test]
    fn loading_normalizes_the_disabled_language() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(
            &path,
            br#"{"version":1,"accounts":[{"id":"a","name":"A"}],"active_account":"a","writing":{"spell_check":true,"language":"disabled"}}"#,
        )
        .unwrap();

        let settings = Settings::load(&path).unwrap();

        assert!(!settings.writing.spell_check);
        assert!(!settings.writing.spell_checking_enabled());
    }

    #[test]
    fn unknown_spell_check_language_falls_back_to_automatic() {
        let json =
            br#"{"version":1,"accounts":[],"writing":{"spell_check":false,"language":"klingon"}}"#;
        let settings: Settings = serde_json::from_slice(json).unwrap();

        assert!(!settings.writing.spell_check);
        assert_eq!(settings.writing.language, SpellCheckLanguage::Automatic);
    }

    #[test]
    fn writing_settings_round_trip() {
        let settings = Settings {
            writing: WritingSettings {
                spell_check: false,
                language: SpellCheckLanguage::English,
            },
            ..Settings::default()
        };

        let json = serde_json::to_string(&settings).unwrap();
        assert!(json.contains(r#""language":"english""#));

        let loaded: Settings = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded.writing, settings.writing);
    }

    #[test]
    fn settings_writer_persists_the_latest_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let writer = SettingsWriter::start();

        for zoom in [0.8, 0.9, 1.1, 1.2, 1.3, 1.4, 1.5] {
            let mut settings = Settings {
                accounts: vec![Account::with_id("acc-1", "Work")],
                active_account: Some("acc-1".to_string()),
                ..Settings::default()
            };
            settings.set_zoom(zoom);
            writer.save(settings, path.clone());
        }

        let mut expected = Settings {
            accounts: vec![Account::with_id("acc-1", "Work")],
            active_account: Some("acc-1".to_string()),
            theme: ThemeMode::Dark,
            ..Settings::default()
        };
        expected.set_zoom(1.25);
        writer.save_and_wait(expected.clone(), path.clone());

        assert_eq!(Settings::load(&path).unwrap(), expected);
    }

    fn exported_fixture() -> Settings {
        let mut account = Account::with_id("acc-1", "Work");
        account.unread = 7;
        account.bounds = Some(SavedBounds {
            x: 10.0,
            y: 20.0,
            width: 1280.0,
            height: 800.0,
        });
        account.maximized = true;
        account.set_accent(Some("#1d4ed8"));
        account.set_avatar(Some("🦊"));
        Settings {
            accounts: vec![account],
            active_account: Some("acc-1".to_string()),
            theme: ThemeMode::Dark,
            zoom: 1.25,
            notifications: false,
            do_not_disturb: DoNotDisturbSettings {
                mode: DoNotDisturbMode::On,
                ..DoNotDisturbSettings::default()
            },
            close_to_tray: false,
            start_at_login: true,
            remember_bounds: false,
            shortcut: "Ctrl+Alt+O".to_string(),
            boss_key: "Ctrl+Alt+B".to_string(),
            command_palette_shortcut: String::new(),
            lock: LockSettings {
                enabled: true,
                hash: Some("$argon2id$v=19$m=19456,t=2,p=1$secret$hash".to_string()),
                lock_on_launch: true,
                lock_on_hide: true,
                lock_on_suspend: true,
                lock_on_screen_lock: true,
                idle_minutes: 15,
            },
            ..Settings::default()
        }
    }

    #[test]
    fn timestamps_are_formatted_as_utc_rfc3339() {
        assert_eq!(
            format_timestamp(UNIX_EPOCH),
            "1970-01-01T00:00:00Z".to_string()
        );
        assert_eq!(
            format_timestamp(UNIX_EPOCH + Duration::from_secs(1_700_000_000)),
            "2023-11-14T22:13:20Z".to_string()
        );
    }

    #[test]
    fn export_round_trips_preferences() {
        let settings = exported_fixture();
        let export =
            SettingsExport::new(&settings, UNIX_EPOCH + Duration::from_secs(1_700_000_000));
        let json = export.to_json().unwrap();

        assert_eq!(export.exported_at, "2023-11-14T22:13:20Z");
        assert_eq!(export.version, SETTINGS_EXPORT_VERSION);
        assert!(json.contains("\"version\": 1"));
        assert!(json.contains("\"exported_at\": \"2023-11-14T22:13:20Z\""));
        assert!(json.contains("\"settings\""));

        let restored = SettingsExport::from_bytes(json.as_bytes()).unwrap();
        assert_eq!(restored.theme, ThemeMode::Dark);
        assert_eq!(restored.zoom, 1.25);
        assert!(!restored.notifications);
        assert_eq!(restored.do_not_disturb.mode, DoNotDisturbMode::Off);
        assert!(!restored.close_to_tray);
        assert!(restored.start_at_login);
        assert!(!restored.remember_bounds);
        assert_eq!(restored.shortcut, "Ctrl+Alt+O");
        assert_eq!(restored.boss_key, "Ctrl+Alt+B");
        assert_eq!(restored.accounts.len(), 1);
        assert_eq!(restored.accounts[0].name, "Work");
        assert_eq!(restored.accounts[0].accent.as_deref(), Some("#1d4ed8"));
        assert_eq!(restored.accounts[0].avatar.as_deref(), Some("🦊"));
    }

    #[test]
    fn export_round_trips_accessibility_and_reports_changes() {
        let current = Settings::default();
        let imported = Settings {
            accessibility: AccessibilitySettings {
                high_contrast: true,
                font_scale: FontScale::PERCENT_130,
                reduce_motion: true,
            },
            ..Settings::default()
        };
        let json = SettingsExport::new(&imported, UNIX_EPOCH)
            .to_json()
            .unwrap();
        assert!(json.contains("\"high_contrast\": true"));
        assert!(json.contains("\"font_scale\": 130"));
        assert!(json.contains("\"reduce_motion\": true"));

        let restored = SettingsExport::from_bytes(json.as_bytes()).unwrap();
        assert_eq!(restored.accessibility, imported.accessibility);

        let preview = ImportPreview::from_bytes(json.as_bytes(), &current).unwrap();
        assert!(
            preview.changes.contains(&"High contrast: on".to_string()),
            "{:?}",
            preview.changes
        );
        assert!(
            preview
                .changes
                .contains(&"Text size: 100% -> 130%".to_string()),
            "{:?}",
            preview.changes
        );
        assert!(
            preview.changes.contains(&"Reduce motion: on".to_string()),
            "{:?}",
            preview.changes
        );
    }

    #[test]
    fn export_excludes_the_lock_password_and_runtime_state() {
        let settings = exported_fixture();
        let hash = settings.lock.hash.clone().unwrap();
        let export = SettingsExport::new(&settings, UNIX_EPOCH);
        let json = export.to_json().unwrap();

        assert!(
            !json.contains(&hash),
            "the export must not contain the hash"
        );
        assert!(
            !json.contains("argon2"),
            "the export must not contain hash data"
        );
        assert!(
            !json.contains("unread\": 7"),
            "unread counts are runtime state"
        );
        assert!(!json.contains("1280.0"), "window bounds are runtime state");

        let restored = SettingsExport::from_bytes(json.as_bytes()).unwrap();
        assert!(restored.lock.hash.is_none());
        assert!(!restored.lock.enabled);
        assert!(!restored.lock.lock_on_suspend);
        assert!(!restored.lock.lock_on_screen_lock);
        assert_eq!(restored.accounts[0].unread, 0);
        assert!(restored.accounts[0].bounds.is_none());
        assert!(!restored.accounts[0].maximized);
    }

    #[test]
    fn import_discards_a_lock_password_found_in_a_file() {
        let mut settings = exported_fixture();
        settings.lock.hash = None;
        let mut export = SettingsExport::new(&settings, UNIX_EPOCH);
        export.settings.lock.hash = Some("$argon2id$smuggled".to_string());
        export.settings.lock.enabled = true;
        export.settings.lock.lock_on_launch = true;
        let json = serde_json::to_vec(&export).unwrap();

        let restored = SettingsExport::from_bytes(&json).unwrap();
        assert!(restored.lock.hash.is_none());
        assert!(!restored.lock.enabled);
        assert!(!restored.lock.lock_on_launch);
        assert_eq!(restored.lock.idle_minutes, 0);
    }

    #[test]
    fn import_tolerates_unknown_fields() {
        let json = br#"{
            "version": 1,
            "exported_at": "2026-01-01T00:00:00Z",
            "future_top_level": {"anything": true},
            "settings": {
                "version": 1,
                "theme": "light",
                "languages": ["en"],
                "accounts": [{"id": "a", "name": "A", "unknown_account": 3}]
            }
        }"#;

        let settings = SettingsExport::from_bytes(json).unwrap();
        assert_eq!(settings.theme, ThemeMode::Light);
        assert_eq!(settings.accounts[0].name, "A");
        assert_eq!(settings.accounts[0].id, "a");
    }

    #[test]
    fn import_rejects_invalid_json() {
        let error = SettingsExport::from_bytes(b"{not json").unwrap_err();
        assert!(
            error
                .to_string()
                .contains("not a valid OxideZap settings export"),
            "{error}"
        );
    }

    #[test]
    fn import_rejects_an_unknown_version() {
        let json = br#"{"version": 2, "exported_at": "2026-01-01T00:00:00Z", "settings": {}}"#;
        let error = SettingsExport::from_bytes(json).unwrap_err();
        assert!(error.to_string().contains("version 2"), "{error}");
        assert!(error.to_string().contains("supports version 1"), "{error}");
    }

    #[test]
    fn import_rejects_a_file_that_is_too_large() {
        let bytes = vec![b' '; MAX_IMPORT_BYTES as usize + 1];
        let error = SettingsExport::from_bytes(&bytes).unwrap_err();
        assert!(error.to_string().contains("too large"), "{error}");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("huge.json");
        fs::write(&path, &bytes).unwrap();
        let error = ImportPreview::from_path(&path, &Settings::default()).unwrap_err();
        assert!(error.to_string().contains("too large"), "{error}");
    }

    #[test]
    fn import_normalizes_out_of_range_values() {
        let json = br#"{
            "version": 1,
            "exported_at": "2026-01-01T00:00:00Z",
            "settings": {
                "version": 1,
                "zoom": 9.0,
                "shortcut": "   ",
                "lock": {"enabled": true, "hash": "$argon2id$smuggled"},
                "accounts": [{"id": "a", "name": "A"}],
                "active_account": "missing"
            }
        }"#;

        let settings = SettingsExport::from_bytes(json).unwrap();
        assert_eq!(settings.zoom, MAX_ZOOM);
        assert_eq!(settings.shortcut, DEFAULT_SHORTCUT);
        assert!(settings.lock.hash.is_none());
        assert_eq!(settings.active_account.as_deref(), Some("a"));
    }

    #[test]
    fn import_preview_summarizes_the_changes() {
        let current = Settings::default();
        let import = exported_fixture();
        let json = SettingsExport::new(&import, UNIX_EPOCH).to_json().unwrap();

        let preview = ImportPreview::from_bytes(json.as_bytes(), &current).unwrap();
        assert!(
            preview
                .changes
                .contains(&"Theme: System -> Dark".to_string())
        );
        assert!(preview.changes.contains(&"Zoom: 100% -> 125%".to_string()));
        assert!(
            preview
                .changes
                .iter()
                .any(|change| change.starts_with("Accounts:"))
        );
    }

    #[test]
    fn import_preview_reports_an_identical_file() {
        let mut current = Settings::default();
        current.ensure_first_account();
        let json = SettingsExport::new(&current, UNIX_EPOCH).to_json().unwrap();

        let preview = ImportPreview::from_bytes(json.as_bytes(), &current).unwrap();
        assert_eq!(preview.changes, vec!["No preference changes."]);
    }

    fn manual_proxy(
        protocol: ProxyProtocol,
        host: &str,
        port: u16,
        username: &str,
        password: &str,
    ) -> ManualProxy {
        ManualProxy {
            protocol,
            host: host.to_string(),
            port,
            username: username.to_string(),
            password: password.to_string(),
        }
    }

    #[test]
    fn proxy_defaults_to_system_mode() {
        let settings = Settings::default();
        assert_eq!(settings.network.proxy.mode, ProxyMode::System);
        assert_eq!(settings.network.proxy.manual.protocol, ProxyProtocol::Http);
        assert_eq!(
            settings.network.proxy.manual.port,
            ManualProxy::DEFAULT_PORT
        );
        assert!(settings.network.proxy.validate().is_ok());
        assert_eq!(settings.network.proxy.uri().unwrap(), None);
    }

    #[test]
    fn legacy_settings_use_the_system_proxy() {
        let json = br#"{"version":1,"accounts":[{"id":"a","name":"A"}],"active_account":"a"}"#;
        let settings: Settings = serde_json::from_slice(json).unwrap();

        assert_eq!(settings.network.proxy.mode, ProxyMode::System);
        assert!(settings.network.proxy.uri().unwrap().is_none());
    }

    #[test]
    fn proxy_modes_serialize_with_stable_names() {
        for (mode, encoded) in [
            (ProxyMode::System, "\"system\""),
            (ProxyMode::NoProxy, "\"none\""),
            (ProxyMode::Manual, "\"manual\""),
        ] {
            assert_eq!(serde_json::to_string(&mode).unwrap(), encoded);
            let decoded: ProxyMode = serde_json::from_str(encoded).unwrap();
            assert_eq!(decoded, mode);
        }
    }

    #[test]
    fn manual_proxy_uri_encodes_credentials() {
        let manual = manual_proxy(
            ProxyProtocol::Http,
            "proxy.example",
            3128,
            "alice",
            "p@ss word",
        );

        assert_eq!(
            manual.uri().unwrap(),
            "http://alice:p%40ss%20word@proxy.example:3128"
        );
    }

    #[test]
    fn manual_proxy_uri_uses_the_selected_protocol() {
        for (protocol, scheme) in [
            (ProxyProtocol::Http, "http"),
            (ProxyProtocol::Https, "https"),
            (ProxyProtocol::Socks, "socks"),
        ] {
            let manual = manual_proxy(protocol, "127.0.0.1", 8080, "", "");
            assert_eq!(manual.uri().unwrap(), format!("{scheme}://127.0.0.1:8080"));
        }
    }

    #[test]
    fn manual_proxy_validation_rejects_incomplete_or_unsafe_values() {
        assert!(
            manual_proxy(ProxyProtocol::Http, "proxy.example", 8080, "", "")
                .validate()
                .is_ok()
        );
        for host in [
            "",
            "   ",
            "http://proxy",
            "proxy example",
            "user@proxy",
            "proxy/path",
        ] {
            let manual = manual_proxy(ProxyProtocol::Http, host, 8080, "", "");
            assert!(manual.validate().is_err(), "accepted host {host:?}");
        }

        let zero_port = manual_proxy(ProxyProtocol::Http, "proxy.example", 0, "", "");
        assert!(zero_port.validate().is_err());

        let password_without_username =
            manual_proxy(ProxyProtocol::Http, "proxy.example", 8080, "", "secret");
        assert!(password_without_username.validate().is_err());

        let ipv6 = manual_proxy(ProxyProtocol::Http, "[::1]", 8080, "", "");
        assert!(ipv6.validate().is_ok());
        assert_eq!(ipv6.uri().unwrap(), "http://[::1]:8080");

        let unbracketed_ipv6 = manual_proxy(ProxyProtocol::Http, "::1", 8080, "", "");
        assert!(unbracketed_ipv6.validate().is_err());
    }

    #[test]
    fn non_manual_modes_ignore_manual_validation() {
        let invalid = manual_proxy(ProxyProtocol::Http, "http://bad", 0, "", "secret");
        for mode in [ProxyMode::System, ProxyMode::NoProxy] {
            let proxy = ProxySettings {
                mode,
                manual: invalid.clone(),
            };
            assert!(proxy.validate().is_ok());
            assert_eq!(proxy.uri().unwrap(), None);
        }
    }

    #[test]
    fn manual_proxy_normalization_trims_the_host_and_drops_orphan_credentials() {
        let mut manual = manual_proxy(
            ProxyProtocol::Socks,
            "  proxy.example  ",
            1080,
            "  ",
            "secret",
        );
        manual.normalize();

        assert_eq!(manual.host, "proxy.example");
        assert!(manual.username.is_empty());
        assert!(manual.password.is_empty());
    }

    #[test]
    fn manual_proxy_debug_output_redacts_credentials() {
        let manual = manual_proxy(
            ProxyProtocol::Http,
            "proxy.example",
            3128,
            "alice",
            "p@ss word",
        );
        let debug = format!("{manual:?}");

        assert!(!debug.contains("alice"), "{debug}");
        assert!(!debug.contains("p@ss word"), "{debug}");
        assert!(debug.contains("proxy.example"), "{debug}");
    }

    #[test]
    fn settings_debug_output_redacts_proxy_credentials() {
        let mut settings = Settings::default();
        settings.network.proxy = ProxySettings {
            mode: ProxyMode::Manual,
            manual: manual_proxy(
                ProxyProtocol::Http,
                "proxy.example",
                3128,
                "alice",
                "p@ss word",
            ),
        };

        let debug = format!("{settings:?}");
        assert!(!debug.contains("alice"), "{debug}");
        assert!(!debug.contains("p@ss word"), "{debug}");
    }

    #[test]
    fn proxy_summary_redacts_credentials() {
        let proxy = ProxySettings {
            mode: ProxyMode::Manual,
            manual: manual_proxy(
                ProxyProtocol::Http,
                "proxy.example",
                3128,
                "alice",
                "p@ss word",
            ),
        };
        let summary = proxy.redacted_summary();

        assert!(summary.contains("proxy.example:3128"), "{summary}");
        assert!(!summary.contains("alice"), "{summary}");
        assert!(!summary.contains("p@ss word"), "{summary}");
    }

    #[test]
    fn proxy_settings_round_trip_through_the_settings_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let mut settings = Settings::default();
        settings.ensure_first_account();
        settings.network.proxy = ProxySettings {
            mode: ProxyMode::Manual,
            manual: manual_proxy(
                ProxyProtocol::Socks,
                "proxy.example",
                1080,
                "alice",
                "s3cret",
            ),
        };

        settings.save(&path).unwrap();
        let raw = fs::read_to_string(&path).unwrap();
        assert!(
            !raw.contains("s3cret"),
            "settings.json must not contain the password"
        );
        assert!(
            raw.contains("alice"),
            "the username remains in settings.json"
        );
        let loaded = Settings::load(&path).unwrap();
        assert_eq!(loaded.network.proxy.mode, ProxyMode::Manual);
        assert_eq!(loaded.network.proxy.manual.host, "proxy.example");
        assert_eq!(loaded.network.proxy.manual.port, 1080);
        assert_eq!(loaded.network.proxy.manual.username, "alice");
        assert!(loaded.network.proxy.manual.password.is_empty());
    }

    #[test]
    fn legacy_plaintext_proxy_password_loads_once_and_disappears_on_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let mut settings = Settings::default();
        settings.ensure_first_account();
        settings.network.proxy = ProxySettings {
            mode: ProxyMode::Manual,
            manual: manual_proxy(
                ProxyProtocol::Http,
                "proxy.example",
                3128,
                "alice",
                "legacy-secret",
            ),
        };
        let mut value = serde_json::to_value(&settings).unwrap();
        value["network"]["proxy"]["manual"]["password"] =
            serde_json::Value::String("legacy-secret".to_string());
        fs::write(&path, serde_json::to_vec_pretty(&value).unwrap()).unwrap();

        let loaded = Settings::load(&path).unwrap();
        assert_eq!(loaded.network.proxy.manual.password, "legacy-secret");
        loaded.save(&path).unwrap();
        let raw = fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("legacy-secret"), "{raw}");
    }

    #[test]
    fn exports_strip_proxy_credentials() {
        let mut settings = Settings::default();
        settings.network.proxy = ProxySettings {
            mode: ProxyMode::Manual,
            manual: manual_proxy(
                ProxyProtocol::Http,
                "proxy.example",
                3128,
                "alice",
                "p@ss word",
            ),
        };

        let export = SettingsExport::new(&settings, UNIX_EPOCH);
        let proxy = &export.settings.network.proxy;

        assert_eq!(proxy.mode, ProxyMode::Manual);
        assert_eq!(proxy.manual.host, "proxy.example");
        assert!(proxy.manual.username.is_empty());
        assert!(proxy.manual.password.is_empty());
    }

    #[test]
    fn imports_strip_proxy_credentials() {
        let mut settings = Settings::default();
        settings.network.proxy = ProxySettings {
            mode: ProxyMode::Manual,
            manual: manual_proxy(
                ProxyProtocol::Http,
                "proxy.example",
                3128,
                "alice",
                "p@ss word",
            ),
        };
        let export = SettingsExport {
            version: SETTINGS_EXPORT_VERSION,
            exported_at: "2026-01-01T00:00:00Z".to_string(),
            settings,
        };
        let bytes = serde_json::to_vec(&export).unwrap();

        let imported = SettingsExport::from_bytes(&bytes).unwrap();

        assert_eq!(imported.network.proxy.mode, ProxyMode::Manual);
        assert_eq!(imported.network.proxy.manual.host, "proxy.example");
        assert!(imported.network.proxy.manual.username.is_empty());
        assert!(imported.network.proxy.manual.password.is_empty());
    }

    #[test]
    fn system_proxy_uris_are_parsed() {
        let endpoint = parse_proxy_uri("socks://alice:p%40ss@127.0.0.1:1080").unwrap();
        assert_eq!(endpoint.protocol, ProxyProtocol::Socks);
        assert_eq!(endpoint.host, "127.0.0.1");
        assert_eq!(endpoint.port, 1080);
        assert_eq!(endpoint.username, "alice");
        assert_eq!(endpoint.password, "p@ss");

        let endpoint = parse_proxy_uri("http://proxy.example").unwrap();
        assert_eq!(endpoint.protocol, ProxyProtocol::Http);
        assert_eq!(endpoint.host, "proxy.example");
        assert_eq!(endpoint.port, 80);

        let endpoint = parse_proxy_uri("https://proxy.example:8443").unwrap();
        assert_eq!(endpoint.protocol, ProxyProtocol::Https);
        assert_eq!(endpoint.port, 8443);

        let endpoint = parse_proxy_uri("socks://[::1]:1080").unwrap();
        assert_eq!(endpoint.host, "::1");
        assert_eq!(endpoint.redacted_label(), "socks://[::1]:1080");

        assert!(parse_proxy_uri("ftp://proxy.example:21").is_err());
        assert!(parse_proxy_uri("not a url").is_err());
    }

    #[test]
    fn http_proxy_basic_auth_uses_standard_base64() {
        assert_eq!(base64_encode(b"alice:secret"), "YWxpY2U6c2VjcmV0");
        assert_eq!(base64_encode(b"a"), "YQ==");
        assert_eq!(base64_encode(b"ab"), "YWI=");
        assert_eq!(base64_encode(b"abc"), "YWJj");
        assert_eq!(base64_encode(b""), "");
    }

    #[test]
    fn http_status_parser_handles_proxy_responses() {
        assert_eq!(
            parse_http_status(b"HTTP/1.1 200 Connection established\r\n\r\n"),
            Some(200)
        );
        assert_eq!(
            parse_http_status(b"HTTP/1.1 407 Proxy Authentication Required\r\n"),
            Some(407)
        );
        assert_eq!(parse_http_status(b"garbage"), None);
    }

    #[test]
    fn import_preview_reports_removed_proxy_credentials() {
        let mut current = Settings::default();
        current.ensure_first_account();
        current.network.proxy = ProxySettings {
            mode: ProxyMode::Manual,
            manual: manual_proxy(
                ProxyProtocol::Http,
                "proxy.example",
                3128,
                "alice",
                "s3cret",
            ),
        };
        let json = SettingsExport::new(&current, UNIX_EPOCH).to_json().unwrap();

        let preview = ImportPreview::from_bytes(json.as_bytes(), &current).unwrap();

        assert!(
            preview
                .changes
                .contains(&"Network proxy credentials: removed".to_string()),
            "{:?}",
            preview.changes
        );
    }

    #[test]
    fn export_file_names_are_dated_and_safe() {
        let name = export_file_name(UNIX_EPOCH + Duration::from_secs(1_700_000_000));
        assert_eq!(name, "oxidezap-settings-2023-11-14T22-13-20Z.json");
    }

    #[test]
    fn json_extension_is_added_only_when_missing() {
        assert_eq!(
            json_path(PathBuf::from("/tmp/settings")),
            PathBuf::from("/tmp/settings.json")
        );
        assert_eq!(
            json_path(PathBuf::from("/tmp/settings.JSON")),
            PathBuf::from("/tmp/settings.JSON")
        );
    }

    fn monitor(key: &str, x: f32, y: f32, width: f32, height: f32) -> MonitorArea {
        MonitorArea {
            key: key.to_string(),
            bounds: SavedBounds {
                x,
                y,
                width,
                height,
            },
        }
    }

    fn bounds(x: f32, y: f32, width: f32, height: f32) -> SavedBounds {
        SavedBounds {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn window_mode_preferences_survive_a_round_trip() {
        let mut account = Account::with_id("acc-1", "Work");
        account.always_on_top = true;
        account.mini_mode = true;
        account.normal_bounds = Some(bounds(10.0, 20.0, 1180.0, 780.0));
        account.mini_bounds = Some(bounds(40.0, 50.0, 420.0, 620.0));
        let settings = Settings {
            accounts: vec![account],
            active_account: Some("acc-1".to_string()),
            ..Settings::default()
        };
        let json = serde_json::to_string(&settings).unwrap();

        let restored: Settings = serde_json::from_str(&json).unwrap();

        assert!(restored.accounts[0].always_on_top);
        assert!(restored.accounts[0].mini_mode);
        assert_eq!(
            restored.accounts[0].normal_bounds,
            Some(bounds(10.0, 20.0, 1180.0, 780.0))
        );
        assert_eq!(
            restored.accounts[0].mini_bounds,
            Some(bounds(40.0, 50.0, 420.0, 620.0))
        );
    }

    #[test]
    fn legacy_settings_default_the_new_window_mode_fields() {
        let json = br#"{"version":1,"accounts":[{"id":"a","name":"A"}],"active_account":"a"}"#;

        let settings: Settings = serde_json::from_slice(json).unwrap();

        assert!(!settings.accounts[0].always_on_top);
        assert!(!settings.accounts[0].mini_mode);
        assert!(settings.accounts[0].normal_bounds.is_none());
        assert!(settings.accounts[0].bounds_by_monitor.is_empty());
    }

    #[test]
    fn bounds_restore_on_the_monitor_that_contained_them() {
        let monitors = [
            monitor("left", 0.0, 0.0, 1920.0, 1080.0),
            monitor("right", 1920.0, 0.0, 1920.0, 1080.0),
        ];
        let mut account = Account::with_id("acc-1", "Work");
        account
            .bounds_by_monitor
            .insert("right".to_string(), bounds(2000.0, 100.0, 900.0, 700.0));
        account
            .bounds_by_monitor
            .insert("left".to_string(), bounds(100.0, 100.0, 800.0, 600.0));
        account.bounds = Some(bounds(2000.0, 100.0, 900.0, 700.0));

        let restored = restore_account_bounds(&account, &monitors, &monitors[0].bounds);

        assert_eq!(restored, bounds(2000.0, 100.0, 900.0, 700.0));
    }

    #[test]
    fn removing_a_monitor_clamps_the_saved_bounds_to_an_available_monitor() {
        let monitors = [monitor("left", 0.0, 0.0, 1920.0, 1080.0)];
        let mut account = Account::with_id("acc-1", "Work");
        account
            .bounds_by_monitor
            .insert("right".to_string(), bounds(2000.0, 100.0, 1280.0, 800.0));
        account.bounds = Some(bounds(2000.0, 100.0, 1280.0, 800.0));

        let restored = restore_account_bounds(&account, &monitors, &monitors[0].bounds);

        assert_eq!(restored, bounds(640.0, 100.0, 1280.0, 800.0));
        assert!(restored.is_valid());
    }

    #[test]
    fn monitor_bounds_are_recorded_for_the_monitor_under_the_window() {
        let monitors = [
            monitor("left", 0.0, 0.0, 1920.0, 1080.0),
            monitor("right", 1920.0, 0.0, 1920.0, 1080.0),
        ];
        let mut account = Account::with_id("acc-1", "Work");

        account.remember_bounds_for_monitor(&monitors, &bounds(2400.0, 80.0, 1100.0, 760.0));

        assert_eq!(
            account.bounds_by_monitor.get("right"),
            Some(&bounds(2400.0, 80.0, 1100.0, 760.0))
        );
        assert!(!account.bounds_by_monitor.contains_key("left"));
    }

    #[test]
    fn monitor_bounds_are_capped_and_pruned() {
        let mut account = Account::with_id("acc-1", "Work");
        for index in 0..(MAX_SAVED_MONITORS + 6) {
            account.bounds_by_monitor.insert(
                format!("monitor-{index}"),
                bounds(index as f32, 0.0, 900.0, 700.0),
            );
        }
        account
            .bounds_by_monitor
            .insert("bad".to_string(), bounds(f32::NAN, 0.0, 20.0, 20.0));
        let mut settings = Settings {
            accounts: vec![account],
            active_account: Some("acc-1".to_string()),
            ..Settings::default()
        };

        settings.normalize();

        assert_eq!(
            settings.accounts[0].bounds_by_monitor.len(),
            MAX_SAVED_MONITORS
        );
        assert!(!settings.accounts[0].bounds_by_monitor.contains_key("bad"));
    }

    #[test]
    fn export_keeps_window_modes_but_scrubs_monitor_bounds() {
        let mut account = Account::with_id("acc-1", "Work");
        account.always_on_top = true;
        account.mini_mode = true;
        account.normal_bounds = Some(bounds(10.0, 20.0, 1180.0, 780.0));
        account.mini_bounds = Some(bounds(40.0, 50.0, 420.0, 620.0));
        account
            .bounds_by_monitor
            .insert("left".to_string(), bounds(10.0, 20.0, 1180.0, 780.0));
        account.bounds = Some(bounds(10.0, 20.0, 1180.0, 780.0));
        let settings = Settings {
            accounts: vec![account],
            active_account: Some("acc-1".to_string()),
            ..Settings::default()
        };

        let export = SettingsExport::new(&settings, UNIX_EPOCH);
        let json = export.to_json().unwrap();
        let restored = SettingsExport::from_bytes(json.as_bytes()).unwrap();

        assert!(json.contains("always_on_top"));
        assert!(json.contains("mini_mode"));
        assert!(!json.contains("normal_bounds"));
        assert!(!json.contains("bounds_by_monitor"));
        assert!(restored.accounts[0].always_on_top);
        assert!(restored.accounts[0].mini_mode);
        assert!(restored.accounts[0].normal_bounds.is_none());
        assert!(restored.accounts[0].mini_bounds.is_none());
        assert!(restored.accounts[0].bounds_by_monitor.is_empty());
    }

    #[test]
    fn mini_bounds_allow_smaller_windows_than_normal_bounds() {
        let mini = bounds(0.0, 0.0, 420.0, 620.0);
        assert!(mini.is_usable());
        assert!(!mini.is_valid());
        assert!(!bounds(0.0, 0.0, 200.0, 200.0).is_usable());
    }

    #[cfg(unix)]
    #[test]
    fn backups_are_dated_private_and_never_overwrite() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("backups");
        let settings = exported_fixture();
        let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);

        let first = write_settings_backup(&dir, &settings, now).unwrap();
        let second = write_settings_backup(&dir, &settings, now).unwrap();

        assert_ne!(first, second);
        assert!(
            first
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("settings-2023-11-14T22-13-20Z")
        );
        assert_eq!(
            fs::metadata(&first).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let restored = Settings::load(&first).unwrap();
        assert_eq!(restored, settings);
    }

    #[test]
    fn normalize_replaces_unsafe_and_duplicate_account_ids() {
        let mut settings: Settings = serde_json::from_str(
            r#"{
              "accounts": [
                {"id": "../escape", "name": "Unsafe"},
                {"id": "same", "name": "One"},
                {"id": "same", "name": "Two"},
                {"id": "", "name": "Empty"}
              ],
              "active_account": "../escape"
            }"#,
        )
        .unwrap();
        settings.normalize();
        let ids: Vec<String> = settings
            .accounts
            .iter()
            .map(|account| account.id.clone())
            .collect();
        assert_eq!(ids.len(), 4);
        assert!(
            ids.iter()
                .all(|id| crate::settings::storage::is_safe_account_id(id))
        );
        let unique: HashSet<_> = ids.iter().cloned().collect();
        assert_eq!(unique.len(), 4);
        assert!(ids.contains(&"same".to_string()));
        assert_eq!(settings.active_account.as_deref(), Some(ids[0].as_str()));
        assert_eq!(settings.accounts[1].name, "One");
        assert_eq!(settings.accounts[2].name, "Two");
    }

    #[test]
    fn normalize_resets_invalid_or_colliding_shortcuts() {
        let mut settings = Settings {
            shortcut: "not a shortcut".to_string(),
            boss_key: "Ctrl+Unknown".to_string(),
            ..Settings::default()
        };
        settings.normalize();
        assert_eq!(settings.shortcut, DEFAULT_SHORTCUT);
        assert_eq!(settings.boss_key, DEFAULT_BOSS_KEY);

        let mut duplicate = Settings {
            shortcut: "Ctrl+Shift+K".to_string(),
            boss_key: "ctrl+shift+k".to_string(),
            ..Settings::default()
        };
        duplicate.normalize();
        assert_eq!(duplicate.shortcut, "Ctrl+Shift+K");
        assert_eq!(duplicate.boss_key, DEFAULT_BOSS_KEY);
    }

    #[test]
    fn custom_css_validator_rejects_escapes_and_remote_loads() {
        for css in [
            r"@\69 mport url(https://evil.test/a.css);",
            r"body { background: u\72 l(https://evil.test/a.png); }",
            r#"body { background-image: image-set("https://evil.test/a.png" 1x); }"#,
            r#"@font-face { font-family: x; src: "https://evil.test/f.woff2"; }"#,
            "body { background: url(//evil.test/a.png); }",
            r"body { background: image-set('//evil.test/a.png' 1x); }",
            r"body { background: url(data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg'/>); }",
            r"body { content: 'j\61vascript:alert(1)'; }",
        ] {
            assert!(validate_custom_css(css).is_err(), "{css}");
        }
        assert!(
            validate_custom_css("body { background: url(data:image/png;base64,ab//cd); }").is_ok()
        );
        assert!(validate_custom_css("body { color: red; }").is_ok());
        assert!(validate_custom_css("body { /* @import url(https://x) */ color: red; }").is_ok());
    }
}
