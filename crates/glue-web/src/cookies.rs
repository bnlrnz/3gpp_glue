//! Minimal cookie parsing and `Set-Cookie` construction for the operator
//! session cookie. No secrets are logged.

use axum::http::{header, HeaderMap, HeaderValue};

use crate::state::AppState;

fn cookie_settings(state: &AppState) -> (&str, bool) {
    match state.auth_config() {
        Some(auth) => (auth.cookie_name.as_str(), auth.secure_cookie),
        None => ("glue_session", true),
    }
}

/// Extracts one cookie value by name from all `Cookie` headers, tolerating
/// multiple cookies per header and multiple header lines.
pub(crate) fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    for value in headers.get_all(header::COOKIE) {
        let Ok(text) = value.to_str() else {
            continue;
        };
        for pair in text.split(';') {
            let Some((key, raw_value)) = pair.trim().split_once('=') else {
                continue;
            };
            if key.trim() != name {
                continue;
            }
            let value = raw_value.trim();
            let value = value
                .strip_prefix('"')
                .and_then(|inner| inner.strip_suffix('"'))
                .unwrap_or(value);
            if !value.is_empty() {
                return Some(value.to_owned());
            }
        }
    }
    None
}

/// Cookie path currently used for direct session/role cookies.
///
/// The structured helper supports a future per-session prefix path (Phase 7
/// S7-12); the Phase 6 direct runner serves at the root, so `Path=/`.
pub(crate) fn cookie_path(_state: &AppState) -> &'static str {
    "/"
}

/// Builds a `Set-Cookie` value for an explicit path with `HttpOnly`,
/// `SameSite=Lax`, optional `Max-Age` and the configured `Secure` flag.
pub(crate) fn set_cookie_value_for_path(
    state: &AppState,
    value: &str,
    max_age: Option<u64>,
    path: &str,
) -> String {
    let (name, secure) = cookie_settings(state);
    let mut output = format!("{name}={value}; Path={path}; HttpOnly; SameSite=Lax");
    if let Some(max_age) = max_age {
        output.push_str("; Max-Age=");
        output.push_str(&max_age.to_string());
    }
    if secure {
        output.push_str("; Secure");
    }
    output
}

/// Builds a `Set-Cookie` value with `HttpOnly`, `SameSite=Lax`, the configured
/// cookie path, optional `Max-Age` and the configured `Secure` flag.
pub(crate) fn set_cookie_value(state: &AppState, value: &str, max_age: Option<u64>) -> String {
    let path = cookie_path(state);
    set_cookie_value_for_path(state, value, max_age, path)
}

/// Appends a `Set-Cookie` header when the value is a valid header value.
pub(crate) fn append_set_cookie(headers: &mut HeaderMap, value: String) {
    if let Ok(header_value) = HeaderValue::from_str(&value) {
        headers.append(header::SET_COOKIE, header_value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_multiple_cookies_and_multiple_headers() {
        let mut headers = HeaderMap::new();
        headers.append(
            header::COOKIE,
            HeaderValue::from_static("theme=dark; glue_session=first-value; other=1"),
        );
        headers.append(
            header::COOKIE,
            HeaderValue::from_static("glue_session=second-value"),
        );
        assert_eq!(
            cookie_value(&headers, "glue_session").as_deref(),
            Some("first-value")
        );
        assert_eq!(cookie_value(&headers, "theme").as_deref(), Some("dark"));
        assert_eq!(cookie_value(&headers, "missing"), None);

        let mut quoted = HeaderMap::new();
        quoted.insert(
            header::COOKIE,
            HeaderValue::from_static("glue_session=\"quoted\""),
        );
        assert_eq!(
            cookie_value(&quoted, "glue_session").as_deref(),
            Some("quoted")
        );

        let mut empty = HeaderMap::new();
        empty.insert(header::COOKIE, HeaderValue::from_static("glue_session="));
        assert_eq!(cookie_value(&empty, "glue_session"), None);
    }
}
