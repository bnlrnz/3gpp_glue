use chrono::{DateTime, Utc};
use glue_meetings::db::{open_mirko_db, MirkoDb};
use glue_meetings::manifest::{
    diff_manifest, diff_manifest_scoped, format_timestamp, identity_changed, is_precise_mtime,
    load_entries, load_sync_state, mark_cached, mark_missing, normalize_remote_path, record_entry,
    record_sync_attempt, same_mtime, set_fetch_state, set_sync_next_due, upsert_sync_state,
    ApplyListingOptions, FetchState, ManifestEntry, ManifestError, ManifestStore,
    RemoteListingEntry, SyncHealth, SyncState,
};
use rusqlite::params;
use tempfile::{tempdir, TempDir};

fn utc(value: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(value)
        .expect("valid RFC3339 timestamp")
        .with_timezone(&Utc)
}

fn entry(
    name: &str,
    size: Option<i64>,
    mtime: Option<&str>,
    blob_hash: Option<&str>,
    missing_since: Option<&str>,
    fetch_state: FetchState,
) -> ManifestEntry {
    ManifestEntry {
        endpoint_id: "ftp://example".to_owned(),
        path: "Inbox/Drafts".to_owned(),
        name: name.to_owned(),
        size,
        mtime: mtime.map(str::to_owned),
        last_blob_hash: blob_hash.map(str::to_owned),
        first_seen_at: Some("2026-10-16T13:00:00".to_owned()),
        last_seen_at: Some("2026-10-16T14:00:00".to_owned()),
        missing_since: missing_since.map(str::to_owned),
        fetch_state,
    }
}

fn cached(name: &str, size: Option<i64>, mtime: Option<&str>) -> ManifestEntry {
    entry(
        name,
        size,
        mtime,
        Some(&"a".repeat(64)),
        None,
        FetchState::Cached,
    )
}

fn remote(name: &str, size: Option<i64>, mtime: Option<&str>) -> RemoteListingEntry {
    RemoteListingEntry::new(name, size, mtime.map(str::to_owned))
}

fn names(entries: &[RemoteListingEntry]) -> Vec<&str> {
    entries.iter().map(|entry| entry.name.as_str()).collect()
}

fn manifest_names(entries: &[ManifestEntry]) -> Vec<&str> {
    entries.iter().map(|entry| entry.name.as_str()).collect()
}

struct TestDb {
    _dir: TempDir,
    db: MirkoDb,
}

fn setup_db() -> TestDb {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("mirko.sqlite");
    let db = open_mirko_db(&path).expect("open migrated Mirko database");
    TestDb { _dir: dir, db }
}

#[test]
fn diff_classifies_new_changed_unchanged_missing_in_sorted_order() {
    let existing = vec![
        cached("same.docx", Some(10), Some("2026-10-16T14:00:00")),
        cached("size.docx", Some(10), Some("2026-10-16T14:00:00")),
        cached("mtime.docx", Some(10), Some("2026-10-16T14:00:00")),
        cached("gone.docx", Some(10), Some("2026-10-16T14:00:00")),
    ];
    // Deliberately unsorted listing order: classifications must still be
    // deterministically sorted by name.
    let listing = vec![
        remote("same.docx", Some(10), Some("2026-10-16T14:00:00")),
        remote("size.docx", Some(11), Some("2026-10-16T14:00:00")),
        remote("mtime.docx", Some(10), Some("2026-10-17T09:00:00")),
        remote("new.docx", Some(10), Some("2026-10-16T14:00:00")),
    ];

    let diff = diff_manifest(&existing, &listing);

    assert_eq!(names(&diff.new), vec!["new.docx"]);
    assert_eq!(names(&diff.changed), vec!["mtime.docx", "size.docx"]);
    assert_eq!(names(&diff.unchanged), vec!["same.docx"]);
    assert_eq!(manifest_names(&diff.missing), vec!["gone.docx"]);
    assert_eq!(
        diff.needs_fetch_names(),
        vec!["new.docx", "mtime.docx", "size.docx"]
    );
    assert!(diff.returned.is_empty());
}

#[test]
fn mdtm_seconds_do_not_churn_minute_precision_listing() {
    let existing = vec![cached("a.docx", Some(10), Some("2026-10-16T14:00:37"))];
    let listing = vec![remote("a.docx", Some(10), Some("2026-10-16T14:00:00"))];

    let diff = diff_manifest(&existing, &listing);

    assert_eq!(names(&diff.unchanged), vec!["a.docx"]);
    assert!(diff.changed.is_empty());
    assert!(diff.needs_fetch().is_empty());
    assert!(same_mtime("2026-10-16T14:00:37", "2026-10-16T14:00:00"));
}

#[test]
fn minute_precision_upgrade_is_unchanged_but_precise_edit_within_minute_changes() {
    let minute_existing = vec![cached("a.docx", Some(10), Some("2026-10-16T14:00:00"))];
    let precise_listing = vec![remote("a.docx", Some(10), Some("2026-10-16T14:00:37"))];
    let upgraded = diff_manifest(&minute_existing, &precise_listing);
    assert_eq!(names(&upgraded.unchanged), vec!["a.docx"]);
    assert!(upgraded.changed.is_empty());

    let precise_existing = vec![cached("a.docx", Some(10), Some("2026-10-16T14:00:37"))];
    let edited_listing = vec![remote("a.docx", Some(10), Some("2026-10-16T14:00:42"))];
    let edited = diff_manifest(&precise_existing, &edited_listing);
    assert_eq!(names(&edited.changed), vec!["a.docx"]);
    assert!(edited.unchanged.is_empty());

    // Seconds 00 are deliberately treated as minute precision by legacy.
    assert!(!is_precise_mtime("2026-10-16T14:00:00"));
    assert!(is_precise_mtime("2026-10-16T14:00:01"));
    assert!(!same_mtime("2026-10-16T14:00:37", "2026-10-16T14:00:42"));
    assert!(!same_mtime("2026-10-16T14:00:37", "2026-10-16T14:01:37"));
}

