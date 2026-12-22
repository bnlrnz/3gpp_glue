//! Operator authentication, sessions, CSRF protection and cookie helpers.
//!
//! # Usage
//!
//! - `is_operator` / `session_for_request` inspect the configured session
//!   cookie for the current request.
//! - `require_operator_page` protects SSR page/action routes and redirects
//!   unauthenticated browsers with `303 See Other` to `/<prefix>/login?next=...`
//!   (or `/login?next=...` when no session prefix is configured).
//! - `require_operator_api` protects JSON/API routes and returns `401` JSON.
//! - `verify_csrf` checks a supplied token (form field `_csrf` or header
//!   `X-CSRF-Token`) against the current session in constant time.
//! - `require_csrf` returns a `403` JSON response when verification fails.
//!
//! Login (`GET`/`POST /login`) is mounted only for roles with operator auth
//! configured (for role `session`: a `[meetings].credential_hash` or legacy
//! `[auth]` credential). A missing or invalid CSRF token on login returns
//! `403`; an invalid operator token returns `401` with the login form and
//! leaves the session unauthenticated and unrotated. On success the session ID
//! rotates and the cookie is set to the new opaque server-side session ID.

use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::json;

use crate::cookies;
use crate::state::{AppState, Session, SESSION_TTL_SECONDS};
use crate::templates::{render_response, LoginTemplate, PageShell};

/// Constant-time string comparison. The loop always walks the longer input
/// (zero-padding the shorter one) so length is not leaked by an early return.
pub fn constant_time_eq(left: &str, right: &str) -> bool {
    let left = left.as_bytes();
    let right = right.as_bytes();
    let max_len = left.len().max(right.len());
    let mut difference = left.len() ^ right.len();
    for index in 0..max_len {
        let left_byte = left.get(index).copied().unwrap_or(0);
        let right_byte = right.get(index).copied().unwrap_or(0);
        difference |= usize::from(left_byte ^ right_byte);
    }
    difference == 0
}

/// Validates a redirect target: must be an absolute local path starting with
/// `/`, must not start with `//`, and must not contain backslashes, control
/// characters, dot-segment traversal (`.`, `..`) or percent-encoded slash,
/// backslash or dot sequences. Anything else collapses to `/`.
pub fn safe_next_path(value: &str) -> String {
    if value
        .chars()
        .any(|character| character == '\\' || character.is_control())
    {
        return "/".to_owned();
    }
    let value = value.trim();
    if !value.starts_with('/') || value.starts_with("//") {
        return "/".to_owned();
    }
    let path = value.split(['?', '#']).next().unwrap_or("");
    let lowercase = path.to_ascii_lowercase();
    if lowercase.contains("%2e") || lowercase.contains("%2f") || lowercase.contains("%5c") {
        return "/".to_owned();
    }
    if path
        .split('/')
        .any(|segment| segment == "." || segment == "..")
    {
        return "/".to_owned();
    }
    value.to_owned()
}

/// Validates `next` and maps it onto the session's public prefix (if any).
///
/// Internal paths such as `/` or `/?tab=conflicts` become `/<slug>/` or
/// `/<slug>/?tab=conflicts`; already-prefixed local paths are kept as-is; all
/// non-local or unsafe values collapse to the prefixed session root.
pub(crate) fn safe_next_for_state(state: &AppState, value: &str) -> String {
    let safe = safe_next_path(value);
    state.public_url(&safe)
}

/// Percent-encodes a query component using RFC 3986 unreserved characters.
fn percent_encode_component(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push('%');
            encoded.push(char::from(HEX[usize::from(byte >> 4)]));
            encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    encoded
}

pub(crate) fn login_href(state: &AppState, next_path: &str) -> String {
    let next = safe_next_for_state(state, next_path);
    format!(
        "{}?next={}",
        state.public_url("/login"),
        percent_encode_component(&next)
    )
}

/// Returns the current valid server-side session for the request cookie.
pub fn session_for_request(state: &AppState, headers: &HeaderMap) -> Option<Session> {
    state
        .session_for_headers(headers)
        .map(|(_, session)| session)
}

/// Whether the request carries an authenticated, unexpired operator session.
pub fn is_operator(state: &AppState, headers: &HeaderMap) -> bool {
    session_for_request(state, headers).is_some_and(|session| session.authenticated())
}

/// The CSRF token of the current valid session, if any.
pub fn csrf_token(state: &AppState, headers: &HeaderMap) -> Option<String> {
    session_for_request(state, headers).map(|session| session.csrf_token().to_owned())
}

