//! Shared HTTP/SSE transport primitives: network policy validation,
//! SSRF/DNS-rebinding `GuardedResolver`, hardened `reqwest::Client` builder,
//! and byte-oriented Server-Sent Events framing.

pub(crate) mod http;
pub(crate) mod sse;
pub(crate) mod timing;
