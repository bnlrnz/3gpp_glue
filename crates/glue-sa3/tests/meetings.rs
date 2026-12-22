//! S5-02 offline tests: SA3 meeting listing parser, cache/fallback and selection.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use glue_3gpp::transport::{RemoteEntry, TransportError};
use glue_sa3::config::Sa3Settings;
use glue_sa3::meetings::{
    parse_meeting_entries, transport_from_settings, MeetingArchive, MeetingListingSource,
    MeetingsError, SelectedMeeting,
};
use glue_sa3::model::{Sa3Error, Sa3Meeting};
use glue_sa3::paths::Sa3Paths;

fn settings_with(base_path: &str, ftp_server: &str, ftp_port: u16) -> Sa3Settings {
    Sa3Settings {
        paths: Sa3Paths {
            state_dir: PathBuf::from("/tmp/glue-sa3-meetings-test/state"),
            workbooks_dir: PathBuf::from("/tmp/glue-sa3-meetings-test/state/workbooks"),
            downloads_dir: PathBuf::from("/tmp/glue-sa3-meetings-test/state/downloads"),
            control_db_path: PathBuf::from("/tmp/glue-sa3-meetings-test/state/operations.db"),
            lock_dir: PathBuf::from("/tmp/glue-sa3-meetings-test/state/locks"),
        },
        ftp_server: ftp_server.to_owned(),
        ftp_port,
        base_path: base_path.to_owned(),
        sync_path: "/Meetings_3GPP_SYNC/SA3".to_owned(),
        my_company: "BSI".to_owned(),
        timeout_secs: 30,
    }
}

fn default_settings() -> Sa3Settings {
    settings_with("/tsg_sa/WG3_Security", "ftp.3gpp.org", 21)
}

fn entry(name: &str, is_dir: bool) -> RemoteEntry {
    RemoteEntry {
        name: name.to_owned(),
        size: None,
        modified: None,
        is_dir,
    }
}

fn entries(names: &[&str]) -> Vec<RemoteEntry> {
    names.iter().map(|name| entry(name, true)).collect()
}

fn transport_error(message: &str) -> TransportError {
    TransportError::PermanentStatus {
        protocol: "ftp",
        status: Some(550),
        message: message.to_owned(),
    }
}

struct FakeSource {
    calls: AtomicUsize,
    base_paths: Mutex<Vec<String>>,
    responses: Mutex<VecDeque<Result<Vec<RemoteEntry>, TransportError>>>,
}

impl FakeSource {
    fn new(responses: Vec<Result<Vec<RemoteEntry>, TransportError>>) -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            base_paths: Mutex::new(Vec::new()),
            responses: Mutex::new(responses.into()),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn base_paths(&self) -> Vec<String> {
        self.base_paths.lock().unwrap().clone()
    }
}

impl MeetingListingSource for FakeSource {
    fn list_dir(&self, remote_dir: &str) -> Result<Vec<RemoteEntry>, TransportError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.base_paths.lock().unwrap().push(remote_dir.to_owned());
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Ok(Vec::new()))
    }
}

fn names(meetings: &[Sa3Meeting]) -> Vec<&str> {
    meetings
        .iter()
        .map(|meeting| meeting.name.as_str())
        .collect()
}

