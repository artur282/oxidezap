use url::Url;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkAction {
    /// Stay inside the WebKit view.
    Allow,
    /// Hand the URL to the desktop's default handler.
    External(String),
    /// A `whatsapp://` URL that must be translated and loaded in the app.
    WhatsApp(String),
    /// Cancel the request without loading it or handing it to the desktop.
    Ignore,
}

fn safe_data_url(raw: &str) -> bool {
    let Some((_, rest)) = raw.split_once(':') else {
        return false;
    };
    let header = rest.split(',').next().unwrap_or_default();
    let mime = header
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    (mime.starts_with("image/")
        || mime.starts_with("video/")
        || mime.starts_with("audio/")
        || mime == "application/pdf")
        && !mime.contains("svg")
}

fn whatsapp_blob_url(raw: &str) -> bool {
    let Some((_, inner)) = raw.split_once(':') else {
        return false;
    };
    let Ok(url) = Url::parse(inner.trim()) else {
        return false;
    };
    url.scheme() == "https"
        && url
            .host_str()
            .is_some_and(|host| is_whatsapp_host(host) || is_internal_url(inner.trim()))
}

pub fn classify(raw: &str) -> LinkAction {
    let raw = raw.trim();
    if raw.is_empty() {
        return LinkAction::Allow;
    }
    let Ok(url) = Url::parse(raw) else {
        return LinkAction::Allow;
    };

    match url.scheme() {
        "http" | "https" => {
            let host = url.host_str().unwrap_or_default();
            if url.scheme() == "https" && is_whatsapp_host(host) {
                LinkAction::Allow
            } else {
                LinkAction::External(raw.to_string())
            }
        }
        "mailto" | "tel" => LinkAction::External(raw.to_string()),
        "whatsapp" => match whatsapp_to_web(raw) {
            Some(web) => LinkAction::WhatsApp(web),
            None => LinkAction::Ignore,
        },
        "blob" if whatsapp_blob_url(raw) => LinkAction::Allow,
        "data" if safe_data_url(raw) => LinkAction::Allow,
        "about" if raw.eq_ignore_ascii_case("about:blank") => LinkAction::Allow,
        _ => LinkAction::Ignore,
    }
}

/// WhatsApp background/utility pages live on `whatsapp.net` (for example
/// `flows.whatsapp.net/flows/cache_management/`). They must not open a system
/// browser tab or replace the chat view; new-window requests for them are
/// ignored.
pub fn is_internal_url(raw: &str) -> bool {
    let Ok(url) = Url::parse(raw.trim()) else {
        return false;
    };
    if url.scheme() != "https" {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    host == "whatsapp.net" || host.ends_with(".whatsapp.net")
}

pub fn is_whatsapp_host(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    host == "whatsapp.com"
        || host.ends_with(".whatsapp.com")
        || host == "wa.me"
        || host.ends_with(".wa.me")
}

pub fn whatsapp_to_web(raw: &str) -> Option<String> {
    let url = Url::parse(raw).ok()?;
    if url.scheme() != "whatsapp" {
        return None;
    }

    match url.host_str()? {
        "send" => {
            let mut phone = None;
            let mut text = None;
            for (key, value) in url.query_pairs() {
                match key.as_ref() {
                    "phone" => phone = Some(value.into_owned()),
                    "text" => text = Some(value.into_owned()),
                    _ => {}
                }
            }
            let phone = phone?;
            let mut target = Url::parse("https://web.whatsapp.com/send").ok()?;
            target.query_pairs_mut().append_pair("phone", &phone);
            if let Some(text) = text {
                target.query_pairs_mut().append_pair("text", &text);
            }
            Some(target.to_string())
        }
        "chat" => {
            let code = url
                .query_pairs()
                .find(|(key, _)| key == "code")
                .map(|(_, value)| value.into_owned())?;
            if code.is_empty() {
                return None;
            }
            let mut target = Url::parse("https://chat.whatsapp.com/").ok()?;
            target.path_segments_mut().ok()?.push(&code);
            Some(target.to_string())
        }
        _ => None,
    }
}

pub fn open_external(url: &str) {
    if let Err(error) = open::that_detached(url) {
        tracing::warn!(%url, %error, "could not open the external URL");
    }
}

/// What to do when a page asks WebKit for a new window. A new window would be
/// an unmanaged WebView without the app's permission, download and geometry
/// handlers, so the policy must always cancel it and act on the existing view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NewWindowAction {
    Ignore,
    LoadInView(String),
    OpenExternal(String),
}

