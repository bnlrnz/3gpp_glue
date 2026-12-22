//! Offline process-level integration tests for shared central mail (S7-28).
//!
//! Every test spawns the real `glue serve --role meetings-supervisor` process
//! (and real session child processes for backfill/retention cases) against
//! isolated temporary state directories and copied synthetic fixtures from
//! `fixtures/mail/` and `fixtures/mirko/phase7/`. No network, real mailbox or
//! real data is used. Committed fixtures are only read and copied into temp
//! directories before any append/mutation.

mod support_supervisor;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use glue_meetings::config::MeetingConfig;
use glue_meetings::folder::MeetingFolder;
use glue_meetings::mail::migration::{
    derive_legacy_source_name, migrate_legacy_mail_folder, migrate_legacy_mail_loaded,
};
use glue_meetings::mail::source::MailSourceKind;
use glue_meetings::mail::sources::{get_source, list_sources};
use glue_meetings::mail::store::CentralMailStore;
use serde_json::{json, Value};
use support_supervisor::{
    assert_pid_gone, delete, extract_csrf, get, get_with_cookie, poll_until_timeout, post_form,
    post_json, request, CookieJar, HttpResponse, SupervisorFixture, WAIT_TIMEOUT,
};

const MAIL_API: &str = "/internal/v1/meetings/mail";
const SESSION_ID: &str = "sa3-900";
const SLUG: &str = "sa3-900";
const MEETING_TAG: &str = "SA3#900";
const RECOVERED_ID: &str =
    "mirko-06294d6f3bce58ac93374c5d0b1104a36acf18d0f8a394b6ffd757e701a3bddb@local";

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn mail_fixture_root() -> PathBuf {
    repo_root().join("fixtures/mail")
}

fn phase7_fixture_root() -> PathBuf {
    repo_root().join("fixtures/mirko/phase7")
}

