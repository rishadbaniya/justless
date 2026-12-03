//! Savings reports (`stats`, `stats --all`), unrouted command discovery
//! (`discover`), session transcript/rollout analytics, token usage reporting
//! and mistake-driven rule learning (`learn`).

pub mod agy_sessions;
pub mod discover;
pub mod learn;
pub mod rollouts;
pub mod stats;
pub mod tokens;
