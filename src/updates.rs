use std::cmp::Ordering;
use std::fmt;
use std::fs;
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::{debug, warn};
use uuid::Uuid;

/// The checker contacts GitHub at most once per day.
pub const CHECK_INTERVAL_SECS: u64 = 24 * 60 * 60;
pub const LATEST_RELEASE_URL: &str =
    "https://api.github.com/repos/artur282/oxidezap/releases/latest";
pub const USER_AGENT: &str = concat!("OxideZap/", env!("CARGO_PKG_VERSION"));

const RELEASE_URL_PREFIX: &str = "https://github.com/artur282/oxidezap/releases/";
const RELEASE_DOWNLOAD_PREFIX: &str = "https://github.com/artur282/oxidezap/releases/download/";
const CHECKSUMS_ASSET: &str = "SHA256SUMS";
const CHECKSUMS_SIGNATURE_ASSET: &str = "SHA256SUMS.minisig";
/// Base64 minisign public key pinned for release `SHA256SUMS.minisig`. The
/// matching secret key is provisioned only as a GitHub Actions secret.
const MINISIGN_PUBLIC_KEY: &str = "RWTHtKV8BNJ3iIyY8mDsP8UYEC0E4cvep6H/yKqRjCv1FGMWmxxIZWd/";
/// Binary tarballs are published for these architectures; AppImages only for
/// x86_64.
const BINARY_ARCHITECTURES: [&str; 2] = ["x86_64", "aarch64"];
const APPIMAGE_ARCH: &str = "x86_64";
const APPIMAGE_ASSET_SUFFIX: &str = "-x86_64.AppImage";
const MAX_RESPONSE_BYTES: usize = 64 * 1024;
const MAX_ASSET_BYTES: u64 = 512 * 1024 * 1024;
const REQUEST_TIMEOUT_SECONDS: &str = "10";
const CONNECT_TIMEOUT_SECONDS: &str = "5";
const DOWNLOAD_TIMEOUT_SECONDS: &str = "600";

/// A release returned by the GitHub API, or reconstructed from the cache.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub tag: String,
    pub url: String,
}

/// A newer release worth showing in Settings > About.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateInfo {
    pub version: String,
    pub url: String,
}

/// Everything the About section needs to render the update state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UpdateState {
    pub current_version: String,
    pub available: Option<UpdateInfo>,
    pub latest_version: Option<String>,
    pub skipped_version: Option<String>,
    pub last_checked: Option<u64>,
    pub development: bool,
    /// Whether this installation can replace itself at all.
    pub support: UpdateSupport,
    /// Automatic install progress for the newest release.
    pub install: InstallState,
}

/// Why automatic updates cannot run in this installation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UpdateSupport {
    #[default]
    Supported,
    DevelopmentBuild,
    Flatpak,
    UnsupportedPlatform,
}

/// Outcome of the automatic install performed by the update worker.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum InstallState {
    #[default]
    Idle,
    Installing {
        version: String,
    },
    /// Written to disk; it starts on the next launch.
    Installed {
        version: String,
    },
    Failed {
        version: String,
        reason: InstallFailure,
    },
}

/// Coarse failure reason; the About section turns it into a localized message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallFailure {
    /// The release does not publish the asset this installation needs.
    NoAsset,
    Download,
    Checksum,
    /// The release checksum signature is missing or invalid.
    Signature,
    Extract,
    /// The folder that holds the executable is not writable.
    WriteDenied,
    Install,
}

/// How this copy of OxideZap was started, and therefore how it can replace
/// itself. Collected once per worker run so the decision stays testable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallEnvironment {
    /// `$APPIMAGE`: the file the running AppImage was started from.
    pub appimage: Option<PathBuf>,
    /// `$FLATPAK_ID`: set inside a Flatpak sandbox.
    pub flatpak: bool,
    /// `current_exe`, the file to replace for a binary installation.
    pub executable: Option<PathBuf>,
    /// `std::env::consts::ARCH`.
    pub architecture: String,
}

impl InstallEnvironment {
    pub fn detect() -> Self {
        Self {
            appimage: std::env::var_os("APPIMAGE")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from),
            flatpak: std::env::var_os("FLATPAK_ID").is_some(),
            executable: std::env::current_exe().ok(),
            architecture: std::env::consts::ARCH.to_string(),
        }
    }

    /// Development builds never install releases, and Flatpak updates belong
    /// to the bundle or remote that installed OxideZap.
    pub fn support(&self, development: bool) -> UpdateSupport {
        if development {
            return UpdateSupport::DevelopmentBuild;
        }
        if self.flatpak {
            return UpdateSupport::Flatpak;
        }
        if binary_architecture(&self.architecture).is_none() {
            return UpdateSupport::UnsupportedPlatform;
        }
        if self.appimage.is_some() && self.architecture != APPIMAGE_ARCH {
            return UpdateSupport::UnsupportedPlatform;
        }
        if self.appimage.is_some() || self.executable.is_some() {
            UpdateSupport::Supported
        } else {
            UpdateSupport::UnsupportedPlatform
        }
    }

    /// The file an installed release replaces. An AppImage is replaced as a
    /// whole; a binary installation replaces its own executable.
    pub fn target(&self) -> Option<UpdateTarget> {
        if let Some(path) = &self.appimage {
            let path = fs::canonicalize(path).unwrap_or_else(|_| path.clone());
            return Some(UpdateTarget::AppImage { path });
        }
        self.executable
            .clone()
            .map(|path| UpdateTarget::Binary { path })
    }
}

/// The file an automatic update replaces.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateTarget {
    AppImage { path: PathBuf },
    Binary { path: PathBuf },
}

impl UpdateTarget {
    pub fn path(&self) -> &Path {
        match self {
            Self::AppImage { path } | Self::Binary { path } => path,
        }
    }
}

/// Snapshot taken on the GPUI thread and handed to the update worker.
#[derive(Clone, Debug)]
pub struct CheckConfig {
    pub current_version: String,
    pub automatic: bool,
    pub auto_update: bool,
    pub skipped_version: Option<String>,
    pub cache_file: PathBuf,
}

