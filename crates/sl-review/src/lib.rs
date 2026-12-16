//! The human side of a comparison: a small loopback server and one page for
//! listening to labelled candidates and recording a choice in the ledger.
//!
//! The server binds 127.0.0.1 only, serves one comparison, hands out audio by
//! opaque asset id and never by path, and accepts writes only from its own
//! page with the current revision of the comparison. Reading records nothing.

pub mod media;
pub mod server;
pub mod spec;

pub use server::{ReviewError, ReviewServer, ServerConfig};
