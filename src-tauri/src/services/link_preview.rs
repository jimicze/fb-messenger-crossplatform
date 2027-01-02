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

const MAX_URL_LEN: usize = 4096;
const MAX_HTML_BYTES: usize = 512 * 1024;
const MAX_JSON_BYTES: usize = 128 * 1024;
const MAX_IMAGE_BYTES: usize = 1024 * 1024;
const MAX_REDIRECTS: usize = 4;
const MAX_CONCURRENT_FETCHES: usize = 4;
/// Maximum time a request may wait for a fetch permit. This is deliberately
/// separate from `FETCH_TIMEOUT`: queued requests must still receive the full
/// fetch/parse budget once they start.
const QUEUE_TIMEOUT: Duration = Duration::from_secs(30);
/// Total network/parse budget once a permit has been acquired.
const FETCH_TIMEOUT: Duration = Duration::from_secs(10);
/// Thumbnails are optional. Reserve a small margin before the overall deadline
/// so a stalled image request returns the already-fetched text metadata
/// instead of letting the outer timeout discard the whole preview.
const THUMBNAIL_BUDGET_MARGIN: Duration = Duration::from_millis(150);
/// Reject decoded image dimensions/pixel counts that could exhaust WebView
/// memory (e.g. tiny compressed PNG decompression bombs).
const MAX_IMAGE_DIMENSION: u32 = 4096;
const MAX_IMAGE_PIXELS: u64 = 8 * 1024 * 1024;
const MAX_TITLE_CHARS: usize = 200;
const MAX_DESCRIPTION_CHARS: usize = 300;
const MAX_SITE_NAME_CHARS: usize = 80;
const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/136.0.0.0 Safari/537.36";

/// Link preview payload returned to the injected JS card renderer.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LinkPreview {
    /// Original validated request URL.
    pub url: String,
    /// Preview title from oEmbed/Open Graph or an HTML title tag.
    pub title: String,
    /// Short description or oEmbed author.
    pub description: Option<String>,
    /// Site name or hostname fallback.
    pub site_name: Option<String>,
    /// Inline `data:` URL for the preview image, if a valid image was fetched.
    pub image_data_url: Option<String>,
    /// Metadata source: `opengraph`, `fallback`, or a provider oEmbed tag.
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
            Self::Html => ct.contains("text/html") || ct.contains("application/xhtml+xml"),
            Self::Json => {
                ct.contains("json") || ct.contains("javascript") || ct.contains("text/plain")
            }
            Self::Image => {
                ct.starts_with("image/jpeg")
                    || ct.starts_with("image/jpg")
                    || ct.starts_with("image/png")
                    || ct.starts_with("image/webp")
            }
        }
    }

    /// HTML metadata lives in `<head>`, so huge pages (SPAs / large DOMs) can
    /// be safely truncated at the body cap instead of failing outright.
    /// JSON and image responses must remain strict.
    fn allows_truncation(self) -> bool {
        matches!(self, Self::Html)
    }
}

static FETCH_SEMAPHORE: OnceLock<tokio::sync::Semaphore> = OnceLock::new();

fn previews_disabled_error() -> String {
    "link previews disabled".to_string()
}

/// Run `future` while polling the opt-out guard every 100 ms. Dropping the
/// pinned future on disable cancels in-flight HTTP requests/reads promptly.
async fn run_while_enabled<F, Fut, T>(is_enabled: &F, future: Fut) -> Result<T, String>
where
    F: Fn() -> bool + Send + Sync,
    Fut: std::future::Future<Output = Result<T, String>>,
{
    tokio::pin!(future);
    loop {
        if !is_enabled() {
            return Err(previews_disabled_error());
        }
        tokio::select! {
            result = &mut future => return result,
            _ = tokio::time::sleep(Duration::from_millis(100)) => {}
        }
    }
}

/// Fetch oEmbed or Open Graph metadata for a URL.
///
/// Waiting in the concurrency queue is bounded separately (`QUEUE_TIMEOUT`)
/// from the actual fetch budget (`FETCH_TIMEOUT`), so a queued request never
/// loses its network/parse deadline before it starts. `is_enabled` is
/// rechecked after queueing and before every request/redirect/thumbnail step
/// so disabling previews stops outstanding work from contacting remote hosts.
pub async fn fetch_link_preview<F>(raw_url: &str, is_enabled: F) -> Result<LinkPreview, String>
where
    F: Fn() -> bool + Send + Sync,
{
    if !is_enabled() {
        return Err(previews_disabled_error());
    }
    let permit = tokio::time::timeout(
        QUEUE_TIMEOUT,
        FETCH_SEMAPHORE
            .get_or_init(|| tokio::sync::Semaphore::new(MAX_CONCURRENT_FETCHES))
            .acquire(),
    )
    .await
    .map_err(|_| "preview fetch queue timed out".to_string())?
    .map_err(|_| "preview fetch unavailable".to_string())?;
    let _permit = permit;
    if !is_enabled() {
        return Err(previews_disabled_error());
    }
    let deadline = tokio::time::Instant::now() + FETCH_TIMEOUT;
    tokio::time::timeout_at(
        deadline,
        run_while_enabled(
            &is_enabled,
            fetch_link_preview_inner(raw_url, deadline, &is_enabled),
        ),
    )
    .await
    .map_err(|_| "preview fetch timed out".to_string())?
}