impl CheckConfig {
    pub fn new(
        current_version: impl Into<String>,
        automatic: bool,
        auto_update: bool,
        skipped_version: Option<String>,
        cache_file: PathBuf,
    ) -> Self {
        Self {
            current_version: current_version.into(),
            automatic,
            auto_update,
            skipped_version,
            cache_file,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Version {
    major: u64,
    minor: u64,
    patch: u64,
    prerelease: Vec<Identifier>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Identifier {
    Numeric(u64),
    Text(String),
}

impl Version {
    fn parse(value: &str) -> Option<Self> {
        let value = value.trim();
        let value = value
            .strip_prefix('v')
            .or_else(|| value.strip_prefix('V'))
            .unwrap_or(value);
        if value.is_empty() {
            return None;
        }

        let (value, build) = match value.split_once('+') {
            Some((value, build)) => (value, Some(build)),
            None => (value, None),
        };
        if build.is_some_and(|build| !valid_build_metadata(build)) {
            return None;
        }

        let (core, prerelease) = match value.split_once('-') {
            Some((core, prerelease)) => (core, Some(prerelease)),
            None => (value, None),
        };

        let mut parts = core.split('.');
        let major = parse_core_number(parts.next()?)?;
        let minor = parse_core_number(parts.next()?)?;
        let patch = parse_core_number(parts.next()?)?;
        if parts.next().is_some() {
            return None;
        }

        let prerelease = match prerelease {
            Some(prerelease) => parse_prerelease(prerelease)?,
            None => Vec::new(),
        };

        Some(Self {
            major,
            minor,
            patch,
            prerelease,
        })
    }

    fn is_prerelease(&self) -> bool {
        !self.prerelease.is_empty()
    }
}

impl fmt::Display for Version {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}.{}.{}", self.major, self.minor, self.patch)?;
        for (index, identifier) in self.prerelease.iter().enumerate() {
            formatter.write_str(if index == 0 { "-" } else { "." })?;
            match identifier {
                Identifier::Numeric(number) => write!(formatter, "{number}")?,
                Identifier::Text(text) => formatter.write_str(text)?,
            }
        }
        Ok(())
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        self.major
            .cmp(&other.major)
            .then_with(|| self.minor.cmp(&other.minor))
            .then_with(|| self.patch.cmp(&other.patch))
            .then_with(|| compare_prerelease(&self.prerelease, &other.prerelease))
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn compare_prerelease(left: &[Identifier], right: &[Identifier]) -> Ordering {
    match (left.is_empty(), right.is_empty()) {
        (true, true) => return Ordering::Equal,
        (true, false) => return Ordering::Greater,
        (false, true) => return Ordering::Less,
        (false, false) => {}
    }

    for (left, right) in left.iter().zip(right) {
        let ordering = match (left, right) {
            (Identifier::Numeric(left), Identifier::Numeric(right)) => left.cmp(right),
            (Identifier::Numeric(_), Identifier::Text(_)) => Ordering::Less,
            (Identifier::Text(_), Identifier::Numeric(_)) => Ordering::Greater,
            (Identifier::Text(left), Identifier::Text(right)) => left.cmp(right),
        };
        if ordering != Ordering::Equal {
            return ordering;
        }
    }

    left.len().cmp(&right.len())
}

fn parse_core_number(value: &str) -> Option<u64> {
    if value.is_empty() || (value.len() > 1 && value.starts_with('0')) {
        return None;
    }
    value.parse().ok()
}

fn parse_prerelease(value: &str) -> Option<Vec<Identifier>> {
    if value.is_empty() {
        return None;
    }
    value
        .split('.')
        .map(|identifier| {
            if identifier.is_empty()
                || !identifier
                    .chars()
                    .all(|character| character.is_ascii_alphanumeric() || character == '-')
            {
                return None;
            }
            if identifier
                .chars()
                .all(|character| character.is_ascii_digit())
            {
                if identifier.len() > 1 && identifier.starts_with('0') {
                    return None;
                }
                return Some(Identifier::Numeric(identifier.parse().ok()?));
            }
            Some(Identifier::Text(identifier.to_string()))
        })
        .collect()
}

fn valid_build_metadata(value: &str) -> bool {
    !value.is_empty()
        && value.split('.').all(|identifier| {
            !identifier.is_empty()
                && identifier
                    .chars()
                    .all(|character| character.is_ascii_alphanumeric() || character == '-')
        })
}

/// Compares the installed version with the latest GitHub release tag.
///
/// Returns `None` when either version is invalid, when the release is the same
/// version, or when it is older. Development and prerelease handling is left to
/// the caller so this function stays a pure comparison.
pub fn check_for_update(current: &str, latest: &Release) -> Option<UpdateInfo> {
    let current = Version::parse(current)?;
    let latest_version = Version::parse(&latest.tag)?;
    if latest_version <= current {
        return None;
    }
    Some(UpdateInfo {
        version: latest_version.to_string(),
        url: latest.url.clone(),
    })
}

/// A prerelease or a build with local metadata is not comparable with a
/// published release.
pub fn is_development_version(version: &str) -> bool {
    version.contains('+') || Version::parse(version).is_some_and(|version| version.is_prerelease())
}

fn is_development_build(config: &CheckConfig) -> bool {
    cfg!(debug_assertions)
        || is_development_version(env!("CARGO_PKG_VERSION"))
        || is_development_version(&config.current_version)
}

#[derive(Deserialize)]
struct GitHubRelease {
    tag_name: String,
    #[serde(default)]
    html_url: Option<String>,
}

/// Parses the `releases/latest` payload. Invalid JSON, rate-limit responses,
/// and invalid tag names are ignored silently.
pub fn parse_latest_release(data: &[u8]) -> Option<Release> {
    if data.len() > MAX_RESPONSE_BYTES {
        return None;
    }
    let response: GitHubRelease = serde_json::from_slice(data).ok()?;
    let tag = response.tag_name.trim();
    if tag.is_empty() || Version::parse(tag).is_none() {
        return None;
    }
    let url = match response.html_url {
        Some(url) if is_trusted_release_url(&url) => url,
        _ => release_page_url(tag),
    };
    Some(Release {
        tag: tag.to_string(),
        url,
    })
}

fn is_trusted_release_url(url: &str) -> bool {
    url.starts_with(RELEASE_URL_PREFIX)
}

fn release_page_url(tag: &str) -> String {
    format!("{RELEASE_URL_PREFIX}tag/{tag}")
}

/// A check is due when there is no previous check or the last one is at least
/// one day old. A clock that moved backwards never triggers a check loop.
pub fn should_check(last_checked: Option<u64>, now: u64) -> bool {
    last_checked.is_none_or(|last| now >= last.saturating_add(CHECK_INTERVAL_SECS))
}

/// Builds the state shown in Settings from the cached check result.
pub fn cached_state(config: &CheckConfig) -> UpdateState {
    let development = is_development_build(config);
    build_state(
        config,
        &load_cache(&config.cache_file),
        development,
        &InstallEnvironment::detect(),
    )
}

/// Runs one throttled check and, when `auto_update` is on, installs the newest
/// release. This performs network and disk I/O and must run on a worker thread.
///
/// `notify` receives the intermediate `Installing` state so the open Settings
/// window can show progress; the final state is also returned.
/// Check failures stay silent and keep the previous cached state. Install
/// failures never touch the current executable.
pub fn run_check(config: &CheckConfig, notify: impl Fn(UpdateState)) -> UpdateState {
    let development = is_development_build(config);
    let environment = InstallEnvironment::detect();
    let mut cache = load_cache(&config.cache_file);
    let now = unix_now();

    // Automatic installs need to learn about releases even when the passive
    // check is disabled.
    if !development
        && (config.automatic || config.auto_update)
        && should_check(cache.last_checked, now)
    {
        if let Some(release) = fetch_latest_release() {
            cache.latest = Some(CachedRelease::from(&release));
        }
        // Record the attempt even when it failed, so an offline launch does not
        // retry the request every time the application starts.
        cache.last_checked = Some(now);
        save_cache(&config.cache_file, &cache);
    }

    let mut state = build_state(config, &cache, development, &environment);

    if config.auto_update
        && state.support == UpdateSupport::Supported
        && let (Some(info), Some(latest)) = (state.available.clone(), cache.latest.clone())
    {
        notify(UpdateState {
            install: InstallState::Installing {
                version: info.version.clone(),
            },
            ..state.clone()
        });
        let work_directory = config
            .cache_file
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default();
        match install_release(&latest.tag, &work_directory, &environment) {
            Ok(()) => {
                // Remember the pending version so a later check in the same
                // session, or About after a relaunch, still reports it.
                cache.pending = Some(info.version.clone());
                save_cache(&config.cache_file, &cache);
                state.install = InstallState::Installed {
                    version: info.version,
                };
                state.available = None;
            }
            Err(reason) => {
                warn!(?reason, version = %info.version, "the automatic update failed");
                state.install = InstallState::Failed {
                    version: info.version,
                    reason,
                };
            }
        }
        notify(state.clone());
    }

    state
}

/// Re-applies the current skip preference to a state that arrived from a worker
/// while the user was changing settings.
pub fn apply_skipped(mut state: UpdateState, skipped: Option<&str>) -> UpdateState {
    if state
        .available
        .as_ref()
        .is_some_and(|info| skipped == Some(info.version.as_str()))
    {
        state.available = None;
    }
    state.skipped_version = skipped.map(str::to_string);
    state
}

fn build_state(
    config: &CheckConfig,
    cache: &UpdateCache,
    development: bool,
    environment: &InstallEnvironment,
) -> UpdateState {
    let latest_version = cache
        .latest
        .as_ref()
        .and_then(|cached| Version::parse(&cached.tag))
        .map(|version| version.to_string());
    // A pending version was written to disk by an earlier run and is already
    // newer than the one running; there is nothing left to install unless a
    // newer release has appeared since.
    let pending = cache
        .pending
        .as_ref()
        .filter(|version| version.as_str() != config.current_version)
        .cloned();
    let pending_is_newest = match (&pending, &latest_version) {
        (Some(pending), Some(latest)) => latest == pending,
        (Some(_), None) => true,
        (None, _) => false,
    };
    let mut available = if pending_is_newest {
        None
    } else {
        cache.latest.as_ref().and_then(|cached| {
            check_for_update(
                &config.current_version,
                &Release {
                    tag: cached.tag.clone(),
                    url: cached.url.clone(),
                },
            )
        })
    };
    if development {
        available = None;
    }
    if available
        .as_ref()
        .is_some_and(|info| config.skipped_version.as_deref() == Some(info.version.as_str()))
    {
        available = None;
    }

    UpdateState {
        current_version: config.current_version.clone(),
        available,
        latest_version,
        skipped_version: config.skipped_version.clone(),
        last_checked: cache.last_checked,
        development,
        support: environment.support(development),
        install: pending.map_or(InstallState::Idle, |version| InstallState::Installed {
            version,
        }),
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
struct UpdateCache {
    #[serde(default)]
    last_checked: Option<u64>,
    #[serde(default)]
    latest: Option<CachedRelease>,
    /// Version that was installed to disk and has not started yet.
    #[serde(default)]
    pending: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct CachedRelease {
    tag: String,
    url: String,
}

impl From<&Release> for CachedRelease {
    fn from(release: &Release) -> Self {
        Self {
            tag: release.tag.clone(),
            url: release.url.clone(),
        }
    }
}

fn load_cache(path: &Path) -> UpdateCache {
    let data = match fs::read(path) {
        Ok(data) => data,
        Err(_) => return UpdateCache::default(),
    };
    serde_json::from_slice(&data).unwrap_or_default()
}

fn save_cache(path: &Path, cache: &UpdateCache) {
    let data = match serde_json::to_vec(cache) {
        Ok(data) => data,
        Err(error) => {
            debug!(%error, "could not serialize the update cache");
            return;
        }
    };
    if let Some(parent) = path.parent()
        && let Err(error) = crate::paths::create_private_dir(parent)
    {
        debug!(%error, "could not create the update cache directory");
        return;
    }
    let temporary = path.with_extension("json.tmp");
    if let Err(error) = crate::paths::write_private_file(&temporary, &data) {
        debug!(%error, "could not write the update cache");
        return;
    }
    if let Err(error) = fs::rename(&temporary, path) {
        debug!(%error, "could not replace the update cache");
    }
}

fn fetch_latest_release() -> Option<Release> {
    let data = fetch_with_curl().or_else(fetch_with_wget)?;
    if data.is_empty() {
        return None;
    }
    parse_latest_release(&data)
}

/// Uses the desktop's `curl`, which keeps the Rust dependency graph unchanged
/// and uses the system TLS trust store. A missing binary falls through to wget.
fn fetch_with_curl() -> Option<Vec<u8>> {
    let mut command = Command::new("curl");
    command
        .args([
            "--silent",
            "--fail",
            "--location",
            "--max-time",
            REQUEST_TIMEOUT_SECONDS,
            "--connect-timeout",
            CONNECT_TIMEOUT_SECONDS,
            "--proto",
            "=https",
            "--user-agent",
            USER_AGENT,
            "--header",
            "Accept: application/vnd.github+json",
            "--header",
            "X-GitHub-Api-Version: 2022-11-28",
            LATEST_RELEASE_URL,
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    crate::platform::no_console_window(&mut command);
    let output = command.output().ok()?;
    if !output.status.success() {
        debug!(
            status = ?output.status.code(),
            "the update check request failed"
        );
        return None;
    }
    Some(output.stdout)
}

fn fetch_with_wget() -> Option<Vec<u8>> {
    let mut command = Command::new("wget");
    command
        .args([
            "--quiet",
            "--output-document=-",
            "--timeout=10",
            "--tries=1",
            "--user-agent",
            USER_AGENT,
            "--header",
            "Accept: application/vnd.github+json",
            LATEST_RELEASE_URL,
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    crate::platform::no_console_window(&mut command);
    let output = command.output().ok()?;
    if !output.status.success() {
        debug!(
            status = ?output.status.code(),
            "the update check request failed"
        );
        return None;
    }
    Some(output.stdout)
}

/// Everything one automatic install needs. Asset names derive from the
/// validated release tag instead of the API asset list, so a cached release can
/// still be installed while the daily check is throttled.
#[derive(Clone, Debug, PartialEq, Eq)]
struct InstallPlan {
    target: UpdateTarget,
    asset_name: String,
    asset_url: String,
    checksums_url: String,
    signature_url: String,
}

/// Returns the architecture only when it has a published binary tarball.
fn binary_architecture(architecture: &str) -> Option<&str> {
    BINARY_ARCHITECTURES
        .contains(&architecture)
        .then_some(architecture)
}

fn binary_asset_suffix(architecture: &str) -> Option<String> {
    let architecture = binary_architecture(architecture)?;
    #[cfg(unix)]
    {
        Some(format!("-{architecture}-linux.tar.gz"))
    }
    #[cfg(target_os = "windows")]
    {
        Some(format!("-{architecture}-windows.zip"))
    }
}

fn plan_install(
    tag: &str,
    environment: &InstallEnvironment,
) -> Result<InstallPlan, InstallFailure> {
    let tag = tag.trim();
    if !valid_release_tag(tag) {
        return Err(InstallFailure::NoAsset);
    }
    let target = environment.target().ok_or(InstallFailure::NoAsset)?;
    let asset_name = match &target {
        UpdateTarget::AppImage { .. } => {
            if environment.architecture != APPIMAGE_ARCH {
                return Err(InstallFailure::NoAsset);
            }
            format!("oxidezap-{tag}{APPIMAGE_ASSET_SUFFIX}")
        }
        UpdateTarget::Binary { .. } => {
            let suffix =
                binary_asset_suffix(&environment.architecture).ok_or(InstallFailure::NoAsset)?;
            format!("oxidezap-{tag}{suffix}")
        }
    };
    Ok(InstallPlan {
        asset_url: format!("{RELEASE_DOWNLOAD_PREFIX}{tag}/{asset_name}"),
        checksums_url: format!("{RELEASE_DOWNLOAD_PREFIX}{tag}/{CHECKSUMS_ASSET}"),
        signature_url: format!("{RELEASE_DOWNLOAD_PREFIX}{tag}/{CHECKSUMS_SIGNATURE_ASSET}"),
        target,
        asset_name,
    })
}

/// A release tag becomes a URL path segment and a file name, so it is limited
/// to the characters a semver tag can contain. `Version::parse` additionally
/// rejects everything that is not a strict `v?major.minor.patch` tag.
fn valid_release_tag(tag: &str) -> bool {
    !tag.is_empty()
        && tag.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '+')
        })
        && Version::parse(tag).is_some()
}

/// Downloads, verifies, and installs the release. Nothing on disk is touched
/// before the signature and checksum match, and the old executable survives
/// every failure.
fn install_release(
    tag: &str,
    cache_directory: &Path,
    environment: &InstallEnvironment,
) -> Result<(), InstallFailure> {
    let plan = plan_install(tag, environment)?;
    let directory = plan.target.path().parent().ok_or(InstallFailure::Install)?;
    if !directory_is_writable(directory) {
        return Err(InstallFailure::WriteDenied);
    }
    let work = cache_directory.join("updates");
    crate::paths::create_private_dir(&work).map_err(|_| InstallFailure::Download)?;
    let result = run_install(&plan, &work, environment);
    // The archive, the checksum list and its signature are single-use.
    let _ = fs::remove_file(work.join(&plan.asset_name));
    let _ = fs::remove_file(work.join(CHECKSUMS_ASSET));
    let _ = fs::remove_file(work.join(CHECKSUMS_SIGNATURE_ASSET));
    result
}

fn run_install(
    plan: &InstallPlan,
    work: &Path,
    environment: &InstallEnvironment,
) -> Result<(), InstallFailure> {
    let checksums_path = work.join(CHECKSUMS_ASSET);
    let signature_path = work.join(CHECKSUMS_SIGNATURE_ASSET);
    download(&plan.checksums_url, &checksums_path)?;
    download_signature(&plan.signature_url, &signature_path)?;
    let data = fs::read(&checksums_path).map_err(|_| InstallFailure::Download)?;
    if data.len() > MAX_RESPONSE_BYTES {
        return Err(InstallFailure::NoAsset);
    }
    let signature = fs::read(&signature_path).map_err(|_| InstallFailure::Signature)?;
    verify_checksums_signature(&data, &signature)?;
    let checksums = parse_checksums(&data);
    let expected =
        expected_checksum(&checksums, &plan.asset_name).ok_or(InstallFailure::NoAsset)?;
    let asset_path = work.join(&plan.asset_name);
    download(&plan.asset_url, &asset_path)?;
    let actual = file_sha256(&asset_path).ok_or(InstallFailure::Download)?;
    if !actual.eq_ignore_ascii_case(expected) {
        warn!(
            expected = %expected,
            actual = %actual,
            asset = %plan.asset_name,
            "the update checksum did not match; the download was discarded"
        );
        return Err(InstallFailure::Checksum);
    }
    match &plan.target {
        UpdateTarget::AppImage { path } => copy_file_to_executable(path, &asset_path),
        UpdateTarget::Binary { path } => {
            let suffix =
                binary_asset_suffix(&environment.architecture).ok_or(InstallFailure::NoAsset)?;
            let stem = plan
                .asset_name
                .strip_suffix(&suffix)
                .ok_or(InstallFailure::NoAsset)?;
            extract_binary_to_executable(&asset_path, stem, path)
        }
    }
}

/// Verifies the downloaded `SHA256SUMS` bytes against the pinned release
/// minisign public key. Missing, oversized, malformed or invalid signatures
/// fail closed before any checksum is trusted.
fn verify_checksums_signature(data: &[u8], signature: &[u8]) -> Result<(), InstallFailure> {
    verify_minisign_signature(data, signature, MINISIGN_PUBLIC_KEY)
}

fn verify_minisign_signature(
    data: &[u8],
    signature: &[u8],
    public_key_base64: &str,
) -> Result<(), InstallFailure> {
    if signature.is_empty() || signature.len() > MAX_RESPONSE_BYTES {
        return Err(InstallFailure::Signature);
    }
    let signature = std::str::from_utf8(signature).map_err(|_| InstallFailure::Signature)?;
    let signature =
        minisign_verify::Signature::decode(signature).map_err(|_| InstallFailure::Signature)?;
    let public_key = minisign_verify::PublicKey::from_base64(public_key_base64)
        .map_err(|_| InstallFailure::Signature)?;
    public_key
        .verify(data, &signature, false)
        .map_err(|_| InstallFailure::Signature)
}

/// Parses the GNU `sha256sum` listing published with every release. Malformed
/// lines are ignored; a missing entry aborts the install.
pub fn parse_checksums(data: &[u8]) -> Vec<(String, String)> {
    let Ok(text) = std::str::from_utf8(data) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            let line = line.trim_end_matches('\r');
            let (hash, rest) = line.split_once(' ')?;
            if hash.len() != 64 || !hash.chars().all(|character| character.is_ascii_hexdigit()) {
                return None;
            }
            let name = rest.strip_prefix(' ').unwrap_or(rest);
            let name = name.strip_prefix('*').unwrap_or(name).trim();
            if name.is_empty() || name.contains('/') {
                return None;
            }
            Some((hash.to_ascii_lowercase(), name.to_string()))
        })
        .collect()
}

fn expected_checksum<'a>(checksums: &'a [(String, String)], name: &str) -> Option<&'a str> {
    checksums
        .iter()
        .find(|(_, entry)| entry == name)
        .map(|(hash, _)| hash.as_str())
}

fn file_sha256(path: &Path) -> Option<String> {
    let mut file = fs::File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).ok()?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Some(
        hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
    )
}

/// Copies a bounded stream into an arbitrary writer. Returns InvalidData as
/// soon as the limit is crossed so callers can abort the producer.
fn copy_bounded(
    reader: &mut impl Read,
    writer: &mut impl Write,
    limit: u64,
) -> std::io::Result<u64> {
    let mut total = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        total = total.saturating_add(read as u64);
        if total > limit {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "download exceeds the size limit",
            ));
        }
        writer.write_all(&buffer[..read])?;
    }
    Ok(total)
}

