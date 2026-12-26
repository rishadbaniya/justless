//! Coding-agent client setup, project and global hooks, post-routing,
//! shell-read interception, read batching, uninstall and read-only MCP server.

pub mod agents;
pub mod batch;
pub mod claude_permissions;
pub mod global;
pub mod mcp;
pub mod opencode;
pub mod postroute;
pub mod read_gate;
pub mod rewrite;
pub mod shellread;
pub mod uninstall;
