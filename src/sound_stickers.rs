use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::Value;

pub const MESSAGE_HANDLER: &str = "oxidezapSoundSticker";
pub const INJECTED_SCRIPT: &str = include_str!("sound_sticker_script.js");

/// Hard bounds on anything accepted from the page. The injected script sends
/// UUID ids and 64 KiB base64 chunks; these limits leave headroom for normal
/// use while bounding memory, disk and concurrent work from a hostile page.
pub const MAX_PENDING_JOBS: usize = 8;
pub const MAX_JOB_BYTES: usize = 128 * 1024 * 1024;
pub const MAX_CHUNK_BASE64_BYTES: usize = 128 * 1024;
pub const MAX_MESSAGE_BYTES: usize = 512 * 1024;
const JOB_STALE_AFTER: Duration = Duration::from_secs(180);

/// WhatsApp's sound sticker limits: the animated WebP stays under 1 MB and the
/// AAC audio stays under 1 MB. The converter retries lower presets until the
/// WebP fits.
pub const MAX_STICKER_BYTES: usize = 950_000;
pub const MAX_AUDIO_BYTES: usize = 1_000_000;

const MAX_START_SECONDS: f64 = 3600.0;
pub const MAX_DURATION_SECONDS: f64 = 120.0;
const MIN_SIDE: u32 = 128;
const MAX_SIDE: u32 = 512;
const MIN_FPS: u32 = 1;
const MAX_FPS: u32 = 30;
const MIN_QUALITY: u32 = 1;
const MAX_QUALITY: u32 = 100;
const MAX_ZOOM: f64 = 4.0;
const MAX_VOLUME: f64 = 2.0;

/// Automatic compression ladder tried after the requested preset, from best
/// to smallest. Every entry is non-increasing in side, frame rate and quality.
const QUALITY_LADDER: [(u32, u32, u32); 13] = [
    (512, 12, 62),
    (448, 12, 56),
    (384, 10, 55),
    (384, 10, 45),
    (320, 10, 45),
    (256, 10, 45),
    (256, 8, 40),
    (192, 8, 38),
    (192, 6, 30),
    (160, 6, 26),
    (128, 6, 22),
    (128, 4, 15),
    (128, 3, 10),
];

/// Edits made in the in-page sticker editor. Every field is clamped by
/// [`EditSettings::sanitized`] before it reaches ffmpeg.
#[derive(Clone, Debug, PartialEq)]
pub struct EditSettings {
    /// Start offset into the visual, in seconds.
    pub start: f64,
    /// Horizontal focus of the square crop, 0 = left edge, 1 = right edge.
    pub crop_x: f64,
    /// Vertical focus of the square crop, 0 = top edge, 1 = bottom edge.
    pub crop_y: f64,
    /// Crop zoom: 1 uses the largest square, 2 uses half of that square.
    pub zoom: f64,
    /// Keep the whole visual inside the square sticker (black bars) instead
    /// of cropping it to a square.
    pub fit: bool,
    /// Start offset into the audio track, in seconds.
    pub audio_start: f64,
    /// Audio gain multiplier, 0 = silent, 1 = original, 2 = +6 dB.
    pub volume: f64,
    /// Discard all audio and encode silence.
    pub mute: bool,
    /// Output side length in pixels (square WebP).
    pub side: u32,
    /// Output frame rate.
    pub fps: u32,
    /// WebP quality passed to ffmpeg (1-100).
    pub quality: u32,
}

impl Default for EditSettings {
    fn default() -> Self {
        Self {
            start: 0.0,
            crop_x: 0.5,
            crop_y: 0.5,
            zoom: 1.0,
            fit: true,
            audio_start: 0.0,
            volume: 1.0,
            mute: false,
            side: 512,
            fps: 12,
            quality: 62,
        }
    }
}

impl EditSettings {
    /// Clamps every field to the supported range and replaces non-finite
    /// numbers with defaults, so a hostile page cannot pass NaN or huge values
    /// into ffmpeg.
    pub fn sanitized(mut self) -> Self {
        let defaults = Self::default();
        if !self.start.is_finite() {
            self.start = defaults.start;
        }
        if !self.crop_x.is_finite() {
            self.crop_x = defaults.crop_x;
        }
        if !self.crop_y.is_finite() {
            self.crop_y = defaults.crop_y;
        }
        if !self.zoom.is_finite() {
            self.zoom = defaults.zoom;
        }
        if !self.audio_start.is_finite() {
            self.audio_start = defaults.audio_start;
        }
        if !self.volume.is_finite() {
            self.volume = defaults.volume;
        }
        self.start = self.start.clamp(0.0, MAX_START_SECONDS);
        self.crop_x = self.crop_x.clamp(0.0, 1.0);
        self.crop_y = self.crop_y.clamp(0.0, 1.0);
        self.zoom = self.zoom.clamp(1.0, MAX_ZOOM);
        self.audio_start = self.audio_start.clamp(0.0, MAX_START_SECONDS);
        self.volume = self.volume.clamp(0.0, MAX_VOLUME);
        self.side = self.side.clamp(MIN_SIDE, MAX_SIDE);
        self.fps = self.fps.clamp(MIN_FPS, MAX_FPS);
        self.quality = self.quality.clamp(MIN_QUALITY, MAX_QUALITY);
        self
    }