#[test]
fn parser_filters_sorts_dedupes_and_derives_paths() {
    let settings = default_settings();
    let raw_entries = vec![
        entry("TSGS3_130_Dallas", true),
        entry("TSGS3_99_Lyon", true),
        entry("TSGS3_130/", true),
        entry("/tsg_sa/WG3_Security/TSGS3_129_Goa/", true),
        entry("TSGS3_1000_Test", true),
        entry("TSGS3_129_Goa", true),
        entry("TSGS3_130_Dallas", false),
        entry("TSGS3_128_NonDir", false),
        entry("TSGS3_", true),
        entry("TSGS3_abc", true),
        entry("Other_130", true),
        entry("notes.txt", true),
        entry("TSGS3_130 bad", true),
        entry("TSGS3_999999999999999999999999", true),
    ];

    let meetings = parse_meeting_entries(&raw_entries, &settings);
    assert_eq!(
        names(&meetings),
        vec![
            "TSGS3_1000_Test",
            "TSGS3_130",
            "TSGS3_130_Dallas",
            "TSGS3_129_Goa",
            "TSGS3_128_NonDir",
            "TSGS3_99_Lyon",
        ]
    );
    assert_eq!(
        meetings
            .iter()
            .map(|meeting| meeting.number)
            .collect::<Vec<_>>(),
        vec![
            Some(1000),
            Some(130),
            Some(130),
            Some(129),
            Some(128),
            Some(99)
        ]
    );
    assert_eq!(
        meetings[1].docs_ftp_path,
        "/tsg_sa/WG3_Security/TSGS3_130/Docs"
    );
    assert_eq!(
        meetings[1].docs_https_url,
        "https://ftp.3gpp.org/tsg_sa/WG3_Security/TSGS3_130/Docs"
    );
    assert_eq!(
        meetings[2].docs_ftp_path,
        "/tsg_sa/WG3_Security/TSGS3_130_Dallas/Docs"
    );
    assert_eq!(
        meetings[2].docs_https_url,
        "https://ftp.3gpp.org/tsg_sa/WG3_Security/TSGS3_130_Dallas/Docs"
    );
    // Duplicate folder names are collapsed even when one entry is non-directory.
    assert_eq!(
        meetings
            .iter()
            .filter(|meeting| meeting.name == "TSGS3_130_Dallas")
            .count(),
        1
    );
}

#[test]
fn parser_keeps_legacy_prefix_regex_and_deterministic_tie_order() {
    let settings = default_settings();
    let raw_entries = vec![
        entry("TSGS3_130_Dallas", true),
        entry("TSGS3_130Alpha", true),
        entry("TSGS3_130", true),
        entry("TSGS3_0130_LeadingZero", true),
        entry("TSGS3_130Extra", true),
        entry("TSGS3_130Alpha", true),
    ];

    let meetings = parse_meeting_entries(&raw_entries, &settings);
    // All names parse number 130 (legacy regex captures the leading digits even
    // when followed by suffix text). Ties sort byte-wise ascending by name.
    assert_eq!(
        names(&meetings),
        vec![
            "TSGS3_0130_LeadingZero",
            "TSGS3_130",
            "TSGS3_130Alpha",
            "TSGS3_130Extra",
            "TSGS3_130_Dallas",
        ]
    );
    assert!(meetings.iter().all(|meeting| meeting.number == Some(130)));

    // Descending numeric order is not lexicographic string order.
    let sorted = parse_meeting_entries(
        &entries(&["TSGS3_99_Lyon", "TSGS3_130_Dallas", "TSGS3_1000_Test"]),
        &settings,
    );
    assert_eq!(
        names(&sorted),
        vec!["TSGS3_1000_Test", "TSGS3_130_Dallas", "TSGS3_99_Lyon"]
    );
}

#[test]
fn parser_uses_custom_settings_for_paths_and_handles_root_base() {
    let custom = settings_with("/custom/base", "ftp.example.org", 2121);
    let meetings = parse_meeting_entries(&entries(&["TSGS3_130_Dallas"]), &custom);
    assert_eq!(
        meetings[0].docs_ftp_path,
        "/custom/base/TSGS3_130_Dallas/Docs"
    );
    assert_eq!(
        meetings[0].docs_https_url,
        "https://ftp.example.org/custom/base/TSGS3_130_Dallas/Docs"
    );

    let root = settings_with("/", "ftp.example.org", 21);
    let root_meetings = parse_meeting_entries(&entries(&["TSGS3_130"]), &root);
    assert_eq!(root_meetings[0].docs_ftp_path, "/TSGS3_130/Docs");
    assert_eq!(
        root_meetings[0].docs_https_url,
        "https://ftp.example.org/TSGS3_130/Docs"
    );
}

