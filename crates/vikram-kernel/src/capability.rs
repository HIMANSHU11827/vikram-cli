//! Monotonically attenuating capability leases and cryptographic tool receipts.

use crate::KernelError;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityLease {
    pub lease_id: String,
    pub issued_at_ms: u64,
    pub expires_at_ms: u64,
    pub allowed_tools: Option<HashSet<String>>,
    pub writable_roots: Vec<PathBuf>,
    pub allow_network: bool,
    pub max_delegation_depth: u8,
}

impl CapabilityLease {
    pub fn new_root(
        issued_at_ms: u64,
        expires_at_ms: u64,
        allowed_tools: Option<HashSet<String>>,
        writable_roots: Vec<PathBuf>,
        allow_network: bool,
        max_delegation_depth: u8,
    ) -> Self {
        Self {
            lease_id: format!("lease-{}", Uuid::new_v4()),
            issued_at_ms,
            expires_at_ms,
            allowed_tools,
            writable_roots: writable_roots
                .into_iter()
                .map(|p| normalize_path(&p))
                .collect(),
            allow_network,
            max_delegation_depth,
        }
    }

    pub fn is_expired(&self, now_ms: u64) -> bool {
        now_ms >= self.expires_at_ms
    }

    pub fn allows_tool(&self, name: &str) -> bool {
        match &self.allowed_tools {
            None => true,
            Some(tools) => tools.contains(name),
        }
    }

    pub fn allows_write(&self, path: &Path) -> bool {
        if self.writable_roots.is_empty() {
            return false;
        }
        let target = normalize_path(path);
        self.writable_roots
            .iter()
            .any(|root| target.starts_with(normalize_path(root)))
    }

    /// Intersects two leases: the result never exceeds either side on any axis.
    /// Unlike [`Self::narrow`], this does not consume delegation depth — both
    /// leases were minted already-attenuated — and it never fails: a crafted
    /// lease that tries to widen simply intersects down to the smaller grant.
    pub fn intersect(&self, other: &CapabilityLease) -> CapabilityLease {
        let allowed_tools = match (&self.allowed_tools, &other.allowed_tools) {
            (None, None) => None,
            (None, Some(tools)) => Some(tools.clone()),
            (Some(tools), None) => Some(tools.clone()),
            (Some(a), Some(b)) => Some(a.intersection(b).cloned().collect()),
        };

        let mut writable_roots: Vec<PathBuf> = Vec::new();
        for root in self
            .writable_roots
            .iter()
            .chain(other.writable_roots.iter())
        {
            let normalized = normalize_path(root);
            let contained = self
                .writable_roots
                .iter()
                .any(|r| normalized.starts_with(normalize_path(r)))
                && other
                    .writable_roots
                    .iter()
                    .any(|r| normalized.starts_with(normalize_path(r)));
            if contained && !writable_roots.contains(&normalized) {
                writable_roots.push(normalized);
            }
        }

        CapabilityLease {
            lease_id: other.lease_id.clone(),
            issued_at_ms: other.issued_at_ms,
            expires_at_ms: self.expires_at_ms.min(other.expires_at_ms),
            allowed_tools,
            writable_roots,
            allow_network: self.allow_network && other.allow_network,
            max_delegation_depth: self.max_delegation_depth.min(other.max_delegation_depth),
        }
    }

