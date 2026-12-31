//! IRC adapter — line protocol over a socket.
//!
//! Implements the client side of a plain IRC connection: `NICK`/`USER` registration, `JOIN`, text
//! `PRIVMSG`, `PING`/`PONG`, and inbound `PRIVMSG` parsing into gateway events. The socket is
//! injected through [`crate::socket::LineSocket`], so the whole adapter is testable without a
//! server.
//!
//! Not ported: TLS (`ircs://`), SASL authentication, NickServ identification,
//! multi-channel membership, and reconnect/backoff (the host supervises the socket).

use async_trait::async_trait;
use std::collections::HashSet;
use std::sync::Arc;

use crate::access::{allows, coerce_allow_set, is_truthy};
use crate::event::{MessageEvent, Platform, SessionSource};
use crate::helpers::truncate_message;
use crate::platform::{ChatInfo, PlatformAdapter, SendResult};
use crate::socket::SharedLineSocket;

/// Maximum payload bytes the adapter aims for per line (Hermes' default `max_message_length`).
/// The actual per-target budget is also clamped by the IRC 510-byte wire line minus PRIVMSG framing.
pub const IRC_MAX_MESSAGE_LENGTH: usize = 450;

/// Hermes-compatible IRC recognition line budget (excluding the final CRLF added by the socket).
const IRC_MAX_WIRE_LINE_BYTES: usize = 510;

/// Policy captured from the environment at adapter construction, mirroring Hermes' IRC adapter.
#[derive(Clone, Debug)]
struct IrcPolicy {
    allowed_users: HashSet<String>,
    allow_all_users: bool,
    allowed_channels: HashSet<String>,
    free_response_channels: HashSet<String>,
    require_mention: bool,
}

impl Default for IrcPolicy {
    fn default() -> Self {
        Self {
            allowed_users: HashSet::new(),
            allow_all_users: false,
            allowed_channels: HashSet::new(),
            free_response_channels: HashSet::new(),
            require_mention: true,
        }
    }
}

impl IrcPolicy {
    fn from_env() -> Self {
        let allowed_users = env_allow_set("IRC_ALLOWED_USERS");
        let allowed_channels = env_allow_set("IRC_ALLOWED_CHANNELS");
        let free_response_channels = env_allow_set("IRC_FREE_RESPONSE_CHANNELS");
        let allow_all_users = std::env::var("IRC_ALLOW_ALL_USERS")
            .ok()
            .is_some_and(|value| is_truthy(&value));
        let require_mention = std::env::var("IRC_REQUIRE_MENTION")
            .ok()
            .map(|value| is_truthy(&value))
            .unwrap_or(true);
        Self {
            allowed_users,
            allow_all_users,
            allowed_channels,
            free_response_channels,
            require_mention,
        }
    }

    fn allows_user(&self, nick: &str) -> bool {
        if self.allow_all_users || self.allowed_users.is_empty() {
            return true;
        }
        allows(&self.allowed_users, &nick.to_ascii_lowercase())
    }

    fn allows_channel(&self, channel: &str) -> bool {
        self.allowed_channels.is_empty()
            || allows(&self.allowed_channels, &channel.to_ascii_lowercase())
    }

    fn requires_mention(&self, channel: &str) -> bool {
        if !self.require_mention {
            return false;
        }
        let channel = channel.to_ascii_lowercase();
        !(self.free_response_channels.contains("*")
            || self.free_response_channels.contains(&channel))
    }
}

fn env_allow_set(name: &str) -> HashSet<String> {
    std::env::var(name)
        .ok()
        .map(|raw| coerce_allow_set(Some(&raw)))
        .unwrap_or_default()
        .into_iter()
        .map(|entry| entry.to_ascii_lowercase())
        .collect()
}

pub struct IrcAdapter {
    socket: SharedLineSocket,
    nickname: String,
    channel: String,
    policy: IrcPolicy,
}

impl IrcAdapter {
    pub fn new(
        socket: SharedLineSocket,
        nickname: impl Into<String>,
        channel: impl Into<String>,
    ) -> Self {
        Self::with_policy(socket, nickname, channel, IrcPolicy::from_env())
    }

