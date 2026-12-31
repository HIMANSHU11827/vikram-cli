//! Fetching an inbound chat attachment into something a model can be shown.
//!
//! Adapters record `media_urls` / `media_types` on a [`MessageEvent`](crate::event::MessageEvent),
//! but a gateway turn used to be text-only: the attachment was parsed and then dropped on the
//! floor, so the model never saw the picture the operator sent. This module closes that gap. It
//! turns the URLs of one event into inline base64 images, which the host attaches to the turn's
//! message as [`ImageSource`](vikram_contracts::ImageSource) `Data` blocks.
//!
//! Everything here treats the URL and the response as hostile input:
//!
//! - **Scheme.** Only `http` and `https`. A `file:`, `ftp:` or `mailto:` URL is refused before any
//!   transport is asked for it. A bare local path is read only when it is a direct child of the
//!   process temp dir inside an adapter's own media cache (for example `vikram-line-*` or
//!   `vikram-email-media/*`), never a symlink and never an arbitrary path from a payload.
//! - **Server-side request forgery.** The gateway runs next to the runtime, so a peer that can
//!   make it fetch `http://169.254.169.254/…` or `http://10.0.0.5:6379/` turns the assistant into
//!   a proxy for the local network. [`MediaFetchLimits::allow_private`] is off by default and the
//!   guard refuses `localhost`, `*.localhost`, `*.local`, `*.internal`, and every literal
//!   loopback, private, link-local and ULA address in both families — unless an operator has
//!   explicitly opted in.
//! - **Content.** The declared `Content-Type` is ignored. The type is derived from the payload's
//!   magic bytes; anything that is not a PNG, JPEG, GIF or WebP is skipped, so an error page or a
//!   redirect body never reaches a model as an "image".
//! - **Size.** At most [`MediaFetchLimits::max_items`] images, each at most
//!   [`MediaFetchLimits::max_bytes`] bytes. A URL that fails, is too large, is empty or is not an
//!   image costs only that URL: the caller still gets every image that did work, and the reason
//!   for each skip.
//!
//! Limitations, stated so they are not mistaken for guarantees:
//!
//! - The guard above is lexical: it sees the text of the URL. The real transport's byte client
//!   closes the DNS-rebinding gap by resolving each host once, refusing the fetch when any
//!   answer is private (unless the operator opted in), and dialing only the vetted addresses —
//!   see `ReqwestTransport`'s byte client in [`crate::transport`]. A custom [`Transport`]
//!   that does not do the same is only covered by the lexical check.
//! - Redirects are not followed: the byte transport is built with `redirect::Policy::none()`, so a
//!   public URL that answers 302 to a private one is refused rather than re-checked.
//! - Only still images are fetched. Video, audio, PDFs and platform-specific sticker/animation
//!   payloads are skipped even when the adapter recorded a URL for them.
//! - The byte cap is enforced while the body streams in; a response that exceeds it aborts the
//!   download instead of buffering the whole payload first.

use vikram_contracts::ImageSource;

use crate::transport::{BytesResponse, HttpRequest, Transport, TransportError};

/// How much of an event's media one turn is allowed to inline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MediaFetchLimits {
    /// At most this many images are returned.
    pub max_items: usize,
    /// Per-image ceiling, in bytes, on the payload as received.
    pub max_bytes: usize,
    /// Fetch from loopback / private / link-local / ULA addresses. Off by default; only an
    /// operator who is deliberately talking to a local bridge should turn it on.
    pub allow_private: bool,
}

impl Default for MediaFetchLimits {
    fn default() -> Self {
        Self {
            max_items: 4,
            max_bytes: 10 * 1024 * 1024,
            allow_private: false,
        }
    }
}

/// One attachment that is ready to be inlined into a turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchedImage {
    /// The type sniffed from the payload, never the one the server declared.
    pub mime: String,
    /// Standard, padded base64 of the raw bytes (no `data:` prefix).
    pub base64: String,
}

impl FetchedImage {
    /// The [`ImageSource`] an image travels as: inline data, because the provider may not be able
    /// to reach the platform's private or expiring attachment URL.
    pub fn into_source(self) -> ImageSource {
        ImageSource::data(self.mime, self.base64)
    }
}

/// Fetch the images behind `urls`, reporting what was skipped and why.
///
/// `declared_types` is the adapter's per-attachment type list, parallel to `urls` but allowed to
/// be shorter: a concrete non-image declaration (`video/mp4`, `application/pdf`, …) skips the
/// download entirely, because the payload could never pass the image sniff anyway. An empty slot,
/// `application/octet-stream` or anything that does not parse as `type/subtype` is "unknown" and
/// falls back to fetching and sniffing, exactly as an untyped URL always did.
///
/// The reasons never contain the URL or any part of a payload: an attachment URL is routinely a
/// signed, expiring one, and this string ends up on a terminal. They are safe to log.
pub async fn fetch_images_with_skips(
    transport: &dyn Transport,
    urls: &[String],
    declared_types: &[String],
    limits: &MediaFetchLimits,
) -> (Vec<FetchedImage>, Vec<String>) {
    let mut images = Vec::new();
    let mut skipped = Vec::new();
    for (index, url) in urls.iter().enumerate() {
        if images.len() >= limits.max_items {
            skipped.push(format!(
                "only the first {} attachment(s) are inlined",
                limits.max_items
            ));
            break;
        }
        if let Some(mime) = declared_non_image(
            declared_types
                .get(index)
                .map(String::as_str)
                .unwrap_or_default(),
        ) {
            skipped.push(format!("the attachment is declared {mime}, not an image"));
            continue;
        }
        match fetch_one(transport, url, limits).await {
            Ok(image) => images.push(image),
            Err(reason) => skipped.push(reason),
        }
    }
    (images, skipped)
}

/// Fetch the images behind `urls`, keeping only the ones that worked.
pub async fn fetch_images(
    transport: &dyn Transport,
    urls: &[String],
    declared_types: &[String],
    limits: &MediaFetchLimits,
) -> Vec<FetchedImage> {
    fetch_images_with_skips(transport, urls, declared_types, limits)
        .await
        .0
}