#[test]
fn size_change_always_changes_identity_even_for_pending() {
    for state in [FetchState::Cached, FetchState::Pending] {
        let existing = vec![entry(
            "a.docx",
            Some(10),
            Some("2026-10-16T14:00:00"),
            Some(&"a".repeat(64)),
            None,
            state,
        )];
        let listing = vec![remote("a.docx", Some(11), Some("2026-10-16T14:00:00"))];
        let diff = diff_manifest(&existing, &listing);
        assert_eq!(names(&diff.changed), vec!["a.docx"]);
    }

    // Optional size: None == None, None != Some.
    let none_size = entry(
        "a.docx",
        None,
        None,
        Some(&"a".repeat(64)),
        None,
        FetchState::Cached,
    );
    assert!(!identity_changed(&none_size, &remote("a.docx", None, None)));
    assert!(identity_changed(
        &none_size,
        &remote("a.docx", Some(0), None)
    ));
}

#[test]
fn missing_or_partial_mtimes_do_not_force_fetch() {
    let cases = [
        (None, None),
        (Some("2026-10-16T14:00:00"), None),
        (None, Some("2026-10-16T14:00:00")),
    ];
    for (existing_mtime, listed_mtime) in cases {
        let existing = vec![cached("a.docx", Some(10), existing_mtime)];
        let listing = vec![remote("a.docx", Some(10), listed_mtime)];
        let diff = diff_manifest(&existing, &listing);
        assert_eq!(
            names(&diff.unchanged),
            vec!["a.docx"],
            "existing={existing_mtime:?} listed={listed_mtime:?}"
        );
        assert!(diff.changed.is_empty());
    }
}

#[test]
fn missing_blob_hash_forces_fetch_unless_entry_is_pending() {
    let cached_missing_hash = vec![entry(
        "a.docx",
        Some(10),
        None,
        None,
        None,
        FetchState::Cached,
    )];
    let pending_missing_hash = vec![entry(
        "a.docx",
        Some(10),
        Some("2026-10-16T14:00:00"),
        None,
        None,
        FetchState::Pending,
    )];
    let listing = vec![remote("a.docx", Some(10), Some("2026-10-16T14:00:00"))];

    let cached_diff = diff_manifest(&cached_missing_hash, &listing);
    assert_eq!(names(&cached_diff.changed), vec!["a.docx"]);

    let pending_diff = diff_manifest(&pending_missing_hash, &listing);
    assert_eq!(names(&pending_diff.unchanged), vec!["a.docx"]);
    assert!(pending_diff.needs_fetch().is_empty());
}

#[test]
fn pending_entries_stay_unchanged_only_when_identity_matches() {
    let base = entry(
        "a.docx",
        Some(10),
        Some("2026-10-16T14:00:37"),
        None,
        None,
        FetchState::Pending,
    );

    let same = diff_manifest(
        std::slice::from_ref(&base),
        &[remote("a.docx", Some(10), Some("2026-10-16T14:00:37"))],
    );
    assert_eq!(names(&same.unchanged), vec!["a.docx"]);
    assert!(same.needs_fetch().is_empty());

    let minute_listing = diff_manifest(
        std::slice::from_ref(&base),
        &[remote("a.docx", Some(10), Some("2026-10-16T14:00:00"))],
    );
    assert_eq!(names(&minute_listing.unchanged), vec!["a.docx"]);

    let size_changed = diff_manifest(
        std::slice::from_ref(&base),
        &[remote("a.docx", Some(12), Some("2026-10-16T14:00:37"))],
    );
    assert_eq!(names(&size_changed.changed), vec!["a.docx"]);

    let time_changed = diff_manifest(
        std::slice::from_ref(&base),
        &[remote("a.docx", Some(10), Some("2026-10-16T14:01:37"))],
    );
    assert_eq!(names(&time_changed.changed), vec!["a.docx"]);

    let precise_edit = diff_manifest(
        std::slice::from_ref(&base),
        &[remote("a.docx", Some(10), Some("2026-10-16T14:00:42"))],
    );
    assert_eq!(names(&precise_edit.changed), vec!["a.docx"]);
}

#[test]
fn returned_entries_are_distinguished_and_cleared_from_missing() {
    let existing = vec![
        entry(
            "a.docx",
            Some(10),
            Some("2026-10-16T14:00:00"),
            Some(&"a".repeat(64)),
            Some("2026-10-17T09:00:00"),
            FetchState::Cached,
        ),
        entry(
            "b.docx",
            Some(10),
            Some("2026-10-16T14:00:00"),
            Some(&"b".repeat(64)),
            Some("2026-10-17T09:00:00"),
            FetchState::Cached,
        ),
        entry(
            "c.docx",
            Some(10),
            Some("2026-10-16T14:00:00"),
            Some(&"c".repeat(64)),
            Some("2026-10-17T09:00:00"),
            FetchState::Pending,
        ),
    ];
    let listing = vec![
        remote("b.docx", Some(11), Some("2026-10-16T14:00:00")),
        remote("a.docx", Some(10), Some("2026-10-16T14:00:00")),
    ];

    let diff = diff_manifest(&existing, &listing);

    assert_eq!(names(&diff.unchanged), vec!["a.docx"]);
    assert_eq!(names(&diff.changed), vec!["b.docx"]);
    assert_eq!(manifest_names(&diff.missing), vec!["c.docx"]);
    assert_eq!(diff.returned_names(), vec!["a.docx", "b.docx"]);
    assert_eq!(
        diff.missing[0].missing_since.as_deref(),
        Some("2026-10-17T09:00:00")
    );
}

