//! SSRF-guarded async `web.fetch` and `web.search` tools.

use async_trait::async_trait;
use regex::Regex;
use reqwest::header::LOCATION;
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::LazyLock;
use std::time::Duration;
use vikram_loop::{Tool, ToolContext, ToolEffectClass, ToolError, ToolOutput};

const MAX_RESPONSE_BYTES: usize = 512 * 1024;
const MAX_TEXT_BYTES: usize = 32 * 1024;
const DEFAULT_FETCH_MAX_CHARS: usize = 16_000;
const MAX_REDIRECTS: usize = 5;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const ACCEPT_HEADER: &str = "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8";
const ACCEPT_LANG_HEADER: &str = "en-US,en;q=0.9";

static STRIP_BLOCKS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?is)(?:<head\b[^>]*>.*?</head>|<!--.*?-->|<script\b[^>]*>.*?</script>|<style\b[^>]*>.*?</style>|<noscript\b[^>]*>.*?</noscript>|<svg\b[^>]*>.*?</svg>|<iframe\b[^>]*>.*?</iframe>)",
    )
    .expect("valid regex")
});
static BLOCK_NEWLINE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?is)(?:<br\s*/?>|</(?:p|li|h[1-6]|tr|div|article|section|blockquote|header|footer|aside|main|nav)>|<(?:p|li|h[1-6]|tr|div|article|section|blockquote)\b[^>]*>)",
    )
    .expect("valid regex")
});
static TAG_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<[^>]+>").expect("valid regex"));
static NUMERIC_ENTITY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)&#(x[0-9a-f]+|[0-9]+);").expect("valid regex"));
static DDG_ROW_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?is)<a\b([^>]*)>(.*?)</a>"#).expect("valid regex"));
static ATTR_HREF_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?is)\bhref\s*=\s*['"]([^'"]+)['"]"#).expect("valid regex"));
static ATTR_CLASS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?is)\bclass\s*=\s*['"]([^'"]+)['"]"#).expect("valid regex"));
static DDG_SNIPPET_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)<td[^>]*class=['"][^'"]*result-snippet[^'"]*['"][^>]*>(.*?)</td>"#)
        .expect("valid regex")
});
static RSS_ITEM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<(?:item|entry)\b[^>]*>(.*?)</(?:item|entry)>").expect("valid regex")
});
static ATOM_LINK_HREF_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)<link\b[^>]*\bhref\s*=\s*['"]([^'"]+)['"][^>]*/?>"#).expect("valid regex")
});

/// Structured search hit returned by `web.search` backends and RSS parsers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHit {
    pub title: String,
    pub url: String,
    pub snippet: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published: Option<String>,
}

/// Validates that `url_str` uses HTTP(S) and does not point at localhost, internal domains,
/// or private/loopback/link-local IP literals.
pub fn validate_public_url(url_str: &str) -> Result<Url, String> {
    let trimmed = url_str.trim();
    if trimmed.is_empty() {
        return Err("empty URL".to_owned());
    }
    let url = Url::parse(trimmed).map_err(|err| format!("invalid URL `{trimmed}`: {err}"))?;
    match url.scheme() {
        "http" | "https" => {}
        other => {
            return Err(format!(
                "unsupported URL scheme `{other}` (only http/https allowed)"
            ));
        }
    }
    let host_raw = url
        .host_str()
        .ok_or_else(|| "URL must contain a host".to_owned())?;
    let host = host_raw.trim_matches(['[', ']']).to_ascii_lowercase();
    if host.is_empty() {
        return Err("URL host cannot be empty".to_owned());
    }
    if host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
    {
        return Err(format!("refusing private/local host `{host}`"));
    }
    if let Ok(ip) = host.parse::<IpAddr>()
        && is_disallowed_ip(&ip)
    {
        return Err(format!("refusing private/non-public IP address `{ip}`"));
    }
    Ok(url)
}

fn is_disallowed_ip(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_disallowed_v4(v4),
        IpAddr::V6(v6) => is_disallowed_v6(v6),
    }
}

fn is_disallowed_v4(ip: &Ipv4Addr) -> bool {
    let oct = ip.octets();
    let is_cgnat = oct[0] == 100 && (oct[1] & 0xc0) == 64;
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_multicast()
        || ip.is_broadcast()
        || ip.is_documentation()
        || is_cgnat
}

fn is_disallowed_v6(ip: &Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_disallowed_v4(&v4);
    }
    let seg0 = ip.segments()[0];
    let is_ula = (seg0 & 0xfe00) == 0xfc00;
    let is_link_local = (seg0 & 0xffc0) == 0xfe80;
    ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() || is_ula || is_link_local
}

async fn resolve_and_check_ssrf(url: &Url) -> Result<(), ToolError> {
    let host = url
        .host_str()
        .ok_or_else(|| ToolError::CapabilityDenied("URL missing host".to_owned()))?;
    let port = url
        .port_or_known_default()
        .ok_or_else(|| ToolError::CapabilityDenied("URL missing port".to_owned()))?;

    let addrs: Vec<_> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|err| {
            ToolError::ExecutionFailed(format!("DNS lookup failed for `{host}`: {err}"))
        })?
        .collect();
    if addrs.is_empty() {
        return Err(ToolError::ExecutionFailed(format!(
            "DNS lookup returned no addresses for `{host}`"
        )));
    }
    for addr in addrs {
        if is_disallowed_ip(&addr.ip()) {
            return Err(ToolError::CapabilityDenied(format!(
                "SSRF blocked: `{host}` resolved to non-public IP {}",
                addr.ip()
            )));
        }
    }
    Ok(())
}

pub(crate) fn build_rustls_client_config() -> rustls::ClientConfig {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth()
}