#[test]
fn list_cache_hit_avoids_second_remote_call_and_honors_limit() {
    let source = FakeSource::new(vec![Ok(entries(&[
        "TSGS3_130_Dallas",
        "TSGS3_129_Goa",
        "TSGS3_128_Test",
    ]))]);
    let archive = MeetingArchive::new(default_settings(), source.clone());

    let all = archive.list_meetings(true, 0).unwrap();
    assert_eq!(
        names(&all),
        vec!["TSGS3_130_Dallas", "TSGS3_129_Goa", "TSGS3_128_Test"]
    );
    assert_eq!(source.calls(), 1);
    assert_eq!(source.base_paths(), vec!["/tsg_sa/WG3_Security".to_owned()]);
    assert_eq!(archive.last_error(), None);
    assert_eq!(archive.cached_meetings(), all);

    let limited = archive.list_meetings(true, 2).unwrap();
    assert_eq!(names(&limited), vec!["TSGS3_130_Dallas", "TSGS3_129_Goa"]);
    assert_eq!(source.calls(), 1, "cache hit must not contact the source");

    let all_again = archive.list_meetings(true, 0).unwrap();
    assert_eq!(all_again, all);
    assert_eq!(source.calls(), 1);
}

#[test]
fn list_stores_full_cache_even_when_initial_limit_is_small() {
    let source = FakeSource::new(vec![Ok(entries(&[
        "TSGS3_130_Dallas",
        "TSGS3_129_Goa",
        "TSGS3_128_Test",
    ]))]);
    let archive = MeetingArchive::new(default_settings(), source.clone());

    let first = archive.list_meetings(false, 1).unwrap();
    assert_eq!(names(&first), vec!["TSGS3_130_Dallas"]);
    assert_eq!(archive.cached_meetings().len(), 3);
    assert_eq!(source.calls(), 1);

    let from_cache = archive.list_meetings(true, 0).unwrap();
    assert_eq!(from_cache.len(), 3);
    assert_eq!(source.calls(), 1);
}

#[test]
fn transport_failure_falls_back_to_cache_and_records_then_clears_error() {
    let source = FakeSource::new(vec![
        Ok(entries(&[
            "TSGS3_130_Dallas",
            "TSGS3_129_Goa",
            "TSGS3_128_Test",
        ])),
        Err(transport_error("server unavailable")),
        Ok(entries(&["TSGS3_131_Next"])),
    ]);
    let archive = MeetingArchive::new(default_settings(), source.clone());

    let initial = archive.list_meetings(true, 0).unwrap();
    assert_eq!(initial.len(), 3);

    let fallback = archive.list_meetings(false, 2).unwrap();
    assert_eq!(names(&fallback), vec!["TSGS3_130_Dallas", "TSGS3_129_Goa"]);
    assert_eq!(source.calls(), 2);
    assert_eq!(archive.cached_meetings(), initial);
    let error = archive.last_error().expect("fallback records last_error");
    assert!(error.contains("server unavailable"));
    assert!(error.contains("failed to list SA3 meetings"));

    // Cache hits keep the previous fallback warning visible.
    let cached_hit = archive.list_meetings(true, 0).unwrap();
    assert_eq!(cached_hit, initial);
    assert_eq!(source.calls(), 2);
    assert!(archive.last_error().is_some());

    let refreshed = archive.refresh_meetings(0).unwrap();
    assert_eq!(names(&refreshed), vec!["TSGS3_131_Next"]);
    assert_eq!(source.calls(), 3);
    assert_eq!(archive.cached_meetings(), refreshed);
    assert_eq!(archive.last_error(), None);
}

#[test]
fn refresh_bypasses_cache_and_returns_updated_list() {
    let source = FakeSource::new(vec![
        Ok(entries(&["TSGS3_130_Dallas"])),
        Ok(entries(&["TSGS3_131_Next", "TSGS3_130_Dallas"])),
    ]);
    let archive = MeetingArchive::new(default_settings(), source.clone());

    assert_eq!(
        names(&archive.list_meetings(true, 0).unwrap()),
        vec!["TSGS3_130_Dallas"]
    );
    assert_eq!(source.calls(), 1);

    let refreshed = archive.refresh_meetings(1).unwrap();
    assert_eq!(names(&refreshed), vec!["TSGS3_131_Next"]);
    assert_eq!(source.calls(), 2);
    assert_eq!(
        names(&archive.cached_meetings()),
        vec!["TSGS3_131_Next", "TSGS3_130_Dallas"]
    );
}