#[test]
fn duplicate_listing_names_keep_first_and_empty_listing_marks_all_missing() {
    let listing = vec![
        remote("a.docx", Some(10), Some("2026-10-16T14:00:00")),
        remote("a.docx", Some(20), Some("2026-10-16T14:05:00")),
    ];
    let duplicate_diff = diff_manifest(&[], &listing);
    assert_eq!(names(&duplicate_diff.new), vec!["a.docx"]);
    assert_eq!(duplicate_diff.new[0].size, Some(10));

    let existing = vec![
        cached("b.docx", Some(10), Some("2026-10-16T14:00:00")),
        cached("a.docx", Some(10), Some("2026-10-16T14:00:00")),
    ];
    let empty_diff = diff_manifest(&existing, &[]);
    assert_eq!(
        manifest_names(&empty_diff.missing),
        vec!["a.docx", "b.docx"]
    );
    assert!(empty_diff.new.is_empty());
    assert!(empty_diff.changed.is_empty());
    assert!(empty_diff.unchanged.is_empty());
}

#[test]
fn pure_scoped_diff_isolates_endpoint_and_path() {
    let existing = vec![
        ManifestEntry {
            endpoint_id: "ftp://one".to_owned(),
            path: "Inbox/Drafts".to_owned(),
            ..cached("target.docx", Some(10), Some("2026-10-16T14:00:00"))
        },
        ManifestEntry {
            endpoint_id: "ftp://one".to_owned(),
            path: "Inbox/Drafts".to_owned(),
            ..cached("gone.docx", Some(10), Some("2026-10-16T14:00:00"))
        },
        ManifestEntry {
            endpoint_id: "ftp://two".to_owned(),
            path: "Inbox/Drafts".to_owned(),
            ..cached("other.docx", Some(10), Some("2026-10-16T14:00:00"))
        },
        ManifestEntry {
            endpoint_id: "ftp://one".to_owned(),
            path: "Inbox".to_owned(),
            ..cached("other.docx", Some(10), Some("2026-10-16T14:00:00"))
        },
    ];
    let listing = vec![remote("target.docx", Some(10), Some("2026-10-16T14:00:00"))];

    let first = diff_manifest_scoped("ftp://one", "Inbox/Drafts", &existing, &listing);
    assert_eq!(names(&first.unchanged), vec!["target.docx"]);
    assert_eq!(manifest_names(&first.missing), vec!["gone.docx"]);
    assert!(first.new.is_empty());

    let second = diff_manifest_scoped("ftp://two", "Inbox/Drafts", &existing, &listing);
    assert_eq!(names(&second.new), vec!["target.docx"]);
    assert_eq!(manifest_names(&second.missing), vec!["other.docx"]);
}

#[test]
fn serde_round_trip_and_legacy_fetch_state_spellings() {
    let value = entry(
        "a.docx",
        Some(10),
        Some("2026-10-16T14:00:00"),
        Some("hash"),
        None,
        FetchState::Pending,
    );
    let json = serde_json::to_value(&value).expect("serialize entry");
    assert_eq!(json["fetch_state"], "pending");
    let decoded: ManifestEntry = serde_json::from_value(json).expect("deserialize entry");
    assert_eq!(decoded, value);
    assert_eq!(FetchState::parse("cached"), Some(FetchState::Cached));
    assert_eq!(FetchState::parse("pending"), Some(FetchState::Pending));
    assert_eq!(FetchState::parse("other"), None);

    let listing: RemoteListingEntry =
        serde_json::from_str(r#"{"name":"a.docx"}"#).expect("minimal listing entry");
    assert_eq!(listing, remote("a.docx", None, None));
}

#[test]
fn apply_listing_inserts_rows_with_columns_and_timestamps() {
    let test = setup_db();
    let store = ManifestStore::new(test.db.clone(), "ftp://example");
    let listing = vec![
        remote("b.docx", Some(20), Some("2026-10-16T14:01:00")),
        remote("a.docx", Some(10), Some("2026-10-16T14:00:00")),
    ];
    let observed = utc("2026-10-16T13:00:00.123456Z");

    let result = store
        .apply_listing(
            "Inbox\\Drafts/",
            &listing,
            observed,
            ApplyListingOptions::pending(),
        )
        .expect("apply listing");

    assert_eq!(names(&result.diff.new), vec!["a.docx", "b.docx"]);
    assert_eq!(
        result
            .entries
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        vec!["a.docx", "b.docx"]
    );
    assert_eq!(
        result.entries["a.docx"].first_seen_at.as_deref(),
        Some("2026-10-16T13:00:00.123Z")
    );
    assert_eq!(
        result.entries["a.docx"].last_seen_at.as_deref(),
        Some("2026-10-16T13:00:00.123Z")
    );
    assert_eq!(result.entries["a.docx"].path, "Inbox/Drafts");
    assert_eq!(result.entries["a.docx"].endpoint_id, "ftp://example");
    assert_eq!(result.entries["a.docx"].size, Some(10));
    assert_eq!(
        result.entries["a.docx"].mtime.as_deref(),
        Some("2026-10-16T14:00:00")
    );
    assert_eq!(result.entries["a.docx"].last_blob_hash, None);
    assert_eq!(result.entries["a.docx"].missing_since, None);
    assert_eq!(result.entries["a.docx"].fetch_state, FetchState::Pending);

    let connection = test.db.connect().expect("connect");
    let row = connection
        .query_row(
            "SELECT endpoint_id, path, name, size, mtime, first_seen_at, last_seen_at, \
                 last_blob_hash, missing_since, fetch_state \
                 FROM remote_entry WHERE name = 'a.docx'",
            [],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, Option<String>>(8)?,
                    row.get::<_, String>(9)?,
                ))
            },
        )
        .expect("select inserted row");
    assert_eq!(row.0, "ftp://example");
    assert_eq!(row.1, "Inbox/Drafts");
    assert_eq!(row.2, "a.docx");
    assert_eq!(row.3, Some(10));
    assert_eq!(row.4.as_deref(), Some("2026-10-16T14:00:00"));
    assert_eq!(row.5, "2026-10-16T13:00:00.123Z");
    assert_eq!(row.6, "2026-10-16T13:00:00.123Z");
    assert_eq!(row.7, None);
    assert_eq!(row.8, None);
    assert_eq!(row.9, "pending");
}