fn build_web_client() -> Client {
    let tls = build_rustls_client_config();

    Client::builder()
        .use_preconfigured_tls(tls)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(USER_AGENT)
        .connect_timeout(Duration::from_secs(10))
        .timeout(REQUEST_TIMEOUT)
        .build()
        .unwrap_or_else(|_| Client::new())
}

async fn fetch_url_text_with_headers(
    client: &Client,
    initial_url: Url,
    extra_headers: &[(&str, &str)],
    ctx: &ToolContext,
) -> Result<(Url, u16, String, Vec<u8>), ToolError> {
    let mut current = initial_url;
    for _hop in 0..=MAX_REDIRECTS {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        validate_public_url(current.as_str()).map_err(ToolError::CapabilityDenied)?;
        resolve_and_check_ssrf(&current).await?;

        let mut req = client
            .get(current.clone())
            .header(reqwest::header::ACCEPT, ACCEPT_HEADER)
            .header(reqwest::header::ACCEPT_LANGUAGE, ACCEPT_LANG_HEADER);
        for (name, val) in extra_headers {
            req = req.header(*name, *val);
        }

        let send_fut = req.send();
        let mut resp = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => return Err(ToolError::Cancelled),
            res = send_fut => res.map_err(|e| ToolError::ExecutionFailed(format!("HTTP request failed: {e}")))?,
        };

        if resp.status().is_redirection() {
            let loc = resp
                .headers()
                .get(LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| {
                    ToolError::ExecutionFailed("redirect missing Location header".to_owned())
                })?;
            current = current
                .join(loc)
                .map_err(|e| ToolError::ExecutionFailed(format!("invalid redirect URL: {e}")))?;
            continue;
        }

        let status = resp.status().as_u16();
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned();

        let mut body = Vec::new();
        while body.len() < MAX_RESPONSE_BYTES {
            let chunk = tokio::select! {
                biased;
                _ = ctx.cancel.cancelled() => return Err(ToolError::Cancelled),
                res = resp.chunk() => res.map_err(|e| ToolError::ExecutionFailed(format!("failed reading HTTP body: {e}")))?,
            };
            let Some(bytes) = chunk else {
                break;
            };
            let remaining = MAX_RESPONSE_BYTES - body.len();
            let take = bytes.len().min(remaining);
            body.extend_from_slice(&bytes[..take]);
        }

        return Ok((current, status, content_type, body));
    }

    Err(ToolError::ExecutionFailed(format!(
        "exceeded maximum of {MAX_REDIRECTS} HTTP redirects"
    )))
}

async fn fetch_url_text(
    client: &Client,
    initial_url: Url,
    ctx: &ToolContext,
) -> Result<(Url, u16, String, Vec<u8>), ToolError> {
    fetch_url_text_with_headers(client, initial_url, &[], ctx).await
}

async fn post_json_ssrf(
    client: &Client,
    url: Url,
    body: &Value,
    ctx: &ToolContext,
) -> Result<(u16, String), ToolError> {
    if ctx.cancel.is_cancelled() {
        return Err(ToolError::Cancelled);
    }
    validate_public_url(url.as_str()).map_err(ToolError::CapabilityDenied)?;
    resolve_and_check_ssrf(&url).await?;

    let send_fut = client
        .post(url)
        .header(reqwest::header::ACCEPT, "application/json")
        .json(body)
        .send();
    let mut resp = tokio::select! {
        biased;
        _ = ctx.cancel.cancelled() => return Err(ToolError::Cancelled),
        res = send_fut => res.map_err(|e| ToolError::ExecutionFailed(format!("HTTP POST failed: {e}")))?,
    };
    let status = resp.status().as_u16();
    let mut bytes_buf = Vec::new();
    while bytes_buf.len() < MAX_RESPONSE_BYTES {
        let chunk = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => return Err(ToolError::Cancelled),
            res = resp.chunk() => res.map_err(|e| ToolError::ExecutionFailed(format!("failed reading HTTP body: {e}")))?,
        };
        let Some(bytes) = chunk else {
            break;
        };
        let remaining = MAX_RESPONSE_BYTES - bytes_buf.len();
        let take = bytes.len().min(remaining);
        bytes_buf.extend_from_slice(&bytes[..take]);
    }
    Ok((status, String::from_utf8_lossy(&bytes_buf).into_owned()))
}

/// Strips `<head>`, comments, scripts, styles, `<svg>`, `<iframe>`, and HTML tags while
/// preserving line breaks at block boundaries and decoding named/numeric HTML entities.
pub fn html_to_plain_text(html: &str) -> String {
    let without_blocks = STRIP_BLOCKS_RE.replace_all(html, " ");
    let with_newlines = BLOCK_NEWLINE_RE.replace_all(&without_blocks, "\n");
    let without_tags = TAG_RE.replace_all(&with_newlines, " ");
    let decoded = decode_entities(&without_tags);
    normalize_lines(&decoded)
}

fn decode_entities(s: &str) -> String {
    let named = s
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ")
        .replace("&mdash;", "—")
        .replace("&ndash;", "–")
        .replace("&rsquo;", "’")
        .replace("&lsquo;", "‘")
        .replace("&rdquo;", "”")
        .replace("&ldquo;", "“")
        .replace("&hellip;", "…");
    NUMERIC_ENTITY_RE
        .replace_all(&named, |caps: &regex::Captures<'_>| {
            let raw = &caps[1];
            let code = if let Some(hex) = raw.strip_prefix('x').or_else(|| raw.strip_prefix('X')) {
                u32::from_str_radix(hex, 16).ok()
            } else {
                raw.parse::<u32>().ok()
            };
            code.and_then(char::from_u32)
                .map(|c| c.to_string())
                .unwrap_or_else(|| caps[0].to_owned())
        })
        .into_owned()
}

