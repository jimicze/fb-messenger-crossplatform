# Automatic Link Preview Enrichment Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Automatically add rich preview cards (title, domain, optional thumbnail/description) for external links in Messenger messages when Messenger only rendered a bare fallback hostname or no preview at all.

**Architecture:** An injected `LINK_PREVIEW_SCRIPT` scans `[role="article"]` message nodes, detects external links without a native rich preview (including E2EE fallback `Open attachment` anchors), and invokes a new `fetch_link_preview` Tauri command. The Rust service validates the URL against SSRF targets, fetches oEmbed or Open Graph metadata and a bounded thumbnail, and returns JSON; JS injects a React-safe card DOM node and hides the domain-only fallback.

**Tech Stack:** Rust 2021 / Tauri v2, `reqwest` 0.13 (rustls), `url`, `serde_json`, `base64`, `tokio`; vanilla injected JavaScript/CSS; existing Tauri ACL scanner tests.

---

## File Structure

- `src-tauri/Cargo.toml` — add direct `reqwest`, `rustls`, `base64`, and `tokio` dependencies for the preview fetcher.
- `src-tauri/src/services/mod.rs` — expose `pub mod link_preview;`.
- `src-tauri/src/services/link_preview.rs` (new) — URL/SSRF validation, public-only DNS resolver, bounded HTTP client, oEmbed/Open Graph parsing, image validation, and `fetch_link_preview`.
- `src-tauri/src/commands.rs` — async `fetch_link_preview` Tauri command wrapper.
- `src-tauri/src/lib.rs` — register the command, add `LINK_PREVIEW_SCRIPT`, wire it into the main window, update scripts log string, and add source-level tests.
- `src-tauri/build.rs` — add `fetch_link_preview` to `AppManifest::commands`.
- `src-tauri/capabilities/default.json` — grant `allow-fetch-link-preview` locally.
- `src-tauri/capabilities/remote-webview.json` — grant `allow-fetch-link-preview` to remote messenger.com / facebook.com pages.
- `.opencode/PROGRESS.md`, `.opencode/LEARNINGS.md`, `.opencode/MEMORY.md`, `.opencode/INDEX.md` — final memory update per `AGENTS.md`.

---

### Task 1: Rust link preview metadata service

**Files:**
- Modify: `src-tauri/Cargo.toml`
- Modify: `src-tauri/src/services/mod.rs`
- Create: `src-tauri/src/services/link_preview.rs`

- [ ] **Step 1: Create the failing test module for the new service**

Create `src-tauri/src/services/link_preview.rs` with only this content:

```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_only_public_http_urls_on_default_ports() {
        assert!(validate_public_url("https://www.youtube.com/watch?v=abc").is_ok());
        assert!(validate_public_url("http://example.com/path").is_ok());
    }

    #[test]
    fn rejects_unsafe_schemes_credentials_ports_and_hosts() {
        for bad in [
            "",
            "not a url",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "ftp://example.com/file",
            "https://user:pass@example.com/",
            "https://example.com:8443/",
            "http://localhost/",
            "http://127.0.0.1/",
            "http://10.0.0.1/",
            "http://192.168.1.1/",
            "http://172.16.0.1/",
            "http://169.254.169.254/latest/meta-data/",
            "http://100.64.0.1/",
            "http://[::1]/",
            "http://[fc00::1]/",
            "http://[fe80::1]/",
            "http://[::ffff:127.0.0.1]/",
        ] {
            assert!(validate_public_url(bad).is_err(), "should reject {bad}");
        }
    }

    #[test]
    fn parses_open_graph_and_falls_back_to_title_and_description() {
        let html = r#"<html><head>
            <title>Fallback &amp; Title</title>
            <meta name="description" content="Plain desc">
            <meta content="https://cdn.example.com/img.jpg?a=1&amp;b=2" property="og:image">
            <meta property="og:title" content="OG &amp; Title">
            <meta property="og:description" content="OG desc">
            <meta property="og:site_name" content="Example">
        </head></html>"#;
        let meta = parse_html_meta(html);
        assert_eq!(meta.title.as_deref(), Some("OG & Title"));
        assert_eq!(meta.description.as_deref(), Some("OG desc"));
        assert_eq!(
            meta.image.as_deref(),
            Some("https://cdn.example.com/img.jpg?a=1&b=2")
        );
        assert_eq!(meta.site_name.as_deref(), Some("Example"));

        let fallback = r#"<html><head><title>Only Title</title><meta name="description" content="Only desc"></head></html>"#;
        let meta = parse_html_meta(fallback);
        assert_eq!(meta.title.as_deref(), Some("Only Title"));
        assert_eq!(meta.description.as_deref(), Some("Only desc"));
        assert_eq!(meta.image, None);
    }

    #[test]
    fn oembed_provider_detection_and_request_urls() {
        let yt = Url::parse("https://www.youtube.com/watch?v=VCc0MMd1SWw").unwrap();
        assert_eq!(oembed_provider_for(&yt), Some(OEmbedProvider::YouTube));
        let built = build_oembed_url(OEmbedProvider::YouTube, &yt);
        assert!(built.starts_with("https://www.youtube.com/oembed?url="));
        assert!(built.contains("VCc0MMd1SWw"));
        assert!(built.ends_with("&format=json"));

        let vimeo = Url::parse("https://vimeo.com/123456").unwrap();
        assert_eq!(oembed_provider_for(&vimeo), Some(OEmbedProvider::Vimeo));
        let tiktok = Url::parse("https://www.tiktok.com/@user/video/123").unwrap();
        assert_eq!(oembed_provider_for(&tiktok), Some(OEmbedProvider::TikTok));
        let other = Url::parse("https://example.com/article").unwrap();
        assert_eq!(oembed_provider_for(&other), None);
    }

    #[test]
    fn parses_oembed_json_fields_and_rejects_missing_title() {
        let json: serde_json::Value = serde_json::from_str(
            r#"{"title":"Video Title","author_name":"Channel","provider_name":"YouTube","thumbnail_url":"https://i.ytimg.com/vi/x/hqdefault.jpg"}"#,
        )
        .unwrap();
        let meta = parse_oembed_meta(&json).unwrap();
        assert_eq!(meta.title, "Video Title");
        assert_eq!(meta.author.as_deref(), Some("Channel"));
        assert_eq!(meta.provider_name.as_deref(), Some("YouTube"));
        assert_eq!(
            meta.thumbnail_url.as_deref(),
            Some("https://i.ytimg.com/vi/x/hqdefault.jpg")
        );
        let empty: serde_json::Value = serde_json::from_str(r#"{}"#).unwrap();
        assert!(parse_oembed_meta(&empty).is_none());
    }

    #[test]
    fn validates_image_mime_and_magic_bytes() {
        let png = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0];
        assert_eq!(detect_image_mime("image/png", &png), Some("image/png"));
        assert_eq!(detect_image_mime("image/png", b"not a png"), None);
        let jpg = [0xff, 0xd8, 0xff, 0xe0];
        assert_eq!(
            detect_image_mime("image/jpeg; charset=binary", &jpg),
            Some("image/jpeg")
        );
        assert_eq!(detect_image_mime("image/gif", b"GIF89a"), None);
        let webp = b"RIFF1234WEBP";
        assert_eq!(detect_image_mime("image/webp", webp), Some("image/webp"));
    }

    #[test]
    fn normalizes_and_truncates_text_fields() {
        assert_eq!(normalize_text("  A\n\tB  ", 200), "A B");
        assert_eq!(normalize_text("abcdef", 3), "abc");
        assert_eq!(decode_html_entities("A &amp; B &#39;x&#x27; &lt;y&gt;"), "A & B 'x' <y>");
    }

    #[test]
    fn rejects_private_ips_and_allows_public_ips() {
        assert!(is_public_ip("8.8.8.8".parse().unwrap()));
        assert!(is_public_ip("2606:4700:4700::1111".parse().unwrap()));
        assert!(!is_public_ip("192.168.0.1".parse().unwrap()));
        assert!(!is_public_ip("169.254.169.254".parse().unwrap()));
        assert!(!is_public_ip("::1".parse().unwrap()));
        assert!(!is_public_ip("::ffff:192.168.0.1".parse().unwrap()));
    }
}
```