fn read_json(path: &Path) -> Value {
    let bytes = fs::read(path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    serde_json::from_slice(&bytes)
        .unwrap_or_else(|error| panic!("parse JSON {}: {error}", path.display()))
}

fn copy_dir_all(source: &Path, destination: &Path) {
    fs::create_dir_all(destination)
        .unwrap_or_else(|error| panic!("create {}: {error}", destination.display()));
    for entry in fs::read_dir(source)
        .unwrap_or_else(|error| panic!("read dir {}: {error}", source.display()))
    {
        let entry = entry.expect("dir entry");
        let file_type = entry.file_type().expect("entry file type");
        let target = destination.join(entry.file_name());
        if file_type.is_dir() {
            copy_dir_all(&entry.path(), &target);
        } else if file_type.is_file() {
            fs::copy(entry.path(), &target).expect("copy fixture file");
        }
    }
}

/// Temporary writable copy of the committed synthetic shared-mail corpus.
struct MailCopy {
    mbox: PathBuf,
    eml: PathBuf,
    thunderbird: PathBuf,
}

impl MailCopy {
    fn new(fixture: &SupervisorFixture) -> Self {
        let root = fixture.root().join("copied-mail-fixtures");
        copy_dir_all(&mail_fixture_root(), &root);
        Self {
            mbox: root.join("mbox/shared.mbox"),
            eml: root.join("eml_tree"),
            thunderbird: root.join("thunderbird"),
        }
    }

    fn path_text(&self, path: &Path) -> String {
        path.to_str()
            .unwrap_or_else(|| panic!("fixture path is not UTF-8: {}", path.display()))
            .to_owned()
    }
}

fn append_mbox_message(path: &Path, message_id: &str, subject: &str, body: &str) {
    let mut bytes =
        fs::read(path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    if !bytes.ends_with(b"\n\n") {
        if bytes.ends_with(b"\n") {
            bytes.push(b'\n');
        } else {
            bytes.extend_from_slice(b"\n\n");
        }
    }
    let message = format!(
        "From synthetic@test.invalid Mon Oct 12 10:30:00 2026\n\
         From: Synthetic Sender <synthetic@test.invalid>\n\
         To: SA3 Delegates <delegates@example.invalid>\n\
         Subject: {subject}\n\
         Date: Mon, 12 Oct 2026 10:30:00 +0000\n\
         Message-ID: <{message_id}>\n\
         MIME-Version: 1.0\n\
         Content-Type: text/plain; charset=utf-8\n\
         \n\
         {body}\n"
    );
    bytes.extend_from_slice(message.as_bytes());
    fs::write(path, bytes).unwrap_or_else(|error| panic!("write {}: {error}", path.display()));
}

// ---------------------------------------------------------------------------
// Supervisor internal mail API helpers
// ---------------------------------------------------------------------------

fn api_request(socket: &Path, method: &str, path: &str, body: Option<&Value>) -> HttpResponse {
    let full_path = format!("{MAIL_API}{path}");
    match body {
        Some(body) => {
            let payload = body.to_string();
            request(
                socket,
                method,
                &full_path,
                &[("Content-Type", "application/json")],
                payload.as_bytes(),
            )
        }
        None => request(socket, method, &full_path, &[], b""),
    }
    .unwrap_or_else(|error| panic!("{method} {full_path} failed: {error}"))
}

fn api_ok(response: HttpResponse, context: &str) -> Value {
    assert_eq!(
        response.status,
        200,
        "{context}: HTTP {}: {}",
        response.status,
        response.text()
    );
    response.json()
}

fn mail_get(socket: &Path, path: &str) -> Value {
    api_ok(
        api_request(socket, "GET", path, None),
        &format!("GET {path}"),
    )
}

fn mail_post(socket: &Path, path: &str, body: Option<&Value>) -> Value {
    api_ok(
        api_request(socket, "POST", path, body),
        &format!("POST {path}"),
    )
}

fn add_source(socket: &Path, name: &str, kind: &str, path: &str) -> Value {
    let response = api_request(
        socket,
        "POST",
        "/sources",
        Some(&json!({
            "name": name,
            "kind": kind,
            "path": path,
            "enabled": true,
        })),
    );
    assert_eq!(
        response.status,
        201,
        "add source {name}: HTTP {}: {}",
        response.status,
        response.text()
    );
    let source = response.json();
    assert_eq!(source["name"], json!(name));
    assert_eq!(source["kind"], json!(kind));
    assert_eq!(source["path"], json!(path));
    assert_eq!(source["enabled"], json!(true));
    source
}

fn reload(socket: &Path) -> Value {
    mail_post(socket, "/reload", None)
}

fn scan_all(socket: &Path) -> Value {
    mail_post(socket, "/scan", None)
}

fn scan_source(socket: &Path, source: &str) -> Value {
    mail_post(socket, "/scan", Some(&json!({"source": source})))
}

fn patch_source(socket: &Path, name: &str, update: &Value) -> HttpResponse {
    api_request(socket, "PATCH", &format!("/sources/{name}"), Some(update))
}

fn storage_health(socket: &Path) -> Value {
    let health = mail_get(socket, "/health");
    assert_eq!(health["healthy"], json!(true), "health: {health}");
    health["storage"].clone()
}

fn storage_invariants(storage: &Value) -> Value {
    json!({
        "messages": storage["messages"],
        "tags": storage["tags"],
        "occurrences": storage["occurrences"],
        "raw_blobs": storage["raw_blobs"],
        "body_blobs": storage["body_blobs"],
        "raw_bytes": storage["raw_bytes"],
        "body_bytes": storage["body_bytes"],
        "total_blob_bytes": storage["total_blob_bytes"],
        "source_files": storage["source_files"],
    })
}

fn assert_storage_matches(
    storage: &Value,
    messages: u64,
    tags: u64,
    occurrences: u64,
    sources: u64,
    files: u64,
) {
    assert_eq!(storage["messages"], json!(messages), "storage messages");
    assert_eq!(storage["tags"], json!(tags), "storage tags");
    assert_eq!(
        storage["occurrences"],
        json!(occurrences),
        "storage occurrences"
    );
    assert_eq!(storage["sources"], json!(sources), "storage sources");
    assert_eq!(
        storage["source_files"],
        json!(files),
        "storage source files"
    );
    assert_eq!(storage["raw_blobs"], json!(messages), "raw blobs");
    assert_eq!(storage["body_blobs"], json!(messages), "body blobs");
}

fn source_files(socket: &Path, name: &str) -> Vec<Value> {
    let response = mail_get(socket, &format!("/sources/{name}/files?limit=500"));
    assert_eq!(response["source"], json!(name));
    response["files"].as_array().cloned().unwrap_or_default()
}

fn message_list(socket: &Path, query: &str) -> Value {
    mail_get(socket, &format!("/messages{query}"))
}

fn occurrence_list(socket: &Path, query: &str) -> Value {
    mail_get(socket, &format!("/occurrences{query}"))
}

// ---------------------------------------------------------------------------
// CLI helpers
// ---------------------------------------------------------------------------

fn run_mail_cli(socket: &Path, args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_glue"))
        .args(["meeting", "mail"])
        .args(args)
        .arg("--socket")
        .arg(socket)
        .output()
        .expect("run glue meeting mail CLI");
    assert!(
        output.status.success(),
        "glue meeting mail {:?} failed: status={}\nstdout:\n{}\nstderr:\n{}",
        args,
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("CLI stdout is UTF-8")
}

fn run_mail_cli_json(socket: &Path, args: &[&str]) -> Value {
    let stdout = run_mail_cli(socket, args);
    serde_json::from_str(&stdout)
        .unwrap_or_else(|error| panic!("CLI JSON parse failed ({error}) for {args:?}:\n{stdout}"))
}

// ---------------------------------------------------------------------------
// Session/gateway helpers
// ---------------------------------------------------------------------------

fn session_config(fixture: &SupervisorFixture) -> Value {
    json!({
        "schema_version": 1,
        "meeting": {
            "id": SESSION_ID,
            "title": "SA3#900 Synthetic Shared Mail Session",
            "timezone": "UTC",
            "days": ["2026-10-12"],
            "hours": {"start": "09:00", "end": "18:00"},
            "tdoc_series_prefix": "S3-26"
        },
        "source": {
            "kind": "local",
            "protocol": "ftp",
            "host": "local.invalid",
            "port": 21,
            "base_path": fixture.source_dir().to_string_lossy(),
            "username": "anonymous"
        },
        "poll": {"auto_sync": false}
    })
}

fn create_running_session(
    fixture: &SupervisorFixture,
    id: &str,
    slug: &str,
    tags: &[&str],
    config: Value,
) -> (Value, String, i64) {
    let body = json!({
        "id": id,
        "slug": slug,
        "display_name": format!("{MEETING_TAG} Synthetic"),
        "meeting_tags": tags,
        "config": config,
        "auto_start": true
    });
    let response = post_json(
        fixture.internal_socket(),
        "/internal/v1/meetings/sessions",
        &body,
    );
    assert_eq!(
        response.status,
        201,
        "create session failed: HTTP {}: {}",
        response.status,
        response.text()
    );
    assert_eq!(response.header("cache-control"), Some("no-store"));
    let created = response.json();
    assert_eq!(created["session"]["id"], json!(id));
    assert_eq!(created["session"]["slug"], json!(slug));
    assert_eq!(created["share_path"], json!(format!("/{slug}/")));
    let password = created["password"]
        .as_str()
        .unwrap_or_else(|| panic!("missing one-time password: {created}"))
        .to_owned();
    assert_eq!(password.len(), 24);
    let mut pid = created["session"]["pid"].as_i64().unwrap_or(0);
    if created["started"] != true || pid <= 0 {
        pid = poll_until_timeout("auto_start session running", WAIT_TIMEOUT, || {
            let status = get(
                fixture.internal_socket(),
                &format!("/internal/v1/meetings/sessions/{id}/status"),
            );
            if status.status != 200 {
                return Ok(None);
            }
            let status = status.json();
            if status["session"]["state"] == "running" {
                Ok(status["session"]["pid"].as_i64().filter(|pid| *pid > 0))
            } else {
                Ok(None)
            }
        });
    }
    assert!(pid > 0, "session pid must be positive: {created}");
    fixture.track_session_pid(pid);
    let socket = fixture.session_socket(slug);
    poll_until_timeout("session running and healthy", WAIT_TIMEOUT, || {
        let status = get(
            fixture.internal_socket(),
            &format!("/internal/v1/meetings/sessions/{id}/status"),
        );
        if status.status != 200 {
            return Err(format!("status HTTP {}", status.status));
        }
        let status = status.json();
        if status["session"]["state"] == "running"
            && status["session"]["pid"].as_i64() == Some(pid)
            && status["health"]["ok"] == true
        {
            Ok(Some(()))
        } else {
            Ok(None)
        }
    });
    assert!(
        socket.exists(),
        "session socket missing: {}",
        socket.display()
    );
    let health = get(&socket, "/internal/v1/health");
    assert_eq!(health.status, 200, "{}", health.text());
    assert_eq!(health.json()["healthy"], json!(true));
    (created, password, pid)
}

fn gateway_login(fixture: &SupervisorFixture, slug: &str, password: &str) -> (CookieJar, String) {
    let path = format!("/{slug}/login");
    let page = get(fixture.public_socket(), &path);
    assert_eq!(page.status, 200, "GET {path}: {}", page.text());
    let html = page.text();
    let login_csrf = extract_csrf(&html);
    let mut jar = CookieJar::default();
    jar.absorb(&page);
    let response = post_form(
        fixture.public_socket(),
        &path,
        &format!("token={password}&_csrf={login_csrf}"),
        Some(&jar),
    );
    assert_eq!(
        response.status,
        303,
        "POST {path}: HTTP {}: {}",
        response.status,
        response.text()
    );
    assert_eq!(
        response.header("location"),
        Some(format!("/{slug}/").as_str())
    );
    jar.absorb(&response);
    let session = get_with_cookie(
        fixture.public_socket(),
        &format!("/{slug}/api/session"),
        &jar,
    );
    assert_eq!(session.status, 200, "GET api/session: {}", session.text());
    let payload = session.json();
    assert_eq!(payload["authenticated"], json!(true));
    let csrf = payload["csrf_token"]
        .as_str()
        .expect("session CSRF token")
        .to_owned();
    (jar, csrf)
}

fn gateway_request(
    fixture: &SupervisorFixture,
    slug: &str,
    method: &str,
    path: &str,
    jar: &CookieJar,
    csrf: Option<&str>,
    body: Option<&Value>,
) -> HttpResponse {
    let full_path = format!("/{slug}{path}");
    let cookie = jar.header().expect("authenticated cookie jar");
    let mut headers: Vec<(&str, &str)> = vec![("Cookie", cookie.as_str())];
    if let Some(csrf) = csrf {
        headers.push(("X-CSRF-Token", csrf));
    }
    let payload = body.map(Value::to_string).unwrap_or_default();
    if body.is_some() {
        headers.push(("Content-Type", "application/json"));
    }
    request(
        fixture.public_socket(),
        method,
        &full_path,
        &headers,
        payload.as_bytes(),
    )
    .unwrap_or_else(|error| panic!("{method} {full_path} failed: {error}"))
}

fn gateway_get_json(fixture: &SupervisorFixture, slug: &str, path: &str, jar: &CookieJar) -> Value {
    let response = gateway_request(fixture, slug, "GET", path, jar, None, None);
    assert_eq!(
        response.status,
        200,
        "GET /{slug}{path}: HTTP {}: {}",
        response.status,
        response.text()
    );
    response.json()
}

fn gateway_backfill(fixture: &SupervisorFixture, slug: &str, jar: &CookieJar, csrf: &str) -> Value {
    let response = gateway_request(
        fixture,
        slug,
        "POST",
        "/api/v1/mail/backfill",
        jar,
        Some(csrf),
        None,
    );
    assert_eq!(
        response.status,
        200,
        "POST backfill: HTTP {}: {}",
        response.status,
        response.text()
    );
    let payload = response.json();
    assert!(
        payload["operation_id"].as_i64().is_some_and(|id| id > 0),
        "operation_id missing: {payload}"
    );
    payload["report"].clone()
}

fn gateway_put_settings(
    fixture: &SupervisorFixture,
    slug: &str,
    jar: &CookieJar,
    csrf: &str,
    selection: &[&str],
) -> HttpResponse {
    gateway_request(
        fixture,
        slug,
        "PUT",
        "/api/v1/mail/settings",
        jar,
        Some(csrf),
        Some(&json!({"mail_sources": selection})),
    )
}

fn session_mail_summaries(fixture: &SupervisorFixture, slug: &str, jar: &CookieJar) -> Vec<Value> {
    gateway_get_json(fixture, slug, "/api/v1/mail?limit=500", jar)
        .as_array()
        .expect("mail list array")
        .clone()
}

fn session_message_ids(summaries: &[Value]) -> BTreeSet<String> {
    summaries
        .iter()
        .map(|summary| {
            summary["message_id"]
                .as_str()
                .unwrap_or_else(|| panic!("mail summary missing message_id: {summary}"))
                .to_owned()
        })
        .collect()
}

fn assert_session_portable_blobs(folder: &Path, expected_ids: &BTreeSet<String>) {
    let handle = MeetingFolder::open(folder).expect("open session folder");
    let connection = handle.open_db_read_only().expect("open session database");
    let mut statement = connection
        .prepare("SELECT message_id, raw_blob_hash, body_blob_hash FROM email ORDER BY id")
        .expect("prepare session emails");
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .expect("query session emails")
        .collect::<Result<Vec<_>, _>>()
        .expect("collect session emails");
    let ids: BTreeSet<String> = rows.iter().map(|(id, _, _)| id.clone()).collect();
    assert_eq!(&ids, expected_ids);
    for (message_id, raw_hash, body_hash) in rows {
        assert!(
            handle.blobs_dir().join(&raw_hash).is_file(),
            "raw blob missing for {message_id}: {raw_hash}"
        );
        assert!(
            handle.blobs_dir().join(&body_hash).is_file(),
            "body blob missing for {message_id}: {body_hash}"
        );
    }
}

fn retry_locked(mut call: impl FnMut() -> HttpResponse) -> HttpResponse {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let response = call();
        if response.status == 423 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(25));
            continue;
        }
        return response;
    }
}