fn normalize_lines(s: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut blank_run = 0usize;

    for raw_line in s.lines() {
        let mut line = String::new();
        let mut last_ws = true;
        for ch in raw_line.chars() {
            if ch.is_whitespace() {
                if !last_ws {
                    line.push(' ');
                    last_ws = true;
                }
            } else {
                line.push(ch);
                last_ws = false;
            }
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if !lines.is_empty() && blank_run < 1 {
                lines.push(String::new());
                blank_run += 1;
            }
        } else {
            lines.push(trimmed.to_owned());
            blank_run = 0;
        }
    }

    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines.join("\n")
}

fn clip_text(s: &str, max_chars: usize, max_bytes: usize) -> &str {
    let mut end = s.len().min(max_bytes);
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    if let Some((idx, _)) = s[..end].char_indices().nth(max_chars) {
        &s[..idx]
    } else {
        &s[..end]
    }
}

fn extract_xml_tag(block: &str, tag: &str) -> Option<String> {
    let open_prefix = format!("<{tag}");
    let close_tag = format!("</{tag}>");
    let lower = block.to_ascii_lowercase();
    let mut search_from = 0usize;
    while let Some(rel_start) = lower[search_from..].find(&open_prefix) {
        let start = search_from + rel_start;
        let after_name = start + open_prefix.len();
        let next_ch = lower[after_name..].chars().next();
        if !matches!(next_ch, Some('>' | ' ' | '\t' | '\r' | '\n')) {
            search_from = after_name;
            continue;
        }
        let gt_rel = block[after_name..].find('>')?;
        let content_start = after_name + gt_rel + 1;
        let close_rel = lower[content_start..].find(&close_tag)?;
        let raw_inner = &block[content_start..content_start + close_rel];
        return Some(clean_xml_value(raw_inner));
    }
    None
}

fn clean_xml_value(raw: &str) -> String {
    let trimmed = raw.trim();
    let un_cdata = if let Some(inner) = trimmed.strip_prefix("<![CDATA[") {
        inner.strip_suffix("]]>").unwrap_or(inner)
    } else {
        trimmed
    };
    let first_pass = decode_entities(un_cdata);
    let stripped = html_to_plain_text(&first_pass);
    if stripped.is_empty() {
        first_pass.trim().to_owned()
    } else {
        stripped.replace('\n', " ")
    }
}

/// Parses RSS `<item>` or Atom `<entry>` feeds into structured [`SearchHit`] entries.
pub fn parse_rss_items(xml: &str, limit: usize) -> Vec<SearchHit> {
    let mut hits = Vec::new();
    for cap in RSS_ITEM_RE.captures_iter(xml) {
        if hits.len() >= limit {
            break;
        }
        let body = cap.get(1).map(|m| m.as_str()).unwrap_or("");
        let title = extract_xml_tag(body, "title").unwrap_or_default();
        let url = extract_xml_tag(body, "link")
            .filter(|s| !s.is_empty())
            .or_else(|| {
                ATOM_LINK_HREF_RE
                    .captures(body)
                    .and_then(|c| c.get(1))
                    .map(|m| decode_entities(m.as_str().trim()))
            })
            .unwrap_or_default();
        if title.is_empty() || url.is_empty() {
            continue;
        }
        let mut snippet = extract_xml_tag(body, "description")
            .or_else(|| extract_xml_tag(body, "summary"))
            .or_else(|| extract_xml_tag(body, "content"))
            .unwrap_or_default();
        if let Some(source) = extract_xml_tag(body, "source")
            && !source.is_empty()
            && !snippet.contains(&source)
        {
            if snippet.is_empty() {
                snippet = source;
            } else {
                snippet = format!("{source} — {snippet}");
            }
        }
        let published = extract_xml_tag(body, "pubdate")
            .or_else(|| extract_xml_tag(body, "updated"))
            .or_else(|| extract_xml_tag(body, "published"))
            .filter(|s| !s.is_empty());

        hits.push(SearchHit {
            title,
            url,
            snippet,
            published,
        });
    }
    hits
}

/// Parses Wikipedia OpenSearch JSON (`[query, titles, descriptions, urls]`).
pub fn parse_wikipedia_opensearch(json_str: &str, limit: usize) -> Vec<SearchHit> {
    let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(json_str) else {
        return Vec::new();
    };
    let titles = arr.get(1).and_then(Value::as_array);
    let descs = arr.get(2).and_then(Value::as_array);
    let urls = arr.get(3).and_then(Value::as_array);
    let (Some(titles), Some(urls)) = (titles, urls) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for idx in 0..titles.len().min(urls.len()).min(limit) {
        let Some(title) = titles[idx]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some(url) = urls[idx].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let snippet = descs
            .and_then(|d| d.get(idx))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        out.push(SearchHit {
            title: title.to_owned(),
            url: url.to_owned(),
            snippet,
            published: None,
        });
    }
    out
}

/// Parses DuckDuckGo Lite HTML search results into `(title, url, snippet)` entries.
pub fn parse_duckduckgo_lite(html: &str, limit: usize) -> Vec<(String, String, String)> {
    if is_ddg_bot_challenge(html) {
        return Vec::new();
    }
    let links: Vec<(String, String)> = DDG_ROW_RE
        .captures_iter(html)
        .filter_map(|cap| {
            let attrs = cap.get(1).map(|m| m.as_str()).unwrap_or("");
            let class_ok = ATTR_CLASS_RE
                .captures(attrs)
                .and_then(|c| c.get(1))
                .is_some_and(|m| {
                    m.as_str()
                        .split_whitespace()
                        .any(|cls| cls == "result-link")
                });
            if !class_ok {
                return None;
            }
            let raw_href = ATTR_HREF_RE.captures(attrs)?.get(1)?.as_str();
            let href = decode_entities(raw_href);
            let title = html_to_plain_text(cap.get(2).map(|m| m.as_str()).unwrap_or(""));
            Some((title, unwrap_ddg_redirect(&href)))
        })
        .collect();
    let snippets: Vec<String> = DDG_SNIPPET_RE
        .captures_iter(html)
        .map(|cap| {
            html_to_plain_text(cap.get(1).map(|m| m.as_str()).unwrap_or("")).replace('\n', " ")
        })
        .collect();

    links
        .into_iter()
        .take(limit)
        .enumerate()
        .map(|(idx, (title, url))| {
            let snippet = snippets.get(idx).cloned().unwrap_or_default();
            (title, url, snippet)
        })
        .collect()
}

