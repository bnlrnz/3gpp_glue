use std::fs;
use std::time::{SystemTime, UNIX_EPOCH};

use glue_3gpp::Catalog;
use glue_specs::{
    build_entries, discover_archive_files, scan_archive_dir, static_url, ArchiveError, ArchiveFile,
    SpecEntry,
};
use tempfile::tempdir;

fn file(filename: &str, size: u64, mtime: f64) -> ArchiveFile {
    ArchiveFile {
        filename: filename.to_owned(),
        size,
        mtime,
    }
}

fn catalog(json: &str) -> Catalog {
    Catalog::from_json_str(json).expect("test catalog is valid JSON")
}

fn by_name(entries: &[SpecEntry]) -> std::collections::BTreeMap<&str, &SpecEntry> {
    entries
        .iter()
        .map(|entry| (entry.filename.as_str(), entry))
        .collect()
}

#[test]
fn discovery_reads_top_level_supported_non_hidden_regular_files() {
    let dir = tempdir().unwrap();
    let root = dir.path();

    let sizes = [
        ("33328-h10.pdf", 10u64),
        ("33116-h00.PDF", 11),
        ("33117-j01.docx", 12),
        ("33129-1-010.pdf", 13),
    ];
    for (name, size) in sizes {
        fs::write(root.join(name), vec![b'x'; usize::try_from(size).unwrap()]).unwrap();
    }
    fs::write(root.join(".hidden.pdf"), b"hidden").unwrap();
    fs::write(root.join("notes.txt"), b"ignored").unwrap();
    fs::write(root.join("README"), b"ignored").unwrap();
    fs::create_dir(root.join("folder.pdf")).unwrap();
    fs::create_dir(root.join("nested")).unwrap();
    fs::write(root.join("nested").join("38133-h00.pdf"), b"nested").unwrap();

    let before = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    let files = discover_archive_files(root).unwrap();
    let filenames: Vec<&str> = files.iter().map(|item| item.filename.as_str()).collect();
    assert_eq!(
        filenames,
        [
            "33116-h00.PDF",
            "33117-j01.docx",
            "33129-1-010.pdf",
            "33328-h10.pdf",
        ]
    );
    for item in &files {
        let expected_size = sizes
            .iter()
            .find(|(name, _)| *name == item.filename)
            .map(|(_, size)| *size)
            .unwrap();
        assert_eq!(item.size, expected_size, "{}", item.filename);
        assert!(item.mtime.is_finite(), "{}", item.filename);
        assert!(item.mtime >= before - 5.0, "{}", item.filename);
        assert!(item.mtime > 0.0, "{}", item.filename);
    }

    let entries = scan_archive_dir(root, Catalog::empty()).unwrap();
    let entry_names: Vec<&str> = entries
        .iter()
        .map(|entry| entry.filename.as_str())
        .collect();
    assert_eq!(
        entry_names,
        [
            "33116-h00.PDF",
            "33117-j01.docx",
            "33129-1-010.pdf",
            "33328-h10.pdf",
        ]
    );
}

#[test]
fn discovery_returns_typed_errors_for_missing_directory_and_metadata() {
    let dir = tempdir().unwrap();
    let missing = dir.path().join("does-not-exist");
    let error = discover_archive_files(&missing).unwrap_err();
    assert!(matches!(error, ArchiveError::ReadDir { .. }));

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let broken = tempdir().unwrap();
        symlink(
            broken.path().join("missing-target.pdf"),
            broken.path().join("33328-h10.pdf"),
        )
        .unwrap();
        let error = scan_archive_dir(broken.path(), Catalog::empty()).unwrap_err();
        assert!(matches!(error, ArchiveError::Metadata { .. }));
    }
}

