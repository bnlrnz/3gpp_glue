#![forbid(unsafe_code)]
//! Meetings role: session policy, portable folder store, sync/ingest,
//! lineage/export, session supervisor, public gateway logic and central mail.

pub mod api;
pub mod artifacts;
pub mod blobs;
pub mod config;
pub mod db;
pub mod export;
pub mod folder;
pub mod ingest;
pub mod lineage;
pub mod mail;
pub mod manifest;
pub mod migrate;
pub mod migrations;
pub mod policy;
pub mod repository;
pub mod runtime;
pub mod scheduler;
pub mod settings;
pub mod supervisor;
pub mod sync;
pub mod transport;

pub use manifest::{
    diff_manifest, diff_manifest_scoped, format_timestamp, identity_changed, is_precise_mtime,
    is_safe_remote_name, load_all_entries, load_entries, load_sync_state, mark_cached,
    mark_missing, normalize_remote_path, record_entry, record_sync_attempt, same_mtime,
    set_fetch_state, set_sync_next_due, upsert_sync_state, ApplyListingOptions, ApplyListingResult,
    EndpointManifest, FetchState, ManifestDiff, ManifestEntry, ManifestError, ManifestStore,
    PathManifest, RemoteListingEntry, SyncHealth, SyncState, FETCH_STATE_CACHED,
    FETCH_STATE_PENDING,
};
