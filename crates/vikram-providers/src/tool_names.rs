//! Reversible wire tool-name sanitization for LLM providers that require
//! `^[a-zA-Z0-9_-]{1,64}$` tool/function names (OpenAI, NVIDIA NIM, Anthropic).

use std::collections::HashMap;
use vikram_loop::CompletionRequest;

const MAX_WIRE_NAME_LEN: usize = 64;
const TRUNCATED_PREFIX_LEN: usize = 55;

/// Per-request bidirectional mapping between canonical internal tool names
/// (e.g. `tools.search`, `fs.read`) and provider-safe wire names.
#[derive(Debug, Clone, Default)]
pub struct ToolNameCodec {
    internal_to_wire: HashMap<String, String>,
    wire_to_internal: HashMap<String, String>,
}

impl ToolNameCodec {
    /// Builds a codec pre-populated in deterministic order from every tool
    /// definition and assistant tool call in `req`.
    pub fn from_request(req: &CompletionRequest) -> Self {
        let mut codec = Self::default();
        for tool in &req.tools {
            codec.register(&tool.name);
        }
        for msg in req
            .prefix
            .iter()
            .chain(req.transcript.iter())
            .chain(req.volatile_suffix.iter())
        {
            for tc in &msg.tool_calls {
                codec.register(&tc.name);
            }
        }
        codec
    }

    /// Returns `true` when `name` already matches `^[a-zA-Z0-9_-]{1,64}$`.
    pub fn is_valid_wire_name(name: &str) -> bool {
        !name.is_empty()
            && name.len() <= MAX_WIRE_NAME_LEN
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    }

    /// Registers `internal` and returns its collision-free wire name.
    pub fn register(&mut self, internal: &str) -> String {
        if let Some(existing) = self.internal_to_wire.get(internal) {
            return existing.clone();
        }

        let base = encode_base(internal);
        let wire = if !self.wire_to_internal.contains_key(&base) {
            base
        } else {
            let mut n = 2usize;
            loop {
                let suffix = format!("_{n}");
                let max_prefix = MAX_WIRE_NAME_LEN.saturating_sub(suffix.len());
                let prefix = &base[..base.len().min(max_prefix)];
                let candidate = format!("{prefix}{suffix}");
                if !self.wire_to_internal.contains_key(&candidate) {
                    break candidate;
                }
                n += 1;
            }
        };

        self.internal_to_wire
            .insert(internal.to_owned(), wire.clone());
        self.wire_to_internal
            .insert(wire.clone(), internal.to_owned());
        wire
    }

    /// Returns the wire-safe tool name for `internal`.
    pub fn encode(&self, internal: &str) -> String {
        self.internal_to_wire
            .get(internal)
            .cloned()
            .unwrap_or_else(|| encode_base(internal))
    }

    /// Decodes a wire tool name back into its canonical internal tool name.
    pub fn decode(&self, wire: &str) -> String {
        self.wire_to_internal
            .get(wire)
            .cloned()
            .unwrap_or_else(|| wire.to_owned())
    }
}

fn encode_base(internal: &str) -> String {
    if ToolNameCodec::is_valid_wire_name(internal) {
        return internal.to_owned();
    }

    let mut sanitized = String::with_capacity(internal.len() + 4);
    for ch in internal.chars() {
        if ch == '.' {
            sanitized.push_str("__");
        } else if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            sanitized.push(ch);
        } else {
            sanitized.push('_');
        }
    }

    if sanitized.is_empty() {
        sanitized.push_str("tool");
    }

    if sanitized.len() > MAX_WIRE_NAME_LEN {
        let hash = fnv1a_32_fold(internal.as_bytes());
        format!("{}_{:08x}", &sanitized[..TRUNCATED_PREFIX_LEN], hash)
    } else {
        sanitized
    }
}

fn fnv1a_32_fold(bytes: &[u8]) -> u32 {
    const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0100_0000_01b3;

    let mut hash = FNV_OFFSET_BASIS;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    ((hash >> 32) ^ (hash & 0xffff_ffff)) as u32
}