async fn fetch_link_preview_inner<F>(
    raw_url: &str,
    deadline: tokio::time::Instant,
    is_enabled: &F,
) -> Result<LinkPreview, String>
where
    F: Fn() -> bool + Send + Sync,
{
    let url = validate_public_url(raw_url)?;
    if !is_enabled() {
        return Err(previews_disabled_error());
    }
    if let Some(preview) = fetch_oembed(&url, deadline, is_enabled).await {
        if !is_enabled() {
            return Err(previews_disabled_error());
        }
        return Ok(preview);
    }
    if !is_enabled() {
        return Err(previews_disabled_error());
    }
    fetch_opengraph(&url, deadline, is_enabled).await
}

async fn fetch_oembed<F>(
    url: &Url,
    deadline: tokio::time::Instant,
    is_enabled: &F,
) -> Option<LinkPreview>
where
    F: Fn() -> bool + Send + Sync,
{
    let provider = oembed_provider_for(url)?;
    let endpoint = Url::parse(&build_oembed_url(provider, url)).ok()?;
    let (_final_url, _ct, bytes) =
        get_limited(endpoint, MAX_JSON_BYTES, ContentKind::Json, is_enabled)
            .await
            .ok()?;
    let json: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let meta = parse_oembed_meta(&json)?;
    let image_data_url = match meta.thumbnail_url.as_deref() {
        Some(raw) => match Url::parse(raw) {
            Ok(image_url) => fetch_image_before(deadline, image_url, is_enabled).await,
            Err(_) => None,
        },
        None => None,
    };
    if !is_enabled() {
        return None;
    }
    let provider_name = format!("{}_oembed", provider.name());
    log::debug!(
        "[LinkPreview] provider={} host={}",
        provider_name,
        url.host_str().unwrap_or("")
    );
    Some(LinkPreview {
        url: url.to_string(),
        title: meta.title,
        description: meta.author,
        site_name: meta
            .provider_name
            .or_else(|| Some(provider.display_name().to_string())),
        image_data_url,
        provider: provider_name,
    })
}

async fn fetch_opengraph<F>(
    url: &Url,
    deadline: tokio::time::Instant,
    is_enabled: &F,
) -> Result<LinkPreview, String>
where
    F: Fn() -> bool + Send + Sync,
{
    let (final_url, content_type, bytes) =
        get_limited(url.clone(), MAX_HTML_BYTES, ContentKind::Html, is_enabled).await?;
    if !is_enabled() {
        return Err(previews_disabled_error());
    }
    let html = decode_html(&bytes, &content_type);
    let meta = parse_html_meta(&html);
    let has_text_metadata =
        meta.title.is_some() || meta.description.is_some() || meta.site_name.is_some();
    let fallback_host = final_url
        .host_str()
        .unwrap_or("")
        .trim_start_matches("www.")
        .to_string();
    let fallback_site = if fallback_host.is_empty() {
        None
    } else {
        Some(fallback_host.clone())
    };
    let title = meta
        .title
        .filter(|s| !s.is_empty())
        .or_else(|| meta.site_name.clone().filter(|s| !s.is_empty()))
        .unwrap_or(fallback_host);
    let image_data_url = match meta.image.as_deref() {
        Some(raw) => match final_url.join(raw) {
            Ok(image_url) => fetch_image_before(deadline, image_url, is_enabled).await,
            Err(_) => None,
        },
        None => None,
    };
    if !is_enabled() {
        return Err(previews_disabled_error());
    }
    let provider = opengraph_provider(has_text_metadata, image_data_url.is_some());
    log::debug!(
        "[LinkPreview] provider={} host={}",
        provider,
        final_url.host_str().unwrap_or("")
    );
    Ok(LinkPreview {
        url: url.to_string(),
        title,
        description: meta.description,
        site_name: meta.site_name.or(fallback_site),
        image_data_url,
        provider: provider.to_string(),
    })
}

/// Decide the preview provider for an Open Graph page.
///
/// The injected script skips `fallback` responses so a hostname-only card
/// never hides Messenger's own domain-only fallback. A page with no text
/// metadata is therefore only `opengraph` when its thumbnail actually loaded.
fn opengraph_provider(has_text_metadata: bool, has_image: bool) -> &'static str {
    if has_text_metadata || has_image {
        "opengraph"
    } else {
        "fallback"
    }
}

/// Time budget left for an optional thumbnail fetch. Returns `None` when less
/// than `THUMBNAIL_BUDGET_MARGIN` remains so the text preview can still be
/// returned before the outer fetch deadline fires.
fn thumbnail_budget(remaining: Duration) -> Option<Duration> {
    remaining
        .checked_sub(THUMBNAIL_BUDGET_MARGIN)
        .filter(|budget| !budget.is_zero())
}

async fn fetch_image_before<F>(
    deadline: tokio::time::Instant,
    url: Url,
    is_enabled: &F,
) -> Option<String>
where
    F: Fn() -> bool + Send + Sync,
{
    if !is_enabled() {
        return None;
    }
    let remaining = deadline.checked_duration_since(tokio::time::Instant::now())?;
    let budget = thumbnail_budget(remaining)?;
    tokio::time::timeout(budget, fetch_image_data_url(url, is_enabled))
        .await
        .ok()
        .flatten()
}

async fn fetch_image_data_url<F>(url: Url, is_enabled: &F) -> Option<String>
where
    F: Fn() -> bool + Send + Sync,
{
    let (_final_url, content_type, bytes) =
        get_limited(url, MAX_IMAGE_BYTES, ContentKind::Image, is_enabled)
            .await
            .ok()?;
    if !is_enabled() {
        return None;
    }
    let mime = accepted_image_mime(&content_type, &bytes)?;
    Some(format!(
        "data:{mime};base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&bytes)
    ))
}