fn csrf_from_request(headers: &HeaderMap, form_token: Option<&str>) -> Option<String> {
    if let Some(token) = form_token {
        if !token.is_empty() {
            return Some(token.to_owned());
        }
    }
    headers
        .get("x-csrf-token")
        .and_then(|value| value.to_str().ok())
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
}

/// Verifies a CSRF token supplied as a form field or the `X-CSRF-Token`
/// header against the current session's token using constant-time comparison.
pub fn verify_csrf(state: &AppState, headers: &HeaderMap, form_token: Option<&str>) -> bool {
    let Some(session) = session_for_request(state, headers) else {
        return false;
    };
    let Some(supplied) = csrf_from_request(headers, form_token) else {
        return false;
    };
    let expected = session.csrf_token();
    !expected.is_empty() && !supplied.is_empty() && constant_time_eq(expected, &supplied)
}

/// Requires an authenticated operator for a page/action route.
///
/// Returns a `303 See Other` redirect to `/login?next=...` when unauthorized.
pub fn require_operator_page(
    state: &AppState,
    headers: &HeaderMap,
    next_path: &str,
) -> Result<(), Response> {
    if is_operator(state, headers) {
        return Ok(());
    }
    let location = login_href(state, next_path);
    let fallback = state.public_url("/login");
    let location = HeaderValue::from_str(&location).unwrap_or_else(|_| {
        HeaderValue::from_str(&fallback).unwrap_or_else(|_| HeaderValue::from_static("/"))
    });
    Err(redirect_303(location).into_response())
}

/// Requires an authenticated operator for a JSON/API route.
///
/// Returns `401 Unauthorized` with a small JSON error body when unauthorized.
pub fn require_operator_api(state: &AppState, headers: &HeaderMap) -> Result<(), Response> {
    if is_operator(state, headers) {
        return Ok(());
    }
    Err((
        StatusCode::UNAUTHORIZED,
        Json(json!({ "error": "operator authentication required" })),
    )
        .into_response())
}

/// Requires a valid CSRF token for a mutation, returning `403` JSON on failure.
pub fn require_csrf(
    state: &AppState,
    headers: &HeaderMap,
    form_token: Option<&str>,
) -> Result<(), Response> {
    if verify_csrf(state, headers, form_token) {
        Ok(())
    } else {
        Err((
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "invalid or missing CSRF token" })),
        )
            .into_response())
    }
}

