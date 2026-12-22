//! Offline portal fetch, snapshot/fetch-log and legacy import tests (P4-05).

use std::collections::VecDeque;
use std::fs;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use glue_core::config::{Config, SecretRef};
use glue_core::db;
use glue_stats::fetch::{
    fetch_meetings, fetch_meetings_with_connection, fetch_participants,
    fetch_participants_with_connection, import_legacy_raw_dir, wanted, FetchError,
    MeetingsFetchOptions, ParticipantsFetchOptions, PortalClient, PortalCredentials,
    PortalFetchService, PortalHttp, PortalHttpError, PortalHttpResponse, PortalSleeper,
    PortalTransport, DEFAULT_LOGIN_TIMEOUT, DEFAULT_POST_TIMEOUT, ENV_PASSWORD, ENV_USER,
    PARTICIPANTS_MAX_PAGES, URL_LOGIN, URL_MEETINGS, URL_PARTICIPANTS,
};
use glue_stats::schema::ensure_stats_schema;
use glue_stats::settings::{EnvMap, StatsPaths};
use glue_stats::snapshots::{
    count_fetch_log, count_fetch_log_for_key, get_latest_snapshot, latest_fetch_log, sha256_hex,
    snapshot_by_sha, SnapshotStore,
};
use serde_json::{json, Value};
use tempfile::tempdir;

fn memory_db() -> rusqlite::Connection {
    let mut conn = db::open_in_memory().unwrap();
    ensure_stats_schema(&mut conn).unwrap();
    conn
}

fn count_snapshots(conn: &rusqlite::Connection) -> i64 {
    conn.query_row("SELECT COUNT(*) FROM snapshot", [], |row| row.get(0))
        .unwrap()
}

fn count_snapshots_for_kind(conn: &rusqlite::Connection, kind: &str) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM snapshot WHERE kind = ?1",
        rusqlite::params![kind],
        |row| row.get(0),
    )
    .unwrap()
}

struct ScriptedTransport {
    responses: VecDeque<Result<Value, FetchError>>,
    calls: Vec<(String, Value)>,
    login_calls: usize,
    login_failure: Option<FetchError>,
}

impl ScriptedTransport {
    fn new(responses: Vec<Result<Value, FetchError>>) -> Self {
        Self {
            responses: responses.into(),
            calls: Vec::new(),
            login_calls: 0,
            login_failure: None,
        }
    }

    fn ok(responses: Vec<Value>) -> Self {
        Self::new(responses.into_iter().map(Ok).collect())
    }
}