fn delete_and_purge_session(fixture: &SupervisorFixture, id: &str, slug: &str) {
    let deleted = retry_locked(|| {
        delete(
            fixture.internal_socket(),
            &format!("/internal/v1/meetings/sessions/{id}"),
        )
    });
    assert_eq!(
        deleted.status,
        200,
        "delete session: HTTP {}: {}",
        deleted.status,
        deleted.text()
    );
    let purged = retry_locked(|| {
        post_json(
            fixture.internal_socket(),
            &format!("/internal/v1/meetings/sessions/{id}/purge"),
            &json!({"confirmation": slug}),
        )
    });
    assert_eq!(
        purged.status,
        200,
        "purge session: HTTP {}: {}",
        purged.status,
        purged.text()
    );
    let purged = purged.json();
    assert_eq!(purged["session_id"], json!(id));
    assert_eq!(purged["slug"], json!(slug));
    assert_eq!(purged["folder_removed"], json!(true));
    assert!(
        !fixture.session_folder(id).exists(),
        "purged session folder still exists"
    );
    assert!(
        !fixture.session_socket(slug).exists(),
        "purged session socket still exists"
    );
    let gone = get(fixture.public_socket(), &format!("/{slug}/"));
    assert_eq!(gone.status, 404, "purged gateway: {}", gone.text());
    assert_eq!(gone.text(), "Not Found");
    assert_eq!(
        get(
            fixture.internal_socket(),
            &format!("/internal/v1/meetings/sessions/{id}")
        )
        .status,
        404
    );
}

// ---------------------------------------------------------------------------
// 1. Shared central mail sources, reload, scan, CLI and retention
// ---------------------------------------------------------------------------

