//! Shared prefix-aware OpenAPI 3.0.3 helpers and offline document validation.
//!
//! Mirko session processes are served behind the shared public gateway under
//! `/<slug>/`; their typed API stays mounted at `/api/v1` on the internal
//! listener. [`apply_session_gateway_metadata`] keeps OpenAPI path keys
//! root-relative (`/api/v1/...`) and records the public gateway prefix,
//! cookie name/path and resolution rules as deterministic document metadata
//! (`servers`, `x-gateway-prefix`, `x-session-auth` and the `sessionCookie`
//! security scheme). Clients resolve path keys against `servers[0].url` to
//! obtain public URLs such as `/<slug>/api/v1/mail/settings`.
//!
//! [`validate_openapi_document`] is the shared offline structural validator
//! used by tests for both the Mirko session and public SA3 documents.

use std::fmt;

use serde_json::Value;

/// OpenAPI version emitted by Glue's generated documents.
pub const OPENAPI_VERSION: &str = "3.0.3";
/// Default session cookie name when `[auth].cookie_name` is absent.
pub const DEFAULT_SESSION_COOKIE_NAME: &str = "glue_session";
/// Session API base path on the internal listener and within the public
/// gateway prefix.
pub const SESSION_API_BASE_PATH: &str = "/api/v1";
/// Maximum public session prefix segment length in bytes.
pub const MAX_SESSION_PREFIX_SEGMENT_BYTES: usize = 128;

const HTTP_METHODS: [&str; 8] = [
    "get", "put", "post", "delete", "options", "head", "patch", "trace",
];

/// Errors returned by prefix normalization and OpenAPI metadata helpers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenApiError(String);

impl OpenApiError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }

    /// Bounded human-readable validation/metadata error.
    pub fn message(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for OpenApiError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for OpenApiError {}

/// Normalizes a public session prefix to a single safe segment `/<slug>`.
///
/// Empty input, `/` and an omitted prefix normalize to the empty string
/// (legacy root-served session). Any other value must start with `/`, contain
/// exactly one non-empty segment of at most [`MAX_SESSION_PREFIX_SEGMENT_BYTES`]
/// ASCII letters/digits/`-`/`_`, and have no query, fragment or traversal.
pub fn normalize_session_prefix(value: &str) -> Result<String, OpenApiError> {
    if value.is_empty() || value == "/" {
        return Ok(String::new());
    }
    let Some(segment) = value.strip_prefix('/') else {
        return Err(OpenApiError::new(
            "session prefix must be empty, `/` or start with `/`",
        ));
    };
    if segment.is_empty() {
        return Err(OpenApiError::new(
            "session prefix must include a single path segment after `/`",
        ));
    }
    if segment.len() > MAX_SESSION_PREFIX_SEGMENT_BYTES {
        return Err(OpenApiError::new(format!(
            "session prefix segment must be at most {MAX_SESSION_PREFIX_SEGMENT_BYTES} bytes"
        )));
    }
    if segment.contains('/') {
        return Err(OpenApiError::new(
            "session prefix must be a single path segment with no additional `/`",
        ));
    }
    if !segment
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(OpenApiError::new(
            "session prefix segment must contain only ASCII letters, digits, `-` or `_`",
        ));
    }
    Ok(format!("/{segment}"))
}

/// Validates a session cookie name (RFC 6265 token characters, non-empty).
pub fn validate_cookie_name(cookie_name: &str) -> Result<&str, OpenApiError> {
    if cookie_name.is_empty()
        || !cookie_name.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'!' | b'#'
                        | b'$'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
    {
        return Err(OpenApiError::new(
            "session cookie name must be a non-empty RFC 6265 token",
        ));
    }
    Ok(cookie_name)
}

/// Cookie `Path` for a normalized session prefix: `/<slug>` or `/`.
pub fn session_cookie_path(prefix: &str) -> Result<String, OpenApiError> {
    let prefix = normalize_session_prefix(prefix)?;
    if prefix.is_empty() {
        Ok("/".to_owned())
    } else {
        Ok(prefix)
    }
}

/// Public API base path resolved through the gateway: `/<slug>/api/v1` or
/// `/api/v1`.
pub fn public_api_base_path(prefix: &str) -> Result<String, OpenApiError> {
    let prefix = normalize_session_prefix(prefix)?;
    Ok(format!("{prefix}{SESSION_API_BASE_PATH}"))
}