#[test]
fn doc_and_docx_fallback_suppression_and_duplicate_canonical() {
    let dir = tempdir().unwrap();
    let root = dir.path();

    fs::write(root.join("33117-j01.docx"), b"docx").unwrap();
    fs::write(root.join("33328-h10.pdf"), b"pdf").unwrap();
    fs::write(root.join("33328-h10.docx"), b"suppressed docx").unwrap();
    fs::write(root.join("33116-h00.doc"), b"doc").unwrap();
    fs::write(root.join("33116-h00.docx"), b"docx").unwrap();
    fs::write(root.join("33511-h00.doc"), b"doc").unwrap();
    fs::write(root.join("33118-j00.PDF"), b"pdf").unwrap();
    fs::write(root.join("33118-j00.DOCX"), b"suppressed uppercase").unwrap();

    let entries = scan_archive_dir(root, Catalog::empty()).unwrap();
    let names: Vec<&str> = entries
        .iter()
        .map(|entry| entry.filename.as_str())
        .collect();
    assert_eq!(
        names,
        [
            "33116-h00.doc",
            "33116-h00.docx",
            "33117-j01.docx",
            "33118-j00.PDF",
            "33328-h10.pdf",
            "33511-h00.doc",
        ]
    );
    assert!(!names.contains(&"33328-h10.docx"));
    assert!(!names.contains(&"33118-j00.DOCX"));

    let map = by_name(&entries);
    let single_docx = map["33117-j01.docx"];
    assert_eq!(single_docx.format, "docx");
    assert!(single_docx.fallback);
    assert_eq!(single_docx.doc_key, "33.117");
    assert_eq!(single_docx.doc_number, "33.117");
    assert_eq!(single_docx.version_label, "19.0.1");
    assert!(single_docx.latest);
    assert!(!single_docx.duplicate);

    let pdf = map["33328-h10.pdf"];
    assert_eq!(pdf.format, "pdf");
    assert!(!pdf.fallback);

    let doc = map["33116-h00.doc"];
    let docx = map["33116-h00.docx"];
    assert_eq!(doc.format, "docx");
    assert!(doc.fallback);
    assert_eq!(docx.format, "docx");
    assert!(docx.fallback);
    assert!(!doc.duplicate);
    assert!(doc.latest);
    assert!(docx.duplicate);
    assert!(!docx.latest);

    let plain_doc = map["33511-h00.doc"];
    assert_eq!(plain_doc.format, "docx");
    assert!(plain_doc.fallback);
    assert!(plain_doc.latest);

    // Adding a PDF with the same stem suppresses the DOCX fallback on rescan.
    fs::write(root.join("33117-j01.pdf"), b"pdf").unwrap();
    let entries = scan_archive_dir(root, Catalog::empty()).unwrap();
    let map = by_name(&entries);
    assert!(map.contains_key("33117-j01.pdf"));
    assert!(!map.contains_key("33117-j01.docx"));
    assert_eq!(map["33117-j01.pdf"].format, "pdf");
    assert!(!map["33117-j01.pdf"].fallback);
}