#[test]
fn identical_listing_is_unchanged_and_preserves_identity_timestamps_like_legacy() {
    let test = setup_db();
    let store = ManifestStore::new(test.db.clone(), "ftp://example");
    let path = "Inbox/Drafts";
    let t1 = utc("2026-10-16T13:00:00Z");
    let t2 = utc("2026-10-16T13:05:00Z");

    let hash = "a".repeat(64);
    store
        .record(
            path,
            &remote("cached.docx", Some(10), Some("2026-10-16T14:00:00")),
            Some(&hash),
            t1,
            FetchState::Cached,
        )
        .expect("record cached entry");

    let listing = vec![remote("cached.docx", Some(10), Some("2026-10-16T14:00:00"))];
    let result = store
        .apply_listing(path, &listing, t2, ApplyListingOptions::cached())
        .expect("apply identical listing");
    assert_eq!(names(&result.diff.unchanged), vec!["cached.docx"]);
    assert!(result.diff.changed.is_empty());
    assert!(result.diff.new.is_empty());
    let cached = &result.entries["cached.docx"];
    assert_eq!(
        cached.first_seen_at.as_deref(),
        Some("2026-10-16T13:00:00.000Z")
    );
    // Legacy `record` refreshes last_seen_at on every unchanged observation.
    assert_eq!(
        cached.last_seen_at.as_deref(),
        Some("2026-10-16T13:05:00.000Z")
    );
    assert_eq!(cached.last_blob_hash.as_deref(), Some(hash.as_str()));
    assert_eq!(cached.fetch_state, FetchState::Cached);

    // Pending lazy rows remain pending across unchanged listings.
    let pending_listing = vec![remote("lazy.docx", Some(5), Some("2026-10-16T14:02:00"))];
    store
        .apply_listing(path, &pending_listing, t1, ApplyListingOptions::pending())
        .expect("insert pending");
    let result = store
        .apply_listing(path, &pending_listing, t2, ApplyListingOptions::pending())
        .expect("reapply pending");
    assert_eq!(names(&result.diff.unchanged), vec!["lazy.docx"]);
    let lazy = &result.entries["lazy.docx"];
    assert_eq!(lazy.fetch_state, FetchState::Pending);
    assert_eq!(lazy.last_blob_hash, None);
    assert_eq!(
        lazy.first_seen_at.as_deref(),
        Some("2026-10-16T13:00:00.000Z")
    );
    assert_eq!(
        lazy.last_seen_at.as_deref(),
        Some("2026-10-16T13:05:00.000Z")
    );

    // The cached row was marked missing when the pending-only listing was
    // applied at t1, and the t2 listing preserved that first missing_since.
    assert_eq!(
        result.entries["cached.docx"].missing_since.as_deref(),
        Some("2026-10-16T13:00:00.000Z")
    );
}

#[test]
fn unchanged_listing_records_more_precise_mtime_without_dropping_hash() {
    let test = setup_db();
    let store = ManifestStore::new(test.db.clone(), "ftp://example");
    let path = "Inbox/Drafts";
    let hash = "a".repeat(64);
    store
        .record(
            path,
            &remote("a.docx", Some(10), Some("2026-10-16T14:00:00")),
            Some(&hash),
            utc("2026-10-16T13:00:00Z"),
            FetchState::Cached,
        )
        .expect("record minute mtime");

    let result = store
        .apply_listing(
            path,
            &[remote("a.docx", Some(10), Some("2026-10-16T14:00:37"))],
            utc("2026-10-16T13:05:00Z"),
            ApplyListingOptions::cached(),
        )
        .expect("apply precise listing");
    assert_eq!(names(&result.diff.unchanged), vec!["a.docx"]);
    let stored = &result.entries["a.docx"];
    assert_eq!(stored.mtime.as_deref(), Some("2026-10-16T14:00:37"));
    assert_eq!(stored.last_blob_hash.as_deref(), Some(hash.as_str()));
    assert_eq!(stored.fetch_state, FetchState::Cached);
}