impl PortalTransport for ScriptedTransport {
    fn login(&mut self) -> Result<(), FetchError> {
        self.login_calls += 1;
        match self.login_failure.take() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn post_json(&mut self, url: &str, body: &Value) -> Result<Value, FetchError> {
        self.calls.push((url.to_owned(), body.clone()));
        self.responses.pop_front().unwrap_or_else(|| {
            Err(FetchError::Transport {
                url: url.to_owned(),
                message: "no scripted response".to_owned(),
                retryable: false,
            })
        })
    }
}

#[derive(Debug, Clone)]
struct RecordedRequest {
    url: String,
    headers: Vec<(String, String)>,
    body: String,
    timeout: Duration,
}

#[derive(Clone)]
struct FakeHttp {
    responses: Arc<Mutex<VecDeque<Result<PortalHttpResponse, PortalHttpError>>>>,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
}

impl FakeHttp {
    fn new(responses: Vec<Result<PortalHttpResponse, PortalHttpError>>) -> Self {
        Self {
            responses: Arc::new(Mutex::new(responses.into())),
            requests: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl PortalHttp for FakeHttp {
    fn post(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &str,
        timeout: Duration,
    ) -> Result<PortalHttpResponse, PortalHttpError> {
        self.requests.lock().unwrap().push(RecordedRequest {
            url: url.to_owned(),
            headers: headers.to_vec(),
            body: body.to_owned(),
            timeout,
        });
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| {
                Err(PortalHttpError::Transport {
                    url: url.to_owned(),
                    message: "no scripted HTTP response".to_owned(),
                    retryable: false,
                })
            })
    }
}

#[derive(Clone, Default)]
struct RecordingSleeper {
    sleeps: Arc<Mutex<Vec<Duration>>>,
}

impl RecordingSleeper {
    fn durations(&self) -> Vec<Duration> {
        self.sleeps.lock().unwrap().clone()
    }
}

impl PortalSleeper for RecordingSleeper {
    fn sleep(&self, duration: Duration) {
        self.sleeps.lock().unwrap().push(duration);
    }
}

fn http_response(status: u16, headers: &[(&str, &str)], body: &str) -> PortalHttpResponse {
    PortalHttpResponse {
        status,
        headers: headers
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect(),
        body: body.to_owned(),
    }
}

fn meeting_json(id: i64, start: &str, title: &str) -> Value {
    json!({
        "Id": id,
        "StartDate": start,
        "ShortTitle": title,
    })
}

fn login_cookie_response(status: u16) -> PortalHttpResponse {
    http_response(
        status,
        &[("Set-Cookie", ".DOTNETNUKE=session; path=/; HttpOnly")],
        "",
    )
}

#[test]
fn credentials_resolve_env_file_and_redact() {
    let env = EnvMap::new()
        .with(ENV_USER, "env-user")
        .with(ENV_PASSWORD, "env-secret");
    let creds = PortalCredentials::from_env_map(&env).unwrap();
    assert_eq!(creds.username(), "env-user");
    let debug = format!("{creds:?}");
    assert!(!debug.contains("env-secret"));
    assert!(!debug.contains("env-user"));

    let dir = tempdir().unwrap();
    let secret_path = dir.path().join("password.txt");
    fs::write(&secret_path, "file-secret\r\n").unwrap();
    let env_user = EnvMap::new().with(ENV_USER, "env-user");
    let file_creds = PortalCredentials::from_sources(
        Some("flag-user"),
        &SecretRef::File {
            file: secret_path.clone(),
        },
        &env_user,
    )
    .unwrap();
    assert_eq!(file_creds.username(), "flag-user");
    let debug = format!("{file_creds:?}");
    assert!(!debug.contains("file-secret"));
    assert!(!debug.contains("flag-user"));

    let env_ref = PortalCredentials::from_sources(
        Some("flag-user"),
        &SecretRef::Env {
            env: ENV_PASSWORD.to_owned(),
        },
        &env,
    )
    .unwrap();
    assert_eq!(env_ref.username(), "flag-user");

    let err = PortalCredentials::from_env_map(&EnvMap::new()).unwrap_err();
    assert!(matches!(err, FetchError::Credentials(_)));
    assert!(err.to_string().contains(ENV_USER));

    let missing_pw = PortalCredentials::from_sources(
        Some("u"),
        &SecretRef::Env {
            env: ENV_PASSWORD.to_owned(),
        },
        &EnvMap::new(),
    )
    .unwrap_err();
    assert!(matches!(missing_pw, FetchError::Credentials(_)));
    assert!(missing_pw.to_string().contains(ENV_PASSWORD));

    let empty_pw = PortalCredentials::from_sources(
        Some("u"),
        &SecretRef::Env {
            env: ENV_PASSWORD.to_owned(),
        },
        &EnvMap::new().with(ENV_PASSWORD, "\n"),
    )
    .unwrap_err();
    assert!(matches!(empty_pw, FetchError::Credentials(_)));
    assert!(!empty_pw.to_string().contains("env-secret"));
}

#[test]
fn portal_login_extracts_cookie_and_posts_with_it() {
    for status in [200u16, 302u16] {
        let http = FakeHttp::new(vec![
            Ok(http_response(
                status,
                &[
                    ("Set-Cookie", "other=1; path=/"),
                    ("Set-Cookie", ".DOTNETNUKE=abc; path=/; HttpOnly"),
                    ("Set-Cookie", "noise=2, .dotnetnuke=def; HttpOnly"),
                ],
                "",
            )),
            Ok(http_response(200, &[], r#"[{"Id":1}]"#)),
        ]);
        let sleeper = RecordingSleeper::default();
        let creds = PortalCredentials::new("alice", "s3cr3t-pw").unwrap();
        let mut client = PortalClient::with_http(http.clone(), creds)
            .with_delay(Duration::from_millis(5))
            .with_sleeper(sleeper.clone());
        let debug = format!("{client:?}");
        assert!(!debug.contains("s3cr3t-pw"));
        assert!(!debug.contains("alice"));

        client.login().unwrap();
        let body = client
            .post_json(URL_MEETINGS, &json!({"probe": true}))
            .unwrap();
        assert_eq!(body, json!([{"Id": 1}]));

        let requests = http.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].url, URL_LOGIN);
        assert_eq!(requests[0].timeout, DEFAULT_LOGIN_TIMEOUT);
        let login_body: Value = serde_json::from_str(&requests[0].body).unwrap();
        assert_eq!(
            login_body,
            json!({"username": "alice", "password": "s3cr3t-pw"})
        );
        assert!(requests[0]
            .headers
            .iter()
            .all(|(name, _)| !name.eq_ignore_ascii_case("cookie")));

        assert_eq!(requests[1].url, URL_MEETINGS);
        assert_eq!(requests[1].timeout, DEFAULT_POST_TIMEOUT);
        let cookie = requests[1]
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("cookie"))
            .map(|(_, value)| value.as_str())
            .expect("cookie header");
        assert!(cookie.contains(".DOTNETNUKE=abc"));
        assert!(cookie.contains(".dotnetnuke=def"));
        assert!(!cookie.to_ascii_lowercase().contains("httponly"));
        assert_eq!(sleeper.durations(), vec![Duration::from_millis(5)]);
    }
}

#[test]
fn portal_login_errors_missing_cookie_and_bad_status() {
    let creds = PortalCredentials::new("u", "pw-should-not-leak").unwrap();
    let http = FakeHttp::new(vec![Ok(http_response(
        200,
        &[("Set-Cookie", "other=1; path=/")],
        "",
    ))]);
    let mut client = PortalClient::with_http(http, creds.clone());
    assert!(matches!(
        client.login().unwrap_err(),
        FetchError::MissingLoginCookie
    ));

    let http = FakeHttp::new(vec![Ok(http_response(500, &[], ""))]);
    let mut client = PortalClient::with_http(http.clone(), creds);
    let err = client.login().unwrap_err();
    assert!(matches!(err, FetchError::LoginFailed { status: 500 }));
    assert!(!err.to_string().contains("pw-should-not-leak"));
    assert_eq!(http.requests().len(), 1);
}

#[test]
fn post_retries_retryable_failures_with_backoff() {
    let creds = PortalCredentials::new("u", "pw").unwrap();
    let http = FakeHttp::new(vec![
        Ok(login_cookie_response(302)),
        Ok(http_response(503, &[], "")),
        Err(PortalHttpError::Transport {
            url: URL_MEETINGS.to_owned(),
            message: "timeout".to_owned(),
            retryable: true,
        }),
        Ok(http_response(200, &[], r#"{"ok":true}"#)),
    ]);
    let sleeper = RecordingSleeper::default();
    let mut client = PortalClient::with_http(http.clone(), creds)
        .with_delay(Duration::from_millis(10))
        .with_sleeper(sleeper.clone());
    client.login().unwrap();
    let result = client.post_json(URL_MEETINGS, &json!({"x": 1})).unwrap();
    assert_eq!(result, json!({"ok": true}));
    assert_eq!(http.requests().len(), 4);
    assert_eq!(
        sleeper.durations(),
        vec![
            Duration::from_millis(10),
            Duration::from_millis(20),
            Duration::from_millis(10)
        ]
    );
}

#[test]
fn post_non_retryable_failures_and_malformed_json_do_not_retry() {
    let creds = PortalCredentials::new("u", "pw").unwrap();

    let http = FakeHttp::new(vec![
        Ok(login_cookie_response(302)),
        Ok(http_response(401, &[], "unauthorized")),
    ]);
    let sleeper = RecordingSleeper::default();
    let mut client = PortalClient::with_http(http.clone(), creds.clone())
        .with_delay(Duration::from_millis(10))
        .with_sleeper(sleeper.clone());
    client.login().unwrap();
    let err = client.post_json(URL_MEETINGS, &json!({})).unwrap_err();
    assert!(matches!(err, FetchError::HttpStatus { status: 401, .. }));
    assert_eq!(http.requests().len(), 2);
    assert!(sleeper.durations().is_empty());

    let http = FakeHttp::new(vec![
        Ok(login_cookie_response(302)),
        Ok(http_response(200, &[], "not-json")),
    ]);
    let sleeper = RecordingSleeper::default();
    let mut client = PortalClient::with_http(http.clone(), creds.clone())
        .with_delay(Duration::from_millis(10))
        .with_sleeper(sleeper.clone());
    client.login().unwrap();
    let err = client.post_json(URL_MEETINGS, &json!({})).unwrap_err();
    assert!(matches!(err, FetchError::InvalidJson { .. }));
    assert_eq!(http.requests().len(), 2);
    assert!(sleeper.durations().is_empty());

    let http = FakeHttp::new(vec![
        Ok(login_cookie_response(302)),
        Err(PortalHttpError::Transport {
            url: URL_MEETINGS.to_owned(),
            message: "bad url".to_owned(),
            retryable: false,
        }),
    ]);
    let sleeper = RecordingSleeper::default();
    let mut client = PortalClient::with_http(http.clone(), creds)
        .with_delay(Duration::from_millis(10))
        .with_sleeper(sleeper.clone());
    client.login().unwrap();
    let err = client.post_json(URL_MEETINGS, &json!({})).unwrap_err();
    assert!(matches!(
        err,
        FetchError::Transport {
            retryable: false,
            ..
        }
    ));
    assert_eq!(http.requests().len(), 2);
    assert!(sleeper.durations().is_empty());
}

#[test]
fn post_retry_exhaustion_returns_last_status() {
    let creds = PortalCredentials::new("u", "pw").unwrap();
    let http = FakeHttp::new(vec![
        Ok(login_cookie_response(302)),
        Ok(http_response(500, &[], "")),
        Ok(http_response(502, &[], "")),
        Ok(http_response(503, &[], "")),
    ]);
    let sleeper = RecordingSleeper::default();
    let mut client = PortalClient::with_http(http.clone(), creds)
        .with_delay(Duration::from_millis(10))
        .with_sleeper(sleeper.clone());
    client.login().unwrap();
    let err = client.post_json(URL_MEETINGS, &json!({})).unwrap_err();
    assert!(matches!(err, FetchError::HttpStatus { status: 503, .. }));
    assert_eq!(http.requests().len(), 4);
    assert_eq!(
        sleeper.durations(),
        vec![Duration::from_millis(10), Duration::from_millis(20)]
    );
}

#[test]
fn meetings_paginate_normalize_merge_sort_and_write_atomically() {
    let dir = tempdir().unwrap();
    let raw = dir.path().join("raw");
    fs::create_dir_all(&raw).unwrap();
    let existing = json!([{
        "Id": -1,
        "StartDate": "2001-01-01 00:00:00",
        "ShortTitle": "Old"
    }]);
    fs::write(
        raw.join("meetings.json"),
        serde_json::to_vec(&existing).unwrap(),
    )
    .unwrap();

    let page = |range: std::ops::Range<i64>, date: &str| -> Value {
        Value::Array(
            range
                .map(|id| meeting_json(id, date, &format!("3GPPRAN{id}")))
                .collect(),
        )
    };
    let mut transport = ScriptedTransport::ok(vec![
        page(0..1000, "2024-01-01 00:00:00"),
        page(1000..2000, "2024-01-02 00:00:00"),
        page(2000..2500, "2024-01-03 00:00:00"),
    ]);
    let options = MeetingsFetchOptions {
        start: "2010-01-01".to_owned(),
        ..Default::default()
    };
    let report = fetch_meetings(&mut transport, &raw, &options).unwrap();
    assert_eq!(report.pages, 3);
    assert_eq!(report.fetched, 2500);
    assert_eq!(report.existing, 1);
    assert_eq!(report.entries, 2501);
    assert_eq!(report.merged, 2500);
    assert_eq!(report.skipped, 1);
    assert!(!report.truncated);
    assert_eq!(report.path, raw.join("meetings.json"));
    assert_eq!(report.snapshot_id, None);
    assert_eq!(transport.calls.len(), 3);

    for (index, (url, body)) in transport.calls.iter().enumerate() {
        assert_eq!(url, URL_MEETINGS);
        let req = &body["getMeetingsInput"];
        assert_eq!(req["StartRow"], json!(index * 1000));
        assert_eq!(req["ResultsPerPage"], json!(1000));
        assert_eq!(req["SortBy"], json!("Date"));
        assert_eq!(req["SortAscending"], json!("false"));
        assert_eq!(req["StartDate"], json!("2010-01-01 00:00:00"));
        assert_eq!(req["EndDate"], json!("2026-09-01 00:00:00"));
        assert_eq!(req["Tbs"], json!([369]));
        assert_eq!(req["IncludeChildTbs"], json!("true"));
        assert_eq!(req["IncludeNonTBMeetings"], json!("false"));
        assert_eq!(req["Reference"], json!(""));
        assert_eq!(req["Registered"], json!("false"));
    }

    let data: Vec<Value> =
        serde_json::from_slice(&fs::read(raw.join("meetings.json")).unwrap()).unwrap();
    assert_eq!(data.len(), 2501);
    assert_eq!(data.last().unwrap()["Id"], json!(-1));
    let dates: Vec<&str> = data
        .iter()
        .map(|meeting| meeting["StartDate"].as_str().unwrap())
        .collect();
    assert!(dates.windows(2).all(|window| window[0] >= window[1]));

    let mut names: Vec<String> = fs::read_dir(&raw)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, vec!["meetings.json".to_owned()]);
}

#[test]
fn meetings_merge_updates_existing_and_refresh_rebuilds() {
    let dir = tempdir().unwrap();
    let raw = dir.path().join("raw");
    fs::create_dir_all(&raw).unwrap();
    let existing = json!([
        {"Id": 1, "StartDate": "2020-01-01 00:00:00", "Title": "old"},
        {"Id": -1, "StartDate": "2001-01-01 00:00:00"}
    ]);
    fs::write(
        raw.join("meetings.json"),
        serde_json::to_vec(&existing).unwrap(),
    )
    .unwrap();

    let fetched = json!([
        {"Id": 1, "StartDate": "2024-05-01 00:00:00", "Title": "new"},
        {"Id": 2, "StartDate": "2024-06-01 00:00:00"}
    ]);
    let mut transport = ScriptedTransport::ok(vec![fetched]);
    let report = fetch_meetings(&mut transport, &raw, &MeetingsFetchOptions::default()).unwrap();
    assert_eq!(report.entries, 3);
    assert_eq!(report.existing, 2);
    assert_eq!(report.merged, 2);
    assert_eq!(report.skipped, 1);
    let data: Vec<Value> =
        serde_json::from_slice(&fs::read(raw.join("meetings.json")).unwrap()).unwrap();
    assert_eq!(data.len(), 3);
    assert_eq!(data[0]["Id"], json!(2));
    assert_eq!(data[1]["Id"], json!(1));
    assert_eq!(data[1]["Title"], json!("new"));
    assert_eq!(data[2]["Id"], json!(-1));

    let mut transport =
        ScriptedTransport::ok(vec![json!([{"Id": 3, "StartDate": "2025-01-01 00:00:00"}])]);
    let options = MeetingsFetchOptions {
        refresh: true,
        ..Default::default()
    };
    let report = fetch_meetings(&mut transport, &raw, &options).unwrap();
    assert_eq!(report.existing, 0);
    assert_eq!(report.entries, 1);
    assert_eq!(report.skipped, 0);
    let data: Vec<Value> =
        serde_json::from_slice(&fs::read(raw.join("meetings.json")).unwrap()).unwrap();
    assert_eq!(
        data,
        vec![json!({"Id": 3, "StartDate": "2025-01-01 00:00:00"})]
    );
}

#[test]
fn meetings_reject_malformed_portal_payloads() {
    let dir = tempdir().unwrap();
    let raw = dir.path().join("raw");

    let mut transport = ScriptedTransport::ok(vec![json!({"not": "an array"})]);
    let err = fetch_meetings(&mut transport, &raw, &MeetingsFetchOptions::default()).unwrap_err();
    assert!(matches!(err, FetchError::InvalidPortalData { .. }));
    assert!(!raw.join("meetings.json").exists());

    let mut transport = ScriptedTransport::ok(vec![json!([{"StartDate": "2024-01-01"}])]);
    let err = fetch_meetings(&mut transport, &raw, &MeetingsFetchOptions::default()).unwrap_err();
    assert!(matches!(err, FetchError::InvalidPortalData { .. }));
    assert!(!raw.join("meetings.json").exists());
}

#[test]
fn meetings_snapshots_dedupe_and_fetch_log_records_errors() {
    let dir = tempdir().unwrap();
    let raw = dir.path().join("raw");
    let conn = memory_db();
    let page = json!([{"Id": 1, "StartDate": "2024-01-01 00:00:00"}]);
    let options = MeetingsFetchOptions::default();

    let mut transport = ScriptedTransport::ok(vec![page.clone()]);
    let first = fetch_meetings_with_connection(&mut transport, &conn, &raw, &options).unwrap();
    let first_id = first.snapshot_id.unwrap();
    assert!(!first.snapshot_deduplicated);
    assert!(first.fetch_log_id.is_some());
    let file_bytes = fs::read(raw.join("meetings.json")).unwrap();
    let snapshot = get_latest_snapshot(&conn, "meetings", "meetings")
        .unwrap()
        .unwrap();
    assert_eq!(snapshot.id, first_id);
    assert_eq!(snapshot.body.as_bytes(), file_bytes.as_slice());
    assert_eq!(snapshot.sha256, sha256_hex(&file_bytes));
    assert!(!snapshot.fetched_at.is_empty());
    let log = latest_fetch_log(&conn, "meetings", "meetings")
        .unwrap()
        .unwrap();
    assert_eq!(log.status, "ok");
    assert!(log.note.unwrap().contains("pages=1"));
    assert_eq!(
        count_fetch_log_for_key(&conn, "meetings", "meetings").unwrap(),
        1
    );

    let mut transport = ScriptedTransport::ok(vec![page.clone()]);
    let second = fetch_meetings_with_connection(&mut transport, &conn, &raw, &options).unwrap();
    assert_eq!(second.snapshot_id, Some(first_id));
    assert!(second.snapshot_deduplicated);
    assert_eq!(count_snapshots(&conn), 1);
    assert_eq!(
        count_fetch_log_for_key(&conn, "meetings", "meetings").unwrap(),
        2
    );

    let changed = json!([{"Id": 2, "StartDate": "2024-02-01 00:00:00"}]);
    let mut transport = ScriptedTransport::ok(vec![changed]);
    let third = fetch_meetings_with_connection(&mut transport, &conn, &raw, &options).unwrap();
    assert_ne!(third.snapshot_id, Some(first_id));
    assert!(!third.snapshot_deduplicated);
    assert_eq!(count_snapshots(&conn), 2);
    assert_eq!(
        count_fetch_log_for_key(&conn, "meetings", "meetings").unwrap(),
        3
    );

    let before = fs::read(raw.join("meetings.json")).unwrap();
    let mut transport = ScriptedTransport::new(vec![Err(FetchError::HttpStatus {
        url: URL_MEETINGS.to_owned(),
        status: 503,
    })]);
    let err = fetch_meetings_with_connection(&mut transport, &conn, &raw, &options).unwrap_err();
    assert!(matches!(err, FetchError::HttpStatus { status: 503, .. }));
    assert_eq!(fs::read(raw.join("meetings.json")).unwrap(), before);
    assert_eq!(count_snapshots(&conn), 2);
    let log = latest_fetch_log(&conn, "meetings", "meetings")
        .unwrap()
        .unwrap();
    assert_eq!(log.status, "error");
    assert!(log.note.unwrap().contains("503"));
    assert_eq!(
        count_fetch_log_for_key(&conn, "meetings", "meetings").unwrap(),
        4
    );

    fs::write(raw.join("meetings.json"), b"{not json").unwrap();
    let mut transport = ScriptedTransport::ok(vec![page]);
    let err = fetch_meetings_with_connection(&mut transport, &conn, &raw, &options).unwrap_err();
    assert!(matches!(err, FetchError::MalformedJson { .. }));
    assert_eq!(fs::read(raw.join("meetings.json")).unwrap(), b"{not json");
    assert_eq!(
        latest_fetch_log(&conn, "meetings", "meetings")
            .unwrap()
            .unwrap()
            .status,
        "error"
    );
}

#[test]
fn participants_filter_paginate_skip_refresh_and_snapshot() {
    let dir = tempdir().unwrap();
    let raw = dir.path().join("raw");
    fs::create_dir_all(&raw).unwrap();
    let meetings = json!([
        {"Id": 1, "ShortTitle": "3GPP RAN#1", "Status": "Scheduled"},
        {"Id": 2, "ShortTitle": "3GPP SA#2"},
        {"Id": 3, "ShortTitle": "CT#3", "Status": "Cancelled"},
        {"Id": 4, "ShortTitle": "3GPP RAN#4", "Status": "Cancelled"},
        {"Id": 5, "ShortTitle": "Other Group"},
        {"Id": 6, "ShortTitle": "RAN#6", "Status": "Cancelled"}
    ]);
    fs::write(
        raw.join("meetings.json"),
        serde_json::to_vec(&meetings).unwrap(),
    )
    .unwrap();
    let conn = memory_db();
    let mut transport = ScriptedTransport::ok(vec![
        json!([{"ParticipantId": 11}]),
        json!([{"ParticipantId": 21}]),
    ]);
    let options = ParticipantsFetchOptions::default();
    let report = fetch_participants_with_connection(&mut transport, &conn, &raw, &options).unwrap();
    assert_eq!(report.written, 2);
    assert_eq!(report.skipped, 0);
    assert_eq!(report.truncated, 0);
    assert_eq!(report.written_ids, vec!["1", "2"]);
    assert_eq!(report.pages, 2);
    assert_eq!(report.pages_by_meeting.get("1"), Some(&1));
    assert_eq!(report.pages_by_meeting.get("2"), Some(&1));
    assert_eq!(transport.calls.len(), 2);
    assert_eq!(transport.calls[0].0, URL_PARTICIPANTS);
    let req = &transport.calls[0].1["getParticipantsInput"];
    assert_eq!(req["MeetingId"], json!("1"));
    assert_eq!(req["ResultsPerPage"], json!(1000));
    assert_eq!(req["StartRow"], json!(0));
    assert_eq!(req["PresenceType"], json!("null"));
    assert_eq!(req["PresenceStatus"], json!("null"));
    assert_eq!(req["Role"], json!("null"));
    assert_eq!(
        transport.calls[1].1["getParticipantsInput"]["MeetingId"],
        json!("2")
    );
    assert!(raw.join("part_1.json").is_file());
    assert!(raw.join("part_2.json").is_file());
    assert!(!raw.join("part_3.json").exists());
    assert!(!raw.join("part_4.json").exists());
    assert!(!raw.join("part_5.json").exists());
    assert!(!raw.join("part_6.json").exists());
    let part1: Value = serde_json::from_slice(&fs::read(raw.join("part_1.json")).unwrap()).unwrap();
    assert_eq!(part1, json!([{"ParticipantId": 11}]));
    let snapshot = get_latest_snapshot(&conn, "participants", "1")
        .unwrap()
        .unwrap();
    assert_eq!(
        snapshot.body.as_bytes(),
        fs::read(raw.join("part_1.json")).unwrap().as_slice()
    );
    assert_eq!(
        latest_fetch_log(&conn, "participants", "1")
            .unwrap()
            .unwrap()
            .status,
        "ok"
    );
    assert_eq!(
        count_fetch_log_for_key(&conn, "participants", "1").unwrap(),
        1
    );

    let mut transport = ScriptedTransport::ok(vec![]);
    let report = fetch_participants_with_connection(&mut transport, &conn, &raw, &options).unwrap();
    assert_eq!(report.written, 0);
    assert_eq!(report.skipped, 2);
    assert_eq!(report.skipped_ids, vec!["1", "2"]);
    assert!(transport.calls.is_empty());
    assert_eq!(
        latest_fetch_log(&conn, "participants", "1")
            .unwrap()
            .unwrap()
            .status,
        "skip"
    );

    let mut transport = ScriptedTransport::ok(vec![
        json!([{"ParticipantId": 11}]),
        json!([{"ParticipantId": 22}]),
    ]);
    let refresh = ParticipantsFetchOptions {
        refresh: true,
        include_all: false,
    };
    let report = fetch_participants_with_connection(&mut transport, &conn, &raw, &refresh).unwrap();
    assert_eq!(report.written, 2);
    assert_eq!(report.snapshots_deduplicated, 1);
    assert_eq!(report.snapshots_written, 1);
    let part2: Value = serde_json::from_slice(&fs::read(raw.join("part_2.json")).unwrap()).unwrap();
    assert_eq!(part2, json!([{"ParticipantId": 22}]));
    assert_eq!(
        get_latest_snapshot(&conn, "participants", "1")
            .unwrap()
            .unwrap()
            .id,
        snapshot.id
    );
}

#[test]
fn participants_include_all_includes_cancelled_and_other_groups() {
    let dir = tempdir().unwrap();
    let raw = dir.path().join("raw");
    fs::create_dir_all(&raw).unwrap();
    let meetings = json!([
        {"Id": 4, "ShortTitle": "3GPP RAN#4", "Status": "Cancelled"},
        {"Id": 5, "ShortTitle": "Other Group"}
    ]);
    fs::write(
        raw.join("meetings.json"),
        serde_json::to_vec(&meetings).unwrap(),
    )
    .unwrap();
    let mut transport = ScriptedTransport::ok(vec![json!([1]), json!([2])]);
    let options = ParticipantsFetchOptions {
        include_all: true,
        refresh: false,
    };
    let report = fetch_participants(&mut transport, &raw, &options).unwrap();
    assert_eq!(report.written, 2);
    assert_eq!(report.written_ids, vec!["4", "5"]);
    assert!(wanted(
        &json!({"ShortTitle": "Other", "Status": "Cancelled"}),
        true
    ));
    assert!(!wanted(&json!({"ShortTitle": "Other"}), false));
    assert!(wanted(&json!({"ShortTitle": "3GPP SA#1"}), false));
}

#[test]
fn participants_missing_or_malformed_meetings_file_is_typed() {
    let dir = tempdir().unwrap();
    let raw = dir.path().join("raw");
    fs::create_dir_all(&raw).unwrap();
    let conn = memory_db();
    let mut transport = ScriptedTransport::ok(vec![]);
    let err = fetch_participants_with_connection(
        &mut transport,
        &conn,
        &raw,
        &ParticipantsFetchOptions::default(),
    )
    .unwrap_err();
    assert!(matches!(err, FetchError::MissingRawFile { .. }));
    assert!(transport.calls.is_empty());
    let log = latest_fetch_log(&conn, "participants", "meetings.json")
        .unwrap()
        .unwrap();
    assert_eq!(log.status, "error");

    fs::write(raw.join("meetings.json"), b"not-json").unwrap();
    let mut transport = ScriptedTransport::ok(vec![]);
    let err =
        fetch_participants(&mut transport, &raw, &ParticipantsFetchOptions::default()).unwrap_err();
    assert!(matches!(err, FetchError::MalformedJson { .. }));
    assert!(transport.calls.is_empty());
}

#[test]
fn participants_truncation_reports_full_max_pages() {
    let dir = tempdir().unwrap();
    let raw = dir.path().join("raw");
    fs::create_dir_all(&raw).unwrap();
    let meetings = json!([{"Id": 9, "ShortTitle": "RAN#9"}]);
    fs::write(
        raw.join("meetings.json"),
        serde_json::to_vec(&meetings).unwrap(),
    )
    .unwrap();
    let responses = (0..PARTICIPANTS_MAX_PAGES)
        .map(|_| Ok(Value::Array(vec![Value::Null; 1000])))
        .collect();
    let mut transport = ScriptedTransport::new(responses);
    let report =
        fetch_participants(&mut transport, &raw, &ParticipantsFetchOptions::default()).unwrap();
    assert_eq!(report.written, 1);
    assert_eq!(report.truncated, 1);
    assert_eq!(report.truncated_ids, vec!["9"]);
    assert_eq!(report.pages, 50);
    assert_eq!(report.pages_by_meeting.get("9"), Some(&50));
    let data: Vec<Value> =
        serde_json::from_slice(&fs::read(raw.join("part_9.json")).unwrap()).unwrap();
    assert_eq!(data.len(), 50_000);
    assert_eq!(transport.calls.len(), 50);
}

#[test]
fn participants_malformed_portal_response_preserves_existing_file() {
    let dir = tempdir().unwrap();
    let raw = dir.path().join("raw");
    fs::create_dir_all(&raw).unwrap();
    let meetings = json!([{"Id": 1, "ShortTitle": "RAN#1"}]);
    fs::write(
        raw.join("meetings.json"),
        serde_json::to_vec(&meetings).unwrap(),
    )
    .unwrap();
    fs::write(raw.join("part_1.json"), b"[{\"old\":true}]").unwrap();
    let conn = memory_db();
    let mut transport = ScriptedTransport::ok(vec![json!({"not": "an array"})]);
    let options = ParticipantsFetchOptions {
        include_all: false,
        refresh: true,
    };
    let err =
        fetch_participants_with_connection(&mut transport, &conn, &raw, &options).unwrap_err();
    assert!(matches!(err, FetchError::InvalidPortalData { .. }));
    assert_eq!(
        fs::read(raw.join("part_1.json")).unwrap(),
        b"[{\"old\":true}]"
    );
    assert_eq!(count_snapshots(&conn), 0);
    assert_eq!(
        latest_fetch_log(&conn, "participants", "1")
            .unwrap()
            .unwrap()
            .status,
        "error"
    );
}

#[test]
fn participants_failure_keeps_old_file_and_records_error() {
    let dir = tempdir().unwrap();
    let raw = dir.path().join("raw");
    fs::create_dir_all(&raw).unwrap();
    let meetings = json!([
        {"Id": 1, "ShortTitle": "RAN#1"},
        {"Id": 2, "ShortTitle": "SA#2"}
    ]);
    fs::write(
        raw.join("meetings.json"),
        serde_json::to_vec(&meetings).unwrap(),
    )
    .unwrap();
    fs::write(raw.join("part_2.json"), b"[{\"old\":true}]").unwrap();
    let conn = memory_db();
    let mut transport = ScriptedTransport::new(vec![
        Ok(json!([{"ParticipantId": 1}])),
        Err(FetchError::HttpStatus {
            url: URL_PARTICIPANTS.to_owned(),
            status: 500,
        }),
    ]);
    let options = ParticipantsFetchOptions {
        include_all: false,
        refresh: true,
    };
    let err =
        fetch_participants_with_connection(&mut transport, &conn, &raw, &options).unwrap_err();
    assert!(matches!(err, FetchError::HttpStatus { status: 500, .. }));
    assert!(raw.join("part_1.json").is_file());
    assert_eq!(
        fs::read(raw.join("part_2.json")).unwrap(),
        b"[{\"old\":true}]"
    );
    assert_eq!(count_snapshots_for_kind(&conn, "participants"), 1);
    let log = latest_fetch_log(&conn, "participants", "2")
        .unwrap()
        .unwrap();
    assert_eq!(log.status, "error");
    assert!(log.note.unwrap().contains("500"));
    let mut names: Vec<String> = fs::read_dir(&raw)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec![
            "meetings.json".to_owned(),
            "part_1.json".to_owned(),
            "part_2.json".to_owned()
        ]
    );
}

#[test]
fn import_legacy_raw_dir_is_idempotent_and_read_only() {
    let dir = tempdir().unwrap();
    let raw = dir.path().join("raw");
    fs::create_dir_all(&raw).unwrap();
    let meetings_bytes = br#"[{"Id":2},{"Id":10}]"#.to_vec();
    let part10 = br#"[{"ParticipantId":100}]"#.to_vec();
    let part2 = br#"[{"ParticipantId":20}]"#.to_vec();
    fs::write(raw.join("meetings.json"), &meetings_bytes).unwrap();
    fs::write(raw.join("part_10.json"), &part10).unwrap();
    fs::write(raw.join("part_2.json"), &part2).unwrap();
    fs::write(raw.join("part_extra.json"), b"[]").unwrap();
    fs::write(raw.join("other.json"), b"{}").unwrap();
    let conn = memory_db();

    let report = import_legacy_raw_dir(&conn, &raw).unwrap();
    assert!(!report.raw_dir_missing);
    assert!(report.meetings_imported);
    assert_eq!(report.participants_imported, 2);
    assert_eq!(report.participant_keys, vec!["2", "10"]);
    assert_eq!(report.snapshots_inserted, 3);
    assert_eq!(report.snapshots_deduplicated, 0);
    assert_eq!(report.fetch_logs_recorded, 3);
    let snapshot = get_latest_snapshot(&conn, "meetings", "meetings")
        .unwrap()
        .unwrap();
    assert_eq!(snapshot.body.as_bytes(), meetings_bytes.as_slice());
    assert_eq!(
        get_latest_snapshot(&conn, "participants", "2")
            .unwrap()
            .unwrap()
            .body
            .as_bytes(),
        part2.as_slice()
    );
    assert_eq!(
        get_latest_snapshot(&conn, "participants", "10")
            .unwrap()
            .unwrap()
            .body
            .as_bytes(),
        part10.as_slice()
    );
    assert_eq!(count_fetch_log(&conn).unwrap(), 3);
    let log = latest_fetch_log(&conn, "meetings", "meetings")
        .unwrap()
        .unwrap();
    assert_eq!(log.status, "ok");
    assert_eq!(log.note.as_deref(), Some("legacy-import"));
    assert_eq!(fs::read(raw.join("meetings.json")).unwrap(), meetings_bytes);
    assert_eq!(fs::read(raw.join("part_2.json")).unwrap(), part2);
    assert_eq!(fs::read(raw.join("part_10.json")).unwrap(), part10);

    let report = import_legacy_raw_dir(&conn, &raw).unwrap();
    assert_eq!(report.snapshots_inserted, 0);
    assert_eq!(report.snapshots_deduplicated, 3);
    assert_eq!(report.fetch_logs_recorded, 0);
    assert_eq!(count_snapshots(&conn), 3);
    assert_eq!(count_fetch_log(&conn).unwrap(), 3);

    let part2_changed = br#"[{"ParticipantId":21}]"#.to_vec();
    fs::write(raw.join("part_2.json"), &part2_changed).unwrap();
    let report = import_legacy_raw_dir(&conn, &raw).unwrap();
    assert_eq!(report.snapshots_inserted, 1);
    assert_eq!(report.snapshots_deduplicated, 2);
    assert_eq!(report.fetch_logs_recorded, 1);
    assert_eq!(count_snapshots(&conn), 4);
    assert_eq!(count_fetch_log(&conn).unwrap(), 4);
    let latest = get_latest_snapshot(&conn, "participants", "2")
        .unwrap()
        .unwrap();
    assert_eq!(latest.body.as_bytes(), part2_changed.as_slice());
    assert!(
        snapshot_by_sha(&conn, "participants", "2", &sha256_hex(&part2))
            .unwrap()
            .is_some()
    );
}

#[test]
fn import_missing_or_non_directory_raw_dir_is_typed() {
    let dir = tempdir().unwrap();
    let conn = memory_db();
    let missing = dir.path().join("missing");
    let report = import_legacy_raw_dir(&conn, &missing).unwrap();
    assert!(report.raw_dir_missing);
    assert_eq!(report.raw_dir, missing);
    assert_eq!(report.snapshots_inserted, 0);

    let file = dir.path().join("file");
    fs::write(&file, b"x").unwrap();
    let err = import_legacy_raw_dir(&conn, &file).unwrap_err();
    assert!(matches!(err, FetchError::NotDirectory { .. }));

    let raw = dir.path().join("raw");
    fs::create_dir_all(&raw).unwrap();
    fs::write(raw.join("meetings.json"), [0xff, 0xfe]).unwrap();
    let err = import_legacy_raw_dir(&conn, &raw).unwrap_err();
    assert!(matches!(err, FetchError::Fs(_)));
}

#[test]
fn portal_fetch_service_uses_stats_paths_and_persists_snapshots() {
    let dir = tempdir().unwrap();
    let state = dir.path().join("state");
    let internal = dir.path().join("internal.sock");
    let toml = format!(
        "role = \"stats\"\nstate_dir = \"{}\"\ninternal_listener = \"{}\"\n",
        state.display(),
        internal.display()
    );
    let config = Config::from_toml_str(&toml).unwrap();
    let paths = StatsPaths::from_config_and_env(&config, &EnvMap::new());
    let transport = ScriptedTransport::ok(vec![
        json!([{
            "Id": 1,
            "ShortTitle": "3GPP RAN#1",
            "StartDate": "2024-01-01 00:00:00"
        }]),
        json!([{"ParticipantId": 7}]),
    ]);
    let mut service = PortalFetchService::from_paths(transport, &paths).unwrap();
    let (meetings, participants) = service
        .fetch_all(
            &MeetingsFetchOptions {
                start: "2010-01-01".to_owned(),
                ..Default::default()
            },
            &ParticipantsFetchOptions::default(),
        )
        .unwrap();
    assert_eq!(service.client().login_calls, 1);
    assert_eq!(meetings.entries, 1);
    assert_eq!(participants.written, 1);
    assert!(paths.snapshots_dir.join("meetings.json").is_file());
    assert!(paths.snapshots_dir.join("part_1.json").is_file());
    let store = SnapshotStore::open(&paths.database_path).unwrap();
    assert_eq!(
        store
            .get_latest_snapshot("meetings", "meetings")
            .unwrap()
            .unwrap()
            .body,
        fs::read_to_string(paths.snapshots_dir.join("meetings.json")).unwrap()
    );
    assert_eq!(
        store
            .get_latest_snapshot("participants", "1")
            .unwrap()
            .unwrap()
            .body,
        fs::read_to_string(paths.snapshots_dir.join("part_1.json")).unwrap()
    );
    assert_eq!(store.count_fetch_log().unwrap(), 2);
}
