//! Remote path validation, POSIX remote path joining and HTTP URL building.
//!
//! Remote archive paths are absolute Unix-style paths rooted at `/`. Paths
//! reject traversal components, backslashes, control/NUL bytes and URL query or
//! fragment characters. HTTP path segments are percent-encoded individually so
//! filenames with spaces, plus signs or other reserved characters survive URL
//! construction.

use url::Url;

use super::error::TransportError;

/// Maximum accepted remote path length in bytes.
pub const MAX_REMOTE_PATH_BYTES: usize = 4096;

/// Validate and normalize an absolute remote path.
///
/// A single trailing slash is accepted and removed (except for the root path
/// itself, which stays `/`). Empty paths, relative paths, empty segments
/// (`//`), `.`/`..` components, backslashes, control characters, NUL, `?` and
/// `#` are rejected.
pub fn normalize_remote_path(path: &str) -> Result<String, TransportError> {
    if path.is_empty() {
        return Err(TransportError::InvalidPath(
            "remote path must not be empty".to_string(),
        ));
    }
    if path.len() > MAX_REMOTE_PATH_BYTES {
        return Err(TransportError::InvalidPath(format!(
            "remote path exceeds {MAX_REMOTE_PATH_BYTES} bytes"
        )));
    }
    if !path.starts_with('/') {
        return Err(TransportError::InvalidPath(
            "remote path must be absolute (start with '/')".to_string(),
        ));
    }
    if path.contains('\\') {
        return Err(TransportError::InvalidPath(
            "remote path must not contain backslashes".to_string(),
        ));
    }
    if path.contains('?') || path.contains('#') {
        return Err(TransportError::InvalidPath(
            "remote path must not contain '?' or '#'".to_string(),
        ));
    }
    if path.chars().any(|ch| ch == '\0' || ch.is_control()) {
        return Err(TransportError::InvalidPath(
            "remote path must not contain control characters".to_string(),
        ));
    }
    if path == "/" {
        return Ok("/".to_string());
    }

    let body = match path.strip_suffix('/') {
        Some(stripped) => {
            if stripped.ends_with('/') {
                return Err(TransportError::InvalidPath(
                    "remote path must not contain repeated slashes".to_string(),
                ));
            }
            stripped
        }
        None => path,
    };
    if !body.starts_with('/') || body == "/" {
        return Err(TransportError::InvalidPath(
            "remote path contains an empty segment".to_string(),
        ));
    }

    let mut segments = Vec::new();
    for segment in body[1..].split('/') {
        if segment.is_empty() {
            return Err(TransportError::InvalidPath(
                "remote path must not contain repeated slashes".to_string(),
            ));
        }
        if segment == "." || segment == ".." {
            return Err(TransportError::InvalidPath(
                "remote path must not contain '.' or '..' components".to_string(),
            ));
        }
        segments.push(segment);
    }

    Ok(format!("/{}", segments.join("/")))
}

/// Join one relative entry name onto a normalized remote directory.
///
/// The name must be a single path component: slashes, backslashes, `.`/`..`,
/// URL query/fragment characters and control bytes are rejected.
pub fn join_remote_path(remote_dir: &str, name: &str) -> Result<String, TransportError> {
    let dir = normalize_remote_path(remote_dir)?;
    if name.is_empty() {
        return Err(TransportError::InvalidPath(
            "entry name must not be empty".to_string(),
        ));
    }
    if name.contains('/') || name.contains('\\') {
        return Err(TransportError::InvalidPath(
            "entry name must be a single path component".to_string(),
        ));
    }
    if name == "." || name == ".." {
        return Err(TransportError::InvalidPath(
            "entry name must not be '.' or '..'".to_string(),
        ));
    }
    let combined = if dir == "/" {
        format!("/{name}")
    } else {
        format!("{dir}/{name}")
    };
    normalize_remote_path(&combined)
}

/// Percent-encode one URL path segment using RFC 3986 unreserved characters.
///
/// Unreserved ASCII letters, digits, `-`, `.`, `_` and `~` pass through; every
/// other byte (including space, `+`, `%`, unicode bytes) becomes `%XX`.
pub(crate) fn percent_encode_segment(segment: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                encoded.push(char::from(byte));
            }
            other => {
                encoded.push('%');
                encoded.push(char::from(HEX[usize::from(other >> 4)]));
                encoded.push(char::from(HEX[usize::from(other & 0x0f)]));
            }
        }
    }
    encoded
}

