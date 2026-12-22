//! Version/download selection and final-artifact existence checks ported from
//! `spec_downloader.py`.
//!
//! Legacy quirks preserved here:
//! - suffix filtering lowercases the filename and checks the literal suffix
//!   argument;
//! - archive and PDF names with the same basename (last four characters
//!   stripped) share one slot where the PDF wins;
//! - `prefer_pdf` only returns early when a PDF matches the filters, otherwise
//!   selection falls back to the merged archive/PDF set;
//! - extracted outputs are any entry matching `<base>.doc*` whose final suffix
//!   is `.doc` or `.docx` case-insensitively.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

pub use crate::filename::version_of_archive_filename;
pub use crate::filename::version_of_archive_filename as version_of;

/// Select filenames for the requested major versions.
///
/// Names are filtered by `suffix` when provided (filename lowercased before
/// the literal `ends_with` check), then sorted lexicographically. Without
/// `major_versions`, `latest_only` returns the last sorted filename (or no
/// entries for an empty input), otherwise all are returned. With major
/// versions, filenames are bucketed by the first character of their version;
/// `latest_only` picks the last entry per requested major in request order
/// and skips missing majors, while the non-latest form groups all versions in
/// requested-major order with each bucket sorted.
pub fn select_versions(
    filenames: &[String],
    major_versions: &[String],
    latest_only: bool,
    suffix: Option<&str>,
) -> Vec<String> {
    let mut archives: Vec<String> = filenames
        .iter()
        .filter(|filename| suffix.is_none_or(|suffix| filename.to_lowercase().ends_with(suffix)))
        .cloned()
        .collect();
    archives.sort();

    if major_versions.is_empty() {
        if latest_only && !archives.is_empty() {
            return vec![archives.last().cloned().expect("nonempty archives")];
        }
        return archives;
    }

    let mut versions: HashMap<String, Vec<String>> = HashMap::new();
    for filename in archives {
        let Some(version) = version_of_archive_filename(&filename) else {
            continue;
        };
        let Some(major) = version.chars().next() else {
            continue;
        };
        let major = major.to_string();
        if major_versions.iter().any(|wanted| wanted == &major) {
            versions.entry(major).or_default().push(filename);
        }
    }

    if latest_only {
        return major_versions
            .iter()
            .filter_map(|major| {
                versions
                    .get(major)
                    .and_then(|bucket| bucket.last())
                    .cloned()
            })
            .collect();
    }

    let mut selected = Vec::new();
    for major in major_versions {
        if let Some(bucket) = versions.get(major) {
            selected.extend(bucket.iter().cloned());
        }
    }
    selected
}

/// Pick selected versions, preferring a PDF over the same archive version.
///
/// With `prefer_pdf`, PDF candidates are selected first and returned when
/// nonempty (even if an archive has a newer version). Otherwise archives
/// (`.zip`) and PDFs (`.pdf`) are merged by basename without the final four
/// characters, with PDFs overwriting archives of the same basename, then
/// filtered/selected with no suffix filter. Exact chosen filenames (including
/// extension case) are preserved.
pub fn select_downloads(
    archive_filenames: &[String],
    pdf_filenames: &[String],
    major_versions: &[String],
    latest_only: bool,
    prefer_pdf: bool,
) -> Vec<String> {
    if prefer_pdf {
        let pdf_selected =
            select_versions(pdf_filenames, major_versions, latest_only, Some(".pdf"));
        if !pdf_selected.is_empty() {
            return pdf_selected;
        }
    }

    let mut chosen: HashMap<String, String> = HashMap::new();
    for filename in archive_filenames {
        if filename.to_lowercase().ends_with(".zip") {
            chosen.insert(strip_last_four_chars(filename), filename.clone());
        }
    }
    for filename in pdf_filenames {
        if filename.to_lowercase().ends_with(".pdf") {
            chosen.insert(strip_last_four_chars(filename), filename.clone());
        }
    }
    let selected_names: Vec<String> = chosen.into_values().collect();
    select_versions(&selected_names, major_versions, latest_only, None)
}

fn strip_last_four_chars(value: &str) -> String {
    let mut char_count = 0;
    let mut cut = 0;
    for (index, _) in value.char_indices().rev() {
        char_count += 1;
        if char_count == 4 {
            cut = index;
            break;
        }
    }
    if char_count < 4 {
        String::new()
    } else {
        value[..cut].to_string()
    }
}

/// Check whether the requested final artifact already exists.
///
/// With `pdf`, only `<out>/<base>.pdf` is checked. Otherwise with `extract`,
/// any directory entry whose name starts with `<base>.doc` and whose final
/// suffix is `.doc` or `.docx` (case-insensitive) counts. Otherwise
/// `<out>/<base>.zip` is checked. Missing/unreadable directories return
/// `false`.
pub fn output_exists(base_name: &str, output_dir: &Path, extract: bool, pdf: bool) -> bool {
    if pdf {
        return output_dir.join(format!("{base_name}.pdf")).exists();
    }

    if extract {
        let prefix = format!("{base_name}.doc");
        let Ok(entries) = fs::read_dir(output_dir) else {
            return false;
        };
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if !name.starts_with(&prefix) {
                continue;
            }
            let Some(extension) = Path::new(&name).extension().and_then(|ext| ext.to_str()) else {
                continue;
            };
            if extension.eq_ignore_ascii_case("doc") || extension.eq_ignore_ascii_case("docx") {
                return true;
            }
        }
        return false;
    }

    output_dir.join(format!("{base_name}.zip")).exists()
}