    fn with_policy(
        socket: SharedLineSocket,
        nickname: impl Into<String>,
        channel: impl Into<String>,
        policy: IrcPolicy,
    ) -> Self {
        Self {
            socket: Arc::clone(&socket),
            nickname: nickname.into(),
            channel: channel.into(),
            policy,
        }
    }

    /// The wire name we register with. Also how inbound lines are matched to us.
    pub fn nickname(&self) -> &str {
        &self.nickname
    }

    /// Send one raw line (used by tests and by the host for housekeeping).
    pub async fn send_raw(&self, line: &str) -> bool {
        self.socket.send_line(line).await.is_ok()
    }

    /// Read one line and normalize it. Returns `Ok(None)` for lines that carry no message (server
    /// numerics, our own joins) and `Err` only when the stream fails.
    pub async fn next_event(&self) -> Result<Option<MessageEvent>, String> {
        loop {
            let Some(line) = self
                .socket
                .next_line()
                .await
                .map_err(|err| err.to_string())?
            else {
                // End of stream means the connection died; surface it so the host re-dials and
                // re-registers instead of polling a dead socket forever.
                return Err("irc connection closed".to_string());
            };
            // Keep the connection alive while we are only reading.
            if let Some(token) = line.strip_prefix("PING ") {
                let _ = self.socket.send_line(&format!("PONG {token}")).await;
                continue;
            }
            if let Some(event) = parse_privmsg_with(&line, &self.nickname, &self.policy) {
                return Ok(Some(event));
            }
        }
    }
}

/// Parse `:nick!user@host PRIVMSG #chan :text` into an event, skipping our own echo and
/// applying the default policy.
#[cfg(test)]
fn parse_privmsg(line: &str, own_nick: &str) -> Option<MessageEvent> {
    parse_privmsg_with(line, own_nick, &IrcPolicy::default())
}

/// Parse one inbound PRIVMSG with the adapter's allowlist/addressing policy applied.
///
/// DMs addressed to our own nick get the sender nick as `chat_id` (matching Hermes), so a reply
/// reaches the human instead of the bot itself. Channel messages keep the channel target.
fn parse_privmsg_with(line: &str, own_nick: &str, policy: &IrcPolicy) -> Option<MessageEvent> {
    let rest = line.strip_prefix(':')?;
    let mut parts = rest.splitn(3, ' ');
    let prefix = parts.next()?;
    let command = parts.next()?;
    if !command.eq_ignore_ascii_case("PRIVMSG") {
        return None;
    }
    let tail = parts.next()?;
    let (target, raw_text) = tail.split_once(" :")?;
    let nick = prefix.split('!').next().unwrap_or(prefix);
    if nick.eq_ignore_ascii_case(own_nick) {
        return None;
    }
    let raw_text = raw_text.trim();
    if raw_text.is_empty() {
        return None;
    }
    // Other CTCP requests are not messages; ACTION is converted to an emote line.
    if raw_text.starts_with('\x01') && !raw_text.starts_with("\x01ACTION ") {
        return None;
    }
    let is_action = raw_text.starts_with("\x01ACTION ") && raw_text.ends_with('\x01');
    let mut body = if is_action {
        raw_text[8..raw_text.len() - 1].trim()
    } else {
        raw_text
    };
    if body.is_empty() {
        return None;
    }

    let is_channel = target.starts_with('#') || target.starts_with('&');
    let mut mentioned = false;
    if is_channel {
        if !policy.allows_channel(target) {
            return None;
        }
        match strip_address(body, own_nick) {
            Some(addressed) => {
                mentioned = true;
                body = addressed.trim();
            }
            None if policy.requires_mention(target) => return None,
            None => {}
        }
    }
    if !policy.allows_user(nick) {
        return None;
    }
    if body.is_empty() {
        return None;
    }
    let text = if is_action {
        format!("* {nick} {body}")
    } else {
        body.to_string()
    };

    let chat_type = if is_channel { "group" } else { "dm" };
    let chat_id = if is_channel { target } else { nick };
    let platform = Platform::new("irc").expect("valid platform");
    let mut source = SessionSource::new(platform, chat_id);
    source.chat_name = Some(chat_id.to_string());
    source.chat_type = chat_type.to_string();
    source.user_id = Some(nick.to_string());
    source.user_name = Some(nick.to_string());

    let mut event = MessageEvent::new(text, source);
    event.user_id = Some(nick.to_string());
    event.user_name = Some(nick.to_string());
    event.raw_message = Some(serde_json::json!({
        "line": line,
        "target": target,
        "channel": if is_channel { Some(target) } else { None },
        "mentioned": mentioned,
    }));
    Some(event)
}

