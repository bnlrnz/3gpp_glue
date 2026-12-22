//! Process-level integration test for supervisor-triggered session operations
//! (sync/finalize/fetch/export) over the session internal Unix socket and
//! gateway blocking of session `/internal` paths.

mod support_supervisor;

use serde_json::{json, Value};
use support_supervisor::{get, post_empty, post_json, SupervisorFixture, WAIT_TIMEOUT};

const SESSION_ID: &str = "sa3-900";
const SLUG: &str = "sa3-900";
const MEETING_ID: &str = "SA3#900";

fn meeting_config(fixture: &SupervisorFixture) -> Value {
    json!({
        "schema_version": 1,
        "meeting": {
            "id": MEETING_ID,
            "title": "SA3#900 Trigger Test",
            "timezone": "UTC",
            "days": ["2026-12-23"],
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
        }
    })
}

#[test]
fn supervisor_triggers_session_operations_and_gateway_blocks_internal_paths() {
    let fixture = SupervisorFixture::new();
    let supervisor_pid = fixture.start_supervisor();
    let response = post_json(
        fixture.internal_socket(),
        "/internal/v1/meetings/sessions",
        &json!({
            "id": SESSION_ID,
            "slug": SLUG,
            "meeting_tags": [MEETING_ID],
            "config": meeting_config(&fixture),
            "auto_start": true
        }),
    );
    assert_eq!(
        response.status,
        201,
        "create session failed: {}",
        response.text()
    );
    let created = response.json();
    if let Some(pid) = created["session"]["pid"].as_i64() {
        fixture.track_session_pid(pid);
    }

    // Wait for the real session process to report running through the
    // supervisor status endpoint.
    let status = support_supervisor::poll_until_timeout("session running", WAIT_TIMEOUT, || {
        let response = get(
            fixture.internal_socket(),
            &format!("/internal/v1/meetings/sessions/{SESSION_ID}/status"),
        );
        if response.status == 200 && response.json()["session"]["state"] == "running" {
            Ok(Some(response))
        } else {
            Ok(None)
        }
    });
    assert_eq!(status.json()["session"]["state"], "running");

    for operation in ["sync", "finalize", "fetch", "export"] {
        let triggered = post_empty(
            fixture.internal_socket(),
            &format!("/internal/v1/meetings/sessions/{SESSION_ID}/{operation}"),
        );
        assert_eq!(
            triggered.status,
            200,
            "trigger {operation} failed: {}",
            triggered.text()
        );
        let body = triggered.json();
        assert_eq!(
            body["operation"],
            operation,
            "unexpected operation: {}",
            triggered.text()
        );
        assert!(
            body["result"]["operation_id"]
                .as_i64()
                .is_some_and(|id| id > 0),
            "missing operation_id for {operation}: {}",
            triggered.text()
        );
        assert!(
            body["result"]["outcome"].is_object(),
            "missing outcome for {operation}: {}",
            triggered.text()
        );
    }

    // Session operations are recorded in the sidecar control DB.
    let session_status = get(
        fixture.internal_socket(),
        &format!("/internal/v1/meetings/sessions/{SESSION_ID}/status"),
    );
    assert_eq!(session_status.status, 200);
    let counts = &session_status.json()["counts"];
    assert!(
        counts["operations"].as_u64().unwrap_or(0) >= 4,
        "expected recorded session operations, got {}",
        session_status.text()
    );

    // Public gateway must not proxy session internal supervisor endpoints.
    for path in [
        format!("/{SLUG}/internal/v1/supervisor/sync"),
        format!("/{SLUG}/internal/v1/supervisor/finalize"),
        format!("/{SLUG}/internal/v1/health"),
    ] {
        let response = post_empty(fixture.public_socket(), &path);
        assert_eq!(
            response.status,
            404,
            "gateway must hide {path}: {}",
            response.text()
        );
        assert!(!response.text().contains("operation_id"));
    }

    // Delete/purge to stop the session cleanly; fixture Drop kills leftovers.
    let deleted = support_supervisor::delete(
        fixture.internal_socket(),
        &format!("/internal/v1/meetings/sessions/{SESSION_ID}"),
    );
    assert_eq!(deleted.status, 200, "delete failed: {}", deleted.text());
    let purged = post_json(
        fixture.internal_socket(),
        &format!("/internal/v1/meetings/sessions/{SESSION_ID}/purge"),
        &json!({"confirmation": SLUG}),
    );
    assert_eq!(purged.status, 200, "purge failed: {}", purged.text());
    fixture.terminate_supervisor(supervisor_pid);
    fixture.assert_no_leaks();
}
