use crate::ids::ApprovalId;
use thiserror::Error;

pub type Result<T> = std::result::Result<T, VikramError>;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum VikramError {
    #[error(
        "contract `{id}` incompatible: component requires {required}.x, host provides {host}.x"
    )]
    ContractIncompatible {
        id: String,
        required: u32,
        host: u32,
    },

    #[error("permission denied by policy: {reason}")]
    PolicyDenied { reason: String },

    #[error("approval required before this effect may run ({approval} for {subject})")]
    ApprovalRequired {
        approval: ApprovalId,
        subject: String,
    },

    #[error("operation cancelled")]
    Cancelled,

    #[error("provider is transiently unavailable: {0}")]
    ProviderTransient(String),

    #[error("provider rejected the request: {0}")]
    ProviderRejected(String),

    #[error("storage failure: {0}")]
    Storage(String),

    #[error("effect `{0}` failed to apply")]
    EffectFailed(String),

    #[error("invalid runtime state: {0}")]
    InvalidState(String),

    #[error("tool `{0}` is not registered")]
    UnknownTool(String),

    /// The call itself was malformed — a missing or wrongly typed argument. It is the model's
    /// mistake, not the endpoint's, so it must never render as a provider rejection.
    #[error("invalid tool arguments: {0}")]
    ToolInput(String),

    #[error("step budget exhausted after {0} steps")]
    BudgetExhausted(u32),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_render_the_context_an_operator_needs() {
        let err = VikramError::ContractIncompatible {
            id: "vikram.memory.store".into(),
            required: 3,
            host: 2,
        };
        assert_eq!(
            err.to_string(),
            "contract `vikram.memory.store` incompatible: component requires 3.x, host provides 2.x"
        );
    }
}
