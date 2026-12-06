use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::Value;

pub const MESSAGE_HANDLER: &str = "oxidezapSoundSticker";
pub const INJECTED_SCRIPT: &str = include_str!("sound_sticker_script.js");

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
}

#[derive(Debug)]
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
    pub fn begin(&mut self, input: ConversionJobInput) {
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
            },
        );
    }

    pub fn add_chunk(&mut self, id: &str, field: &str, data: &str) -> Option<()> {
        let job = self.jobs.get_mut(id)?;
        let bytes = STANDARD.decode(data).ok()?;
        match field {
            "visual" => job.visual.extend_from_slice(&bytes),
            "audio" => job.audio.extend_from_slice(&bytes),
            _ => return None,
        }
        Some(())
    }

    pub fn finish(&mut self, id: &str) -> Option<ConversionJob> {
        self.jobs.remove(id)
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

pub fn parse_message(message: &str) -> Option<PageMessage> {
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
            id: field(&value, "id")?,
            visual_name: field(&value, "visualName")?,
            visual_mime: field(&value, "visualMime").unwrap_or_default(),
            audio_name: field(&value, "audioName"),
            audio_mime: field(&value, "audioMime"),
            seconds: value.get("seconds")?.as_f64()?,
            pack: field(&value, "pack").unwrap_or_default(),
            author: field(&value, "author").unwrap_or_default(),
        }),
        "convert-chunk" => Some(PageMessage::ConvertChunk {
            id: field(&value, "id")?,
            field: field(&value, "field")?,
            data: field(&value, "data")?,
        }),
        "convert-end" => Some(PageMessage::ConvertEnd {
            id: field(&value, "id")?,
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

fn run_ffmpeg(args: &[String]) -> Result<()> {
    let output = Command::new("ffmpeg")
        .args(args)
        .output()
        .context("could not run ffmpeg (install it to create sound stickers)")?;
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
    let dir = std::env::temp_dir().join(format!("oxidezap-sticker-{}", job.id));
    fs::create_dir_all(&dir).context("could not create the sticker work directory")?;
    let visual_path = dir.join(format!("visual.{visual_ext}"));
    fs::write(&visual_path, &job.visual)?;

    let seconds = job.seconds.clamp(0.3, 60.0);
    let mut video_args = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
    ];
    if is_image(&job.visual_mime, &visual_ext) && visual_ext != "gif" && visual_ext != "webp" {
        video_args.push("-loop".into());
        video_args.push("1".into());
    }
    video_args.push("-i".into());
    video_args.push(visual_path.to_string_lossy().into_owned());
    video_args.push("-map".into());
    video_args.push("0:v:0".into());
    video_args.push("-vf".into());
    video_args.push("fps=12,scale=512:512:flags=lanczos".into());
    video_args.push("-t".into());
    video_args.push(seconds.to_string());
    video_args.push("-c:v".into());
    video_args.push("libwebp_anim".into());
    video_args.push("-quality".into());
    video_args.push("62".into());
    video_args.push("-loop".into());
    video_args.push("0".into());
    let webp_path = dir.join("sticker.webp");
    video_args.push(webp_path.to_string_lossy().into_owned());
    run_ffmpeg(&video_args)?;

    let ogg_path = dir.join("sticker.m4a");
    let mut audio_args = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
    ];
    let audio_path = if job.audio.is_empty() {
        if is_image(&job.visual_mime, &visual_ext) {
            audio_args.push("-f".into());
            audio_args.push("lavfi".into());
            audio_args.push("-i".into());
            audio_args.push("anullsrc=r=48000:cl=mono".into());
            None
        } else {
            audio_args.push("-i".into());
            audio_args.push(visual_path.to_string_lossy().into_owned());
            Some(visual_path.clone())
        }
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
        audio_args.push("-i".into());
        audio_args.push(path.to_string_lossy().into_owned());
        Some(path)
    };
    let _ = audio_path;
    audio_args.push("-vn".into());
    audio_args.push("-ac".into());
    audio_args.push("1".into());
    audio_args.push("-ar".into());
    audio_args.push("48000".into());
    audio_args.push("-c:a".into());
    audio_args.push("aac".into());
    audio_args.push("-b:a".into());
    audio_args.push("48k".into());
    audio_args.push("-t".into());
    audio_args.push(seconds.to_string());
    audio_args.push(ogg_path.to_string_lossy().into_owned());
    run_ffmpeg(&audio_args)?;

    Ok(ConvertedMedia {
        webp_base64: encode_base64(&fs::read(&webp_path)?),
        ogg_base64: encode_base64(&fs::read(&ogg_path)?),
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

pub fn work_directory(id: &str) -> PathBuf {
    std::env::temp_dir().join(format!("oxidezap-sticker-{id}"))
}

pub fn cleanup(id: &str) {
    let _ = fs::remove_dir_all(work_directory(id));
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
}
