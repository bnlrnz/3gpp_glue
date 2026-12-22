#![forbid(unsafe_code)]
//! Meetings role: session policy, portable folder store, sync/ingest,
//! lineage/export, session supervisor, public gateway logic and central mail.

pub mod blobs;
pub mod config;
pub mod db;
pub mod folder;
pub mod migrations;
pub mod policy;
