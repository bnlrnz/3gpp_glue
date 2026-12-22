//! Offline validation for the S7-02 synthetic Phase 7 fixture corpus.
//!
//! All fixtures are fictional (`example.invalid` / `test.invalid`, fake
//! `/srv/glue-fixtures` paths). Tests only read committed fixtures, resolve
//! paths from `CARGO_MANIFEST_DIR`, and use temporary central mail stores; no
//! network, Python, LibreOffice, or real data is required.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use glue_meetings::config::MeetingConfig;
use glue_meetings::mail::ingest::CentralMailIngestor;
use glue_meetings::mail::migration::{
    apply_legacy_migration_to_loaded, derive_legacy_source_name, migrate_legacy_mail_loaded,
    migrate_legacy_mail_raw_json,
};
use glue_meetings::mail::source::{
    scan_eml_tree, scan_mbox, scan_thunderbird, EmlTreeState, MailScanOptions, MailSourceKind,
    MailboxState, ParseStatus, ParsedMailMessage,
};
use glue_meetings::mail::sources::{
    add_source, get_source, list_enabled_sources, list_sources, reload_sources,
    resolve_session_sources, resolve_session_sources_opt, MailSourceError, MailSourceInput,
};
use glue_meetings::mail::store::{CentralMailStore, TaggedOccurrence};
use glue_meetings::policy::find_meeting_tags;
use glue_meetings::supervisor::models::{
    normalize_display_name, normalize_meeting_tags, validate_session_id, validate_slug,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tempfile::tempdir;

const T0: &str = "2026-10-12T08:00:00Z";
const T1: &str = "2026-10-12T09:00:00Z";
const T2: &str = "2026-10-12T10:00:00Z";

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn mail_root() -> PathBuf {
    repo_root().join("fixtures/mail")
}

fn phase7_root() -> PathBuf {
    repo_root().join("fixtures/mirko/phase7")
}

fn read_json(path: &Path) -> Value {
    let bytes = fs::read(path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    serde_json::from_slice(&bytes)
        .unwrap_or_else(|error| panic!("parse JSON {}: {error}", path.display()))
}

fn string_vec(value: &Value, label: &str) -> Vec<String> {
    value
        .as_array()
        .unwrap_or_else(|| panic!("{label} must be an array"))
        .iter()
        .map(|item| {
            item.as_str()
                .unwrap_or_else(|| panic!("{label} items must be strings"))
                .to_owned()
        })
        .collect()
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn mail_kind_from_str(value: &str) -> MailSourceKind {
    value
        .parse()
        .unwrap_or_else(|error| panic!("parse source kind {value:?}: {error}"))
}

fn scan_messages(kind: MailSourceKind, path: &Path) -> Vec<ParsedMailMessage> {
    let options = MailScanOptions::default();
    match kind {
        MailSourceKind::Mbox => {
            let outcome = scan_mbox(path, &MailboxState::default(), &options)
                .unwrap_or_else(|error| panic!("scan mbox {}: {error}", path.display()));
            assert!(
                outcome.errors.is_empty(),
                "mbox errors: {:?}",
                outcome.errors
            );
            assert!(
                outcome.warnings.is_empty(),
                "mbox warnings: {:?}",
                outcome.warnings
            );
            assert_eq!(outcome.skipped_oversize_messages, 0);
            assert_eq!(outcome.deferred_partial_messages, 0);
            outcome.messages
        }
        MailSourceKind::Eml => {
            let outcome = scan_eml_tree(path, &EmlTreeState::default(), &options)
                .unwrap_or_else(|error| panic!("scan eml {}: {error}", path.display()));
            assert!(
                outcome.errors.is_empty(),
                "eml errors: {:?}",
                outcome.errors
            );
            assert!(
                outcome.warnings.is_empty(),
                "eml warnings: {:?}",
                outcome.warnings
            );
            assert_eq!(outcome.skipped_oversize_messages, 0);
            outcome.messages
        }
        MailSourceKind::Thunderbird => {
            let outcome = scan_thunderbird(path, &MailboxState::default(), &options)
                .unwrap_or_else(|error| panic!("scan thunderbird {}: {error}", path.display()));
            assert!(
                outcome.errors.is_empty(),
                "thunderbird errors: {:?}",
                outcome.errors
            );
            assert!(
                outcome.warnings.is_empty(),
                "thunderbird warnings: {:?}",
                outcome.warnings
            );
            assert_eq!(outcome.skipped_oversize_messages, 0);
            assert_eq!(outcome.deferred_partial_messages, 0);
            outcome.messages
        }
    }
}

fn parse_status_str(status: ParseStatus) -> &'static str {
    match status {
        ParseStatus::Ok => "ok",
        ParseStatus::Recovered => "recovered",
    }
}

fn assert_count(source: &Value, key: &str, expected: u64, label: &str) {
    assert_eq!(
        source["counts"][key].as_u64(),
        Some(expected),
        "{label} counts.{key}"
    );
}

#[test]
fn shared_mail_manifest_matches_readers_and_central_ingestion() {
    let manifest = read_json(&mail_root().join("sources.json"));
    assert_eq!(manifest["schema_version"], 1);
    assert_eq!(manifest["fixture_root"], "fixtures/mail");
    let sources = manifest["sources"].as_array().expect("sources array");
    let source_names: Vec<&str> = sources
        .iter()
        .map(|source| source["name"].as_str().expect("source name"))
        .collect();
    assert_eq!(
        source_names,
        vec!["shared-mbox", "shared-eml", "shared-thunderbird"]
    );

    let mut feature_effective_ids: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

    for source in sources {
        let name = source["name"].as_str().expect("source name");
        let kind_str = source["kind"].as_str().expect("source kind");
        let kind = mail_kind_from_str(kind_str);
        assert_eq!(kind.as_str(), kind_str);
        let relative_path = source["path"].as_str().expect("source path");
        let source_path = mail_root().join(relative_path);
        assert!(
            source_path.exists(),
            "source {name} path {} missing",
            source_path.display()
        );
        assert!(
            !Path::new(relative_path).is_absolute(),
            "manifest paths are relative to fixtures/mail"
        );

        let messages = scan_messages(kind, &source_path);
        let details = source["message_details"]
            .as_array()
            .expect("message_details array");
        assert_eq!(
            messages.len() as u64,
            source["message_count"].as_u64().expect("message_count"),
            "{name} message_count"
        );
        assert_eq!(messages.len(), details.len(), "{name} details length");
        assert_eq!(
            source["raw_sha256"].as_array().expect("raw_sha256").len(),
            messages.len(),
            "{name} raw_sha256 length"
        );

        let mut effective_ids = BTreeSet::new();
        let mut candidate_file_keys = Vec::new();
        let mut explicit_ids = Vec::new();
        let mut distinct_raw = BTreeSet::new();

        for (index, (message, detail)) in messages.iter().zip(details.iter()).enumerate() {
            let label = format!("{name}[{index}]");
            assert_eq!(
                detail["index"].as_u64(),
                Some(index as u64),
                "{label} index"
            );
            assert_eq!(
                detail["file_key"].as_str(),
                Some(message.source_file.as_str()),
                "{label} file_key"
            );
            assert_eq!(
                detail["message_key"].as_str(),
                Some(message.source_key.as_str()),
                "{label} message_key"
            );
            assert_eq!(
                detail["raw_sha256"].as_str(),
                Some(message.raw_sha256.as_str()),
                "{label} raw_sha256"
            );
            assert_eq!(
                source["raw_sha256"][index].as_str(),
                Some(message.raw_sha256.as_str()),
                "{label} top-level raw_sha256"
            );
            assert_eq!(
                message.raw_sha256,
                sha256_hex(&message.raw),
                "{label} raw hash"
            );
            assert_eq!(
                detail["raw_size"].as_u64(),
                Some(message.raw.len() as u64),
                "{label} raw_size"
            );
            assert_eq!(
                message.raw_size as usize,
                message.raw.len(),
                "{label} raw_size field"
            );
            assert_eq!(
                detail["message_id"].as_str(),
                message.message_id.as_deref(),
                "{label} message_id"
            );
            assert_eq!(
                detail["effective_message_id"].as_str(),
                Some(message.effective_message_id().as_str()),
                "{label} effective_message_id"
            );
            assert_eq!(
                detail["parse_status"].as_str(),
                Some(parse_status_str(message.status)),
                "{label} parse_status"
            );
            let actual_tags: Vec<Value> = find_meeting_tags(&message.subject)
                .into_iter()
                .enumerate()
                .map(|(ordinal, tag)| {
                    json!({
                        "raw": tag.raw,
                        "canonical": tag.canonical,
                        "ordinal": ordinal,
                        "first": ordinal == 0,
                    })
                })
                .collect();
            assert_eq!(
                detail["tags"],
                Value::Array(actual_tags),
                "{label} tags for subject {:?}",
                message.subject
            );
            assert_eq!(
                detail["attachment_count"].as_u64(),
                Some(message.attachments.len() as u64),
                "{label} attachment_count"
            );

            if message.status == ParseStatus::Recovered {
                assert_eq!(message.message_id, None, "{label} recovered message id");
                assert_eq!(message.date_utc, None, "{label} recovered date_utc");
                assert!(
                    message
                        .parse_errors
                        .iter()
                        .any(|error| error.contains("invalid Date header")),
                    "{label} recovered parse errors: {:?}",
                    message.parse_errors
                );
                assert!(
                    message
                        .parse_errors
                        .iter()
                        .any(|error| error.contains("malformed header line")),
                    "{label} recovered parse errors: {:?}",
                    message.parse_errors
                );
                assert!(
                    message.effective_message_id().starts_with("mirko-"),
                    "{label} deterministic fallback"
                );
            }
            if message.attachments.len() == 1 {
                let attachment = &message.attachments[0];
                assert_eq!(attachment.filename.as_deref(), Some("notes.txt"));
                assert_eq!(attachment.content_type, "text/plain");
                assert_eq!(attachment.disposition.as_deref(), Some("attachment"));
                assert!(attachment.size > 0);
            }

            if let Some(id) = &message.message_id {
                explicit_ids.push(id.clone());
            }
            distinct_raw.insert(message.raw_sha256.clone());
            effective_ids.insert(message.effective_message_id());
            if !candidate_file_keys.contains(&message.source_file) {
                candidate_file_keys.push(message.source_file.clone());
            }
        }

        let expected_candidates = string_vec(
            &source["candidate_files"],
            &format!("{name}.candidate_files"),
        );
        assert_eq!(
            candidate_file_keys, expected_candidates,
            "{name} candidate files in scan order"
        );
        let source_root = if kind == MailSourceKind::Mbox {
            source_path
                .parent()
                .expect("mbox path has a parent directory")
                .to_path_buf()
        } else {
            source_path.clone()
        };
        for candidate in &expected_candidates {
            let candidate_path = source_root.join(candidate);
            assert!(
                candidate_path.is_file(),
                "{name} candidate {candidate:?} missing at {}",
                candidate_path.display()
            );
        }
        let ignored_files = string_vec(&source["ignored_files"], &format!("{name}.ignored_files"));
        for ignored in &ignored_files {
            let ignored_path = source_root.join(ignored);
            assert!(
                ignored_path.is_file(),
                "{name} ignored file {ignored:?} missing at {}",
                ignored_path.display()
            );
            assert!(
                !expected_candidates.contains(ignored),
                "{name} ignored file {ignored:?} must not be a candidate"
            );
            assert!(
                !candidate_file_keys.contains(ignored),
                "{name} ignored file {ignored:?} must not be scanned"
            );
            let bytes = fs::read(&ignored_path).expect("read ignored file");
            assert_ne!(
                &bytes[..bytes.len().min(5)],
                b"From ",
                "{name} ignored file {ignored:?} must not be an mbox"
            );
        }

        let mut id_counts: BTreeMap<String, usize> = BTreeMap::new();
        for id in &explicit_ids {
            *id_counts.entry(id.clone()).or_default() += 1;
        }
        let distinct_explicit: Vec<String> = id_counts.keys().cloned().collect();
        assert_eq!(
            explicit_ids.len() as u64,
            source["explicit_message_id_count"]
                .as_u64()
                .expect("explicit_message_id_count"),
            "{name} explicit Message-ID count"
        );
        assert_eq!(
            (messages.len() - explicit_ids.len()) as u64,
            source["missing_message_id_count"]
                .as_u64()
                .expect("missing_message_id_count"),
            "{name} missing Message-ID count"
        );
        assert_eq!(
            distinct_explicit,
            string_vec(
                &source["distinct_explicit_message_ids"],
                &format!("{name}.distinct_explicit_message_ids")
            ),
            "{name} distinct explicit Message-IDs"
        );
        let duplicate_ids: Vec<String> = id_counts
            .into_iter()
            .filter_map(|(id, count)| (count > 1).then_some(id))
            .collect();
        assert_eq!(
            duplicate_ids,
            string_vec(
                &source["duplicate_message_ids"],
                &format!("{name}.duplicate_message_ids")
            ),
            "{name} duplicate Message-IDs"
        );

        let tag_rows: usize = details
            .iter()
            .map(|detail| detail["tags"].as_array().expect("tags array").len())
            .sum();
        let tagged_messages = details
            .iter()
            .filter(|detail| !detail["tags"].as_array().expect("tags array").is_empty())
            .count();
        let foreign_only = details
            .iter()
            .filter(|detail| {
                let tags = detail["tags"].as_array().expect("tags array");
                !tags.is_empty()
                    && !tags.iter().any(|tag| {
                        matches!(tag["canonical"].as_str(), Some("SA3#900") | Some("SA3#901"))
                    })
            })
            .count();
        let first_foreign_later_accepted = details
            .iter()
            .filter(|detail| {
                let tags = detail["tags"].as_array().expect("tags array");
                tags.len() > 1
                    && !matches!(
                        tags[0]["canonical"].as_str(),
                        Some("SA3#900") | Some("SA3#901")
                    )
                    && tags[1..].iter().any(|tag| {
                        matches!(tag["canonical"].as_str(), Some("SA3#900") | Some("SA3#901"))
                    })
            })
            .count();
        let recovered_messages = details
            .iter()
            .filter(|detail| detail["parse_status"] == "recovered")
            .count();
        let attachment_messages = details
            .iter()
            .filter(|detail| detail["attachment_count"].as_u64().unwrap_or(0) > 0)
            .count();
        let missing_ids = details
            .iter()
            .filter(|detail| detail["message_id"].is_null())
            .count();
        assert_count(source, "messages", messages.len() as u64, name);
        assert_count(source, "distinct_raw", distinct_raw.len() as u64, name);
        assert_count(source, "tag_rows", tag_rows as u64, name);
        assert_count(source, "tagged_messages", tagged_messages as u64, name);
        assert_count(
            source,
            "untagged_messages",
            (details.len() - tagged_messages) as u64,
            name,
        );
        assert_count(source, "foreign_only_messages", foreign_only as u64, name);
        assert_count(
            source,
            "first_foreign_later_accepted_messages",
            first_foreign_later_accepted as u64,
            name,
        );
        assert_count(
            source,
            "recovered_messages",
            recovered_messages as u64,
            name,
        );
        assert_count(
            source,
            "attachment_messages",
            attachment_messages as u64,
            name,
        );
        assert_count(
            source,
            "missing_message_id_messages",
            missing_ids as u64,
            name,
        );

        let features = source["feature_messages"]
            .as_object()
            .expect("feature_messages object");
        assert!(
            !features.is_empty(),
            "{name} feature_messages must not be empty"
        );
        for (key, value) in features {
            let id = value
                .as_str()
                .unwrap_or_else(|| panic!("{name} feature {key} must be a string"));
            assert!(
                effective_ids.contains(id),
                "{name} feature {key} -> {id} not found in scanned messages"
            );
        }
        feature_effective_ids.insert(name.to_owned(), effective_ids);
    }

    // Cross-source duplicate pointers resolve against the scanned manifest.
    let cross = &manifest["cross_source"];
    let raw_duplicates = cross["raw_identical_duplicates"]
        .as_array()
        .expect("raw_identical_duplicates array");
    assert!(!raw_duplicates.is_empty());
    for group in raw_duplicates {
        let sha = group["raw_sha256"].as_str().expect("duplicate raw sha");
        let duplicate_message_id = group["message_id"].as_str().expect("duplicate message id");
        let occurrences = group["occurrences"]
            .as_array()
            .expect("duplicate occurrences array");
        assert_eq!(occurrences.len(), 2, "cross-source duplicate occurrences");
        let mut seen_sources = BTreeSet::new();
        for occurrence in occurrences {
            let source_name = occurrence["source_name"].as_str().expect("source_name");
            let file_key = occurrence["file_key"].as_str().expect("file_key");
            let message_key = occurrence["message_key"].as_str().expect("message_key");
            let source = sources
                .iter()
                .find(|source| source["name"].as_str() == Some(source_name))
                .unwrap_or_else(|| panic!("duplicate occurrence source {source_name}"));
            let detail = source["message_details"]
                .as_array()
                .expect("details")
                .iter()
                .find(|detail| {
                    detail["file_key"].as_str() == Some(file_key)
                        && detail["message_key"].as_str() == Some(message_key)
                })
                .unwrap_or_else(|| panic!("duplicate occurrence {source_name}/{message_key}"));
            assert_eq!(detail["raw_sha256"].as_str(), Some(sha));
            assert_eq!(
                detail["message_id"].as_str(),
                Some(duplicate_message_id),
                "duplicate raw must preserve Message-ID"
            );
            assert!(seen_sources.insert(source_name.to_owned()));
        }
        assert_eq!(
            seen_sources,
            BTreeSet::from(["shared-eml".to_owned(), "shared-mbox".to_owned()])
        );
    }
    let id_duplicates = cross["message_id_duplicate_groups"]
        .as_array()
        .expect("message_id_duplicate_groups array");
    assert!(!id_duplicates.is_empty());
    for group in id_duplicates {
        let message_id = group["message_id"].as_str().expect("duplicate message id");
        let entries = group["messages"].as_array().expect("messages array");
        assert_eq!(entries.len(), 2);
        let mut hashes = BTreeSet::new();
        for entry in entries {
            let source_name = entry["source_name"].as_str().expect("source_name");
            let file_key = entry["file_key"].as_str().expect("file_key");
            let message_key = entry["message_key"].as_str().expect("message_key");
            let raw_sha = entry["raw_sha256"].as_str().expect("raw_sha256");
            let source = sources
                .iter()
                .find(|source| source["name"].as_str() == Some(source_name))
                .expect("duplicate group source");
            let detail = source["message_details"]
                .as_array()
                .expect("details")
                .iter()
                .find(|detail| {
                    detail["file_key"].as_str() == Some(file_key)
                        && detail["message_key"].as_str() == Some(message_key)
                })
                .expect("duplicate group message");
            assert_eq!(detail["message_id"].as_str(), Some(message_id));
            assert_eq!(detail["raw_sha256"].as_str(), Some(raw_sha));
            hashes.insert(raw_sha.to_owned());
        }
        assert_eq!(
            hashes.len(),
            entries.len(),
            "duplicate Message-ID entries must have distinct raw bytes"
        );
    }

    // Replay the shared corpus through S7-15 source CRUD and S7-17 central
    // ingestion into a temporary store.
    let temp = tempdir().expect("tempdir");
    let store =
        CentralMailStore::open(temp.path().join("central-mail")).expect("open central store");
    for source in sources {
        let name = source["name"].as_str().expect("source name");
        let kind = mail_kind_from_str(source["kind"].as_str().expect("source kind"));
        let path = mail_root().join(source["path"].as_str().expect("source path"));
        let added = add_source(
            &store,
            &MailSourceInput::new(name, kind, path.to_string_lossy().into_owned()),
            T0,
        )
        .unwrap_or_else(|error| panic!("add source {name}: {error}"));
        assert_eq!(added.config_revision, 1);
        assert!(added.enabled);
    }
    let listed: Vec<String> = list_sources(&store)
        .expect("list sources")
        .into_iter()
        .map(|source| source.name)
        .collect();
    assert_eq!(
        listed,
        vec![
            "shared-eml".to_owned(),
            "shared-mbox".to_owned(),
            "shared-thunderbird".to_owned()
        ]
    );
    let reload = reload_sources(&store).expect("reload sources");
    assert_eq!(reload.sources.len(), 3);
    assert_eq!(reload.config_revision.len(), 64);

    let ingestor = CentralMailIngestor::new(&store).with_clock(|| T1.to_owned());
    let batch = ingestor.ingest_all_enabled().expect("ingest all enabled");
    assert!(batch.all_succeeded, "errors: {:?}", batch.errors);
    assert_eq!(batch.sources_processed, 3);
    assert_eq!(batch.sources_succeeded, 3);
    assert_eq!(batch.sources_failed, 0);
    assert_eq!(
        batch
            .results
            .iter()
            .map(|result| result.source_name.as_str())
            .collect::<Vec<_>>(),
        string_vec(
            &manifest["central_ingest"]["source_order"],
            "central_ingest.source_order"
        )
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
    );
    for result in &batch.results {
        let expected = &manifest["central_ingest"]["per_source"][&result.source_name];
        assert!(result.success, "{} success", result.source_name);
        assert!(result.cursor_updated, "{} cursor", result.source_name);
        assert_eq!(
            result.error_count, 0,
            "{} errors {:?}",
            result.source_name, result.errors
        );
        assert_eq!(result.warning_count, 0, "{} warnings", result.source_name);
        for (field, actual) in [
            ("examined", result.examined),
            ("new_messages", result.new_messages),
            ("deduplicated_messages", result.deduplicated_messages),
            ("occurrences_added", result.occurrences_added),
            ("tags_indexed", result.tags_indexed),
            ("recovered_messages", result.recovered_messages),
        ] {
            assert_eq!(
                expected[field].as_u64(),
                Some(actual as u64),
                "{} {field}",
                result.source_name
            );
        }
    }
    let totals = &manifest["central_ingest"]["totals"];
    assert_eq!(batch.examined as u64, totals["examined"].as_u64().unwrap());
    assert_eq!(
        batch.new_messages as u64,
        totals["new_messages"].as_u64().unwrap()
    );
    assert_eq!(
        batch.deduplicated_messages as u64,
        totals["deduplicated_messages"].as_u64().unwrap()
    );
    assert_eq!(
        batch.occurrences_added as u64,
        totals["occurrences_added"].as_u64().unwrap()
    );
    assert_eq!(
        batch.tags_indexed as u64,
        totals["tags_indexed"].as_u64().unwrap()
    );
    assert_eq!(
        batch.recovered_messages as u64,
        totals["recovered_messages"].as_u64().unwrap()
    );

    let report = store.storage_report().expect("storage report");
    assert_eq!(
        report.messages,
        totals["central_messages"].as_u64().unwrap()
    );
    assert_eq!(report.tags, totals["central_tags"].as_u64().unwrap());
    assert_eq!(
        report.occurrences,
        totals["central_occurrences"].as_u64().unwrap()
    );
    assert_eq!(report.sources, totals["sources"].as_u64().unwrap());
    assert_eq!(
        report.source_files,
        totals["source_files"].as_u64().unwrap()
    );
    assert_eq!(report.raw_blobs, report.messages);
    assert_eq!(report.body_blobs, report.messages);
    let audit = store.verify_blobs().expect("blob audit");
    assert!(audit.is_healthy());
    assert!(audit.unreferenced.is_empty());

    // Every manifest message exists centrally with matching tags and
    // occurrence keys; all messages including untagged/foreign/recovered are
    // retained.
    let mut expected_occurrences: BTreeMap<String, BTreeSet<(String, String, Option<String>)>> =
        BTreeMap::new();
    for source in sources {
        let source_name = source["name"].as_str().expect("source name");
        for detail in source["message_details"].as_array().expect("details") {
            let sha = detail["raw_sha256"].as_str().expect("raw sha");
            let message = store
                .get_message_by_raw_sha256(sha)
                .expect("get central message")
                .unwrap_or_else(|| panic!("missing central message {sha}"));
            assert_eq!(
                message.message_id.as_deref(),
                detail["message_id"].as_str(),
                "central message id {sha}"
            );
            assert_eq!(
                message.parse_status,
                detail["parse_status"].as_str().expect("parse status"),
                "central parse status {sha}"
            );
            let tags = store.list_tags(sha).expect("list tags");
            let expected_tags = detail["tags"].as_array().expect("tags");
            assert_eq!(tags.len(), expected_tags.len(), "tag count {sha}");
            for (tag, expected_tag) in tags.iter().zip(expected_tags) {
                assert_eq!(tag.tag_raw, expected_tag["raw"].as_str().unwrap());
                assert_eq!(tag.tag_norm, expected_tag["canonical"].as_str().unwrap());
                assert_eq!(
                    tag.ordinal,
                    expected_tag["ordinal"].as_u64().unwrap() as usize
                );
                assert_eq!(tag.is_first, expected_tag["first"].as_bool().unwrap());
            }
            expected_occurrences
                .entry(sha.to_owned())
                .or_default()
                .insert((
                    source_name.to_owned(),
                    detail["file_key"].as_str().expect("file_key").to_owned(),
                    detail["message_key"].as_str().map(str::to_owned),
                ));
        }
    }
    assert_eq!(expected_occurrences.len(), report.messages as usize);
    for (sha, expected) in &expected_occurrences {
        let actual: BTreeSet<(String, String, Option<String>)> = store
            .list_occurrences_for_message(sha)
            .expect("list occurrences")
            .into_iter()
            .map(|occurrence| {
                (
                    occurrence.source_name,
                    occurrence.file_key,
                    occurrence.message_key,
                )
            })
            .collect();
        assert_eq!(&actual, expected, "occurrences for raw {sha}");
    }

    // Cross-source raw duplicate: one central message, two source occurrences.
    let duplicate_group = &raw_duplicates[0];
    let duplicate_sha = duplicate_group["raw_sha256"].as_str().unwrap();
    let duplicate_occurrences = store
        .list_occurrences_for_message(duplicate_sha)
        .expect("duplicate occurrences");
    assert_eq!(duplicate_occurrences.len(), 2);
    let duplicate_pairs: BTreeSet<(String, String)> = duplicate_occurrences
        .iter()
        .map(|occurrence| (occurrence.source_name.clone(), occurrence.file_key.clone()))
        .collect();
    assert_eq!(
        duplicate_pairs,
        BTreeSet::from([
            ("shared-eml".to_owned(), "nested/duplicate.eml".to_owned()),
            ("shared-mbox".to_owned(), "shared.mbox".to_owned()),
        ])
    );

    // Duplicate Message-ID with distinct raw bytes remains two central messages.
    for group in id_duplicates {
        let message_id = group["message_id"].as_str().unwrap();
        for entry in group["messages"].as_array().unwrap() {
            let sha = entry["raw_sha256"].as_str().unwrap();
            let message = store
                .get_message_by_raw_sha256(sha)
                .expect("get duplicate id message")
                .expect("duplicate id message row");
            assert_eq!(message.message_id.as_deref(), Some(message_id));
        }
    }

    // Explicit retention checks for untagged, foreign-only and recovered rows.
    let mbox_source = &sources[0];
    let untagged_id = mbox_source["feature_messages"]["untagged"]
        .as_str()
        .unwrap();
    let untagged = store
        .get_message_by_message_id(untagged_id)
        .expect("get untagged")
        .expect("untagged message retained");
    assert!(store
        .list_tags(&untagged.raw_sha256)
        .expect("untagged tags")
        .is_empty());
    let foreign_id = mbox_source["feature_messages"]["foreign_only"]
        .as_str()
        .unwrap();
    let foreign = store
        .get_message_by_message_id(foreign_id)
        .expect("get foreign")
        .expect("foreign message retained");
    let foreign_tags = store.list_tags(&foreign.raw_sha256).expect("foreign tags");
    assert_eq!(foreign_tags.len(), 1);
    assert_eq!(foreign_tags[0].tag_norm, "SA3#902");
    let recovered_id = mbox_source["feature_messages"]["recovered_missing_message_id"]
        .as_str()
        .unwrap();
    let recovered_detail = mbox_source["message_details"]
        .as_array()
        .unwrap()
        .iter()
        .find(|detail| detail["effective_message_id"] == recovered_id)
        .expect("recovered detail");
    let recovered_sha = recovered_detail["raw_sha256"].as_str().unwrap();
    let recovered = store
        .get_message_by_raw_sha256(recovered_sha)
        .expect("get recovered")
        .expect("recovered message retained");
    assert_eq!(recovered.parse_status, "recovered");
    assert_eq!(recovered.message_id, None);
    assert_eq!(recovered.date_utc, None);
    let recovered_raw = store
        .blobs()
        .read(recovered_sha)
        .expect("read recovered raw blob");
    assert_eq!(sha256_hex(&recovered_raw), recovered_sha);
    assert!(!recovered_raw.is_empty());
    assert!(feature_effective_ids.contains_key("shared-mbox"));

    // Durable per-source cursors and source health were committed with the scan.
    for source in sources {
        let name = source["name"].as_str().unwrap();
        let expected_files = string_vec(
            &source["candidate_files"],
            &format!("{name}.candidate_files"),
        );
        let cursor_rows = store.list_source_files(name).expect("list cursor rows");
        let actual_files: Vec<String> =
            cursor_rows.iter().map(|row| row.file_key.clone()).collect();
        assert_eq!(actual_files, expected_files, "{name} cursor file keys");
        for row in &cursor_rows {
            assert_eq!(row.status, "ok", "{name} {} cursor status", row.file_key);
            assert_eq!(row.error, None, "{name} {} cursor error", row.file_key);
            assert_eq!(
                row.updated_at, T1,
                "{name} {} cursor timestamp",
                row.file_key
            );
            if source["kind"] == "eml" {
                assert_eq!(row.last_complete_offset, 0);
            } else {
                assert!(row.last_complete_offset > 0);
            }
        }
        let health = get_source(&store, name)
            .expect("get source")
            .expect("source row");
        assert_eq!(health.last_scan_at.as_deref(), Some(T1));
        assert_eq!(health.last_success_at.as_deref(), Some(T1));
        assert_eq!(health.last_error, None);
        assert_eq!(health.config_revision, 1);
    }

    // Unchanged incremental rescan reads nothing, keeps central rows and
    // refreshes cursor/source health timestamps.
    let second = CentralMailIngestor::new(&store)
        .with_clock(|| T2.to_owned())
        .ingest_all_enabled()
        .expect("unchanged rescan");
    assert!(second.all_succeeded);
    assert_eq!(second.new_messages, 0);
    assert_eq!(second.deduplicated_messages, 0);
    assert_eq!(second.occurrences_added, 0);
    assert_eq!(second.tags_indexed, 0);
    for result in &second.results {
        let source = sources
            .iter()
            .find(|source| source["name"].as_str() == Some(result.source_name.as_str()))
            .expect("second scan source");
        assert_eq!(
            result.examined, 0,
            "{} unchanged examined",
            result.source_name
        );
        assert_eq!(
            result.unchanged_files,
            source["candidate_files"].as_array().unwrap().len(),
            "{} unchanged files",
            result.source_name
        );
        assert!(result.cursor_updated);
    }
    let after = store.storage_report().expect("storage report after rescan");
    assert_eq!(after.messages, report.messages);
    assert_eq!(after.tags, report.tags);
    assert_eq!(after.occurrences, report.occurrences);
    for source in sources {
        let name = source["name"].as_str().unwrap();
        for row in store.list_source_files(name).expect("cursor rows") {
            assert_eq!(row.updated_at, T2);
        }
        let health = get_source(&store, name)
            .expect("get source")
            .expect("source row");
        assert_eq!(health.last_success_at.as_deref(), Some(T2));
    }
}

#[test]
fn legacy_mail_configs_match_migration_metadata() {
    let root = phase7_root();
    let meta = read_json(&root.join("metadata/migration_cases.json"));
    assert_eq!(meta["schema_version"], 1);
    let now = meta["now"].as_str().expect("migration now timestamp");
    assert!(now.ends_with('Z'));
    let cases = meta["cases"].as_array().expect("migration cases");
    assert_eq!(cases.len(), 7);

    for case in cases {
        let name = case["name"].as_str().expect("case name");
        let config_path = root.join(case["config"].as_str().expect("case config"));
        let raw = read_json(&config_path);
        let loaded = MeetingConfig::from_json_value(&raw)
            .unwrap_or_else(|error| panic!("{name} config must parse: {error}"));
        assert_eq!(loaded.config.schema_version, 1, "{name}");
        assert!(
            loaded.config.source.password.is_none(),
            "{name} no literal password"
        );
        assert!(
            loaded.config.source.password_env.is_none(),
            "{name} no password env reference"
        );
        for needle in string_vec(
            &case["expected_config_warnings_contains"],
            &format!("{name}.expected_config_warnings_contains"),
        ) {
            assert!(
                loaded
                    .warnings
                    .iter()
                    .any(|warning| warning.contains(&needle)),
                "{name} config warnings missing {needle:?}: {:?}",
                loaded.warnings
            );
        }

        let session_key = case["session_key"].as_str().expect("session_key");
        let expected = &case["expected"];
        let temp = tempdir().expect("tempdir");

        let store = CentralMailStore::open(temp.path().join("loaded-store")).expect("open store");
        let outcome = migrate_legacy_mail_loaded(&store, &loaded, session_key, None, now)
            .unwrap_or_else(|error| panic!("{name} loaded migration: {error}"));
        assert_eq!(
            outcome.legacy_present,
            expected["legacy_present"].as_bool().unwrap(),
            "{name} legacy_present"
        );
        assert_eq!(
            outcome.reused,
            expected["reused"].as_bool().unwrap(),
            "{name} reused"
        );
        let expected_sources = expected["sources"].as_array().expect("expected sources");
        assert_eq!(
            outcome.sources.len(),
            expected_sources.len(),
            "{name} sources"
        );
        for (actual, expected_source) in outcome.sources.iter().zip(expected_sources) {
            let expected_name = expected_source["name"].as_str().expect("source name");
            assert_eq!(actual.name, expected_name, "{name} source name");
            assert_eq!(
                actual.kind.as_str(),
                expected_source["kind"].as_str().expect("source kind"),
                "{name} source kind"
            );
            assert_eq!(
                actual.path,
                expected_source["path"].as_str().expect("source path"),
                "{name} source path"
            );
            assert_eq!(
                actual.name,
                derive_legacy_source_name(session_key, actual.kind, &actual.path),
                "{name} deterministic source name"
            );
        }
        let expected_warnings = string_vec(&expected["warnings"], &format!("{name}.warnings"));
        assert_eq!(
            outcome.warnings, expected_warnings,
            "{name} migration warnings"
        );

        let stored_sources = list_sources(&store).expect("list migrated sources");
        assert_eq!(
            stored_sources.len(),
            expected_sources.len(),
            "{name} store sources"
        );
        for expected_source in expected_sources {
            let source_name = expected_source["name"].as_str().unwrap();
            let stored = get_source(&store, source_name)
                .expect("get source")
                .unwrap_or_else(|| panic!("{name} missing stored source {source_name}"));
            assert_eq!(
                stored.kind.as_str(),
                expected_source["kind"].as_str().unwrap()
            );
            assert_eq!(stored.path, expected_source["path"].as_str().unwrap());
            assert!(stored.enabled);
            assert_eq!(stored.created_at, now);
            assert_eq!(stored.updated_at, now);
            assert_eq!(stored.config_revision, 1);
        }

        // The raw JSON helper must produce the same outcome as the typed config.
        let raw_store =
            CentralMailStore::open(temp.path().join("raw-store")).expect("open raw store");
        let raw_outcome = migrate_legacy_mail_raw_json(&raw_store, &raw, session_key, None, now)
            .unwrap_or_else(|error| panic!("{name} raw migration: {error}"));
        assert_eq!(raw_outcome, outcome, "{name} raw/loaded migration parity");
        assert_eq!(
            list_sources(&raw_store).expect("raw store sources").len(),
            expected_sources.len()
        );

        // Applying the outcome updates mail_sources while preserving unknown
        // keys and unrelated raw fields.
        let updated = apply_legacy_migration_to_loaded(&loaded, &outcome)
            .unwrap_or_else(|error| panic!("{name} apply migration: {error}"));
        let expected_selection = string_vec(
            &case["expected_mail_sources_after_apply"],
            &format!("{name}.expected_mail_sources_after_apply"),
        );
        assert_eq!(
            updated.config.mail_sources, expected_selection,
            "{name} mail_sources after apply"
        );
        if !expected_selection.is_empty() {
            assert_eq!(
                updated.raw_value["mail_sources"],
                json!(expected_selection),
                "{name} raw mail_sources after apply"
            );
        }
        let reparsed = MeetingConfig::from_json_value(&updated.raw_value)
            .unwrap_or_else(|error| panic!("{name} updated config must reparse: {error}"));
        assert_eq!(reparsed.config.mail_sources, expected_selection);
        if let Some(preserved) = case.get("preserve_unknown_keys") {
            for entry in preserved.as_array().expect("preserve_unknown_keys array") {
                let pointer = entry["pointer"].as_str().expect("pointer");
                let actual = updated
                    .raw_value
                    .pointer(pointer)
                    .unwrap_or_else(|| panic!("{name} missing preserved pointer {pointer}"));
                assert_eq!(
                    actual, &entry["value"],
                    "{name} preserved unknown key {pointer}"
                );
            }
        }

        // Repeating the migration is idempotent and never duplicates sources.
        let repeat = migrate_legacy_mail_loaded(&store, &loaded, session_key, None, now)
            .unwrap_or_else(|error| panic!("{name} repeat migration: {error}"));
        assert_eq!(
            repeat.reused,
            case["repeat_reused"].as_bool().expect("repeat_reused"),
            "{name} repeat reused"
        );
        assert_eq!(
            repeat.source_names(),
            outcome.source_names(),
            "{name} repeat names"
        );
        assert_eq!(repeat.warnings, outcome.warnings, "{name} repeat warnings");
        assert_eq!(
            list_sources(&store)
                .expect("list sources after repeat")
                .len(),
            expected_sources.len(),
            "{name} repeat must not duplicate sources"
        );
        if case["repeat_reused"].as_bool().unwrap() {
            assert!(repeat.legacy_present);
        } else {
            assert!(!repeat.legacy_present);
            assert!(repeat.sources.is_empty());
        }
    }

    let reuse_cases = meta["reuse_cases"].as_array().expect("reuse_cases array");
    assert!(!reuse_cases.is_empty());
    for reuse in reuse_cases {
        let name = reuse["name"].as_str().expect("reuse case name");
        let base_case = cases
            .iter()
            .find(|case| case["name"] == reuse["base_case"])
            .unwrap_or_else(|| panic!("{name} missing base case"));
        let temp = tempdir().expect("tempdir");
        let store = CentralMailStore::open(temp.path().join("reuse-store")).expect("open store");

        let base_raw = read_json(&root.join(base_case["config"].as_str().unwrap()));
        let base_loaded = MeetingConfig::from_json_value(&base_raw).expect("base config");
        let base = migrate_legacy_mail_loaded(
            &store,
            &base_loaded,
            base_case["session_key"].as_str().unwrap(),
            None,
            now,
        )
        .expect("base migration");
        assert_eq!(base.sources.len(), 1, "{name} base source");

        let next_raw = read_json(&root.join(reuse["next_config"].as_str().unwrap()));
        let next_loaded = MeetingConfig::from_json_value(&next_raw).expect("next config");
        let next = migrate_legacy_mail_loaded(
            &store,
            &next_loaded,
            reuse["next_session_key"].as_str().unwrap(),
            None,
            now,
        )
        .expect("reuse migration");
        assert!(next.legacy_present, "{name}");
        assert!(next.reused, "{name} reused");
        assert_eq!(next.sources.len(), 1, "{name} reused source count");
        assert_eq!(
            next.sources[0].name,
            reuse["expected_source_name"].as_str().unwrap(),
            "{name} reused name"
        );
        assert_eq!(next.sources[0].name, base.sources[0].name);
        assert_eq!(
            next.sources[0].kind.as_str(),
            reuse["expected_kind"].as_str().unwrap()
        );
        assert_eq!(
            next.sources[0].path,
            reuse["expected_path"].as_str().unwrap()
        );
        assert_eq!(
            next.warnings,
            string_vec(
                &reuse["expected_warnings"],
                &format!("{name}.expected_warnings")
            )
        );
        assert_eq!(
            list_sources(&store).expect("reuse store sources").len(),
            reuse["expected_source_count_after"].as_u64().unwrap() as usize
        );
        let stored = get_source(&store, &next.sources[0].name)
            .expect("get reused source")
            .expect("reused row");
        assert_eq!(stored.created_at, now);
        assert_eq!(stored.config_revision, 1);
    }
}

#[test]
fn session_metadata_selection_and_tag_matching_fixtures_validate() {
    let root = phase7_root();

    let sessions_meta = read_json(&root.join("metadata/sessions.json"));
    assert_eq!(sessions_meta["schema_version"], 1);
    let sessions = sessions_meta["sessions"]
        .as_array()
        .expect("sessions array");
    assert_eq!(sessions.len(), 2);
    for session in sessions {
        let id = session["id"].as_str().expect("session id");
        let slug = session["slug"].as_str().expect("session slug");
        let display_name = session["display_name"].as_str().expect("display_name");
        let tags = string_vec(&session["meeting_tags"], &format!("{id}.meeting_tags"));
        let share_path = session["share_path"].as_str().expect("share_path");
        let config_fixture = session["config_fixture"].as_str().expect("config_fixture");
        validate_session_id(id).unwrap_or_else(|error| panic!("{id} invalid id: {error}"));
        validate_slug(slug).unwrap_or_else(|error| panic!("{id} invalid slug: {error}"));
        assert_eq!(
            normalize_display_name(Some(display_name)).expect("display name"),
            Some(display_name.to_owned())
        );
        assert_eq!(
            normalize_meeting_tags(&tags).expect("meeting tags"),
            tags,
            "{id} normalized tags"
        );
        assert_eq!(share_path, format!("/{slug}/"), "{id} share_path");
        assert!(
            display_name.contains(&tags[0]),
            "{id} display_name includes meeting tag"
        );
        let config_value = read_json(&root.join(config_fixture));
        let loaded = MeetingConfig::from_json_value(&config_value)
            .unwrap_or_else(|error| panic!("{id} config fixture {config_fixture}: {error}"));
        let expected_selection = string_vec(
            &session["expected_mail_sources_selection"],
            &format!("{id}.expected_mail_sources_selection"),
        );
        assert_eq!(
            loaded.config.mail_sources, expected_selection,
            "{id} config mail_sources matches session metadata"
        );
    }

    let selection_cases_doc = read_json(&root.join("metadata/mail_selection_cases.json"));
    assert_eq!(selection_cases_doc["schema_version"], 1);
    assert_eq!(selection_cases_doc["fixture_root"], "fixtures/mail");
    let catalog = selection_cases_doc["source_catalog"]
        .as_array()
        .expect("source_catalog");
    let temp = tempdir().expect("tempdir");
    let store = CentralMailStore::open(temp.path().join("selection-store")).expect("open store");
    // Insert in reverse order so listing/resolution ordering is exercised.
    for entry in catalog.iter().rev() {
        let name = entry["name"].as_str().expect("catalog name");
        let kind = mail_kind_from_str(entry["kind"].as_str().expect("catalog kind"));
        let fixture_path = mail_root().join(entry["fixture_path"].as_str().expect("fixture_path"));
        let enabled = entry["enabled"].as_bool().expect("catalog enabled");
        let input = MailSourceInput::new(name, kind, fixture_path.to_string_lossy().into_owned())
            .with_enabled(enabled);
        add_source(&store, &input, T0)
            .unwrap_or_else(|error| panic!("add catalog source {name}: {error}"));
    }
    let all_names: Vec<String> = list_sources(&store)
        .expect("list catalog sources")
        .into_iter()
        .map(|source| source.name)
        .collect();
    assert_eq!(
        all_names,
        vec![
            "shared-eml".to_owned(),
            "shared-mbox".to_owned(),
            "shared-thunderbird".to_owned()
        ]
    );
    let enabled_names: Vec<String> = list_enabled_sources(&store)
        .expect("list enabled sources")
        .into_iter()
        .map(|source| source.name)
        .collect();
    assert_eq!(
        enabled_names,
        vec!["shared-eml".to_owned(), "shared-mbox".to_owned()]
    );

    for case in selection_cases_doc["selection_cases"]
        .as_array()
        .expect("selection_cases array")
    {
        let case_name = case["name"].as_str().expect("selection case name");
        let selection_value = &case["selection"];
        let selection = if selection_value.is_null() {
            None
        } else {
            Some(string_vec(
                selection_value,
                &format!("{case_name}.selection"),
            ))
        };
        if let Some(expected_value) = case.get("expected").filter(|value| !value.is_null()) {
            let expected = string_vec(expected_value, &format!("{case_name}.expected"));
            let resolved = match &selection {
                Some(names) => resolve_session_sources(&store, names),
                None => resolve_session_sources_opt(&store, None),
            }
            .unwrap_or_else(|error| panic!("{case_name} resolve failed: {error}"));
            let actual: Vec<String> = resolved.into_iter().map(|source| source.name).collect();
            assert_eq!(actual, expected, "{case_name}");
        } else {
            let expected_error = case["expected_error"]
                .as_str()
                .expect("selection case expected_error");
            let names = selection.expect("error case has a selection");
            let error = resolve_session_sources(&store, &names)
                .expect_err(&format!("{case_name} must fail"));
            match expected_error {
                "disabled" => assert!(
                    matches!(error, MailSourceError::Disabled { .. }),
                    "{case_name}: {error:?}"
                ),
                "unknown" => assert!(
                    matches!(error, MailSourceError::UnknownSource { .. }),
                    "{case_name}: {error:?}"
                ),
                "duplicate_selection" => assert!(
                    matches!(error, MailSourceError::DuplicateSelection { .. }),
                    "{case_name}: {error:?}"
                ),
                "validation" => assert!(
                    matches!(error, MailSourceError::Validation { field: "name", .. }),
                    "{case_name}: {error:?}"
                ),
                other => panic!("{case_name} unknown expected_error {other:?}"),
            }
        }
    }

    for case in selection_cases_doc["config_selection_cases"]
        .as_array()
        .expect("config_selection_cases array")
    {
        let case_name = case["name"].as_str().expect("config selection case");
        let config_path = root.join(case["config"].as_str().expect("config path"));
        let text = fs::read_to_string(&config_path).expect("read config selection fixture");
        let loaded = MeetingConfig::from_json_str(&text)
            .unwrap_or_else(|error| panic!("{case_name} parse config: {error}"));
        let expected = string_vec(&case["expected"], &format!("{case_name}.expected"));
        let resolved = resolve_session_sources(&store, &loaded.config.mail_sources)
            .unwrap_or_else(|error| panic!("{case_name} resolve: {error}"));
        let actual: Vec<String> = resolved.into_iter().map(|source| source.name).collect();
        assert_eq!(actual, expected, "{case_name}");
        let all_enabled =
            resolve_session_sources(&store, &[]).expect("empty selection resolves all enabled");
        assert_eq!(
            all_enabled
                .iter()
                .map(|source| source.name.as_str())
                .collect::<Vec<_>>(),
            vec!["shared-eml", "shared-mbox"],
            "{case_name} empty selection means all enabled"
        );
    }

    // Populate the temporary central store with all three shared sources for
    // tag matching, including the disabled Thunderbird source explicitly.
    let all_sources = list_sources(&store).expect("all sources for ingest");
    assert_eq!(all_sources.len(), 3);
    let batch = CentralMailIngestor::new(&store)
        .with_clock(|| T1.to_owned())
        .ingest_sources(&all_sources);
    assert!(batch.all_succeeded, "errors: {:?}", batch.errors);
    assert_eq!(batch.new_messages, 20);
    assert_eq!(batch.deduplicated_messages, 1);
    assert_eq!(batch.occurrences_added, 21);
    assert_eq!(batch.tags_indexed, 24);
    assert_eq!(batch.recovered_messages, 1);

    for case in selection_cases_doc["tag_match_cases"]
        .as_array()
        .expect("tag_match_cases array")
    {
        let case_name = case["name"].as_str().expect("tag case name");
        let accepted_tags = string_vec(
            &case["accepted_tags"],
            &format!("{case_name}.accepted_tags"),
        );
        let mode = case["mode"].as_str().expect("tag case mode");
        let mut by_occurrence: BTreeMap<i64, TaggedOccurrence> = BTreeMap::new();
        for tag in &accepted_tags {
            let rows = match mode {
                "first_detected" => store.list_messages_by_first_tag_after_occurrence(tag, 0, 1000),
                "any_detected" => store.list_messages_by_tag_after_occurrence(tag, 0, 1000),
                other => panic!("{case_name} unsupported mode {other:?}"),
            }
            .unwrap_or_else(|error| panic!("{case_name} query tag {tag}: {error}"));
            for row in rows {
                by_occurrence.entry(row.occurrence.seq).or_insert(row);
            }
        }
        for row in by_occurrence.values() {
            let tags = store
                .list_tags(&row.message.raw_sha256)
                .expect("tags for matched occurrence");
            if mode == "first_detected" {
                assert!(
                    tags.iter()
                        .any(|tag| { accepted_tags.contains(&tag.tag_norm) && tag.is_first }),
                    "{case_name} occurrence {} must match an accepted first tag",
                    row.occurrence.seq
                );
            } else {
                assert!(
                    tags.iter().any(|tag| accepted_tags.contains(&tag.tag_norm)),
                    "{case_name} occurrence {} must match any accepted tag",
                    row.occurrence.seq
                );
            }
        }
        let expected_total = case["expected_total_occurrences"]
            .as_u64()
            .expect("expected_total_occurrences") as usize;
        assert_eq!(
            by_occurrence.len(),
            expected_total,
            "{case_name} total occurrences"
        );
        let mut actual_by_source: BTreeMap<String, usize> = BTreeMap::new();
        for row in by_occurrence.values() {
            *actual_by_source
                .entry(row.occurrence.source_name.clone())
                .or_default() += 1;
        }
        let expected_by_source = case["expected_by_source"]
            .as_object()
            .expect("expected_by_source object");
        assert_eq!(
            actual_by_source.len(),
            expected_by_source.len(),
            "{case_name} source count"
        );
        for (source_name, expected_count) in expected_by_source {
            assert_eq!(
                actual_by_source.get(source_name).copied().unwrap_or(0) as u64,
                expected_count.as_u64().expect("expected source count"),
                "{case_name} source {source_name} occurrences"
            );
        }
        let matched_ids: BTreeSet<&str> = by_occurrence
            .values()
            .filter_map(|row| row.message.message_id.as_deref())
            .collect();
        if let Some(included) = case.get("included_message_ids") {
            for id in string_vec(included, &format!("{case_name}.included_message_ids")) {
                assert!(
                    matched_ids.contains(id.as_str()),
                    "{case_name} must include message id {id}"
                );
            }
        }
        if let Some(excluded) = case.get("excluded_message_ids") {
            for id in string_vec(excluded, &format!("{case_name}.excluded_message_ids")) {
                assert!(
                    !matched_ids.contains(id.as_str()),
                    "{case_name} must exclude message id {id}"
                );
            }
        }
    }
}

fn walk_files(root: &Path, found: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            walk_files(&path, found);
        } else if path.is_file() {
            found.push(path);
        }
    }
}

