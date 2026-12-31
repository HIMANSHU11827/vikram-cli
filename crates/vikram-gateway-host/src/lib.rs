//! Runtime host for VIKRAM's messaging gateway adapters.

pub mod gateway;
pub mod gateway_config;

pub use gateway::run;
pub use gateway_config::GatewayAction;
