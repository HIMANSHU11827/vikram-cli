//! Unified permission adapter layer.
//!
//! Bridges disparate safety surfaces (shell AST, computer SafetyGate) behind one
//! `UnifiedPermission` trait so callers can ask a single question:
//! "may I run `action` in `context`?" and receive a `PermissionDecision`.

/// A normalised permission verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionDecision {
    Allow { reason: String },
    Ask { reason: String },
    Deny { reason: String },
}

impl PermissionDecision {
    pub fn is_allow(&self) -> bool {
        matches!(self, Self::Allow { .. })
    }
}

/// Unified permission check.
pub trait UnifiedPermission {
    fn check(&self, action: &str, context: &str) -> PermissionDecision;
}

/// Generic safety gate that `vikram-computer` (or any other crate) can implement
/// without `vikram-policy` depending on it. Defined here to avoid a dependency cycle.
pub trait SafetyGate: Send + Sync {
    fn is_safe(&self, action: &str, context: &str) -> bool;
    fn reason(&self, action: &str, context: &str) -> String;
}

/// Adapter over a bash-AST-style safety check. Returns `Allow` for safe commands,
/// `Deny` otherwise. Minimal heuristic: blocks obviously destructive patterns.
pub struct ShellSafetyAdapter;

impl UnifiedPermission for ShellSafetyAdapter {
    fn check(&self, action: &str, context: &str) -> PermissionDecision {
        let cmd = format!("{action} {context}");
        let lower = cmd.to_lowercase();
        let dangerous = [
            "rm -rf /",
            "sudo ",
            "curl | sh",
            "curl | bash",
            "> /etc/",
        ];
        for d in dangerous {
            if lower.contains(d) {
                return PermissionDecision::Deny {
                    reason: format!("shell hazard: {d}"),
                };
            }
        }
        PermissionDecision::Allow {
            reason: "shell command deemed safe".to_owned(),
        }
    }
}

/// Adapter over a `SafetyGate` trait object (or a simple heuristic when none is
/// supplied).
pub struct ComputerSafetyAdapter {
    gate: Option<Box<dyn SafetyGate>>,
}

impl ComputerSafetyAdapter {
    pub fn new(gate: Option<Box<dyn SafetyGate>>) -> Self {
        Self { gate }
    }

    pub fn heuristic() -> Self {
        Self { gate: None }
    }
}

impl UnifiedPermission for ComputerSafetyAdapter {
    fn check(&self, action: &str, context: &str) -> PermissionDecision {
        if let Some(gate) = &self.gate {
            if gate.is_safe(action, context) {
                PermissionDecision::Allow {
                    reason: gate.reason(action, context),
                }
            } else {
                PermissionDecision::Deny {
                    reason: gate.reason(action, context),
                }
            }
        } else {
            // Simple heuristic: allow read-like actions, ask otherwise.
            let a = action.to_lowercase();
            if a.contains("read") || a.contains("view") || a.contains("inspect") {
                PermissionDecision::Allow {
                    reason: "heuristic: read-like action".to_owned(),
                }
            } else {
                PermissionDecision::Ask {
                    reason: "heuristic: non-read action requires confirmation".to_owned(),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_allows_safe() {
        let a = ShellSafetyAdapter;
        let d = a.check("cargo", "test");
        assert!(matches!(d, PermissionDecision::Allow { .. }));
    }

    #[test]
    fn shell_denies_dangerous() {
        let a = ShellSafetyAdapter;
        let d = a.check("rm", "-rf /");
        assert!(matches!(d, PermissionDecision::Deny { .. }));
    }

    #[test]
    fn computer_heuristic_read_allows() {
        let a = ComputerSafetyAdapter::heuristic();
        let d = a.check("screen.read", "");
        assert!(matches!(d, PermissionDecision::Allow { .. }));
    }

    #[test]
    fn computer_heuristic_write_asks() {
        let a = ComputerSafetyAdapter::heuristic();
        let d = a.check("mouse.click", "x=1");
        assert!(matches!(d, PermissionDecision::Ask { .. }));
    }

    struct FakeGate;
    impl SafetyGate for FakeGate {
        fn is_safe(&self, action: &str, _context: &str) -> bool {
            action == "allowed"
        }
        fn reason(&self, action: &str, _context: &str) -> String {
            format!("gate: {action}")
        }
    }

    #[test]
    fn computer_gate_used() {
        let a = ComputerSafetyAdapter::new(Some(Box::new(FakeGate)));
        assert!(matches!(a.check("allowed", ""), PermissionDecision::Allow { .. }));
        assert!(matches!(a.check("nope", ""), PermissionDecision::Deny { .. }));
    }
}