pub fn new_window_action(raw: &str) -> NewWindowAction {
    let raw = raw.trim();
    if is_internal_url(raw) {
        return NewWindowAction::Ignore;
    }
    match classify(raw) {
        LinkAction::Allow => {
            let Ok(url) = Url::parse(raw) else {
                return NewWindowAction::Ignore;
            };
            if matches!(url.scheme(), "http" | "https") {
                NewWindowAction::LoadInView(raw.to_string())
            } else {
                NewWindowAction::Ignore
            }
        }
        LinkAction::External(url) => NewWindowAction::OpenExternal(url),
        LinkAction::WhatsApp(url) => NewWindowAction::LoadInView(url),
        LinkAction::Ignore => NewWindowAction::Ignore,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whatsapp_domains_stay_in_the_app() {
        assert_eq!(classify("https://web.whatsapp.com/"), LinkAction::Allow);
        assert_eq!(classify("https://wa.me/5491100000000"), LinkAction::Allow);
        assert_eq!(classify("https://chat.whatsapp.com/abc"), LinkAction::Allow);
    }

    #[test]
    fn unrelated_links_open_externally() {
        assert_eq!(
            classify("https://example.com/article"),
            LinkAction::External("https://example.com/article".to_string())
        );
        assert_eq!(
            classify("mailto:hi@example.com"),
            LinkAction::External("mailto:hi@example.com".to_string())
        );
        assert_eq!(
            classify("tel:+123456"),
            LinkAction::External("tel:+123456".to_string())
        );
    }

    #[test]
    fn whatsapp_protocol_urls_are_translated() {
        assert_eq!(
            classify("whatsapp://send?phone=5491100000000&text=hello"),
            LinkAction::WhatsApp(
                "https://web.whatsapp.com/send?phone=5491100000000&text=hello".to_string()
            )
        );
        assert_eq!(
            classify("whatsapp://chat?code=abc123"),
            LinkAction::WhatsApp("https://chat.whatsapp.com/abc123".to_string())
        );
    }

    #[test]
    fn whatsapp_net_utility_pages_are_internal() {
        assert!(is_internal_url(
            "https://flows.whatsapp.net/flows/cache_management/"
        ));
        assert!(is_internal_url("https://mmg.whatsapp.net/file"));
        assert!(!is_internal_url("http://flows.whatsapp.net/"));
        assert!(!is_internal_url("https://web.whatsapp.com/"));
        assert!(!is_internal_url("https://wa.me/5491100000000"));
        assert!(!is_internal_url("https://evilwhatsapp.net/"));
        assert!(!is_internal_url("https://whatsapp.net.evil.test/"));
    }

    #[test]
    fn dangerous_and_unknown_schemes_are_ignored() {
        for url in [
            "ftp://example.com/file",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "smb://host/share",
            "data:text/html,<script>alert(1)</script>",
            "data:image/svg+xml,<svg/>",
            "about:srcdoc",
            "whatsapp://unknown?x=1",
            "whatsapp://chat?code=",
        ] {
            assert_eq!(classify(url), LinkAction::Ignore, "{url}");
        }
        assert_eq!(classify("data:image/png;base64,AAAA"), LinkAction::Allow);
        assert_eq!(classify("about:blank"), LinkAction::Allow);
        assert_eq!(
            classify("https://web.whatsapp.com.evil.test/"),
            LinkAction::External("https://web.whatsapp.com.evil.test/".to_string())
        );
        assert_eq!(
            classify("http://web.whatsapp.com/"),
            LinkAction::External("http://web.whatsapp.com/".to_string())
        );
        assert_eq!(
            classify("https://example.com/a"),
            LinkAction::External("https://example.com/a".to_string())
        );
    }

    #[test]
    fn blob_urls_must_come_from_whatsapp() {
        assert_eq!(
            classify("blob:https://web.whatsapp.com/1234"),
            LinkAction::Allow
        );
        assert_eq!(
            classify("blob:https://example.com/1234"),
            LinkAction::Ignore
        );
        assert_eq!(
            classify("blob:http://web.whatsapp.com/1234"),
            LinkAction::Ignore
        );
    }

    #[test]
    fn whatsapp_chat_code_is_percent_encoded() {
        let LinkAction::WhatsApp(url) = classify("whatsapp://chat?code=abc/def?x=1") else {
            panic!("expected a translated chat url");
        };
        assert!(url.starts_with("https://chat.whatsapp.com/"), "{url}");
        assert!(!url.contains('?') && !url.contains('#'), "{url}");
        let parsed = Url::parse(&url).unwrap();
        assert_eq!(parsed.host_str(), Some("chat.whatsapp.com"));
        assert_eq!(parsed.query(), None);
        assert_eq!(parsed.fragment(), None);
    }

    #[test]
    fn malformed_urls_do_not_crash() {
        assert_eq!(classify(""), LinkAction::Allow);
        assert_eq!(classify("not a url"), LinkAction::Allow);
    }

    #[test]
    fn new_windows_are_canceled_instead_of_creating_unmanaged_views() {
        assert_eq!(
            new_window_action("https://flows.whatsapp.net/flows/cache_management/"),
            NewWindowAction::Ignore
        );
        assert_eq!(
            new_window_action("blob:https://web.whatsapp.com/1234"),
            NewWindowAction::Ignore
        );
        assert_eq!(new_window_action("not a url"), NewWindowAction::Ignore);
    }

    #[test]
    fn new_windows_are_handled_in_the_existing_view() {
        assert_eq!(
            new_window_action("https://web.whatsapp.com/send?phone=5491100000000"),
            NewWindowAction::LoadInView(
                "https://web.whatsapp.com/send?phone=5491100000000".to_string()
            )
        );
        assert_eq!(
            new_window_action("whatsapp://send?phone=5491100000000"),
            NewWindowAction::LoadInView(
                "https://web.whatsapp.com/send?phone=5491100000000".to_string()
            )
        );
        assert_eq!(
            new_window_action("https://example.com/article"),
            NewWindowAction::OpenExternal("https://example.com/article".to_string())
        );
    }
}