    /// Static images and videos without an audio track are silent unless the
    /// user supplies an audio file.
    fn is_silent(&self, has_audio_file: bool, has_visual_audio: bool) -> bool {
        self.mute || (!has_audio_file && !has_visual_audio)
    }
}

/// Sticker job ids become directory names, so only a small identifier charset
/// is accepted. UUIDs from the page match this rule.
pub fn valid_job_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    pub level: String,
    pub event: String,
    pub message: Option<String>,
}

#[derive(Clone, Debug)]
pub enum PageMessage {
    Report(Report),
    ConvertBegin {
        id: String,
        visual_name: String,
        visual_mime: String,
        audio_name: Option<String>,
        audio_mime: Option<String>,
        seconds: f64,
        pack: String,
        author: String,
        edit: EditSettings,
    },
    ConvertChunk {
        id: String,
        field: String,
        data: String,
    },
    ConvertEnd {
        id: String,
    },
}

#[derive(Debug)]
pub struct ConversionJobInput {
    pub id: String,
    pub visual_name: String,
    pub visual_mime: String,
    pub audio_name: Option<String>,
    pub audio_mime: Option<String>,
    pub seconds: f64,
    pub pack: String,
    pub author: String,
    pub edit: EditSettings,
}

#[derive(Debug)]
pub struct ConversionJob {
    pub id: String,
    pub visual_name: String,
    pub visual_mime: String,
    pub visual: Vec<u8>,
    pub audio_name: Option<String>,
    /// Carried from the page's conversion request so the job keeps the full
    /// sticker metadata, even while nothing downstream reads it yet.
    #[allow(dead_code)]
    pub audio_mime: Option<String>,
    pub audio: Vec<u8>,
    pub seconds: f64,
    #[allow(dead_code)]
    pub pack: String,
    #[allow(dead_code)]
    pub author: String,
    pub edit: EditSettings,
    started_at: Instant,
}

#[derive(Clone, Debug, Default)]
pub struct ConvertedMedia {
    pub webp_base64: String,
    pub ogg_base64: String,
    pub mime: String,
    pub seconds: f64,
}

#[derive(Default, Debug)]
pub struct ConversionJobs {
    jobs: HashMap<String, ConversionJob>,
}

impl ConversionJobs {
    pub fn begin(&mut self, input: ConversionJobInput) -> bool {
        if !valid_job_id(&input.id) {
            return false;
        }
        self.prune_stale(Instant::now());
        if self.jobs.len() >= MAX_PENDING_JOBS || self.jobs.contains_key(&input.id) {
            return false;
        }
        let id = input.id;
        self.jobs.insert(
            id.clone(),
            ConversionJob {
                id,
                visual_name: input.visual_name,
                visual_mime: input.visual_mime,
                visual: Vec::new(),
                audio_name: input.audio_name,
                audio_mime: input.audio_mime,
                audio: Vec::new(),
                seconds: input.seconds,
                pack: input.pack,
                author: input.author,
                edit: input.edit.sanitized(),
                started_at: Instant::now(),
            },
        );
        true
    }

    fn prune_stale(&mut self, now: Instant) {
        self.jobs
            .retain(|_, job| now.duration_since(job.started_at) <= JOB_STALE_AFTER);
    }

    pub fn add_chunk(&mut self, id: &str, field: &str, data: &str) -> Option<()> {
        if data.len() > MAX_CHUNK_BASE64_BYTES {
            return None;
        }
        let job = self.jobs.get_mut(id)?;
        let bytes = STANDARD.decode(data).ok()?;
        let current = job.visual.len().saturating_add(job.audio.len());
        if current.saturating_add(bytes.len()) > MAX_JOB_BYTES {
            return None;
        }
        match field {
            "visual" => job.visual.extend_from_slice(&bytes),
            "audio" => job.audio.extend_from_slice(&bytes),
            _ => return None,
        }
        job.started_at = Instant::now();
        Some(())
    }

    pub fn finish(&mut self, id: &str) -> Option<ConversionJob> {
        self.jobs.remove(id)
    }

    pub fn is_pending(&self, id: &str) -> bool {
        self.jobs.contains_key(id)
    }
}

#[cfg(test)]
pub fn decode_base64(value: &str) -> Option<Vec<u8>> {
    STANDARD.decode(value).ok()
}

pub fn encode_base64(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}

fn field(value: &Value, name: &str) -> Option<String> {
    value.get(name).and_then(Value::as_str).map(str::to_owned)
}

fn job_id(value: &Value) -> Option<String> {
    let id = field(value, "id")?;
    valid_job_id(&id).then_some(id)
}

fn number(value: &Value, name: &str, default: f64) -> f64 {
    value
        .get(name)
        .and_then(Value::as_f64)
        .filter(|number| number.is_finite())
        .unwrap_or(default)
}

fn unsigned(value: &Value, name: &str, default: u32) -> u32 {
    value
        .get(name)
        .and_then(Value::as_u64)
        .map(|number| number.min(u64::from(u32::MAX)) as u32)
        .unwrap_or(default)
}

