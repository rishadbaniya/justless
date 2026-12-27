//! Language parsers (`syn` + 24 Tree-sitter grammars + zero-dep IDL schemas),
//! config outlines, syntax checking, Rust doctest extraction and progressive
//! source snapshots.

pub mod config_outline;
pub mod doctests;
pub mod idl_graph;
pub mod polyglot;
pub mod rust_syntax;
pub mod snapshot;
pub mod syntax_check;