fn assert_no_secret_keys(value: &Value, path: &str) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                let lower = key.to_ascii_lowercase();
                assert!(
                    !matches!(
                        lower.as_str(),
                        "password"
                            | "password_env"
                            | "token"
                            | "secret"
                            | "secrets"
                            | "credential_hash"
                            | "credentials"
                    ),
                    "fixture JSON {path}/{key} must not contain secret keys"
                );
                assert_no_secret_keys(child, &format!("{path}/{key}"));
            }
        }
        Value::Array(items) => {
            for (index, child) in items.iter().enumerate() {
                assert_no_secret_keys(child, &format!("{path}/{index}"));
            }
        }
        _ => {}
    }
}

#[test]
fn phase7_fixture_text_is_utf8_lf_and_free_of_private_markers() {
    let forbidden = [
        "/home/",
        "Workspace/mirko",
        "meetings/SA3-130",
        "agenda_2026-10-16.htm",
        "10.10.10.10",
        "alice@example.org",
        "BEGIN PRIVATE KEY",
    ];
    let mut files = Vec::new();
    walk_files(&mail_root(), &mut files);
    walk_files(&phase7_root(), &mut files);
    assert!(!files.is_empty());
    let mut saw_mail_readme = false;
    let mut saw_phase7_readme = false;
    for path in &files {
        let bytes =
            fs::read(path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
        let text = String::from_utf8(bytes)
            .unwrap_or_else(|error| panic!("fixture {} must be UTF-8: {error}", path.display()));
        assert!(
            !text.contains('\r'),
            "fixture {} must use LF line endings",
            path.display()
        );
        for marker in forbidden {
            assert!(
                !text.contains(marker),
                "fixture {} contains forbidden marker {marker:?}",
                path.display()
            );
        }
        if path.extension().and_then(|value| value.to_str()) == Some("json") {
            let value: Value = serde_json::from_str(&text)
                .unwrap_or_else(|error| panic!("invalid JSON {}: {error}", path.display()));
            assert_no_secret_keys(&value, &path.display().to_string());
        }
        if path.ends_with("fixtures/mail/README.md") {
            saw_mail_readme = true;
            for needle in [
                "synthetic",
                "fictional",
                "example.invalid",
                "S7-16",
                "S7-17",
                "S7-18",
                "S7-21",
                "S7-28",
                "S7-29",
                "S7-30",
                "sources.json",
            ] {
                assert!(
                    text.contains(needle),
                    "fixtures/mail/README.md missing {needle:?}"
                );
            }
        }
        if path.ends_with("fixtures/mirko/phase7/README.md") {
            saw_phase7_readme = true;
            for needle in [
                "synthetic",
                "fictional",
                "migration_cases.json",
                "mail_selection_cases.json",
                "sessions.json",
                "S7-15",
                "S7-21",
                "S7-27",
                "S7-28",
                "S7-29",
                "phase7_fixtures",
            ] {
                assert!(
                    text.contains(needle),
                    "fixtures/mirko/phase7/README.md missing {needle:?}"
                );
            }
        }
    }
    assert!(saw_mail_readme, "fixtures/mail/README.md missing");
    assert!(saw_phase7_readme, "fixtures/mirko/phase7/README.md missing");
}
