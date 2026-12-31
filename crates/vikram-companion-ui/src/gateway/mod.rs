//! Gateway v2 client: pure protocol helpers, SSE parser, raw HTTP and worker threads.

pub mod http;
pub mod protocol;
pub mod sse;
pub mod worker;

pub use worker::{ActionRequest, GatewayHandle};
