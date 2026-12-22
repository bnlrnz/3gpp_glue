//! Offline integration tests for the supervisor internal mail occurrence
//! cursor API and session central-mail client wiring (S7-21).
//!
//! All fixtures are temporary synthetic data; no network, real services or
//! real mail are used.

use std::fs;
use std::path::Path;

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use glue_core::config::{Config, Role};
use glue_meetings::folder::MeetingFolder;
use glue_meetings::mail::blobs::sha256_hex;
use glue_meetings::mail::service::CentralMailService;
use glue_meetings::mail::sources::{add_source, MailSourceInput, MailSourceKind};
use glue_meetings::mail::store::{CentralMailStore, NewCentralMessage, NewMailTag, StoredMessage};
use glue_meetings::policy::find_meeting_tags;
use glue_web::{build_role_app, build_role_app_with_supervisor_and_mail, RoleApp};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tempfile::{tempdir, TempDir};
use tower::ServiceExt;

const BASE_TIME: &str = "2026-10-12T09:00:00Z";

// ---------------------------------------------------------------------------
// Fixture
// ---------------------------------------------------------------------------

struct TestEnv {
    _dir: TempDir,
    service: CentralMailService,
    app: RoleApp,
}

fn supervisor_config(state_dir: &Path, internal: &Path, public: &Path) -> Config {
    fs::create_dir_all(state_dir).expect("state dir");
    if let Some(parent) = internal.parent() {
        fs::create_dir_all(parent).expect("run dir");
    }
    let toml = format!(
        "role = \"meetings-supervisor\"\nstate_dir = \"{}\"\ninternal_listener = \"{}\"\npublic_listener = \"{}\"\n[meetings]\nmail_scan_interval_secs = 60\n",
        state_dir.display(),
        internal.display(),
        public.display(),
    );
    Config::from_toml_str(&toml).expect("valid supervisor config")
}

impl TestEnv {
    fn new() -> Self {
        let dir = tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();
        let state_dir = root.join("state");
        let internal = root.join("run/internal.sock");
        let public = root.join("run/public.sock");
        let config = supervisor_config(&state_dir, &internal, &public);
        let service = CentralMailService::from_config(&config)
            .expect("central mail service from config")
            .with_clock(|| BASE_TIME.to_owned());
        let app = build_role_app_with_supervisor_and_mail(config, None, Some(service.clone()))
            .expect("build supervisor app with mail service");
        Self {
            _dir: dir,
            service,
            app,
        }
    }

    fn router(&self) -> &Router {
        &self.app.internal
    }

    fn store(&self) -> &CentralMailStore {
        self.service.store()
    }

    fn add_source(&self, name: &str, kind: MailSourceKind, enabled: bool) {
        add_source(
            self.store(),
            &MailSourceInput::new(name, kind, format!("/synthetic/mail/{name}.source"))
                .with_enabled(enabled),
            BASE_TIME,
        )
        .expect("add source");
    }

    fn insert_message(
        &self,
        source_name: &str,
        file_key: &str,
        message_key: &str,
        message_id: &str,
        subject: &str,
        body: &str,
    ) -> StoredMessage {
        let raw = format!(
            "From: Alice Example <alice@test.invalid>\n\
             To: Delegates <delegates@example.invalid>\n\
             Subject: {subject}\n\
             Date: Mon, 12 Oct 2026 09:00:00 +0000\n\
             Message-ID: <{message_id}>\n\
             MIME-Version: 1.0\n\
             Content-Type: text/plain; charset=utf-8\n\
             \n\
             {body}\n"
        )
        .into_bytes();
        let raw_sha256 = sha256_hex(&raw);
        let tags = find_meeting_tags(subject)
            .into_iter()
            .enumerate()
            .map(|(ordinal, found)| {
                NewMailTag::new(found.raw, found.canonical, ordinal, ordinal == 0)
            })
            .collect();
        let message = NewCentralMessage {
            raw_bytes: raw,
            raw_sha256,
            body_text: Some(body.to_owned()),
            body_sha256: None,
            message_id: Some(message_id.to_owned()),
            subject: Some(subject.to_owned()),
            normalized_subject: Some(subject.to_ascii_lowercase()),
            from_addr: Some("Alice Example <alice@test.invalid>".to_owned()),
            to_addrs: Some("Delegates <delegates@example.invalid>".to_owned()),
            cc_addrs: Some(String::new()),
            date_utc: Some("2026-10-12T09:00:00.000000Z".to_owned()),
            references: Vec::new(),
            in_reply_to: None,
            parse_status: "ok".to_owned(),
            tags,
            source_name: source_name.to_owned(),
            file_key: file_key.to_owned(),
            message_key: Some(message_key.to_owned()),
            discovered_at: BASE_TIME.to_owned(),
            ingested_at: BASE_TIME.to_owned(),
        };
        self.store()
            .insert_message(message)
            .expect("insert message")
    }
}