#[test]
fn empty_cache_failure_returns_typed_error_and_clears_last_error() {
    let source = FakeSource::new(vec![Err(transport_error("offline"))]);
    let archive = MeetingArchive::new(default_settings(), source.clone());

    let error = archive.list_meetings(true, 20).unwrap_err();
    assert!(matches!(
        error,
        MeetingsError::Transport(TransportError::PermanentStatus { .. })
    ));
    assert!(error.to_string().contains("failed to list SA3 meetings"));
    assert!(error.to_string().contains("offline"));
    assert_eq!(source.calls(), 1);
    assert!(archive.cached_meetings().is_empty());
    assert!(archive
        .last_error()
        .as_deref()
        .is_some_and(|message| message.contains("offline")));

    archive.clear_last_error();
    assert_eq!(archive.last_error(), None);
}

#[test]
fn empty_listing_is_an_error_and_falls_back_to_existing_cache() {
    let source = FakeSource::new(vec![
        Ok(entries(&["notes.txt"])),
        Ok(entries(&["TSGS3_130_Dallas"])),
        Ok(entries(&["still-not-a-meeting"])),
    ]);
    let archive = MeetingArchive::new(default_settings(), source.clone());

    let error = archive.list_meetings(true, 0).unwrap_err();
    assert!(matches!(
        error,
        MeetingsError::NoMeetings { ref base_path } if base_path == "/tsg_sa/WG3_Security"
    ));
    assert!(archive.last_error().is_some());

    let cached = archive.list_meetings(false, 0).unwrap();
    assert_eq!(names(&cached), vec!["TSGS3_130_Dallas"]);
    assert_eq!(archive.last_error(), None);

    let fallback = archive.refresh_meetings(0).unwrap();
    assert_eq!(fallback, cached);
    assert_eq!(source.calls(), 3);
    let error = archive.last_error().expect("empty refresh records error");
    assert!(error.contains("no TSGS3 meetings found at /tsg_sa/WG3_Security"));
}

#[test]
fn selection_resolves_full_names_and_bare_identifiers_from_cache() {
    let source = FakeSource::new(vec![Ok(entries(&[
        "TSGS3_125_Dallas",
        "TSGS3_124_Wuhan",
        "TSGS3_120_Berlin",
    ]))]);
    let archive = MeetingArchive::new(default_settings(), source.clone());
    archive.list_meetings(true, 0).unwrap();
    assert_eq!(source.calls(), 1);

    let full: SelectedMeeting = archive.select_meeting("TSGS3_124_Wuhan").unwrap();
    assert_eq!(full.meeting.name, "TSGS3_124_Wuhan");
    assert_eq!(full.meeting.number, Some(124));
    assert_eq!(
        full.meeting.docs_ftp_path,
        "/tsg_sa/WG3_Security/TSGS3_124_Wuhan/Docs"
    );
    assert_eq!(
        full.meeting.docs_https_url,
        "https://ftp.3gpp.org/tsg_sa/WG3_Security/TSGS3_124_Wuhan/Docs"
    );
    assert_eq!(full.index_filename, "meeting_index_TSGS3_124_Wuhan.xlsx");

    let bare = archive.select_meeting("124").unwrap();
    assert_eq!(bare.meeting.name, "TSGS3_124_Wuhan");
    assert_eq!(bare.meeting.number, Some(124));

    // Legacy substring matching: `TSGS3_12` matches the first cached meeting
    // containing it (newest-first cache order).
    let substring = archive.select_meeting("12").unwrap();
    assert_eq!(substring.meeting.name, "TSGS3_125_Dallas");

    let suffix = archive.select_meeting("125_Dal").unwrap();
    assert_eq!(suffix.meeting.name, "TSGS3_125_Dallas");

    // A full `TSGS3_` identifier is used verbatim, without cache resolution.
    let literal_full = archive.select_meeting("TSGS3_12").unwrap();
    assert_eq!(literal_full.meeting.name, "TSGS3_12");
    assert_eq!(literal_full.meeting.number, Some(12));

    // Bare identifier with no cache match is fabricated.
    let fabricated = archive.select_meeting("999").unwrap();
    assert_eq!(fabricated.meeting.name, "TSGS3_999");
    assert_eq!(fabricated.meeting.number, Some(999));
    assert_eq!(
        fabricated.meeting.docs_ftp_path,
        "/tsg_sa/WG3_Security/TSGS3_999/Docs"
    );
    assert_eq!(
        fabricated.meeting.docs_https_url,
        "https://ftp.3gpp.org/tsg_sa/WG3_Security/TSGS3_999/Docs"
    );
    assert_eq!(fabricated.index_filename, "meeting_index_TSGS3_999.xlsx");

    assert_eq!(source.calls(), 1, "selection must not contact the source");
}