pub fn is_ddg_bot_challenge(html: &str) -> bool {
    let lower = html.to_ascii_lowercase();
    lower.contains("anomaly.js") || lower.contains("challenge-form")
}

fn unwrap_ddg_redirect(href: &str) -> String {
    let full = if href.starts_with("//") {
        format!("https:{href}")
    } else {
        href.to_owned()
    };
    if let Ok(parsed) = Url::parse(&full)
        && parsed.path().starts_with("/l/")
        && let Some((_, uddg)) = parsed.query_pairs().find(|(k, _)| k == "uddg")
    {
        return uddg.into_owned();
    }
    full
}

fn is_news_query(query: &str, topic: &str) -> bool {
    if topic.eq_ignore_ascii_case("news") {
        return true;
    }
    let lower = query.to_ascii_lowercase();
    ["news", "headline", "today", "latest", "breaking"]
        .iter()
        .any(|kw| lower.contains(kw))
}

fn format_rss_feed_text(items: &[SearchHit]) -> String {
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let mut head = format!("- {}", item.title);
        if let Some(pub_date) = &item.published {
            head.push_str(&format!(" ({pub_date})"));
        }
        head.push_str(&format!(" — {}", item.url));
        if !item.snippet.is_empty() && item.snippet != item.title {
            head.push_str(&format!("\n  {}", item.snippet));
        }
        out.push(head);
    }
    out.join("\n")
}

fn require_web_network(ctx: &ToolContext) -> Result<(), ToolError> {
    if !ctx.lease.allow_network {
        return Err(ToolError::CapabilityDenied(
            "capability lease denies network access for web tools".to_owned(),
        ));
    }
    Ok(())
}

/// Fetches a public HTTP(S) URL with SSRF protection, RSS/HTML extraction, and safe clipping.
#[derive(Debug, Clone)]
pub struct WebFetchTool {
    client: Client,
}

impl Default for WebFetchTool {
    fn default() -> Self {
        Self {
            client: build_web_client(),
        }
    }
}

#[async_trait]
impl Tool for WebFetchTool {
    fn name(&self) -> &str {
        "web.fetch"
    }

    fn description(&self) -> &str {
        "Fetch a public http(s) URL and return its status, content type, and readable text."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "url": { "type": "string", "description": "Public http:// or https:// URL to fetch" },
                "raw": { "type": "boolean", "description": "Skip HTML/RSS extraction when true", "default": false },
                "max_chars": { "type": "integer", "minimum": 500, "maximum": 32768, "default": 16000 }
            },
            "required": ["url"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        None
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        require_web_network(&ctx)?;
        let raw_url = input
            .get("url")
            .and_then(Value::as_str)
            .ok_or_else(|| ToolError::InvalidArguments("missing string field `url`".to_owned()))?;
        let raw_mode = input.get("raw").and_then(Value::as_bool).unwrap_or(false);
        let max_chars = input
            .get("max_chars")
            .and_then(Value::as_u64)
            .map(|n| n.clamp(500, 32_768) as usize)
            .unwrap_or(DEFAULT_FETCH_MAX_CHARS);

        let parsed = validate_public_url(raw_url).map_err(ToolError::CapabilityDenied)?;
        let (final_url, status, content_type, body) =
            fetch_url_text(&self.client, parsed, &ctx).await?;

        let body_str = String::from_utf8_lossy(&body);
        let ct_lower = content_type.to_ascii_lowercase();
        let trimmed_start = body_str.trim_start();
        let lower_prefix: String = trimmed_start
            .chars()
            .take(64)
            .collect::<String>()
            .to_ascii_lowercase();

        let looks_like_feed = ct_lower.contains("rss")
            || ct_lower.contains("atom")
            || ct_lower.contains("xml")
            || lower_prefix.starts_with("<?xml")
            || lower_prefix.starts_with("<rss")
            || lower_prefix.starts_with("<feed");
        let looks_like_html = ct_lower.contains("html")
            || lower_prefix.starts_with("<!doctype")
            || lower_prefix.starts_with("<html");

        let text = if raw_mode {
            body_str.into_owned()
        } else if looks_like_feed {
            let items = parse_rss_items(&body_str, 25);
            if items.is_empty() {
                html_to_plain_text(&body_str)
            } else {
                format_rss_feed_text(&items)
            }
        } else if looks_like_html {
            html_to_plain_text(&body_str)
        } else {
            body_str.into_owned()
        };
        let clipped = clip_text(&text, max_chars, MAX_TEXT_BYTES);

        let out = json!({
            "url": final_url.as_str(),
            "status": status,
            "content_type": content_type,
            "text": clipped,
        });
        Ok(ToolOutput::ok(
            serde_json::to_string_pretty(&out).unwrap_or_else(|_| out.to_string()),
        ))
    }
}