#[test]
fn changed_entries_update_metadata_clear_missing_and_fetch_state() {
    let test = setup_db();
    let store = ManifestStore::new(test.db.clone(), "ftp://example");
    let path = "Inbox/Drafts";
    let t1 = utc("2026-10-16T13:00:00Z");
    let t2 = utc("2026-10-16T13:05:00Z");
    let t3 = utc("2026-10-16T13:10:00Z");
    let old_hash = "a".repeat(64);

    store
        .record(
            path,
            &remote("lazy.docx", Some(10), Some("2026-10-16T14:00:00")),
            Some(&old_hash),
            t1,
            FetchState::Cached,
        )
        .expect("record lazy entry");
    store
        .mark_missing(
            path,
            &store
                .load(path)
                .expect("load")
                .into_values()
                .collect::<Vec<_>>(),
            t2,
        )
        .expect("mark missing");

    let changed_listing = vec![remote("lazy.docx", Some(12), Some("2026-10-16T14:05:00"))];
    let changed = store
        .apply_listing(path, &changed_listing, t3, ApplyListingOptions::pending())
        .expect("apply changed listing");
    assert_eq!(names(&changed.diff.changed), vec!["lazy.docx"]);
    assert_eq!(changed.diff.returned_names(), vec!["lazy.docx"]);
    let lazy = &changed.entries["lazy.docx"];
    assert_eq!(lazy.size, Some(12));
    assert_eq!(lazy.mtime.as_deref(), Some("2026-10-16T14:05:00"));
    assert_eq!(lazy.missing_since, None);
    assert_eq!(lazy.fetch_state, FetchState::Pending);
    assert_eq!(lazy.last_blob_hash, None);
    assert_eq!(
        lazy.first_seen_at.as_deref(),
        Some("2026-10-16T13:00:00.000Z")
    );
    assert_eq!(
        lazy.last_seen_at.as_deref(),
        Some("2026-10-16T13:10:00.000Z")
    );

    // Same listing again: pending row is unchanged and stays pending.
    let again = store
        .apply_listing(
            path,
            &changed_listing,
            utc("2026-10-16T13:15:00Z"),
            ApplyListingOptions::pending(),
        )
        .expect("reapply changed listing");
    assert_eq!(names(&again.diff.unchanged), vec!["lazy.docx"]);
    assert_eq!(again.entries["lazy.docx"].fetch_state, FetchState::Pending);

    // Changed cached row clears its stale hash and therefore requires a fetch
    // (or mark_cached) before another identical listing becomes unchanged.
    let cached_hash = "b".repeat(64);
    store
        .record(
            path,
            &remote("cached.docx", Some(20), Some("2026-10-16T14:00:00")),
            Some(&cached_hash),
            t1,
            FetchState::Cached,
        )
        .expect("record cached entry");
    let cached_changed = vec![
        remote("cached.docx", Some(21), Some("2026-10-16T14:01:00")),
        remote("lazy.docx", Some(12), Some("2026-10-16T14:05:00")),
    ];
    let applied = store
        .apply_listing(
            path,
            &cached_changed,
            utc("2026-10-16T13:20:00Z"),
            ApplyListingOptions::cached(),
        )
        .expect("apply cached change");
    assert_eq!(names(&applied.diff.changed), vec!["cached.docx"]);
    assert_eq!(applied.entries["cached.docx"].last_blob_hash, None);
    assert_eq!(
        applied.entries["cached.docx"].fetch_state,
        FetchState::Cached
    );
    let retry_diff = store
        .diff(path, &cached_changed)
        .expect("diff after unfetched cached change");
    assert_eq!(names(&retry_diff.changed), vec!["cached.docx"]);

    let new_hash = "c".repeat(64);
    assert!(store
        .mark_cached(path, "cached.docx", &new_hash, utc("2026-10-16T13:25:00Z"),)
        .expect("mark cached"));
    let settled = store
        .diff(path, &cached_changed)
        .expect("diff after mark_cached");
    assert_eq!(names(&settled.unchanged), vec!["cached.docx", "lazy.docx"]);
    assert_eq!(
        store.load(path).expect("load")["cached.docx"]
            .last_blob_hash
            .as_deref(),
        Some(new_hash.as_str())
    );
}