/// The normalized MIME an adapter declared for an attachment, when that declaration already rules
/// out an inlinable image. `None` means "maybe an image": the type is missing, empty,
/// `application/octet-stream` (the adapters' "unknown binary" answer), malformed, or `image/*`.
fn declared_non_image(declared: &str) -> Option<String> {
    let mime = declared
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let (major, minor) = mime.split_once('/')?;
    if major.is_empty() || minor.is_empty() || major == "image" {
        return None;
    }
    if mime == "application/octet-stream" {
        return None;
    }
    // A declared type only vetoes a download when it looks like a real MIME token; anything else
    // (a platform's coarse label like "file", a path, prose) is treated as unknown.
    if mime.len() > 127
        || !mime
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '/' | '-' | '_' | '.'))
    {
        return None;
    }
    Some(mime)
}

/// Raw bytes fetched under the guarded URL policy, plus the server's response metadata.
pub(crate) struct FetchedMediaBytes {
    pub(crate) body: Vec<u8>,
    pub(crate) content_type: Option<String>,
}

/// Fetch the raw bytes of one attachment URL through the same guarded path inbound images
/// use: scheme and private-target checks first, then the byte-capped, DNS-pinned transport.
/// No content sniffing — the caller decides what the bytes are for, which is what an outbound
/// `MediaSource::Url` needs when the platform requires held bytes rather than a remote reference.
///
/// The reasons never contain the URL or any part of a payload; they are safe to log.
pub(crate) async fn fetch_media_bytes(
    transport: &dyn Transport,
    url: &str,
    limits: &MediaFetchLimits,
) -> Result<Vec<u8>, String> {
    Ok(fetch_media_bytes_with_content_type(transport, url, limits)
        .await?
        .body)
}

/// Like [`fetch_media_bytes`], but also returns the server's `Content-Type` when the transport
/// exposes it. The value is returned raw; callers that put it on the wire must validate/normalize
/// it first.
pub(crate) async fn fetch_media_bytes_with_content_type(
    transport: &dyn Transport,
    url: &str,
    limits: &MediaFetchLimits,
) -> Result<FetchedMediaBytes, String> {
    let host = host_of(url)?;
    if !limits.allow_private
        && let Some(reason) = private_target(&host)
    {
        return Err(reason.to_string());
    }
    // The transport's error text can quote the URL (query string included), so it is replaced
    // rather than forwarded.
    let BytesResponse { body, content_type } = transport
        .execute_bytes_response(HttpRequest::get(url), limits.max_bytes)
        .await
        .map_err(|err| match err {
            TransportError::TooLarge(_) => format!(
                "the attachment is larger than the {} byte limit",
                limits.max_bytes
            ),
            _ => "the attachment could not be downloaded".to_string(),
        })?;
    if body.is_empty() {
        return Err("the attachment was empty".to_string());
    }
    if body.len() > limits.max_bytes {
        return Err(format!(
            "the attachment is larger than the {} byte limit",
            limits.max_bytes
        ));
    }
    Ok(FetchedMediaBytes { body, content_type })
}

/// Decode a `data:<mime>;base64,<payload>` image URL produced by an adapter for platform
/// payloads that arrive inline instead of at a fetchable http(s) URL. The bytes get the same
/// magic-byte sniff and size cap as a downloaded attachment.
fn decode_data_url(url: &str, limits: &MediaFetchLimits) -> Result<Vec<u8>, String> {
    let rest = url
        .strip_prefix("data:")
        .ok_or_else(|| "the attachment URL is not a data URL".to_string())?;
    let (meta, payload) = rest
        .split_once(',')
        .ok_or_else(|| "the inline attachment is malformed".to_string())?;
    let base64 = meta
        .split(';')
        .any(|part| part.trim().eq_ignore_ascii_case("base64"));
    if !base64 {
        return Err("only base64 inline attachments are supported".to_string());
    }
    let body = base64_decode(payload.trim())
        .map_err(|_| "the inline attachment is not valid base64".to_string())?;
    if body.is_empty() {
        return Err("the attachment was empty".to_string());
    }
    if body.len() > limits.max_bytes {
        return Err(format!(
            "the attachment is larger than the {} byte limit",
            limits.max_bytes
        ));
    }
    Ok(body)
}

/// Whether `path` is one of the adapter-owned cached media files the host is willing to read.
///
/// This is deliberately narrower than "any local file": adapters (LINE, Email, Buzz) download
/// hostile inbound attachments into the process temp dir. Any other local path — including a
/// symlink placed inside the cache, or a path supplied verbatim by a platform payload — is
/// refused so a chat peer can never turn the gateway into a local file reader.
fn is_adapter_cache_file(path: &std::path::Path) -> bool {
    if !path.is_absolute() {
        return false;
    }
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let Some(parent) = path.parent() else {
        return false;
    };
    let temp = std::env::temp_dir();
    if parent == temp {
        return [
            "vikram-line-",
            "vikram-buzz-",
            "vikram-matrix-",
            "vikram-whatsapp-cloud-",
            "vikram-whatsapp-",
            "vikram-signal-",
            "vikram-bluebubbles-",
            "vikram-simplex-",
            "vikram-wecom-",
            "vikram-weixin-",
        ]
        .iter()
        .any(|prefix| name.starts_with(prefix));
    }
    parent == temp.join("vikram-email-media") && !name.is_empty() && name != "." && name != ".."
}

/// Read one adapter-cached attachment with the same size cap as a downloaded image.
fn read_cached_media(path: &str, limits: &MediaFetchLimits) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let path = std::path::Path::new(path);
    if !is_adapter_cache_file(path) {
        return Err("the attachment URL is not a data URL or an adapter cache file".to_string());
    }
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|_| "the cached attachment could not be read".to_string())?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err("the cached attachment is not a regular file".to_string());
    }
    if metadata.len() > limits.max_bytes as u64 {
        return Err(format!(
            "the attachment is larger than the {} byte limit",
            limits.max_bytes
        ));
    }
    let file = std::fs::File::open(path)
        .map_err(|_| "the cached attachment could not be opened".to_string())?;
    let mut body = Vec::with_capacity(metadata.len() as usize);
    file.take(limits.max_bytes as u64 + 1)
        .read_to_end(&mut body)
        .map_err(|_| "the cached attachment could not be read".to_string())?;
    if body.len() > limits.max_bytes {
        return Err(format!(
            "the attachment is larger than the {} byte limit",
            limits.max_bytes
        ));
    }
    if body.is_empty() {
        return Err("the attachment was empty".to_string());
    }
    Ok(body)
}