/// Searches the public web with optional API backends (Brave, Tavily, SearXNG) and
/// resilient keyless fallbacks (Google News RSS, Bing RSS, DuckDuckGo Lite, Wikipedia OpenSearch).
///
/// A `selection` from OpenCode-compatible `websearch` configuration pins a provider
/// (`brave`, `tavily`, `searxng`, or `random`) or disables the tool. When unset, behavior
/// stays environment-driven as before.
#[derive(Debug, Clone)]
pub struct WebSearchTool {
    client: Client,
    selection: Option<vikram_runtime::WebSearchSelection>,
}

impl Default for WebSearchTool {
    fn default() -> Self {
        Self {
            client: build_web_client(),
            selection: None,
        }
    }
}

impl WebSearchTool {
    /// Builds a search tool with an explicit OpenCode-compatible `websearch` selection.
    pub fn with_selection(selection: Option<vikram_runtime::WebSearchSelection>) -> Self {
        Self {
            client: build_web_client(),
            selection,
        }
    }

    /// Resolves the effective selection, reading `websearch` from layered config for the
    /// current workspace when no explicit selection was supplied.
    fn effective_selection(&self, ctx: &ToolContext) -> Option<vikram_runtime::WebSearchSelection> {
        if self.selection.is_some() {
            return self.selection.clone();
        }
        vikram_runtime::Config::load_in_workspace(&ctx.workspace_root)
            .ok()
            .and_then(|config| config.websearch)
    }
    async fn search_brave(
        &self,
        api_key: &str,
        query: &str,
        limit: usize,
        ctx: &ToolContext,
    ) -> Option<(&'static str, Vec<SearchHit>)> {
        let mut url = Url::parse("https://api.search.brave.com/res/v1/web/search").ok()?;
        url.query_pairs_mut()
            .append_pair("q", query)
            .append_pair("count", &limit.to_string());
        let (_, status, _, body) = fetch_url_text_with_headers(
            &self.client,
            url,
            &[
                ("X-Subscription-Token", api_key),
                ("Accept", "application/json"),
            ],
            ctx,
        )
        .await
        .ok()?;
        if status >= 400 {
            return None;
        }
        let parsed: Value = serde_json::from_slice(&body).ok()?;
        let items = parsed.get("web")?.get("results")?.as_array()?;
        let hits: Vec<SearchHit> = items
            .iter()
            .take(limit)
            .filter_map(|item| {
                let title = item.get("title")?.as_str()?.trim().to_owned();
                let url = item.get("url")?.as_str()?.trim().to_owned();
                if title.is_empty() || url.is_empty() {
                    return None;
                }
                let snippet = item
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                let published = item
                    .get("page_age")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                Some(SearchHit {
                    title,
                    url,
                    snippet,
                    published,
                })
            })
            .collect();
        (!hits.is_empty()).then_some(("brave", hits))
    }

    async fn search_tavily(
        &self,
        api_key: &str,
        query: &str,
        topic: &str,
        limit: usize,
        ctx: &ToolContext,
    ) -> Option<(&'static str, Vec<SearchHit>)> {
        let url = Url::parse("https://api.tavily.com/search").ok()?;
        let topic_val = if topic.eq_ignore_ascii_case("news") {
            "news"
        } else {
            "general"
        };
        let payload = json!({
            "api_key": api_key,
            "query": query,
            "topic": topic_val,
            "max_results": limit,
        });
        let (status, text) = post_json_ssrf(&self.client, url, &payload, ctx)
            .await
            .ok()?;
        if status >= 400 {
            return None;
        }
        let parsed: Value = serde_json::from_str(&text).ok()?;
        let items = parsed.get("results")?.as_array()?;
        let hits: Vec<SearchHit> = items
            .iter()
            .take(limit)
            .filter_map(|item| {
                let title = item.get("title")?.as_str()?.trim().to_owned();
                let url = item.get("url")?.as_str()?.trim().to_owned();
                if title.is_empty() || url.is_empty() {
                    return None;
                }
                let snippet = item
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                let published = item
                    .get("published_date")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                Some(SearchHit {
                    title,
                    url,
                    snippet,
                    published,
                })
            })
            .collect();
        (!hits.is_empty()).then_some(("tavily", hits))
    }

    async fn search_searxng(
        &self,
        base_url: &str,
        query: &str,
        limit: usize,
        ctx: &ToolContext,
    ) -> Option<(&'static str, Vec<SearchHit>)> {
        let mut url = Url::parse(base_url.trim()).ok()?;
        if !url.path().ends_with("/search") {
            let path = format!("{}/search", url.path().trim_end_matches('/'));
            url.set_path(&path);
        }
        url.query_pairs_mut()
            .append_pair("q", query)
            .append_pair("format", "json");
        let (_, status, _, body) = fetch_url_text(&self.client, url, ctx).await.ok()?;
        if status >= 400 {
            return None;
        }
        let parsed: Value = serde_json::from_slice(&body).ok()?;
        let items = parsed.get("results")?.as_array()?;
        let hits: Vec<SearchHit> = items
            .iter()
            .take(limit)
            .filter_map(|item| {
                let title = item.get("title")?.as_str()?.trim().to_owned();
                let url = item.get("url")?.as_str()?.trim().to_owned();
                if title.is_empty() || url.is_empty() {
                    return None;
                }
                let snippet = item
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                let published = item
                    .get("publishedDate")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                Some(SearchHit {
                    title,
                    url,
                    snippet,
                    published,
                })
            })
            .collect();
        (!hits.is_empty()).then_some(("searxng", hits))
    }