#[test]
fn missing_rows_are_retained_with_stable_missing_since_and_cleared_on_return() {
    let test = setup_db();
    let store = ManifestStore::new(test.db.clone(), "ftp://example");
    let path = "Inbox/Drafts";
    let t1 = utc("2026-10-16T13:00:00Z");
    let t2 = utc("2026-10-16T13:05:00Z");
    let t3 = utc("2026-10-16T13:10:00Z");
    let t4 = utc("2026-10-16T13:15:00Z");
    let keep_hash = "a".repeat(64);

    store
        .record(
            path,
            &remote("keep.docx", Some(10), Some("2026-10-16T14:00:00")),
            Some(&keep_hash),
            t1,
            FetchState::Cached,
        )
        .expect("record keep");
    store
        .record(
            path,
            &remote("gone.docx", Some(10), Some("2026-10-16T14:00:00")),
            None,
            t1,
            FetchState::Pending,
        )
        .expect("record gone pending");

    let step1 = store
        .apply_listing(
            path,
            &[remote("keep.docx", Some(10), Some("2026-10-16T14:00:00"))],
            t2,
            ApplyListingOptions::cached(),
        )
        .expect("mark gone missing");
    assert_eq!(manifest_names(&step1.diff.missing), vec!["gone.docx"]);
    let gone = &step1.entries["gone.docx"];
    assert_eq!(
        gone.missing_since.as_deref(),
        Some("2026-10-16T13:05:00.000Z")
    );
    assert_eq!(
        gone.last_seen_at.as_deref(),
        Some("2026-10-16T13:00:00.000Z")
    );
    assert_eq!(gone.fetch_state, FetchState::Pending);
    assert_eq!(gone.last_blob_hash, None);

    // Empty listing marks everything missing, but already-missing rows keep
    // their first missing_since timestamp.
    let step2 = store
        .apply_listing(path, &[], t3, ApplyListingOptions::cached())
        .expect("empty listing");
    assert_eq!(
        manifest_names(&step2.diff.missing),
        vec!["gone.docx", "keep.docx"]
    );
    assert_eq!(
        step2.entries["gone.docx"].missing_since.as_deref(),
        Some("2026-10-16T13:05:00.000Z")
    );
    assert_eq!(
        step2.entries["keep.docx"].missing_since.as_deref(),
        Some("2026-10-16T13:10:00.000Z")
    );

    // Returned pending entry clears missing_since and remains pending.
    let step3 = store
        .apply_listing(
            path,
            &[remote("gone.docx", Some(10), Some("2026-10-16T14:00:00"))],
            t4,
            ApplyListingOptions::pending(),
        )
        .expect("returned entry");
    assert_eq!(names(&step3.diff.unchanged), vec!["gone.docx"]);
    assert_eq!(step3.diff.returned_names(), vec!["gone.docx"]);
    assert_eq!(manifest_names(&step3.diff.missing), vec!["keep.docx"]);
    assert_eq!(step3.entries["gone.docx"].missing_since, None);
    assert_eq!(
        step3.entries["gone.docx"].last_seen_at.as_deref(),
        Some("2026-10-16T13:15:00.000Z")
    );
    assert_eq!(step3.entries["gone.docx"].fetch_state, FetchState::Pending);
    assert_eq!(
        step3.entries["keep.docx"].missing_since.as_deref(),
        Some("2026-10-16T13:10:00.000Z")
    );
}

#[test]
fn store_isolates_endpoints_and_paths_and_normalizes_paths() {
    let test = setup_db();
    let one = ManifestStore::new(test.db.clone(), "ftp://one");
    let two = ManifestStore::new(test.db.clone(), "ftp://two");
    let observed = utc("2026-10-16T13:00:00Z");

    one.apply_listing(
        "Inbox/Drafts",
        &[remote("a.docx", Some(10), Some("2026-10-16T14:00:00"))],
        observed,
        ApplyListingOptions::pending(),
    )
    .expect("apply drafts");
    one.apply_listing(
        "Inbox",
        &[remote("a.docx", Some(11), Some("2026-10-16T14:00:00"))],
        observed,
        ApplyListingOptions::pending(),
    )
    .expect("apply inbox");
    two.apply_listing(
        "Inbox/Drafts",
        &[remote("a.docx", Some(12), Some("2026-10-16T14:00:00"))],
        observed,
        ApplyListingOptions::pending(),
    )
    .expect("apply other endpoint");

    let drafts = one.load("Inbox/Drafts").expect("load drafts");
    let inbox = one.load("Inbox").expect("load inbox");
    let other = two.load("Inbox/Drafts").expect("load other endpoint");
    assert_eq!(drafts["a.docx"].size, Some(10));
    assert_eq!(inbox["a.docx"].size, Some(11));
    assert_eq!(other["a.docx"].size, Some(12));
    assert!(one.load("").expect("empty path").is_empty());

    let all = one.load_all().expect("load all paths");
    assert_eq!(
        all.keys().map(String::as_str).collect::<Vec<_>>(),
        vec!["Inbox", "Inbox/Drafts"]
    );
    assert_eq!(all["Inbox/Drafts"]["a.docx"].size, Some(10));
    assert_eq!(all["Inbox"]["a.docx"].size, Some(11));

    // Backslashes/trailing slashes normalize to the same stored path.
    let diff = one
        .diff(
            "Inbox\\Drafts/",
            &[remote("a.docx", Some(10), Some("2026-10-16T14:00:00"))],
        )
        .expect("normalized diff");
    assert_eq!(names(&diff.unchanged), vec!["a.docx"]);

    // Applying a listing in one scope never marks rows in another scope missing.
    for entry in drafts.values().chain(inbox.values()).chain(other.values()) {
        assert_eq!(entry.missing_since, None);
    }
    assert!(matches!(
        one.load("../escape"),
        Err(ManifestError::InvalidRemotePath { .. })
    ));
}