- [ ] **Step 2: Wire dependencies/module and run the focused test to verify failure**

Modify `src-tauri/Cargo.toml` dependency list by adding these entries after `tauri-plugin-dialog = "2.0.0-beta.0"`:

```toml
reqwest = { version = "0.13", default-features = false, features = ["json", "stream", "rustls-no-provider"] }
rustls = { version = "0.23", default-features = false, features = ["ring"] }
base64 = "0.22"
tokio = { version = "1", features = ["net"] }
```

Modify `src-tauri/src/services/mod.rs` to add:

```rust
pub mod link_preview;
```

Run:

```bash
cd src-tauri && cargo test services::link_preview::tests --lib
```

Expected: FAIL to compile with errors such as `cannot find function validate_public_url in this scope` (the test module exists before the implementation).

- [ ] **Step 3: Implement the full service**

Prepend the following implementation **above** the existing `#[cfg(test)] mod tests` block in `src-tauri/src/services/link_preview.rs`:

```rust
//! External link metadata fetcher for injected preview cards.
//!
//! Runs on the Rust side because the WebView cannot read cross-origin pages
//! due to CORS. Only public http(s) targets are allowed; redirects, DNS,
//! timeouts, body sizes, and image MIME types are strictly bounded because
//! this command is callable from remote messenger.com content.

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::OnceLock;
use std::time::Duration;
use url::{Host, Url};

const MAX_HTML_BYTES: usize = 512 * 1024;
const MAX_JSON_BYTES: usize = 128 * 1024;
const MAX_IMAGE_BYTES: usize = 1024 * 1024;
const MAX_REDIRECTS: usize = 4;
const MAX_TITLE_CHARS: usize = 200;
const MAX_DESCRIPTION_CHARS: usize = 300;
const MAX_SITE_NAME_CHARS: usize = 80;
const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/136.0.0.0 Safari/537.36";

/// Link preview payload returned to the injected JS card renderer.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LinkPreview {
    pub url: String,
    pub title: String,
    pub description: Option<String>,
    pub site_name: Option<String>,
    pub image_data_url: Option<String>,
    pub provider: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct HtmlMeta {
    title: Option<String>,
    description: Option<String>,
    image: Option<String>,
    site_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct OEmbedMeta {
    title: String,
    author: Option<String>,
    provider_name: Option<String>,
    thumbnail_url: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OEmbedProvider {
    YouTube,
    Vimeo,
    TikTok,
    SoundCloud,
    Spotify,
}

impl OEmbedProvider {
    fn name(self) -> &'static str {
        match self {
            Self::YouTube => "youtube",
            Self::Vimeo => "vimeo",
            Self::TikTok => "tiktok",
            Self::SoundCloud => "soundcloud",
            Self::Spotify => "spotify",
        }
    }

    fn display_name(self) -> &'static str {
        match self {
            Self::YouTube => "YouTube",
            Self::Vimeo => "Vimeo",
            Self::TikTok => "TikTok",
            Self::SoundCloud => "SoundCloud",
            Self::Spotify => "Spotify",
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum ContentKind {
    Html,
    Json,
    Image,
}

impl ContentKind {
    fn accept_header(self) -> &'static str {
        match self {
            Self::Html => "text/html,application/xhtml+xml;q=0.9,*/*;q=0.1",
            Self::Json => "application/json,text/javascript;q=0.9,*/*;q=0.1",
            Self::Image => "image/jpeg,image/png,image/webp;q=0.9,*/*;q=0.1",
        }
    }

    fn accepts(self, content_type: &str) -> bool {
        let ct = content_type.to_ascii_lowercase();
        match self {
            Self::Html => {
                ct.contains("text/html") || ct.contains("application/xhtml+xml")
            }
            Self::Json => {
                ct.contains("json")
                    || ct.contains("javascript")
                    || ct.contains("text/plain")
            }
            Self::Image => {
                ct.starts_with("image/jpeg")
                    || ct.starts_with("image/jpg")
                    || ct.starts_with("image/png")
                    || ct.starts_with("image/webp")
            }
        }
    }
}

/// Fetch oEmbed or Open Graph metadata for a URL.
pub async fn fetch_link_preview(raw_url: &str) -> Result<LinkPreview, String> {
    let url = validate_public_url(raw_url)?;
    if let Some(preview) = fetch_oembed(&url).await {
        return Ok(preview);
    }
    fetch_opengraph(&url).await
}

async fn fetch_oembed(url: &Url) -> Option<LinkPreview> {
    let provider = oembed_provider_for(url)?;
    let endpoint = Url::parse(&build_oembed_url(provider, url)).ok()?;
    let (_final_url, _ct, bytes) = get_limited(endpoint, MAX_JSON_BYTES, ContentKind::Json)
        .await
        .ok()?;
    let json: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let meta = parse_oembed_meta(&json)?;
    let image_data_url = match meta.thumbnail_url.as_deref() {
        Some(raw) => match Url::parse(raw) {
            Ok(image_url) => fetch_image_data_url(image_url).await,
            Err(_) => None,
        },
        None => None,
    };
    Some(LinkPreview {
        url: url.to_string(),
        title: meta.title,
        description: meta.author,
        site_name: meta
            .provider_name
            .or_else(|| Some(provider.display_name().to_string())),
        image_data_url,
        provider: format!("{}_oembed", provider.name()),
    })
}

async fn fetch_opengraph(url: &Url) -> Result<LinkPreview, String> {
    let (final_url, _ct, bytes) = get_limited(url.clone(), MAX_HTML_BYTES, ContentKind::Html).await?;
    let html = String::from_utf8_lossy(&bytes);
    let meta = parse_html_meta(&html);
    let host = url.host_str().unwrap_or("");
    let fallback_title = host.trim_start_matches("www.").to_string();
    let title = meta
        .title
        .filter(|s| !s.is_empty())
        .or_else(|| meta.site_name.clone().filter(|s| !s.is_empty()))
        .unwrap_or(fallback_title);
    let image_data_url = match meta.image.as_deref() {
        Some(raw) => match final_url.join(raw) {
            Ok(image_url) => fetch_image_data_url(image_url).await,
            Err(_) => None,
        },
        None => None,
    };
    Ok(LinkPreview {
        url: url.to_string(),
        title,
        description: meta.description,
        site_name: meta
            .site_name
            .or_else(|| url.host_str().map(|h| h.trim_start_matches("www.").to_string())),
        image_data_url,
        provider: "opengraph".to_string(),
    })
}

async fn fetch_image_data_url(url: Url) -> Option<String> {
    let (_final_url, content_type, bytes) =
        get_limited(url, MAX_IMAGE_BYTES, ContentKind::Image).await.ok()?;
    let mime = detect_image_mime(&content_type, &bytes)?;
    Some(format!(
        "data:{mime};base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&bytes)
    ))
}

fn parse_oembed_meta(json: &serde_json::Value) -> Option<OEmbedMeta> {
    let title_raw = json.get("title")?.as_str()?;
    let title = normalize_text(title_raw, MAX_TITLE_CHARS);
    if title.is_empty() {
        return None;
    }
    let author = json
        .get("author_name")
        .and_then(|v| v.as_str())
        .map(|s| normalize_text(s, MAX_DESCRIPTION_CHARS))
        .filter(|s| !s.is_empty());
    let provider_name = json
        .get("provider_name")
        .and_then(|v| v.as_str())
        .map(|s| normalize_text(s, MAX_SITE_NAME_CHARS))
        .filter(|s| !s.is_empty());
    let thumbnail_url = json
        .get("thumbnail_url")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Some(OEmbedMeta {
        title,
        author,
        provider_name,
        thumbnail_url,
    })
}

fn oembed_provider_for(url: &Url) -> Option<OEmbedProvider> {
    let host = url.host_str()?.to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host);
    if host == "youtube.com" || host == "m.youtube.com" || host == "youtu.be" {
        return Some(OEmbedProvider::YouTube);
    }
    if host == "vimeo.com" || host.ends_with(".vimeo.com") {
        return Some(OEmbedProvider::Vimeo);
    }
    if host == "tiktok.com" || host.ends_with(".tiktok.com") {
        return Some(OEmbedProvider::TikTok);
    }
    if host == "soundcloud.com" || host.ends_with(".soundcloud.com") {
        return Some(OEmbedProvider::SoundCloud);
    }
    if host == "open.spotify.com" {
        return Some(OEmbedProvider::Spotify);
    }
    None
}

fn build_oembed_url(provider: OEmbedProvider, url: &Url) -> String {
    let encoded: String =
        url::form_urlencoded::byte_serialize(url.as_str().as_bytes()).collect();
    match provider {
        OEmbedProvider::YouTube => {
            format!("https://www.youtube.com/oembed?url={encoded}&format=json")
        }
        OEmbedProvider::Vimeo => format!("https://vimeo.com/api/oembed.json?url={encoded}"),
        OEmbedProvider::TikTok => format!("https://www.tiktok.com/oembed?url={encoded}"),
        OEmbedProvider::SoundCloud => {
            format!("https://soundcloud.com/oembed?format=json&url={encoded}")
        }
        OEmbedProvider::Spotify => format!("https://open.spotify.com/oembed?url={encoded}"),
    }
}

/// Validate that `raw` is an absolute public http(s) URL on a default port
/// without credentials. Domain names are additionally filtered at DNS
/// resolution time by `PublicDnsResolver`.
pub(crate) fn validate_public_url(raw: &str) -> Result<Url, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty url".to_string());
    }
    let parsed = Url::parse(trimmed).map_err(|_| "invalid url".to_string())?;
    match parsed.scheme() {
        "http" | "https" => {}
        _ => return Err("unsupported url scheme".to_string()),
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("credentials not allowed".to_string());
    }
    let host = parsed.host().ok_or_else(|| "missing host".to_string())?;
    match host {
        Host::Ipv4(ip) => {
            if !is_public_ipv4(ip) {
                return Err("non-public address".to_string());
            }
        }
        Host::Ipv6(ip) => {
            if !is_public_ipv6(ip) {
                return Err("non-public address".to_string());
            }
        }
        Host::Domain(domain) => {
            let normalized = domain.trim_end_matches('.').to_ascii_lowercase();
            if normalized.is_empty()
                || normalized == "localhost"
                || normalized.ends_with(".localhost")
                || normalized.ends_with(".local")
                || !normalized.contains('.')
            {
                return Err("non-public host".to_string());
            }
        }
    }
    match (parsed.scheme(), parsed.port()) {
        ("http", None | Some(80)) | ("https", None | Some(443)) => {}
        _ => return Err("port not allowed".to_string()),
    }
    Ok(parsed)
}

pub(crate) fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_ipv4(v4),
        IpAddr::V6(v6) => is_public_ipv6(v6),
    }
}

fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    if ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_multicast()
        || ip.is_unspecified()
    {
        return false;
    }
    if o[0] == 0 || o[0] >= 240 {
        return false;
    }
    if o[0] == 100 && (o[1] & 0xc0) == 64 {
        return false;
    }
    if o[0] == 169 && o[1] == 254 {
        return false;
    }
    if o[0] == 192 && o[1] == 0 && o[2] == 0 {
        return false;
    }
    if o[0] == 198 && (o[1] == 18 || o[1] == 19) {
        return false;
    }
    true
}

fn is_public_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return is_public_ipv4(mapped);
    }
    let seg = ip.segments();
    if ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || ip.is_unique_local()
        || ip.is_link_local()
    {
        return false;
    }
    if seg[0] == 0 {
        return false;
    }
    if seg[0] == 0x2001 && seg[1] == 0x0db8 {
        return false;
    }
    true
}

struct PublicDnsResolver;

impl reqwest::dns::Resolve for PublicDnsResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let addrs = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { Box::new(e) })?;
            let public: Vec<SocketAddr> = addrs
                .filter(|addr| is_public_ip(addr.ip()))
                .collect();
            if public.is_empty() {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "non-public address",
                )) as Box<dyn std::error::Error + Send + Sync>);
            }
            Ok(Box::new(public.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .referer(false)
            .timeout(Duration::from_secs(6))
            .connect_timeout(Duration::from_secs(3))
            .user_agent(UA)
            .dns_resolver(PublicDnsResolver)
            .build()
            .expect("link preview HTTP client")
    })
}

async fn get_limited(
    start: Url,
    max_bytes: usize,
    kind: ContentKind,
) -> Result<(Url, String, Vec<u8>), String> {
    let mut current = validate_public_url(start.as_str())?;
    for _ in 0..=MAX_REDIRECTS {
        let resp = client()
            .get(current.clone())
            .header(reqwest::header::ACCEPT, kind.accept_header())
            .send()
            .await
            .map_err(|e| {
                let reason = if e.is_timeout() {
                    "timeout"
                } else if e.is_connect() {
                    "connect"
                } else {
                    "network"
                };
                format!("request failed: {reason}")
            })?;
        let status = resp.status();
        if status.is_redirection() {
            let location = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| "redirect without location".to_string())?;
            let next = current
                .join(location)
                .map_err(|_| "invalid redirect target".to_string())?;
            current = validate_public_url(next.as_str())?;
            continue;
        }
        if !status.is_success() {
            return Err(format!("http status {}", status.as_u16()));
        }
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !kind.accepts(&content_type) {
            return Err("unexpected content-type".to_string());
        }
        if let Some(len) = resp.content_length() {
            if len as usize > max_bytes {
                return Err("response too large".to_string());
            }
        }
        let bytes = read_limited(resp, max_bytes).await?;
        return Ok((current, content_type, bytes));
    }
    Err("too many redirects".to_string())
}

async fn read_limited(mut resp: reqwest::Response, max_bytes: usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|_| "body read failed".to_string())? {
        if out.len() + chunk.len() > max_bytes {
            return Err("response too large".to_string());
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

fn detect_image_mime(content_type: &str, bytes: &[u8]) -> Option<&'static str> {
    let ct = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let mime = match ct.as_str() {
        "image/jpeg" | "image/jpg" => "image/jpeg",
        "image/png" => "image/png",
        "image/webp" => "image/webp",
        _ => return None,
    };
    let magic_ok = match mime {
        "image/jpeg" => bytes.starts_with(&[0xff, 0xd8, 0xff]),
        "image/png" => bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]),
        "image/webp" => {
            bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP"
        }
        _ => false,
    };
    magic_ok.then_some(mime)
}

fn parse_html_meta(html: &str) -> HtmlMeta {
    let lower = html.to_ascii_lowercase();
    let mut metas: Vec<(String, String)> = Vec::new();
    let mut title_tag: Option<String> = None;
    let mut pos = 0usize;
    while let Some(rel) = lower[pos..].find('<') {
        let start = pos + rel;
        let Some(gt_rel) = html[start..].find('>') else {
            break;
        };
        let end = start + gt_rel;
        let tag = &html[start + 1..end];
        let trimmed = tag.trim_start().to_ascii_lowercase();
        if trimmed.starts_with("meta")
            && (trimmed.len() == 4
                || trimmed.as_bytes()[4].is_ascii_whitespace()
                || trimmed.as_bytes()[4] == b'/')
        {
            let attrs = parse_html_attrs(tag);
            let key = attrs
                .iter()
                .find(|(k, _)| k == "property")
                .or_else(|| attrs.iter().find(|(k, _)| k == "name"))
                .map(|(_, v)| v.trim().to_ascii_lowercase())
                .unwrap_or_default();
            let content = attrs
                .iter()
                .find(|(k, _)| k == "content")
                .map(|(_, v)| decode_html_entities(v))
                .unwrap_or_default();
            if !key.is_empty() && !content.is_empty() {
                metas.push((key, content));
            }
        } else if trimmed.starts_with("title")
            && (trimmed.len() == 5 || !trimmed.as_bytes()[5].is_ascii_alphanumeric())
        {
            if let Some(close_rel) = lower[end..].find("</title") {
                let raw = &html[end + 1..end + close_rel];
                title_tag = Some(decode_html_entities(raw));
            }
        }
        pos = end + 1;
        if pos >= html.len() {
            break;
        }
    }

    let find_meta = |keys: &[&str], max_chars: usize| -> Option<String> {
        for key in keys {
            if let Some((_, value)) = metas.iter().find(|(k, _)| k == key) {
                let normalized = normalize_text(value, max_chars);
                if !normalized.is_empty() {
                    return Some(normalized);
                }
            }
        }
        None
    };

    let title = find_meta(&["og:title", "twitter:title"], MAX_TITLE_CHARS).or_else(|| {
        title_tag
            .as_deref()
            .map(|s| normalize_text(s, MAX_TITLE_CHARS))
            .filter(|s| !s.is_empty())
    });
    let description = find_meta(
        &["og:description", "twitter:description", "description"],
        MAX_DESCRIPTION_CHARS,
    );
    let site_name = find_meta(&["og:site_name"], MAX_SITE_NAME_CHARS);
    let image = find_meta(
        &[
            "og:image",
            "og:image:url",
            "og:image:secure_url",
            "twitter:image",
            "twitter:image:src",
        ],
        usize::MAX,
    );
    HtmlMeta {
        title,
        description,
        image,
        site_name,
    }
}

fn parse_html_attrs(tag: &str) -> Vec<(String, String)> {
    let mut attrs = Vec::new();
    let bytes = tag.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
        {
            i += 1;
        }
        if i == name_start {
            i += 1;
            continue;
        }
        let name = tag[name_start..i].to_ascii_lowercase();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut value = String::new();
        if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let quote = bytes[i];
                i += 1;
                let val_start = i;
                while i < bytes.len() && bytes[i] != quote {
                    i += 1;
                }
                value = tag[val_start..i].to_string();
                if i < bytes.len() {
                    i += 1;
                }
            } else {
                let val_start = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                value = tag[val_start..i].to_string();
            }
        }
        attrs.push((name, value));
    }
    attrs
}

fn decode_html_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < input.len() {
        if input.as_bytes()[i] == b'&' {
            if let Some(rel_end) = input[i..].find(';') {
                if rel_end <= 12 {
                    let entity = &input[i + 1..i + rel_end];
                    if let Some(ch) = decode_entity(entity) {
                        out.push(ch);
                        i += rel_end + 1;
                        continue;
                    }
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn decode_entity(entity: &str) -> Option<char> {
    match entity {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" | "#39" => Some('\''),
        "nbsp" => Some(' '),
        _ if entity.starts_with("#x") || entity.starts_with("#X") => {
            u32::from_str_radix(&entity[2..], 16).ok().and_then(char::from_u32)
        }
        _ if entity.starts_with('#') => entity[1..].parse::<u32>().ok().and_then(char::from_u32),
        _ => None,
    }
}

fn normalize_text(input: &str, max_chars: usize) -> String {
    let cleaned: String = input
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(max_chars).collect::<String>().trim().to_string()
}
```

