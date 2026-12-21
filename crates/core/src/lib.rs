//! Shared core for IronVault: backup format, repository storage, retention,
//! restore engine, text diff, and configuration.
//!
//! Platform-specific code and user interfaces call into this crate so that the
//! backup format and recovery behavior stay consistent across agents, the
//! server, and future Live Recovery.

pub mod backup;
pub mod chunk;
pub mod config;
pub mod diff;
pub mod disk;
pub mod error;
pub mod hash;
pub mod manifest;
pub mod restore;
pub mod retention;
pub mod store;

pub use error::{Error, Result};