fn edit_from(value: &Value) -> EditSettings {
    let defaults = EditSettings::default();
    EditSettings {
        start: number(value, "start", defaults.start),
        crop_x: number(value, "cropX", defaults.crop_x),
        crop_y: number(value, "cropY", defaults.crop_y),
        zoom: number(value, "zoom", defaults.zoom),
        fit: value
            .get("fit")
            .and_then(Value::as_bool)
            .unwrap_or(defaults.fit),
        audio_start: number(value, "audioStart", defaults.audio_start),
        volume: number(value, "volume", defaults.volume),
        mute: value
            .get("mute")
            .and_then(Value::as_bool)
            .unwrap_or(defaults.mute),
        side: unsigned(value, "side", defaults.side),
        fps: unsigned(value, "fps", defaults.fps),
        quality: unsigned(value, "quality", defaults.quality),
    }
    .sanitized()
}

pub fn parse_message(message: &str) -> Option<PageMessage> {
    if message.len() > MAX_MESSAGE_BYTES {
        return None;
    }
    let value: Value = serde_json::from_str(message).ok()?;
    match field(&value, "kind")?.as_str() {
        "report" => {
            let level = field(&value, "level")?;
            let event = field(&value, "event")?;
            let report_message = field(&value, "message");
            Some(PageMessage::Report(Report {
                level,
                event,
                message: report_message,
            }))
        }
        "convert-begin" => Some(PageMessage::ConvertBegin {
            id: job_id(&value)?,
            visual_name: field(&value, "visualName")?,
            visual_mime: field(&value, "visualMime").unwrap_or_default(),
            audio_name: field(&value, "audioName"),
            audio_mime: field(&value, "audioMime"),
            seconds: value.get("seconds")?.as_f64()?,
            pack: field(&value, "pack").unwrap_or_default(),
            author: field(&value, "author").unwrap_or_default(),
            edit: edit_from(&value),
        }),
        "convert-chunk" => Some(PageMessage::ConvertChunk {
            id: job_id(&value)?,
            field: field(&value, "field")?,
            data: field(&value, "data")?,
        }),
        "convert-end" => Some(PageMessage::ConvertEnd {
            id: job_id(&value)?,
        }),
        _ => None,
    }
}

fn extension(name: &str, allowed: &[&str]) -> String {
    let lower = name.to_ascii_lowercase();
    allowed
        .iter()
        .find(|ext| lower.ends_with(&format!(".{ext}")))
        .map(|ext| (*ext).to_owned())
        .unwrap_or_else(|| "bin".to_owned())
}

fn is_image(mime: &str, ext: &str) -> bool {
    mime.starts_with("image/") || ["png", "jpg", "jpeg", "gif", "webp", "bmp"].contains(&ext)
}

const FFMPEG_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_FFMPEG_TIMEOUT_SECONDS: f64 = 180.0;

/// Long clips need more than the base timeout; short ones keep 30 seconds.
fn ffmpeg_timeout(seconds: f64) -> Duration {
    let scaled = Duration::from_secs_f64((seconds.max(1.0) * 1.5).min(MAX_FFMPEG_TIMEOUT_SECONDS));
    FFMPEG_TIMEOUT.max(scaled)
}

/// Asks ffmpeg whether `path` has an audio stream. The probe maps the first
/// audio stream into a zero-length null output, so it never decodes media.
fn has_audio_stream(path: &Path) -> bool {
    let mut command = Command::new("ffmpeg");
    command
        .args(["-hide_banner", "-loglevel", "error", "-i"])
        .arg(path)
        .args(["-map", "0:a:0", "-t", "0", "-f", "null", "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    crate::platform::no_console_window(&mut command);
    command.status().is_ok_and(|status| status.success())
}

fn run_ffmpeg(args: &[String], timeout: Duration) -> Result<()> {
    let mut command = Command::new("ffmpeg");
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    crate::platform::no_console_window(&mut command);
    let mut child = command
        .spawn()
        .context("could not run ffmpeg (install it to create sound stickers)")?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if started.elapsed() < timeout => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                bail!("ffmpeg timed out after {} seconds", timeout.as_secs());
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                bail!("ffmpeg failed: {error}");
            }
        }
    }
    let output = child
        .wait_with_output()
        .context("could not read the ffmpeg result")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let tail: String = stderr
            .chars()
            .rev()
            .take(300)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        bail!("ffmpeg failed: {tail}");
    }
    Ok(())
}

/// Owns one job directory under the private per-user sticker root and removes
/// it on every exit path. The id is validated before it becomes a path
/// component, so dropping this guard can never escape the root.
struct JobDirectory(PathBuf);

impl JobDirectory {
    fn create(id: &str) -> Result<Self> {
        if !valid_job_id(id) {
            bail!("unsupported sticker job id");
        }
        let root = crate::paths::private_user_temp_dir("oxidezap-stickers")?;
        let path = root.join(format!("job-{id}"));
        match fs::create_dir(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                fs::remove_dir_all(&path)
                    .with_context(|| format!("could not clear {}", path.display()))?;
                fs::create_dir(&path)
                    .with_context(|| format!("could not create {}", path.display()))?;
            }
            Err(error) => {
                return Err(error).with_context(|| format!("could not create {}", path.display()));
            }
        }
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for JobDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn ffmpeg_base() -> Vec<String> {
    vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
    ]
}

fn seconds_arg(value: f64) -> String {
    format!("{value:.3}")
}