- [ ] **Step 4: Run the focused tests to verify they pass**

Run:

```bash
cd src-tauri && cargo test services::link_preview::tests --lib
```

Expected: PASS with 8 tests passing (0 failed).

- [ ] **Step 5: Commit the service**

```bash
git add src-tauri/Cargo.toml src-tauri/Cargo.lock src-tauri/src/services/mod.rs src-tauri/src/services/link_preview.rs
git commit -m "feat: add safe link preview metadata service"
```

---

### Task 2: Register the remote-callable command and ACL grants

**Files:**
- Modify: `src-tauri/src/commands.rs`
- Modify: `src-tauri/src/lib.rs`
- Modify: `src-tauri/build.rs`
- Modify: `src-tauri/capabilities/default.json`
- Modify: `src-tauri/capabilities/remote-webview.json`

- [ ] **Step 1: Add the async command wrapper**

In `src-tauri/src/commands.rs`, immediately after `open_external_url` (the function ending with `open_external_url` around line 1073), add:

```rust
/// Fetch external link metadata and optional thumbnail for a preview card.
///
/// Callable from remote messenger.com JS, so all URL/SSRF/body-size limits
/// live in `services::link_preview`.
#[tauri::command]
pub async fn fetch_link_preview(
    url: String,
) -> Result<crate::services::link_preview::LinkPreview, String> {
    crate::services::link_preview::fetch_link_preview(&url).await
}
```

