//! Savings reports (`stats`, `stats --all`), unrouted command discovery
//! (`discover`), session transcript/rollout analytics, token usage reporting,
//! mistake-driven rule learning (`learn`) and output filter inspection
//! (`filters`).

pub mod agy_sessions;
pub mod discover;
pub mod filters_cli;
pub mod learn;
pub mod rollouts;
pub mod stats;
pub mod tokens;
