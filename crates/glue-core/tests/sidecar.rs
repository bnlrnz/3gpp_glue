use glue_core::sidecar::{Sidecar, SidecarError};
use tempfile::tempdir;

#[test]
fn deterministic_output_and_round_trip() {
    let mut sidecar = Sidecar::new();
    sidecar
        .push_metadata("generated_at", "2026-12-21T12:00:00Z")
        .expect("metadata");
    sidecar
        .push_metadata("title", "Stats, weekly")
        .expect("metadata");
    sidecar
        .push_row(["id", "name", "note"])
        .expect("header row");
    sidecar
        .push_row(["1", "Doe, Jane", "said \"hi\""])
        .expect("data row");
    sidecar
        .push_row(["2", "multi\nline", "plain"])
        .expect("data row");
    sidecar
        .push_row(["3", "crlf\r\nvalue", ""])
        .expect("data row");

    let expected = concat!(
        "# generated_at: 2026-12-21T12:00:00Z\n",
        "# title: Stats, weekly\n",
        "# ---\n",
        "id,name,note\n",
        "1,\"Doe, Jane\",\"said \"\"hi\"\"\"\n",
        "2,\"multi\nline\",plain\n",
        "3,\"crlf\r\nvalue\",\n",
    );
    assert_eq!(sidecar.to_string(), expected);
    assert_eq!(sidecar.to_string(), expected, "byte-for-byte deterministic");

    let parsed = Sidecar::parse(&sidecar.to_string()).expect("parse round trip");
    assert_eq!(parsed, sidecar);
    assert_eq!(parsed.metadata()[0].0, "generated_at");
    assert_eq!(parsed.metadata()[1].0, "title");
    assert_eq!(parsed.get("title"), Some("Stats, weekly"));
    assert_eq!(parsed.rows()[1], vec!["1", "Doe, Jane", "said \"hi\""]);
    assert_eq!(parsed.rows()[2][1], "multi\nline");
    assert_eq!(parsed.rows()[3][1], "crlf\r\nvalue");

    let from_str: Sidecar = sidecar.to_string().parse().expect("FromStr");
    assert_eq!(from_str, sidecar);
}

#[test]
fn metadata_order_is_preserved() {
    let mut sidecar = Sidecar::new();
    sidecar.push_metadata("zeta", "1").expect("metadata");
    sidecar.push_metadata("alpha", "2").expect("metadata");
    sidecar.push_metadata("middle", "").expect("metadata");

    assert_eq!(
        sidecar
            .metadata()
            .iter()
            .map(|(key, _)| key.as_str())
            .collect::<Vec<_>>(),
        vec!["zeta", "alpha", "middle"]
    );
    assert_eq!(
        sidecar.to_string(),
        "# zeta: 1\n# alpha: 2\n# middle: \n# ---\n"
    );
    assert_eq!(
        Sidecar::parse(&sidecar.to_string()).expect("parse"),
        sidecar
    );
}

#[test]
fn empty_sidecar_and_empty_body_are_allowed() {
    let empty = Sidecar::new();
    assert_eq!(empty.to_string(), "# ---\n");
    let parsed = Sidecar::parse(empty.to_string().as_str()).expect("parse empty");
    assert_eq!(parsed, empty);
    assert!(parsed.metadata().is_empty());
    assert!(parsed.rows().is_empty());

    let mut metadata_only = Sidecar::new();
    metadata_only
        .push_metadata("key", "value")
        .expect("metadata");
    let rendered = metadata_only.to_string();
    assert_eq!(rendered, "# key: value\n# ---\n");
    assert_eq!(Sidecar::parse(&rendered).expect("parse"), metadata_only);
    assert!(Sidecar::parse(&rendered).expect("parse").rows().is_empty());
}