- [ ] **Step 2: Register command in handler, manifest, and capabilities**

In `src-tauri/src/lib.rs`, add `commands::fetch_link_preview,` to the `tauri::generate_handler![ ... ]` list, after `commands::open_external,`.

In `src-tauri/build.rs`, add `"fetch_link_preview",` to the `commands` array (after `"open_external",`).

In `src-tauri/capabilities/default.json`, add `"allow-fetch-link-preview",` to `permissions`.

In `src-tauri/capabilities/remote-webview.json`, add `"allow-fetch-link-preview",` to `permissions`.

- [ ] **Step 3: Run ACL and service tests**

Run:

```bash
cd src-tauri && cargo test app_command_acl --lib && cargo test services::link_preview::tests --lib
```

Expected: PASS — `app_command_acl` verifies the new command is registered, in `build.rs`, and granted in both capabilities; 7 service tests pass.

- [ ] **Step 4: Commit command wiring**

```bash
git add src-tauri/src/commands.rs src-tauri/src/lib.rs src-tauri/build.rs src-tauri/capabilities/default.json src-tauri/capabilities/remote-webview.json
git commit -m "feat: wire fetch_link_preview command and ACL grants"
```

---

### Task 3: Injected `LINK_PREVIEW_SCRIPT` and script contract tests

