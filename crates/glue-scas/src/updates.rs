//! Reads the SCAS ingestion/update log.
//!
//! Legacy `/updates` reads the latest 100 lines of `update.log` and reverses
//! them so the newest entry appears first. Lines are returned raw; HTML
//! escaping belongs to the template layer. The history helpers never return
//! an error: missing, unreadable or non-file paths produce an empty log.

use std::fs;
use std::path::Path;

/// Number of lines shown by the legacy `/updates` page.
pub const DEFAULT_UPDATE_LOG_LINES: usize = 100;

/// Read the latest [`DEFAULT_UPDATE_LOG_LINES`] update-log lines, newest first.
///
/// Equivalent to [`read_update_log`]`(path, DEFAULT_UPDATE_LOG_LINES)`.
pub fn update_log_lines(path: impl AsRef<Path>) -> Vec<String> {
    read_update_log(path, DEFAULT_UPDATE_LOG_LINES)
}

/// Read up to the latest `max_lines` update-log lines, newest first.
///
/// Returned lines contain no trailing line terminator. Line splitting follows
/// Python `str.splitlines()` for the common log delimiters: `\n`, `\r\n` and a
/// lone `\r` all end a line, and a final line terminator does not create an
/// extra empty line. Empty files, `max_lines == 0`, missing files, directories
/// and unreadable/non-UTF-8 files return an empty vector.
///
/// The whole file is read and split before the tail is selected; the log is an
/// operator-generated append-only file and legacy behavior also read it whole.
pub fn read_update_log(path: impl AsRef<Path>, max_lines: usize) -> Vec<String> {
    if max_lines == 0 {
        return Vec::new();
    }
    let Ok(contents) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let lines = split_lines(&contents);
    lines
        .iter()
        .rev()
        .take(max_lines)
        .map(|line| (*line).to_owned())
        .collect()
}

/// Split text into lines using `\n`, `\r\n` and lone `\r` as delimiters.
///
/// This mirrors Python `str.splitlines()` for everyday text: a trailing line
/// break yields no extra empty line, while an interior blank line is kept.
fn split_lines(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut lines = Vec::new();
    let mut start = 0;
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'\r' => {
                lines.push(&text[start..index]);
                index += if bytes.get(index + 1) == Some(&b'\n') {
                    2
                } else {
                    1
                };
                start = index;
            }
            b'\n' => {
                lines.push(&text[start..index]);
                index += 1;
                start = index;
            }
            _ => index += 1,
        }
    }
    if start < bytes.len() {
        lines.push(&text[start..]);
    }
    lines
}