/// Creates a fresh exclusive temporary executable beside destination, runs
/// write into it, fsyncs, and atomically renames it over the target. A
/// pre-existing symlink or partial file is never followed or overwritten.
#[cfg(unix)]
fn with_temp_executable(
    destination: &Path,
    write: impl FnOnce(&mut fs::File) -> Result<(), InstallFailure>,
) -> Result<(), InstallFailure> {
    let directory = destination.parent().ok_or(InstallFailure::Install)?;
    let temporary = directory.join(format!(".oxidezap-update-{}", Uuid::new_v4()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true).mode(0o755);
    options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    let mut file = options
        .open(&temporary)
        .map_err(|_| InstallFailure::Install)?;
    let result = write(&mut file)
        .and_then(|()| {
            file.set_permissions(fs::Permissions::from_mode(0o755))
                .map_err(|_| InstallFailure::Install)?;
            file.sync_all().map_err(|_| InstallFailure::Install)
        })
        .and_then(|()| {
            drop(file);
            fs::rename(&temporary, destination).map_err(|_| InstallFailure::Install)
        });
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

/// Windows cannot overwrite a running executable in place. The old file is
/// moved aside, the new executable is renamed into position, and the old
/// file is removed once the running process exits (or on the next update).
#[cfg(target_os = "windows")]
fn with_temp_executable(
    destination: &Path,
    write: impl FnOnce(&mut fs::File) -> Result<(), InstallFailure>,
) -> Result<(), InstallFailure> {
    let directory = destination.parent().ok_or(InstallFailure::Install)?;
    let temporary = directory.join(format!(".oxidezap-update-{}.exe", Uuid::new_v4()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    let mut file = options
        .open(&temporary)
        .map_err(|_| InstallFailure::Install)?;
    let write_result = write(&mut file).and_then(|()| {
        file.sync_all().map_err(|_| InstallFailure::Install)?;
        drop(file);
        Ok(())
    });
    if let Err(error) = write_result {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    let backup = directory.join(format!(".oxidezap-old-{}.exe", Uuid::new_v4()));
    let moved_old = if destination.exists() {
        fs::rename(destination, &backup).map_err(|_| InstallFailure::Install)
    } else {
        Ok(())
    };
    if moved_old.is_err() {
        let _ = fs::remove_file(&temporary);
        return moved_old;
    }
    match fs::rename(&temporary, destination) {
        Ok(()) => {
            let _ = fs::remove_file(&backup);
            remove_stale_update_backups(directory);
            Ok(())
        }
        Err(_) => {
            let _ = fs::rename(&backup, destination);
            let _ = fs::remove_file(&temporary);
            Err(InstallFailure::Install)
        }
    }
}

#[cfg(all(test, unix))]
fn write_executable(destination: &Path, bytes: &[u8]) -> Result<(), InstallFailure> {
    with_temp_executable(destination, |file| {
        file.write_all(bytes).map_err(|_| InstallFailure::Install)
    })
}

fn copy_file_to_executable(destination: &Path, source: &Path) -> Result<(), InstallFailure> {
    let mut input = fs::File::open(source).map_err(|_| InstallFailure::Download)?;
    with_temp_executable(destination, |output| {
        copy_bounded(&mut input, output, MAX_ASSET_BYTES)
            .map(|_| ())
            .map_err(|_| InstallFailure::Download)
    })
}

/// Streams the exact named tarball member straight into the replacement
/// executable, so the archive or binary is never held in memory. The stream
/// must start with the ELF magic and stay under the asset size limit.
#[cfg(unix)]
fn extract_binary_to_executable(
    archive: &Path,
    stem: &str,
    destination: &Path,
) -> Result<(), InstallFailure> {
    let member = format!("{stem}/oxidezap");
    let mut child = Command::new("tar")
        .arg("-xzOf")
        .arg(archive)
        .arg(&member)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| InstallFailure::Extract)?;
    let stdout = child.stdout.take().ok_or(InstallFailure::Extract)?;
    let mut reader = std::io::BufReader::new(stdout);
    let result = with_temp_executable(destination, |output| {
        let mut magic = [0u8; 4];
        reader
            .read_exact(&mut magic)
            .map_err(|_| InstallFailure::Extract)?;
        if magic != [0x7f, b'E', b'L', b'F'] {
            return Err(InstallFailure::Extract);
        }
        output
            .write_all(&magic)
            .map_err(|_| InstallFailure::Extract)?;
        copy_bounded(&mut reader, output, MAX_ASSET_BYTES.saturating_sub(4))
            .map(|_| ())
            .map_err(|_| InstallFailure::Extract)
    });
    if result.is_err() {
        let _ = child.kill();
    }
    let status = child.wait().map_err(|_| InstallFailure::Extract)?;
    result?;
    if !status.success() {
        return Err(InstallFailure::Extract);
    }
    Ok(())
}

/// Zip archives created by some Windows tools store entry names with
/// backslashes; normalize them to the forward slashes of the zip spec.
#[cfg(any(target_os = "windows", test))]
fn normalize_zip_entry_name(name: &str) -> String {
    name.replace('\\', "/").trim_start_matches("./").to_string()
}

/// Temporary names used while replacing a running Windows executable.
#[cfg(any(target_os = "windows", test))]
fn is_stale_update_backup(name: &str) -> bool {
    name.starts_with(".oxidezap-old-")
        && name.ends_with(".exe")
        && !name.contains('/')
        && !name.contains('\\')
}

/// Removes leftover `.oxidezap-old-*.exe` backups in `directory`. A backup
/// that is still the running executable cannot be removed yet.
#[cfg(any(target_os = "windows", test))]
fn remove_stale_update_backups(directory: &Path) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if is_stale_update_backup(name) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Cleans up old executable backups left by previous updates. Called once at
/// startup on Windows.
#[cfg(target_os = "windows")]
pub fn cleanup_stale_update_backups() {
    if let Ok(executable) = std::env::current_exe()
        && let Some(directory) = executable.parent()
    {
        remove_stale_update_backups(directory);
    }
}

/// Extracts `<stem>/oxidezap.exe` from the release zip into the replacement
/// executable. The member is bounded and must carry the PE `MZ` magic.
#[cfg(target_os = "windows")]
fn extract_binary_to_executable(
    archive: &Path,
    stem: &str,
    destination: &Path,
) -> Result<(), InstallFailure> {
    let file = fs::File::open(archive).map_err(|_| InstallFailure::Extract)?;
    let mut archive = zip::ZipArchive::new(file).map_err(|_| InstallFailure::Extract)?;
    let member = format!("{stem}/oxidezap.exe");
    let entry_name = archive
        .file_names()
        .filter_map(|name| name.ok())
        .find(|name| normalize_zip_entry_name(name).eq_ignore_ascii_case(&member))
        .map(|name| name.into_owned())
        .ok_or(InstallFailure::Extract)?;
    let mut entry = archive
        .by_name(&entry_name)
        .map_err(|_| InstallFailure::Extract)?;
    if entry.size() > MAX_ASSET_BYTES {
        return Err(InstallFailure::Extract);
    }
    with_temp_executable(destination, |output| {
        let mut magic = [0u8; 2];
        entry
            .read_exact(&mut magic)
            .map_err(|_| InstallFailure::Extract)?;
        if magic != *b"MZ" {
            return Err(InstallFailure::Extract);
        }
        output
            .write_all(&magic)
            .map_err(|_| InstallFailure::Extract)?;
        copy_bounded(&mut entry, output, MAX_ASSET_BYTES.saturating_sub(2))
            .map(|_| ())
            .map_err(|_| InstallFailure::Extract)
    })
}

fn directory_is_writable(directory: &Path) -> bool {
    let probe = directory.join(format!(".oxidezap-write-test-{}", std::process::id()));
    match fs::File::create(&probe) {
        Ok(file) => {
            drop(file);
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// Downloads one release file over HTTPS with the desktop's `curl`, falling
/// back to `wget`. Neither is allowed to redirect to plain HTTP.
fn download(url: &str, destination: &Path) -> Result<(), InstallFailure> {
    download_capped(url, destination, MAX_ASSET_BYTES, InstallFailure::Download)
}

/// Downloads the detached `SHA256SUMS.minisig`. The file on disk is capped at
/// `MAX_RESPONSE_BYTES`; a failed transfer stays a download error, while an
/// empty or oversized body is rejected as an invalid signature.
fn download_signature(url: &str, destination: &Path) -> Result<(), InstallFailure> {
    download_capped(
        url,
        destination,
        MAX_RESPONSE_BYTES as u64,
        InstallFailure::Signature,
    )
}

fn download_capped(
    url: &str,
    destination: &Path,
    max_bytes: u64,
    size_failure: InstallFailure,
) -> Result<(), InstallFailure> {
    let directory = destination.parent().ok_or(InstallFailure::Download)?;
    crate::paths::create_private_dir(directory).map_err(|_| InstallFailure::Download)?;
    let mut partial = destination.as_os_str().to_owned();
    partial.push(".part");
    let partial = PathBuf::from(partial);
    let _ = fs::remove_file(&partial);
    if curl_to(url, &partial)
        .or_else(|| wget_to(url, &partial))
        .is_none()
    {
        let _ = fs::remove_file(&partial);
        return Err(InstallFailure::Download);
    }
    let size = fs::metadata(&partial)
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    if size == 0 || size > max_bytes {
        let _ = fs::remove_file(&partial);
        return Err(size_failure);
    }
    fs::rename(&partial, destination).map_err(|_| InstallFailure::Download)
}

fn curl_to(url: &str, destination: &Path) -> Option<()> {
    let mut command = Command::new("curl");
    command
        .args([
            "--silent",
            "--fail",
            "--location",
            "--max-time",
            DOWNLOAD_TIMEOUT_SECONDS,
            "--connect-timeout",
            CONNECT_TIMEOUT_SECONDS,
            "--proto",
            "=https",
            "--user-agent",
            USER_AGENT,
            "--max-filesize",
        ])
        .arg(MAX_ASSET_BYTES.to_string())
        .arg("--output")
        .arg(destination)
        .arg(url)
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    crate::platform::no_console_window(&mut command);
    let output = command.output().ok()?;
    if !output.status.success() {
        debug!(
            status = ?output.status.code(),
            "the update download failed"
        );
        return None;
    }
    Some(())
}

/// Arguments for the wget fallback. Only HTTPS URLs are accepted and the body
/// is streamed through stdout so Rust can enforce the size cap; the explicit
/// redirect/timeout/HTTPS flags mirror the curl invocation as closely as GNU
/// wget allows.
fn wget_download_args(url: &str) -> Option<Vec<String>> {
    if !url.starts_with("https://") {
        return None;
    }
    Some(vec![
        "--quiet".to_string(),
        "--output-document=-".to_string(),
        "--timeout=10".to_string(),
        "--tries=1".to_string(),
        "--max-redirect=5".to_string(),
        "--https-only".to_string(),
        "--user-agent".to_string(),
        USER_AGENT.to_string(),
        url.to_string(),
    ])
}

fn wget_to(url: &str, destination: &Path) -> Option<()> {
    let args = wget_download_args(url)?;
    let mut command = Command::new("wget");
    command
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    crate::platform::no_console_window(&mut command);
    let mut child = command.spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let copied = (|| -> Option<()> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            options.mode(0o600);
        }
        let mut file = options.open(destination).ok()?;
        let total = copy_bounded(&mut stdout, &mut file, MAX_ASSET_BYTES).ok()?;
        (total > 0).then_some(())
    })();
    if copied.is_none() {
        let _ = child.kill();
        let _ = child.wait();
        let _ = fs::remove_file(destination);
        return None;
    }
    let status = child.wait().ok()?;
    if !status.success() {
        debug!(status = ?status.code(), "the update download failed");
        let _ = fs::remove_file(destination);
        return None;
    }
    Some(())
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_700_000_000;

    fn release(tag: &str) -> Release {
        Release {
            tag: tag.to_string(),
            url: "https://github.com/artur282/oxidezap/releases/tag/test".to_string(),
        }
    }

    fn config(
        current: &str,
        automatic: bool,
        skipped: Option<&str>,
        cache_file: PathBuf,
    ) -> CheckConfig {
        CheckConfig::new(
            current,
            automatic,
            false,
            skipped.map(str::to_string),
            cache_file,
        )
    }

    /// A controlled installation probe: a binary inside a home directory, no
    /// AppImage, no Flatpak, x86_64.
    fn environment() -> InstallEnvironment {
        InstallEnvironment {
            appimage: None,
            flatpak: false,
            executable: Some(PathBuf::from("/home/test/.local/bin/oxidezap")),
            architecture: "x86_64".to_string(),
        }
    }

    #[test]
    fn versions_compare_in_numeric_order() {
        let version = |tag: &str| Version::parse(tag).unwrap();
        assert!(version("1.0.0") > version("0.9.9"));
        assert!(version("0.10.0") > version("0.9.0"));
        assert!(version("1.2.10") > version("1.2.9"));
        assert_eq!(version("v1.2.3"), version("1.2.3"));
        assert_eq!(version("1.2.3+build.7"), version("1.2.3"));
    }

    #[test]
    fn prereleases_sort_before_the_final_release() {
        let version = |tag: &str| Version::parse(tag).unwrap();
        assert!(version("1.0.0-alpha") < version("1.0.0"));
        assert!(version("1.0.0-alpha") < version("1.0.0-alpha.1"));
        assert!(version("1.0.0-alpha.1") < version("1.0.0-alpha.beta"));
        assert!(version("1.0.0-alpha.beta") < version("1.0.0-beta"));
        assert!(version("1.0.0-beta") < version("1.0.0-beta.2"));
        assert!(version("1.0.0-beta.2") < version("1.0.0-beta.11"));
        assert!(version("1.0.0-beta.11") < version("1.0.0-rc.1"));
        assert!(version("1.0.0-rc.1") < version("1.0.0"));
        assert!(version("1.0.0-1") < version("1.0.0-alpha"));
        assert!(version("1.0.0-rc.2") < version("1.0.0-rc.10"));
    }

    #[test]
    fn invalid_versions_are_rejected() {
        for value in [
            "",
            "v",
            "1",
            "1.2",
            "1.2.3.4",
            "1.2.x",
            "1.2.3-",
            "1.2.3-01",
            "1.2.3+",
            "01.2.3",
            "1.2.3-rc..1",
            "1.2.3-rc_1",
        ] {
            assert!(Version::parse(value).is_none(), "{value}");
        }
    }

    #[test]
    fn newer_release_produces_update_info() {
        let info = check_for_update("0.1.0", &release("v0.2.0")).expect("an update");
        assert_eq!(info.version, "0.2.0");
        assert_eq!(
            info.url,
            "https://github.com/artur282/oxidezap/releases/tag/test"
        );
    }

    #[test]
    fn same_or_older_release_is_not_an_update() {
        assert!(check_for_update("0.2.0", &release("v0.2.0")).is_none());
        assert!(check_for_update("0.2.0", &release("v0.1.9")).is_none());
        assert!(check_for_update("0.2.0", &release("not-a-version")).is_none());
    }

    #[test]
    fn development_versions_are_detected() {
        assert!(is_development_version("0.1.0-dev"));
        assert!(is_development_version("0.1.0-rc.1"));
        assert!(is_development_version("0.1.0+local"));
        assert!(!is_development_version("0.1.0"));
    }

    #[test]
    fn github_payload_is_parsed() {
        let data = br#"{"tag_name":"v0.2.0","html_url":"https://github.com/artur282/oxidezap/releases/tag/v0.2.0"}"#;
        let release = parse_latest_release(data).expect("a release");
        assert_eq!(release.tag, "v0.2.0");
        assert_eq!(
            release.url,
            "https://github.com/artur282/oxidezap/releases/tag/v0.2.0"
        );
    }

    #[test]
    fn untrusted_release_urls_fall_back_to_github() {
        let data = br#"{"tag_name":"v0.2.0","html_url":"https://evil.example/release"}"#;
        let release = parse_latest_release(data).expect("a release");
        assert_eq!(
            release.url,
            "https://github.com/artur282/oxidezap/releases/tag/v0.2.0"
        );
    }

    #[test]
    fn malformed_responses_are_ignored() {
        assert!(parse_latest_release(b"{}").is_none());
        assert!(parse_latest_release(b"not json").is_none());
        assert!(parse_latest_release(br#"{"message":"API rate limit exceeded"}"#).is_none());
        assert!(parse_latest_release(br#"{"tag_name":"","html_url":null}"#).is_none());
        assert!(parse_latest_release(br#"{"tag_name":"latest","html_url":null}"#).is_none());
    }

    #[test]
    fn checks_are_throttled_to_once_a_day() {
        assert!(should_check(None, NOW));
        assert!(!should_check(Some(NOW - 60), NOW));
        assert!(!should_check(Some(NOW - CHECK_INTERVAL_SECS + 1), NOW));
        assert!(should_check(Some(NOW - CHECK_INTERVAL_SECS), NOW));
        assert!(!should_check(Some(NOW + 60), NOW));
    }

    #[test]
    fn cache_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("update-check.json");
        let cache = UpdateCache {
            last_checked: Some(NOW),
            latest: Some(CachedRelease {
                tag: "v0.2.0".into(),
                url: "https://example.test".into(),
            }),
            pending: None,
        };
        save_cache(&path, &cache);
        assert_eq!(load_cache(&path), cache);

        std::fs::write(&path, b"not json").unwrap();
        assert_eq!(load_cache(&path), UpdateCache::default());
    }

    #[test]
    fn cached_state_reports_an_available_update() {
        let cache = UpdateCache {
            last_checked: Some(NOW),
            latest: Some(CachedRelease {
                tag: "v0.2.0".into(),
                url: "https://example.test".into(),
            }),
            pending: None,
        };
        let state = build_state(
            &config("0.1.0", true, None, PathBuf::new()),
            &cache,
            false,
            &environment(),
        );
        assert_eq!(state.available.expect("update").version, "0.2.0");
        assert_eq!(state.latest_version.as_deref(), Some("0.2.0"));
        assert_eq!(state.last_checked, Some(NOW));
    }

    #[test]
    fn cached_state_hides_the_skipped_version() {
        let cache = UpdateCache {
            last_checked: Some(NOW),
            latest: Some(CachedRelease {
                tag: "v0.2.0".into(),
                url: "https://example.test".into(),
            }),
            pending: None,
        };
        let state = build_state(
            &config("0.1.0", true, Some("0.2.0"), PathBuf::new()),
            &cache,
            false,
            &environment(),
        );
        assert!(state.available.is_none());
        assert_eq!(state.skipped_version.as_deref(), Some("0.2.0"));
    }

    #[test]
    fn a_newer_release_is_shown_after_the_skipped_one() {
        let cache = UpdateCache {
            last_checked: Some(NOW),
            latest: Some(CachedRelease {
                tag: "v0.3.0".into(),
                url: "https://example.test".into(),
            }),
            pending: None,
        };
        let state = build_state(
            &config("0.1.0", true, Some("0.2.0"), PathBuf::new()),
            &cache,
            false,
            &environment(),
        );
        assert_eq!(state.available.expect("update").version, "0.3.0");
    }

    #[test]
    fn development_builds_do_not_report_an_update() {
        let cache = UpdateCache {
            last_checked: Some(NOW),
            latest: Some(CachedRelease {
                tag: "v0.2.0".into(),
                url: "https://example.test".into(),
            }),
            pending: None,
        };
        let state = build_state(
            &config("0.1.0", true, None, PathBuf::new()),
            &cache,
            true,
            &environment(),
        );
        assert!(state.development);
        assert!(state.available.is_none());
    }

    #[test]
    fn applying_a_skip_removes_the_in_flight_update() {
        let state = UpdateState {
            current_version: "0.1.0".into(),
            available: Some(UpdateInfo {
                version: "0.2.0".into(),
                url: "https://example.test".into(),
            }),
            latest_version: Some("0.2.0".into()),
            skipped_version: None,
            last_checked: Some(NOW),
            development: false,
            support: UpdateSupport::Supported,
            install: InstallState::Idle,
        };
        let state = apply_skipped(state, Some("0.2.0"));
        assert!(state.available.is_none());
        assert_eq!(state.skipped_version.as_deref(), Some("0.2.0"));
    }

    #[test]
    fn installation_support_is_detected() {
        assert_eq!(environment().support(false), UpdateSupport::Supported);
        assert_eq!(environment().support(true), UpdateSupport::DevelopmentBuild);

        let flatpak = InstallEnvironment {
            flatpak: true,
            ..environment()
        };
        assert_eq!(flatpak.support(false), UpdateSupport::Flatpak);

        let other_arch = InstallEnvironment {
            architecture: "riscv64".to_string(),
            ..environment()
        };
        assert_eq!(
            other_arch.support(false),
            UpdateSupport::UnsupportedPlatform
        );

        let appimage = InstallEnvironment {
            appimage: Some(PathBuf::from("/home/test/OxideZap.AppImage")),
            executable: None,
            ..environment()
        };
        assert_eq!(appimage.support(false), UpdateSupport::Supported);
        assert!(matches!(
            appimage.target(),
            Some(UpdateTarget::AppImage { .. })
        ));
        assert!(matches!(
            environment().target(),
            Some(UpdateTarget::Binary { .. })
        ));
    }

    #[test]
    fn release_assets_follow_the_validated_tag() {
        let appimage = InstallEnvironment {
            appimage: Some(PathBuf::from("/home/test/OxideZap.AppImage")),
            ..environment()
        };
        let plan = plan_install("v0.2.0", &appimage).expect("a plan");
        assert_eq!(plan.asset_name, "oxidezap-v0.2.0-x86_64.AppImage");
        assert_eq!(
            plan.asset_url,
            "https://github.com/artur282/oxidezap/releases/download/v0.2.0/oxidezap-v0.2.0-x86_64.AppImage"
        );
        assert_eq!(
            plan.checksums_url,
            "https://github.com/artur282/oxidezap/releases/download/v0.2.0/SHA256SUMS"
        );
        assert_eq!(
            plan.signature_url,
            "https://github.com/artur282/oxidezap/releases/download/v0.2.0/SHA256SUMS.minisig"
        );
        assert!(matches!(plan.target, UpdateTarget::AppImage { .. }));

        let binary = plan_install("v0.2.0", &environment()).expect("a plan");
        assert_eq!(binary.asset_name, "oxidezap-v0.2.0-x86_64-linux.tar.gz");
        assert_eq!(
            binary.asset_url,
            "https://github.com/artur282/oxidezap/releases/download/v0.2.0/oxidezap-v0.2.0-x86_64-linux.tar.gz"
        );
        assert!(matches!(binary.target, UpdateTarget::Binary { .. }));
    }

    #[test]
    fn aarch64_binary_installs_are_supported_and_plan_the_aarch64_tarball() {
        let environment = InstallEnvironment {
            architecture: "aarch64".to_string(),
            ..environment()
        };
        assert_eq!(environment.support(false), UpdateSupport::Supported);
        let plan = plan_install("v0.2.0", &environment).expect("a plan");
        assert_eq!(plan.asset_name, "oxidezap-v0.2.0-aarch64-linux.tar.gz");
        assert_eq!(
            plan.asset_url,
            "https://github.com/artur282/oxidezap/releases/download/v0.2.0/oxidezap-v0.2.0-aarch64-linux.tar.gz"
        );
        assert!(matches!(plan.target, UpdateTarget::Binary { .. }));
    }

    #[test]
    fn aarch64_appimages_are_not_supported() {
        let environment = InstallEnvironment {
            appimage: Some(PathBuf::from("/home/test/OxideZap.AppImage")),
            executable: None,
            architecture: "aarch64".to_string(),
            ..environment()
        };
        assert_eq!(
            environment.support(false),
            UpdateSupport::UnsupportedPlatform
        );
        assert_eq!(
            plan_install("v0.2.0", &environment),
            Err(InstallFailure::NoAsset)
        );
    }

    #[test]
    fn unknown_architectures_are_rejected() {
        for architecture in ["riscv64", "arm", "x86", "", "x86_64/../evil"] {
            let environment = InstallEnvironment {
                architecture: architecture.to_string(),
                ..environment()
            };
            assert_eq!(
                environment.support(false),
                UpdateSupport::UnsupportedPlatform,
                "{architecture}"
            );
            assert_eq!(
                plan_install("v0.2.0", &environment),
                Err(InstallFailure::NoAsset),
                "{architecture}"
            );
        }
    }

    #[test]
    fn unsafe_tags_never_become_a_plan() {
        for tag in [
            "../v0.2.0",
            "v0.2.0/../../evil",
            "latest",
            "",
            "v0.2.0?download=1",
            "v.2.0",
        ] {
            assert_eq!(
                plan_install(tag, &environment()),
                Err(InstallFailure::NoAsset),
                "{tag}"
            );
        }
    }

    #[test]
    fn checksums_parse_and_require_the_exact_asset() {
        let hash = "a".repeat(64);
        let other = "b".repeat(64);
        let data = format!(
            "{hash}  oxidezap-v0.2.0-x86_64-linux.tar.gz\n{other} *SHA256SUMS\nnot a line\n{hash}\n"
        );
        let entries = parse_checksums(data.as_bytes());
        assert_eq!(entries.len(), 2);
        assert_eq!(
            expected_checksum(&entries, "oxidezap-v0.2.0-x86_64-linux.tar.gz"),
            Some(hash.as_str())
        );
        assert_eq!(
            expected_checksum(&entries, "SHA256SUMS"),
            Some(other.as_str())
        );
        assert!(expected_checksum(&entries, "oxidezap-v0.2.1-x86_64-linux.tar.gz").is_none());
        assert!(parse_checksums(b"\xff\xfe").is_empty());
    }

    #[test]
    fn a_pending_install_is_reported_and_hides_the_release() {
        let cache = UpdateCache {
            last_checked: Some(NOW),
            latest: Some(CachedRelease {
                tag: "v0.2.0".into(),
                url: "https://example.test".into(),
            }),
            pending: Some("0.2.0".into()),
        };
        let state = build_state(
            &config("0.1.0", true, None, PathBuf::new()),
            &cache,
            false,
            &environment(),
        );
        assert!(state.available.is_none());
        assert_eq!(
            state.install,
            InstallState::Installed {
                version: "0.2.0".into()
            }
        );

        // Once the pending version is the running one, nothing is left to do.
        let state = build_state(
            &config("0.2.0", true, None, PathBuf::new()),
            &cache,
            false,
            &environment(),
        );
        assert_eq!(state.install, InstallState::Idle);
    }

    #[test]
    fn a_newer_release_is_offered_over_a_pending_one() {
        let cache = UpdateCache {
            last_checked: Some(NOW),
            latest: Some(CachedRelease {
                tag: "v0.3.0".into(),
                url: "https://example.test".into(),
            }),
            pending: Some("0.2.0".into()),
        };
        let state = build_state(
            &config("0.1.0", true, None, PathBuf::new()),
            &cache,
            false,
            &environment(),
        );
        assert_eq!(state.available.expect("update").version, "0.3.0");
        assert_eq!(
            state.install,
            InstallState::Installed {
                version: "0.2.0".into()
            }
        );
    }

    #[test]
    fn sha256_of_a_known_payload_matches() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("payload");
        std::fs::write(&path, b"abc").unwrap();
        assert_eq!(
            file_sha256(&path).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn the_binary_is_replaced_with_the_new_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("oxidezap");
        std::fs::write(&target, b"old").unwrap();

        write_executable(&target, b"\x7fELFnew").unwrap();

        assert_eq!(std::fs::read(&target).unwrap(), b"\x7fELFnew");
        let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries.len(), 1, "no temporary file is left behind");
    }

    #[test]
    fn the_binary_is_extracted_from_the_named_tarball_member() {
        let dir = tempfile::tempdir().unwrap();
        let stem = "oxidezap-v0.2.0-x86_64-linux";
        let root = dir.path().join(stem);
        std::fs::create_dir_all(&root).unwrap();
        let payload = b"\x7fELFseven";
        std::fs::write(root.join("oxidezap"), payload).unwrap();
        std::fs::write(root.join("install.sh"), b"#!/bin/sh\n").unwrap();
        let archive = dir.path().join(format!("{stem}.tar.gz"));
        let status = Command::new("tar")
            .arg("-czf")
            .arg(&archive)
            .arg("-C")
            .arg(dir.path())
            .arg(stem)
            .status()
            .unwrap();
        assert!(status.success());

        let destination = dir.path().join("target-oxidezap");
        std::fs::write(&destination, b"old").unwrap();
        extract_binary_to_executable(&archive, stem, &destination).unwrap();
        assert_eq!(std::fs::read(&destination).unwrap(), payload);
        let mode = std::fs::metadata(&destination)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o755);
        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert!(
            entries
                .iter()
                .all(|name| !name.to_string_lossy().starts_with(".oxidezap-update-")),
            "no temporary executable is left behind"
        );

        assert_eq!(
            extract_binary_to_executable(&archive, "oxidezap-v0.2.1-x86_64-linux", &destination)
                .unwrap_err(),
            InstallFailure::Extract
        );
        assert_eq!(std::fs::read(&destination).unwrap(), payload);
    }

    #[test]
    fn wget_fallback_is_https_only_and_streaming_is_bounded() {
        let args = wget_download_args("https://github.com/artur282/oxidezap/releases/a").unwrap();
        assert!(args.iter().any(|arg| arg == "--https-only"));
        assert!(args.iter().any(|arg| arg == "--max-redirect=5"));
        assert!(wget_download_args("http://example.com/file").is_none());
        assert!(wget_download_args("file:///etc/passwd").is_none());

        let mut input: &[u8] = b"0123456789";
        let mut output = Vec::new();
        assert_eq!(copy_bounded(&mut input, &mut output, 10).unwrap(), 10);
        assert_eq!(output, b"0123456789");

        let mut input: &[u8] = b"0123456789";
        let mut output = Vec::new();
        assert!(copy_bounded(&mut input, &mut output, 9).is_err());
        assert!(output.len() <= 9);
    }

    const TEST_MINISIGN_PUBLIC_KEY: &str =
        "RWS1kELJ18SCenartYhMHgEOR0yCtnV7gennkB4wbMRUvGsKL9xo/oW5";
    const TEST_CHECKSUMS_DATA: &[u8] = b"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855  oxidezap-v1.0.0-x86_64-linux.tar.gz\n";
    const TEST_CHECKSUMS_SIGNATURE: &str = concat!(
        "untrusted comment: signature from minisign secret key\n",
        "RUS1kELJ18SCep1fXpt4lXfB1zqcbT4GCGlDBk/Mc9aQY+Cq0OHGvnugpGnhaHXKGbzM3vfxsyhWuFzrU4PxL41Zcap9Me5g7gc=\n",
        "trusted comment: timestamp:1797619639\tfile:sample.txt\thashed\n",
        "5Xtx/D/jOr+5Ka/BON6+kJaRhsQY414eEIWIoM45yEtMDWIdws4RecEXrJ5Tvllo/d+5VEfPPYSLTxGaYFISAQ==\n"
    );

    #[test]
    fn a_valid_release_signature_verifies() {
        assert_eq!(
            verify_minisign_signature(
                TEST_CHECKSUMS_DATA,
                TEST_CHECKSUMS_SIGNATURE.as_bytes(),
                TEST_MINISIGN_PUBLIC_KEY,
            ),
            Ok(())
        );
    }

    #[test]
    fn tampered_checksums_do_not_verify() {
        let tampered = b"0000000000000000000000000000000000000000000000000000000000000000  oxidezap-v1.0.0-x86_64-linux.tar.gz\n";
        assert_eq!(
            verify_minisign_signature(
                tampered,
                TEST_CHECKSUMS_SIGNATURE.as_bytes(),
                TEST_MINISIGN_PUBLIC_KEY,
            ),
            Err(InstallFailure::Signature)
        );

        let mut extended = TEST_CHECKSUMS_DATA.to_vec();
        extended.extend_from_slice(b"extra line\n");
        assert_eq!(
            verify_minisign_signature(
                &extended,
                TEST_CHECKSUMS_SIGNATURE.as_bytes(),
                TEST_MINISIGN_PUBLIC_KEY,
            ),
            Err(InstallFailure::Signature)
        );
    }

    #[test]
    fn a_signature_from_another_key_does_not_verify() {
        let other_key = "RWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3";
        assert_eq!(
            verify_minisign_signature(
                TEST_CHECKSUMS_DATA,
                TEST_CHECKSUMS_SIGNATURE.as_bytes(),
                other_key,
            ),
            Err(InstallFailure::Signature)
        );
    }

    #[test]
    fn malformed_signatures_do_not_verify() {
        let truncated = TEST_CHECKSUMS_SIGNATURE
            .lines()
            .take(2)
            .collect::<Vec<_>>()
            .join("\n");
        let invalid_utf8 = [0xff, 0xfe, 0xfd];
        for signature in [
            b"not a signature".as_slice(),
            truncated.as_bytes(),
            invalid_utf8.as_slice(),
        ] {
            assert_eq!(
                verify_minisign_signature(TEST_CHECKSUMS_DATA, signature, TEST_MINISIGN_PUBLIC_KEY,),
                Err(InstallFailure::Signature)
            );
        }
    }

    #[test]
    fn missing_empty_or_oversized_signatures_are_rejected() {
        assert_eq!(
            verify_minisign_signature(TEST_CHECKSUMS_DATA, b"", TEST_MINISIGN_PUBLIC_KEY),
            Err(InstallFailure::Signature)
        );
        let oversized = vec![b'a'; MAX_RESPONSE_BYTES + 1];
        assert_eq!(
            verify_minisign_signature(TEST_CHECKSUMS_DATA, &oversized, TEST_MINISIGN_PUBLIC_KEY),
            Err(InstallFailure::Signature)
        );
    }

    #[test]
    fn the_embedded_release_public_key_decodes() {
        assert!(minisign_verify::PublicKey::from_base64(MINISIGN_PUBLIC_KEY).is_ok());
    }

    #[test]
    fn zip_entry_names_are_normalized_to_forward_slashes() {
        assert_eq!(
            normalize_zip_entry_name("oxidezap-v1.2.3-x86_64-windows\\oxidezap.exe"),
            "oxidezap-v1.2.3-x86_64-windows/oxidezap.exe"
        );
        assert_eq!(
            normalize_zip_entry_name("./oxidezap-v1.2.3-x86_64-windows/oxidezap.exe"),
            "oxidezap-v1.2.3-x86_64-windows/oxidezap.exe"
        );
        assert!(
            normalize_zip_entry_name("OXIDEZAP-v1.2.3-x86_64-windows\\OxideZap.exe")
                .eq_ignore_ascii_case("oxidezap-v1.2.3-x86_64-windows/oxidezap.exe")
        );
    }

    #[test]
    fn stale_update_backups_are_pruned_without_touching_other_files() {
        let dir = tempfile::tempdir().unwrap();
        let stale = dir.path().join(".oxidezap-old-1234.exe");
        std::fs::write(&stale, b"old").unwrap();
        let temporary = dir.path().join(".oxidezap-update-5678.exe");
        std::fs::write(&temporary, b"new").unwrap();
        assert!(is_stale_update_backup(".oxidezap-old-1234.exe"));
        assert!(!is_stale_update_backup(".oxidezap-update-5678.exe"));
        assert!(!is_stale_update_backup("oxidezap.exe"));
        remove_stale_update_backups(dir.path());
        assert!(!stale.exists());
        assert!(temporary.exists());
    }
}