**Files:**
- Modify: `src-tauri/src/lib.rs`

- [ ] **Step 1: Add failing source-level tests for the new injected script**

In `src-tauri/src/lib.rs` test module `diagnostic_telemetry` (around line 8500), update the `use super::super::{ ... }` import list to include `LINK_PREVIEW_SCRIPT`:

```rust
use super::super::{
    AUDIO_HOOK_SCRIPT, CALL_BUTTON_UNLOCK_SCRIPT, CALL_COMPAT_SCRIPT,
    CONSOLE_ERROR_LOGGER_SCRIPT, DIAGNOSTIC_TELEMETRY_SCRIPT, DRAG_DROP_LOGGER_SCRIPT,
    GIF_DEBUG_SCRIPT, LINK_PREVIEW_SCRIPT, MEDIA_ERROR_LOGGER_SCRIPT, MEDIA_LOAD_LOGGER_SCRIPT,
    NETWORK_LOGGER_SCRIPT, NOTIFICATION_OVERRIDE_SCRIPT, PERFORMANCE_LOGGER_SCRIPT,
    UNREAD_OBSERVER_SCRIPT, WEBSOCKET_LOGGER_SCRIPT, WINDOW_OPEN_OVERRIDE_SCRIPT,
};
```

Add `("link-preview", LINK_PREVIEW_SCRIPT),` to the `scripts` array inside `all_js_log_invocations_consume_rejections`.

Add this new nested test module inside `#[cfg(test)] mod tests`, before `mod app_command_acl`:

```rust
    mod link_preview_script {
        use super::super::LINK_PREVIEW_SCRIPT;

        #[test]
        fn scopes_to_message_articles_and_ignores_internal_hosts() {
            assert!(LINK_PREVIEW_SCRIPT.contains("var SELECTOR_ARTICLE = '[role=\"article\"]';"));
            assert!(LINK_PREVIEW_SCRIPT.contains("var SELECTOR_ATTACHMENT = 'a[aria-label^=\"Open attachment\"]';"));
            assert!(LINK_PREVIEW_SCRIPT.contains("'messenger.com'"));
            assert!(LINK_PREVIEW_SCRIPT.contains("'facebook.com'"));
            assert!(LINK_PREVIEW_SCRIPT.contains("'fbcdn.net'"));
            assert!(LINK_PREVIEW_SCRIPT.contains("'fbsbx.com'"));
            assert!(LINK_PREVIEW_SCRIPT.contains("window.__TAURI__ && window.__TAURI__.core && window.__TAURI__.core.invoke"));
            assert!(LINK_PREVIEW_SCRIPT.contains("invoke('fetch_link_preview', { url: url })"));
            assert!(LINK_PREVIEW_SCRIPT.contains("res.provider === 'fallback'"));
            assert!(LINK_PREVIEW_SCRIPT.contains("if (!res || !res.title"));
        }

        #[test]
        fn detects_fallback_attachments_and_skips_rich_previews() {
            assert!(LINK_PREVIEW_SCRIPT.contains("function isFallbackAttachment(anchor, urlStr)"));
            assert!(LINK_PREVIEW_SCRIPT.contains("anchor.querySelector('img, video')"));
            assert!(LINK_PREVIEW_SCRIPT.contains("if (att && !isFallbackAttachment(att, url)) return;"));
            assert!(LINK_PREVIEW_SCRIPT.contains("fallback.style.display = 'none';"));
            assert!(LINK_PREVIEW_SCRIPT.contains("fallback.setAttribute('data-mx-lp-hidden', '1');"));
        }

        #[test]
        fn injects_idempotent_cards_with_safe_rendering() {
            assert!(LINK_PREVIEW_SCRIPT.contains("var SELECTOR_CARD = '[data-mx-link-preview]';"));
            assert!(LINK_PREVIEW_SCRIPT.contains("link.setAttribute('data-mx-link-preview', preview.url);"));
            assert!(LINK_PREVIEW_SCRIPT.contains("/^data:image\\/(jpeg|png|webp);base64,/i.test(preview.imageDataUrl)"));
            assert!(LINK_PREVIEW_SCRIPT.contains("title.textContent = preview.title || safeHost(preview.url);"));
            assert!(LINK_PREVIEW_SCRIPT.contains("desc.textContent = preview.description;"));
            assert!(LINK_PREVIEW_SCRIPT.contains("MAX_PREVIEWS_PER_MESSAGE = 3"));
            assert!(LINK_PREVIEW_SCRIPT.contains("SETTLE_MS = 1000"));
            assert!(!LINK_PREVIEW_SCRIPT.contains("innerHTML = preview"));
        }

        #[test]
        fn shields_clicks_from_dom_traversal_and_reuses_cache() {
            assert!(LINK_PREVIEW_SCRIPT.contains("target = '_blank'"));
            assert!(LINK_PREVIEW_SCRIPT.contains("rel = 'noreferrer noopener nofollow'"));
            assert!(LINK_PREVIEW_SCRIPT.contains("SUCCESS_TTL_MS = 30 * 60 * 1000"));
            assert!(LINK_PREVIEW_SCRIPT.contains("FAIL_TTL_MS = 5 * 60 * 1000"));
            assert!(LINK_PREVIEW_SCRIPT.contains("inflight.has(url)"));
        }

        #[test]
        fn script_is_wired_into_main_window_and_log_summary() {
            const SOURCE: &str = include_str!("lib.rs");
            assert!(SOURCE.contains(".initialization_script(LINK_PREVIEW_SCRIPT)"));
            assert!(SOURCE.contains("windowOpen,linkPreview"));
        }
    }
```