/// True when `url` is an absolute http(s) URL whose literal host is safe to fetch without
/// operator opt-in. Mirrors Hermes `is_safe_url` for the lexical half; the transport still
/// re-checks every resolved address and refuses redirects.
pub(crate) fn is_safe_public_url(url: &str) -> bool {
    host_of(url)
        .map(|host| private_target(&host).is_none())
        .unwrap_or(false)
}

/// Fetch one URL and vouch for the result. `Err` carries a reason safe to log.
async fn fetch_one(
    transport: &dyn Transport,
    url: &str,
    limits: &MediaFetchLimits,
) -> Result<FetchedImage, String> {
    let body = if url.starts_with("data:") {
        decode_data_url(url, limits)?
    } else if url.starts_with("http://") || url.starts_with("https://") {
        fetch_media_bytes(transport, url, limits).await?
    } else {
        read_cached_media(url, limits)?
    };
    let mime = sniff_image(&body)
        .ok_or_else(|| "the attachment is not a png, jpeg, gif or webp image".to_string())?;
    Ok(FetchedImage {
        mime: mime.to_string(),
        base64: base64_encode(&body),
    })
}

/// The lowercased host of an `http`/`https` URL: no userinfo, no port, no IPv6 brackets.
fn host_of(url: &str) -> Result<String, String> {
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| "the attachment URL is not absolute".to_string())?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err("only http and https attachments are fetched".to_string());
    }
    // The authority ends where the path, query or fragment begins.
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = rest.get(..end).unwrap_or_default();
    // Userinfo is not part of the host; take everything after the last `@`.
    let host_port = match authority.rsplit_once('@') {
        Some((_, after)) => after,
        None => authority,
    };
    if let Some(bracketed) = host_port.strip_prefix('[') {
        let close = bracketed
            .find(']')
            .ok_or_else(|| "the attachment URL has a malformed IPv6 host".to_string())?;
        let host = bracketed.get(..close).unwrap_or_default();
        if host.is_empty() {
            return Err("the attachment URL has no host".to_string());
        }
        return Ok(host.to_ascii_lowercase());
    }
    // A trailing `:port` is dropped; a colon that is not followed by digits is not a port.
    let host = match host_port.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => host,
        _ => host_port,
    };
    if host.is_empty() {
        return Err("the attachment URL has no host".to_string());
    }
    Ok(host.to_ascii_lowercase())
}

/// Why a host must not be fetched, or `None` when it is a public name or address.
///
/// This is a lexical check: it sees the text of the URL, not what the resolver will answer. The
/// real transport re-checks every resolved address before dialing; see the module docs.
pub(crate) fn private_target(host: &str) -> Option<&'static str> {
    if host == "localhost" || host.ends_with(".localhost") {
        return Some("localhost attachments are refused");
    }
    if host.ends_with(".local") {
        return Some("*.local attachments are refused");
    }
    // Non-literal names like `metadata.internal` are the cloud-metadata convention.
    if host.ends_with(".internal") {
        return Some("*.internal attachments are refused");
    }
    if let Ok(address) = host.parse::<std::net::IpAddr>() {
        return if private_address(address) {
            Some("private, loopback or link-local attachments are refused")
        } else {
            None
        };
    }
    // `http://2130706433/` and `http://1.2.3/` are hostnames to this parser but addresses to a
    // resolver, so a numeric-looking name that is not a plain address is refused outright.
    if looks_numeric(host) {
        return Some("numeric host names are refused");
    }
    None
}

fn looks_numeric(host: &str) -> bool {
    let labels = host
        .split('.')
        .filter(|label| !label.is_empty())
        .collect::<Vec<_>>();
    !labels.is_empty() && labels.iter().all(|label| numeric_label(label))
}

/// `123`, `0x7f` — the two spellings a resolver may read as one octet of an address.
fn numeric_label(label: &str) -> bool {
    if let Some(digits) = label
        .strip_prefix("0x")
        .or_else(|| label.strip_prefix("0X"))
    {
        return !digits.is_empty() && digits.chars().all(|c| c.is_ascii_hexdigit());
    }
    !label.is_empty() && label.chars().all(|c| c.is_ascii_digit())
}

pub(crate) fn private_address(address: std::net::IpAddr) -> bool {
    match address {
        std::net::IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.octets()[0] == 0
        }
        std::net::IpAddr::V6(v6) => {
            if v6.is_loopback() || v6.is_unspecified() {
                return true;
            }
            // `::ffff:10.0.0.1` is a private IPv4 address wearing an IPv6 hat.
            if let Some(v4) = v6.to_ipv4_mapped() {
                return private_address(std::net::IpAddr::V4(v4));
            }
            let segments = v6.segments();
            (segments[0] & 0xfe00) == 0xfc00 // fc00::/7, unique local
                || (segments[0] & 0xffc0) == 0xfe80 // fe80::/10, link local
        }
    }
}

/// The MIME type of an image payload, from its magic bytes only.
pub(crate) fn sniff_image(bytes: &[u8]) -> Option<&'static str> {
    const PNG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    if bytes.starts_with(&PNG) {
        return Some("image/png");
    }
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some("image/jpeg");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    None
}