    async fn search_bing_rss(
        &self,
        query: &str,
        limit: usize,
        ctx: &ToolContext,
    ) -> Result<(&'static str, Vec<SearchHit>), String> {
        let mut url = Url::parse("https://www.bing.com/search").expect("valid static URL");
        url.query_pairs_mut()
            .append_pair("q", query)
            .append_pair("format", "rss");
        let (_, status, _, body) = fetch_url_text(&self.client, url, ctx)
            .await
            .map_err(|e| format!("bing_rss error: {e}"))?;
        if status != 200 {
            return Err(format!("bing_rss HTTP {status}"));
        }
        let xml = String::from_utf8_lossy(&body);
        let hits = parse_rss_items(&xml, limit);
        if hits.is_empty() {
            Err("bing_rss returned 0 results".to_owned())
        } else {
            Ok(("bing_rss", hits))
        }
    }

    async fn search_google_news_rss(
        &self,
        query: &str,
        limit: usize,
        ctx: &ToolContext,
    ) -> Result<(&'static str, Vec<SearchHit>), String> {
        let mut url = Url::parse("https://news.google.com/rss/search").expect("valid static URL");
        url.query_pairs_mut()
            .append_pair("q", query)
            .append_pair("hl", "en-US")
            .append_pair("gl", "US")
            .append_pair("ceid", "US:en");
        let (_, status, _, body) = fetch_url_text(&self.client, url, ctx)
            .await
            .map_err(|e| format!("google_news_rss error: {e}"))?;
        if status != 200 {
            return Err(format!("google_news_rss HTTP {status}"));
        }
        let xml = String::from_utf8_lossy(&body);
        let hits = parse_rss_items(&xml, limit);
        if hits.is_empty() {
            Err("google_news_rss returned 0 results".to_owned())
        } else {
            Ok(("google_news_rss", hits))
        }
    }

    async fn search_duckduckgo_lite(
        &self,
        query: &str,
        limit: usize,
        ctx: &ToolContext,
    ) -> Result<(&'static str, Vec<SearchHit>), String> {
        let mut url = Url::parse("https://lite.duckduckgo.com/lite/").expect("valid static URL");
        url.query_pairs_mut().append_pair("q", query);
        let (_, status, _, body) = fetch_url_text(&self.client, url, ctx)
            .await
            .map_err(|e| format!("duckduckgo_lite error: {e}"))?;
        if status != 200 {
            return Err(format!("duckduckgo_lite HTTP {status}"));
        }
        let html = String::from_utf8_lossy(&body);
        if is_ddg_bot_challenge(&html) {
            return Err("duckduckgo_lite bot challenge".to_owned());
        }
        let hits: Vec<SearchHit> = parse_duckduckgo_lite(&html, limit)
            .into_iter()
            .map(|(title, url, snippet)| SearchHit {
                title,
                url,
                snippet,
                published: None,
            })
            .collect();
        if hits.is_empty() {
            Err("duckduckgo_lite returned 0 results".to_owned())
        } else {
            Ok(("duckduckgo_lite", hits))
        }
    }

    async fn search_wikipedia(
        &self,
        query: &str,
        limit: usize,
        ctx: &ToolContext,
    ) -> Result<(&'static str, Vec<SearchHit>), String> {
        let mut url = Url::parse("https://en.wikipedia.org/w/api.php").expect("valid static URL");
        url.query_pairs_mut()
            .append_pair("action", "opensearch")
            .append_pair("search", query)
            .append_pair("limit", &limit.to_string())
            .append_pair("format", "json");
        let (_, status, _, body) = fetch_url_text(&self.client, url, ctx)
            .await
            .map_err(|e| format!("wikipedia_opensearch error: {e}"))?;
        if status != 200 {
            return Err(format!("wikipedia_opensearch HTTP {status}"));
        }
        let json_str = String::from_utf8_lossy(&body);
        let hits = parse_wikipedia_opensearch(&json_str, limit);
        if hits.is_empty() {
            Err("wikipedia_opensearch returned 0 results".to_owned())
        } else {
            Ok(("wikipedia_opensearch", hits))
        }
    }
}

#[async_trait]
impl Tool for WebSearchTool {
    fn name(&self) -> &str {
        "web.search"
    }