/// Builds the crop or fit filter shared by every visual preset. Crop keeps a
/// square of `min(iw, ih) / zoom` pixels positioned by the normalized focus
/// point (`crop_x`, `crop_y`). Fit keeps the whole frame inside the square and
/// pads the remaining bars with black.
pub fn visual_filter(edit: &EditSettings, side: u32, fps: u32) -> String {
    if edit.fit {
        return format!(
            "scale={side}:{side}:force_original_aspect_ratio=decrease:flags=lanczos,pad={side}:{side}:(ow-iw)/2:(oh-ih)/2:color=black,fps={fps}"
        );
    }
    let zoom = edit.zoom.clamp(1.0, MAX_ZOOM);
    let cx = edit.crop_x.clamp(0.0, 1.0);
    let cy = edit.crop_y.clamp(0.0, 1.0);
    format!(
        "crop=w='max(2,min(iw,ih)/{zoom:.4})':h='max(2,min(iw,ih)/{zoom:.4})':x='(iw-ow)*{cx:.4}':y='(ih-oh)*{cy:.4}',scale={side}:{side}:flags=lanczos,fps={fps}"
    )
}

#[allow(clippy::too_many_arguments)]
fn visual_args(
    visual_path: &Path,
    visual_ext: &str,
    visual_mime: &str,
    seconds: f64,
    edit: &EditSettings,
    side: u32,
    fps: u32,
    quality: u32,
    output: &Path,
) -> Vec<String> {
    let mut args = ffmpeg_base();
    if is_image(visual_mime, visual_ext) && visual_ext != "gif" && visual_ext != "webp" {
        args.push("-loop".into());
        args.push("1".into());
        args.push("-framerate".into());
        args.push(fps.to_string());
    }
    if edit.start > 0.0 {
        args.push("-ss".into());
        args.push(seconds_arg(edit.start));
    }
    args.push("-i".into());
    args.push(visual_path.to_string_lossy().into_owned());
    args.push("-map".into());
    args.push("0:v:0".into());
    args.push("-vf".into());
    args.push(visual_filter(edit, side, fps));
    args.push("-t".into());
    args.push(seconds_arg(seconds));
    args.push("-c:v".into());
    args.push("libwebp_anim".into());
    args.push("-quality".into());
    args.push(quality.to_string());
    args.push("-loop".into());
    args.push("0".into());
    args.push(output.to_string_lossy().into_owned());
    args
}

fn audio_args(
    visual_path: &Path,
    embedded_audio: bool,
    audio_path: Option<&Path>,
    seconds: f64,
    edit: &EditSettings,
    output: &Path,
) -> Vec<String> {
    let mut args = ffmpeg_base();
    let silent = edit.is_silent(audio_path.is_some(), embedded_audio);
    let mut filter: Vec<String> = Vec::new();
    if silent {
        args.push("-f".into());
        args.push("lavfi".into());
        args.push("-i".into());
        args.push("anullsrc=r=48000:cl=mono".into());
    } else if let Some(path) = audio_path {
        if edit.audio_start > 0.0 {
            args.push("-ss".into());
            args.push(seconds_arg(edit.audio_start));
        }
        args.push("-i".into());
        args.push(path.to_string_lossy().into_owned());
        if (edit.volume - 1.0).abs() > f64::EPSILON {
            filter.push(format!("volume={:.3}", edit.volume));
        }
        filter.push("apad".into());
    } else {
        if edit.start > 0.0 {
            args.push("-ss".into());
            args.push(seconds_arg(edit.start));
        }
        args.push("-i".into());
        args.push(visual_path.to_string_lossy().into_owned());
        if edit.audio_start > 0.0 {
            filter.push(format!(
                "atrim=start={:.3},asetpts=PTS-STARTPTS",
                edit.audio_start
            ));
        }
        if (edit.volume - 1.0).abs() > f64::EPSILON {
            filter.push(format!("volume={:.3}", edit.volume));
        }
        filter.push("apad".into());
    }
    args.push("-vn".into());
    if !filter.is_empty() {
        args.push("-af".into());
        args.push(filter.join(","));
    }
    args.push("-ac".into());
    args.push("1".into());
    args.push("-ar".into());
    args.push("48000".into());
    args.push("-c:a".into());
    args.push("aac".into());
    args.push("-b:a".into());
    args.push("48k".into());
    args.push("-t".into());
    args.push(seconds_arg(seconds));
    args.push(output.to_string_lossy().into_owned());
    args
}

/// Preset ladder tried until the WebP fits the sound sticker byte budget.
/// Starts with the user's chosen output quality and only lowers side, fps or
/// quality afterwards, down to 128 px / 3 fps / quality 10 for heavy videos.
pub fn quality_candidates(edit: &EditSettings) -> Vec<(u32, u32, u32)> {
    let edit = edit.clone().sanitized();
    let requested = (edit.side, edit.fps, edit.quality);
    let mut candidates = vec![requested];
    for preset in QUALITY_LADDER {
        if preset.0 > edit.side || preset.1 > edit.fps || preset.2 > edit.quality {
            continue;
        }
        let lower = preset.0 < edit.side || preset.1 < edit.fps || preset.2 < edit.quality;
        if lower && !candidates.contains(&preset) {
            candidates.push(preset);
        }
    }
    candidates
}