    /// Derive a child lease with strictly attenuated (never widened) capabilities.
    pub fn narrow(
        &self,
        req_tools: Option<&HashSet<String>>,
        req_roots: Option<&[PathBuf]>,
        req_network: bool,
        req_expires_at_ms: u64,
        req_depth: u8,
    ) -> Result<CapabilityLease, KernelError> {
        if self.max_delegation_depth == 0 {
            return Err(KernelError::InvalidCapability(
                "delegation depth exhausted (max_delegation_depth == 0)".to_owned(),
            ));
        }

        let max_delegation_depth = self.max_delegation_depth.saturating_sub(1).min(req_depth);
        let expires_at_ms = self.expires_at_ms.min(req_expires_at_ms);
        let allow_network = self.allow_network && req_network;

        let allowed_tools = match (&self.allowed_tools, req_tools) {
            (None, None) => None,
            (None, Some(req)) => Some(req.clone()),
            (Some(parent), None) => Some(parent.clone()),
            (Some(parent), Some(req)) => {
                let disallowed: Vec<&str> = req
                    .iter()
                    .filter(|t| !parent.contains(t.as_str()))
                    .map(String::as_str)
                    .collect();
                if !disallowed.is_empty() {
                    return Err(KernelError::InvalidCapability(format!(
                        "cannot widen allowed_tools beyond parent lease: {}",
                        disallowed.join(", ")
                    )));
                }
                let intersection: HashSet<String> = parent.intersection(req).cloned().collect();
                if !req.is_empty() && intersection.is_empty() {
                    return Err(KernelError::InvalidCapability(
                        "allowed_tools intersection is empty".to_owned(),
                    ));
                }
                Some(intersection)
            }
        };

        let writable_roots = match req_roots {
            None => self.writable_roots.clone(),
            Some(roots) => {
                if self.writable_roots.is_empty() {
                    if !roots.is_empty() {
                        return Err(KernelError::InvalidCapability(
                            "parent lease has no writable roots; child cannot add roots".to_owned(),
                        ));
                    }
                    Vec::new()
                } else {
                    let mut normalized = Vec::with_capacity(roots.len());
                    for root in roots {
                        let norm = normalize_path(root);
                        if !self
                            .writable_roots
                            .iter()
                            .any(|parent| norm.starts_with(normalize_path(parent)))
                        {
                            return Err(KernelError::InvalidCapability(format!(
                                "requested writable root `{}` escapes parent lease roots",
                                root.display()
                            )));
                        }
                        normalized.push(norm);
                    }
                    normalized
                }
            }
        };

        Ok(CapabilityLease {
            lease_id: format!("lease-{}", Uuid::new_v4()),
            issued_at_ms: self.issued_at_ms,
            expires_at_ms,
            allowed_tools,
            writable_roots,
            allow_network,
            max_delegation_depth,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolReceipt {
    pub receipt_id: String,
    pub lease_id: String,
    pub tool: String,
    pub input_hash: String,
    pub output_hash: String,
    pub ts_ms: u64,
    pub ok: bool,
}

impl ToolReceipt {
    pub fn compute(
        lease_id: impl Into<String>,
        tool: impl Into<String>,
        input_bytes: &[u8],
        output_bytes: &[u8],
        ts_ms: u64,
        ok: bool,
    ) -> Self {
        Self {
            receipt_id: format!("rcpt-{}", Uuid::new_v4()),
            lease_id: lease_id.into(),
            tool: tool.into(),
            input_hash: sha256_hex(input_bytes),
            output_hash: sha256_hex(output_bytes),
            ts_ms,
            ok,
        }
    }
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn normalize_path(path: &Path) -> PathBuf {
    let abs = if path.is_relative() {
        if let Ok(cwd) = std::env::current_dir() {
            cwd.join(path)
        } else {
            path.to_path_buf()
        }
    } else {
        path.to_path_buf()
    };

    let mut existing = abs.as_path();
    let mut tail = Vec::new();
    loop {
        if existing.exists() {
            break;
        }
        match (existing.file_name(), existing.parent()) {
            (Some(name), Some(parent)) => {
                tail.push(name.to_os_string());
                existing = parent;
            }
            _ => break,
        }
    }

    let mut combined = if existing.exists() {
        std::fs::canonicalize(existing).unwrap_or_else(|_| lexical_normalize(existing))
    } else {
        lexical_normalize(existing)
    };

    for part in tail.into_iter().rev() {
        combined.push(part);
    }
    lexical_normalize(&combined)
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    // Only push `..` if there is no root prefix; anchored paths clamp at `/`.
                    if !path.is_absolute() {
                        out.push(Component::ParentDir.as_os_str());
                    }
                }
            }
            Component::Normal(s) => out.push(s),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn tool_set(names: &[&str]) -> HashSet<String> {
        names.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn root_and_narrow_enforce_monotonic_attenuation() {
        let dir = TempDir::new().unwrap();
        let sub = dir.path().join("src");
        std::fs::create_dir_all(&sub).unwrap();

        let root = CapabilityLease::new_root(
            1_000,
            10_000,
            Some(tool_set(&["fs.read", "fs.write", "shell"])),
            vec![dir.path().to_path_buf()],
            true,
            2,
        );
        assert!(!root.is_expired(9_999));
        assert!(root.is_expired(10_000));
        assert!(root.allows_tool("fs.read"));
        assert!(!root.allows_tool("web.fetch"));
        assert!(root.allows_write(&sub.join("new_file.rs")));
        assert!(!root.allows_write(&dir.path().join("../outside.rs")));

        // Valid narrowing
        let req_tools = tool_set(&["fs.read", "fs.write"]);
        let child = root
            .narrow(
                Some(&req_tools),
                Some(std::slice::from_ref(&sub)),
                false,
                5_000,
                5,
            )
            .unwrap();
        assert_ne!(child.lease_id, root.lease_id);
        assert_eq!(child.expires_at_ms, 5_000);
        assert!(!child.allow_network);
        assert_eq!(child.max_delegation_depth, 1); // min(2-1, 5) = 1
        assert!(child.allows_tool("fs.read"));
        assert!(!child.allows_tool("shell"));
        assert!(child.allows_write(&sub.join("deep/file.rs")));
        assert!(!child.allows_write(&dir.path().join("top.rs")));

        // Cannot re-enable network or extend expiry even if requested
        let grandchild = child.narrow(None, None, true, 99_999, 10).unwrap();
        assert!(!grandchild.allow_network);
        assert_eq!(grandchild.expires_at_ms, 5_000);
        assert_eq!(grandchild.max_delegation_depth, 0);

        // Depth 0 cannot delegate further
        let err = grandchild.narrow(None, None, false, 4_000, 1).unwrap_err();
        assert!(matches!(err, KernelError::InvalidCapability(_)));
    }

    #[test]
    fn intersect_never_widens_either_lease() {
        let now = 1_700_000_000_000_u64;
        let parent = CapabilityLease::new_root(
            now,
            now + 10_000,
            Some(tool_set(&["fs.read", "fs.write", "shell.run"])),
            vec![PathBuf::from("/tmp/ws"), PathBuf::from("/tmp/other")],
            true,
            2,
        );
        // A crafted child that tries to widen tools, roots, network and expiry.
        let child = CapabilityLease::new_root(
            now,
            now + 999_999,
            Some(tool_set(&["fs.write", "fs.delete"])),
            vec![PathBuf::from("/tmp/ws/sub"), PathBuf::from("/etc")],
            true,
            5,
        );

        let merged = parent.intersect(&child);
        assert_eq!(
            merged.allowed_tools,
            Some(tool_set(&["fs.write"])),
            "tools are the intersection, never a widening"
        );
        assert_eq!(merged.writable_roots, vec![PathBuf::from("/tmp/ws/sub")]);
        assert!(merged.allow_network, "both parents allowed network here");
        assert_eq!(merged.expires_at_ms, now + 10_000);
        assert_eq!(merged.max_delegation_depth, 2);

        let no_network = CapabilityLease::new_root(
            now,
            now + 10_000,
            None,
            vec![PathBuf::from("/tmp/ws")],
            false,
            1,
        );
        let merged = parent.intersect(&no_network);
        assert!(!merged.allow_network, "network is ANDed, never ORed");
        assert_eq!(
            merged.allowed_tools,
            Some(tool_set(&["fs.read", "fs.write", "shell.run"]))
        );
    }

    #[test]
    fn narrow_rejects_tool_or_root_widening() {
        let dir = TempDir::new().unwrap();
        let other = TempDir::new().unwrap();

        let root = CapabilityLease::new_root(
            1_000,
            10_000,
            Some(tool_set(&["fs.read"])),
            vec![dir.path().to_path_buf()],
            false,
            2,
        );

        // Disjoint / disallowed tool fails
        let bad_tools = tool_set(&["fs.read", "shell"]);
        assert!(matches!(
            root.narrow(Some(&bad_tools), None, false, 9_000, 1),
            Err(KernelError::InvalidCapability(_))
        ));

        let disjoint_tools = tool_set(&["shell"]);
        assert!(matches!(
            root.narrow(Some(&disjoint_tools), None, false, 9_000, 1),
            Err(KernelError::InvalidCapability(_))
        ));

        // Escaping root fails
        assert!(matches!(
            root.narrow(None, Some(&[other.path().to_path_buf()]), false, 9_000, 1),
            Err(KernelError::InvalidCapability(_))
        ));

        // Empty parent roots cannot be widened
        let read_only = CapabilityLease::new_root(1_000, 10_000, None, vec![], false, 2);
        assert!(!read_only.allows_write(&dir.path().join("x.txt")));
        assert!(matches!(
            read_only.narrow(None, Some(&[dir.path().to_path_buf()]), false, 9_000, 1),
            Err(KernelError::InvalidCapability(_))
        ));
        // Empty request on empty parent is fine
        let still_ro = read_only.narrow(None, Some(&[]), false, 9_000, 1).unwrap();
        assert!(still_ro.writable_roots.is_empty());

        // Unrestricted parent tools (None) narrowed to Some
        let narrowed_tools = tool_set(&["fs.read"]);
        let child = read_only
            .narrow(Some(&narrowed_tools), None, false, 9_000, 1)
            .unwrap();
        assert!(child.allows_tool("fs.read"));
        assert!(!child.allows_tool("shell"));
    }

    #[test]
    fn tool_receipt_computes_deterministic_sha256_hashes() {
        let r1 = ToolReceipt::compute("lease-1", "fs.read", b"abc", b"xyz", 42, true);
        let r2 = ToolReceipt::compute("lease-1", "fs.read", b"abc", b"xyz", 42, true);
        assert_eq!(
            r1.input_hash,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(r1.input_hash, r2.input_hash);
        assert_eq!(r1.output_hash, r2.output_hash);
        assert_ne!(r1.receipt_id, r2.receipt_id);
        assert!(r1.ok);
    }
}
