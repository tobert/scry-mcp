//! scry-mcp: an MCP server that runs Python to generate SVG, renders it to
//! PNG, and optionally serves a live gallery.
//!
//! The binary (`src/main.rs`) is a thin CLI over this library so integration
//! tests in `tests/` can drive [`server::ScryServer`] in-process.

pub mod board;
pub mod cli;
pub mod error;
pub mod gallery;
pub mod python;
pub mod render;
pub mod server;