/// Resolves an internal root-relative path (`/api/v1/...`) to its public path
/// under the session prefix, matching `servers[0].url` resolution.
pub fn resolve_public_path(prefix: &str, root_relative_path: &str) -> Result<String, OpenApiError> {
    let prefix = normalize_session_prefix(prefix)?;
    if !root_relative_path.starts_with('/') || root_relative_path.starts_with("//") {
        return Err(OpenApiError::new(format!(
            "path `{root_relative_path}` must be root-relative starting with `/`"
        )));
    }
    Ok(format!("{prefix}{root_relative_path}"))
}

/// Resolves one OpenAPI path key against `servers[0].url` exactly as a client
/// should: root server `/` leaves the key unchanged, `/<slug>` prefixes it.
pub fn resolve_document_path(document: &Value, path_key: &str) -> Result<String, OpenApiError> {
    if !path_key.starts_with('/') || path_key.starts_with("//") {
        return Err(OpenApiError::new(format!(
            "OpenAPI path key `{path_key}` must be root-relative"
        )));
    }
    let server_url = document
        .get("servers")
        .and_then(Value::as_array)
        .and_then(|servers| servers.first())
        .and_then(|server| server.get("url"))
        .and_then(Value::as_str)
        .ok_or_else(|| OpenApiError::new("OpenAPI document has no servers[0].url"))?;
    if server_url == "/" {
        return Ok(path_key.to_owned());
    }
    let prefix = server_url.strip_suffix('/').unwrap_or(server_url);
    let normalized_prefix = normalize_session_prefix(prefix)?;
    resolve_public_path(&normalized_prefix, path_key)
}

/// Deterministic `x-gateway-prefix` metadata for a session document.
///
/// Path keys remain root-relative; `servers[0].url` carries `/<slug>` (or
/// `/`), so resolving a key against the server URL yields the public URL.
pub fn gateway_prefix_metadata(prefix: &str) -> Result<Value, OpenApiError> {
    let prefix = normalize_session_prefix(prefix)?;
    let server_url = if prefix.is_empty() {
        "/".to_owned()
    } else {
        prefix.clone()
    };
    let public_base_path = format!("{prefix}{SESSION_API_BASE_PATH}");
    let cookie_path = if prefix.is_empty() {
        "/".to_owned()
    } else {
        prefix.clone()
    };
    let mount = if prefix.is_empty() {
        "root `/`".to_owned()
    } else {
        format!("`{prefix}/`")
    };
    Ok(serde_json::json!({
        "prefix": prefix,
        "serverUrl": server_url,
        "publicBasePath": public_base_path,
        "internalBasePath": SESSION_API_BASE_PATH,
        "cookiePath": cookie_path,
        "pathKeys": "root-relative",
        "resolveAgainst": "servers[0].url",
        "note": format!(
            "Path keys stay root-relative (`/api/v1/...`) and resolve against `servers[0].url` (`{server_url}`) to public paths under `{public_base_path}`. The session process serves `{SESSION_API_BASE_PATH}` on its internal listener; the shared public gateway mounts this session at {mount} and routes it with the public prefix stripped. Session cookies are scoped to `{cookie_path}`; mutations require CSRF via `X-CSRF-Token`, `_csrf` query or JSON body `_csrf`."
        )
    }))
}

/// Deterministic `x-session-auth` metadata with actual cookie name/path and
/// public login/session paths for the configured prefix.
pub fn session_auth_metadata(prefix: &str, cookie_name: &str) -> Result<Value, OpenApiError> {
    let prefix = normalize_session_prefix(prefix)?;
    let cookie_name = validate_cookie_name(cookie_name)?;
    let cookie_path = session_cookie_path(&prefix)?;
    let public_path = |path: &str| -> String {
        if prefix.is_empty() {
            path.to_owned()
        } else {
            format!("{prefix}{path}")
        }
    };
    let scope_note = if prefix.is_empty() {
        "Legacy direct sessions without a prefix keep root-relative paths and a `Path=/` cookie."
            .to_owned()
    } else {
        format!(
            "The cookie is scoped to `{cookie_path}` so sibling `/<slug>/` sessions on the same host do not share authentication state."
        )
    };
    Ok(serde_json::json!({
        "securityScheme": "sessionCookie",
        "cookieName": cookie_name,
        "cookiePath": cookie_path,
        "publicPrefix": prefix,
        "loginPath": public_path("/login"),
        "logoutPath": public_path("/logout"),
        "sessionPath": public_path("/api/session"),
        "internalLoginPath": "/login",
        "internalSessionPath": "/api/session",
        "note": format!(
            "Per-session HttpOnly cookie `{cookie_name}` is issued by `/login` through the session path and cleared by `/logout`; it is scoped to `{cookie_path}`. {scope_note} Mutations require CSRF via `X-CSRF-Token`, `_csrf` query or JSON body `_csrf`."
        )
    }))
}

