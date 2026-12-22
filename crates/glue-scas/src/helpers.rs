//! Pure SCAS helpers matching legacy browser semantics.

/// Display a 3GPP SCAS document number (`33511` -> `33.511`, `33129-1` ->
/// `33.129-1`). Values not matching `^33(\d{3})(.*)$` are returned unchanged.
pub fn spec_number_display(doc_number: &str) -> String {
    let bytes = doc_number.as_bytes();
    if bytes.len() >= 5
        && bytes[0] == b'3'
        && bytes[1] == b'3'
        && bytes[2..5].iter().all(u8::is_ascii_digit)
    {
        // Bytes 0..5 are ASCII, so index 5 is a valid UTF-8 boundary.
        format!("33.{}", &doc_number[2..])
    } else {
        doc_number.to_owned()
    }
}

/// Map a SCAS release to its matrix/edition column.
///
/// Releases 17 and above get their own column; everything else (including 0
/// and old release values) collapses to the `Other` column `0`.
pub fn release_column(release: i64) -> u32 {
    if release >= 17 {
        u32::try_from(release).unwrap_or(0)
    } else {
        0
    }
}

/// Label for a release column returned by [`release_column`].
pub fn release_column_label(column: u32) -> String {
    if column == 0 {
        "Other".to_owned()
    } else {
        format!("Rel {column}")
    }
}

/// Normalise text for cross-revision matching.
///
/// Removes all Unicode whitespace and lowercases every character. This is a
/// close approximation of Python's `str.casefold()`; full Unicode case folding
/// (for example `ß` -> `ss`) is not applied.
pub fn normalize_match(value: &str) -> String {
    value
        .chars()
        .filter(|character| !character.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Normalise a document number for AIS matching by stripping dots and
/// whitespace (`33.117` -> `33117`).
pub fn doc_number_key(value: &str) -> String {
    value
        .chars()
        .filter(|character| *character != '.' && !character.is_whitespace())
        .collect()
}

/// Split `4.3.3.1.2(3)` into `("4.3.3.1.2", Some(3))`.
///
/// Plain values are trimmed and return `(value, None)`.
pub fn parse_section_nr(value: &str) -> (String, Option<i64>) {
    let trimmed_end = value.trim_end();
    if let Some(without_close) = trimmed_end.strip_suffix(')') {
        if let Some(open) = without_close.rfind('(') {
            let digits = &without_close[open + 1..];
            if !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()) {
                if let Ok(occurrence) = digits.parse::<i64>() {
                    return (without_close[..open].trim().to_owned(), Some(occurrence));
                }
            }
        }
    }
    (value.trim().to_owned(), None)
}

/// Legacy occurrence comparison rule.
///
/// Both sides missing match. Both present match when equal. When only one side
/// carries an occurrence, the missing side denotes the first occurrence (`1`).
pub fn occurrence_matches(a: Option<i64>, b: Option<i64>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => a == b,
        (Some(present), None) | (None, Some(present)) => present == 1,
    }
}

/// Legacy AIS section match combining base section number and occurrence.
///
/// An explicit refinement `occurrence` overrides a `(n)` suffix parsed from
/// the refinement `section_nr`.
pub fn section_matches(
    refinement_section_nr: &str,
    refinement_occurrence: Option<i64>,
    test_section_nr: &str,
) -> bool {
    let (refinement_base, mut refinement_occ) = parse_section_nr(refinement_section_nr);
    if refinement_occurrence.is_some() {
        refinement_occ = refinement_occurrence;
    }
    let (test_base, test_occ) = parse_section_nr(test_section_nr);
    if refinement_base.is_empty() || refinement_base != test_base {
        return false;
    }
    occurrence_matches(refinement_occ, test_occ)
}

/// Sanitise a value for use as an attachment filename.
///
/// Matches legacy `re.sub(r"[^A-Za-z0-9_.-]+", "_", value).strip("_")` with
/// fallback `"export"`.
pub fn sanitize_attachment_filename(value: &str) -> String {
    let mut sanitized = String::new();
    let mut in_disallowed_run = false;
    for character in value.chars() {
        let allowed = character.is_ascii_alphanumeric() || matches!(character, '_' | '.' | '-');
        if allowed {
            sanitized.push(character);
            in_disallowed_run = false;
        } else if !in_disallowed_run {
            sanitized.push('_');
            in_disallowed_run = true;
        }
    }
    let trimmed = sanitized.trim_matches('_');
    if trimmed.is_empty() {
        "export".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Version display used by the legacy browser: `"{release}.{mid_v}.{min_v}"`.
///
/// Missing numeric components fall back to `0`.
pub fn version_display(release: Option<i64>, mid_v: Option<i64>, min_v: Option<i64>) -> String {
    format!(
        "{}.{}.{}",
        release.unwrap_or(0),
        mid_v.unwrap_or(0),
        min_v.unwrap_or(0)
    )
}

/// Alias for [`version_display`] using the legacy model attribute name.
pub fn version_string(release: Option<i64>, mid_v: Option<i64>, min_v: Option<i64>) -> String {
    version_display(release, mid_v, min_v)
}