    fn description(&self) -> &str {
        "Search the public web and return ranked { title, url, snippet } results."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": { "type": "string", "description": "Search query text" },
                "topic": {
                    "type": "string",
                    "enum": ["general", "news"],
                    "default": "general",
                    "description": "Use 'news' for current headlines and recent events"
                },
                "limit": { "type": "integer", "minimum": 1, "maximum": 10, "default": 5 }
            },
            "required": ["query"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        None
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        require_web_network(&ctx)?;
        let query = input
            .get("query")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ToolError::InvalidArguments("missing non-empty string field `query`".to_owned())
            })?;
        let topic = input
            .get("topic")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("general");
        let limit = input
            .get("limit")
            .and_then(Value::as_u64)
            .map(|n| n.clamp(1, 10) as usize)
            .unwrap_or(5);

        let env_value = |name: &str| {
            std::env::var(name)
                .ok()
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        };
        let pinned_provider = match self.effective_selection(&ctx) {
            Some(vikram_runtime::WebSearchSelection::Disabled(false)) => {
                return Err(ToolError::CapabilityDenied(
                    "web search is disabled by configuration (`websearch: false`)".to_owned(),
                ));
            }
            Some(vikram_runtime::WebSearchSelection::Disabled(true)) | None => None,
            Some(vikram_runtime::WebSearchSelection::Provider(config)) => {
                let provider = config.provider.trim().to_ascii_lowercase();
                match provider.as_str() {
                    "" | "random" | "auto" => None,
                    "brave" => Some("brave"),
                    "tavily" => Some("tavily"),
                    "searxng" => Some("searxng"),
                    other => {
                        return Err(ToolError::InvalidArguments(format!(
                            "unsupported websearch provider `{other}`; supported providers: brave, tavily, searxng, random"
                        )));
                    }
                }
            }
        };
        if let Some(provider) = pinned_provider {
            let outcome = match provider {
                "brave" => {
                    let Some(key) = env_value("BRAVE_API_KEY") else {
                        return Err(ToolError::ExecutionFailed(
                            "web search provider `brave` requires BRAVE_API_KEY".to_owned(),
                        ));
                    };
                    self.search_brave(&key, query, limit, &ctx).await
                }
                "tavily" => {
                    let Some(key) = env_value("TAVILY_API_KEY") else {
                        return Err(ToolError::ExecutionFailed(
                            "web search provider `tavily` requires TAVILY_API_KEY".to_owned(),
                        ));
                    };
                    self.search_tavily(&key, query, topic, limit, &ctx).await
                }
                "searxng" => {
                    let Some(url) = env_value("SEARXNG_URL") else {
                        return Err(ToolError::ExecutionFailed(
                            "web search provider `searxng` requires SEARXNG_URL".to_owned(),
                        ));
                    };
                    self.search_searxng(&url, query, limit, &ctx).await
                }
                _ => None,
            };
            return match outcome {
                Some((backend, results)) => Ok(ToolOutput::ok(format_search_output(
                    query, backend, &results,
                ))),
                None => Err(ToolError::ExecutionFailed(format!(
                    "web search provider `{provider}` failed or returned no usable results"
                ))),
            };
        }

        // 1. Optional configured API backends (auto / random selection).
        if let Some(key) = env_value("BRAVE_API_KEY")
            && let Some((backend, results)) = self.search_brave(&key, query, limit, &ctx).await
        {
            return Ok(ToolOutput::ok(format_search_output(
                query, backend, &results,
            )));
        }
        if let Some(key) = env_value("TAVILY_API_KEY")
            && let Some((backend, results)) =
                self.search_tavily(&key, query, topic, limit, &ctx).await
        {
            return Ok(ToolOutput::ok(format_search_output(
                query, backend, &results,
            )));
        }
        if let Some(url) = env_value("SEARXNG_URL")
            && let Some((backend, results)) = self.search_searxng(&url, query, limit, &ctx).await
        {
            return Ok(ToolOutput::ok(format_search_output(
                query, backend, &results,
            )));
        }

        // 2. Keyless fallback chain.
        let mut errors = Vec::new();
        if is_news_query(query, topic) {
            for attempt in [
                self.search_google_news_rss(query, limit, &ctx).await,
                self.search_bing_rss(query, limit, &ctx).await,
                self.search_duckduckgo_lite(query, limit, &ctx).await,
            ] {
                match attempt {
                    Ok((backend, results)) => {
                        return Ok(ToolOutput::ok(format_search_output(
                            query, backend, &results,
                        )));
                    }
                    Err(err) => errors.push(err),
                }
            }
        } else {
            for attempt in [
                self.search_bing_rss(query, limit, &ctx).await,
                self.search_duckduckgo_lite(query, limit, &ctx).await,
                self.search_google_news_rss(query, limit, &ctx).await,
                self.search_wikipedia(query, limit, &ctx).await,
            ] {
                match attempt {
                    Ok((backend, results)) => {
                        return Ok(ToolOutput::ok(format_search_output(
                            query, backend, &results,
                        )));
                    }
                    Err(err) => errors.push(err),
                }
            }
        }

        let out = json!({
            "query": query,
            "backend": "none",
            "results": [],
            "errors": errors,
        });
        Ok(ToolOutput::ok(
            serde_json::to_string_pretty(&out).unwrap_or_else(|_| out.to_string()),
        ))
    }
}

fn format_search_output(query: &str, backend: &str, results: &[SearchHit]) -> String {
    let out = json!({
        "query": query,
        "backend": backend,
        "results": results,
    });
    serde_json::to_string_pretty(&out).unwrap_or_else(|_| out.to_string())
}

#[cfg(test)]
mod tests {
    use super::{
        SearchHit, Tool, html_to_plain_text, is_ddg_bot_challenge, parse_duckduckgo_lite,
        parse_rss_items, parse_wikipedia_opensearch, validate_public_url,
    };

    #[test]
    fn ssrf_validator_rejects_local_private_and_non_http_urls() {
        for blocked in [
            "http://127.0.0.1:8080/admin",
            "https://169.254.169.254/latest/meta-data/",
            "http://localhost:3000",
            "http://sub.localhost/api",
            "http://service.internal/health",
            "http://printer.local",
            "http://10.0.0.1/secret",
            "http://192.168.1.1",
            "http://172.16.5.4",
            "http://[::1]/",
            "file:///etc/passwd",
        ] {
            assert!(
                validate_public_url(blocked).is_err(),
                "expected URL to be rejected: {blocked}"
            );
        }

        assert!(validate_public_url("https://example.com/docs?q=rust").is_ok());
    }

    async fn make_ctx(allow_network: bool) -> super::ToolContext {
        use super::ToolContext;
        use vikram_kernel::{CapabilityLease, KernelStore};
        use vikram_loop::{FileStampTracker, PathLockTable};
        let ws = std::env::temp_dir();
        ToolContext {
            session_id: "test-web".to_owned(),
            step_seq: 1,
            workspace_root: ws.clone(),
            cancel: tokio_util::sync::CancellationToken::new(),
            store: KernelStore::open_in_memory().await.unwrap(),
            locks: std::sync::Arc::new(PathLockTable::new()),
            stamps: std::sync::Arc::new(FileStampTracker::new()),
            lease: CapabilityLease::new_root(0, u64::MAX, None, vec![ws], allow_network, 2),
            pre_approved: false,
        }
    }