fn redirect_303(location: HeaderValue) -> impl IntoResponse {
    (StatusCode::SEE_OTHER, [(header::LOCATION, location)])
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct LoginQuery {
    #[serde(default)]
    next: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct LoginForm {
    #[serde(default)]
    token: String,
    #[serde(rename = "_csrf", default)]
    csrf: Option<String>,
    #[serde(default)]
    next: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct LogoutForm {
    #[serde(rename = "_csrf", default)]
    csrf: Option<String>,
}

pub(crate) async fn login_page(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<LoginQuery>,
) -> Response {
    let next = safe_next_for_state(&state, query.next.as_deref().unwrap_or(""));
    let (session_id, session, created) = match state.session_for_headers(&headers) {
        Some((session_id, session)) => (session_id, session, false),
        None => {
            let new_session = state.create_anonymous_session();
            (new_session.id, new_session.session, true)
        }
    };
    let shell = PageShell::new(&state, Some(&session), "login", "/login");
    let template = LoginTemplate {
        shell,
        error: None,
        csrf_token: session.csrf_token().to_owned(),
        next,
    };
    let mut response = render_response(&template, StatusCode::OK);
    if created {
        cookies::append_set_cookie(
            response.headers_mut(),
            cookies::set_cookie_value(&state, &session_id, Some(SESSION_TTL_SECONDS)),
        );
    }
    response
}

pub(crate) async fn login_submit(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<LoginQuery>,
    body: Bytes,
) -> Response {
    let Ok(form) = serde_urlencoded::from_bytes::<LoginForm>(&body) else {
        return (StatusCode::BAD_REQUEST, "invalid login form").into_response();
    };
    let next_raw = form
        .next
        .as_deref()
        .filter(|value| !value.is_empty())
        .or(query.next.as_deref())
        .unwrap_or("");
    let next = safe_next_for_state(&state, next_raw);

    let Some((session_id, session)) = state.session_for_headers(&headers) else {
        let fresh = state.create_anonymous_session();
        return login_failure(
            &state,
            &fresh.session,
            Some(&fresh.id),
            StatusCode::FORBIDDEN,
            "Your session expired. Try again.",
            next,
        );
    };

    let csrf_ok = match csrf_from_request(&headers, form.csrf.as_deref()) {
        Some(supplied) => {
            !session.csrf_token().is_empty() && constant_time_eq(session.csrf_token(), &supplied)
        }
        None => false,
    };
    if !csrf_ok {
        return login_failure(
            &state,
            &session,
            None,
            StatusCode::FORBIDDEN,
            "Your session expired. Try again.",
            next,
        );
    }

    if !state.has_operator_credential() {
        return login_failure(
            &state,
            &session,
            None,
            StatusCode::FORBIDDEN,
            "Operator access is not configured.",
            next,
        );
    }

    if !state.verify_operator_token_async(&form.token).await {
        return login_failure(
            &state,
            &session,
            None,
            StatusCode::UNAUTHORIZED,
            "Invalid operator token.",
            next,
        );
    }

    let rotated = state.rotate_to_operator(Some(&session_id));
    let fallback = state.public_url("/");
    let location = HeaderValue::from_str(&next).unwrap_or_else(|_| {
        HeaderValue::from_str(&fallback).unwrap_or_else(|_| HeaderValue::from_static("/"))
    });
    let mut response = redirect_303(location).into_response();
    cookies::append_set_cookie(
        response.headers_mut(),
        cookies::set_cookie_value(&state, &rotated.id, Some(SESSION_TTL_SECONDS)),
    );
    response
}

fn login_failure(
    state: &AppState,
    session: &Session,
    new_session_id: Option<&str>,
    status: StatusCode,
    error: &str,
    next: String,
) -> Response {
    let mut response = render_login(state, session, Some(error.to_owned()), next, status);
    if let Some(session_id) = new_session_id {
        cookies::append_set_cookie(
            response.headers_mut(),
            cookies::set_cookie_value(state, session_id, Some(SESSION_TTL_SECONDS)),
        );
    }
    response
}

pub(crate) async fn logout(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let form = if body.is_empty() {
        LogoutForm::default()
    } else {
        serde_urlencoded::from_bytes::<LogoutForm>(&body).unwrap_or_default()
    };
    if let Err(response) = require_operator_page(&state, &headers, "/") {
        return response;
    }
    if let Err(response) = require_csrf(&state, &headers, form.csrf.as_deref()) {
        return response;
    }
    if let Some((session_id, _)) = state.session_for_headers(&headers) {
        state.remove_session(&session_id);
    }
    let fallback = state.public_url("/");
    let location =
        HeaderValue::from_str(&fallback).unwrap_or_else(|_| HeaderValue::from_static("/"));
    let mut response = redirect_303(location).into_response();
    cookies::append_set_cookie(
        response.headers_mut(),
        cookies::set_cookie_value(&state, "", Some(0)),
    );
    response
}

/// Renders the login template helper signature used by tests and pages that
/// need to inspect it directly.
pub(crate) fn render_login(
    state: &AppState,
    session: &Session,
    error: Option<String>,
    next: String,
    status: StatusCode,
) -> Response {
    let shell = PageShell::new(state, Some(session), "login", "/login");
    let template = LoginTemplate {
        shell,
        error,
        csrf_token: session.csrf_token().to_owned(),
        next,
    };
    render_response(&template, status)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constant_time_eq_handles_equal_unequal_and_length_differences() {
        assert!(constant_time_eq("", ""));
        assert!(constant_time_eq("operator-token", "operator-token"));
        assert!(!constant_time_eq("operator-token", "operator-tokeN"));
        assert!(!constant_time_eq("operator-token", "operator-token-extra"));
        assert!(!constant_time_eq("short", "longer-value"));
        assert!(!constant_time_eq("", "x"));
    }

    #[test]
    fn safe_next_path_rejects_external_protocol_relative_and_control_chars() {
        assert_eq!(safe_next_path("/activity?page=2"), "/activity?page=2");
        assert_eq!(safe_next_path("/"), "/");
        assert_eq!(safe_next_path(""), "/");
        assert_eq!(safe_next_path("//evil.example"), "/");
        assert_eq!(safe_next_path("///evil.example"), "/");
        assert_eq!(safe_next_path("https://evil.example/"), "/");
        assert_eq!(safe_next_path("http://evil.example/"), "/");
        assert_eq!(safe_next_path("/\\evil.example"), "/");
        assert_eq!(safe_next_path("/ok\r\nSet-Cookie: bad"), "/");
        assert_eq!(safe_next_path("/ok\n"), "/");
        assert_eq!(safe_next_path("/ok\x00bad"), "/");
        assert_eq!(safe_next_path("relative/path"), "/");
        assert_eq!(safe_next_path(" /health "), "/health");
    }
}