#[test]
fn legacy_filename_table_marking_and_sort_order() {
    let catalog = catalog(
        r#"{
            "specs": {
                "33.511": {"type": "TS", "number": "33.511", "title": "Security assurance"},
                "33.116": {"type": "TS", "number": "33.116", "title": "SCAS"},
                "33.129-1": {"type": "TS", "number": "33.129-1", "title": "Part 1"},
                "33.129-2": {"type": "TR", "number": "33.129-2", "title": "Part 2"},
                "28.541": {"type": "TS", "number": "28.541", "title": "Management and orchestration"}
            }
        }"#,
    );
    let files = vec![
        file("33511-h00.pdf", 1, 1.0),
        file("33116-j00.pdf", 2, 2.0),
        file("33116-j00 (1).pdf", 3, 3.0),
        file("33129-1-010.pdf", 4, 4.0),
        file("33129-2-00e.pdf", 5, 5.0),
        file("28541-gh0_AnnexesE_G.pdf", 6, 6.0),
        file("misc.pdf", 7, 7.0),
    ];
    let entries = build_entries(files.clone(), &catalog);
    let names: Vec<&str> = entries
        .iter()
        .map(|entry| entry.filename.as_str())
        .collect();
    assert_eq!(
        names,
        [
            "28541-gh0_AnnexesE_G.pdf",
            "33116-j00.pdf",
            "33116-j00 (1).pdf",
            "33129-1-010.pdf",
            "33129-2-00e.pdf",
            "33511-h00.pdf",
            "misc.pdf",
        ]
    );

    let map = by_name(&entries);
    let full = map["33511-h00.pdf"];
    assert_eq!(full.doc_key, "33.511");
    assert_eq!(full.doc_number, "TS 33.511");
    assert_eq!(full.doc_type, "TS");
    assert_eq!(full.title, "Security assurance");
    assert_eq!(full.display_title, "Security assurance");
    assert_eq!(full.release, Some(17));
    assert_eq!(full.release_label, "Rel-17");
    assert_eq!(full.version.as_deref(), Some("17.0.0"));
    assert_eq!(full.version_label, "17.0.0");
    assert_eq!(full.version_code, "h00");
    assert_eq!(full.series, "33");
    assert!(full.latest);
    assert!(!full.duplicate);
    assert_eq!(full.size, 1);
    assert_eq!(full.mtime, 1.0);

    let canonical = map["33116-j00.pdf"];
    let duplicate = map["33116-j00 (1).pdf"];
    assert_eq!(canonical.release, Some(19));
    assert_eq!(canonical.release_label, "Rel-19");
    assert_eq!(canonical.version.as_deref(), Some("19.0.0"));
    assert!(canonical.latest);
    assert!(!canonical.duplicate);
    assert!(!duplicate.latest);
    assert!(duplicate.duplicate);
    assert_eq!(duplicate.doc_key, "33.116");

    let unversioned = map["33129-1-010.pdf"];
    assert_eq!(unversioned.doc_key, "33.129-1");
    assert_eq!(unversioned.doc_number, "TS 33.129-1");
    assert_eq!(unversioned.release, None);
    assert_eq!(unversioned.release_label, "");
    assert_eq!(unversioned.version, None);
    assert_eq!(unversioned.version_label, "010");
    assert_eq!(unversioned.version_code, "010");
    assert_eq!(unversioned.series, "33");
    assert!(unversioned.latest);
    assert!(!unversioned.duplicate);

    let draft = map["33129-2-00e.pdf"];
    assert_eq!(draft.doc_key, "33.129-2");
    assert_eq!(draft.doc_number, "TR 33.129-2");
    assert_eq!(draft.release, None);
    assert_eq!(draft.release_label, "");
    assert_eq!(draft.version, None);
    assert_eq!(draft.version_label, "00e");
    assert!(draft.latest);

    let annex = map["28541-gh0_AnnexesE_G.pdf"];
    assert_eq!(annex.doc_key, "28.541");
    assert_eq!(annex.series, "28");
    assert_eq!(annex.release, Some(16));
    assert_eq!(annex.release_label, "Rel-16");
    assert_eq!(annex.version, None);
    assert_eq!(annex.version_label, "gh0");
    assert_eq!(annex.version_code, "gh0");
    assert_eq!(annex.title, "Management and orchestration");
    assert!(annex.latest);

    let misc = map["misc.pdf"];
    assert_eq!(misc.doc_key, "");
    assert_eq!(misc.doc_number, "misc.pdf");
    assert_eq!(misc.doc_type, "");
    assert_eq!(misc.title, "");
    assert_eq!(misc.display_title, "misc.pdf");
    assert_eq!(misc.release, None);
    assert_eq!(misc.release_label, "");
    assert_eq!(misc.version, None);
    assert_eq!(misc.version_label, "");
    assert_eq!(misc.version_code, "");
    assert_eq!(misc.series, "");
    assert!(!misc.latest);
    assert!(!misc.duplicate);
    assert_eq!(misc.url, "/static/misc.pdf");

    // Input order does not affect the result.
    let mut reversed = files;
    reversed.reverse();
    assert_eq!(entries, build_entries(&reversed, &catalog));
}

