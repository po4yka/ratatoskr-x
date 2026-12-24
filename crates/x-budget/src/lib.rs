//! Durable per-account provider API budget windows for the ratatoskr-x
//! bounded context: fixed request windows persisted in the owned schema,
//! gated before any provider call happens.

pub mod gate;
pub mod spend;