pub fn convert(job: &ConversionJob) -> Result<ConvertedMedia> {
    let visual_ext = extension(
        &job.visual_name,
        &[
            "mp4", "webm", "mov", "m4v", "avi", "mkv", "gif", "png", "jpg", "jpeg", "webp", "bmp",
        ],
    );
    if visual_ext == "bin" {
        bail!("unsupported visual format");
    }
    let directory = JobDirectory::create(&job.id)?;
    let dir = directory.path();
    let visual_path = dir.join(format!("visual.{visual_ext}"));
    fs::write(&visual_path, &job.visual)?;

    let seconds = if job.seconds.is_finite() {
        job.seconds.clamp(0.3, MAX_DURATION_SECONDS)
    } else {
        10.0
    };
    let timeout = ffmpeg_timeout(seconds);
    let edit = job.edit.clone().sanitized();
    let webp_path = dir.join("sticker.webp");
    let mut sticker_bytes = None;
    for (side, fps, quality) in quality_candidates(&edit) {
        let args = visual_args(
            &visual_path,
            &visual_ext,
            &job.visual_mime,
            seconds,
            &edit,
            side,
            fps,
            quality,
            &webp_path,
        );
        run_ffmpeg(&args, timeout)?;
        let bytes = fs::read(&webp_path)?;
        if bytes.len() <= MAX_STICKER_BYTES {
            sticker_bytes = Some(bytes);
            break;
        }
    }
    let Some(webp) = sticker_bytes else {
        bail!(
            "The animation does not fit in 1 MB even at the lowest quality. Try a shorter duration."
        );
    };

    let audio_path = if job.audio.is_empty() {
        None
    } else {
        let audio_ext = extension(
            job.audio_name.as_deref().unwrap_or("audio"),
            &["ogg", "opus", "mp3", "m4a", "aac", "wav", "flac", "mp4"],
        );
        if audio_ext == "bin" {
            bail!("unsupported audio format");
        }
        let path = dir.join(format!("audio.{audio_ext}"));
        fs::write(&path, &job.audio)?;
        Some(path)
    };
    let m4a_path = dir.join("sticker.m4a");
    // A video with no audio track cannot provide the audio stream; fall back
    // to silence instead of handing ffmpeg an input with no audio to map.
    let embedded_audio = !is_image(&job.visual_mime, &visual_ext)
        && audio_path.is_none()
        && !edit.mute
        && has_audio_stream(&visual_path);
    let audio = audio_args(
        &visual_path,
        embedded_audio,
        audio_path.as_deref(),
        seconds,
        &edit,
        &m4a_path,
    );
    run_ffmpeg(&audio, timeout)?;
    let audio_bytes = fs::read(&m4a_path)?;
    if audio_bytes.len() > MAX_AUDIO_BYTES {
        bail!("The audio is too large for a sound sticker");
    }

    Ok(ConvertedMedia {
        webp_base64: encode_base64(&webp),
        ogg_base64: encode_base64(&audio_bytes),
        mime: "audio/m4a".to_owned(),
        seconds,
    })
}

pub fn delivery_script(id: &str, media: &ConvertedMedia, error: Option<&str>) -> String {
    let payload = serde_json::json!({
        "id": id,
        "webp": media.webp_base64,
        "ogg": media.ogg_base64,
        "mime": media.mime,
        "seconds": media.seconds,
        "error": error,
    });
    format!(
        "window.__oxidezapSoundSticker._deliverConversion({});",
        serde_json::to_string(&payload).unwrap_or_else(|_| "null".to_owned())
    )
}

