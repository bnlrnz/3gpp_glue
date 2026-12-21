#![forbid(unsafe_code)]
//! Shared primitives for the Glue workspaces: configuration, paths and errors.
//!
//! Domain-specific logic lives in the role crates; this crate contains no SA3,
//! SCAS, Stats or Mirko document rules.

pub mod config;
pub mod error;
pub mod paths;

pub use config::{AppConfig, Config};
pub use error::GlueError;
