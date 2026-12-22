//! Filter-options helpers exposed through `glue_sa3::filter` (S5-06).
//!
//! S5-03 owns the legacy `get_filter_options` extraction and JSON shape in
//! [`crate::index::FilterOptions`]; this module re-exports it from the filter
//! API and provides thin wrappers so callers do not need to reach into
//! `glue_sa3::index` to obtain filter options.
//!
//! The legacy JSON object has nine keys in this exact order:
//! `agenda`, `agenda_desc`, `source`, `type`, `release`, `spec`, `status`,
//! `wi`, `title` (with the single `TITLE_FILTER_HINT` instruction string in
//! `title`). Serialization order is preserved by
//! [`serde_json::to_string`] through the S5-03 struct field order.
//!
//! Legacy semantics kept by the S5-03 extraction:
//! * options are sorted unique strings with blank cells omitted;
//! * `source` keeps the raw combined workbook cell (for example
//!   `"Nokia, Ericsson"`). Splitting source strings into companies is a
//!   web-display/table concern, not part of `/filter_options`;
//! * `status` comes from the `TDoc Status` column, not the table-only
//!   `Status` field;
//! * `title` is always the single hint string.
//!
//! The legacy Flask `/filter_options` envelope (`success`, `meeting`,
//! `filter_options`) belongs to the S5-10 HTTP compatibility routes; these
//! helpers expose only the options object itself.

pub use crate::index::{FilterOptions, TITLE_FILTER_HINT};

use crate::index::MeetingIndex;
use crate::model::Sa3Tdoc;
use crate::workbook::Sa3IndexWorkbook;

/// Builds legacy filter options from typed TDoc rows.
pub fn filter_options_from_rows(rows: &[Sa3Tdoc]) -> FilterOptions {
    FilterOptions::from_rows(rows)
}

/// Builds legacy filter options from a loaded SA3 index workbook.
pub fn filter_options_from_workbook(workbook: &Sa3IndexWorkbook) -> FilterOptions {
    FilterOptions::from_workbook(workbook)
}

/// Builds legacy filter options from a [`MeetingIndex`].
pub fn filter_options_from_index(index: &MeetingIndex) -> FilterOptions {
    FilterOptions::from_index(index)
}

/// Serializes filter options in the exact legacy key order.
///
/// Returns the underlying `serde_json` error rather than panicking; for the
/// fixed string-vector shape this practically cannot fail.
pub fn filter_options_json(options: &FilterOptions) -> Result<String, serde_json::Error> {
    serde_json::to_string(options)
}

/// Serializes filter options to a JSON value.
pub fn filter_options_value(
    options: &FilterOptions,
) -> Result<serde_json::Value, serde_json::Error> {
    serde_json::to_value(options)
}