/// Applies deterministic prefix/cookie/server/auth metadata to a session
/// OpenAPI document in place.
///
/// Existing path keys are left root-relative; the document's `servers`,
/// `x-gateway-prefix`, `x-session-auth` and `sessionCookie` security scheme
/// are replaced with metadata derived from `prefix` and `cookie_name`.
pub fn apply_session_gateway_metadata(
    document: &mut Value,
    prefix: &str,
    cookie_name: &str,
) -> Result<(), OpenApiError> {
    let prefix = normalize_session_prefix(prefix)?;
    let cookie_name = validate_cookie_name(cookie_name)?;
    let gateway = gateway_prefix_metadata(&prefix)?;
    let auth = session_auth_metadata(&prefix, cookie_name)?;
    let server_url = gateway
        .get("serverUrl")
        .and_then(Value::as_str)
        .unwrap_or("/")
        .to_owned();
    let cookie_path = auth
        .get("cookiePath")
        .and_then(Value::as_str)
        .unwrap_or("/")
        .to_owned();
    let object = document
        .as_object_mut()
        .ok_or_else(|| OpenApiError::new("OpenAPI document must be a JSON object"))?;
    object.insert(
        "servers".to_owned(),
        serde_json::json!([{ "url": server_url }]),
    );
    object.insert("x-gateway-prefix".to_owned(), gateway);
    object.insert("x-session-auth".to_owned(), auth);
    let schemes = object
        .get_mut("components")
        .and_then(Value::as_object_mut)
        .and_then(|components| components.get_mut("securitySchemes"))
        .and_then(Value::as_object_mut)
        .ok_or_else(|| OpenApiError::new("OpenAPI document has no securitySchemes"))?;
    let session_cookie = schemes
        .get_mut("sessionCookie")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| OpenApiError::new("OpenAPI document has no sessionCookie scheme"))?;
    session_cookie.insert("name".to_owned(), Value::String(cookie_name.to_owned()));
    session_cookie.insert(
        "description".to_owned(),
        Value::String(format!(
            "HttpOnly per-session authentication cookie `{cookie_name}` issued by `/login` and cleared by `/logout`; the cookie Path is `{cookie_path}` (`/<slug>` under the shared public gateway or `/` for legacy direct sessions). Required on every documented route."
        )),
    );
    Ok(())
}