/// Standard, padded base64 (RFC 4648 §4). Hand-rolled because this crate may not add a
/// dependency for sixteen lines of arithmetic.
pub(crate) fn base64_encode(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let first = chunk.first().copied().unwrap_or(0) as u32;
        let second = chunk.get(1).copied().unwrap_or(0) as u32;
        let third = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (first << 16) | (second << 8) | third;
        out.push(ALPHABET[(triple >> 18) as usize & 0x3f] as char);
        out.push(ALPHABET[(triple >> 12) as usize & 0x3f] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[(triple >> 6) as usize & 0x3f] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[triple as usize & 0x3f] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// The inverse of [`base64_encode`]: standard padded base64 back to bytes. `Err` on a length
/// that is not a multiple of four, padding anywhere but the tail, or a non-alphabet byte.
pub(crate) fn base64_decode(data: &str) -> Result<Vec<u8>, String> {
    fn value(byte: u8) -> Option<u32> {
        match byte {
            b'A'..=b'Z' => Some(u32::from(byte - b'A')),
            b'a'..=b'z' => Some(u32::from(byte - b'a') + 26),
            b'0'..=b'9' => Some(u32::from(byte - b'0') + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    if !data.len().is_multiple_of(4) {
        return Err("base64 length is not a multiple of four".to_string());
    }
    let mut out = Vec::with_capacity(data.len() / 4 * 3);
    for chunk in data.as_bytes().chunks(4) {
        let padding = chunk.iter().rev().take_while(|&&byte| byte == b'=').count();
        if padding > 2 || chunk[..4 - padding].contains(&b'=') {
            return Err("malformed base64 padding".to_string());
        }
        let mut triple = 0u32;
        for (index, &byte) in chunk.iter().enumerate() {
            triple <<= 6;
            if index < 4 - padding {
                triple |=
                    value(byte).ok_or_else(|| "base64 holds a non-alphabet byte".to_string())?;
            }
        }
        out.push((triple >> 16) as u8);
        if padding < 2 {
            out.push((triple >> 8) as u8);
        }
        if padding < 1 {
            out.push(triple as u8);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::{HttpResponse, TransportError};
    use async_trait::async_trait;
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// The four formats the sniffer knows, with the smallest payload that identifies each.
    fn png() -> Vec<u8> {
        vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x01]
    }

    fn jpeg() -> Vec<u8> {
        vec![0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10]
    }

    fn gif() -> Vec<u8> {
        b"GIF89a\x01\x00\x01\x00".to_vec()
    }

    fn webp() -> Vec<u8> {
        let mut bytes = b"RIFF".to_vec();
        bytes.extend_from_slice(&[0x24, 0x00, 0x00, 0x00]);
        bytes.extend_from_slice(b"WEBPVP8 ");
        bytes
    }

    /// A transport that answers with the body registered for a URL and counts the requests it
    /// was asked to make. A URL with no registered body answers with an error, like a 404 or a
    /// connection that dropped.
    struct MockTransport {
        bodies: BTreeMap<String, Vec<u8>>,
        requests: AtomicUsize,
        /// The `max_bytes` each `execute_bytes` call was handed, in order. The mock does not
        /// enforce the cap itself, so the post-download check in `fetch_one` still applies.
        byte_limits: Mutex<Vec<usize>>,
    }

    impl MockTransport {
        fn with(pairs: &[(&str, Vec<u8>)]) -> Self {
            Self {
                bodies: pairs
                    .iter()
                    .map(|(url, body)| ((*url).to_string(), body.clone()))
                    .collect(),
                requests: AtomicUsize::new(0),
                byte_limits: Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> usize {
            self.requests.load(Ordering::SeqCst)
        }

        fn byte_limits(&self) -> Vec<usize> {
            self.byte_limits
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .clone()
        }
    }

    #[async_trait]
    impl Transport for MockTransport {
        async fn execute(&self, _request: HttpRequest) -> Result<HttpResponse, TransportError> {
            Err(TransportError::Request(
                "the mock only speaks bytes".to_string(),
            ))
        }

        async fn execute_bytes(
            &self,
            request: HttpRequest,
            max_bytes: usize,
        ) -> Result<Vec<u8>, TransportError> {
            self.requests.fetch_add(1, Ordering::SeqCst);
            self.byte_limits
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .push(max_bytes);
            match self.bodies.get(&request.url) {
                Some(body) => Ok(body.clone()),
                None => Err(TransportError::Request("404 not found".to_string())),
            }
        }
    }

    struct ContentTypeTransport;

    #[async_trait]
    impl Transport for ContentTypeTransport {
        async fn execute(&self, _request: HttpRequest) -> Result<HttpResponse, TransportError> {
            Err(TransportError::Request(
                "the mock only speaks bytes".to_string(),
            ))
        }

        async fn execute_bytes_response(
            &self,
            _request: HttpRequest,
            _max_bytes: usize,
        ) -> Result<BytesResponse, TransportError> {
            Ok(BytesResponse {
                body: b"raw-bytes".to_vec(),
                content_type: Some("image/png; charset=binary".to_string()),
            })
        }
    }

    fn urls(list: &[&str]) -> Vec<String> {
        list.iter().map(|url| (*url).to_string()).collect()
    }

    fn types(list: &[&str]) -> Vec<String> {
        list.iter().map(|kind| (*kind).to_string()).collect()
    }

    #[test]
    fn base64_matches_the_rfc_4648_vectors() {
        // RFC 4648 §10, the canonical test vectors, padded to a multiple of four.
        for (input, expected) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64_encode(input.as_bytes()), expected, "{input:?}");
        }
        // A full 0x00..=0xff sweep exercises every fragment length in one pass.
        let all: Vec<u8> = (0..=255u8).collect();
        let encoded = base64_encode(&all);
        assert_eq!(encoded.len(), 344);
        assert!(encoded.starts_with("AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8gISIj"));
        assert!(encoded.ends_with("+fr7/P3+/w=="));
    }

    #[test]
    fn the_sniffer_reads_each_format_and_refuses_anything_else() {
        assert_eq!(sniff_image(&png()), Some("image/png"));
        assert_eq!(sniff_image(&jpeg()), Some("image/jpeg"));
        assert_eq!(sniff_image(&gif()), Some("image/gif"));
        assert_eq!(sniff_image(&webp()), Some("image/webp"));
        // GIF87a is the older spelling of the same format.
        assert_eq!(sniff_image(b"GIF87a......"), Some("image/gif"));
        // An HTML error page, a JSON body, a RIFF WAV file, a truncated header and nothing at all.
        assert_eq!(sniff_image(b"<!doctype html><h1>404</h1>"), None);
        assert_eq!(sniff_image(b"{\"error\":\"gone\"}"), None);
        let mut wav = b"RIFF".to_vec();
        wav.extend_from_slice(&[0x24, 0x00, 0x00, 0x00]);
        wav.extend_from_slice(b"WAVEfmt ");
        assert_eq!(sniff_image(&wav), None);
        assert_eq!(sniff_image(&[0x89, b'P']), None);
        assert_eq!(sniff_image(b""), None);
    }

    #[test]
    fn the_host_is_taken_from_the_url_without_userinfo_port_or_brackets() {
        assert_eq!(
            host_of("https://user:secret@cdn.example.test:8443/a.png?x=1"),
            Ok("cdn.example.test".to_string())
        );
        assert_eq!(
            host_of("HTTPS://Example.TEST/a"),
            Ok("example.test".to_string())
        );
        assert_eq!(host_of("http://[::1]:8080/a.png"), Ok("::1".to_string()));
        assert_eq!(
            host_of("http://example.test:443"),
            Ok("example.test".to_string())
        );
        assert!(host_of("file:///etc/passwd").is_err());
        assert!(host_of("/relative/a.png").is_err());
        assert!(host_of("http:///a.png").is_err());
        assert!(host_of("http://[::1/a.png").is_err());
    }

    #[tokio::test]
    async fn every_private_and_loopback_form_is_refused_before_a_request_is_made() {
        let refused = [
            // IPv4: RFC 1918, link-local, loopback, this-network, broadcast.
            "http://127.0.0.1/a.png",
            "http://127.255.255.254/a.png",
            "http://10.0.0.1/a.png",
            "http://10.255.255.255/a.png",
            "http://172.16.0.1/a.png",
            "http://172.31.255.255/a.png",
            "http://192.168.0.1/a.png",
            "http://169.254.169.254/latest/meta-data/",
            "http://0.0.0.0/a.png",
            "http://255.255.255.255/a.png",
            // IPv6: loopback, unique-local, link-local, and IPv4-mapped privates.
            "http://[::1]/a.png",
            "http://[fc00::1]/a.png",
            "http://[fd12:3456:789a::1]/a.png",
            "http://[fe80::1]/a.png",
            "http://[::ffff:127.0.0.1]/a.png",
            "http://[::ffff:10.1.2.3]/a.png",
            // Names.
            "http://localhost/a.png",
            "http://LOCALHOST/a.png",
            "http://api.localhost/a.png",
            "http://printer.local/a.png",
            "http://metadata.internal/a.png",
            "http://svc.cluster.internal/a.png",
            // Encodings a resolver may read as an address.
            "http://2130706433/a.png",
            "http://0x7f.0.0.1/a.png",
            // Schemes that never leave the machine or are not HTTP at all.
            "file:///etc/passwd",
            "ftp://example.test/a.png",
            "mailto:someone@example.test",
            "gopher://example.test/a.png",
        ];
        // A public host is registered so the guard cannot pass by accident: if a "private" URL
        // slipped through it would be fetched, fail the lookup and show up as a skip anyway. The
        // request counter is what actually proves nothing was asked for.
        let transport = MockTransport::with(&[("https://cdn.example.test/a.png", png())]);
        for url in refused {
            let (images, skipped) = fetch_images_with_skips(
                &transport,
                &urls(&[url]),
                &[],
                &MediaFetchLimits::default(),
            )
            .await;
            assert!(images.is_empty(), "{url} produced an image");
            assert_eq!(skipped.len(), 1, "{url} was not reported");
            assert!(!skipped[0].is_empty(), "{url} skipped without a reason");
        }
        assert_eq!(transport.calls(), 0, "a refused URL must not be fetched");

        // The positive control: the same fetch machinery does work on a public host, so the
        // refusals above are the guard's doing and not a broken mock.
        let allowed = fetch_images(
            &transport,
            &urls(&["https://cdn.example.test/a.png"]),
            &[],
            &MediaFetchLimits::default(),
        )
        .await;
        assert_eq!(allowed.len(), 1);
        assert_eq!(transport.calls(), 1);
    }

    #[tokio::test]
    async fn a_public_https_url_is_fetched_and_sniffed() {
        let transport = MockTransport::with(&[("https://cdn.example.test/a.png", png())]);
        let images = fetch_images(
            &transport,
            &urls(&["https://cdn.example.test/a.png"]),
            &types(&["image/png"]),
            &MediaFetchLimits::default(),
        )
        .await;
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].mime, "image/png");
        assert_eq!(images[0].base64, base64_encode(&png()));
        assert_eq!(
            images[0].clone().into_source(),
            ImageSource::data("image/png", base64_encode(&png()))
        );
    }

    #[tokio::test]
    async fn the_declared_content_type_is_ignored_in_favour_of_the_magic_bytes() {
        // Every URL was recorded as an image by its adapter; only the payload decides.
        let transport = MockTransport::with(&[
            ("https://cdn.example.test/a", png()),
            ("https://cdn.example.test/b", jpeg()),
            ("https://cdn.example.test/c", gif()),
            ("https://cdn.example.test/d", webp()),
            ("https://cdn.example.test/e", b"<html>404</html>".to_vec()),
        ]);
        let (images, skipped) = fetch_images_with_skips(
            &transport,
            &urls(&[
                "https://cdn.example.test/a",
                "https://cdn.example.test/b",
                "https://cdn.example.test/c",
                "https://cdn.example.test/d",
                "https://cdn.example.test/e",
            ]),
            &types(&[
                "image/png",
                "image/png",
                "image/gif",
                "image/webp",
                "application/octet-stream",
            ]),
            // Five URLs, so the item cap is lifted: this test is about the payload, not the count.
            &MediaFetchLimits {
                max_items: 8,
                ..MediaFetchLimits::default()
            },
        )
        .await;
        assert_eq!(
            images
                .iter()
                .map(|image| image.mime.as_str())
                .collect::<Vec<_>>(),
            vec!["image/png", "image/jpeg", "image/gif", "image/webp"]
        );
        assert_eq!(skipped.len(), 1);
        assert!(skipped[0].contains("not a png"));
    }

    #[tokio::test]
    async fn an_empty_body_is_skipped() {
        let transport = MockTransport::with(&[("https://cdn.example.test/a.png", Vec::new())]);
        let (images, skipped) = fetch_images_with_skips(
            &transport,
            &urls(&["https://cdn.example.test/a.png"]),
            &[],
            &MediaFetchLimits::default(),
        )
        .await;
        assert!(images.is_empty());
        assert_eq!(skipped, vec!["the attachment was empty".to_string()]);
    }

    #[tokio::test]
    async fn an_oversized_body_is_skipped_and_the_next_one_still_arrives() {
        let transport = MockTransport::with(&[
            ("https://cdn.example.test/big.png", png()),
            // Eight bytes: the shortest payload that still sniffs as a PNG.
            ("https://cdn.example.test/small.png", png()[..8].to_vec()),
        ]);
        let limits = MediaFetchLimits {
            max_bytes: 9,
            ..MediaFetchLimits::default()
        };
        let (images, skipped) = fetch_images_with_skips(
            &transport,
            &urls(&[
                "https://cdn.example.test/big.png",
                "https://cdn.example.test/small.png",
            ]),
            &[],
            &limits,
        )
        .await;
        assert_eq!(images.len(), 1, "the small image still arrives");
        assert_eq!(images[0].mime, "image/png");
        assert_eq!(
            skipped,
            vec!["the attachment is larger than the 9 byte limit".to_string()]
        );
        assert_eq!(transport.byte_limits(), vec![9, 9]);
    }

    /// A transport that enforces the cap while streaming reports `TooLarge`; the skip reason must
    /// be the same "larger than the limit" message a post-download check would have produced.
    struct StreamingCapTransport;

    #[async_trait]
    impl Transport for StreamingCapTransport {
        async fn execute(&self, _request: HttpRequest) -> Result<HttpResponse, TransportError> {
            Err(TransportError::Request(
                "the mock only speaks bytes".to_string(),
            ))
        }

        async fn execute_bytes(
            &self,
            _request: HttpRequest,
            max_bytes: usize,
        ) -> Result<Vec<u8>, TransportError> {
            Err(TransportError::TooLarge(max_bytes))
        }
    }

    #[tokio::test]
    async fn a_transport_that_aborts_on_the_cap_is_reported_as_too_large() {
        let limits = MediaFetchLimits {
            max_bytes: 9,
            ..MediaFetchLimits::default()
        };
        let (images, skipped) = fetch_images_with_skips(
            &StreamingCapTransport,
            &urls(&["https://cdn.example.test/big.png"]),
            &[],
            &limits,
        )
        .await;
        assert!(images.is_empty());
        assert_eq!(
            skipped,
            vec!["the attachment is larger than the 9 byte limit".to_string()]
        );
    }

    #[tokio::test]
    async fn the_item_cap_stops_the_fetch_and_says_so() {
        let transport = MockTransport::with(&[
            ("https://cdn.example.test/1.png", png()),
            ("https://cdn.example.test/2.png", png()),
            ("https://cdn.example.test/3.png", png()),
        ]);
        let limits = MediaFetchLimits {
            max_items: 2,
            ..MediaFetchLimits::default()
        };
        let (images, skipped) = fetch_images_with_skips(
            &transport,
            &urls(&[
                "https://cdn.example.test/1.png",
                "https://cdn.example.test/2.png",
                "https://cdn.example.test/3.png",
            ]),
            &[],
            &limits,
        )
        .await;
        assert_eq!(images.len(), 2);
        assert_eq!(transport.calls(), 2, "the third URL is never fetched");
        assert_eq!(skipped.len(), 1);
        assert!(skipped[0].contains("only the first 2 attachment(s)"));

        // Zero is a legal policy too: nothing is fetched at all.
        let none = MediaFetchLimits {
            max_items: 0,
            ..MediaFetchLimits::default()
        };
        let (images, skipped) = fetch_images_with_skips(
            &transport,
            &urls(&["https://cdn.example.test/1.png"]),
            &[],
            &none,
        )
        .await;
        assert!(images.is_empty());
        assert_eq!(skipped.len(), 1);
        assert_eq!(transport.calls(), 2);
    }

    #[tokio::test]
    async fn a_failed_response_skips_only_that_url() {
        // `missing.png` is not registered, so the mock answers with a transport error, which is
        // what a 404 or a dropped connection looks like to this layer.
        let transport = MockTransport::with(&[("https://cdn.example.test/ok.png", png())]);
        let (images, skipped) = fetch_images_with_skips(
            &transport,
            &urls(&[
                "https://cdn.example.test/missing.png",
                "https://cdn.example.test/ok.png",
            ]),
            &[],
            &MediaFetchLimits::default(),
        )
        .await;
        assert_eq!(images.len(), 1);
        assert_eq!(
            skipped,
            vec!["the attachment could not be downloaded".to_string()]
        );
        assert_eq!(transport.calls(), 2);
    }

    #[tokio::test]
    async fn allow_private_lets_an_operator_reach_a_local_bridge() {
        let transport = MockTransport::with(&[("http://127.0.0.1:9000/a.png", png())]);
        let denied = fetch_images(
            &transport,
            &urls(&["http://127.0.0.1:9000/a.png"]),
            &[],
            &MediaFetchLimits::default(),
        )
        .await;
        assert!(denied.is_empty());
        assert_eq!(transport.calls(), 0);

        let limits = MediaFetchLimits {
            allow_private: true,
            ..MediaFetchLimits::default()
        };
        let allowed = fetch_images(
            &transport,
            &urls(&["http://127.0.0.1:9000/a.png"]),
            &[],
            &limits,
        )
        .await;
        assert_eq!(allowed.len(), 1);
        assert_eq!(allowed[0].mime, "image/png");
        assert_eq!(transport.calls(), 1);
    }

    #[tokio::test]
    async fn a_declared_non_image_type_is_skipped_without_a_download() {
        // The video body is registered so a regression that fetched anyway would still produce an
        // image; the request counter is what proves the early skip happened.
        let transport = MockTransport::with(&[("https://cdn.example.test/clip.mp4", png())]);
        let (images, skipped) = fetch_images_with_skips(
            &transport,
            &urls(&["https://cdn.example.test/clip.mp4"]),
            &types(&["video/mp4"]),
            &MediaFetchLimits::default(),
        )
        .await;
        assert!(images.is_empty());
        assert_eq!(
            skipped,
            vec!["the attachment is declared video/mp4, not an image".to_string()]
        );
        assert_eq!(
            transport.calls(),
            0,
            "a declared non-image is never fetched"
        );
    }

    #[tokio::test]
    async fn unknown_and_image_declarations_still_fetch_and_sniff() {
        let transport = MockTransport::with(&[
            ("https://cdn.example.test/a.png", png()),
            ("https://cdn.example.test/b.bin", png()),
            ("https://cdn.example.test/c.png", png()),
        ]);
        let (images, skipped) = fetch_images_with_skips(
            &transport,
            &urls(&[
                "https://cdn.example.test/a.png",
                "https://cdn.example.test/b.bin",
                "https://cdn.example.test/c.png",
            ]),
            // Empty slot, the adapters' unknown-binary answer, a coarse label and an image type
            // are all "maybe an image": the payload decides, as it always did.
            &types(&[
                "",
                "application/octet-stream",
                "file",
                "IMAGE/PNG; charset=binary",
            ]),
            &MediaFetchLimits::default(),
        )
        .await;
        assert_eq!(images.len(), 3);
        assert!(skipped.is_empty());
        assert_eq!(transport.calls(), 3);
    }

    #[test]
    fn declared_non_image_only_vetoes_real_non_image_mime_types() {
        for declared in [
            "video/mp4",
            "audio/ogg",
            "application/pdf",
            "text/plain",
            "VIDEO/MP4; codecs=avc1",
        ] {
            assert!(
                declared_non_image(declared).is_some(),
                "{declared} should veto the download"
            );
        }
        for declared in [
            "",
            "image/png",
            "image/webp",
            "IMAGE/JPEG",
            "application/octet-stream",
            "file",
            "video",
            "not a mime type at all",
            "video/",
            "/mp4",
        ] {
            assert_eq!(
                declared_non_image(declared),
                None,
                "{declared} must fall back to sniffing"
            );
        }
    }

    #[tokio::test]
    async fn adapter_cache_files_are_inlined_with_the_same_sniff_and_size_guards() {
        let temp = std::env::temp_dir();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let cached = temp.join(format!("vikram-line-{}-{nanos}.png", std::process::id()));
        std::fs::write(&cached, png()).unwrap();
        let limits = MediaFetchLimits::default();
        let mock = MockTransport::with(&[]);
        let (fetched, skipped) = fetch_images_with_skips(
            &mock,
            &urls(&[&cached.to_string_lossy()]),
            &types(&["image/png"]),
            &limits,
        )
        .await;
        assert_eq!(fetched.len(), 1, "{skipped:?}");
        assert_eq!(fetched[0].mime, "image/png");
        assert_eq!(skipped, Vec::<String>::new());
        assert_eq!(mock.calls(), 0, "a cache file is read, never fetched");
        let _ = std::fs::remove_file(&cached);

        // A same-named file outside the adapter cache is refused.
        let tempdir = tempfile::tempdir().unwrap();
        let outside = tempdir.path().join("secret.png");
        std::fs::write(&outside, png()).unwrap();
        let (fetched, skipped) = fetch_images_with_skips(
            &mock,
            &urls(&[&outside.to_string_lossy()]),
            &types(&["image/png"]),
            &limits,
        )
        .await;
        assert!(fetched.is_empty());
        assert_eq!(skipped.len(), 1);

        // A dated/non-image cache file is still skipped by the magic-byte sniff.
        let text = temp.join(format!("vikram-buzz-{}-{nanos}.bin", std::process::id()));
        std::fs::write(&text, b"not an image").unwrap();
        let (fetched, skipped) = fetch_images_with_skips(
            &mock,
            &urls(&[&text.to_string_lossy()]),
            &types(&[]),
            &limits,
        )
        .await;
        assert!(fetched.is_empty());
        assert_eq!(skipped.len(), 1);
        let _ = std::fs::remove_file(&text);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn adapter_cache_symlinks_are_refused() {
        let temp = std::env::temp_dir();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let link = temp.join(format!("vikram-line-{}-{nanos}.png", std::process::id()));
        let target = format!("/etc/hosts");
        std::os::unix::fs::symlink(target, &link).unwrap();
        let mock = MockTransport::with(&[]);
        let (fetched, skipped) = fetch_images_with_skips(
            &mock,
            &urls(&[&link.to_string_lossy()]),
            &types(&["image/png"]),
            &MediaFetchLimits::default(),
        )
        .await;
        assert!(fetched.is_empty());
        assert_eq!(skipped.len(), 1);
        let _ = std::fs::remove_file(&link);
    }

    #[tokio::test]
    async fn no_urls_means_no_requests() {
        let transport = MockTransport::with(&[]);
        let (images, skipped) =
            fetch_images_with_skips(&transport, &[], &[], &MediaFetchLimits::default()).await;
        assert!(images.is_empty());
        assert!(skipped.is_empty());
        assert_eq!(transport.calls(), 0);
    }

    #[test]
    fn the_default_limits_are_small_enough_to_be_safe() {
        let limits = MediaFetchLimits::default();
        assert_eq!(limits.max_items, 4);
        assert_eq!(limits.max_bytes, 10 * 1024 * 1024);
        assert!(!limits.allow_private);
    }

    #[test]
    fn base64_round_trips_and_rejects_malformed_input() {
        for data in [
            Vec::new(),
            b"f".to_vec(),
            b"fo".to_vec(),
            b"foo".to_vec(),
            b"foobar".to_vec(),
            (0u8..=255).collect::<Vec<u8>>(),
        ] {
            assert_eq!(base64_decode(&base64_encode(&data)).unwrap(), data);
        }
        assert!(
            base64_decode("Zg").is_err(),
            "length not a multiple of four"
        );
        assert!(base64_decode("Z===").is_err(), "too much padding");
        assert!(base64_decode("Zg=Z").is_err(), "padding mid-chunk");
        assert!(
            base64_decode("Zm9v\n").is_err(),
            "whitespace is not alphabet"
        );
        assert!(base64_decode("Zm$v").is_err(), "non-alphabet byte");
    }

    #[tokio::test]
    async fn fetch_media_bytes_returns_raw_bytes_without_sniffing() {
        // Bytes that are deliberately not an image: the outbound path must not apply the
        // inbound image sniff.
        let payload = b"\x00\xff\x10not-an-image".to_vec();
        let transport = MockTransport::with(&[("https://example.test/a.bin", payload.clone())]);
        let fetched = fetch_media_bytes(
            &transport,
            "https://example.test/a.bin",
            &MediaFetchLimits::default(),
        )
        .await
        .expect("fetched");
        assert_eq!(fetched, payload);
        assert_eq!(transport.calls(), 1);
    }

    #[tokio::test]
    async fn fetch_media_bytes_with_content_type_returns_server_metadata() {
        let fetched = fetch_media_bytes_with_content_type(
            &ContentTypeTransport,
            "https://example.test/a.bin",
            &MediaFetchLimits::default(),
        )
        .await
        .expect("fetched");
        assert_eq!(fetched.body, b"raw-bytes");
        assert_eq!(
            fetched.content_type.as_deref(),
            Some("image/png; charset=binary")
        );
    }

    #[tokio::test]
    async fn fetch_media_bytes_refuses_private_targets_without_a_request() {
        let transport = MockTransport::with(&[]);
        for url in [
            "http://127.0.0.1/a.bin",
            "http://localhost/a.bin",
            "http://169.254.169.254/latest/meta-data",
            "file:///etc/passwd",
            "not-a-url",
        ] {
            assert!(
                fetch_media_bytes(&transport, url, &MediaFetchLimits::default())
                    .await
                    .is_err(),
                "{url} must be refused"
            );
        }
        assert_eq!(
            transport.calls(),
            0,
            "no refused URL may reach the transport"
        );
    }

    #[tokio::test]
    async fn fetch_media_bytes_enforces_the_byte_cap() {
        let transport = MockTransport::with(&[("https://example.test/big.bin", vec![0u8; 2048])]);
        let limits = MediaFetchLimits {
            max_bytes: 1024,
            ..MediaFetchLimits::default()
        };
        let err = fetch_media_bytes(&transport, "https://example.test/big.bin", &limits)
            .await
            .expect_err("oversized body refused");
        assert!(err.contains("1024"), "{err}");

        let transport = MockTransport::with(&[("https://example.test/empty.bin", Vec::new())]);
        assert!(
            fetch_media_bytes(
                &transport,
                "https://example.test/empty.bin",
                &MediaFetchLimits::default()
            )
            .await
            .is_err()
        );
    }

    // -- arbitrary-input tests: the byte-level helpers must never panic -----------------------

    /// Deterministic xorshift for the arbitrary-input tests.
    struct FuzzRng(u64);

    impl FuzzRng {
        fn next(&mut self) -> u64 {
            let mut state = self.0;
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            self.0 = state;
            state
        }

        fn below(&mut self, bound: usize) -> usize {
            if bound == 0 {
                0
            } else {
                (self.next() % bound as u64) as usize
            }
        }
    }

    /// A pseudo-random byte string of at most `max_len` bytes.
    fn fuzz_bytes(rng: &mut FuzzRng, max_len: usize) -> Vec<u8> {
        let len = rng.below(max_len + 1);
        (0..len).map(|_| rng.next() as u8).collect()
    }

    /// A pseudo-random string over URL/base64/MIME-hostile characters, including multi-byte
    /// UTF-8, control bytes and every punctuation a parser might trip on.
    fn fuzz_string(rng: &mut FuzzRng, max_len: usize) -> String {
        const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_.+/=:@?#[]% \t\"'<>\\|{}\n\r\x00\x7f\xc3\xa9\xf0\x9f\x99\x82:";
        let len = rng.below(max_len + 1);
        (0..len)
            .map(|_| ALPHABET[rng.below(ALPHABET.len())] as char)
            .collect()
    }

    /// `base64_decode`/`base64_encode` on arbitrary input: `Err` or bytes, never a panic; a
    /// decode of encoder output always round-trips.
    #[test]
    fn base64_never_panics_and_round_trips() {
        let mut rng = FuzzRng(0x5EED_5EED_5EED_5EED);
        for _ in 0..3000 {
            let raw = fuzz_bytes(&mut rng, 96);
            let encoded = base64_encode(&raw);
            assert_eq!(base64_decode(&encoded), Ok(raw));

            let junk = fuzz_string(&mut rng, 96);
            // Only multiples of four can decode; pad the tail sometimes.
            let candidate = if rng.below(2) == 0 {
                format!("{junk}{}", "=".repeat(rng.below(3)))
            } else {
                junk
            };
            let _ = base64_decode(&candidate);
        }
        for input in [
            "", "A", "AAA", "====", "AA==", "AAA=", "A===", "AB=C", "****",
        ] {
            let _ = base64_decode(input);
        }
    }

    /// `sniff_image` on arbitrary bytes and on valid magic plus garbage tails.
    #[test]
    fn sniff_image_never_panics() {
        let mut rng = FuzzRng(0xB16B_00B5_1357_9BDF);
        for _ in 0..3000 {
            let bytes = fuzz_bytes(&mut rng, 64);
            let _ = sniff_image(&bytes);
        }
        // Valid magic followed by arbitrary tail still identifies (or not) without panic.
        for magic in [
            &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a][..],
            &[0xff, 0xd8, 0xff][..],
            b"GIF89a".as_slice(),
            b"RIFF".as_slice(),
        ] {
            for tail_len in 0..8 {
                let mut bytes = magic.to_vec();
                bytes.extend((0..tail_len).map(|i| (i * 37 + 11) as u8));
                let _ = sniff_image(&bytes);
            }
        }
    }

    /// `host_of`, `private_target`, `looks_numeric`, `numeric_label` and `declared_non_image`
    /// on arbitrary strings: `Err`/`None`/`Some`, never a panic.
    #[test]
    fn url_and_host_helpers_never_panics() {
        let mut rng = FuzzRng(0xC0FF_EE00_1234_5678);
        for _ in 0..3000 {
            let input = fuzz_string(&mut rng, 96);
            let _ = host_of(&input);
            let _ = private_target(&input);
            let _ = looks_numeric(&input);
            let _ = numeric_label(&input);
            let _ = declared_non_image(&input);
        }
        // Scheme and authority edge shapes.
        let long_url = "a".repeat(500);
        for url in [
            "",
            "http://",
            "https://[::1",
            "https://[]/x",
            "ftp://host/x",
            "http://user@host:8080/p?q#f",
            "http://0x7f.1/",
            "http://[::ffff:10.0.0.1]/",
            long_url.as_str(),
        ] {
            let _ = host_of(url);
            if let Ok(host) = host_of(url) {
                let _ = private_target(&host);
            }
        }
    }
}