- [ ] **Step 2: Run the focused tests to verify failure**

Run:

```bash
cd src-tauri && cargo test link_preview_script --lib
```

Expected: FAIL to compile because `LINK_PREVIEW_SCRIPT` does not exist yet.

- [ ] **Step 3: Add the `LINK_PREVIEW_SCRIPT` constant**

In `src-tauri/src/lib.rs`, immediately before `/// Overrides `window.open()` ... const WINDOW_OPEN_OVERRIDE_SCRIPT`, add:

```rust
/// Enriches external links in rendered messages when Messenger has no rich
/// preview (E2EE XMA fallback domain-only attachment or plain text links).
///
/// The script only observes `[role="article"]` message nodes, waits briefly
/// for native previews to settle, invokes the Rust `fetch_link_preview`
/// command (which bypasses browser CORS with strict SSRF limits), and injects
/// a clickable card. All network-supplied strings are inserted with
/// textContent/setAttribute — never innerHTML.
const LINK_PREVIEW_SCRIPT: &str = r#"(function() {
    var SELECTOR_ARTICLE = '[role="article"]';
    var SELECTOR_CARD = '[data-mx-link-preview]';
    var SELECTOR_ATTACHMENT = 'a[aria-label^="Open attachment"]';
    var MAX_PREVIEWS_PER_MESSAGE = 3;
    var SETTLE_MS = 1000;
    var FAIL_TTL_MS = 5 * 60 * 1000;
    var SUCCESS_TTL_MS = 30 * 60 * 1000;
    var MAX_CACHE_ENTRIES = 200;
    var INTERNAL_HOSTS = [
        'messenger.com', 'facebook.com', 'fbcdn.net', 'fbsbx.com',
        'fb.com', 'meta.com', 'instagram.com'
    ];
    var previewCache = new Map();
    var inflight = new Map();
    var articleSeenAt = new WeakMap();
    var scanTimer = null;

    function log(msg) {
        try {
            window.__TAURI__.core.invoke('js_log', { message: '[LinkPreview] ' + msg })
                .catch(function() {});
        } catch(_) {}
    }

    function safeHost(url) {
        try { return new URL(url).hostname; } catch(_) { return '?'; }
    }

    function isInternalHost(host) {
        var h = String(host || '').toLowerCase();
        for (var i = 0; i < INTERNAL_HOSTS.length; i++) {
            var d = INTERNAL_HOSTS[i];
            if (h === d || h.slice(-(d.length + 1)) === '.' + d) return true;
        }
        return false;
    }

    function resolveExternalUrl(href, base) {
        if (!href) return null;
        var parsed;
        try { parsed = new URL(href, base || location.href); } catch(_) { return null; }
        if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') return null;
        var host = parsed.hostname.toLowerCase();
        if ((host === 'l.facebook.com' || host === 'l.messenger.com') && parsed.pathname === '/l.php') {
            var real = parsed.searchParams.get('u');
            if (!real) return null;
            try { parsed = new URL(real); } catch(_) { return null; }
            if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') return null;
            host = parsed.hostname.toLowerCase();
        }
        if (isInternalHost(host)) return null;
        return parsed;
    }

    function isAttachmentAnchor(anchor) {
        return String(anchor.getAttribute('aria-label') || '').indexOf('Open attachment') === 0;
    }

    function isFallbackAttachment(anchor, urlStr) {
        if (!anchor) return false;
        if (anchor.querySelector('img, video')) return false;
        var anchorUrl = resolveExternalUrl(anchor.getAttribute('href') || '');
        if (!anchorUrl || anchorUrl.href !== urlStr) return false;
        var text = String(anchor.innerText || anchor.textContent || '')
            .replace(/\s+/g, ' ').trim().toLowerCase();
        if (!text) return true;
        var host = safeHost(urlStr).toLowerCase();
        var bare = host.replace(/^www\./, '');
        var candidates = [
            host, bare, 'www.' + bare, urlStr.toLowerCase(),
            urlStr.replace(/^https?:\/\//i, '').replace(/\/$/, '').toLowerCase()
        ];
        return candidates.indexOf(text) >= 0;
    }

    function findAttachment(article, urlStr) {
        var anchors = article.querySelectorAll(SELECTOR_ATTACHMENT);
        for (var i = 0; i < anchors.length; i++) {
            var a = anchors[i];
            if (a.closest(SELECTOR_CARD)) continue;
            var u = resolveExternalUrl(a.getAttribute('href') || '');
            if (u && u.href === urlStr) return a;
        }
        return null;
    }

    function findPlainLinks(article, urlStr) {
        var out = [];
        var links = article.querySelectorAll('a[href]');
        for (var i = 0; i < links.length; i++) {
            var a = links[i];
            if (a.closest(SELECTOR_CARD) || isAttachmentAnchor(a)) continue;
            var u = resolveExternalUrl(a.getAttribute('href') || '');
            if (u && u.href === urlStr) out.push(a);
        }
        return out;
    }

    function hasCard(article, urlStr) {
        var cards = article.querySelectorAll(SELECTOR_CARD);
        for (var i = 0; i < cards.length; i++) {
            if (cards[i].getAttribute('data-mx-link-preview') === urlStr) return true;
        }
        return false;
    }

    function findBubble(article, target) {
        var el = target.parentElement;
        var best = target.parentElement || article;
        while (el && el !== article) {
            try {
                var cs = getComputedStyle(el);
                var bg = cs.backgroundColor || '';
                var hasBg = bg && bg !== 'transparent' && !/rgba\(0, 0, 0, 0\)/.test(bg);
                var radius = parseFloat(cs.borderTopLeftRadius) || 0;
                if (hasBg || radius > 0) best = el;
            } catch(_) {}
            el = el.parentElement;
        }
        return best && best !== article ? best : (target.parentElement || article);
    }

    function ensureStyle() {
        if (document.getElementById('mx-link-preview-style')) return;
        var style = document.createElement('style');
        style.id = 'mx-link-preview-style';
        style.textContent = [
            '.mx-link-preview{display:flex!important;gap:10px;align-items:stretch;margin-top:8px;padding:8px;border-radius:10px;background:rgba(128,128,128,.14);color:inherit;text-decoration:none;max-width:100%;box-sizing:border-box;overflow:hidden;font-family:inherit;}',
            '.mx-link-preview:hover{background:rgba(128,128,128,.22);}',
            '.mx-link-preview__img{width:96px;height:72px;object-fit:cover;border-radius:6px;flex:0 0 auto;background:rgba(128,128,128,.2);}',
            '.mx-link-preview__body{min-width:0;display:flex;flex-direction:column;justify-content:center;gap:2px;}',
            '.mx-link-preview__title{font-size:13px;font-weight:600;line-height:1.25;overflow:hidden;display:-webkit-box;-webkit-line-clamp:2;-webkit-box-orient:vertical;word-break:break-word;}',
            '.mx-link-preview__domain{font-size:11px;opacity:.7;white-space:nowrap;overflow:hidden;text-overflow:ellipsis;}',
            '.mx-link-preview__desc{font-size:12px;opacity:.8;line-height:1.25;overflow:hidden;display:-webkit-box;-webkit-line-clamp:2;-webkit-box-orient:vertical;}'
        ].join('');
        (document.head || document.documentElement).appendChild(style);
    }

    function createCard(preview) {
        ensureStyle();
        var link = document.createElement('a');
        link.className = 'mx-link-preview';
        link.href = preview.url;
        link.target = '_blank';
        link.rel = 'noreferrer noopener nofollow';
        link.setAttribute('data-mx-link-preview', preview.url);
        link.setAttribute('aria-label', 'Link preview: ' + (preview.title || safeHost(preview.url)));
        if (preview.imageDataUrl && /^data:image\/(jpeg|png|webp);base64,/i.test(preview.imageDataUrl)) {
            var img = document.createElement('img');
            img.className = 'mx-link-preview__img';
            img.src = preview.imageDataUrl;
            img.alt = '';
            img.loading = 'lazy';
            img.referrerPolicy = 'no-referrer';
            link.appendChild(img);
        }
        var body = document.createElement('span');
        body.className = 'mx-link-preview__body';
        var title = document.createElement('span');
        title.className = 'mx-link-preview__title';
        title.textContent = preview.title || safeHost(preview.url);
        body.appendChild(title);
        var domain = document.createElement('span');
        domain.className = 'mx-link-preview__domain';
        domain.textContent = safeHost(preview.url).replace(/^www\./, '');
        body.appendChild(domain);
        if (preview.description) {
            var desc = document.createElement('span');
            desc.className = 'mx-link-preview__desc';
            desc.textContent = preview.description;
            body.appendChild(desc);
        }
        link.appendChild(body);
        return link;
    }

    function injectPreview(article, urlStr, preview) {
        if (!article.isConnected || hasCard(article, urlStr)) return;
        if (article.querySelectorAll(SELECTOR_CARD).length >= MAX_PREVIEWS_PER_MESSAGE) return;
        var att = findAttachment(article, urlStr);
        var plainLinks = findPlainLinks(article, urlStr);
        var fallback = att && isFallbackAttachment(att, urlStr) ? att : null;
        if (att && !fallback) return;
        if (!fallback && plainLinks.length === 0) return;
        var card = createCard(preview);
        if (fallback && fallback.parentElement) {
            fallback.parentElement.insertBefore(card, fallback);
            fallback.style.display = 'none';
            fallback.setAttribute('data-mx-lp-hidden', '1');
        } else {
            var bubble = findBubble(article, plainLinks[0]);
            bubble.appendChild(card);
        }
        log('card injected host=' + safeHost(urlStr) + ' provider=' + (preview.provider || '?'));
    }

    function cacheSet(url, entry) {
        if (previewCache.size >= MAX_CACHE_ENTRIES && !previewCache.has(url)) {
            var first = previewCache.keys().next().value;
            if (first !== undefined) previewCache.delete(first);
        }
        previewCache.set(url, entry);
    }

    function cachedPreview(url) {
        var entry = previewCache.get(url);
        if (!entry) return undefined;
        if (entry.status === 'loaded') {
            if (Date.now() - entry.at > SUCCESS_TTL_MS) {
                previewCache.delete(url);
                return undefined;
            }
            return entry.preview;
        }
        if (entry.status === 'failed') {
            if (Date.now() > entry.until) {
                previewCache.delete(url);
                return undefined;
            }
            return null;
        }
        return undefined;
    }

    function fetchPreview(url) {
        var cached = cachedPreview(url);
        if (cached !== undefined) return Promise.resolve(cached);
        if (inflight.has(url)) return inflight.get(url);
        var invoke = window.__TAURI__ && window.__TAURI__.core && window.__TAURI__.core.invoke;
        if (typeof invoke !== 'function') return Promise.resolve(null);
        var started = Date.now();
        var pending = invoke('fetch_link_preview', { url: url }).then(function(res) {
            if (!res || !res.title || res.provider === 'fallback') throw new Error('empty preview');
            var preview = {
                url: res.url || url,
                title: String(res.title),
                description: res.description ? String(res.description) : '',
                siteName: res.siteName ? String(res.siteName) : '',
                imageDataUrl: res.imageDataUrl ? String(res.imageDataUrl) : '',
                provider: res.provider ? String(res.provider) : ''
            };
            cacheSet(url, { status: 'loaded', preview: preview, at: Date.now() });
            log('loaded host=' + safeHost(url) + ' provider=' + preview.provider + ' ms=' + (Date.now() - started) + ' img=' + (preview.imageDataUrl ? 1 : 0));
            return preview;
        }).catch(function() {
            cacheSet(url, { status: 'failed', until: Date.now() + FAIL_TTL_MS });
            log('failed host=' + safeHost(url));
            return null;
        }).then(function(res) {
            inflight.delete(url);
            scheduleScan(0);
            return res;
        });
        inflight.set(url, pending);
        return pending;
    }

    function scanArticle(article) {
        if (!article || article.nodeType !== 1 || !article.isConnected) return;
        var now = Date.now();
        var seenAt = articleSeenAt.get(article);
        if (seenAt === undefined) {
            articleSeenAt.set(article, now);
            scheduleScan(SETTLE_MS + 50);
            return;
        }
        if (now - seenAt < SETTLE_MS) {
            scheduleScan(SETTLE_MS - (now - seenAt) + 20);
            return;
        }
        var candidates = Object.create(null);
        var anchors = article.querySelectorAll('a[href]');
        for (var i = 0; i < anchors.length; i++) {
            var a = anchors[i];
            if (a.closest(SELECTOR_CARD) || isAttachmentAnchor(a)) continue;
            var u = resolveExternalUrl(a.getAttribute('href') || '');
            if (u) candidates[u.href] = true;
        }
        var atts = article.querySelectorAll(SELECTOR_ATTACHMENT);
        for (var j = 0; j < atts.length; j++) {
            var att = atts[j];
            if (att.closest(SELECTOR_CARD)) continue;
            var au = resolveExternalUrl(att.getAttribute('href') || '');
            if (au && isFallbackAttachment(att, au.href)) candidates[au.href] = true;
        }
        Object.keys(candidates).forEach(function(url) {
            if (hasCard(article, url)) return;
            var att = findAttachment(article, url);
            if (att && !isFallbackAttachment(att, url)) return;
            var links = findPlainLinks(article, url);
            if (!att && links.length === 0) return;
            var cached = cachedPreview(url);
            if (cached && typeof cached === 'object') {
                injectPreview(article, url, cached);
                return;
            }
            if (cached === null) return;
            fetchPreview(url);
        });
    }

    function scanAll() {
        scanTimer = null;
        try {
            var articles = document.querySelectorAll(SELECTOR_ARTICLE);
            for (var i = 0; i < articles.length; i++) scanArticle(articles[i]);
        } catch(e) {
            log('scan error ' + String(e).slice(0, 120));
        }
    }

    function scheduleScan(delay) {
        if (scanTimer !== null) return;
        scanTimer = setTimeout(scanAll, typeof delay === 'number' ? delay : 300);
    }

    function startObserver() {
        try {
            var obs = new MutationObserver(function(muts) {
                for (var i = 0; i < muts.length; i++) {
                    var m = muts[i];
                    if (m.type === 'childList' && (m.addedNodes.length || m.removedNodes.length)) {
                        scheduleScan(250);
                        return;
                    }
                }
            });
            obs.observe(document.documentElement || document, { childList: true, subtree: true });
        } catch(e) {
            log('observer install failed');
        }
        scheduleScan(250);
    }

    if (document.readyState === 'loading') {
        document.addEventListener('DOMContentLoaded', startObserver);
    } else {
        startObserver();
    }
    window.addEventListener('popstate', function() { scheduleScan(250); });
})();
"#;

```

