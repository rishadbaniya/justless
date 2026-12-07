//! Layer 0 foundation crate for Justless: workspace discovery/settings,
//! redaction, credential privacy screening, shared text/stream primitives,
//! token estimation ratios, project registry and leaf format helpers.

pub mod cli_args;
pub mod components;
pub mod focus;
pub mod git_paths;
pub mod json_edit;
pub mod markdown;
pub mod privacy;
pub mod redact;
pub mod registry;
pub mod text;
pub mod tokens_core;
pub mod view_util;
pub mod workspace;