/// Strip a leading `nick:` / `nick,` / `nick ` address (case-insensitive) from channel text.
fn strip_address<'a>(text: &'a str, own_nick: &str) -> Option<&'a str> {
    if own_nick.is_empty() {
        return None;
    }
    let mut chars = text.chars();
    let mut consumed = 0usize;
    for expected in own_nick.chars() {
        let ch = chars.next()?;
        if !ch.eq_ignore_ascii_case(&expected) {
            return None;
        }
        consumed += ch.len_utf8();
    }
    let sep = chars.next()?;
    if !matches!(sep, ':' | ',' | ' ') {
        return None;
    }
    text.get(consumed + sep.len_utf8()..)
}

/// Payload byte budget left on an IRC wire line after `PRIVMSG <target> :` and CRLF.
fn privmsg_byte_budget(target: &str) -> usize {
    let framing = "PRIVMSG ".len() + target.len() + " :".len() + 2;
    IRC_MAX_WIRE_LINE_BYTES.saturating_sub(framing)
}

/// Neutralize CR/LF/NUL and other protocol control characters so content cannot inject
/// additional IRC lines or CTCP frames.
fn sanitize_irc_text(text: &str) -> String {
    text.chars()
        .filter_map(|ch| match ch {
            '\r' => Some(' '),
            '\0' => None,
            ch if ch.is_control() && ch != '\t' => None,
            ch => Some(ch),
        })
        .collect()
}