- [ ] **Step 4: Wire script into the main window and log summary**

In `src-tauri/src/lib.rs`, add `.initialization_script(LINK_PREVIEW_SCRIPT)` right after `.initialization_script(WINDOW_OPEN_OVERRIDE_SCRIPT)` in the main window builder chain.

Update the setup completion log scripts string near the end of `setup_app` from:

```rust
"notif,unread,diag,audio,mediaErr,mediaLoad,dragDrop,gifDebug,consoleErr,network,websocket,perf,offline,zoom,scroll,appearance,call,callUnlock,windowOpen",
```

to:

```rust
"notif,unread,diag,audio,mediaErr,mediaLoad,dragDrop,gifDebug,consoleErr,network,websocket,perf,offline,zoom,scroll,appearance,call,callUnlock,windowOpen,linkPreview",
```

- [ ] **Step 5: Run focused + full Rust tests**

Run:

```bash
cd src-tauri && cargo test link_preview_script --lib && cargo test diagnostic_telemetry --lib && cargo test app_command_acl --lib && cargo test
```

Expected: PASS all tests (script contract tests, js_log rejection audit, ACL tests, service tests, existing tests).

- [ ] **Step 6: Commit the injected script**

```bash
git add src-tauri/src/lib.rs
git commit -m "feat: inject automatic link preview cards into messages"
```

