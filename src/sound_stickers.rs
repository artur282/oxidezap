use serde_json::Value;

pub const MESSAGE_HANDLER: &str = "oxidezapSoundSticker";
pub const INJECTED_SCRIPT: &str = include_str!("sound_sticker_script.js");

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    pub level: String,
    pub event: String,
    pub message: Option<String>,
}

pub fn parse_report(message: &str) -> Option<Report> {
    let value: Value = serde_json::from_str(message).ok()?;
    let level = value.get("level")?.as_str()?.to_owned();
    let event = value.get("event")?.as_str()?.to_owned();
    let message = value
        .get("data")
        .and_then(|data| data.get("message"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    Some(Report {
        level,
        event,
        message,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_parser_reads_errors_and_rejects_garbage() {
        let report =
            parse_report(r#"{"level":"error","event":"failed","data":{"message":"No frames"}}"#)
                .unwrap();
        assert_eq!(report.level, "error");
        assert_eq!(report.event, "failed");
        assert_eq!(report.message.as_deref(), Some("No frames"));
        assert!(parse_report("not json").is_none());
        assert!(parse_report(r#"{"level":"info"}"#).is_none());
        assert_eq!(
            parse_report(r#"{"level":"info","event":"sent","data":null}"#)
                .unwrap()
                .message,
            None
        );
    }

    #[test]
    fn injected_script_exposes_the_runtime_api_and_the_page_button() {
        assert!(INJECTED_SCRIPT.contains("window.__oxidezapSoundSticker"));
        assert!(INJECTED_SCRIPT.contains("API.run = async"));
        assert!(INJECTED_SCRIPT.contains("sound_stickers_creation_enabled"));
        assert!(INJECTED_SCRIPT.contains("stickerAudio"));
        assert!(INJECTED_SCRIPT.contains("oxidezap-sound-sticker-button"));
    }
}