fn seeded_env() -> TestEnv {
    let env = TestEnv::new();
    env.add_source("source-a", MailSourceKind::Mbox, true);
    env.add_source("source-b", MailSourceKind::Eml, true);
    env.add_source("source-c", MailSourceKind::Mbox, false);

    // Occurrence seq 1: first detected tag is accepted.
    let first = env.insert_message(
        "source-a",
        "a.mbox",
        "a.mbox@0",
        "m1@test.invalid",
        "[SA3#130] [SA2#5] First accepted",
        "Body m1 synthetic content.",
    );
    assert_eq!(first.occurrence_seq, 1);
    // Occurrence seq 2: accepted tag appears later.
    let later = env.insert_message(
        "source-a",
        "a.mbox",
        "a.mbox@1",
        "m2@test.invalid",
        "[SA2#5] [SA3#130] Later accepted",
        "Body m2 synthetic content.",
    );
    assert_eq!(later.occurrence_seq, 2);
    // Occurrence seq 3: enabled second source.
    let source_b = env.insert_message(
        "source-b",
        "b.eml",
        "b.eml",
        "m3@test.invalid",
        "[SA3#130] Source B",
        "Body m3 synthetic content.",
    );
    assert_eq!(source_b.occurrence_seq, 3);
    // Occurrence seq 4: untagged, never matched by a tag query.
    let untagged = env.insert_message(
        "source-b",
        "b.eml",
        "b.eml@untagged",
        "m4@test.invalid",
        "Untagged synthetic lunch",
        "Body m4 synthetic content.",
    );
    assert_eq!(untagged.occurrence_seq, 4);
    // Occurrence seq 5: disabled source still present in central store.
    let disabled = env.insert_message(
        "source-c",
        "c.mbox",
        "c.mbox@0",
        "m5@test.invalid",
        "[SA3#130] Disabled source",
        "Body m5 synthetic content.",
    );
    assert_eq!(disabled.occurrence_seq, 5);
    env
}

async fn send(router: &Router, request: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let response = router
        .clone()
        .oneshot(request)
        .await
        .expect("router request");
    let status = response.status();
    let headers = response.headers().clone();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("collect body")
        .to_bytes()
        .to_vec();
    (status, headers, body)
}

fn get(path: &str) -> Request<Body> {
    Request::builder()
        .method("GET")
        .uri(path)
        .body(Body::empty())
        .expect("GET request")
}

async fn get_json(env: &TestEnv, path: &str) -> (StatusCode, Value) {
    let (status, _, body) = send(env.router(), get(path)).await;
    let value: Value = serde_json::from_slice(&body)
        .unwrap_or_else(|error| panic!("invalid JSON for {path}: {error}; body={body:?}"));
    (status, value)
}

fn occurrence_seqs(value: &Value) -> Vec<i64> {
    value["occurrences"]
        .as_array()
        .expect("occurrences array")
        .iter()
        .map(|item| item["occurrence"]["seq"].as_i64().expect("occurrence seq"))
        .collect()
}

fn assert_invalid_query(status: StatusCode, body: &Value) {
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let object = body.as_object().expect("error object");
    assert_eq!(object.len(), 2, "error body must only have error/message");
    assert_eq!(body["error"], "invalid_query");
    assert!(body["message"].is_string());
}

// ---------------------------------------------------------------------------
// Occurrence endpoint semantics
// ---------------------------------------------------------------------------