#[test]
fn latest_and_duplicate_marking_covers_sequences_and_malformed_codes() {
    let catalog = Catalog::empty();

    // Higher release/sequence wins; same-version duplicate prefers canonical.
    let entries = build_entries(
        [
            file("33328-h10.pdf", 1, 1.0),
            file("33328-h20.pdf", 1, 1.0),
            file("33328-j00.pdf", 1, 1.0),
            file("33328-j00 (1).pdf", 1, 1.0),
        ],
        &catalog,
    );
    let names: Vec<&str> = entries
        .iter()
        .map(|entry| entry.filename.as_str())
        .collect();
    assert_eq!(
        names,
        [
            "33328-j00.pdf",
            "33328-j00 (1).pdf",
            "33328-h20.pdf",
            "33328-h10.pdf",
        ]
    );
    let map = by_name(&entries);
    assert!(map["33328-j00.pdf"].latest);
    assert!(!map["33328-j00.pdf"].duplicate);
    assert!(!map["33328-j00 (1).pdf"].latest);
    assert!(map["33328-j00 (1).pdf"].duplicate);
    assert!(!map["33328-h20.pdf"].latest);
    assert!(!map["33328-h20.pdf"].duplicate);
    assert!(!map["33328-h10.pdf"].latest);
    assert!(!map["33328-h10.pdf"].duplicate);

    // Duplicate-style names without a canonical name fall back to filename order.
    let entries = build_entries(
        [
            file("33116-h00 (2).pdf", 1, 1.0),
            file("33116-h00 (1).pdf", 1, 1.0),
        ],
        &catalog,
    );
    let map = by_name(&entries);
    assert!(!map["33116-h00 (1).pdf"].duplicate);
    assert!(map["33116-h00 (1).pdf"].latest);
    assert!(map["33116-h00 (2).pdf"].duplicate);
    assert!(!map["33116-h00 (2).pdf"].latest);

    // Distinct version codes with distinct tuples are not duplicates.
    let entries = build_entries(
        [file("33117-h00.pdf", 1, 1.0), file("33117-h10.pdf", 1, 1.0)],
        &catalog,
    );
    let map = by_name(&entries);
    assert!(!map["33117-h00.pdf"].duplicate);
    assert!(!map["33117-h10.pdf"].duplicate);
    assert!(map["33117-h10.pdf"].latest);
    assert!(!map["33117-h00.pdf"].latest);

    // Malformed known-release codes share the (16, -1, -1) tuple but have
    // different version codes; same-code duplicates still resolve first.
    let entries = build_entries(
        [
            file("28541-gh0.pdf", 1, 1.0),
            file("28541-gh0 (1).pdf", 1, 1.0),
            file("28541-g1.pdf", 1, 1.0),
        ],
        &catalog,
    );
    let names: Vec<&str> = entries
        .iter()
        .map(|entry| entry.filename.as_str())
        .collect();
    assert_eq!(
        names,
        ["28541-g1.pdf", "28541-gh0.pdf", "28541-gh0 (1).pdf",]
    );
    let map = by_name(&entries);
    assert!(map["28541-g1.pdf"].latest);
    assert!(!map["28541-g1.pdf"].duplicate);
    assert!(!map["28541-gh0.pdf"].latest);
    assert!(!map["28541-gh0.pdf"].duplicate);
    assert!(!map["28541-gh0 (1).pdf"].latest);
    assert!(map["28541-gh0 (1).pdf"].duplicate);

    // Unversioned parsed group still gets one latest entry.
    let entries = build_entries(
        [
            file("33129-1-020.pdf", 1, 1.0),
            file("33129-1-010.pdf", 1, 1.0),
            file("33129-1-010 (1).pdf", 1, 1.0),
        ],
        &catalog,
    );
    let map = by_name(&entries);
    assert!(!map["33129-1-010.pdf"].duplicate);
    assert!(map["33129-1-010.pdf"].latest);
    assert!(map["33129-1-010 (1).pdf"].duplicate);
    assert!(!map["33129-1-010 (1).pdf"].latest);
    assert!(!map["33129-1-020.pdf"].duplicate);
    assert!(!map["33129-1-020.pdf"].latest);

    // Unparsed entries never receive latest or duplicate flags and sort last.
    let entries = build_entries(
        [
            file("misc.pdf", 1, 1.0),
            file("notes (1).pdf", 1, 1.0),
            file("alpha.pdf", 1, 1.0),
        ],
        &catalog,
    );
    let names: Vec<&str> = entries
        .iter()
        .map(|entry| entry.filename.as_str())
        .collect();
    assert_eq!(names, ["alpha.pdf", "misc.pdf", "notes (1).pdf"]);
    for entry in &entries {
        assert!(!entry.latest, "{}", entry.filename);
        assert!(!entry.duplicate, "{}", entry.filename);
    }

    // Digit releases 1-9 parse but have no Rel-N label.
    let entries = build_entries([file("33999-110.pdf", 1, 1.0)], catalog);
    assert_eq!(entries[0].release, Some(1));
    assert_eq!(entries[0].release_label, "");
    assert_eq!(entries[0].version.as_deref(), Some("1.1.0"));
    assert!(entries[0].latest);
}

