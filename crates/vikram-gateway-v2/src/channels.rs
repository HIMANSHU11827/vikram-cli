//! Uniform thin Channel Adapter ABI, sender-role capability attenuation,
//! and Ed25519 Device Node Pairing.

use crate::{GatewayError, Result};
use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::{Signature, Verifier as _, VerifyingKey};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::{Arc, Mutex as StdMutex};
use uuid::Uuid;
use vikram_kernel::{CapabilityLease, DeliveryMode, Op, Submission, now_ms};

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelKind {
    Telegram,
    Discord,
    Slack,
    Matrix,
    WhatsApp,
    Webhook,
    Custom(String),
}

impl ChannelKind {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Telegram => "telegram",
            Self::Discord => "discord",
            Self::Slack => "slack",
            Self::Matrix => "matrix",
            Self::WhatsApp => "whatsapp",
            Self::Webhook => "webhook",
            Self::Custom(name) => name.as_str(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboundMessage {
    pub channel: ChannelKind,
    pub sender_id: String,
    pub thread_id: String,
    pub text: String,
    pub ts_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboundMessage {
    pub channel: ChannelKind,
    pub thread_id: String,
    pub text: String,
}

/// Uniform async transport boundary implemented by thin channel adapters.
#[async_trait]
pub trait ChannelAdapter: Send + Sync {
    fn kind(&self) -> ChannelKind;
    async fn send_outbound(&self, msg: OutboundMessage) -> Result<()>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SenderRole {
    Owner,
    Collaborator,
    Untrusted,
}

/// Maps `(channel, sender_id)` to a `SenderRole` and computes strictly attenuated
/// `CapabilityLease` bounds per role.
#[derive(Debug, Clone)]
pub struct ChannelPolicy {
    roles: HashMap<(ChannelKind, String), SenderRole>,
    collaborator_tools: HashSet<String>,
    untrusted_tools: HashSet<String>,
    collaborator_allow_write: bool,
}

impl Default for ChannelPolicy {
    fn default() -> Self {
        Self::new()
    }
}

impl ChannelPolicy {
    pub fn new() -> Self {
        let collaborator_tools = ["tools.search", "lcm.expand", "fs.read"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let untrusted_tools = ["tools.search", "lcm.expand"]
            .into_iter()
            .map(str::to_owned)
            .collect();

        Self {
            roles: HashMap::new(),
            collaborator_tools,
            untrusted_tools,
            collaborator_allow_write: false,
        }
    }

    pub fn with_role(
        mut self,
        channel: ChannelKind,
        sender_id: impl Into<String>,
        role: SenderRole,
    ) -> Self {
        self.roles.insert((channel, sender_id.into()), role);
        self
    }

    pub fn set_role(
        &mut self,
        channel: ChannelKind,
        sender_id: impl Into<String>,
        role: SenderRole,
    ) {
        self.roles.insert((channel, sender_id.into()), role);
    }

    pub fn with_collaborator_tools(mut self, tools: HashSet<String>) -> Self {
        self.collaborator_tools = tools;
        self
    }

    pub fn with_untrusted_tools(mut self, tools: HashSet<String>) -> Self {
        self.untrusted_tools = tools;
        self
    }

    pub fn with_collaborator_write(mut self, allow_write: bool) -> Self {
        self.collaborator_allow_write = allow_write;
        self
    }

    pub fn role_for(&self, channel: &ChannelKind, sender_id: &str) -> SenderRole {
        self.roles
            .get(&(channel.clone(), sender_id.to_owned()))
            .copied()
            .unwrap_or(SenderRole::Untrusted)
    }

    /// Strictly attenuates `root_lease` for `role`. Untrusted senders always receive
    /// empty `writable_roots`, `allow_network = false`, and read-only tools.
    pub fn attenuate_lease(
        &self,
        role: SenderRole,
        root_lease: &CapabilityLease,
    ) -> Result<CapabilityLease> {
        if root_lease.is_expired(now_ms()) {
            return Err(GatewayError::CapabilityDenied(
                "root capability lease is expired".to_owned(),
            ));
        }

        match role {
            SenderRole::Owner => root_lease
                .narrow(
                    None,
                    None,
                    root_lease.allow_network,
                    root_lease.expires_at_ms,
                    root_lease.max_delegation_depth,
                )
                .map_err(GatewayError::from),
            SenderRole::Collaborator => {
                let req_tools = intersect_allowed(root_lease, &self.collaborator_tools);
                let req_roots = if self.collaborator_allow_write {
                    None
                } else {
                    Some(&[][..])
                };
                root_lease
                    .narrow(
                        Some(&req_tools),
                        req_roots,
                        false,
                        root_lease.expires_at_ms,
                        1,
                    )
                    .map_err(GatewayError::from)
            }
            SenderRole::Untrusted => {
                let req_tools = intersect_allowed(root_lease, &self.untrusted_tools);
                root_lease
                    .narrow(
                        Some(&req_tools),
                        Some(&[]),
                        false,
                        root_lease.expires_at_ms,
                        0,
                    )
                    .map_err(GatewayError::from)
            }
        }
    }
}

fn intersect_allowed(root_lease: &CapabilityLease, desired: &HashSet<String>) -> HashSet<String> {
    match &root_lease.allowed_tools {
        None => desired.clone(),
        Some(parent) => parent.intersection(desired).cloned().collect(),
    }
}

/// Routes normalized inbound channel messages into kernel `Submission`s paired
/// with a role-attenuated `CapabilityLease`.
#[derive(Debug, Clone, Default)]
pub struct ChannelRouter {
    policy: ChannelPolicy,
}

impl ChannelRouter {
    pub fn new(policy: ChannelPolicy) -> Self {
        Self { policy }
    }

    pub fn policy(&self) -> &ChannelPolicy {
        &self.policy
    }

    pub fn policy_mut(&mut self) -> &mut ChannelPolicy {
        &mut self.policy
    }

    pub fn route_inbound(
        &self,
        msg: InboundMessage,
        root_lease: &CapabilityLease,
    ) -> Result<(Submission, CapabilityLease)> {
        if msg.text.trim().is_empty() {
            return Err(GatewayError::InvalidRequest(
                "inbound message text cannot be empty".to_owned(),
            ));
        }

        let role = self.policy.role_for(&msg.channel, &msg.sender_id);
        let lease = self.policy.attenuate_lease(role, root_lease)?;
        let session_id = format!("chan:{}:{}", msg.channel.as_str(), msg.thread_id);
        let submission = Submission {
            id: format!("sub-{}", Uuid::new_v4()),
            session_id,
            epoch: 0,
            lease: Some(lease.clone()),
            op: Op::UserPrompt {
                text: msg.text,
                delivery: DeliveryMode::Queue,
            },
        };

        Ok((submission, lease))
    }
}

pub const DEFAULT_CHALLENGE_TTL_MS: u64 = 60_000;
pub const DEFAULT_MAX_ACTIVE_CHALLENGES: usize = 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeRecord {
    pub node_id: String,
    pub pubkey_b64: String,
    pub paired: bool,
    pub registered_ms: u64,
}

struct NodeEntry {
    record: NodeRecord,
    verifying_key: VerifyingKey,
    active_challenges: HashMap<Vec<u8>, u64>,
}

/// Scoped Ed25519 device node pairing registry using challenge-response verification.
#[derive(Clone)]
pub struct NodeRegistry {
    nodes: Arc<StdMutex<HashMap<String, NodeEntry>>>,
    challenge_ttl_ms: u64,
    max_active_challenges: usize,
}

impl Default for NodeRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for NodeRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let guard = self.nodes.lock().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("NodeRegistry")
            .field("node_count", &guard.len())
            .field("challenge_ttl_ms", &self.challenge_ttl_ms)
            .field("max_active_challenges", &self.max_active_challenges)
            .finish()
    }
}

impl NodeRegistry {
    pub fn new() -> Self {
        Self::with_limits(DEFAULT_CHALLENGE_TTL_MS, DEFAULT_MAX_ACTIVE_CHALLENGES)
    }

    pub fn with_limits(challenge_ttl_ms: u64, max_active_challenges: usize) -> Self {
        Self {
            nodes: Arc::new(StdMutex::new(HashMap::new())),
            challenge_ttl_ms,
            max_active_challenges: max_active_challenges.max(1),
        }
    }

    pub fn register_node(&self, node_id: impl Into<String>, pubkey_b64: &str) -> Result<()> {
        let node_id = node_id.into();
        if node_id.trim().is_empty() {
            return Err(GatewayError::NodeAuth("node_id cannot be empty".to_owned()));
        }

        let raw_key = STANDARD
            .decode(pubkey_b64.trim())
            .map_err(|e| GatewayError::NodeAuth(format!("invalid base64 public key: {e}")))?;
        let key_bytes: [u8; 32] = raw_key.try_into().map_err(|_| {
            GatewayError::NodeAuth("ed25519 public key must be exactly 32 bytes".to_owned())
        })?;
        let verifying_key = VerifyingKey::from_bytes(&key_bytes)
            .map_err(|e| GatewayError::NodeAuth(format!("invalid ed25519 public key: {e}")))?;

        let entry = NodeEntry {
            record: NodeRecord {
                node_id: node_id.clone(),
                pubkey_b64: pubkey_b64.trim().to_owned(),
                paired: false,
                registered_ms: now_ms(),
            },
            verifying_key,
            active_challenges: HashMap::new(),
        };

        let mut guard = self.nodes.lock().unwrap_or_else(|e| e.into_inner());
        if guard.get(&node_id).is_some_and(|e| e.record.paired) {
            return Err(GatewayError::NodeAuth(format!(
                "node `{node_id}` is already paired and cannot be overwritten"
            )));
        }
        guard.insert(node_id, entry);
        Ok(())
    }

    /// Issues a one-time 32-byte hex challenge nonce for `node_id`.
    pub fn issue_challenge(&self, node_id: &str) -> Result<String> {
        let mut nonce_bytes = [0u8; 32];
        nonce_bytes[..16].copy_from_slice(Uuid::new_v4().as_bytes());
        nonce_bytes[16..].copy_from_slice(Uuid::new_v4().as_bytes());
        let nonce_hex = encode_hex(&nonce_bytes);
        let now = now_ms();

        let mut guard = self.nodes.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard
            .get_mut(node_id)
            .ok_or_else(|| GatewayError::NotFound(format!("unknown node `{node_id}`")))?;
        entry.active_challenges.retain(|_, exp| now < *exp);
        if entry.active_challenges.len() >= self.max_active_challenges {
            return Err(GatewayError::NodeAuth(format!(
                "too many active challenges for node `{node_id}`"
            )));
        }
        entry.active_challenges.insert(
            nonce_hex.as_bytes().to_vec(),
            now.saturating_add(self.challenge_ttl_ms),
        );
        Ok(nonce_hex)
    }

    /// Verifies a base64-encoded Ed25519 signature over an issued challenge nonce,
    /// consuming the challenge on verification attempt and marking the node paired on success.
    pub fn verify_challenge(&self, node_id: &str, nonce: impl AsRef<[u8]>, sig_b64: &str) -> bool {
        let nonce_bytes = nonce.as_ref();
        let Ok(raw_sig) = STANDARD.decode(sig_b64.trim()) else {
            return false;
        };
        let Ok(sig_bytes): std::result::Result<[u8; 64], _> = raw_sig.try_into() else {
            return false;
        };
        let signature = Signature::from_bytes(&sig_bytes);
        let now = now_ms();

        let mut guard = self.nodes.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = guard.get_mut(node_id) else {
            return false;
        };
        entry.active_challenges.retain(|_, exp| now < *exp);
        let Some(expires_at) = entry.active_challenges.remove(nonce_bytes) else {
            return false;
        };
        if now >= expires_at {
            return false;
        }
        if entry.verifying_key.verify(nonce_bytes, &signature).is_ok() {
            entry.record.paired = true;
            true
        } else {
            false
        }
    }

    pub fn is_paired(&self, node_id: &str) -> bool {
        let guard = self.nodes.lock().unwrap_or_else(|e| e.into_inner());
        guard.get(node_id).is_some_and(|e| e.record.paired)
    }

    pub fn get_node(&self, node_id: &str) -> Option<NodeRecord> {
        let guard = self.nodes.lock().unwrap_or_else(|e| e.into_inner());
        guard.get(node_id).map(|e| e.record.clone())
    }
}

fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}