#[test]
fn shared_sources_reload_scan_append_disable_edit_delete_cli_and_retention() {
    let fixture = SupervisorFixture::new();
    let mail = MailCopy::new(&fixture);
    let supervisor = fixture.start_supervisor();
    let internal = fixture.internal_socket();

    let mbox_path = mail.path_text(&mail.mbox);
    let eml_path = mail.path_text(&mail.eml);
    let thunderbird_path = mail.path_text(&mail.thunderbird);

    add_source(internal, "shared-mbox", "mbox", &mbox_path);
    add_source(internal, "shared-eml", "eml", &eml_path);
    add_source(
        internal,
        "shared-thunderbird",
        "thunderbird",
        &thunderbird_path,
    );

    // Adding sources changes the reload fingerprint; repeating reload is stable.
    let reloaded = reload(internal);
    assert_eq!(reloaded["changed"], json!(true));
    assert!(reloaded["previous_revision"].is_null());
    let initial_revision = reloaded["current_revision"].as_str().expect("revision");
    assert_eq!(initial_revision.len(), 64);
    assert_eq!(reloaded["source_count"], json!(3));
    assert_eq!(reloaded["enabled_count"], json!(3));
    assert_eq!(
        reloaded["sources"]
            .as_array()
            .unwrap()
            .iter()
            .map(|source| source["name"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["shared-eml", "shared-mbox", "shared-thunderbird"]
    );
    assert!(!reloaded["reloaded_at"].is_null());
    let unchanged = reload(internal);
    assert_eq!(unchanged["changed"], json!(false));
    assert_eq!(unchanged["previous_revision"], json!(initial_revision));
    assert_eq!(unchanged["current_revision"], json!(initial_revision));

    // First full scan ingests the entire fixture inventory once: all parsable
    // messages retained, cross-source raw duplicate deduplicated, every tag
    // indexed with first flags, recovered message retained.
    let first_scan = scan_all(internal);
    assert_eq!(first_scan["mode"], json!("all"));
    let cycle = &first_scan["cycle"];
    assert_eq!(cycle["success"], json!(true), "cycle: {cycle}");
    assert!(cycle["error"].is_null());
    assert_eq!(cycle["reload"]["changed"], json!(false));
    let ingest = &cycle["ingest"];
    assert_eq!(ingest["sources_processed"], json!(3));
    assert_eq!(ingest["sources_succeeded"], json!(3));
    assert_eq!(ingest["sources_failed"], json!(0));
    assert_eq!(ingest["examined"], json!(21));
    assert_eq!(ingest["new_messages"], json!(20));
    assert_eq!(ingest["deduplicated_messages"], json!(1));
    assert_eq!(ingest["occurrences_added"], json!(21));
    assert_eq!(ingest["tags_indexed"], json!(24));
    assert_eq!(ingest["recovered_messages"], json!(1));
    assert_eq!(ingest["warning_count"], json!(0));
    assert_eq!(ingest["error_count"], json!(0));
    assert_eq!(ingest["all_succeeded"], json!(true));
    let result_order: Vec<&str> = ingest["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|result| result["source_name"].as_str().unwrap())
        .collect();
    assert_eq!(
        result_order,
        vec!["shared-eml", "shared-mbox", "shared-thunderbird"]
    );
    let per_source: BTreeMap<&str, (u64, u64, u64, u64, u64)> = ingest["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|result| {
            (
                result["source_name"].as_str().unwrap(),
                (
                    result["examined"].as_u64().unwrap(),
                    result["new_messages"].as_u64().unwrap(),
                    result["deduplicated_messages"].as_u64().unwrap(),
                    result["occurrences_added"].as_u64().unwrap(),
                    result["tags_indexed"].as_u64().unwrap(),
                ),
            )
        })
        .collect();
    assert_eq!(per_source["shared-eml"], (4, 4, 0, 4, 5));
    assert_eq!(per_source["shared-mbox"], (13, 12, 1, 13, 15));
    assert_eq!(per_source["shared-thunderbird"], (4, 4, 0, 4, 4));

    let health = mail_get(internal, "/health");
    assert_eq!(health["healthy"], json!(true), "health: {health}");
    assert_eq!(health["status"], json!("healthy"));
    assert_eq!(health["sources_total"], json!(3));
    assert_eq!(health["sources_enabled"], json!(3));
    assert_eq!(health["failing_sources"], json!([]));
    assert_eq!(health["config_revision"], json!(initial_revision));
    assert_eq!(health["last_reload_changed"], json!(false));
    assert_eq!(health["last_cycle_success"], json!(true));
    assert_eq!(health["worker_running"], json!(false));
    let storage = &health["storage"];
    assert_storage_matches(storage, 20, 24, 21, 3, 8);
    assert_eq!(health["blob_health"]["missing"], json!(0));
    assert_eq!(health["blob_health"]["unreferenced"], json!(0));

    // Central retention includes untagged, foreign-only, recovered and both
    // occurrences of the cross-source raw duplicate.
    let messages = message_list(internal, "?limit=500");
    assert_eq!(messages["count"], json!(20));
    assert_eq!(messages["has_more"], json!(false));
    let entries = messages["messages"].as_array().expect("messages array");
    assert_eq!(entries.len(), 20);
    let by_sha: BTreeMap<String, &Value> = entries
        .iter()
        .map(|entry| {
            (
                entry["message"]["raw_sha256"]
                    .as_str()
                    .expect("raw sha")
                    .to_owned(),
                entry,
            )
        })
        .collect();
    assert_eq!(by_sha.len(), 20);
    let untagged = by_sha
        .get("32aade866eaabbf3c07cb6f737fefe0502e6418fb0cc889414976675513ce633")
        .expect("untagged message retained");
    assert_eq!(
        untagged["message"]["message_id"],
        json!("msg-s7-mbox-005@mail.example.invalid")
    );
    assert_eq!(untagged["tags"], json!([]));
    let foreign = by_sha
        .get("efce711cfb422d589f347936be75412bcfa30db34fc0ffd331a0359deaeb7208")
        .expect("foreign-only message retained");
    assert_eq!(foreign["tags"][0]["tag_norm"], json!("SA3#902"));
    assert_eq!(foreign["tags"][0]["is_first"], json!(true));
    let recovered = by_sha
        .get("06294d6f3bce58ac93374c5d0b1104a36acf18d0f8a394b6ffd757e701a3bddb")
        .expect("recovered message retained");
    assert_eq!(recovered["message"]["parse_status"], json!("recovered"));
    assert!(recovered["message"]["message_id"].is_null());
    assert_eq!(recovered["tags"][0]["tag_norm"], json!("SA3#900"));
    assert_eq!(recovered["tags"][0]["is_first"], json!(true));
    let first_tag_foreign = by_sha
        .get("bcc6ef15877a886a97accba13998d696510546d10d650457e0e18ecfde2affa9")
        .expect("foreign-first later-accepted message retained");
    assert_eq!(first_tag_foreign["tags"][0]["tag_norm"], json!("SA3#902"));
    assert_eq!(first_tag_foreign["tags"][0]["is_first"], json!(true));
    assert_eq!(first_tag_foreign["tags"][1]["tag_norm"], json!("SA3#900"));
    assert_eq!(first_tag_foreign["tags"][1]["is_first"], json!(false));
    let duplicate_id_entries: Vec<&Value> = entries
        .iter()
        .filter(|entry| {
            entry["message"]["message_id"] == json!("msg-s7-mbox-001@mail.example.invalid")
        })
        .collect();
    assert_eq!(
        duplicate_id_entries.len(),
        2,
        "duplicate Message-ID keeps both raw messages"
    );
    assert_ne!(
        duplicate_id_entries[0]["message"]["raw_sha256"],
        duplicate_id_entries[1]["message"]["raw_sha256"]
    );

    // Cross-source raw duplicate: one central message, two occurrences.
    let cross_sha = "8e4b076b6d402b4650e6dc40ec665bf1815ad4f2edac334fc122455918c27bab";
    let cross_seq = by_sha
        .get(cross_sha)
        .expect("cross-source duplicate message")
        .get("message")
        .unwrap()["seq"]
        .as_i64()
        .expect("cross duplicate seq");
    let cross_detail = mail_get(internal, &format!("/messages/{cross_seq}"));
    let occurrence_sources: Vec<&str> = cross_detail["occurrences"]
        .as_array()
        .unwrap()
        .iter()
        .map(|occurrence| occurrence["source_name"].as_str().unwrap())
        .collect();
    assert_eq!(occurrence_sources, vec!["shared-eml", "shared-mbox"]);
    assert_eq!(
        cross_detail["message"]["message_id"],
        json!("msg-s7-mbox-013@mail.example.invalid")
    );

    // Tag index and first-tag compatibility query flags.
    let any_900 = occurrence_list(internal, "?tag=SA3%23900&limit=500");
    assert_eq!(any_900["count"], json!(13));
    let first_900 = occurrence_list(internal, "?tag=SA3%23900&first_only=true&limit=500");
    assert_eq!(first_900["count"], json!(12));
    let first_ids: BTreeSet<&str> = first_900["occurrences"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|entry| entry["message"]["message_id"].as_str())
        .collect();
    let first_shas: BTreeSet<&str> = first_900["occurrences"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["occurrence"]["raw_sha256"].as_str().unwrap())
        .collect();
    assert_eq!(first_900["occurrences"].as_array().unwrap().len(), 12);
    assert_eq!(first_shas.len(), 12);
    assert_eq!(first_ids.len(), 10);
    assert!(!first_ids.contains("msg-s7-mbox-003@mail.example.invalid"));
    assert!(first_ids.contains("msg-s7-mbox-001@mail.example.invalid"));
    let any_ids: BTreeSet<&str> = any_900["occurrences"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|entry| entry["message"]["message_id"].as_str())
        .collect();
    assert!(any_ids.contains("msg-s7-mbox-003@mail.example.invalid"));
    assert_eq!(
        message_list(internal, "?tag=SA3%23900&limit=500")["count"],
        json!(13)
    );

    // Durable source-file cursors exist only for real mailbox candidates (no
    // ignored .msf/notes files) and cover each file.
    let mbox_files = source_files(internal, "shared-mbox");
    assert_eq!(mbox_files.len(), 1);
    assert_eq!(mbox_files[0]["file_key"], json!("shared.mbox"));
    assert_eq!(mbox_files[0]["status"], json!("ok"));
    let mbox_size = fs::metadata(&mail.mbox).unwrap().len();
    assert_eq!(
        mbox_files[0]["last_complete_offset"].as_u64(),
        Some(mbox_size)
    );

    let eml_files = source_files(internal, "shared-eml");
    assert_eq!(
        eml_files
            .iter()
            .map(|file| file["file_key"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec![
            "nested/deeper/two.eml",
            "nested/duplicate.eml",
            "nested/one.eml",
            "root.eml"
        ]
    );
    for file in &eml_files {
        assert_eq!(file["status"], json!("ok"));
        let path = mail.eml.join(file["file_key"].as_str().unwrap());
        assert_eq!(
            file["size_bytes"].as_u64(),
            Some(fs::metadata(path).unwrap().len())
        );
    }
    let tb_files = source_files(internal, "shared-thunderbird");
    assert_eq!(
        tb_files
            .iter()
            .map(|file| file["file_key"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["Inbox", "Inbox.sbd/SA3", "Inbox.sbd/SA3.sbd/Archive"]
    );
    for file in &tb_files {
        assert_eq!(file["status"], json!("ok"));
        let path = mail.thunderbird.join(file["file_key"].as_str().unwrap());
        assert_eq!(
            file["last_complete_offset"].as_u64(),
            Some(fs::metadata(path).unwrap().len())
        );
    }

    // Explicit full storage verification is healthy.
    let verified = mail_post(internal, "/verify-storage", None);
    assert_eq!(verified["healthy"], json!(true), "verify: {verified}");
    assert_eq!(verified["verification"]["missing"], json!([]));
    assert_eq!(verified["verification"]["corrupt"], json!([]));
    assert_eq!(verified["verification"]["unreferenced"], json!([]));
    assert_eq!(verified["storage"]["messages"], json!(20));

    // CLI commands against the real supervisor match the HTTP API.
    let cli_health = run_mail_cli_json(internal, &["health", "--json"]);
    let api_health = mail_get(internal, "/health");
    let mut cli_health_comparable = cli_health.clone();
    let mut api_health_comparable = api_health.clone();
    cli_health_comparable
        .as_object_mut()
        .unwrap()
        .remove("checked_at");
    api_health_comparable
        .as_object_mut()
        .unwrap()
        .remove("checked_at");
    assert_eq!(cli_health_comparable, api_health_comparable);
    let human_health = run_mail_cli(internal, &["health"]);
    assert!(
        human_health.contains("mail health: status=healthy healthy=true"),
        "{human_health}"
    );
    assert!(
        human_health.contains("storage: messages=20 tags=24 occurrences=21"),
        "{human_health}"
    );

    let cli_sources = run_mail_cli_json(internal, &["sources", "list", "--json"]);
    assert_eq!(cli_sources, mail_get(internal, "/sources"));
    let human_sources = run_mail_cli(internal, &["sources", "list"]);
    assert!(human_sources.contains("3 source(s)"), "{human_sources}");
    assert!(
        human_sources.contains("name=shared-mbox kind=mbox"),
        "{human_sources}"
    );

    let cli_messages = run_mail_cli_json(internal, &["messages", "--json"]);
    assert_eq!(cli_messages, message_list(internal, ""));
    let human_messages = run_mail_cli(internal, &["messages"]);
    assert!(
        human_messages.contains("messages: count=20"),
        "{human_messages}"
    );
    assert!(human_messages.contains("SA3#900"), "{human_messages}");

    let cli_scan = run_mail_cli_json(internal, &["scan", "--json"]);
    assert_eq!(cli_scan["mode"], json!("all"));
    assert_eq!(cli_scan["cycle"]["success"], json!(true));
    assert_eq!(cli_scan["cycle"]["reload"]["changed"], json!(false));
    assert_eq!(cli_scan["cycle"]["ingest"]["sources_processed"], json!(3));
    assert_eq!(cli_scan["cycle"]["ingest"]["examined"], json!(0));
    assert_eq!(cli_scan["cycle"]["ingest"]["new_messages"], json!(0));

    // Explicit prune dry-run reports what would be removed but never mutates
    // central mail (default retention is indefinite; only explicit prune acts).
    let cli_prune = run_mail_cli_json(
        internal,
        &[
            "prune",
            "--cutoff",
            "2999-01-01T00:00:00Z",
            "--dry-run",
            "--confirm",
            "--json",
        ],
    );
    assert_eq!(cli_prune["dry_run"], json!(true));
    assert_eq!(cli_prune["messages_deleted"], json!(20));
    assert_eq!(cli_prune["tags_deleted"], json!(24));
    assert_eq!(cli_prune["occurrences_deleted"], json!(21));
    assert_eq!(cli_prune["remaining_storage"]["messages"], json!(0));
    assert_eq!(
        mail_get(internal, "/health")["storage"]["messages"],
        json!(20)
    );
    let unconfirmed = api_request(
        internal,
        "POST",
        "/prune",
        Some(&json!({"cutoff": "2999-01-01T00:00:00Z", "dry_run": true})),
    );
    assert_eq!(unconfirmed.status, 409, "{}", unconfirmed.text());
    assert_eq!(unconfirmed.json()["error"], json!("confirmation_required"));

    // Appending one synthetic message to the temp mbox copy: a named scan sees
    // only the new message/occurrence and updates the durable cursor.
    append_mbox_message(
        &mail.mbox,
        "s7-28-appended-mbox@mail.example.invalid",
        "[SA3#900] S7-28 appended synthetic mbox message",
        "Synthetic appended message for central shared mail retention.",
    );
    let appended = scan_source(internal, "shared-mbox");
    assert_eq!(appended["mode"], json!("source"));
    let appended_result = &appended["source"];
    assert_eq!(appended_result["source_name"], json!("shared-mbox"));
    assert_eq!(appended_result["success"], json!(true));
    assert_eq!(appended_result["examined"], json!(1));
    assert_eq!(appended_result["new_messages"], json!(1));
    assert_eq!(appended_result["deduplicated_messages"], json!(0));
    assert_eq!(appended_result["occurrences_added"], json!(1));
    assert_eq!(appended_result["tags_indexed"], json!(1));
    assert_eq!(appended_result["cursor_updated"], json!(true));
    assert_eq!(message_list(internal, "?limit=500")["count"], json!(21));
    let appended_message = message_list(
        internal,
        "?message_id=s7-28-appended-mbox%40mail.example.invalid",
    );
    assert_eq!(appended_message["count"], json!(1));
    assert_eq!(
        appended_message["messages"][0]["tags"][0]["tag_norm"],
        json!("SA3#900")
    );
    assert_eq!(
        occurrence_list(internal, "?tag=SA3%23900&first_only=true&limit=500")["count"],
        json!(13)
    );
    assert_eq!(
        occurrence_list(internal, "?tag=SA3%23900&limit=500")["count"],
        json!(14)
    );
    assert_storage_matches(&storage_health(internal), 21, 25, 22, 3, 8);
    let mbox_files = source_files(internal, "shared-mbox");
    assert_eq!(
        mbox_files[0]["last_complete_offset"].as_u64(),
        Some(fs::metadata(&mail.mbox).unwrap().len())
    );

    // Disabling a source is reflected in reload revisions and automatic scans
    // skip it (even after new mail is appended to the disabled source).
    let disabled = patch_source(internal, "shared-thunderbird", &json!({"enabled": false}));
    assert_eq!(disabled.status, 200, "{}", disabled.text());
    assert_eq!(disabled.json()["enabled"], json!(false));
    let disabled_reload = reload(internal);
    assert_eq!(disabled_reload["changed"], json!(true));
    assert_ne!(disabled_reload["current_revision"], json!(initial_revision));
    assert_eq!(disabled_reload["source_count"], json!(3));
    assert_eq!(disabled_reload["enabled_count"], json!(2));
    let health_after_disable = mail_get(internal, "/health");
    assert_eq!(health_after_disable["sources_enabled"], json!(2));

    append_mbox_message(
        &mail.thunderbird.join("Inbox"),
        "s7-28-tb-disabled@mail.example.invalid",
        "[SA3#900] S7-28 disabled source message",
        "Synthetic message appended while the Thunderbird source is disabled.",
    );
    let skipped_cycle = scan_all(internal);
    assert_eq!(skipped_cycle["mode"], json!("all"));
    assert_eq!(skipped_cycle["cycle"]["success"], json!(true));
    assert_eq!(
        skipped_cycle["cycle"]["ingest"]["sources_processed"],
        json!(2)
    );
    assert_eq!(skipped_cycle["cycle"]["ingest"]["examined"], json!(0));
    assert_eq!(skipped_cycle["cycle"]["ingest"]["new_messages"], json!(0));
    assert_storage_matches(&storage_health(internal), 21, 25, 22, 3, 8);

    // Re-enabling the source reloads a new revision and the next scan ingests
    // the message appended while it was disabled.
    let enabled = patch_source(internal, "shared-thunderbird", &json!({"enabled": true}));
    assert_eq!(enabled.status, 200, "{}", enabled.text());
    assert_eq!(enabled.json()["enabled"], json!(true));
    let enabled_reload = reload(internal);
    assert_eq!(enabled_reload["changed"], json!(true));
    assert_ne!(
        enabled_reload["current_revision"],
        disabled_reload["current_revision"]
    );
    assert_eq!(enabled_reload["enabled_count"], json!(3));
    let enabled_cycle = scan_all(internal);
    assert_eq!(enabled_cycle["cycle"]["success"], json!(true));
    assert_eq!(
        enabled_cycle["cycle"]["ingest"]["sources_processed"],
        json!(3)
    );
    let enabled_ingest = &enabled_cycle["cycle"]["ingest"];
    assert_eq!(enabled_ingest["examined"], json!(1));
    assert_eq!(enabled_ingest["new_messages"], json!(1));
    assert_eq!(enabled_ingest["occurrences_added"], json!(1));
    assert_eq!(enabled_ingest["tags_indexed"], json!(1));
    assert_storage_matches(&storage_health(internal), 22, 26, 23, 3, 8);
    assert_eq!(
        message_list(
            internal,
            "?message_id=s7-28-tb-disabled%40mail.example.invalid"
        )["count"],
        json!(1)
    );

    // Deleting a source removes only its configuration; central messages,
    // tags, occurrences, blobs and cursor audit rows remain queryable.
    let central_before_delete = storage_invariants(&storage_health(internal));
    let removed = api_request(internal, "DELETE", "/sources/shared-mbox", None);
    assert_eq!(removed.status, 200, "{}", removed.text());
    assert_eq!(removed.json()["name"], json!("shared-mbox"));
    assert_eq!(
        api_request(internal, "GET", "/sources/shared-mbox", None).status,
        404
    );
    let delete_reload = reload(internal);
    assert_eq!(delete_reload["changed"], json!(true));
    assert_eq!(delete_reload["source_count"], json!(2));
    let sources_after_delete = mail_get(internal, "/sources");
    assert_eq!(sources_after_delete["count"], json!(2));
    let storage_after_delete = storage_health(internal);
    assert_eq!(
        storage_invariants(&storage_after_delete),
        central_before_delete,
        "deleting a source must not touch central mail/blobs/cursor audit rows"
    );
    assert_eq!(storage_after_delete["sources"], json!(2));
    assert_eq!(storage_after_delete["source_files"], json!(8));
    assert_eq!(
        occurrence_list(
            internal,
            "?tag=SA3%23900&source=shared-mbox&first_only=true&limit=500"
        )["count"],
        json!(9)
    );
    assert_eq!(
        occurrence_list(internal, "?tag=SA3%23900&source=shared-mbox&limit=500")["count"],
        json!(10)
    );
    assert_eq!(
        message_list(internal, "?tag=SA3%23900&source=shared-mbox&limit=500")["count"],
        json!(10)
    );
    let verified_after_delete = mail_post(internal, "/verify-storage", None);
    assert_eq!(verified_after_delete["healthy"], json!(true));
    assert_eq!(verified_after_delete["verification"]["missing"], json!([]));
    assert_eq!(verified_after_delete["verification"]["corrupt"], json!([]));

    // Editing a source path or kind clears that source's durable cursor rows
    // immediately; the deleted source's retained audit row remains counted.
    let empty_mbox = fixture.root().join("edited-empty.mbox");
    fs::write(&empty_mbox, b"").expect("write empty edited mbox");
    let edited_kind = patch_source(internal, "shared-eml", &json!({"kind": "thunderbird"}));
    assert_eq!(edited_kind.status, 200, "{}", edited_kind.text());
    assert_eq!(edited_kind.json()["kind"], json!("thunderbird"));
    assert!(
        source_files(internal, "shared-eml").is_empty(),
        "kind edit must clear cursor rows"
    );
    let edited_path = patch_source(
        internal,
        "shared-thunderbird",
        &json!({"path": empty_mbox.to_string_lossy()}),
    );
    assert_eq!(edited_path.status, 200, "{}", edited_path.text());
    assert_eq!(
        edited_path.json()["path"],
        json!(empty_mbox.to_string_lossy())
    );
    assert!(
        source_files(internal, "shared-thunderbird").is_empty(),
        "path edit must clear cursor rows"
    );
    let edits_reload = reload(internal);
    assert_eq!(edits_reload["changed"], json!(true));
    assert_ne!(
        edits_reload["current_revision"],
        delete_reload["current_revision"]
    );
    assert_eq!(edits_reload["source_count"], json!(2));
    let storage_after_edits = storage_health(internal);
    assert_eq!(
        storage_invariants(&storage_after_edits)["messages"],
        central_before_delete["messages"]
    );
    assert_eq!(
        storage_invariants(&storage_after_edits)["tags"],
        central_before_delete["tags"]
    );
    assert_eq!(
        storage_invariants(&storage_after_edits)["occurrences"],
        central_before_delete["occurrences"]
    );
    assert_eq!(
        storage_invariants(&storage_after_edits)["raw_blobs"],
        central_before_delete["raw_blobs"]
    );
    assert_eq!(
        storage_invariants(&storage_after_edits)["body_blobs"],
        central_before_delete["body_blobs"]
    );
    assert_eq!(storage_after_edits["sources"], json!(2));
    assert_eq!(
        storage_after_edits["source_files"],
        json!(1),
        "only the deleted source's retained cursor row remains"
    );
    let verified_after_edits = mail_post(internal, "/verify-storage", None);
    assert_eq!(verified_after_edits["healthy"], json!(true));

    fixture.terminate_supervisor(supervisor);
    fixture.assert_no_leaks();
}

// ---------------------------------------------------------------------------
// 2. Session central backfill, first-tag compatibility, selection and retention
// ---------------------------------------------------------------------------

fn register_shared_sources(fixture: &SupervisorFixture, mail: &MailCopy) {
    let internal = fixture.internal_socket();
    add_source(internal, "shared-mbox", "mbox", &mail.path_text(&mail.mbox));
    add_source(internal, "shared-eml", "eml", &mail.path_text(&mail.eml));
    add_source(
        internal,
        "shared-thunderbird",
        "thunderbird",
        &mail.path_text(&mail.thunderbird),
    );
    let reloaded = reload(internal);
    assert_eq!(reloaded["changed"], json!(true));
    let scan = scan_all(internal);
    assert_eq!(scan["mode"], json!("all"));
    assert_eq!(scan["cycle"]["success"], json!(true), "{scan}");
    assert_eq!(scan["cycle"]["ingest"]["new_messages"], json!(20));
    assert_storage_matches(&storage_health(internal), 20, 24, 21, 3, 8);
}

#[test]
fn session_backfill_first_tag_selection_blobs_and_purge_retention() {
    let fixture = SupervisorFixture::new();
    let mail = MailCopy::new(&fixture);
    let supervisor = fixture.start_supervisor();
    let internal = fixture.internal_socket();
    register_shared_sources(&fixture, &mail);

    let (_created, password, pid) = create_running_session(
        &fixture,
        SESSION_ID,
        SLUG,
        &[MEETING_TAG],
        session_config(&fixture),
    );
    let generated = fs::read_to_string(fixture.generated_config(SLUG)).expect("generated config");
    assert!(generated.contains(&format!(
        "supervisor_mail_socket = \"{}\"",
        internal.display()
    )));
    let (jar, csrf) = gateway_login(&fixture, SLUG, &password);

    // Read-only global sources and default-all selection.
    let settings = gateway_get_json(&fixture, SLUG, "/api/v1/mail/settings", &jar);
    assert_eq!(settings["client_available"], json!(true), "{settings}");
    assert!(settings["client_error"].is_null());
    assert_eq!(settings["warnings"], json!([]));
    assert_eq!(settings["count"], json!(3));
    assert_eq!(
        settings["sources"]
            .as_array()
            .unwrap()
            .iter()
            .map(|source| source["name"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["shared-eml", "shared-mbox", "shared-thunderbird"]
    );
    assert_eq!(settings["mail_sources"], json!([]));
    assert_eq!(settings["default_all"], json!(true));
    assert_eq!(
        settings["selected_sources"],
        json!(["shared-eml", "shared-mbox", "shared-thunderbird"])
    );
    assert!(settings["cursor_state"].is_null());

    // Unknown/disabled selections are rejected and do not change the config.
    let invalid = gateway_put_settings(&fixture, SLUG, &jar, &csrf, &["missing-source"]);
    assert_eq!(invalid.status, 422, "{}", invalid.text());
    assert_eq!(invalid.json()["error"], json!("validation_failed"));
    assert!(invalid.json()["message"]
        .as_str()
        .unwrap()
        .contains("unknown mail source"));
    let still_default = gateway_get_json(&fixture, SLUG, "/api/v1/mail/settings", &jar);
    assert_eq!(still_default["mail_sources"], json!([]));

    // Initial backfill: first-detected tag compatibility pulls only messages
    // whose first detected tag is SA3#900. Untagged, foreign-only and
    // foreign-first/later-accepted mail is excluded; all tags remain indexed.
    let first = gateway_backfill(&fixture, SLUG, &jar, &csrf);
    assert_eq!(first["mode"], json!("first_detected"));
    assert_eq!(first["explicit_selection"], json!(false));
    assert_eq!(
        first["selected_sources"],
        json!(["shared-eml", "shared-mbox", "shared-thunderbird"])
    );
    assert_eq!(first["accepted_tags"], json!(["SA3#900"]));
    assert_eq!(first["examined"], json!(12));
    assert_eq!(first["occurrences_processed"], json!(12));
    assert_eq!(first["occurrences_skipped_source"], json!(0));
    assert_eq!(first["occurrences_deduplicated"], json!(0));
    assert_eq!(first["messages_fetched"], json!(12));
    assert_eq!(first["new_messages"], json!(11));
    assert_eq!(first["messages_skipped"], json!(1));
    assert_eq!(first["skipped"], json!(1));
    assert_eq!(first["backfill"], json!(true));
    assert_eq!(
        first["reset_reason"],
        json!("initial backfill (no stored cursor state)")
    );
    assert_eq!(first["errors"], json!([]));
    assert_eq!(first["warnings"], json!([]));
    assert_eq!(first["cursor_state"]["version"], json!(1));
    assert_eq!(first["cursor_state"]["mode"], json!("first_detected"));
    assert_eq!(first["cursor_state"]["explicit_selection"], json!(false));
    assert_eq!(first["cursor_state"]["selection_sources"], json!([]));
    assert_eq!(first["cursor_state"]["cursors"]["SA3#900"], json!(21));
    assert!(first["cursor_state"]["last_run_at"].is_string());

    let expected_ids: BTreeSet<String> = [
        "eml-s7-nested-001@mail.example.invalid",
        "eml-s7-root-001@mail.example.invalid",
        "msg-s7-mbox-001@mail.example.invalid",
        "msg-s7-mbox-002@mail.example.invalid",
        "msg-s7-mbox-006@mail.example.invalid",
        "msg-s7-mbox-007@mail.example.invalid",
        "msg-s7-mbox-009@mail.example.invalid",
        "msg-s7-mbox-010@mail.example.invalid",
        RECOVERED_ID,
        "tb-s7-archive-001@mail.example.invalid",
        "tb-s7-inbox-001@mail.example.invalid",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    let summaries = session_mail_summaries(&fixture, SLUG, &jar);
    assert_eq!(summaries.len(), expected_ids.len());
    assert_eq!(session_message_ids(&summaries), expected_ids);
    let excluded = [
        "msg-s7-mbox-003@mail.example.invalid",
        "msg-s7-mbox-004@mail.example.invalid",
        "msg-s7-mbox-005@mail.example.invalid",
        "msg-s7-mbox-008@mail.example.invalid",
        "msg-s7-mbox-013@mail.example.invalid",
        "eml-s7-deep-001@mail.example.invalid",
        "eml-s7-mbox-013@mail.example.invalid",
        "tb-s7-sa3-001@mail.example.invalid",
        "tb-s7-sa3-002@mail.example.invalid",
    ];
    assert!(excluded.iter().all(|id| !expected_ids.contains(*id)));
    let multi_group = summaries
        .iter()
        .find(|summary| summary["message_id"] == json!("msg-s7-mbox-002@mail.example.invalid"))
        .expect("multi-group message ingested");
    let multi_tags: Vec<&str> = multi_group["inference"]["meeting_tags"]
        .as_array()
        .expect("meeting_tags array")
        .iter()
        .map(|tag| tag.as_str().unwrap())
        .collect();
    assert!(multi_tags.contains(&"SA3#900"));
    assert!(multi_tags.contains(&"SA2#269"));
    let multi_tag_message = summaries
        .iter()
        .find(|summary| summary["message_id"] == json!("msg-s7-mbox-001@mail.example.invalid"))
        .expect("multi-tag message ingested");
    let all_tags: Vec<&str> = multi_tag_message["inference"]["meeting_tags"]
        .as_array()
        .expect("meeting_tags array")
        .iter()
        .map(|tag| tag.as_str().unwrap())
        .collect();
    assert!(all_tags.contains(&"SA3#900"));
    assert!(all_tags.contains(&"SA3#901"));

    // Session portable raw/body copies live in its own cache/blobs store.
    let session_folder = fixture.session_folder(SESSION_ID);
    assert_session_portable_blobs(&session_folder, &expected_ids);

    // Second backfill is incremental and idempotent: cursor persists, no new
    // rows, no re-fetch of old occurrences.
    let second = gateway_backfill(&fixture, SLUG, &jar, &csrf);
    assert_eq!(second["backfill"], json!(false));
    assert!(second["reset_reason"].is_null());
    assert_eq!(second["examined"], json!(0));
    assert_eq!(second["new_messages"], json!(0));
    assert_eq!(second["messages_fetched"], json!(0));
    assert_eq!(second["cursor_state"]["cursors"]["SA3#900"], json!(21));
    assert!(second["cursor_state"]["last_run_at"].is_string());
    assert!(first["cursor_state"]["last_run_at"].is_string());
    assert_eq!(
        session_message_ids(&session_mail_summaries(&fixture, SLUG, &jar)),
        expected_ids
    );
    let settings_after_first = gateway_get_json(&fixture, SLUG, "/api/v1/mail/settings", &jar);
    assert_eq!(
        settings_after_first["cursor_state"]["cursors"]["SA3#900"],
        json!(21)
    );
    assert_eq!(
        settings_after_first["cursor_state"]["last_run_at"],
        second["cursor_state"]["last_run_at"]
    );
    assert_eq!(settings_after_first["cursor_state"]["version"], json!(1));

    // Explicit source selection resets session cursors for backfill and only
    // imports/processes selected-source occurrences.
    let updated = gateway_put_settings(&fixture, SLUG, &jar, &csrf, &["shared-mbox"]);
    assert_eq!(updated.status, 200, "{}", updated.text());
    let updated = updated.json();
    assert_eq!(updated["mail_sources"], json!(["shared-mbox"]));
    assert_eq!(updated["default_all"], json!(false));
    assert_eq!(updated["selected_sources"], json!(["shared-mbox"]));

    let subset = gateway_backfill(&fixture, SLUG, &jar, &csrf);
    assert_eq!(subset["backfill"], json!(true));
    assert!(subset["reset_reason"]
        .as_str()
        .unwrap()
        .contains("source selection changed"));
    assert_eq!(subset["explicit_selection"], json!(true));
    assert_eq!(subset["selected_sources"], json!(["shared-mbox"]));
    assert_eq!(subset["accepted_tags"], json!(["SA3#900"]));
    assert_eq!(subset["examined"], json!(12));
    assert_eq!(subset["occurrences_skipped_source"], json!(4));
    assert_eq!(subset["occurrences_processed"], json!(8));
    assert_eq!(subset["messages_fetched"], json!(8));
    assert_eq!(subset["new_messages"], json!(0));
    assert_eq!(subset["messages_skipped"], json!(8));
    assert_eq!(subset["skipped"], json!(12));
    assert_eq!(subset["cursor_state"]["explicit_selection"], json!(true));
    assert_eq!(
        subset["cursor_state"]["selection_sources"],
        json!(["shared-mbox"])
    );
    assert_eq!(
        subset["cursor_state"]["selected_sources"],
        json!(["shared-mbox"])
    );
    assert_eq!(subset["cursor_state"]["cursors"]["SA3#900"], json!(21));
    assert!(subset["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|warning| warning
            .as_str()
            .unwrap()
            .contains("source selection changed")));
    assert_eq!(
        session_message_ids(&session_mail_summaries(&fixture, SLUG, &jar)),
        expected_ids
    );
    assert_session_portable_blobs(&session_folder, &expected_ids);

    // Empty selection means all enabled sources again, with another cursor
    // reset/backfill and no duplicate session rows.
    let cleared = gateway_put_settings(&fixture, SLUG, &jar, &csrf, &[]);
    assert_eq!(cleared.status, 200, "{}", cleared.text());
    let cleared = cleared.json();
    assert_eq!(cleared["mail_sources"], json!([]));
    assert_eq!(cleared["default_all"], json!(true));
    assert_eq!(
        cleared["selected_sources"],
        json!(["shared-eml", "shared-mbox", "shared-thunderbird"])
    );

    let all_again = gateway_backfill(&fixture, SLUG, &jar, &csrf);
    assert_eq!(all_again["backfill"], json!(true));
    assert_eq!(all_again["explicit_selection"], json!(false));
    assert_eq!(
        all_again["selected_sources"],
        json!(["shared-eml", "shared-mbox", "shared-thunderbird"])
    );
    assert_eq!(all_again["examined"], json!(12));
    assert_eq!(all_again["occurrences_skipped_source"], json!(0));
    assert_eq!(all_again["occurrences_processed"], json!(12));
    assert_eq!(all_again["new_messages"], json!(0));
    assert_eq!(all_again["messages_skipped"], json!(12));
    assert_eq!(
        all_again["cursor_state"]["explicit_selection"],
        json!(false)
    );
    assert_eq!(all_again["cursor_state"]["selection_sources"], json!([]));
    assert_eq!(
        session_message_ids(&session_mail_summaries(&fixture, SLUG, &jar)),
        expected_ids
    );

    // Snapshot central mail before purging the session.
    let storage_before = storage_health(internal);
    let health_before = mail_get(internal, "/health");
    let sources_before = mail_get(internal, "/sources");
    let messages_before = message_list(internal, "?limit=500");
    let occurrences_before = occurrence_list(internal, "?tag=SA3%23900&limit=500");
    let first_before = occurrence_list(internal, "?tag=SA3%23900&first_only=true&limit=500");
    let files_before: BTreeMap<String, Vec<Value>> =
        ["shared-eml", "shared-mbox", "shared-thunderbird"]
            .into_iter()
            .map(|name| (name.to_owned(), source_files(internal, name)))
            .collect();

    delete_and_purge_session(&fixture, SESSION_ID, SLUG);
    assert_pid_gone(pid, "purged session");

    assert_eq!(
        storage_health(internal),
        storage_before,
        "session purge must not change central mail storage or blob counts"
    );
    assert_eq!(
        mail_get(internal, "/health")["sources"],
        health_before["sources"]
    );
    assert_eq!(mail_get(internal, "/sources"), sources_before);
    assert_eq!(message_list(internal, "?limit=500"), messages_before);
    assert_eq!(
        occurrence_list(internal, "?tag=SA3%23900&limit=500"),
        occurrences_before
    );
    assert_eq!(
        occurrence_list(internal, "?tag=SA3%23900&first_only=true&limit=500"),
        first_before
    );
    for (name, expected_files) in &files_before {
        assert_eq!(
            &source_files(internal, name),
            expected_files,
            "source cursors for {name} changed after session purge"
        );
    }
    let verified_after_purge = mail_post(internal, "/verify-storage", None);
    assert_eq!(verified_after_purge["healthy"], json!(true));
    assert_eq!(verified_after_purge["verification"]["missing"], json!([]));
    assert_eq!(verified_after_purge["verification"]["corrupt"], json!([]));

    fixture.terminate_supervisor(supervisor);
    fixture.assert_no_leaks();
}

// ---------------------------------------------------------------------------
// 3. Legacy mail settings migration integration
// ---------------------------------------------------------------------------

#[test]
fn legacy_mail_settings_migration_ingests_and_backfills_after_supervisor_start() {
    let fixture = SupervisorFixture::new();
    let mail = MailCopy::new(&fixture);
    let phase7 = phase7_fixture_root();
    let migration_meta = read_json(&phase7.join("metadata/migration_cases.json"));
    let now = migration_meta["now"]
        .as_str()
        .expect("migration now")
        .to_owned();
    let absent_mbox_config = read_json(&phase7.join("configs/legacy_mail_mbox.json"));
    let fixture_path = "/srv/glue-fixtures/mail/mbox/shared.mbox";
    let metadata_mbox_name = migration_meta["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["name"] == json!("legacy_mail_mbox"))
        .expect("legacy_mail_mbox metadata")["expected"]["sources"][0]["name"]
        .as_str()
        .expect("metadata source name")
        .to_owned();
    assert_eq!(
        derive_legacy_source_name("sa3-900", MailSourceKind::Mbox, fixture_path),
        metadata_mbox_name
    );

    // Pre-supervisor migration into the supervisor's real mail dir.
    let store = CentralMailStore::open(fixture.mail_dir()).expect("open central mail store");
    assert!(list_sources(&store).expect("initial sources").is_empty());

    let mbox_path = mail.path_text(&mail.mbox);
    let mbox_name = derive_legacy_source_name("sa3-900", MailSourceKind::Mbox, &mbox_path);
    assert!(mbox_name.starts_with("legacy-sa3-900-"));
    assert_eq!(mbox_name.len(), "legacy-sa3-900-".len() + 8);

    let folder_a_path = fixture.root().join("legacy-folders/sa3-900-mbox");
    let mut mbox_config = absent_mbox_config.clone();
    mbox_config["mail"]["path"] = json!(mbox_path);
    mbox_config["source"]["base_path"] = json!(fixture.source_dir().to_string_lossy());
    let folder_a =
        MeetingFolder::create(&folder_a_path, mbox_config).expect("create legacy mbox folder");
    let migrated_a = migrate_legacy_mail_folder(&store, &folder_a, "sa3-900", &now, true)
        .expect("migrate legacy mbox folder");
    assert!(migrated_a.migration.legacy_present);
    assert!(!migrated_a.migration.reused);
    assert_eq!(migrated_a.migration.source_names(), vec![mbox_name.clone()]);
    assert_eq!(migrated_a.migration.sources[0].kind, MailSourceKind::Mbox);
    assert_eq!(migrated_a.migration.sources[0].path, mbox_path);
    assert!(migrated_a.migration.warnings.is_empty());
    assert!(migrated_a.persisted);
    assert_eq!(
        migrated_a.config.config.mail_sources,
        vec![mbox_name.clone()]
    );
    let on_disk_a_text = fs::read_to_string(folder_a_path.join("meeting.json")).unwrap();
    let on_disk_a = read_json(&folder_a_path.join("meeting.json"));
    assert_eq!(on_disk_a["mail_sources"], json!([mbox_name]));
    assert_eq!(on_disk_a["mail"]["kind"], json!("mbox"));
    assert_eq!(on_disk_a["mail"]["path"], json!(mbox_path));
    assert_eq!(
        get_source(&store, &mbox_name)
            .expect("get migrated mbox source")
            .expect("stored mbox source")
            .path,
        mbox_path
    );

    // Repeating migration reuses the source and does not rewrite config.
    let reopened_a = MeetingFolder::open(&folder_a_path).expect("reopen migrated folder");
    let repeat_a = migrate_legacy_mail_folder(&store, &reopened_a, "sa3-900", &now, true)
        .expect("repeat migration");
    assert!(repeat_a.migration.reused);
    assert_eq!(repeat_a.migration.source_names(), vec![mbox_name.clone()]);
    assert!(!repeat_a.persisted);
    assert_eq!(
        fs::read_to_string(folder_a_path.join("meeting.json")).unwrap(),
        on_disk_a_text
    );

    // Legacy EML config with rewritten eml_dir creates its own deterministic
    // source; both migrated sources coexist in the store.
    let eml_path = mail.path_text(&mail.eml);
    let eml_name = derive_legacy_source_name("sa3-900", MailSourceKind::Eml, &eml_path);
    assert_ne!(eml_name, mbox_name);
    let folder_b_path = fixture.root().join("legacy-folders/sa3-900-eml");
    let mut eml_config = read_json(&phase7.join("configs/legacy_mail_eml.json"));
    eml_config["mail"]["eml_dir"] = json!(eml_path);
    eml_config["source"]["base_path"] = json!(fixture.source_dir().to_string_lossy());
    let folder_b =
        MeetingFolder::create(&folder_b_path, eml_config).expect("create legacy eml folder");
    let migrated_b = migrate_legacy_mail_folder(&store, &folder_b, "sa3-900", &now, true)
        .expect("migrate legacy eml folder");
    assert!(migrated_b.migration.legacy_present);
    assert!(!migrated_b.migration.reused);
    assert_eq!(migrated_b.migration.source_names(), vec![eml_name.clone()]);
    assert_eq!(migrated_b.migration.sources[0].kind, MailSourceKind::Eml);
    assert_eq!(migrated_b.migration.sources[0].path, eml_path);
    assert!(migrated_b.migration.warnings.is_empty());
    assert_eq!(
        migrated_b.config.config.mail_sources,
        vec![eml_name.clone()]
    );
    let on_disk_b = read_json(&folder_b_path.join("meeting.json"));
    assert_eq!(on_disk_b["mail_sources"], json!([eml_name]));
    assert_eq!(on_disk_b["mail"]["eml_dir"], json!(eml_path));
    assert_eq!(
        list_sources(&store).expect("sources after mbox+eml").len(),
        2
    );

    // Legacy config with unknown root/meeting/mail keys migrates through the
    // same kind+path source, records mail_sources, and preserves unknown keys.
    let folder_c_path = fixture.root().join("legacy-folders/sa3-unknown");
    let mut unknown_config = read_json(&phase7.join("configs/legacy_unknown_keys.json"));
    unknown_config["mail"]["path"] = json!(mbox_path);
    unknown_config["source"]["base_path"] = json!(fixture.source_dir().to_string_lossy());
    let preserved_root = unknown_config["future_phase7_root"].clone();
    let preserved_meeting = unknown_config["meeting"]["future_meeting_hint"].clone();
    let preserved_mail = unknown_config["mail"]["future_mail_option"].clone();
    let folder_c =
        MeetingFolder::create(&folder_c_path, unknown_config).expect("create unknown-key folder");
    let migrated_c = migrate_legacy_mail_folder(&store, &folder_c, "sa3-unknown", &now, true)
        .expect("migrate unknown-key folder");
    assert!(migrated_c.migration.legacy_present);
    assert!(migrated_c.migration.reused);
    assert_eq!(migrated_c.migration.source_names(), vec![mbox_name.clone()]);
    assert!(migrated_c.migration.warnings.is_empty());
    assert!(migrated_c.persisted);
    let on_disk_c = read_json(&folder_c_path.join("meeting.json"));
    assert_eq!(on_disk_c["mail_sources"], json!([mbox_name]));
    assert_eq!(on_disk_c["future_phase7_root"], preserved_root);
    assert_eq!(
        on_disk_c["meeting"]["future_meeting_hint"],
        preserved_meeting
    );
    assert_eq!(on_disk_c["mail"]["future_mail_option"], preserved_mail);
    assert_eq!(on_disk_c["mail"]["path"], json!(mbox_path));
    assert_eq!(
        list_sources(&store)
            .expect("sources after unknown-key migration")
            .len(),
        2
    );

    // Missing-host-path fixture records the source and exact warning via the
    // migration helper only (isolated store so the live supervisor stays healthy).
    let missing_store = CentralMailStore::open(fixture.root().join("missing-path-store"))
        .expect("open missing store");
    let missing_text = fs::read_to_string(phase7.join("configs/legacy_mail_missing_path.json"))
        .expect("read missing path config");
    let missing_loaded =
        MeetingConfig::from_json_str(&missing_text).expect("parse missing path config");
    let missing_outcome =
        migrate_legacy_mail_loaded(&missing_store, &missing_loaded, "sa3-900", None, &now)
            .expect("migrate missing path fixture");
    let missing_path = "/srv/glue-fixtures/mail/mbox/missing-host.mbox";
    let expected_warning = migration_meta["host_missing_warning_template"]
        .as_str()
        .expect("warning template")
        .replace("{path}", missing_path);
    assert_eq!(
        missing_outcome.source_names(),
        vec![derive_legacy_source_name(
            "sa3-900",
            MailSourceKind::Mbox,
            missing_path
        )]
    );
    assert_eq!(missing_outcome.warnings, vec![expected_warning]);
    assert_eq!(
        list_sources(&missing_store)
            .expect("missing store sources")
            .len(),
        1
    );
    drop(missing_store);

    // Drop all pre-supervisor handles before the real supervisor opens the
    // same state directory.
    drop(folder_c);
    drop(folder_b);
    drop(folder_a);
    drop(reopened_a);
    drop(store);

    let supervisor = fixture.start_supervisor();
    let internal = fixture.internal_socket();

    let reloaded = reload(internal);
    assert_eq!(reloaded["changed"], json!(true));
    assert_eq!(reloaded["source_count"], json!(2));
    assert_eq!(reloaded["enabled_count"], json!(2));
    let mut migrated_source_names: Vec<&str> = reloaded["sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|source| source["name"].as_str().unwrap())
        .collect();
    migrated_source_names.sort_unstable();
    let mut expected_source_names = vec![mbox_name.as_str(), eml_name.as_str()];
    expected_source_names.sort_unstable();
    assert_eq!(migrated_source_names, expected_source_names);

    let scan = scan_all(internal);
    assert_eq!(scan["mode"], json!("all"));
    assert_eq!(scan["cycle"]["success"], json!(true), "{scan}");
    let ingest = &scan["cycle"]["ingest"];
    assert_eq!(ingest["sources_processed"], json!(2));
    assert_eq!(ingest["sources_succeeded"], json!(2));
    assert_eq!(ingest["sources_failed"], json!(0));
    assert_eq!(ingest["examined"], json!(17));
    assert_eq!(ingest["new_messages"], json!(16));
    assert_eq!(ingest["deduplicated_messages"], json!(1));
    assert_eq!(ingest["occurrences_added"], json!(17));
    assert_eq!(ingest["tags_indexed"], json!(20));
    assert_eq!(ingest["recovered_messages"], json!(1));
    assert_eq!(ingest["error_count"], json!(0));
    assert_eq!(ingest["all_succeeded"], json!(true));
    for result in ingest["results"].as_array().unwrap() {
        assert_eq!(result["success"], json!(true), "{result}");
        assert_eq!(result["cursor_updated"], json!(true), "{result}");
    }
    assert_storage_matches(&storage_health(internal), 16, 20, 17, 2, 5);
    assert_eq!(message_list(internal, "?limit=500")["count"], json!(16));
    let listed_sources = mail_get(internal, "/sources");
    let listed_by_name: BTreeMap<&str, &Value> = listed_sources["sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|source| (source["name"].as_str().unwrap(), source))
        .collect();
    assert_eq!(listed_by_name[mbox_name.as_str()]["kind"], json!("mbox"));
    assert_eq!(listed_by_name[mbox_name.as_str()]["path"], json!(mbox_path));
    assert_eq!(listed_by_name[eml_name.as_str()]["kind"], json!("eml"));
    assert_eq!(listed_by_name[eml_name.as_str()]["path"], json!(eml_path));
    let health = mail_get(internal, "/health");
    assert_eq!(health["sources_total"], json!(2));
    assert_eq!(health["sources_enabled"], json!(2));
    assert_eq!(health["failing_sources"], json!([]));
    assert_eq!(source_files(internal, &mbox_name).len(), 1);
    assert_eq!(source_files(internal, &eml_name).len(), 4);

    // Create a session from the persisted migrated config (selection points at
    // the migrated mbox source only) and backfill central mail.
    let migrated_config = read_json(&folder_a_path.join("meeting.json"));
    let (_created, password, pid) =
        create_running_session(&fixture, SESSION_ID, SLUG, &[MEETING_TAG], migrated_config);
    let generated = fs::read_to_string(fixture.generated_config(SLUG)).expect("generated config");
    assert!(generated.contains(&format!(
        "supervisor_mail_socket = \"{}\"",
        internal.display()
    )));
    let (jar, csrf) = gateway_login(&fixture, SLUG, &password);

    let settings = gateway_get_json(&fixture, SLUG, "/api/v1/mail/settings", &jar);
    assert_eq!(settings["client_available"], json!(true));
    assert_eq!(settings["mail_sources"], json!([mbox_name]));
    assert_eq!(settings["default_all"], json!(false));
    assert_eq!(settings["selected_sources"], json!([mbox_name]));
    assert_eq!(settings["warnings"], json!([]));

    let report = gateway_backfill(&fixture, SLUG, &jar, &csrf);
    assert_eq!(report["mode"], json!("first_detected"));
    assert_eq!(report["explicit_selection"], json!(true));
    assert_eq!(report["selected_sources"], json!([mbox_name]));
    assert_eq!(report["accepted_tags"], json!([MEETING_TAG]));
    assert_eq!(report["examined"], json!(10));
    assert_eq!(report["occurrences_skipped_source"], json!(2));
    assert_eq!(report["occurrences_processed"], json!(8));
    assert_eq!(report["messages_fetched"], json!(8));
    assert_eq!(report["new_messages"], json!(7));
    assert_eq!(report["messages_skipped"], json!(1));
    assert_eq!(report["skipped"], json!(3));
    assert_eq!(report["backfill"], json!(true));
    assert_eq!(report["errors"], json!([]));

    let migrated_expected_ids: BTreeSet<String> = [
        "msg-s7-mbox-001@mail.example.invalid",
        "msg-s7-mbox-002@mail.example.invalid",
        "msg-s7-mbox-006@mail.example.invalid",
        "msg-s7-mbox-007@mail.example.invalid",
        "msg-s7-mbox-009@mail.example.invalid",
        "msg-s7-mbox-010@mail.example.invalid",
        RECOVERED_ID,
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    let summaries = session_mail_summaries(&fixture, SLUG, &jar);
    assert_eq!(session_message_ids(&summaries), migrated_expected_ids);
    let folder = fixture.session_folder(SESSION_ID);
    assert_session_portable_blobs(&folder, &migrated_expected_ids);

    // Purging the migrated session leaves all central mail, migrated source
    // rows and cursors intact.
    let storage_before = storage_health(internal);
    let messages_before = message_list(internal, "?limit=500");
    let occurrences_before = occurrence_list(internal, "?tag=SA3%23900&limit=500");
    let sources_before = mail_get(internal, "/sources");
    delete_and_purge_session(&fixture, SESSION_ID, SLUG);
    assert_pid_gone(pid, "purged migrated session");
    assert_eq!(storage_health(internal), storage_before);
    assert_eq!(message_list(internal, "?limit=500"), messages_before);
    assert_eq!(
        occurrence_list(internal, "?tag=SA3%23900&limit=500"),
        occurrences_before
    );
    assert_eq!(mail_get(internal, "/sources"), sources_before);
    assert_eq!(source_files(internal, &mbox_name).len(), 1);
    assert_eq!(source_files(internal, &eml_name).len(), 4);
    let verified = mail_post(internal, "/verify-storage", None);
    assert_eq!(verified["healthy"], json!(true));
    assert_eq!(verified["verification"]["missing"], json!([]));
    assert_eq!(verified["verification"]["corrupt"], json!([]));

    fixture.terminate_supervisor(supervisor);
    fixture.assert_no_leaks();
}
