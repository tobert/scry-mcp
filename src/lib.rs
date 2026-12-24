//! scry-mcp: an MCP server that runs Python to generate SVG, renders it to
//! PNG, and optionally serves a live gallery.
//!
//! Python runs in worker processes ([`exec`], [`worker`]); the server
//! process never initializes an interpreter.
//!
//! The binary (`src/main.rs`) is a thin CLI over this library so integration
//! tests in `tests/` can drive [`server::ScryServer`] in-process.

#[cfg(not(target_os = "linux"))]
compile_error!(
    "scry-mcp builds only on Linux for now: its worker processes and Unix sockets use \
     Linux-only calls. docs/porting.md maps each one to a macOS counterpart."
);

pub mod archive;
pub mod authority;
pub mod board;
pub mod cli;
pub mod display;
pub mod error;
pub mod exec;
pub mod gallery;
pub mod http_serve;
pub mod inspect;
pub mod loadout;
pub mod mcp_http;
pub mod render;
pub mod sd_notify;
pub mod server;
pub mod skills;
pub mod socket;
pub mod worker;