/// Validate MIME/magic bytes plus decoded dimensions/pixel count before an
/// image is allowed into the WebView as an inline `data:` URL.
fn accepted_image_mime(content_type: &str, bytes: &[u8]) -> Option<&'static str> {
    let mime = detect_image_mime(content_type, bytes)?;
    let (width, height) = image_dimensions(mime, bytes)?;
    if width == 0
        || height == 0
        || width > MAX_IMAGE_DIMENSION
        || height > MAX_IMAGE_DIMENSION
        || u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS
    {
        log::debug!("[LinkPreview] rejected image dimensions {width}x{height} mime={mime}");
        return None;
    }
    Some(mime)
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
    let encoded: String = url::form_urlencoded::byte_serialize(url.as_str().as_bytes()).collect();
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
    if trimmed.chars().count() > MAX_URL_LEN {
        return Err("url too long".to_string());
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
    // Only global unicast (2000::/3) is allowed; this excludes NAT64,
    // loopback, unique-local, link-local, site-local, and multicast ranges.
    if (seg[0] & 0xe000) != 0x2000 {
        return false;
    }
    if seg[0] == 0x2001 {
        // 2001::/32 (Teredo), 2001:db8::/32 (documentation),
        // 2001:2::/48 (benchmarking), 2001:10::/28 and 2001:20::/28 (ORCHID).
        if seg[1] == 0x0000 || seg[1] == 0x0db8 {
            return false;
        }
        if seg[1] == 0x0002 && seg[2] == 0x0000 {
            return false;
        }
        if (seg[1] & 0xfff0) == 0x0010 || (seg[1] & 0xfff0) == 0x0020 {
            return false;
        }
    }
    if seg[0] == 0x2002 {
        // 2002::/16 (6to4)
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
            let public: Vec<SocketAddr> = addrs.filter(|addr| is_public_ip(addr.ip())).collect();
            if public.is_empty() {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "non-public address",
                ))
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            Ok(Box::new(public.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

fn client() -> Result<&'static reqwest::Client, String> {
    static CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            if rustls::crypto::CryptoProvider::get_default().is_none() {
                if let Err(err) = rustls::crypto::ring::default_provider().install_default() {
                    log::debug!("[LinkPreview] rustls provider install: {err:?}");
                }
            }
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .referer(false)
                .timeout(Duration::from_secs(6))
                .connect_timeout(Duration::from_secs(3))
                .user_agent(UA)
                .dns_resolver(PublicDnsResolver)
                // reqwest still honors HTTP_PROXY/HTTPS_PROXY/ALL_PROXY with
                // default-features off; a proxy would resolve targets itself
                // and bypass PublicDnsResolver's private-IP filtering.
                .no_proxy()
                .build()
                .map_err(|err| {
                    log::debug!("[LinkPreview] client build failed: {err}");
                    "http client unavailable".to_string()
                })
        })
        .as_ref()
        .map_err(|err| err.clone())
}

fn resolve_redirect(current: &Url, location: &str) -> Result<Url, String> {
    let next = current
        .join(location)
        .map_err(|_| "invalid redirect target".to_string())?;
    validate_public_url(next.as_str())
}

fn content_length_allowed(len: Option<u64>, max_bytes: usize) -> bool {
    match len {
        Some(len) => len <= max_bytes as u64,
        None => true,
    }
}

async fn get_limited<F>(
    start: Url,
    max_bytes: usize,
    kind: ContentKind,
    is_enabled: &F,
) -> Result<(Url, String, Vec<u8>), String>
where
    F: Fn() -> bool + Send + Sync,
{
    let client = client()?;
    let mut current = validate_public_url(start.as_str())?;
    for _ in 0..=MAX_REDIRECTS {
        if !is_enabled() {
            return Err(previews_disabled_error());
        }
        let resp = client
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
        if !is_enabled() {
            return Err(previews_disabled_error());
        }
        let status = resp.status();
        if status.is_redirection() {
            let location = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| "redirect without location".to_string())?;
            current = resolve_redirect(&current, location)?;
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
        if !kind.allows_truncation() && !content_length_allowed(resp.content_length(), max_bytes) {
            return Err("response too large".to_string());
        }
        let bytes = read_limited(resp, max_bytes, kind.allows_truncation(), is_enabled).await?;
        if !is_enabled() {
            return Err(previews_disabled_error());
        }
        return Ok((current, content_type, bytes));
    }
    Err("too many redirects".to_string())
}

/// Append one response chunk while enforcing `max_bytes`.
///
/// Returns `Ok(true)` when the cap was reached and truncated (only allowed for
/// HTML); returns `Err("response too large")` when strict JSON/image content
/// exceeds the cap. `out` is left unchanged on the strict error path.
fn read_capped_chunk(
    out: &mut Vec<u8>,
    chunk: &[u8],
    max_bytes: usize,
    allow_truncation: bool,
) -> Result<bool, String> {
    if out.len() + chunk.len() > max_bytes {
        if allow_truncation {
            let remaining = max_bytes.saturating_sub(out.len());
            out.extend_from_slice(&chunk[..remaining]);
            return Ok(true);
        }
        return Err("response too large".to_string());
    }
    out.extend_from_slice(chunk);
    Ok(false)
}

/// HTML responses can stop as soon as the cap is exactly filled; strict
/// JSON/image reads keep waiting so an over-cap chunk is still rejected.
fn reached_truncation_cap(len: usize, max_bytes: usize, allow_truncation: bool) -> bool {
    allow_truncation && len >= max_bytes
}

fn body_read_error_message(is_timeout: bool) -> &'static str {
    if is_timeout {
        "body read timed out"
    } else {
        "body read failed"
    }
}