pub fn cleanup(id: &str) {
    if !valid_job_id(id) {
        return;
    }
    let Ok(root) = crate::paths::private_user_temp_dir("oxidezap-stickers") else {
        return;
    };
    let _ = fs::remove_dir_all(root.join(format!("job-{id}")));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_parser_reads_errors_and_rejects_garbage() {
        let report = parse_message(
            r#"{"kind":"report","level":"error","event":"failed","message":"No frames"}"#,
        )
        .unwrap();
        let PageMessage::Report(report) = report else {
            panic!("expected a report")
        };
        assert_eq!(report.level, "error");
        assert_eq!(report.event, "failed");
        assert_eq!(report.message.as_deref(), Some("No frames"));
        assert!(parse_message("not json").is_none());
    }

    #[test]
    fn conversion_protocol_round_trips_chunks() {
        let mut jobs = ConversionJobs::default();
        jobs.begin(ConversionJobInput {
            id: "x1".into(),
            visual_name: "clip.mp4".into(),
            visual_mime: "video/mp4".into(),
            audio_name: Some("a.ogg".into()),
            audio_mime: None,
            seconds: 5.5,
            pack: "P".into(),
            author: "A".into(),
            edit: EditSettings::default(),
        });
        jobs.add_chunk("x1", "visual", &encode_base64(b"video"))
            .unwrap();
        jobs.add_chunk("x1", "audio", &encode_base64(b"audio"))
            .unwrap();
        let job = jobs.finish("x1").unwrap();
        assert_eq!(job.visual, b"video");
        assert_eq!(job.audio, b"audio");
        assert_eq!(job.seconds, 5.5);
        assert_eq!(job.pack, "P");
        assert_eq!(job.audio_name.as_deref(), Some("a.ogg"));
        assert!(jobs.finish("x1").is_none());
    }

    #[test]
    fn base64_helpers_round_trip_and_reject_garbage() {
        assert_eq!(encode_base64(b"foo"), "Zm9v");
        assert_eq!(decode_base64("Zm9v"), Some(b"foo".to_vec()));
        assert_eq!(decode_base64("!!"), None);
    }

    #[test]
    fn delivery_script_carries_the_media() {
        let script = delivery_script(
            "id",
            &ConvertedMedia {
                webp_base64: "Zm9v".into(),
                ogg_base64: "YmFy".into(),
                mime: "audio/m4a".into(),
                seconds: 5.0,
            },
            None,
        );
        assert!(script.contains("_deliverConversion"));
        assert!(script.contains("Zm9v"));
        assert!(script.contains("YmFy"));
    }

    #[test]
    fn job_ids_reject_path_characters_and_oversized_values() {
        assert!(valid_job_id("550e8400-e29b-41d4-a716-446655440000"));
        assert!(valid_job_id("job_1"));
        for id in [
            "",
            "../escape",
            "/absolute",
            "a/b",
            "a\\b",
            "..",
            "a\0b",
            &"a".repeat(65),
        ] {
            assert!(!valid_job_id(id), "{id:?} must be rejected");
        }
    }

    #[test]
    fn sticker_parser_rejects_unsafe_ids_and_oversized_messages() {
        let begin =
            r#"{"kind":"convert-begin","id":"/../../tmp/evil","visualName":"a.png","seconds":1}"#;
        assert!(parse_message(begin).is_none());
        let chunk = r#"{"kind":"convert-chunk","id":"../x","field":"visual","data":"AA=="}"#;
        assert!(parse_message(chunk).is_none());
        let end = r#"{"kind":"convert-end","id":"/tmp/x"}"#;
        assert!(parse_message(end).is_none());
        assert!(parse_message(&" ".repeat(MAX_MESSAGE_BYTES + 1)).is_none());
        let ok = r#"{"kind":"convert-begin","id":"x1","visualName":"a.png","seconds":1}"#;
        assert!(matches!(
            parse_message(ok),
            Some(PageMessage::ConvertBegin { .. })
        ));
    }

    #[test]
    fn pending_jobs_are_capped_and_stale_jobs_are_pruned() {
        let mut jobs = ConversionJobs::default();
        let input = |id: &str| ConversionJobInput {
            id: id.into(),
            visual_name: "a.png".into(),
            visual_mime: "image/png".into(),
            audio_name: None,
            audio_mime: None,
            seconds: 1.0,
            pack: String::new(),
            author: String::new(),
            edit: EditSettings::default(),
        };
        for index in 0..MAX_PENDING_JOBS {
            assert!(jobs.begin(input(&format!("job-{index}"))));
        }
        assert!(!jobs.begin(input("overflow")));
        assert!(!jobs.begin(input("/../../escape")));
        for job in jobs.jobs.values_mut() {
            job.started_at = Instant::now() - JOB_STALE_AFTER - Duration::from_secs(1);
        }
        assert!(jobs.begin(input("fresh")));
    }

    #[test]
    fn oversized_chunks_are_rejected_before_decoding() {
        let mut jobs = ConversionJobs::default();
        assert!(jobs.begin(ConversionJobInput {
            id: "x1".into(),
            visual_name: "a.png".into(),
            visual_mime: "image/png".into(),
            audio_name: None,
            audio_mime: None,
            seconds: 1.0,
            pack: String::new(),
            author: String::new(),
            edit: EditSettings::default(),
        }));
        let oversized = "A".repeat(MAX_CHUNK_BASE64_BYTES + 4);
        assert!(jobs.add_chunk("x1", "visual", &oversized).is_none());
        assert!(!jobs.begin(ConversionJobInput {
            id: "/../../escape".into(),
            visual_name: "a.png".into(),
            visual_mime: "image/png".into(),
            audio_name: None,
            audio_mime: None,
            seconds: 1.0,
            pack: String::new(),
            author: String::new(),
            edit: EditSettings::default(),
        }));
        let job = jobs.finish("x1").unwrap();
        assert!(job.visual.is_empty());
    }

    #[test]
    fn convert_begin_carries_sanitized_edit_fields() {
        let raw = r#"{"kind":"convert-begin","id":"x1","visualName":"clip.mp4","seconds":4,"start":2.5,"cropX":0.25,"cropY":0.75,"zoom":2,"fit":false,"audioStart":1.25,"volume":1.5,"mute":true,"side":384,"fps":15,"quality":78}"#;
        let Some(PageMessage::ConvertBegin { edit, .. }) = parse_message(raw) else {
            panic!("expected a convert-begin message");
        };
        assert_eq!(
            edit,
            EditSettings {
                start: 2.5,
                crop_x: 0.25,
                crop_y: 0.75,
                zoom: 2.0,
                fit: false,
                audio_start: 1.25,
                volume: 1.5,
                mute: true,
                side: 384,
                fps: 15,
                quality: 78,
            }
        );

        let legacy = r#"{"kind":"convert-begin","id":"x2","visualName":"a.png","seconds":1}"#;
        let Some(PageMessage::ConvertBegin { edit, .. }) = parse_message(legacy) else {
            panic!("expected a legacy convert-begin message");
        };
        assert_eq!(edit, EditSettings::default());

        let hostile = r#"{"kind":"convert-begin","id":"x3","visualName":"a.png","seconds":1,"start":-9,"cropX":5,"cropY":-2,"zoom":99,"audioStart":-1,"volume":9,"side":99999,"fps":0,"quality":300}"#;
        let Some(PageMessage::ConvertBegin { edit, .. }) = parse_message(hostile) else {
            panic!("expected a clamped convert-begin message");
        };
        assert_eq!(edit.start, 0.0);
        assert_eq!(edit.crop_x, 1.0);
        assert_eq!(edit.crop_y, 0.0);
        assert_eq!(edit.zoom, MAX_ZOOM);
        assert_eq!(edit.audio_start, 0.0);
        assert_eq!(edit.volume, MAX_VOLUME);
        assert_eq!(edit.side, MAX_SIDE);
        assert_eq!(edit.fps, MIN_FPS);
        assert_eq!(edit.quality, MAX_QUALITY);
        assert!(edit.fit);
    }

    #[test]
    fn visual_filter_encodes_crop_focus_zoom_and_output_preset() {
        let edit = EditSettings {
            crop_x: 0.25,
            crop_y: 0.75,
            zoom: 2.0,
            fit: false,
            ..EditSettings::default()
        };
        let filter = visual_filter(&edit, 512, 15);
        assert!(filter.contains("min(iw,ih)/2.0000"), "{filter}");
        assert!(filter.contains("(iw-ow)*0.2500"), "{filter}");
        assert!(filter.contains("(ih-oh)*0.7500"), "{filter}");
        assert!(filter.contains("scale=512:512:flags=lanczos"), "{filter}");
        assert!(filter.ends_with("fps=15"), "{filter}");
        let centered = visual_filter(
            &EditSettings {
                fit: false,
                ..EditSettings::default()
            },
            384,
            10,
        );
        assert!(centered.contains("(iw-ow)*0.5000"), "{centered}");
        assert!(
            centered.contains("scale=384:384:flags=lanczos"),
            "{centered}"
        );

        let fitted = visual_filter(&EditSettings::default(), 320, 8);
        assert!(
            fitted.contains("scale=320:320:force_original_aspect_ratio=decrease:flags=lanczos"),
            "{fitted}"
        );
        assert!(
            fitted.contains("pad=320:320:(ow-iw)/2:(oh-ih)/2:color=black"),
            "{fitted}"
        );
        assert!(fitted.ends_with("fps=8"), "{fitted}");
        assert!(!fitted.contains("crop="), "{fitted}");
    }

    #[test]
    fn audio_args_cover_trim_volume_embedded_audio_and_silence() {
        let double = |args: &[String], pair: (&str, &str)| {
            args.windows(2)
                .any(|window| window[0] == pair.0 && window[1] == pair.1)
        };
        let silent = audio_args(
            Path::new("visual.mp4"),
            true,
            None,
            3.0,
            &EditSettings {
                mute: true,
                ..EditSettings::default()
            },
            Path::new("out.m4a"),
        );
        assert!(double(&silent, ("-i", "anullsrc=r=48000:cl=mono")));

        let custom = audio_args(
            Path::new("visual.mp4"),
            true,
            Some(Path::new("audio.mp3")),
            3.0,
            &EditSettings {
                audio_start: 1.5,
                volume: 0.5,
                ..EditSettings::default()
            },
            Path::new("out.m4a"),
        );
        assert!(double(&custom, ("-ss", "1.500")));
        assert!(double(&custom, ("-i", "audio.mp3")));
        assert!(double(&custom, ("-af", "volume=0.500,apad")));

        let embedded = audio_args(
            Path::new("visual.mp4"),
            true,
            None,
            3.0,
            &EditSettings {
                start: 0.5,
                audio_start: 0.25,
                volume: 1.5,
                ..EditSettings::default()
            },
            Path::new("out.m4a"),
        );
        assert!(double(&embedded, ("-ss", "0.500")));
        assert!(double(
            &embedded,
            (
                "-af",
                "atrim=start=0.250,asetpts=PTS-STARTPTS,volume=1.500,apad"
            )
        ));

        let image = audio_args(
            Path::new("visual.png"),
            false,
            None,
            3.0,
            &EditSettings::default(),
            Path::new("out.m4a"),
        );
        assert!(double(&image, ("-i", "anullsrc=r=48000:cl=mono")));

        let video_without_audio = audio_args(
            Path::new("visual.mp4"),
            false,
            None,
            3.0,
            &EditSettings::default(),
            Path::new("out.m4a"),
        );
        assert!(double(
            &video_without_audio,
            ("-i", "anullsrc=r=48000:cl=mono")
        ));
        assert!(!double(&video_without_audio, ("-i", "visual.mp4")));
    }

    #[test]
    fn quality_candidates_start_with_the_request_and_fall_back_lower() {
        let high = quality_candidates(&EditSettings {
            side: 512,
            fps: 15,
            quality: 78,
            ..EditSettings::default()
        });
        assert_eq!(high[0], (512, 15, 78));
        assert!(high.contains(&(512, 12, 62)));
        assert!(high.contains(&(384, 10, 55)));
        assert!(high.contains(&(128, 3, 10)));
        assert!(high.last().is_some_and(|preset| *preset == (128, 3, 10)));
        assert!(high.windows(2).all(|pair| {
            pair[0].0 >= pair[1].0 && pair[0].1 >= pair[1].1 && pair[0].2 >= pair[1].2
        }));

        let compact = quality_candidates(&EditSettings {
            side: 256,
            fps: 10,
            quality: 45,
            ..EditSettings::default()
        });
        assert_eq!(compact[0], (256, 10, 45));
        assert!(
            compact
                .iter()
                .all(|preset| preset.0 <= 256 && preset.1 <= 10 && preset.2 <= 45)
        );
        assert!(compact.len() > 4);

        let custom = quality_candidates(&EditSettings {
            side: 512,
            fps: 8,
            quality: 62,
            ..EditSettings::default()
        });
        assert!(custom.iter().all(|preset| preset.1 <= 8 && preset.2 <= 62));
        assert!(!custom.iter().any(|preset| preset.1 > 8));
    }

    #[test]
    fn ffmpeg_timeout_grows_with_duration_up_to_the_cap() {
        assert_eq!(ffmpeg_timeout(5.0), FFMPEG_TIMEOUT);
        assert_eq!(ffmpeg_timeout(60.0), Duration::from_secs(90));
        assert_eq!(ffmpeg_timeout(500.0), Duration::from_secs(180));
    }

    #[test]
    fn ffmpeg_conversion_applies_the_editor_edits() {
        let probe = Command::new("ffmpeg").arg("-version").output();
        if !probe.is_ok_and(|output| output.status.success()) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.mp4");
        let generated = Command::new("ffmpeg")
            .args([
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=320x240:rate=10:duration=2",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=2",
                "-c:v",
                "mpeg4",
                "-q:v",
                "5",
                "-c:a",
                "aac",
            ])
            .arg(&source)
            .status();
        if !generated.is_ok_and(|status| status.success()) {
            return;
        }
        let visual = fs::read(&source).unwrap();
        let job = ConversionJob {
            id: "edit-test".into(),
            visual_name: "source.mp4".into(),
            visual_mime: "video/mp4".into(),
            visual,
            audio_name: None,
            audio_mime: None,
            audio: Vec::new(),
            seconds: 1.0,
            pack: String::new(),
            author: String::new(),
            edit: EditSettings {
                start: 0.5,
                crop_x: 0.25,
                crop_y: 0.75,
                zoom: 2.0,
                fit: false,
                audio_start: 0.25,
                volume: 0.5,
                mute: false,
                side: 256,
                fps: 10,
                quality: 50,
            },
            started_at: Instant::now(),
        };
        let media = convert(&job).unwrap();
        assert_eq!(media.seconds, 1.0);
        assert_eq!(media.mime, "audio/m4a");
        let webp = decode_base64(&media.webp_base64).unwrap();
        let audio = decode_base64(&media.ogg_base64).unwrap();
        assert_eq!(&webp[..4], b"RIFF");
        assert_eq!(&webp[8..12], b"WEBP");
        assert!(webp.len() <= MAX_STICKER_BYTES);
        assert!(!audio.is_empty());
        assert!(audio.len() <= MAX_AUDIO_BYTES);
    }

    #[test]
    fn ffmpeg_conversion_falls_back_to_silence_for_a_video_without_audio() {
        let probe = Command::new("ffmpeg").arg("-version").output();
        if !probe.is_ok_and(|output| output.status.success()) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("silent.mp4");
        let generated = Command::new("ffmpeg")
            .args([
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=160x120:rate=10:duration=1",
                "-c:v",
                "mpeg4",
                "-q:v",
                "5",
            ])
            .arg(&source)
            .status();
        if !generated.is_ok_and(|status| status.success()) {
            return;
        }
        let visual = fs::read(&source).unwrap();
        let job = ConversionJob {
            id: "silent-video-test".into(),
            visual_name: "silent.mp4".into(),
            visual_mime: "video/mp4".into(),
            visual,
            audio_name: None,
            audio_mime: None,
            audio: Vec::new(),
            seconds: 1.0,
            pack: String::new(),
            author: String::new(),
            edit: EditSettings::default(),
            started_at: Instant::now(),
        };
        let media = convert(&job).unwrap();
        assert_eq!(media.mime, "audio/m4a");
        let audio = decode_base64(&media.ogg_base64).unwrap();
        assert!(
            audio.len() > 16,
            "a silent video should still produce an audio track"
        );
        assert!(audio.len() <= MAX_AUDIO_BYTES);
    }

    #[test]
    fn convert_refuses_an_unsafe_job_id_before_touching_the_filesystem() {
        let mut jobs = ConversionJobs::default();
        assert!(jobs.begin(ConversionJobInput {
            id: "x1".into(),
            visual_name: "clip.mp4".into(),
            visual_mime: "video/mp4".into(),
            audio_name: None,
            audio_mime: None,
            seconds: 1.0,
            pack: String::new(),
            author: String::new(),
            edit: EditSettings::default(),
        }));
        let mut job = jobs.finish("x1").unwrap();
        job.id = "../escape".to_string();
        let error = convert(&job).unwrap_err().to_string();
        assert!(error.contains("unsupported sticker job id"), "{error}");
    }
}