fn strip_code_fences(text: &str) -> String {
    text.split('\n')
        .filter(|line| {
            let trimmed = line.trim_start();
            let Some(info) = trimmed.strip_prefix("```") else {
                return true;
            };
            !info
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '+' | '#' | ' '))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn strip_delimited(text: &str, delim: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find(delim) {
        out.push_str(&rest[..open]);
        let after = &rest[open + delim.len()..];
        let Some(close) = after.find(delim) else {
            out.push_str(&rest[open..]);
            return out;
        };
        if close == 0 {
            out.push_str(delim);
            rest = after;
            continue;
        }
        let content = &after[..close];
        if content.contains('\n') {
            out.push_str(delim);
            rest = after;
            continue;
        }
        if delim == "_" {
            let before_ok = out
                .chars()
                .last()
                .is_none_or(|ch| !ch.is_alphanumeric() && ch != '_');
            let after_ok = after[close + delim.len()..]
                .chars()
                .next()
                .is_none_or(|ch| !ch.is_alphanumeric() && ch != '_');
            if !before_ok || !after_ok {
                out.push_str(delim);
                rest = after;
                continue;
            }
        }
        out.push_str(content);
        rest = &after[close + delim.len()..];
    }
    out.push_str(rest);
    out
}

fn strip_links(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(bracket) = rest.find('[') {
        let is_image = rest[..bracket].ends_with('!');
        let head_end = if is_image { bracket - 1 } else { bracket };
        out.push_str(&rest[..head_end]);
        let after = &rest[bracket..];
        let Some(close) = after.find("](") else {
            out.push_str(&rest[head_end..]);
            return out;
        };
        if close <= 1 {
            out.push_str(&rest[head_end..=bracket]);
            rest = &rest[bracket + 1..];
            continue;
        }
        let url_start = close + 2;
        let Some(paren) = after[url_start..].find(')') else {
            out.push_str(&rest[head_end..]);
            return out;
        };
        let label = &after[1..close];
        let url = &after[url_start..url_start + paren];
        if is_image {
            out.push_str(url);
        } else {
            out.push_str(label);
            out.push_str(" (");
            out.push_str(url);
            out.push(')');
        }
        rest = &after[url_start + paren + 1..];
    }
    out.push_str(rest);
    out
}

/// Convert basic markdown to plain text for IRC, following Hermes' IRC markdown rules.
fn strip_markdown(text: &str) -> String {
    let text = strip_code_fences(text);
    let text = strip_delimited(&text, "**");
    let text = strip_delimited(&text, "__");
    let text = strip_delimited(&text, "*");
    let text = strip_delimited(&text, "_");
    let text = strip_delimited(&text, "`");
    strip_links(&text)
}

#[async_trait]
impl PlatformAdapter for IrcAdapter {
    async fn connect(&mut self, _is_reconnect: bool) -> bool {
        if self
            .socket
            .send_line(&format!("NICK {}", self.nickname))
            .await
            .is_err()
        {
            return false;
        }
        if self
            .socket
            .send_line(&format!("USER {} 0 * :{}", self.nickname, self.nickname))
            .await
            .is_err()
        {
            return false;
        }
        if !self.channel.is_empty()
            && self
                .socket
                .send_line(&format!("JOIN {}", self.channel))
                .await
                .is_err()
        {
            return false;
        }
        true
    }

    async fn disconnect(&mut self) {
        let _ = self.socket.send_line("QUIT :vikram gateway").await;
    }

    async fn send(
        &self,
        chat_id: &str,
        content: &str,
        _reply_to: Option<&str>,
        _metadata: Option<serde_json::Value>,
    ) -> SendResult {
        let target = if chat_id.trim().is_empty() {
            self.channel.trim()
        } else {
            chat_id.trim()
        };
        if target.is_empty() {
            return SendResult::failed("irc needs a channel or nick", Some("bad_format"));
        }
        if content.trim().is_empty() {
            return SendResult::failed("empty message content", Some("bad_format"));
        }
        // A newline in the target or body would inject arbitrary IRC commands onto the
        // operator's connection — strip all line breaks before framing.
        if target.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return SendResult::failed(
                "irc target contains control characters",
                Some("bad_format"),
            );
        }
        let budget = IRC_MAX_MESSAGE_LENGTH.min(privmsg_byte_budget(target));
        if budget == 0 {
            return SendResult::failed("irc target too long for a wire line", Some("bad_format"));
        }
        let plain = strip_markdown(content);
        let mut chunks: Vec<String> = Vec::new();
        for line in plain.split('\n') {
            let safe = sanitize_irc_text(line);
            let paragraph = safe.trim();
            if paragraph.is_empty() {
                continue;
            }
            chunks.extend(truncate_message(paragraph, budget, str::len));
        }
        if chunks.is_empty() {
            return SendResult::failed("empty message content", Some("bad_format"));
        }
        for chunk in &chunks {
            // IRC has no message ids and no acknowledgement: a refused line is the only failure.
            if let Err(err) = self
                .socket
                .send_line(&format!("PRIVMSG {target} :{chunk}"))
                .await
            {
                return SendResult::failed(format!("irc send failed: {err}"), Some("transient"))
                    .retryable(None);
            }
        }
        SendResult::ok("")
    }

    fn splits_long_messages(&self) -> bool {
        true
    }

    fn max_message_length(&self) -> usize {
        IRC_MAX_MESSAGE_LENGTH
    }

    async fn get_chat_info(&self, chat_id: &str) -> ChatInfo {
        ChatInfo {
            name: chat_id.to_string(),
            chat_type: if chat_id.starts_with('#') || chat_id.starts_with('&') {
                "group".to_string()
            } else {
                "dm".to_string()
            },
        }
    }

    async fn send_typing(&self, _chat_id: &str, _metadata: Option<serde_json::Value>) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::socket::{LineSocket, SharedLineSocket, SocketError};
    use async_trait::async_trait;
    use std::sync::Mutex;

    struct MockSocket {
        sent: Mutex<Vec<String>>,
        incoming: Mutex<std::collections::VecDeque<String>>,
    }

    impl MockSocket {
        fn new(incoming: Vec<String>) -> Arc<Self> {
            Arc::new(Self {
                sent: Mutex::new(Vec::new()),
                incoming: Mutex::new(incoming.into()),
            })
        }
        fn sent(&self) -> Vec<String> {
            self.sent.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl LineSocket for MockSocket {
        async fn send_line(&self, line: &str) -> Result<(), SocketError> {
            self.sent.lock().unwrap().push(line.to_string());
            Ok(())
        }
        async fn next_line(&self) -> Result<Option<String>, SocketError> {
            Ok(self.incoming.lock().unwrap().pop_front())
        }
    }

    fn build(incoming: Vec<String>) -> (IrcAdapter, Arc<MockSocket>) {
        let socket = MockSocket::new(incoming);
        let adapter = IrcAdapter::with_policy(
            Arc::clone(&socket) as SharedLineSocket,
            "vikram",
            "#general",
            IrcPolicy::default(),
        );
        (adapter, socket)
    }

    fn build_with_policy(
        incoming: Vec<String>,
        policy: IrcPolicy,
    ) -> (IrcAdapter, Arc<MockSocket>) {
        let socket = MockSocket::new(incoming);
        let adapter = IrcAdapter::with_policy(
            Arc::clone(&socket) as SharedLineSocket,
            "vikram",
            "#general",
            policy,
        );
        (adapter, socket)
    }

    #[tokio::test]
    async fn connect_registers_and_joins() {
        let (mut adapter, socket) = build(vec![]);
        assert!(adapter.connect(false).await);
        assert_eq!(
            socket.sent(),
            vec![
                "NICK vikram".to_string(),
                "USER vikram 0 * :vikram".to_string(),
                "JOIN #general".to_string()
            ]
        );
    }

    #[tokio::test]
    async fn send_posts_privmsg_and_chunks() {
        let (adapter, socket) = build(vec![]);
        assert!(adapter.send("#general", "hello", None, None).await.success);
        assert_eq!(socket.sent(), vec!["PRIVMSG #general :hello"]);

        let long = "x".repeat(IRC_MAX_MESSAGE_LENGTH + 1);
        assert!(adapter.send("#general", &long, None, None).await.success);
        let sent = socket.sent();
        assert_eq!(sent.len(), 3);
        for line in &sent[1..] {
            let body = line.split_once(" :").expect("body").1;
            assert!(body.chars().count() <= IRC_MAX_MESSAGE_LENGTH);
        }
    }

    #[tokio::test]
    async fn a_blank_target_falls_back_to_the_configured_channel() {
        let (adapter, socket) = build(vec![]);
        assert!(adapter.send("", "hi", None, None).await.success);
        assert_eq!(socket.sent(), vec!["PRIVMSG #general :hi"]);
    }

    #[tokio::test]
    async fn blank_content_does_not_touch_the_socket() {
        let (adapter, socket) = build(vec![]);
        assert!(!adapter.send("#c", "  ", None, None).await.success);
        assert!(socket.sent().is_empty());
    }

    #[tokio::test]
    async fn inbound_privmsg_becomes_an_event_and_ping_is_answered() {
        let (adapter, socket) = build(vec![
            "PING :tok".to_string(),
            "PONG :tok".to_string(),
            ":alice!u@h PRIVMSG #general :vikram: hello there".to_string(),
        ]);
        let event = adapter.next_event().await.unwrap().expect("event");
        assert_eq!(event.text, "hello there");
        assert_eq!(event.source.chat_id, "#general");
        assert_eq!(event.source.chat_type, "group");
        assert_eq!(event.user_id.as_deref(), Some("alice"));
        assert!(socket.sent().contains(&"PONG :tok".to_string()));
    }

    #[tokio::test]
    async fn our_own_echo_is_skipped() {
        let (adapter, _) = build(vec![
            ":vikram!u@h PRIVMSG #general :my own words".to_string(),
            ":bob!u@h PRIVMSG #general :vikram, hi".to_string(),
        ]);
        let event = adapter.next_event().await.unwrap().expect("event");
        assert_eq!(event.user_id.as_deref(), Some("bob"));
    }

    #[tokio::test]
    async fn end_of_stream_is_an_error() {
        let (adapter, _) = build(vec![]);
        assert!(adapter.next_event().await.is_err());
    }

    #[tokio::test]
    async fn chat_info_and_typing_are_local() {
        let (adapter, socket) = build(vec![]);
        assert_eq!(adapter.get_chat_info("#general").await.chat_type, "group");
        assert_eq!(adapter.get_chat_info("&local").await.chat_type, "group");
        assert_eq!(adapter.get_chat_info("bob").await.chat_type, "dm");
        adapter.send_typing("#general", None).await;
        assert!(socket.sent().is_empty());
    }

    #[tokio::test]
    async fn dm_reply_targets_the_sender_not_the_bot() {
        let (adapter, socket) = build(vec![":alice!u@h PRIVMSG vikram :hello in dm".to_string()]);
        let event = adapter.next_event().await.unwrap().expect("dm event");
        assert_eq!(event.source.chat_type, "dm");
        assert_eq!(event.source.chat_id, "alice");
        assert_eq!(event.text, "hello in dm");
        let raw = event.raw_message.as_ref().expect("raw metadata");
        assert_eq!(raw["target"], "vikram");
        assert!(raw["channel"].is_null());

        assert!(
            adapter
                .send(&event.source.chat_id, "reply", None, None)
                .await
                .success
        );
        assert_eq!(socket.sent(), vec!["PRIVMSG alice :reply"]);
    }

    #[tokio::test]
    async fn channel_mentions_are_required_and_stripped() {
        let (adapter, _) = build(vec![
            ":alice!u@h PRIVMSG #general :unaddressed chatter".to_string(),
            ":alice!u@h PRIVMSG #general :VIKRAM: addressed one".to_string(),
            ":alice!u@h PRIVMSG #general :vikram, addressed two".to_string(),
            ":alice!u@h PRIVMSG #general :vikram addressed three".to_string(),
        ]);
        let first = adapter.next_event().await.unwrap().expect("first");
        assert_eq!(first.text, "addressed one");
        let second = adapter.next_event().await.unwrap().expect("second");
        assert_eq!(second.text, "addressed two");
        let third = adapter.next_event().await.unwrap().expect("third");
        assert_eq!(third.text, "addressed three");
        assert_eq!(first.raw_message.as_ref().unwrap()["mentioned"], true);
        assert!(adapter.next_event().await.is_err());
    }

    #[tokio::test]
    async fn policy_filters_disallowed_users_and_channels() {
        let policy = IrcPolicy {
            allowed_users: HashSet::from(["alice".to_string()]),
            allowed_channels: HashSet::from(["#general".to_string()]),
            ..IrcPolicy::default()
        };
        let (adapter, _) = build_with_policy(
            vec![
                ":bob!u@h PRIVMSG #general :vikram: from bob".to_string(),
                ":alice!u@h PRIVMSG #other :vikram: wrong channel".to_string(),
                ":alice!u@h PRIVMSG vikram :dm from alice".to_string(),
                ":bob!u@h PRIVMSG vikram :dm from bob".to_string(),
            ],
            policy,
        );
        let event = adapter.next_event().await.unwrap().expect("allowed dm");
        assert_eq!(event.source.chat_id, "alice");
        assert_eq!(event.text, "dm from alice");
        assert!(adapter.next_event().await.is_err());
    }

    #[tokio::test]
    async fn allow_all_users_overrides_the_allowlist() {
        let policy = IrcPolicy {
            allowed_users: HashSet::from(["alice".to_string()]),
            allow_all_users: true,
            ..IrcPolicy::default()
        };
        let (adapter, _) =
            build_with_policy(vec![":bob!u@h PRIVMSG vikram :hello".to_string()], policy);
        let event = adapter.next_event().await.unwrap().expect("event");
        assert_eq!(event.source.chat_id, "bob");
    }

    #[tokio::test]
    async fn free_response_channels_skip_the_mention_gate() {
        let policy = IrcPolicy {
            free_response_channels: HashSet::from(["#general".to_string()]),
            ..IrcPolicy::default()
        };
        let (adapter, _) = build_with_policy(
            vec![":alice!u@h PRIVMSG #general :no mention needed".to_string()],
            policy,
        );
        let event = adapter.next_event().await.unwrap().expect("event");
        assert_eq!(event.text, "no mention needed");
        assert_eq!(event.raw_message.as_ref().unwrap()["mentioned"], false);
    }

    #[tokio::test]
    async fn ctcp_action_is_converted_and_other_ctcp_is_ignored() {
        let (adapter, _) = build(vec![
            ":alice!u@h PRIVMSG #general :\x01VERSION x\x01".to_string(),
            ":alice!u@h PRIVMSG #general :\x01ACTION vikram: waves\x01".to_string(),
        ]);
        let event = adapter.next_event().await.unwrap().expect("action");
        assert_eq!(event.text, "* alice waves");
    }

    #[tokio::test]
    async fn send_strips_markdown_and_control_characters() {
        let (adapter, socket) = build(vec![]);
        assert!(
            adapter
                .send(
                    "#general",
                    "**bold** and `code` [x](http://u)\r\0",
                    None,
                    None,
                )
                .await
                .success
        );
        assert_eq!(
            socket.sent(),
            vec!["PRIVMSG #general :bold and code x (http://u)"]
        );
    }

    #[tokio::test]
    async fn send_chunks_by_utf8_bytes_within_wire_limit() {
        let (adapter, socket) = build(vec![]);
        let content = "é".repeat(300); // 600 bytes, 300 codepoints
        assert!(adapter.send("#general", &content, None, None).await.success);
        let sent = socket.sent();
        assert_eq!(sent.len(), 2);
        for line in &sent {
            assert!(
                line.len() + 2 <= IRC_MAX_WIRE_LINE_BYTES,
                "wire line too long: {} bytes",
                line.len() + 2
            );
            assert!(line.split_once(" :").unwrap().1.len() <= IRC_MAX_MESSAGE_LENGTH);
        }
        let reassembled: String = sent
            .iter()
            .map(|line| line.split_once(" :").unwrap().1)
            .collect();
        assert_eq!(reassembled, content);

        let long_target = format!("#{}", "x".repeat(120));
        let budget = privmsg_byte_budget(&long_target);
        assert!(budget < IRC_MAX_MESSAGE_LENGTH);
        let (adapter, socket) = build(vec![]);
        let content = "y".repeat(1000);
        assert!(
            adapter
                .send(&long_target, &content, None, None)
                .await
                .success
        );
        let sent = socket.sent();
        assert!(sent.len() > 2);
        for line in &sent {
            assert!(line.len() + 2 <= IRC_MAX_WIRE_LINE_BYTES);
            assert!(line.split_once(" :").unwrap().1.len() <= budget);
        }
    }

    // -- arbitrary-input tests: the PRIVMSG line parser must never panic ------------------------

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

    /// `parse_privmsg` on arbitrary lines and nicks: `Some`/`None`, never a panic.
    #[test]
    fn privmsg_parser_never_panics() {
        let mut rng = FuzzRng(0x1C21_5EED_0BAD_C0DE);
        const PIECES: &[&str] = &[
            ":",
            "nick!user@host",
            "PRIVMSG",
            "privmsg",
            " ",
            "#chan",
            "&chan",
            "dm",
            " :",
            "text",
            "\r\n",
            "\n",
            "\u{0}",
            "é",
            "🙂",
            "99999999999999999999",
        ];
        for _ in 0..2500 {
            let mut line = String::new();
            for _ in 0..1 + rng.below(16) {
                line.push_str(PIECES[rng.below(PIECES.len())]);
            }
            let nick_len = rng.below(12);
            let own_nick: String = (0..nick_len)
                .map(|_| (b'a' + (rng.next() % 26) as u8) as char)
                .collect();
            let _ = parse_privmsg(&line, &own_nick);
        }
        // Edge shapes: valid prefix then garbage, empty, only colons.
        for line in [
            "",
            ":",
            ":n!u@h PRIVMSG #c :hi",
            ":n PRIVMSG",
            ":n PRIVMSG #c",
            ":n PRIVMSG #c :",
            ":n!u@h PING #c :x",
            "garbage :n!u@h PRIVMSG #c :tail",
            ":n!u@h PRIVMSG #c :\u{0}\u{fffd} 🙂",
        ] {
            let _ = parse_privmsg(line, "n");
            let _ = parse_privmsg(line, "");
        }
    }
}