async fn read_limited<F>(
    mut resp: reqwest::Response,
    max_bytes: usize,
    allow_truncation: bool,
    is_enabled: &F,
) -> Result<Vec<u8>, String>
where
    F: Fn() -> bool + Send + Sync,
{
    let mut out = Vec::new();
    loop {
        if !is_enabled() {
            return Err(previews_disabled_error());
        }
        let next_chunk = resp.chunk().await;
        if !is_enabled() {
            return Err(previews_disabled_error());
        }
        let Some(chunk) =
            next_chunk.map_err(|e| body_read_error_message(e.is_timeout()).to_string())?
        else {
            break;
        };
        if read_capped_chunk(&mut out, &chunk, max_bytes, allow_truncation)? {
            break;
        }
        if reached_truncation_cap(out.len(), max_bytes, allow_truncation) {
            break;
        }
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
        "image/webp" => bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP",
        _ => false,
    };
    magic_ok.then_some(mime)
}

fn image_dimensions(mime: &str, bytes: &[u8]) -> Option<(u32, u32)> {
    match mime {
        "image/png" => png_dimensions(bytes),
        "image/jpeg" => jpeg_dimensions(bytes),
        "image/webp" => webp_dimensions(bytes),
        _ => None,
    }
}

fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
    let height = u32::from_be_bytes(bytes[20..24].try_into().ok()?);
    Some((width, height))
}

fn jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 4 || bytes[0] != 0xff || bytes[1] != 0xd8 {
        return None;
    }
    let mut i = 2usize;
    while i + 1 < bytes.len() {
        if bytes[i] != 0xff {
            i += 1;
            continue;
        }
        while i < bytes.len() && bytes[i] == 0xff {
            i += 1;
        }
        if i >= bytes.len() {
            return None;
        }
        let marker = bytes[i];
        i += 1;
        match marker {
            // Standalone markers without a length field.
            0x01 | 0xd0..=0xd7 | 0xd8 => continue,
            // End of image or start of scan reached without a frame header.
            0x00 => continue,
            0xd9 | 0xda => return None,
            0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf => {
                if i + 7 > bytes.len() {
                    return None;
                }
                let height = u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]) as u32;
                let width = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]) as u32;
                return Some((width, height));
            }
            _ => {
                if i + 2 > bytes.len() {
                    return None;
                }
                let segment_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
                if segment_len < 2 {
                    return None;
                }
                let next = i.checked_add(segment_len)?;
                if next > bytes.len() {
                    return None;
                }
                i = next;
            }
        }
    }
    None
}

fn webp_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 20 {
        return None;
    }
    match &bytes[12..16] {
        b"VP8 " => {
            if bytes.len() < 30 || bytes[23..26] != [0x9d, 0x01, 0x2a] {
                return None;
            }
            let width = u32::from(u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3fff);
            let height = u32::from(u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3fff);
            Some((width, height))
        }
        b"VP8L" => {
            if bytes.len() < 25 || bytes[20] != 0x2f {
                return None;
            }
            let bits = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
            let width = (bits & 0x3fff) + 1;
            let height = ((bits >> 14) & 0x3fff) + 1;
            Some((width, height))
        }
        b"VP8X" => {
            if bytes.len() < 30 {
                return None;
            }
            let width = 1
                + u32::from(bytes[24])
                + (u32::from(bytes[25]) << 8)
                + (u32::from(bytes[26]) << 16);
            let height = 1
                + u32::from(bytes[27])
                + (u32::from(bytes[28]) << 8)
                + (u32::from(bytes[29]) << 16);
            Some((width, height))
        }
        _ => None,
    }
}