---

### Task 4: Full verification, live smoke test, and memory updates

**Files:**
- Modify: `.opencode/PROGRESS.md`
- Modify: `.opencode/LEARNINGS.md`
- Modify: `.opencode/MEMORY.md`
- Modify: `.opencode/INDEX.md`

- [ ] **Step 1: Run formatting, lint, tests, and TypeScript check**

Run:

```bash
cd src-tauri && cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
cd .. && npx tsc --noEmit
```

Expected: all commands pass with exit code 0.

- [ ] **Step 2: Build a debug app for live verification**

Run:

```bash
npx tauri build --debug --bundles app
```

Expected: `src-tauri/target/debug/bundle/macos/Messenger X.app` builds successfully (do not run DMG bundling).

- [ ] **Step 3: Live verification checklist**

Using the built debug app (or a temporary test copy with copied WebKit/cookie data so the running installed app is undisturbed):

1. Open the E2EE thread with the message `Zajimave informace` + `https://www.youtube.com/watch?v=VCc0MMd1SWw`; wait up to ~5 s.
   - Expected: a card appears with title `The Scam of AI "Demand," ft. Ed Zitron`, domain `youtube.com`, and a thumbnail; the bare `www.youtube.com` fallback is not visible.
2. Open a regular chat and confirm a plain external link without a Messenger preview gets a card.
3. Confirm a message that already has a native Messenger rich preview gets **no** duplicate card.
4. Click a card: system browser opens the URL and the app does not navigate away.
5. Switch appearance light/dark: card text and background remain readable.
6. Scroll a virtualized list away and back: card reappears from JS cache without duplicate cards.
7. Check `~/Library/Logs/com.lasakondrej.messengerx/messengerx.log` (or test bundle log) for `[LinkPreview] loaded ...` / `card injected ...` and no `[JSERR]`, no ACL rejection for `fetch_link_preview`.

- [ ] **Step 4: Update persistent memory files**

Add a new section to `.opencode/PROGRESS.md`:

```markdown
### Automatic link preview enrichment (feat/link-previews, 2026-12-31)

- Added `services/link_preview.rs` with a remote-callable `fetch_link_preview` async command: public-only URL/DNS validation, manual redirect validation, bounded HTML/JSON/image reads, oEmbed providers (YouTube/Vimeo/TikTok/SoundCloud/Spotify), Open Graph fallback, and base64 thumbnail data URLs.
- Added `LINK_PREVIEW_SCRIPT` injected at document-start: scans `[role="article"]` messages, waits 1 s for native previews, detects E2EE fallback `Open attachment` domain-only anchors and plain external links, invokes `fetch_link_preview`, injects idempotent textContent-only cards, hides successfully enriched fallback anchors, and caches results in memory.
- Wired command into `generate_handler!`, `build.rs` AppManifest, and local/remote capabilities; added Rust SSRF/parser tests and JS script contract tests.
```

Add a new section to `.opencode/LEARNINGS.md`:

```markdown
## E2EE link previews are sender-generated XMA; receiver enrichment requires JS + Rust (2026-12-31)

- Messenger E2EE previews travel as encrypted XMA attachments. When the sender's client fails to fetch rich metadata, the attachment contains only `titleText` = domain (e.g. `www.youtube.com`) and no preview media. Messenger Web renders a domain-only `Open attachment` anchor; the receiver cannot recover metadata from the attachment alone.
- Messenger Web's own E2EE composer uses a hidden `www.fbsbx.com/maw_proxy_page` iframe to request oEmbed JSON/thumbnail blobs (e.g. YouTube oEmbed) and postMessage results back. This path was verified working in the WKWebView; the missing preview in the reported message came from the sender's fallback XMA, not receiving-side parsing.
- Chrome no longer allows reading arbitrary OG pages via `fetch`; enrichment for arbitrary sites must fetch from Rust (bypassing CORS) and return validated metadata/data URLs to injected JS.
- Remote-granted `fetch_link_preview` is an SSRF-sensitive surface: validate scheme/port/credentials, filter DNS answers to public IPs via a custom reqwest resolver, revalidate every redirect hop, and cap timeouts/body sizes/image MIME types.
```

Add to `.opencode/MEMORY.md`:

```markdown
## Automatic link preview enrichment decision (2026-12-31)

- Missing/fallback previews are enriched on the receiving side by `LINK_PREVIEW_SCRIPT` + `fetch_link_preview` (Rust) in every chat type, automatically, with no user setting and no disk cache.
- Rust owns all external network access and SSRF validation; JS only observes `[role="article"]` nodes, never injects remote strings via innerHTML, and leaves the message untouched on fetch failure.
- Existing native rich Messenger previews are detected and never duplicated; domain-only E2EE fallback anchors are hidden only after a card is successfully inserted.
```

Add entries to `.opencode/INDEX.md` (one heading line each, matching existing format) for the new PROGRESS/LEARNINGS/MEMORY headings.

- [ ] **Step 5: Commit memory updates**

```bash
git add .opencode/PROGRESS.md .opencode/LEARNINGS.md .opencode/MEMORY.md .opencode/INDEX.md
git commit -m "docs: record link preview enrichment implementation and learnings"
```