#[test]
fn catalog_join_uses_doc_key_trimmed_fields_and_fallbacks() {
    let catalog = catalog(
        r#"{
            "specs": {
                "33.328": {"type": " TS ", "title": "  IMS media plane security  "},
                "33.116": {"type": "TS", "title": "   "},
                "28.541": "Management and orchestration",
                "33.999": {"type": "TR", "title": "Present"},
                "33.511": null,
                "misc.pdf": {"type": "TS", "title": "Must not match unparsed filename"}
            }
        }"#,
    );
    let entries = build_entries(
        [
            file("33328-h10.pdf", 1, 1.0),
            file("33116-h00.pdf", 1, 1.0),
            file("28541-gh0_AnnexesE_G.pdf", 1, 1.0),
            file("33888-h00.pdf", 1, 1.0),
            file("33511-h10.pdf", 1, 1.0),
            file("misc.pdf", 1, 1.0),
        ],
        &catalog,
    );
    let map = by_name(&entries);

    let titled = map["33328-h10.pdf"];
    assert_eq!(titled.doc_type, "TS");
    assert_eq!(titled.title, "IMS media plane security");
    assert_eq!(titled.display_title, "IMS media plane security");
    assert_eq!(titled.doc_number, "TS 33.328");

    let blank_title = map["33116-h00.pdf"];
    assert_eq!(blank_title.doc_type, "TS");
    assert_eq!(blank_title.title, "");
    assert_eq!(blank_title.display_title, "33116-h00.pdf");
    assert_eq!(blank_title.doc_number, "TS 33.116");

    let bare_string = map["28541-gh0_AnnexesE_G.pdf"];
    assert_eq!(bare_string.doc_type, "");
    assert_eq!(bare_string.title, "Management and orchestration");
    assert_eq!(bare_string.doc_number, "28.541");

    let missing = map["33888-h00.pdf"];
    assert_eq!(missing.doc_type, "");
    assert_eq!(missing.title, "");
    assert_eq!(missing.display_title, "33888-h00.pdf");
    assert_eq!(missing.doc_number, "33.888");

    let null_entry = map["33511-h10.pdf"];
    assert_eq!(null_entry.doc_type, "");
    assert_eq!(null_entry.title, "");
    assert_eq!(null_entry.display_title, "33511-h10.pdf");
    assert_eq!(null_entry.doc_number, "33.511");

    let unparsed = map["misc.pdf"];
    assert_eq!(unparsed.doc_key, "");
    assert_eq!(unparsed.title, "");
    assert_eq!(unparsed.doc_type, "");
    assert_eq!(unparsed.display_title, "misc.pdf");

    // Packaged seed catalog entries join by doc key.
    let seed = Catalog::packaged_seed().unwrap();
    let entries = build_entries([file("33328-j00.pdf", 1, 1.0)], &seed);
    let seed_entry = &entries[0];
    assert_eq!(seed_entry.doc_type, "TS");
    assert_eq!(seed_entry.doc_number, "TS 33.328");
    assert_eq!(
        seed_entry.title,
        "IP Multimedia Subsystem (IMS) media plane security"
    );
    assert_eq!(seed_entry.display_title, seed_entry.title);
}

#[test]
fn json_shape_matches_legacy_to_dict_and_url_quotes_like_python() {
    let catalog = catalog(r#"{"specs":{"33.328":{"type":"TS","title":"IMS title"}}}"#);
    let entries = build_entries([file("33328-h10.pdf", 1234, 1234.5)], &catalog);
    let entry = &entries[0];
    let json = serde_json::to_string(entry).unwrap();
    assert_eq!(
        json,
        concat!(
            r#"{"filename":"33328-h10.pdf","format":"pdf","fallback":false,"#,
            r#""doc_key":"33.328","doc_number":"TS 33.328","doc_type":"TS","#,
            r#""title":"IMS title","display_title":"IMS title","release":17,"#,
            r#""release_label":"Rel-17","version":"17.1.0","version_label":"17.1.0","#,
            r#""version_code":"h10","series":"33","latest":true,"duplicate":false,"#,
            r#""size":1234,"mtime":1234.5,"url":"/static/33328-h10.pdf"}"#
        )
    );
    let roundtrip: SpecEntry = serde_json::from_str(&json).unwrap();
    assert_eq!(&roundtrip, entry);

    let entries = build_entries([file("misc.pdf", 3, 0.0)], Catalog::empty());
    let unparsed = serde_json::to_value(&entries[0]).unwrap();
    assert_eq!(
        unparsed,
        serde_json::json!({
            "filename": "misc.pdf",
            "format": "pdf",
            "fallback": false,
            "doc_key": "",
            "doc_number": "misc.pdf",
            "doc_type": "",
            "title": "",
            "display_title": "misc.pdf",
            "release": null,
            "release_label": "",
            "version": null,
            "version_label": "",
            "version_code": "",
            "series": "",
            "latest": false,
            "duplicate": false,
            "size": 3,
            "mtime": 0.0,
            "url": "/static/misc.pdf"
        })
    );
    let roundtrip: SpecEntry = serde_json::from_value(unparsed).unwrap();
    assert_eq!(roundtrip, entries[0]);

    let entries = build_entries(
        [
            file("33116-h00 (1).pdf", 1, 1.0),
            file("33116-h00 é.pdf", 1, 1.0),
        ],
        Catalog::empty(),
    );
    let map = by_name(&entries);
    assert_eq!(
        map["33116-h00 (1).pdf"].url,
        "/static/33116-h00%20%281%29.pdf"
    );
    assert_eq!(map["33116-h00 é.pdf"].url, "/static/33116-h00%20%C3%A9.pdf");
    assert_eq!(
        static_url("a!$&'()*+,;=:@?#[]~_.-"),
        "/static/a%21%24%26%27%28%29%2A%2B%2C%3B%3D%3A%40%3F%23%5B%5D~_.-"
    );
    assert_eq!(static_url("a/b c.pdf"), "/static/a/b%20c.pdf");
}