/// Find the closing `>` of a tag starting at `start` (the `<` byte offset),
/// ignoring `>` characters inside single- or double-quoted attribute values.
/// Quotes only start an attribute value after `=`, so apostrophes inside
/// unquoted attribute values do not swallow the rest of the document.
fn find_tag_end(html: &str, start: usize) -> Option<usize> {
    let bytes = html.as_bytes();
    let mut quote = 0u8;
    let mut i = start + 1;
    while i < bytes.len() {
        let b = bytes[i];
        if quote != 0 {
            if b == quote {
                quote = 0;
            }
        } else if b == b'"' || b == b'\'' {
            let mut prev = i;
            while prev > start + 1 && bytes[prev - 1].is_ascii_whitespace() {
                prev -= 1;
            }
            if prev > start + 1 && bytes[prev - 1] == b'=' {
                quote = b;
            }
        } else if b == b'>' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn charset_from_content_type(content_type: &str) -> Option<String> {
    for part in content_type.split(';').skip(1) {
        let part = part.trim();
        if part.len() >= 8 && part[..8].eq_ignore_ascii_case("charset=") {
            let value = part[8..].trim().trim_matches('"').trim_matches('\'').trim();
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

/// Sniff `<meta charset>` / `<meta http-equiv="content-type">` from the head.
fn extract_charset_from_html(bytes: &[u8]) -> Option<String> {
    const SNIFF_LEN: usize = 4096;
    let head = &bytes[..bytes.len().min(SNIFF_LEN)];
    let text = String::from_utf8_lossy(head);
    let lower = text.to_ascii_lowercase();
    let mut pos = 0usize;
    while let Some(rel) = lower[pos..].find("<meta") {
        let start = pos + rel;
        let after = start + 5;
        if after < lower.len()
            && (lower.as_bytes()[after].is_ascii_alphanumeric() || lower.as_bytes()[after] == b'-')
        {
            pos = after;
            continue;
        }
        let Some(end) = find_tag_end(&text, start) else {
            break;
        };
        let tag = &text[start + 1..end];
        let attrs = parse_html_attrs(tag);
        if let Some((_, value)) = attrs.iter().find(|(k, _)| k == "charset") {
            let label = value.trim().trim_matches('"').trim_matches('\'').trim();
            if !label.is_empty() {
                return Some(label.to_string());
            }
        }
        let is_content_type = attrs
            .iter()
            .find(|(k, _)| k == "http-equiv")
            .map(|(_, v)| v.trim().eq_ignore_ascii_case("content-type"))
            .unwrap_or(false);
        if is_content_type {
            if let Some((_, content)) = attrs.iter().find(|(k, _)| k == "content") {
                if let Some(label) = charset_from_content_type(content) {
                    return Some(label);
                }
            }
        }
        pos = end + 1;
        if pos >= lower.len() {
            break;
        }
    }
    None
}

fn decode_html(bytes: &[u8], content_type: &str) -> String {
    let label =
        charset_from_content_type(content_type).or_else(|| extract_charset_from_html(bytes));
    let encoding = label
        .as_deref()
        .and_then(|l| encoding_rs::Encoding::for_label(l.as_bytes()))
        .unwrap_or(encoding_rs::UTF_8);
    let (decoded, _, _) = encoding.decode(bytes);
    decoded.into_owned()
}

fn raw_text_tag_name(trimmed: &str) -> Option<&'static str> {
    for name in [
        "script", "style", "textarea", "xmp", "iframe", "noembed", "noframes",
    ] {
        if let Some(rest) = trimmed.strip_prefix(name) {
            if rest.is_empty()
                || rest.as_bytes()[0].is_ascii_whitespace()
                || rest.as_bytes()[0] == b'/'
            {
                return Some(name);
            }
        }
    }
    None
}

fn parse_html_meta(html: &str) -> HtmlMeta {
    let lower = html.to_ascii_lowercase();
    let mut metas: Vec<(String, String)> = Vec::new();
    let mut title_tag: Option<String> = None;
    let mut title_search_done = false;
    let mut pos = 0usize;
    while let Some(rel) = lower[pos..].find('<') {
        let start = pos + rel;
        if html[start..].starts_with("<!--") {
            if let Some(rel_end) = html[start + 4..].find("-->") {
                pos = start + 4 + rel_end + 3;
                continue;
            }
            break;
        }
        let Some(end) = find_tag_end(html, start) else {
            break;
        };
        let tag = &html[start + 1..end];
        let trimmed = tag.trim_start().to_ascii_lowercase();
        if let Some(raw_tag) = raw_text_tag_name(&trimmed) {
            let close_needle = format!("</{raw_tag}");
            if let Some(rel_close) = lower[end..].find(&close_needle) {
                let close_start = end + rel_close;
                if let Some(gt) = html[close_start..].find('>') {
                    pos = close_start + gt + 1;
                    continue;
                }
            }
            break;
        }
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
            // Scan for the closing tag at most once: either the first title is
            // captured, or no closing tag exists anywhere later, so repeated
            // unclosed <title> tags cannot trigger quadratic rescanning.
            if !title_search_done {
                title_search_done = true;
                if let Some(close_rel) = lower[end..].find("</title") {
                    let raw = &html[end + 1..end + close_rel];
                    title_tag = Some(decode_html_entities(raw));
                }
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
            let tail = &input[i + 1..];
            // Bound the scan to 12 bytes: `;` is ASCII and cannot occur inside
            // a multi-byte UTF-8 sequence, so slicing at its offset is safe.
            if let Some(rel_end) = tail.as_bytes().iter().take(12).position(|&b| b == b';') {
                let entity = &tail[..rel_end];
                if let Some(ch) = decode_entity(entity) {
                    out.push(ch);
                    i += 1 + rel_end + 1;
                    continue;
                }
            }
        }
        let Some(ch) = input[i..].chars().next() else {
            break;
        };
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
            u32::from_str_radix(&entity[2..], 16)
                .ok()
                .and_then(char::from_u32)
        }
        _ if entity.starts_with('#') => entity[1..].parse::<u32>().ok().and_then(char::from_u32),
        _ => None,
    }
}

fn is_invisible_format_char(c: char) -> bool {
    matches!(
        c,
        '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}'
    )
}

fn normalize_text(input: &str, max_chars: usize) -> String {
    let cleaned: String = input
        .chars()
        .filter(|c| !is_invisible_format_char(*c))
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed
        .chars()
        .take(max_chars)
        .collect::<String>()
        .trim()
        .to_string()
}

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
        assert_eq!(
            normalize_text("A\u{200b}B\u{202e}C\u{2060}D\u{feff}E", 200),
            "ABCDE"
        );
        assert_eq!(
            decode_html_entities("A &amp; B &#39;x&#x27; &lt;y&gt;"),
            "A & B 'x' <y>"
        );
    }

    #[test]
    fn html_entity_flood_parses_in_bounded_time() {
        let flood = "&".repeat(512 * 1024);
        let html = format!(
            r#"<html><head><meta name="description" content="{flood}"><title>{flood}</title></head></html>"#
        );
        let started = std::time::Instant::now();
        let meta = parse_html_meta(&html);
        let elapsed = started.elapsed();
        let expected_description = "&".repeat(MAX_DESCRIPTION_CHARS);
        let expected_title = "&".repeat(MAX_TITLE_CHARS);
        assert!(
            elapsed < Duration::from_secs(1),
            "parsing took too long: {elapsed:?}"
        );
        assert_eq!(
            meta.description.as_deref(),
            Some(expected_description.as_str())
        );
        assert_eq!(meta.title.as_deref(), Some(expected_title.as_str()));
    }

    #[test]
    fn rejects_private_ips_and_allows_public_ips() {
        assert!(is_public_ip("8.8.8.8".parse().unwrap()));
        assert!(is_public_ip("2606:4700:4700::1111".parse().unwrap()));
        assert!(!is_public_ip("192.168.0.1".parse().unwrap()));
        assert!(!is_public_ip("169.254.169.254".parse().unwrap()));
        assert!(!is_public_ip("::1".parse().unwrap()));
        assert!(!is_public_ip("::ffff:192.168.0.1".parse().unwrap()));
        for bad in [
            "64:ff9b::a9fe:a9fe",
            "2002::1",
            "2001::1",
            "2001:2::1",
            "2001:10::1",
            "2001:20::1",
            "2001:db8::1",
            "fec0::1",
        ] {
            assert!(!is_public_ip(bad.parse().unwrap()), "should reject {bad}");
        }
    }

    #[test]
    fn client_builds() {
        assert!(client().is_ok());
    }

    #[test]
    fn repeated_title_tags_parse_in_bounded_time() {
        let html = "<title>".repeat(20_000);
        let started = std::time::Instant::now();
        let meta = parse_html_meta(&html);
        let elapsed = started.elapsed();
        assert_eq!(meta.title, None);
        assert!(
            elapsed < Duration::from_secs(1),
            "parsing took too long: {elapsed:?}"
        );
    }

    #[test]
    fn first_title_tag_wins() {
        let meta = parse_html_meta(
            "<html><head><title>First Title</title><title>Second Title</title></head></html>",
        );
        assert_eq!(meta.title.as_deref(), Some("First Title"));
    }

    #[test]
    fn resolve_redirect_accepts_safe_relative_targets() {
        let base = Url::parse("https://example.com/a/b").unwrap();
        let relative = resolve_redirect(&base, "/next").unwrap();
        assert_eq!(relative.as_str(), "https://example.com/next");
        let protocol_relative = resolve_redirect(&base, "//example.com/x").unwrap();
        assert_eq!(protocol_relative.as_str(), "https://example.com/x");
    }

    #[test]
    fn resolve_redirect_rejects_unsafe_targets() {
        let base = Url::parse("https://example.com/a").unwrap();
        for bad in [
            "file:///x",
            "https://user:pass@example.com/",
            "http://127.0.0.1/",
            "http://localhost/",
            "https://example.com:8443/",
        ] {
            assert!(resolve_redirect(&base, bad).is_err(), "should reject {bad}");
        }
    }

    #[test]
    fn content_length_cap_is_enforced() {
        assert!(content_length_allowed(None, 10));
        assert!(content_length_allowed(Some(10), 10));
        assert!(!content_length_allowed(Some(11), 10));
    }

    #[test]
    fn html_body_is_truncated_at_cap_instead_of_failing() {
        assert!(ContentKind::Html.allows_truncation());
        assert!(!ContentKind::Json.allows_truncation());
        assert!(!ContentKind::Image.allows_truncation());

        let mut out = Vec::new();
        assert!(!read_capped_chunk(&mut out, b"<title>Hi", 100, true).unwrap());
        assert!(read_capped_chunk(&mut out, &[b'x'; 200], 100, true).unwrap());
        assert_eq!(out.len(), 100);
        assert!(out.starts_with(b"<title>Hi"));

        let mut strict = Vec::new();
        assert!(read_capped_chunk(&mut strict, &[b'y'; 200], 100, false).is_err());
        assert!(strict.is_empty());
    }

    #[test]
    fn truncated_large_html_still_parses_head_metadata() {
        let mut html = String::from(
            "<html><head><title>Big Page</title><meta property=\"og:description\" content=\"Desc\"></head><body>",
        );
        html.push_str(&"x".repeat(MAX_HTML_BYTES));
        let mut out = Vec::new();
        for chunk in html.as_bytes().chunks(16 * 1024) {
            if read_capped_chunk(&mut out, chunk, MAX_HTML_BYTES, true).unwrap() {
                break;
            }
        }
        assert!(out.len() <= MAX_HTML_BYTES);
        let meta = parse_html_meta(&String::from_utf8_lossy(&out));
        assert_eq!(meta.title.as_deref(), Some("Big Page"));
        assert_eq!(meta.description.as_deref(), Some("Desc"));
    }

    #[test]
    fn parses_open_graph_tags_with_varied_attributes() {
        let html = r#"<HTML><HEAD>
            <META PROPERTY='og:title' CONTENT='Single Quoted'>
            <meta content="Description First" property="og:description">
            <meta name='og:site_name' content='Site &amp; Name'>
            <META CONTENT='https://cdn.example.com/a.png' PROPERTY='og:image'>
        </HEAD></HTML>"#;
        let meta = parse_html_meta(html);
        assert_eq!(meta.title.as_deref(), Some("Single Quoted"));
        assert_eq!(meta.description.as_deref(), Some("Description First"));
        assert_eq!(meta.site_name.as_deref(), Some("Site & Name"));
        assert_eq!(meta.image.as_deref(), Some("https://cdn.example.com/a.png"));
    }

    #[test]
    fn opengraph_provider_requires_text_metadata_or_image() {
        assert_eq!(opengraph_provider(true, false), "opengraph");
        assert_eq!(opengraph_provider(true, true), "opengraph");
        assert_eq!(opengraph_provider(false, true), "opengraph");
        assert_eq!(opengraph_provider(false, false), "fallback");
    }

    #[test]
    fn rejects_too_long_urls() {
        let prefix = "https://example.com/";
        let at_limit = format!("{prefix}{}", "a".repeat(MAX_URL_LEN - prefix.len()));
        assert!(validate_public_url(&at_limit).is_ok());
        let over_limit = format!("{prefix}{}", "a".repeat(MAX_URL_LEN - prefix.len() + 1));
        assert_eq!(
            validate_public_url(&over_limit).unwrap_err(),
            "url too long"
        );
    }

    fn png_with_size(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        bytes.extend_from_slice(&13u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
        bytes
    }

    fn jpeg_with_size(width: u16, height: u16) -> Vec<u8> {
        let mut bytes = vec![0xff, 0xd8];
        bytes.extend_from_slice(&[0xff, 0xe0, 0x00, 0x10]);
        bytes.extend_from_slice(&[0u8; 14]);
        bytes.extend_from_slice(&[0xff, 0xc0, 0x00, 0x0b, 0x08]);
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&[0x01, 0x01, 0x11, 0x00]);
        bytes
    }

    fn webp_vp8_with_size(width: u16, height: u16) -> Vec<u8> {
        let mut bytes = vec![0u8; 30];
        bytes[0..4].copy_from_slice(b"RIFF");
        bytes[8..12].copy_from_slice(b"WEBP");
        bytes[12..16].copy_from_slice(b"VP8 ");
        bytes[23..26].copy_from_slice(&[0x9d, 0x01, 0x2a]);
        bytes[26..28].copy_from_slice(&width.to_le_bytes());
        bytes[28..30].copy_from_slice(&height.to_le_bytes());
        bytes
    }

    fn webp_vp8l_with_size(width: u16, height: u16) -> Vec<u8> {
        let mut bytes = vec![0u8; 25];
        bytes[0..4].copy_from_slice(b"RIFF");
        bytes[8..12].copy_from_slice(b"WEBP");
        bytes[12..16].copy_from_slice(b"VP8L");
        bytes[20] = 0x2f;
        let bits = u32::from(width - 1) | (u32::from(height - 1) << 14);
        bytes[21..25].copy_from_slice(&bits.to_le_bytes());
        bytes
    }

    fn webp_vp8x_with_size(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = vec![0u8; 30];
        bytes[0..4].copy_from_slice(b"RIFF");
        bytes[8..12].copy_from_slice(b"WEBP");
        bytes[12..16].copy_from_slice(b"VP8X");
        let w = (width - 1).to_le_bytes();
        let h = (height - 1).to_le_bytes();
        bytes[24..27].copy_from_slice(&w[..3]);
        bytes[27..30].copy_from_slice(&h[..3]);
        bytes
    }

    #[test]
    fn parses_image_dimensions_for_all_supported_formats() {
        let png = png_with_size(640, 480);
        assert_eq!(image_dimensions("image/png", &png), Some((640, 480)));
        let jpeg = jpeg_with_size(800, 600);
        assert_eq!(image_dimensions("image/jpeg", &jpeg), Some((800, 600)));
        let vp8 = webp_vp8_with_size(320, 240);
        assert_eq!(image_dimensions("image/webp", &vp8), Some((320, 240)));
        let vp8l = webp_vp8l_with_size(1024, 768);
        assert_eq!(image_dimensions("image/webp", &vp8l), Some((1024, 768)));
        let vp8x = webp_vp8x_with_size(1920, 1080);
        assert_eq!(image_dimensions("image/webp", &vp8x), Some((1920, 1080)));
    }

    #[test]
    fn rejects_decompression_bomb_dimensions_before_returning_image() {
        let bomb = png_with_size(12000, 12000);
        assert_eq!(detect_image_mime("image/png", &bomb), Some("image/png"));
        assert_eq!(accepted_image_mime("image/png", &bomb), None);
        assert_eq!(
            accepted_image_mime("image/png", &png_with_size(640, 480)),
            Some("image/png")
        );
        assert_eq!(
            accepted_image_mime("image/jpeg", &jpeg_with_size(12000, 100)),
            None
        );
        // 3840x2160 (4K) stays inside the 8 MiB-pixel budget, 4096x4096 does not.
        assert_eq!(
            accepted_image_mime("image/webp", &webp_vp8_with_size(3840, 2160)),
            Some("image/webp")
        );
        assert_eq!(
            accepted_image_mime("image/webp", &webp_vp8_with_size(4096, 4096)),
            None
        );
    }

    #[test]
    fn thumbnail_budget_reserves_margin_for_text_preview() {
        assert_eq!(
            thumbnail_budget(Duration::from_secs(5)),
            Some(Duration::from_millis(4850))
        );
        assert_eq!(thumbnail_budget(THUMBNAIL_BUDGET_MARGIN), None);
        assert_eq!(thumbnail_budget(Duration::from_millis(100)), None);
    }

    #[test]
    fn parses_metadata_with_quoted_tag_delimiter_characters() {
        let html = r#"<html><head>
            <meta content="A > B" property="og:title">
            <meta property="og:description" content="C > D &amp; E">
            <meta name='og:site_name' content='Site > Name'>
            <meta property="og:image" content="https://cdn.example.com/a>b.png">
        </head></html>"#;
        let meta = parse_html_meta(html);
        assert_eq!(meta.title.as_deref(), Some("A > B"));
        assert_eq!(meta.description.as_deref(), Some("C > D & E"));
        assert_eq!(meta.site_name.as_deref(), Some("Site > Name"));
        assert_eq!(
            meta.image.as_deref(),
            Some("https://cdn.example.com/a>b.png")
        );

        // Apostrophes inside unquoted attribute values must not hide the real tag end.
        let unquoted = parse_html_meta(
            r#"<meta name=description content=it's><meta property="og:title" content="After"></head>"#,
        );
        assert_eq!(unquoted.description.as_deref(), Some("it's"));
        assert_eq!(unquoted.title.as_deref(), Some("After"));

        // `<` inside a quoted value is fine; an unclosed quote returns None.
        let angle = parse_html_meta(
            r#"<meta property="og:title" content="A < B > C"><meta property="og:site_name" content="Site""#,
        );
        assert_eq!(angle.title.as_deref(), Some("A < B > C"));
        assert_eq!(angle.site_name, None);
        assert_eq!(find_tag_end("<meta content=\"unterminated>", 0), None);
        assert_eq!(find_tag_end("<meta content=value", 0), None);
    }

    #[test]
    fn parses_jpeg_with_exif_app1_and_progressive_sof2() {
        let mut bytes = vec![0xff, 0xd8];
        // APP1 payload contains fake SOF0 bytes that must be skipped by segment length.
        let payload = [
            0xff, 0xc0, 0x00, 0x0b, 0x08, 0x00, 0x01, 0x00, 0x01, 0x01, 0x01, 0x11, 0x00,
        ];
        let segment_len = (2 + payload.len()) as u16;
        bytes.extend_from_slice(&[0xff, 0xe1]);
        bytes.extend_from_slice(&segment_len.to_be_bytes());
        bytes.extend_from_slice(&payload);
        // Progressive frame header (SOF2).
        bytes.extend_from_slice(&[0xff, 0xc2, 0x00, 0x0b, 0x08]);
        bytes.extend_from_slice(&768u16.to_be_bytes());
        bytes.extend_from_slice(&1024u16.to_be_bytes());
        bytes.extend_from_slice(&[0x01, 0x01, 0x11, 0x00]);
        assert_eq!(detect_image_mime("image/jpeg", &bytes), Some("image/jpeg"));
        assert_eq!(image_dimensions("image/jpeg", &bytes), Some((1024, 768)));
    }

    #[test]
    fn rejects_truncated_or_unknown_image_headers_without_error() {
        let png = png_with_size(640, 480);
        assert_eq!(image_dimensions("image/png", &png[..20]), None);
        assert_eq!(accepted_image_mime("image/png", &png[..23]), None);
        let webp = webp_vp8_with_size(640, 480);
        assert_eq!(image_dimensions("image/webp", &webp[..24]), None);
        let jpeg = jpeg_with_size(640, 480);
        assert_eq!(image_dimensions("image/jpeg", &jpeg[..10]), None);
        let mut unknown_webp = webp;
        unknown_webp[12..16].copy_from_slice(b"NOPE");
        assert_eq!(image_dimensions("image/webp", &unknown_webp), None);
    }

    #[test]
    fn decodes_html_with_declared_and_meta_charsets() {
        let bytes =
            b"<title>Caf\xe9</title><meta property=\"og:description\" content=\"Cr\xe8me\">";
        let html = decode_html(bytes, "text/html; charset=windows-1252");
        let meta = parse_html_meta(&html);
        assert_eq!(meta.title.as_deref(), Some("Café"));
        assert_eq!(meta.description.as_deref(), Some("Crème"));

        let with_meta = b"<meta charset=\"windows-1252\"><title>Caf\xe9</title>";
        let html = decode_html(with_meta, "text/html");
        assert_eq!(parse_html_meta(&html).title.as_deref(), Some("Café"));

        let http_equiv = b"<meta http-equiv=\"Content-Type\" content=\"text/html; charset=windows-1252\"><title>Na\xefve</title>";
        let html = decode_html(http_equiv, "text/html");
        assert_eq!(parse_html_meta(&html).title.as_deref(), Some("Naïve"));
    }

    #[test]
    fn ignores_markup_in_comments_script_and_style() {
        let html = r#"<html><head>
            <script>var x = '<meta property="og:title" content="Placeholder"><meta property="og:image" content="https://evil/fake.png">';</script>
            <style>/* <meta property="og:description" content="Css"> */</style>
            <!-- <meta property="og:site_name" content="Comment"> -->
            <meta property="og:title" content="Real Title">
            <meta property="og:image" content="https://cdn.example.com/real.png">
        </head></html>"#;
        let meta = parse_html_meta(html);
        assert_eq!(meta.title.as_deref(), Some("Real Title"));
        assert_eq!(
            meta.image.as_deref(),
            Some("https://cdn.example.com/real.png")
        );
        assert_eq!(meta.description, None);
        assert_eq!(meta.site_name, None);
    }

    #[test]
    fn exact_html_cap_stops_reading_without_stalling() {
        let mut out = Vec::new();
        assert!(!read_capped_chunk(&mut out, b"abcd", 4, true).unwrap());
        assert_eq!(out, b"abcd");
        assert!(reached_truncation_cap(out.len(), 4, true));
        assert!(!reached_truncation_cap(out.len(), 4, false));
        assert!(reached_truncation_cap(5, 4, true));
    }

    #[test]
    fn body_read_errors_preserve_timeout_classification() {
        assert_eq!(body_read_error_message(true), "body read timed out");
        assert_eq!(body_read_error_message(false), "body read failed");
        assert!(body_read_error_message(true).contains("timed out"));
    }

    #[test]
    fn disabled_guard_rejects_before_any_fetch() {
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let error =
            tauri::async_runtime::block_on(fetch_link_preview("https://example.com/", || {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                false
            }))
            .unwrap_err();
        assert_eq!(error, "link previews disabled");
        assert!(calls.load(std::sync::atomic::Ordering::SeqCst) >= 1);
    }

    #[test]
    fn run_while_enabled_cancels_pending_work_on_disable() {
        let enabled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let toggler = enabled.clone();
        let result = tauri::async_runtime::block_on(async move {
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(Duration::from_millis(150)).await;
                toggler.store(false, std::sync::atomic::Ordering::SeqCst);
            });
            run_while_enabled(
                &|| enabled.load(std::sync::atomic::Ordering::SeqCst),
                std::future::pending::<Result<u8, String>>(),
            )
            .await
        });
        assert_eq!(result.unwrap_err(), "link previews disabled");
    }
}