#[test]
fn selection_with_empty_cache_fabricates_without_remote_call() {
    let source = FakeSource::new(Vec::new());
    let archive = MeetingArchive::new(default_settings(), source.clone());

    let selected = archive.select_meeting("130_Dallas").unwrap();
    assert_eq!(selected.meeting.name, "TSGS3_130_Dallas");
    assert_eq!(selected.meeting.number, Some(130));
    assert_eq!(source.calls(), 0);
    assert!(archive.cached_meetings().is_empty());
}

#[test]
fn selection_uses_custom_settings_paths_and_urls() {
    let settings = settings_with("/custom/base", "ftp.example.org", 2121);
    assert_eq!(settings.ftp_port, 2121);
    let source = FakeSource::new(Vec::new());
    let archive = MeetingArchive::new(settings, source);

    let selected = archive.select_meeting("130_Dallas").unwrap();
    assert_eq!(selected.meeting.name, "TSGS3_130_Dallas");
    assert_eq!(selected.meeting.number, Some(130));
    assert_eq!(
        selected.meeting.docs_ftp_path,
        "/custom/base/TSGS3_130_Dallas/Docs"
    );
    assert_eq!(
        selected.meeting.docs_https_url,
        "https://ftp.example.org/custom/base/TSGS3_130_Dallas/Docs"
    );
    assert_eq!(
        selected.index_filename,
        "meeting_index_TSGS3_130_Dallas.xlsx"
    );
}

#[test]
fn selection_rejects_invalid_empty_and_traversal_identifiers() {
    let source = FakeSource::new(Vec::new());
    let archive = MeetingArchive::new(default_settings(), source.clone());

    for bad in [
        "",
        "   ",
        ".",
        "..",
        "../secret",
        "TSGS3_125/../../etc",
        "TSGS3/125",
        "TSGS3\\125",
        "TSGS3 125",
        "TSGS3_125;rm",
        "TSGS3_125\n",
    ] {
        let error = archive.select_meeting(bad).unwrap_err();
        assert!(
            matches!(error, MeetingsError::Sa3(Sa3Error::InvalidMeeting(_))),
            "identifier {bad:?} must be rejected"
        );
        assert!(error.to_string().contains("invalid meeting identifier"));
    }
    assert_eq!(source.calls(), 0);
    assert!(archive.cached_meetings().is_empty());
}

#[test]
fn error_display_and_settings_construction_do_not_touch_network() {
    let no_meetings = MeetingsError::NoMeetings {
        base_path: "/base".to_owned(),
    };
    assert_eq!(no_meetings.to_string(), "no TSGS3 meetings found at /base");

    let transport = MeetingsError::Transport(transport_error("offline"));
    let message = transport.to_string();
    assert!(message.contains("failed to list SA3 meetings"));
    assert!(message.contains("offline"));

    let sa3 = MeetingsError::Sa3(Sa3Error::InvalidMeeting("bad".to_owned()));
    assert!(sa3.to_string().contains("invalid meeting identifier"));

    // Building the native transport or an archive from settings validates
    // configuration only and opens no connection.
    let settings = settings_with("/custom/base", "127.0.0.1", 2121);
    let transport = transport_from_settings(&settings).unwrap();
    drop(transport);
    let archive = MeetingArchive::from_settings(settings).unwrap();
    assert!(archive.cached_meetings().is_empty());
    assert_eq!(archive.last_error(), None);
    assert_eq!(archive.settings().ftp_port, 2121);

    // Selection on a native-backed archive still uses no network.
    let selected = archive.select_meeting("130").unwrap();
    assert_eq!(selected.meeting.name, "TSGS3_130");
    assert_eq!(
        selected.meeting.docs_ftp_path,
        "/custom/base/TSGS3_130/Docs"
    );
    assert_eq!(
        selected.meeting.docs_https_url,
        "https://127.0.0.1/custom/base/TSGS3_130/Docs"
    );
}