#[tokio::test]
async fn occurrences_first_only_vs_any_tag_pagination_and_no_raw_bytes() {
    let env = seeded_env();

    // first_only=true: matches only occurrences whose matching tag is first.
    let (status, first_only) = get_json(
        &env,
        "/internal/v1/meetings/mail/occurrences?tag=SA3%23130&first_only=true",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(first_only["count"], 3);
    assert_eq!(first_only["limit"], 100);
    assert_eq!(first_only["after"], 0);
    assert_eq!(first_only["next_after"], 5);
    assert_eq!(first_only["has_more"], false);
    assert_eq!(occurrence_seqs(&first_only), vec![1, 3, 5]);

    // List entries contain metadata only: no raw MIME or body bytes/fields.
    let first_item = &first_only["occurrences"][0];
    let item_object = first_item.as_object().expect("item object");
    assert_eq!(item_object.len(), 2);
    assert!(first_item.get("occurrence").is_some());
    assert!(first_item.get("message").is_some());
    let message_object = first_item["message"].as_object().expect("message object");
    for forbidden in ["raw", "raw_bytes", "body", "body_text", "raw_mime"] {
        assert!(
            !message_object.contains_key(forbidden),
            "list response must not include {forbidden}"
        );
    }
    assert_eq!(first_item["occurrence"]["source_name"], "source-a");
    assert_eq!(first_item["message"]["message_id"], "m1@test.invalid");
    assert_eq!(first_item["message"]["parse_status"], "ok");
    let rendered = first_only.to_string();
    assert!(!rendered.contains("Body m1 synthetic content"));
    assert!(!rendered.contains("Body m2 synthetic content"));

    // first_only=false: any detected tag matches, so m2 is included too.
    let (status, any_tag) = get_json(
        &env,
        "/internal/v1/meetings/mail/occurrences?tag=SA3%23130&first_only=false",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(any_tag["count"], 4);
    assert_eq!(any_tag["next_after"], 5);
    assert_eq!(any_tag["has_more"], false);
    assert_eq!(occurrence_seqs(&any_tag), vec![1, 2, 3, 5]);
    // Untagged message (occurrence 4) never matches.
    assert!(!occurrence_seqs(&any_tag).contains(&4));

    // Lowercase tag is canonicalized; default first_only is false.
    let (status, lower_default) =
        get_json(&env, "/internal/v1/meetings/mail/occurrences?tag=sa3%23130").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(occurrence_seqs(&lower_default), vec![1, 2, 3, 5]);

    // after cursor: strictly greater occurrence sequence.
    let (status, after_one) = get_json(
        &env,
        "/internal/v1/meetings/mail/occurrences?tag=SA3%23130&first_only=false&after=1",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(after_one["after"], 1);
    assert_eq!(occurrence_seqs(&after_one), vec![2, 3, 5]);
    let (status, after_three) = get_json(
        &env,
        "/internal/v1/meetings/mail/occurrences?tag=SA3%23130&first_only=false&after=3",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(occurrence_seqs(&after_three), vec![5]);
    let (status, after_end) = get_json(
        &env,
        "/internal/v1/meetings/mail/occurrences?tag=SA3%23130&first_only=false&after=5",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(after_end["count"], 0);
    assert_eq!(after_end["after"], 5);
    assert_eq!(after_end["next_after"], 5);
    assert_eq!(after_end["has_more"], false);

    // Pagination with limit=1 across all matching occurrences.
    let mut cursor = 0i64;
    let mut collected = Vec::new();
    let mut pages = 0;
    loop {
        let path = format!(
            "/internal/v1/meetings/mail/occurrences?tag=SA3%23130&first_only=false&after={cursor}&limit=1"
        );
        let (status, page) = get_json(&env, &path).await;
        assert_eq!(status, StatusCode::OK);
        let seqs = occurrence_seqs(&page);
        if seqs.is_empty() {
            assert_eq!(page["next_after"], cursor);
            assert_eq!(page["has_more"], false);
            break;
        }
        assert_eq!(page["count"], 1);
        assert_eq!(page["limit"], 1);
        assert_eq!(page["after"], cursor);
        assert_eq!(page["next_after"], seqs[0]);
        assert_eq!(page["has_more"], true);
        collected.extend(seqs);
        cursor = page["next_after"].as_i64().expect("next_after");
        pages += 1;
        assert!(pages <= 10, "pagination did not terminate");
    }
    assert_eq!(collected, vec![1, 2, 3, 5]);

    // first_only pagination skips later-tag occurrences in the middle.
    let (status, first_page) = get_json(
        &env,
        "/internal/v1/meetings/mail/occurrences?tag=SA3%23130&first_only=true&limit=2",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(occurrence_seqs(&first_page), vec![1, 3]);
    assert_eq!(first_page["next_after"], 3);
    assert_eq!(first_page["has_more"], true);
    let (status, second_page) = get_json(
        &env,
        "/internal/v1/meetings/mail/occurrences?tag=SA3%23130&first_only=true&limit=2&after=3",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(occurrence_seqs(&second_page), vec![5]);
    assert_eq!(second_page["next_after"], 5);
    assert_eq!(second_page["has_more"], false);

    // Source filter applies after tag filtering and paginates correctly.
    let (status, source_b) = get_json(
        &env,
        "/internal/v1/meetings/mail/occurrences?tag=SA3%23130&source=source-b",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(occurrence_seqs(&source_b), vec![3]);
    assert_eq!(source_b["has_more"], false);

    let (status, source_a) = get_json(
        &env,
        "/internal/v1/meetings/mail/occurrences?tag=SA3%23130&first_only=false&source=source-a",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(occurrence_seqs(&source_a), vec![1, 2]);

    let (status, source_a_page_one) = get_json(
        &env,
        "/internal/v1/meetings/mail/occurrences?tag=SA3%23130&first_only=false&source=source-a&limit=1",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(occurrence_seqs(&source_a_page_one), vec![1]);
    assert_eq!(source_a_page_one["next_after"], 1);
    assert_eq!(source_a_page_one["has_more"], true);
    let (status, source_a_page_two) = get_json(
        &env,
        "/internal/v1/meetings/mail/occurrences?tag=SA3%23130&first_only=false&source=source-a&limit=1&after=1",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(occurrence_seqs(&source_a_page_two), vec![2]);
    assert_eq!(source_a_page_two["next_after"], 2);
    assert_eq!(source_a_page_two["has_more"], false);

    let (status, disabled_source) = get_json(
        &env,
        "/internal/v1/meetings/mail/occurrences?tag=SA3%23130&source=source-c",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(occurrence_seqs(&disabled_source), vec![5]);

    let (status, unknown_source) = get_json(
        &env,
        "/internal/v1/meetings/mail/occurrences?tag=SA3%23130&source=unknown-source",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(unknown_source["count"], 0);
    assert_eq!(unknown_source["next_after"], 0);
    assert_eq!(unknown_source["has_more"], false);

    // Missing tag matches are an empty page, not an error.
    let (status, unknown_tag) = get_json(
        &env,
        "/internal/v1/meetings/mail/occurrences?tag=SA3%23999&first_only=true",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(unknown_tag["count"], 0);
    assert_eq!(unknown_tag["occurrences"], json!([]));

    // Maximum allowed limit is accepted.
    let (status, max_limit) = get_json(
        &env,
        "/internal/v1/meetings/mail/occurrences?tag=SA3%23130&limit=500",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(max_limit["limit"], 500);
}

#[tokio::test]
async fn occurrences_validation_errors_are_400_json() {
    let env = seeded_env();
    let invalid_paths = [
        "/internal/v1/meetings/mail/occurrences",
        "/internal/v1/meetings/mail/occurrences?after=0",
        "/internal/v1/meetings/mail/occurrences?tag=",
        "/internal/v1/meetings/mail/occurrences?tag=SA3130",
        "/internal/v1/meetings/mail/occurrences?tag=SA3%23",
        "/internal/v1/meetings/mail/occurrences?tag=%5Bbad%5D",
        "/internal/v1/meetings/mail/occurrences?tag=SA3%23130&after=-1",
        "/internal/v1/meetings/mail/occurrences?tag=SA3%23130&after=abc",
        "/internal/v1/meetings/mail/occurrences?tag=SA3%23130&after=",
        "/internal/v1/meetings/mail/occurrences?tag=SA3%23130&limit=0",
        "/internal/v1/meetings/mail/occurrences?tag=SA3%23130&limit=501",
        "/internal/v1/meetings/mail/occurrences?tag=SA3%23130&limit=abc",
        "/internal/v1/meetings/mail/occurrences?tag=SA3%23130&limit=",
        "/internal/v1/meetings/mail/occurrences?tag=SA3%23130&first_only=maybe",
        "/internal/v1/meetings/mail/occurrences?tag=SA3%23130&first_only=1",
        "/internal/v1/meetings/mail/occurrences?tag=SA3%23130&first_only=",
        "/internal/v1/meetings/mail/occurrences?tag=SA3%23130&source=",
        "/internal/v1/meetings/mail/occurrences?tag=SA3%23130&source=bad%2Fname",
        "/internal/v1/meetings/mail/occurrences?tag=SA3%23130&source=all",
        "/internal/v1/meetings/mail/occurrences?tag=SA3%23130&source=..",
        "/internal/v1/meetings/mail/occurrences?tag=SA3%23130&unknown=1",
    ];
    for path in invalid_paths {
        let (status, body) = get_json(&env, path).await;
        assert_invalid_query(status, &body);
    }
}

#[tokio::test]
async fn occurrences_only_mounted_on_supervisor_internal_router() {
    let env = seeded_env();
    let path = "/internal/v1/meetings/mail/occurrences?tag=SA3%23130";
    let (status, _) = get_json(&env, path).await;
    assert_eq!(status, StatusCode::OK);

    // Public supervisor router does not expose internal mail routes.
    let public = env.app.public.as_ref().expect("supervisor public router");
    let response = public
        .clone()
        .oneshot(get(path))
        .await
        .expect("public request");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    // Non-supervisor role internal router does not mount the route.
    let dir = tempdir().expect("tempdir");
    let state_dir = dir.path().join("stats-state");
    fs::create_dir_all(&state_dir).expect("stats state");
    let toml = format!(
        "role = \"stats\"\nstate_dir = \"{}\"\ninternal_listener = \"{}\"\n",
        state_dir.display(),
        dir.path().join("run/stats.sock").display(),
    );
    let config = Config::from_toml_str(&toml).expect("stats config");
    let stats_app = build_role_app(config).expect("build stats app");
    let response = stats_app
        .internal
        .clone()
        .oneshot(get(path))
        .await
        .expect("stats request");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(stats_app.state.role(), Role::Stats);
}

// ---------------------------------------------------------------------------
// Session state wiring
// ---------------------------------------------------------------------------

fn session_folder_config(source_root: &Path) -> Value {
    json!({
        "schema_version": 1,
        "meeting": {
            "id": "SA3#130",
            "title": "SA3#130 Synthetic Fictional Meeting",
            "timezone": "UTC",
            "days": ["2026-10-16"],
            "tdoc_series_prefix": "S3-26"
        },
        "source": {
            "kind": "local",
            "protocol": "ftp",
            "host": "local.invalid",
            "port": 21,
            "base_path": source_root.to_string_lossy(),
            "username": "anonymous"
        }
    })
}

const SESSION_TOKEN: &str = "glue-S7-21-session-token";

fn session_config_text(
    folder_root: &Path,
    internal_socket: &Path,
    token_path: &Path,
    meetings_lines: &str,
) -> String {
    format!(
        "role = \"session\"\nstate_dir = \"{}\"\ninternal_listener = \"{}\"\n{}\n[auth]\noperator_credential = {{ file = \"{}\" }}\n",
        folder_root.display(),
        internal_socket.display(),
        meetings_lines,
        token_path.display(),
    )
}

#[test]
fn session_state_attaches_unix_client_from_meetings_socket() {
    let dir = tempdir().expect("tempdir");
    let root = dir.path();
    let source_root = root.join("source");
    fs::create_dir_all(&source_root).expect("source root");
    let token_path = root.join("operator.token");
    fs::write(&token_path, format!("{SESSION_TOKEN}\n")).expect("write token");

    // supervisor_mail_socket takes precedence and attaches the real client.
    let folder_root = root.join("session-mail-socket");
    MeetingFolder::create(&folder_root, session_folder_config(&source_root))
        .expect("create folder");
    let mail_socket = root.join("run/supervisor-mail.sock");
    let supervisor_socket = root.join("run/supervisor.sock");
    let config = Config::from_toml_str(&session_config_text(
        &folder_root,
        &root.join("run/session-internal.sock"),
        &token_path,
        &format!(
            "[meetings]\nsupervisor_mail_socket = \"{}\"\nsupervisor_socket = \"{}\"\n",
            mail_socket.display(),
            supervisor_socket.display()
        ),
    ))
    .expect("session config with mail socket");
    let app = build_role_app(config).expect("build session app");
    let runtime = app
        .state
        .session_runtime()
        .expect("session runtime")
        .clone();
    assert!(runtime.central_mail_client().is_some());

    // supervisor_socket is used as the fallback when no mail socket is set.
    let fallback_root = root.join("session-fallback-socket");
    MeetingFolder::create(&fallback_root, session_folder_config(&source_root))
        .expect("create fallback folder");
    let config = Config::from_toml_str(&session_config_text(
        &fallback_root,
        &root.join("run/session-fallback-internal.sock"),
        &token_path,
        &format!(
            "[meetings]\nsupervisor_socket = \"{}\"\n",
            supervisor_socket.display()
        ),
    ))
    .expect("session config with supervisor socket");
    let app = build_role_app(config).expect("build fallback session app");
    assert!(app
        .state
        .session_runtime()
        .expect("fallback runtime")
        .central_mail_client()
        .is_some());

    // No supervisor socket configured: no central client, legacy behavior.
    let local_root = root.join("session-local");
    MeetingFolder::create(&local_root, session_folder_config(&source_root))
        .expect("create local folder");
    let config = Config::from_toml_str(&session_config_text(
        &local_root,
        &root.join("run/session-local-internal.sock"),
        &token_path,
        "",
    ))
    .expect("session config without meetings");
    let app = build_role_app(config).expect("build local session app");
    assert!(app
        .state
        .session_runtime()
        .expect("local runtime")
        .central_mail_client()
        .is_none());
}