/// Offline structural validation for generated OpenAPI 3.0.3 documents.
///
/// Checks the OpenAPI version, info block, relative servers/path keys, unique
/// non-empty operationIds, non-empty responses with a 2xx entry, declared path
/// parameters, internal-only `$ref` resolution and absence of external URLs or
/// common absolute host filesystem paths.
pub fn validate_openapi_document(document: &Value) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    let Some(root) = document.as_object() else {
        return Err(vec!["document root must be a JSON object".to_owned()]);
    };
    if root.get("openapi").and_then(Value::as_str) != Some(OPENAPI_VERSION) {
        errors.push(format!("openapi must be `{OPENAPI_VERSION}`"));
    }
    for field in ["title", "version"] {
        if !root
            .get("info")
            .and_then(|info| info.get(field))
            .and_then(Value::as_str)
            .is_some_and(|value| !value.is_empty())
        {
            errors.push(format!("info.{field} must be a non-empty string"));
        }
    }
    match root.get("servers").and_then(Value::as_array) {
        Some(servers) if !servers.is_empty() => {
            for (index, server) in servers.iter().enumerate() {
                match server.get("url").and_then(Value::as_str) {
                    Some(url) if url.starts_with('/') && !url.starts_with("//") => {}
                    Some(url) => errors.push(format!(
                        "servers[{index}].url `{url}` must be root-relative"
                    )),
                    None => errors.push(format!("servers[{index}].url must be a string")),
                }
            }
        }
        _ => errors.push("servers must be a non-empty array".to_owned()),
    }
    let Some(paths) = root.get("paths").and_then(Value::as_object) else {
        errors.push("paths must be an object".to_owned());
        return Err(errors);
    };
    if paths.is_empty() {
        errors.push("paths must not be empty".to_owned());
    }
    let mut operation_ids = std::collections::BTreeSet::new();
    for (path, item) in paths {
        if !path.starts_with('/') || path.starts_with("//") {
            errors.push(format!("path key `{path}` must be root-relative"));
        }
        let Some(item_object) = item.as_object() else {
            errors.push(format!("path item `{path}` must be an object"));
            continue;
        };
        let path_level_params = item_object
            .get("parameters")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for (method, operation) in item_object {
            if method == "parameters" {
                continue;
            }
            if !HTTP_METHODS.contains(&method.as_str()) {
                errors.push(format!("path `{path}` has unknown field `{method}`"));
                continue;
            }
            let Some(operation_object) = operation.as_object() else {
                errors.push(format!("{method} {path}: operation must be an object"));
                continue;
            };
            match operation_object.get("operationId").and_then(Value::as_str) {
                Some(id) if !id.is_empty() => {
                    if !operation_ids.insert(id.to_owned()) {
                        errors.push(format!("duplicate operationId `{id}`"));
                    }
                }
                _ => errors.push(format!("{method} {path}: missing operationId")),
            }
            if !operation_object
                .get("summary")
                .and_then(Value::as_str)
                .is_some_and(|summary| !summary.is_empty())
            {
                errors.push(format!("{method} {path}: missing summary"));
            }
            match operation_object.get("responses").and_then(Value::as_object) {
                Some(responses) if !responses.is_empty() => {
                    if !responses.keys().any(|code| code.starts_with('2')) {
                        errors.push(format!("{method} {path}: missing 2xx response"));
                    }
                }
                _ => errors.push(format!("{method} {path}: responses must be non-empty")),
            }
            let operation_params = operation_object
                .get("parameters")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let all_params: Vec<&Value> = path_level_params
                .iter()
                .chain(operation_params.iter())
                .collect();
            for placeholder in path_template_parameters(path) {
                let declared = all_params.iter().any(|parameter| {
                    parameter.get("in").and_then(Value::as_str) == Some("path")
                        && parameter.get("name").and_then(Value::as_str)
                            == Some(placeholder.as_str())
                        && parameter.get("required").and_then(Value::as_bool) == Some(true)
                });
                if !declared {
                    errors.push(format!(
                        "{method} {path}: missing required path parameter `{placeholder}`"
                    ));
                }
            }
        }
    }
    validate_value_refs(document, document, "", &mut errors);
    scan_strings(document, "", &mut errors);
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// Checks that the serialized document does not contain any forbidden
/// substring (secrets, temporary fixture roots, etc.).
pub fn validate_no_forbidden_substrings(
    document: &Value,
    forbidden: &[&str],
) -> Result<(), Vec<String>> {
    let serialized = serde_json::to_string(document).unwrap_or_default();
    let errors: Vec<String> = forbidden
        .iter()
        .filter(|needle| !needle.is_empty() && serialized.contains(**needle))
        .map(|needle| format!("document contains forbidden substring `{needle}`"))
        .collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

fn path_template_parameters(path: &str) -> Vec<String> {
    let mut parameters = Vec::new();
    let mut rest = path;
    while let Some(start) = rest.find('{') {
        rest = &rest[start + 1..];
        let Some(end) = rest.find('}') else {
            break;
        };
        parameters.push(rest[..end].to_owned());
        rest = &rest[end + 1..];
    }
    parameters
}

fn validate_value_refs(root: &Value, node: &Value, pointer: &str, errors: &mut Vec<String>) {
    match node {
        Value::Object(map) => {
            if let Some(reference) = map.get("$ref") {
                match reference.as_str() {
                    Some(reference) if reference.starts_with("#/") => {
                        if resolve_json_pointer(root, &reference[1..]).is_none() {
                            errors
                                .push(format!("{pointer}: unresolved OpenAPI $ref `{reference}`"));
                        }
                    }
                    Some(reference) => errors.push(format!(
                        "{pointer}: $ref `{reference}` must be an internal `#/...` reference"
                    )),
                    None => errors.push(format!("{pointer}.$ref must be a string")),
                }
            }
            for (key, child) in map {
                validate_value_refs(
                    root,
                    child,
                    &format!("{pointer}/{}", escape_pointer_token(key)),
                    errors,
                );
            }
        }
        Value::Array(items) => {
            for (index, child) in items.iter().enumerate() {
                validate_value_refs(root, child, &format!("{pointer}/{index}"), errors);
            }
        }
        _ => {}
    }
}

fn escape_pointer_token(token: &str) -> String {
    token.replace('~', "~0").replace('/', "~1")
}

fn resolve_json_pointer<'a>(root: &'a Value, pointer: &str) -> Option<&'a Value> {
    if pointer.is_empty() {
        return Some(root);
    }
    let mut current = root;
    for raw in pointer.trim_start_matches('/').split('/') {
        let token = raw.replace("~1", "/").replace("~0", "~");
        current = match current {
            Value::Object(map) => map.get(&token)?,
            Value::Array(items) => items.get(token.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(current)
}

fn scan_strings(node: &Value, pointer: &str, errors: &mut Vec<String>) {
    match node {
        Value::String(text) => {
            if text.contains("://") || text.starts_with("//") {
                errors.push(format!(
                    "{pointer}: external/absolute URL-like string is not allowed"
                ));
            }
            if ["/home/", "/tmp/", "/var/", "/Users/", "/root/", "/etc/"]
                .iter()
                .any(|prefix| text.starts_with(prefix))
            {
                errors.push(format!(
                    "{pointer}: absolute host filesystem path is not allowed"
                ));
            }
        }
        Value::Object(map) => {
            for (key, child) in map {
                scan_strings(
                    child,
                    &format!("{pointer}/{}", escape_pointer_token(key)),
                    errors,
                );
            }
        }
        Value::Array(items) => {
            for (index, child) in items.iter().enumerate() {
                scan_strings(child, &format!("{pointer}/{index}"), errors);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_prefixes_and_resolves_public_paths() {
        assert_eq!(normalize_session_prefix("").unwrap(), "");
        assert_eq!(normalize_session_prefix("/").unwrap(), "");
        assert_eq!(normalize_session_prefix("/sa3-900").unwrap(), "/sa3-900");
        assert_eq!(normalize_session_prefix("/a_b-1").unwrap(), "/a_b-1");
        for invalid in ["sa3", "/a/b", "/../x", "/a b", "/a?b", "/a#b", "/a.b"] {
            assert!(normalize_session_prefix(invalid).is_err(), "{invalid}");
        }
        assert_eq!(public_api_base_path("/sa3-900").unwrap(), "/sa3-900/api/v1");
        assert_eq!(public_api_base_path("").unwrap(), "/api/v1");
        assert_eq!(session_cookie_path("/sa3-900").unwrap(), "/sa3-900");
        assert_eq!(session_cookie_path("").unwrap(), "/");
        assert_eq!(
            resolve_public_path("/sa3-900", "/api/v1/mail/settings").unwrap(),
            "/sa3-900/api/v1/mail/settings"
        );
        assert_eq!(
            resolve_public_path("", "/api/v1/mail/settings").unwrap(),
            "/api/v1/mail/settings"
        );
    }

    #[test]
    fn applies_metadata_without_prefixing_path_keys() {
        let mut document = serde_json::json!({
            "openapi": OPENAPI_VERSION,
            "info": { "title": "Test", "version": "1" },
            "servers": [{ "url": "/" }],
            "paths": {
                "/api/v1/mail/settings": {
                    "get": {
                        "operationId": "getMailSettings",
                        "summary": "Read settings",
                        "responses": { "200": { "description": "ok" } }
                    }
                }
            },
            "components": {
                "securitySchemes": {
                    "sessionCookie": { "type": "apiKey", "in": "cookie", "name": "glue_session" }
                }
            }
        });
        apply_session_gateway_metadata(&mut document, "/sa3-900", "mirko_sid").unwrap();
        assert_eq!(
            document["servers"],
            serde_json::json!([{ "url": "/sa3-900" }])
        );
        assert_eq!(document["x-gateway-prefix"]["prefix"], "/sa3-900");
        assert_eq!(
            document["x-gateway-prefix"]["publicBasePath"],
            "/sa3-900/api/v1"
        );
        assert_eq!(document["x-gateway-prefix"]["internalBasePath"], "/api/v1");
        assert_eq!(document["x-gateway-prefix"]["cookiePath"], "/sa3-900");
        assert_eq!(document["x-session-auth"]["cookieName"], "mirko_sid");
        assert_eq!(document["x-session-auth"]["cookiePath"], "/sa3-900");
        assert_eq!(
            document["components"]["securitySchemes"]["sessionCookie"]["name"],
            "mirko_sid"
        );
        assert!(document["paths"].get("/api/v1/mail/settings").is_some());
        assert_eq!(
            resolve_document_path(&document, "/api/v1/mail/settings").unwrap(),
            "/sa3-900/api/v1/mail/settings"
        );
        validate_openapi_document(&document).unwrap();

        apply_session_gateway_metadata(&mut document, "", DEFAULT_SESSION_COOKIE_NAME).unwrap();
        assert_eq!(document["servers"], serde_json::json!([{ "url": "/" }]));
        assert_eq!(document["x-gateway-prefix"]["prefix"], "");
        assert_eq!(document["x-gateway-prefix"]["publicBasePath"], "/api/v1");
        assert_eq!(document["x-gateway-prefix"]["cookiePath"], "/");
        assert_eq!(
            resolve_document_path(&document, "/api/v1/mail/settings").unwrap(),
            "/api/v1/mail/settings"
        );
    }
}