#[test]
fn apply_listing_transaction_rolls_back_all_writes_on_error() {
    let test = setup_db();
    let store = ManifestStore::new(test.db.clone(), "ftp://example");
    let path = "Inbox/Drafts";
    let old_hash = "a".repeat(64);
    store
        .record(
            path,
            &remote("old.docx", Some(10), Some("2026-10-16T14:00:00")),
            Some(&old_hash),
            utc("2026-10-16T13:00:00Z"),
            FetchState::Cached,
        )
        .expect("record old entry");

    let connection = test.db.connect().expect("connect");
    connection
        .execute_batch(
            "CREATE TRIGGER fail_b BEFORE INSERT ON remote_entry \
             WHEN NEW.name = 'b.docx' \
             BEGIN SELECT RAISE(ABORT, 'forced manifest failure'); END;",
        )
        .expect("create failure trigger");

    let error = store
        .apply_listing(
            path,
            &[
                remote("a.docx", Some(1), Some("2026-10-16T14:00:00")),
                remote("b.docx", Some(2), Some("2026-10-16T14:00:00")),
            ],
            utc("2026-10-16T13:05:00Z"),
            ApplyListingOptions::pending(),
        )
        .expect_err("trigger forces failure");
    assert!(matches!(error, ManifestError::Sqlite(_)));

    let entries = store.load(path).expect("load after rollback");
    assert_eq!(
        entries.keys().map(String::as_str).collect::<Vec<_>>(),
        vec!["old.docx"]
    );
    // Both the missing mark on old.docx and insertion of a.docx rolled back.
    assert_eq!(entries["old.docx"].missing_since, None);
    assert_eq!(
        entries["old.docx"].last_seen_at.as_deref(),
        Some("2026-10-16T13:00:00.000Z")
    );
}

#[test]
fn record_mark_missing_set_fetch_state_and_mark_cached_helpers() {
    let test = setup_db();
    let store = ManifestStore::new(test.db.clone(), "ftp://example");
    let path = "Inbox/Drafts";
    let t1 = utc("2026-10-16T13:00:00Z");
    let t2 = utc("2026-10-16T13:05:00Z");
    let t3 = utc("2026-10-16T13:10:00Z");
    let t4 = utc("2026-10-16T13:15:00Z");
    let hash = "a".repeat(64);
    let changed_hash = "b".repeat(64);

    let stored = store
        .record(
            path,
            &remote("a.docx", Some(10), Some("2026-10-16T14:00:00")),
            Some(&hash),
            t1,
            FetchState::Cached,
        )
        .expect("record");
    assert_eq!(
        stored.first_seen_at.as_deref(),
        Some("2026-10-16T13:00:00.000Z")
    );
    assert_eq!(
        stored.last_seen_at.as_deref(),
        Some("2026-10-16T13:00:00.000Z")
    );
    assert_eq!(stored.blob_hash(), Some(hash.as_str()));

    assert!(store
        .set_fetch_state(path, "a.docx", FetchState::Pending)
        .expect("set pending"));
    assert!(!store
        .set_fetch_state(path, "missing.docx", FetchState::Pending)
        .expect("missing row"));
    let pending = store.load(path).expect("load pending")["a.docx"].clone();
    assert_eq!(pending.fetch_state, FetchState::Pending);
    assert_eq!(pending.last_blob_hash.as_deref(), Some(hash.as_str()));

    assert_eq!(
        store
            .mark_missing(path, std::slice::from_ref(&pending), t2)
            .expect("mark missing"),
        1
    );
    let missing = store.load(path).expect("load missing")["a.docx"].clone();
    assert_eq!(
        missing.missing_since.as_deref(),
        Some("2026-10-16T13:05:00.000Z")
    );
    assert_eq!(
        store
            .mark_missing(path, std::slice::from_ref(&missing), t3)
            .expect("mark missing again"),
        1
    );
    assert_eq!(
        store.load(path).expect("load")["a.docx"]
            .missing_since
            .as_deref(),
        Some("2026-10-16T13:05:00.000Z")
    );

    assert!(store
        .mark_cached(path, "a.docx", &changed_hash, t4)
        .expect("mark cached"));
    assert!(!store
        .mark_cached(path, "missing.docx", &changed_hash, t4)
        .expect("mark missing cached"));
    let cached = store.load(path).expect("load cached")["a.docx"].clone();
    assert_eq!(cached.fetch_state, FetchState::Cached);
    assert_eq!(
        cached.last_blob_hash.as_deref(),
        Some(changed_hash.as_str())
    );
    assert_eq!(cached.missing_since, None);
    assert_eq!(
        cached.last_seen_at.as_deref(),
        Some("2026-10-16T13:15:00.000Z")
    );

    let updated = store
        .record(
            path,
            &remote("a.docx", Some(12), Some("2026-10-16T14:05:00")),
            Some(&hash),
            t4,
            FetchState::Cached,
        )
        .expect("record update");
    assert_eq!(updated.size, Some(12));
    assert_eq!(
        updated.first_seen_at.as_deref(),
        Some("2026-10-16T13:00:00.000Z")
    );
    assert_eq!(updated.last_blob_hash.as_deref(), Some(hash.as_str()));
}

#[test]
fn connection_level_helpers_work_inside_existing_transactions() {
    let test = setup_db();
    let mut connection = test.db.connect().expect("connect");
    let transaction = connection
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .expect("transaction");
    record_entry(
        &transaction,
        "ftp://raw",
        "Inbox",
        &remote("a.docx", Some(10), Some("2026-10-16T14:00:00")),
        Some("hash"),
        "2026-10-16T13:00:00.000Z",
        FetchState::Cached,
    )
    .expect("record raw");
    let loaded = load_entries(&transaction, "ftp://raw", "Inbox").expect("load raw");
    assert_eq!(loaded["a.docx"].blob_hash(), Some("hash"));
    assert!(mark_cached(
        &transaction,
        "ftp://raw",
        "Inbox",
        "a.docx",
        "new-hash",
        "2026-10-16T13:05:00.000Z"
    )
    .expect("mark cached raw"));
    assert!(set_fetch_state(
        &transaction,
        "ftp://raw",
        "Inbox",
        "a.docx",
        FetchState::Pending
    )
    .expect("set state raw"));
    let loaded = load_entries(&transaction, "ftp://raw", "Inbox").expect("reload raw");
    assert_eq!(loaded["a.docx"].blob_hash(), Some("new-hash"));
    assert_eq!(loaded["a.docx"].fetch_state, FetchState::Pending);
    let updated = mark_missing(
        &transaction,
        "ftp://raw",
        "Inbox",
        &[loaded["a.docx"].clone()],
        "2026-10-16T13:10:00.000Z",
    )
    .expect("mark missing raw");
    assert_eq!(updated, 1);
    transaction.commit().expect("commit");
}