#[test]
fn csv_escaping_is_minimal_and_round_trips() {
    let mut sidecar = Sidecar::new();
    sidecar
        .push_row([
            "plain",
            "with,comma",
            "with\"quote",
            "with\nlf",
            "with\rcr",
            "with\r\ncrlf",
            "",
        ])
        .expect("row");

    let expected =
        "plain,\"with,comma\",\"with\"\"quote\",\"with\nlf\",\"with\rcr\",\"with\r\ncrlf\",\n";
    assert_eq!(sidecar.to_string(), format!("# ---\n{expected}"));
    assert_eq!(
        Sidecar::parse(&format!("# ---\n{expected}")).expect("parse"),
        sidecar
    );

    // A single empty field round-trips as an empty line.
    let mut empty_field = Sidecar::new();
    empty_field.push_row([""]).expect("empty field row");
    assert_eq!(empty_field.to_string(), "# ---\n\n");
    assert_eq!(
        Sidecar::parse(empty_field.to_string().as_str()).expect("parse"),
        empty_field
    );
}

#[test]
fn parser_rejects_malformed_input() {
    assert!(matches!(
        Sidecar::parse(""),
        Err(SidecarError::MissingSeparator)
    ));
    assert!(matches!(
        Sidecar::parse("# key: value\n"),
        Err(SidecarError::MissingSeparator)
    ));
    assert!(matches!(
        Sidecar::parse("plain text\n# ---\n"),
        Err(SidecarError::MalformedHeader { line: 1, .. })
    ));
    assert!(matches!(
        Sidecar::parse("# missing-colon-space\n# ---\n"),
        Err(SidecarError::MalformedHeader { line: 1, .. })
    ));
    assert!(matches!(
        Sidecar::parse("# a:b: value\n# ---\n"),
        Err(SidecarError::MalformedHeader { line: 1, .. })
    ));
    assert!(matches!(
        Sidecar::parse("# key: value\n# key: again\n# ---\n"),
        Err(SidecarError::DuplicateKey(key)) if key == "key"
    ));
    assert!(matches!(
        Sidecar::parse("# ---\na,\"unterminated\n"),
        Err(SidecarError::MalformedCsv(_))
    ));
    assert!(matches!(
        Sidecar::parse("# ---\na\"b\n"),
        Err(SidecarError::MalformedCsv(_))
    ));
    assert!(matches!(
        Sidecar::parse("# ---\n\"a\"x\n"),
        Err(SidecarError::MalformedCsv(_))
    ));
}

#[test]
fn writer_validates_metadata_and_rows() {
    let mut sidecar = Sidecar::new();
    assert!(matches!(
        sidecar.push_metadata("", "value"),
        Err(SidecarError::EmptyKey)
    ));
    assert!(matches!(
        sidecar.push_metadata("a:b", "value"),
        Err(SidecarError::InvalidKey(_))
    ));
    assert!(matches!(
        sidecar.push_metadata(" a", "value"),
        Err(SidecarError::InvalidKey(_))
    ));
    assert!(matches!(
        sidecar.push_metadata("a\nb", "value"),
        Err(SidecarError::InvalidKey(_))
    ));
    assert!(matches!(
        sidecar.push_metadata("key", "line1\nline2"),
        Err(SidecarError::InvalidValue { .. })
    ));
    sidecar.push_metadata("key", "value").expect("metadata");
    assert!(matches!(
        sidecar.push_metadata("key", "other"),
        Err(SidecarError::DuplicateKey(_))
    ));
    assert!(matches!(
        sidecar.push_row(Vec::<String>::new()),
        Err(SidecarError::EmptyRow { index: 0 })
    ));
}

#[test]
fn write_to_writes_atomically_and_round_trips() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("stats.sidecar");
    let mut sidecar = Sidecar::new();
    sidecar.push_metadata("b", "2").expect("metadata");
    sidecar.push_metadata("a", "1").expect("metadata");
    sidecar.push_row(["x", "y"]).expect("row");

    sidecar.write_to(&path).expect("write sidecar");
    let bytes = std::fs::read(&path).expect("read sidecar");
    assert_eq!(bytes, sidecar.to_string().as_bytes());
    let parsed = Sidecar::parse(&String::from_utf8(bytes).expect("utf8")).expect("parse");
    assert_eq!(parsed, sidecar);

    let entries: Vec<_> = std::fs::read_dir(dir.path())
        .expect("read dir")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    assert_eq!(entries, vec![std::ffi::OsString::from("stats.sidecar")]);
}
