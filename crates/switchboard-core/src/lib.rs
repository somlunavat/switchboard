//! Store, models and coordination rules for switchboard.
//!
//! This crate does no I/O beyond SQLite. The daemon owns the only [`Store`];
//! everything else reaches it through [`api::dispatch`].

pub mod api;
mod error;
pub mod glob;
pub mod model;
mod schema;
mod store;

pub use error::{Error, Result};
pub use store::{Store, utc_hhmm};

/// The mailbox the human reads. Never blocked by leases.
pub const HUMAN: &str = "human";

/// The sender of the daemon's own notices to the human.
pub const SYSTEM: &str = "switchboard";

/// Mail bodies are capped at Claude Code's hook output limit.
pub const MAX_BODY_CHARS: usize = 10_000;