/// Percent-decode a URL path component or listing link into UTF-8.
///
/// `+` stays a literal plus (path semantics, not form encoding). Malformed
/// escapes or non-UTF-8 results return `None`.
pub(crate) fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b'%' {
            let high = *bytes.get(index + 1)?;
            let low = *bytes.get(index + 2)?;
            let high = hex_value(high)?;
            let low = hex_value(low)?;
            decoded.push((high << 4) | low);
            index += 3;
        } else {
            decoded.push(byte);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Build a request URL from a validated HTTP base URL and remote path.
///
/// The base URL path is treated as a prefix and the remote path's segments are
/// appended without duplicate slashes. Directory requests append a trailing
/// slash so ordinary index pages serve the directory listing directly.
pub(crate) fn build_http_url(
    base: &Url,
    remote_path: &str,
    trailing_slash: bool,
) -> Result<Url, TransportError> {
    let normalized = normalize_remote_path(remote_path)?;
    let base_path = base.path().trim_end_matches('/');
    let mut path = String::with_capacity(base_path.len() + normalized.len() + 1);
    path.push_str(base_path);
    if normalized == "/" {
        path.push('/');
    } else {
        for segment in normalized[1..].split('/') {
            path.push('/');
            path.push_str(&percent_encode_segment(segment));
        }
        if trailing_slash {
            path.push('/');
        }
    }
    if path.is_empty() {
        path.push('/');
    }

    let mut full = base.origin().ascii_serialization();
    full.push_str(&path);
    Url::parse(&full).map_err(|err| {
        TransportError::Protocol(format!("failed to construct HTTP request URL: {err}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_absolute_paths_and_root() {
        assert_eq!(normalize_remote_path("/").unwrap(), "/");
        assert_eq!(
            normalize_remote_path("/Specs/archive/33_series/33117-k20.zip").unwrap(),
            "/Specs/archive/33_series/33117-k20.zip"
        );
        assert_eq!(
            normalize_remote_path("/Specs/archive/33_series/").unwrap(),
            "/Specs/archive/33_series"
        );
        assert_eq!(
            normalize_remote_path("/Specs/dir/with space+plus.zip").unwrap(),
            "/Specs/dir/with space+plus.zip"
        );
    }

    #[test]
    fn rejects_bad_paths() {
        for bad in [
            "",
            "relative/path",
            "/Specs/../etc/passwd",
            "/Specs/./file.zip",
            "/Specs//file.zip",
            "/Specs/file//",
            "/Specs\\file.zip",
            "/Specs/file.zip?x=1",
            "/Specs/file#frag",
            "/Specs/file\0.zip",
            "/Specs/file\n.zip",
        ] {
            assert!(
                matches!(
                    normalize_remote_path(bad),
                    Err(TransportError::InvalidPath(_))
                ),
                "expected {bad:?} to be rejected"
            );
        }
    }

    #[test]
    fn joins_entry_names() {
        assert_eq!(
            join_remote_path("/Specs/archive", "33117-k20.zip").unwrap(),
            "/Specs/archive/33117-k20.zip"
        );
        assert_eq!(join_remote_path("/", "root.pdf").unwrap(), "/root.pdf");
        for bad in ["", "..", ".", "a/b", "a\\b", "x?y", "x#y"] {
            assert!(join_remote_path("/Specs", bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn encodes_and_decodes_path_segments() {
        assert_eq!(
            percent_encode_segment("33117 k20+meta.zip"),
            "33117%20k20%2Bmeta.zip"
        );
        assert_eq!(
            percent_decode("33117%20k20%2Bmeta.zip").unwrap(),
            "33117 k20+meta.zip"
        );
        assert_eq!(percent_decode("a+b").unwrap(), "a+b");
        assert!(percent_decode("bad%2").is_none());
        assert!(percent_decode("bad%zz").is_none());
    }

    #[test]
    fn builds_http_urls_with_base_path_prefix() {
        let base = Url::parse("http://127.0.0.1:8080/root/").unwrap();
        let url = build_http_url(&base, "/Specs/PDF/file name+1.pdf", false).unwrap();
        assert_eq!(
            url.as_str(),
            "http://127.0.0.1:8080/root/Specs/PDF/file%20name%2B1.pdf"
        );
        let list = build_http_url(&base, "/Specs/PDF", true).unwrap();
        assert_eq!(list.as_str(), "http://127.0.0.1:8080/root/Specs/PDF/");

        let root_base = Url::parse("http://127.0.0.1:8080").unwrap();
        let root_list = build_http_url(&root_base, "/", true).unwrap();
        assert_eq!(root_list.as_str(), "http://127.0.0.1:8080/");
    }
}