    #[tokio::test]
    async fn web_fetch_denied_when_lease_denies_network() {
        let tool = super::WebFetchTool::default();
        let err = tool
            .execute(
                serde_json::json!({"url": "https://example.com/"}),
                make_ctx(false).await,
            )
            .await
            .expect_err("fetch must be denied when lease denies network");
        assert!(
            matches!(err, super::ToolError::CapabilityDenied(_)),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn web_search_denied_when_lease_denies_network() {
        let tool = super::WebSearchTool::default();
        let err = tool
            .execute(
                serde_json::json!({"query": "rust tokio"}),
                make_ctx(false).await,
            )
            .await
            .expect_err("search must be denied when lease denies network");
        assert!(
            matches!(err, super::ToolError::CapabilityDenied(_)),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn web_search_respects_disabled_and_unsupported_provider_config() {
        use vikram_runtime::config_schema::{WebSearchConfig, WebSearchSelection};

        let disabled =
            super::WebSearchTool::with_selection(Some(WebSearchSelection::Disabled(false)));
        let err = disabled
            .execute(
                serde_json::json!({"query": "rust tokio"}),
                make_ctx(true).await,
            )
            .await
            .expect_err("disabled web search must fail");
        assert!(
            matches!(err, super::ToolError::CapabilityDenied(ref message) if message.contains("disabled")),
            "{err:?}"
        );

        let unsupported = super::WebSearchTool::with_selection(Some(WebSearchSelection::Provider(
            WebSearchConfig {
                provider: "exa".to_owned(),
                ..Default::default()
            },
        )));
        let err = unsupported
            .execute(
                serde_json::json!({"query": "rust tokio"}),
                make_ctx(true).await,
            )
            .await
            .expect_err("unsupported provider must fail explicitly");
        assert!(
            matches!(err, super::ToolError::InvalidArguments(ref message) if message.contains("unsupported websearch provider `exa`")),
            "{err:?}"
        );
    }

    #[test]
    fn html_to_plain_text_strips_scripts_styles_svg_and_decodes_entities() {
        let html = r#"
            <html>
              <head><title>Ignored</title><style>body { color: red; }</style><script>alert("xss")</script></head>
              <body>
                <!-- comment -->
                <svg><path d="M0 0"/></svg>
                <h1>Rust &amp; Tokio &#x2014; Async&#39;s &#60;future&#62;</h1>
                <p>Line 1<br/>Line 2 &mdash; ready</p>
              </body>
            </html>
        "#;
        let plain = html_to_plain_text(html);
        assert_eq!(
            plain,
            "Rust & Tokio — Async's <future>\n\nLine 1\nLine 2 — ready"
        );
    }

    #[test]
    fn parses_bing_and_google_news_rss_items() {
        let rss = r#"<?xml version="1.0" encoding="utf-8"?>
            <rss version="2.0"><channel>
              <item>
                <title>Rust 1.90 Released</title>
                <link>https://blog.rust-lang.org/2026/12/14/rust</link>
                <description><![CDATA[<a href="https://blog.rust-lang.org">Read &amp; explore</a> &mdash; Fast compiler.]]></description>
                <pubDate>Mon, 14 Dec 2026 08:00:00 GMT</pubDate>
                <source>Rust Blog</source>
              </item>
              <entry>
                <title>Atom Headline</title>
                <link rel="alternate" href="https://example.org/atom" />
                <summary>Atom summary text</summary>
                <updated>2026-12-14T09:00:00Z</updated>
              </entry>
            </channel></rss>"#;
        let items = parse_rss_items(rss, 5);
        assert_eq!(items.len(), 2);
        assert_eq!(
            items[0],
            SearchHit {
                title: "Rust 1.90 Released".to_owned(),
                url: "https://blog.rust-lang.org/2026/12/14/rust".to_owned(),
                snippet: "Rust Blog — Read & explore — Fast compiler.".to_owned(),
                published: Some("Mon, 14 Dec 2026 08:00:00 GMT".to_owned()),
            }
        );
        assert_eq!(items[1].url, "https://example.org/atom");
        assert_eq!(items[1].snippet, "Atom summary text");
    }

    #[test]
    fn parses_wikipedia_opensearch_results() {
        let json = r#"[
            "rust",
            ["Rust (programming language)", "Rust"],
            ["Systems language", "Iron oxide"],
            ["https://en.wikipedia.org/wiki/Rust_(programming_language)", "https://en.wikipedia.org/wiki/Rust"]
        ]"#;
        let hits = parse_wikipedia_opensearch(json, 5);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].title, "Rust (programming language)");
        assert_eq!(
            hits[0].url,
            "https://en.wikipedia.org/wiki/Rust_(programming_language)"
        );
    }

    #[test]
    fn parses_duckduckgo_lite_and_rejects_bot_challenge() {
        let challenge = r#"<html><form id="img-form" action="//duckduckgo.com/anomaly.js?sv=lite"></form></html>"#;
        assert!(is_ddg_bot_challenge(challenge));
        assert!(parse_duckduckgo_lite(challenge, 5).is_empty());

        let sample = r#"
            <table>
              <tr><td><a rel="nofollow" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fdocs.rs%2Ftokio" class='result-link'>Tokio Docs</a></td></tr>
              <tr><td class='result-snippet'>Asynchronous runtime for Rust &amp; more.</td></tr>
              <tr><td><a href="https://rust-lang.org" class="result-link">Rust Lang</a></td></tr>
              <tr><td class="result-snippet">Systems programming language.</td></tr>
            </table>
        "#;
        let parsed = parse_duckduckgo_lite(sample, 5);
        assert_eq!(parsed.len(), 2);
        assert_eq!(
            parsed[0],
            (
                "Tokio Docs".to_owned(),
                "https://docs.rs/tokio".to_owned(),
                "Asynchronous runtime for Rust & more.".to_owned()
            )
        );
        assert_eq!(
            parsed[1],
            (
                "Rust Lang".to_owned(),
                "https://rust-lang.org".to_owned(),
                "Systems programming language.".to_owned()
            )
        );
    }
}