#[test]
fn sync_state_helpers_upsert_load_attempts_and_next_due() {
    let test = setup_db();
    let connection = test.db.connect().expect("connect");
    let source_kind = "ftp";
    let endpoint = "ftp://example";

    assert_eq!(
        load_sync_state(&connection, source_kind, endpoint).expect("load missing"),
        None
    );

    let t1 = utc("2026-10-16T13:00:00Z");
    let t2 = utc("2026-10-16T13:05:00Z");
    let t3 = utc("2026-10-16T13:10:00Z");
    let success =
        record_sync_attempt(&connection, source_kind, endpoint, t1, None).expect("record success");
    assert_eq!(
        success,
        SyncState {
            source_kind: source_kind.to_owned(),
            endpoint_id: endpoint.to_owned(),
            last_attempt_at: Some("2026-10-16T13:00:00.000Z".to_owned()),
            last_success_at: Some("2026-10-16T13:00:00.000Z".to_owned()),
            last_error: None,
            next_due_at: None,
            health: SyncHealth::Ok,
        }
    );
    assert_eq!(
        load_sync_state(&connection, source_kind, endpoint).expect("load"),
        Some(success)
    );

    assert!(set_sync_next_due(
        &connection,
        source_kind,
        endpoint,
        Some("2026-10-16T13:05:00.000Z")
    )
    .expect("set next due"));
    assert!(!set_sync_next_due(
        &connection,
        source_kind,
        "ftp://missing",
        Some("2026-10-16T13:05:00.000Z")
    )
    .expect("missing row next due"));

    let failed = record_sync_attempt(&connection, source_kind, endpoint, t2, Some("boom"))
        .expect("record failure");
    assert_eq!(failed.health, SyncHealth::Degraded);
    assert_eq!(
        failed.last_attempt_at.as_deref(),
        Some("2026-10-16T13:05:00.000Z")
    );
    assert_eq!(
        failed.last_success_at.as_deref(),
        Some("2026-10-16T13:00:00.000Z")
    );
    assert_eq!(failed.last_error.as_deref(), Some("boom"));
    assert_eq!(
        failed.next_due_at.as_deref(),
        Some("2026-10-16T13:05:00.000Z")
    );

    let recovered =
        record_sync_attempt(&connection, source_kind, endpoint, t3, None).expect("record recovery");
    assert_eq!(recovered.health, SyncHealth::Ok);
    assert_eq!(
        recovered.last_success_at.as_deref(),
        Some("2026-10-16T13:10:00.000Z")
    );
    assert_eq!(recovered.last_error, None);
    assert_eq!(
        recovered.next_due_at.as_deref(),
        Some("2026-10-16T13:05:00.000Z")
    );

    let custom = SyncState {
        source_kind: "https".to_owned(),
        endpoint_id: "https://example".to_owned(),
        last_attempt_at: Some("2026-10-16T12:00:00.000Z".to_owned()),
        last_success_at: None,
        last_error: Some("initial failure".to_owned()),
        next_due_at: Some("2026-10-16T12:15:00.000Z".to_owned()),
        health: SyncHealth::Degraded,
    };
    upsert_sync_state(&connection, &custom).expect("upsert custom");
    assert_eq!(
        load_sync_state(&connection, "https", "https://example").expect("load custom"),
        Some(custom.clone())
    );
    let mut updated = custom;
    updated.health = SyncHealth::Unknown;
    updated.last_error = None;
    updated.next_due_at = None;
    upsert_sync_state(&connection, &updated).expect("update custom");
    assert_eq!(
        load_sync_state(&connection, "https", "https://example").expect("load updated"),
        Some(updated)
    );
    let raw_health: String = connection
        .query_row(
            "SELECT health FROM sync_state WHERE source_kind = ?1 AND endpoint_id = ?2",
            params!["https", "https://example"],
            |row| row.get(0),
        )
        .expect("raw health");
    assert_eq!(raw_health, "unknown");

    connection
        .execute(
            "INSERT INTO sync_state(source_kind, endpoint_id, health) \
             VALUES ('ftp', 'ftp://bad', 'weird')",
            [],
        )
        .expect("insert invalid health row");
    assert!(matches!(
        load_sync_state(&connection, "ftp", "ftp://bad"),
        Err(ManifestError::InvalidSyncHealth { .. })
    ));
}

#[test]
fn timestamp_helper_and_path_validation_are_stable() {
    assert_eq!(
        format_timestamp(utc("2026-10-16T13:00:00.987654Z")),
        "2026-10-16T13:00:00.987Z"
    );
    assert_eq!(
        normalize_remote_path("Inbox/Drafts").expect("path"),
        "Inbox/Drafts"
    );
    assert!(normalize_remote_path("/Inbox").is_err());
    assert!(normalize_remote_path("Inbox/../Drafts").is_err());
}
