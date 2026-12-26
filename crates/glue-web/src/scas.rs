//! Public SCAS compatibility routes, SSR views and export responses.
//!
//! The routes mirror the legacy `scas_browser` read-path URLs while using the
//! shared Glue shell and bundled assets. Every page is usable without
//! JavaScript and contains no inline scripts or styles.

use std::collections::BTreeSet;

use askama::Template;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use axum::Router;
use glue_scas::ais::{ais_doc_summary, attach_ais_to_edition, AisRefinementDetail};
use glue_scas::compare::{compare_docs_with_specs_base, CompareOptions, ComparedTest};
use glue_scas::export::{export_compare, export_document_for_doc, ExportFormat, ExportPayload};
use glue_scas::render::{specs_search_link, DEFAULT_SPECS_BASE_URL};
use glue_scas::{update_log_lines, EditionDetail, RenderedTest, ScasDb};
use serde::Deserialize;

use crate::auth;
use crate::state::AppState;
use crate::templates::{render_response, PageShell};

const LEGACY_FIELD_LABELS: [(&str, &str); 10] = [
    ("Test Name", "test_name"),
    ("Threat Reference", "threat_refs"),
    ("Requirement Name", "req_name"),
    ("Requirement Reference", "req_ref"),
    ("Requirement Description", "req_desc"),
    ("Test Purpose", "purpose"),
    ("Pre-Conditions", "pre_conditions"),
    ("Execution Steps", "exec_steps"),
    ("Expected Results", "exp_results"),
    ("Expected Format of Evidence", "evidence_for"),
];

// ---------------------------------------------------------------------------
// Shared view models and helpers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScasAisBadge {
    pub count: usize,
    pub ids: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScasFieldView {
    pub label: String,
    pub html: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScasAisFieldView {
    pub label: String,
    pub html: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScasAisRefinementView {
    pub refinement_id: String,
    pub valid_as_of: String,
    pub has_valid_as_of: bool,
    pub fields: Vec<ScasAisFieldView>,
    pub link_href: String,
    pub has_link: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScasChainDocView {
    pub doc_id: String,
    pub is_current: bool,
    pub edition_href: String,
    pub has_compare: bool,
    pub compare_href: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScasChainGroupView {
    pub has_arrow: bool,
    pub docs: Vec<ScasChainDocView>,
}

#[derive(Template)]
#[template(path = "scas_error.html")]
pub struct ScasErrorTemplate {
    pub shell: PageShell,
    pub heading: String,
    pub message: String,
}

fn error_page(
    state: &AppState,
    headers: &HeaderMap,
    status: StatusCode,
    heading: &str,
    message: impl Into<String>,
) -> Response {
    let session = auth::session_for_request(state, headers);
    let shell = PageShell::new(state, session.as_ref(), "home", "/");
    let template = ScasErrorTemplate {
        shell,
        heading: heading.to_owned(),
        message: message.into(),
    };
    render_response(&template, status)
}

fn scas_db(state: &AppState) -> Option<ScasDb> {
    state
        .scas_paths()
        .map(|paths| ScasDb::new(&paths.database_path))
}

fn export_response(payload: ExportPayload) -> Response {
    let disposition = payload.content_disposition();
    let content_type = format!("{}; charset=utf-8", payload.content_type);
    let mut response = Response::new(Body::from(payload.body));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(&content_type) {
        headers.insert(header::CONTENT_TYPE, value);
    }
    if let Ok(value) = HeaderValue::from_str(&disposition) {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    response
}

fn encode_segment(value: &str) -> String {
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

fn release_label(release: i64) -> String {
    if release == 0 {
        "Other".to_owned()
    } else {
        format!("Rel {release}")
    }
}

fn ais_badge_from_ids(ids: &[String]) -> (bool, ScasAisBadge) {
    let clean: Vec<String> = ids.iter().filter(|id| !id.is_empty()).cloned().collect();
    let has_ais = !clean.is_empty();
    (
        has_ais,
        ScasAisBadge {
            count: clean.len(),
            ids: clean.join(", "),
        },
    )
}

fn ais_badge_from_refinements(refinements: &[AisRefinementDetail]) -> (bool, ScasAisBadge) {
    let ids: Vec<String> = refinements
        .iter()
        .map(|refinement| refinement.refinement_id.clone())
        .collect();
    ais_badge_from_ids(&ids)
}

fn ais_refinement_views(
    refinements: &[AisRefinementDetail],
    doc_number: &str,
) -> Vec<ScasAisRefinementView> {
    refinements
        .iter()
        .map(|refinement| {
            let fields = refinement
                .fields
                .iter()
                .map(|field| ScasAisFieldView {
                    label: field.label.clone(),
                    html: field.html.clone(),
                })
                .collect();
            let has_link = refinement.link_doc_id.is_some();
            let link_href = refinement
                .link_doc_id
                .as_deref()
                .map(|linked_doc_id| {
                    format!("/{doc_number}/{linked_doc_id}#{}", refinement.section_nr)
                })
                .unwrap_or_default();
            ScasAisRefinementView {
                refinement_id: refinement.refinement_id.clone(),
                valid_as_of: refinement.valid_as_of.clone(),
                has_valid_as_of: !refinement.valid_as_of.is_empty(),
                fields,
                link_href,
                has_link,
            }
        })
        .collect()
}

fn version_chain_groups(
    groups: impl Iterator<Item = (usize, Vec<String>)>,
    doc_number: &str,
    current_doc_id: &str,
    section_nr: &str,
) -> Vec<ScasChainGroupView> {
    groups
        .map(|(group_index, doc_ids)| {
            let docs = doc_ids
                .into_iter()
                .map(|chain_doc_id| {
                    let is_current = chain_doc_id == current_doc_id;
                    let edition_href = format!("/{doc_number}/{chain_doc_id}#{section_nr}");
                    let has_compare = !is_current;
                    let compare_href = if is_current {
                        String::new()
                    } else {
                        let (left, right) = if current_doc_id < chain_doc_id.as_str() {
                            (current_doc_id, chain_doc_id.as_str())
                        } else {
                            (chain_doc_id.as_str(), current_doc_id)
                        };
                        format!("/{doc_number}/{left}/{right}#{section_nr}")
                    };
                    ScasChainDocView {
                        doc_id: chain_doc_id,
                        is_current,
                        edition_href,
                        has_compare,
                        compare_href,
                    }
                })
                .collect();
            ScasChainGroupView {
                has_arrow: group_index > 0,
                docs,
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Release matrix
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct ScasMatrixQuery {
    q: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScasMatrixColumn {
    pub key: u32,
    pub label: String,
}

#[derive(Template)]
#[template(path = "scas_matrix.html")]
pub struct ScasMatrixTemplate {
    pub shell: PageShell,
    pub query: String,
    pub has_query: bool,
    pub columns: Vec<ScasMatrixColumn>,
    pub families: Vec<ScasMatrixFamilyView>,
    pub has_families: bool,
    pub has_degraded: bool,
    pub degraded_detail: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScasMatrixCellView {
    pub label: String,
    pub present: bool,
    pub doc_href: String,
    pub latest_doc_id: String,
    pub version: String,
    pub more_than_one: bool,
    pub count: usize,
    pub edition_count_label: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScasMatrixFamilyView {
    pub doc_number: String,
    pub display_number: String,
    pub nf_name: String,
    pub href: String,
    pub has_ais: bool,
    pub ais: ScasAisBadge,
    pub cells: Vec<ScasMatrixCellView>,
    pub mobile_versions: String,
}

fn matrix_view(families: &[glue_scas::matrix::MatrixFamily]) -> Vec<ScasMatrixFamilyView> {
    families
        .iter()
        .map(|family| {
            let (has_ais, badge) = ais_badge_from_ids(&family.ais_badge_ids);
            let href = format!("/{}", family.doc_number);
            let cells = family
                .release_cells
                .iter()
                .map(|(key, cell)| {
                    let label = glue_scas::release_column_label(*key);
                    ScasMatrixCellView {
                        label,
                        present: true,
                        doc_href: format!("/{}/{}", family.doc_number, cell.latest_doc_id),
                        latest_doc_id: cell.latest_doc_id.clone(),
                        version: cell.latest_version.clone(),
                        more_than_one: cell.count > 1,
                        count: cell.count,
                        edition_count_label: format!("{} editions", cell.count),
                    }
                })
                .collect::<Vec<_>>();
            ScasMatrixFamilyView {
                doc_number: family.doc_number.clone(),
                display_number: family.display_number.clone(),
                nf_name: family.nf_name.clone(),
                href,
                has_ais,
                ais: badge,
                cells,
                mobile_versions: String::new(),
            }
        })
        .collect()
}

async fn scas_matrix(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<ScasMatrixQuery>,
) -> Response {
    let query = params.q.unwrap_or_default().trim().to_owned();
    let (matrix, degraded) = match scas_db(&state) {
        Some(db) => match db.release_matrix(Some(&query)) {
            Ok(matrix) => (matrix, None),
            Err(error) => (empty_matrix(), Some(error.to_string())),
        },
        None => (
            empty_matrix(),
            Some("SCAS database paths unavailable".to_owned()),
        ),
    };
    let columns = matrix
        .columns
        .iter()
        .map(|column| ScasMatrixColumn {
            key: column.key,
            label: column.label.clone(),
        })
        .collect::<Vec<_>>();
    let mut families = matrix_view(&matrix.families);
    // Align each family's cells with every displayed column.
    for family in &mut families {
        let source = matrix
            .families
            .iter()
            .find(|item| item.doc_number == family.doc_number);
        let mut aligned = Vec::with_capacity(columns.len());
        let mut versions = Vec::new();
        for column in &columns {
            let cell = source.and_then(|item| item.release_cells.get(&column.key));
            if let Some(cell) = cell {
                versions.push(cell.latest_version.clone());
                let mut view = family
                    .cells
                    .iter()
                    .find(|view| view.label == column.label)
                    .cloned()
                    .unwrap_or_else(|| ScasMatrixCellView {
                        label: column.label.clone(),
                        present: true,
                        doc_href: format!("/{}/{}", family.doc_number, cell.latest_doc_id),
                        latest_doc_id: cell.latest_doc_id.clone(),
                        version: cell.latest_version.clone(),
                        more_than_one: cell.count > 1,
                        count: cell.count,
                        edition_count_label: format!("{} editions", cell.count),
                    });
                view.label = column.label.clone();
                aligned.push(view);
            } else {
                aligned.push(ScasMatrixCellView {
                    label: column.label.clone(),
                    present: false,
                    ..ScasMatrixCellView::default()
                });
            }
        }
        family.cells = aligned;
        family.mobile_versions = versions.join(" · ");
    }
    let has_families = !families.is_empty();
    let has_degraded = degraded.is_some();
    let degraded_detail = degraded.unwrap_or_default();
    let session = auth::session_for_request(&state, &headers);
    let shell = PageShell::new(&state, session.as_ref(), "home", "/");
    let template = ScasMatrixTemplate {
        shell,
        has_query: !query.is_empty(),
        query,
        columns,
        families,
        has_families,
        has_degraded,
        degraded_detail,
    };
    render_response(&template, StatusCode::OK)
}

fn empty_matrix() -> glue_scas::matrix::ReleaseMatrix {
    glue_scas::matrix::ReleaseMatrix {
        columns: Vec::new(),
        families: Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// Search
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct ScasSearchQuery {
    q: Option<String>,
    release: Option<String>,
}

#[derive(Template)]
#[template(path = "scas_search.html")]
pub struct ScasSearchTemplate {
    pub shell: PageShell,
    pub query: String,
    pub has_query: bool,
    pub has_filter: bool,
    pub release_all_selected: bool,
    pub releases: Vec<ScasReleaseOption>,
    pub results: Vec<ScasSearchRow>,
    pub has_results: bool,
    pub result_count: usize,
    pub limited: bool,
    pub has_degraded: bool,
    pub degraded_detail: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScasReleaseOption {
    pub value: i64,
    pub label: String,
    pub selected: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScasSearchRow {
    pub nf_name: String,
    pub version: String,
    pub doc_number: String,
    pub doc_id: String,
    pub section_nr: String,
    pub section_title: String,
    pub test_name: String,
    pub has_test_name: bool,
    pub edition_href: String,
    pub family_href: String,
    pub has_ais: bool,
    pub ais: ScasAisBadge,
}

async fn scas_search(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<ScasSearchQuery>,
) -> Response {
    let raw_query = params.q.unwrap_or_default();
    let release = params.release;
    let mut degraded = None;
    let (query, releases, selected_release, hits) = match scas_db(&state) {
        Some(db) => match db.search_tests(&raw_query, release.as_deref()) {
            Ok(result) => {
                let query = result.query;
                let selected = result.selected_release;
                let releases = result
                    .releases
                    .iter()
                    .map(|release| ScasReleaseOption {
                        value: *release,
                        label: release_label(*release),
                        selected: selected == Some(*release),
                    })
                    .collect();
                (query, releases, selected, result.results)
            }
            Err(error) => {
                degraded = Some(error.to_string());
                (raw_query.trim().to_owned(), Vec::new(), None, Vec::new())
            }
        },
        None => {
            degraded = Some("SCAS database paths unavailable".to_owned());
            (raw_query.trim().to_owned(), Vec::new(), None, Vec::new())
        }
    };
    let results = hits
        .into_iter()
        .map(|hit| {
            let section_nr = hit.section_nr().to_owned();
            let (has_ais, badge) = ais_badge_from_ids(&hit.ais_badge_ids);
            let edition_href = format!("/{}/{}#{}", hit.doc_number, hit.doc_id, section_nr);
            ScasSearchRow {
                nf_name: hit.nf_name,
                version: hit.version,
                doc_number: hit.doc_number.clone(),
                family_href: format!("/{}", hit.doc_number),
                doc_id: hit.doc_id,
                section_nr,
                has_test_name: hit
                    .test_name
                    .as_deref()
                    .is_some_and(|name| !name.is_empty()),
                section_title: hit.section_title.unwrap_or_default(),
                test_name: hit.test_name.unwrap_or_default(),
                edition_href,
                has_ais,
                ais: badge,
            }
        })
        .collect::<Vec<_>>();
    let result_count = results.len();
    let has_results = !results.is_empty();
    let has_query = !query.is_empty();
    let has_filter = has_query || selected_release.is_some();
    let release_all_selected = selected_release.is_none();
    let has_degraded = degraded.is_some();
    let degraded_detail = degraded.unwrap_or_default();
    let session = auth::session_for_request(&state, &headers);
    let shell = PageShell::new(&state, session.as_ref(), "search", "/search");
    let template = ScasSearchTemplate {
        shell,
        has_query,
        query,
        has_filter,
        release_all_selected,
        releases,
        results,
        has_results,
        result_count,
        limited: result_count == 200,
        has_degraded,
        degraded_detail,
    };
    render_response(&template, StatusCode::OK)
}

// ---------------------------------------------------------------------------
// Updates
// ---------------------------------------------------------------------------

#[derive(Template)]
#[template(path = "scas_updates.html")]
pub struct ScasUpdatesTemplate {
    pub shell: PageShell,
    pub lines: Vec<String>,
    pub has_lines: bool,
}

async fn scas_updates(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let lines = state
        .scas_paths()
        .map(|paths| update_log_lines(&paths.update_log_path))
        .unwrap_or_default();
    let has_lines = !lines.is_empty();
    let session = auth::session_for_request(&state, &headers);
    let shell = PageShell::new(&state, session.as_ref(), "updates", "/updates");
    let template = ScasUpdatesTemplate {
        shell,
        lines,
        has_lines,
    };
    render_response(&template, StatusCode::OK)
}

// ---------------------------------------------------------------------------
// Document family page and aliases
// ---------------------------------------------------------------------------

#[derive(Template)]
#[template(path = "scas_doc.html")]
pub struct ScasDocTemplate {
    pub shell: PageShell,
    pub doc_number: String,
    pub display_number: String,
    pub nf_name: String,
    pub edition_count: usize,
    pub has_multiple_editions: bool,
    pub sections: Vec<ScasFamilySectionView>,
    pub has_sections: bool,
    pub has_ais: bool,
    pub ais_version: String,
    pub has_ais_version: bool,
    pub ais_rows: Vec<ScasAisSummaryRow>,
    pub compare_action: String,
    pub compare_doc_options: Vec<ScasDocOption>,
    pub specs_search_url: String,
    pub has_specs_search: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScasFamilySectionView {
    pub label: String,
    pub editions: Vec<ScasFamilyEditionView>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScasFamilyEditionView {
    pub doc_id: String,
    pub nf_name: String,
    pub version: String,
    pub test_count: usize,
    pub edition_href: String,
    pub has_ais: bool,
    pub ais: ScasAisBadge,
    pub has_compare_previous: bool,
    pub compare_previous_href: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScasAisSummaryRow {
    pub refinement_id: String,
    pub section_nr: String,
    pub test_name: String,
    pub valid_as_of: String,
    pub has_valid_as_of: bool,
    pub link_href: String,
    pub has_link: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScasDocOption {
    pub doc_id: String,
    pub label: String,
    pub selected_left: bool,
    pub selected_right: bool,
}

async fn scas_document(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(doc_number): Path<String>,
) -> Response {
    let Some(db) = scas_db(&state) else {
        return error_page(
            &state,
            &headers,
            StatusCode::SERVICE_UNAVAILABLE,
            "SCAS unavailable",
            "SCAS database paths are unavailable.",
        );
    };
    let detail = match db.family_detail(&doc_number) {
        Ok(Some(detail)) => detail,
        Ok(None) => {
            return error_page(
                &state,
                &headers,
                StatusCode::NOT_FOUND,
                "Document not found",
                format!("No SCAS document family matches {doc_number}."),
            );
        }
        Err(error) => {
            return error_page(
                &state,
                &headers,
                StatusCode::SERVICE_UNAVAILABLE,
                "SCAS database unavailable",
                error.to_string(),
            );
        }
    };
    let summary = ais_doc_summary(&db, &detail.doc_number).unwrap_or_default();
    let ais_rows = summary
        .refinements
        .iter()
        .map(|refinement| {
            let has_link = refinement.link_doc_id.is_some();
            let link_href = refinement
                .link_doc_id
                .as_deref()
                .map(|linked| {
                    format!(
                        "/{}/{}#{}",
                        detail.doc_number, linked, refinement.section_nr
                    )
                })
                .unwrap_or_default();
            ScasAisSummaryRow {
                refinement_id: refinement.refinement_id.clone(),
                section_nr: refinement.section_nr.clone(),
                test_name: refinement.test_name.clone(),
                valid_as_of: refinement.valid_as_of.clone(),
                has_valid_as_of: !refinement.valid_as_of.is_empty(),
                link_href,
                has_link,
            }
        })
        .collect::<Vec<_>>();
    let has_ais = !ais_rows.is_empty();
    let ais_version = summary.ais_version.clone().unwrap_or_default();
    let has_ais_version = !ais_version.is_empty();

    let mut sections: Vec<ScasFamilySectionView> = Vec::new();
    for edition in &detail.editions {
        let (has_ais_badge, badge) = ais_badge_from_ids(&edition.ais_badge_ids);
        let view = ScasFamilyEditionView {
            doc_id: edition.doc_id.clone(),
            nf_name: edition.nf_name.clone(),
            version: edition.version.clone(),
            test_count: edition.test_count,
            edition_href: format!("/{}/{}", detail.doc_number, edition.doc_id),
            has_ais: has_ais_badge,
            ais: badge,
            has_compare_previous: false,
            compare_previous_href: String::new(),
        };
        match sections.last_mut() {
            Some(section) if section.label == edition.release_label => {
                section.editions.push(view);
            }
            _ => sections.push(ScasFamilySectionView {
                label: edition.release_label.clone(),
                editions: vec![view],
            }),
        }
    }
    for section in &mut sections {
        for index in 1..section.editions.len() {
            let previous = section.editions[index - 1].doc_id.clone();
            let current = section.editions[index].doc_id.clone();
            section.editions[index].has_compare_previous = true;
            section.editions[index].compare_previous_href =
                format!("/{}/{}/{}", detail.doc_number, previous, current);
        }
    }
    let mut ordered_docs = detail.editions.clone();
    ordered_docs.sort_by(|left, right| left.doc_id.cmp(&right.doc_id));
    let compare_doc_options = ordered_docs
        .iter()
        .enumerate()
        .map(|(index, edition)| ScasDocOption {
            doc_id: edition.doc_id.clone(),
            label: format!("{} ({})", edition.version, edition.doc_id),
            selected_left: index == 0,
            selected_right: index + 1 == ordered_docs.len(),
        })
        .collect::<Vec<_>>();
    let specs_search = specs_search_link(DEFAULT_SPECS_BASE_URL, &detail.doc_number);
    let has_specs_search = specs_search.is_some();
    let session = auth::session_for_request(&state, &headers);
    let shell = PageShell::new(&state, session.as_ref(), "home", &format!("/{doc_number}"));
    let template = ScasDocTemplate {
        shell,
        doc_number: detail.doc_number,
        display_number: detail.display_number,
        nf_name: detail.nf_name,
        edition_count: detail.editions.len(),
        has_multiple_editions: detail.editions.len() > 1,
        has_sections: !sections.is_empty(),
        sections,
        has_ais,
        ais_version,
        has_ais_version,
        ais_rows,
        compare_action: format!("/compare/{doc_number}"),
        compare_doc_options,
        specs_search_url: specs_search.unwrap_or_default(),
        has_specs_search,
    };
    render_response(&template, StatusCode::OK)
}

async fn scas_alias_redirect(Path(doc): Path<String>) -> Response {
    let location = format!("/doc/{}", encode_segment(&doc));
    match HeaderValue::from_str(&location) {
        Ok(value) => (StatusCode::FOUND, [(header::LOCATION, value)]).into_response(),
        Err(_) => (StatusCode::BAD_REQUEST, "invalid document path".to_owned()).into_response(),
    }
}

// ---------------------------------------------------------------------------
// Edition / test page and document exports
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct ScasEditionQuery {
    format: Option<String>,
}

#[derive(Template)]
#[template(path = "scas_tests.html")]
pub struct ScasTestsTemplate {
    pub shell: PageShell,
    pub doc_id: String,
    pub doc_number: String,
    pub display_number: String,
    pub nf_name: String,
    pub version: String,
    pub tests: Vec<ScasTestView>,
    pub has_tests: bool,
    pub specs_search_url: String,
    pub has_specs_search: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScasTestView {
    pub test_id: String,
    pub has_test_id: bool,
    pub section_nr: String,
    pub section_title: String,
    pub test_name: String,
    pub fields: Vec<ScasFieldView>,
    pub has_ais: bool,
    pub ais: ScasAisBadge,
    pub ais_refinements: Vec<ScasAisRefinementView>,
    pub chain_groups: Vec<ScasChainGroupView>,
    pub has_chain: bool,
}

fn rendered_field_views(test: &RenderedTest) -> Vec<ScasFieldView> {
    LEGACY_FIELD_LABELS
        .iter()
        .filter(|(_, key)| *key != "test_name")
        .map(|(label, key)| ScasFieldView {
            label: (*label).to_owned(),
            html: test.rendered.get(key).unwrap_or("").to_owned(),
        })
        .collect()
}

fn edition_test_view(
    test: &RenderedTest,
    refinements: &[AisRefinementDetail],
    doc_number: &str,
    current_doc_id: &str,
) -> ScasTestView {
    let groups = test
        .version_chain
        .groups
        .iter()
        .map(|group| (group.group, group.doc_ids.clone()));
    let chain_groups =
        version_chain_groups(groups, doc_number, current_doc_id, test.raw.section_nr());
    let (has_ais, badge) = ais_badge_from_refinements(refinements);
    let ais_refinements = ais_refinement_views(refinements, doc_number);
    ScasTestView {
        test_id: test.test_id.clone(),
        has_test_id: !test.test_id.is_empty(),
        section_nr: test.raw.section_nr().to_owned(),
        section_title: test.raw.section_title.clone().unwrap_or_default(),
        test_name: test.raw.test_name().to_owned(),
        fields: rendered_field_views(test),
        has_ais,
        ais: badge,
        ais_refinements,
        has_chain: !chain_groups.is_empty(),
        chain_groups,
    }
}

async fn scas_edition(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((doc_number, doc_id)): Path<(String, String)>,
    Query(params): Query<ScasEditionQuery>,
) -> Response {
    let Some(db) = scas_db(&state) else {
        return error_page(
            &state,
            &headers,
            StatusCode::SERVICE_UNAVAILABLE,
            "SCAS unavailable",
            "SCAS database paths are unavailable.",
        );
    };
    if let Some(format) = params.format.as_deref().and_then(ExportFormat::parse) {
        return match export_document_for_doc(&db, &doc_number, &doc_id, format) {
            Ok(Some(payload)) => export_response(payload),
            Ok(None) => error_page(
                &state,
                &headers,
                StatusCode::NOT_FOUND,
                "Edition not found",
                format!("No SCAS edition {doc_id} exists in document family {doc_number}."),
            ),
            Err(error) => error_page(
                &state,
                &headers,
                StatusCode::SERVICE_UNAVAILABLE,
                "SCAS database unavailable",
                error.to_string(),
            ),
        };
    }
    let edition: EditionDetail = match glue_scas::edition::load_edition_for_doc_with_specs_base(
        &db,
        &doc_number,
        &doc_id,
        DEFAULT_SPECS_BASE_URL,
    ) {
        Ok(Some(edition)) => edition,
        Ok(None) => {
            return error_page(
                &state,
                &headers,
                StatusCode::NOT_FOUND,
                "Edition not found",
                format!("No SCAS edition {doc_id} exists in document family {doc_number}."),
            );
        }
        Err(error) => {
            return error_page(
                &state,
                &headers,
                StatusCode::SERVICE_UNAVAILABLE,
                "SCAS database unavailable",
                error.to_string(),
            );
        }
    };
    let with_ais = match attach_ais_to_edition(&edition, &db) {
        Ok(with_ais) => with_ais,
        Err(error) => {
            return error_page(
                &state,
                &headers,
                StatusCode::SERVICE_UNAVAILABLE,
                "SCAS database unavailable",
                error.to_string(),
            );
        }
    };
    let mut tests: Vec<&RenderedTest> = edition.tests.iter().collect();
    tests.sort_by(|left, right| left.raw.section_nr().cmp(right.raw.section_nr()));
    let views = tests
        .iter()
        .map(|test| {
            edition_test_view(
                test,
                with_ais.refinements_for_test(&test.test_id),
                &doc_number,
                &doc_id,
            )
        })
        .collect::<Vec<_>>();
    let has_tests = !views.is_empty();
    let specs_search = specs_search_link(DEFAULT_SPECS_BASE_URL, &doc_number);
    let has_specs_search = specs_search.is_some();
    let session = auth::session_for_request(&state, &headers);
    let shell = PageShell::new(
        &state,
        session.as_ref(),
        "home",
        &format!("/{doc_number}/{doc_id}"),
    );
    let template = ScasTestsTemplate {
        shell,
        doc_id,
        doc_number: edition.doc_number().to_owned(),
        display_number: edition.display_number(),
        nf_name: edition.nf_name().to_owned(),
        version: edition.version(),
        tests: views,
        has_tests,
        specs_search_url: specs_search.unwrap_or_default(),
        has_specs_search,
    };
    render_response(&template, StatusCode::OK)
}

// ---------------------------------------------------------------------------
// Comparison page, picker and exports
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct ScasCompareQuery {
    only_changed: Option<String>,
    ais_only: Option<String>,
    format: Option<String>,
}

#[derive(Template)]
#[template(path = "scas_compare.html")]
pub struct ScasCompareTemplate {
    pub shell: PageShell,
    pub nf_name: String,
    pub doc_number: String,
    pub left_doc_id: String,
    pub right_doc_id: String,
    pub left_version: String,
    pub right_version: String,
    pub doc_options: Vec<ScasCompareDocOption>,
    pub compare_url: String,
    pub only_changed: bool,
    pub ais_only: bool,
    pub only_toggle_label: String,
    pub only_toggle_href: String,
    pub ais_toggle_label: String,
    pub ais_toggle_href: String,
    pub export_links: Vec<ScasLinkView>,
    pub swap_href: String,
    pub summary_changed: usize,
    pub summary_added: usize,
    pub summary_removed: usize,
    pub summary_unchanged: usize,
    pub has_anchors: bool,
    pub diff_count: usize,
    pub anchors: Vec<ScasAnchorView>,
    pub last_change_id: String,
    pub visible_pairs: Vec<ScasComparePairView>,
    pub has_visible_pairs: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScasCompareDocOption {
    pub doc_id: String,
    pub label: String,
    pub selected_left: bool,
    pub selected_right: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScasLinkView {
    pub label: String,
    pub href: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScasAnchorView {
    pub index: usize,
    pub id: String,
    pub label: String,
    pub prev_id: String,
    pub next_id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScasComparePairView {
    pub status: String,
    pub left: ScasCompareSideView,
    pub right: ScasCompareSideView,
    pub has_changed_fields: bool,
    pub changed_fields: Vec<String>,
    pub swap_href: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScasCompareSideView {
    pub anchor_id: String,
    pub doc_id: String,
    pub version: String,
    pub is_synthetic: bool,
    pub has_test_id: bool,
    pub test_id: String,
    pub section_nr_html: String,
    pub section_title_html: String,
    pub fields: Vec<ScasFieldView>,
    pub has_fields: bool,
    pub has_ais: bool,
    pub ais: ScasAisBadge,
    pub ais_refinements: Vec<ScasAisRefinementView>,
    pub chain_groups: Vec<ScasChainGroupView>,
    pub has_chain: bool,
    pub specs_search_url: String,
    pub has_specs_search: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompareDiffKind {
    Replace,
    Insert,
    Delete,
}

impl CompareDiffKind {
    fn mark_tag(self) -> &'static str {
        match self {
            Self::Replace => "span",
            Self::Insert => "ins",
            Self::Delete => "del",
        }
    }

    fn mark_class(self) -> &'static str {
        match self {
            Self::Replace => "diff",
            Self::Insert => "diff-ins",
            Self::Delete => "diff-del",
        }
    }
}

fn parse_diff_wrapper_start(line: &str) -> Option<(String, CompareDiffKind, usize)> {
    let trimmed = line.trim();
    if !trimmed.starts_with("<div id='change_") || !trimmed.ends_with('>') {
        return None;
    }
    let id_start = trimmed.find("id='")? + 4;
    let id_end = trimmed[id_start..].find('\'')? + id_start;
    let id = trimmed[id_start..id_end].to_owned();
    let class_start = trimmed.find("class='")? + 7;
    let class_end = trimmed[class_start..].find('\'')? + class_start;
    let class = &trimmed[class_start..class_end];
    let kind = if class.split_whitespace().any(|part| part == "diff-ins") {
        CompareDiffKind::Insert
    } else if class.split_whitespace().any(|part| part == "diff-del") {
        CompareDiffKind::Delete
    } else {
        CompareDiffKind::Replace
    };
    let open_end = trimmed.find('>')? + 1;
    Some((id, kind, open_end))
}

fn is_diff_wrapper_end(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed == "</div>" || trimmed == "</ins></div>" || trimmed == "</del></div>"
}

fn has_visible_text(line: &str) -> bool {
    let mut in_tag = false;
    for character in line.chars() {
        match character {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag && !character.is_whitespace() => return true,
            _ => {}
        }
    }
    false
}

fn inject_attribute(tag: &str, attribute: &str) -> String {
    let trimmed = tag.trim();
    let Some(close) = trimmed.find('>') else {
        return tag.to_owned();
    };
    let insert_at = if trimmed[..close].ends_with('/') {
        close - 1
    } else {
        close
    };
    format!(
        "{} {}{}",
        trimmed[..insert_at].trim_end(),
        attribute,
        &trimmed[insert_at..]
    )
}

fn first_element_tag(line: &str) -> Option<(String, usize)> {
    let trimmed = line.trim();
    if !trimmed.starts_with('<') || trimmed.starts_with("</") || trimmed.starts_with("<!") {
        return None;
    }
    let after = &trimmed[1..];
    let name_len = after
        .find(|character: char| character.is_whitespace() || character == '>' || character == '/')
        .unwrap_or(after.len());
    if name_len == 0 {
        return None;
    }
    let name = after[..name_len].to_ascii_lowercase();
    if !name
        .chars()
        .next()
        .is_some_and(|character| character.is_ascii_alphabetic())
    {
        return None;
    }
    let close = trimmed.find('>')?;
    Some((name, close + 1))
}

fn contains_block_markup(fragment: &str) -> bool {
    let lower = fragment.to_ascii_lowercase();
    [
        "<p",
        "<ul",
        "<ol",
        "<li",
        "<div",
        "<blockquote",
        "<table",
        "<pre",
        "<h1",
        "<h2",
        "<h3",
        "<h4",
        "<h5",
        "<h6",
    ]
    .iter()
    .any(|tag| lower.contains(tag))
}

fn wrap_diff_mark(content: &str, kind: CompareDiffKind, id: Option<&str>) -> String {
    let tag = kind.mark_tag();
    let class = kind.mark_class();
    match id {
        Some(id) => format!("<{tag} id='{id}' class='diff-mark {class}'>{content}</{tag}>"),
        None => format!("<{tag} class='diff-mark {class}'>{content}</{tag}>"),
    }
}

fn highlight_diff_line(line: &str, kind: CompareDiffKind, id: Option<&str>) -> String {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return id
            .map(|id| format!("<span id='{id}' class='diff-anchor' aria-hidden='true'></span>"))
            .unwrap_or_default();
    }

    let Some((tag_name, open_end)) = first_element_tag(trimmed) else {
        return wrap_diff_mark(trimmed, kind, id);
    };

    let closing = format!("</{tag_name}>");
    let Some(close_start) = trimmed.to_ascii_lowercase().rfind(&closing) else {
        return wrap_diff_mark(trimmed, kind, id);
    };
    if close_start < open_end || !trimmed[close_start + closing.len()..].trim().is_empty() {
        return wrap_diff_mark(trimmed, kind, id);
    }

    let mut opening = trimmed[..open_end].to_owned();
    if let Some(id) = id {
        opening = inject_attribute(&opening, &format!("id='{id}'"));
    }
    let inner = &trimmed[open_end..close_start];
    let closing_original = &trimmed[close_start..];
    if inner.trim().is_empty() {
        return format!("{opening}{inner}{closing_original}");
    }
    if contains_block_markup(inner) {
        let opening = inject_attribute(
            &opening,
            &format!("class='diff-mark {}'", kind.mark_class()),
        );
        return format!("{opening}{inner}{closing_original}");
    }
    let marked = wrap_diff_mark(inner, kind, None);
    format!("{opening}{marked}{closing_original}")
}

fn emit_diff_block(id: &str, kind: CompareDiffKind, content_lines: &[&str], out: &mut Vec<String>) {
    let mut anchor_placed = false;
    for line in content_lines {
        let trimmed = line.trim();
        let visible = has_visible_text(trimmed);

        // Deleted structural tags are not part of the right-hand document and
        // would corrupt its list/paragraph nesting if inserted verbatim.
        if kind == CompareDiffKind::Delete && !visible {
            continue;
        }

        if !visible {
            let mut emitted = trimmed.to_owned();
            if !anchor_placed {
                if let Some((_, open_end)) = first_element_tag(trimmed) {
                    let opening = trimmed[..open_end].to_owned();
                    let rest = &trimmed[open_end..];
                    emitted = format!(
                        "{}{}",
                        inject_attribute(&opening, &format!("id='{id}'")),
                        rest
                    );
                    anchor_placed = true;
                }
            }
            out.push(emitted);
            continue;
        }

        let line_id = (!anchor_placed).then_some(id);
        let emitted = highlight_diff_line(trimmed, kind, line_id);
        if line_id.is_some() {
            anchor_placed = true;
        }
        out.push(emitted);
    }
    if !anchor_placed {
        out.push(format!(
            "<span id='{id}' class='diff-anchor' aria-hidden='true'></span>"
        ));
    }
}

/// Converts legacy `<div class='diff'>` blocks in compare fields into valid
/// inline/block-safe highlights. The diff engine keeps its legacy markup for
/// exports and parity tests; this display pass removes the block wrappers that
/// broke list/paragraph spacing when the HTML was rendered in the browser.
fn normalize_compare_diff_html(html: &str) -> String {
    if !html.contains("<div id='change_") {
        return html.to_owned();
    }
    let lines = html.split('\n').collect::<Vec<_>>();
    let mut out = Vec::with_capacity(lines.len());
    let mut index = 0usize;
    while index < lines.len() {
        if let Some((id, kind, open_end)) = parse_diff_wrapper_start(lines[index]) {
            let rest = lines[index][open_end..].trim();
            if let Some(inline) = rest.strip_suffix("</div>") {
                let inline = inline.trim();
                let content = inline
                    .strip_prefix("<ins>")
                    .and_then(|value| value.strip_suffix("</ins>"))
                    .or_else(|| {
                        inline
                            .strip_prefix("<del>")
                            .and_then(|value| value.strip_suffix("</del>"))
                    })
                    .unwrap_or(inline);
                emit_diff_block(&id, kind, &[content], &mut out);
                index += 1;
                continue;
            }
            index += 1;
            let mut content = Vec::new();
            while index < lines.len() && !is_diff_wrapper_end(lines[index]) {
                content.push(lines[index]);
                index += 1;
            }
            if index < lines.len() {
                index += 1;
            }
            emit_diff_block(&id, kind, &content, &mut out);
        } else {
            out.push(lines[index].to_owned());
            index += 1;
        }
    }
    out.join("\n")
}

fn compare_side_view(
    test: &ComparedTest,
    doc_id: &str,
    doc_number: &str,
    is_right: bool,
) -> ScasCompareSideView {
    let synthetic = test.is_synthetic();
    let anchor_id = if is_right {
        if synthetic {
            format!("{}-{}-missing", test.section_nr, doc_id)
        } else {
            format!("{}-{}", test.section_nr, doc_id)
        }
    } else if synthetic {
        format!("{}-{}", test.section_nr, doc_id)
    } else {
        test.section_nr.clone()
    };
    let fields = LEGACY_FIELD_LABELS
        .iter()
        .map(|(label, key)| ScasFieldView {
            label: (*label).to_owned(),
            html: normalize_compare_diff_html(test.field(key).unwrap_or("")),
        })
        .collect::<Vec<_>>();
    let (has_ais, ais) = ais_badge_from_refinements(&test.ais_refinements);
    let ais_refinements = ais_refinement_views(&test.ais_refinements, doc_number);
    let groups: Vec<(usize, Vec<String>)> = test
        .same_version_docs
        .iter()
        .map(|(group, doc_ids)| (*group, doc_ids.clone()))
        .collect();
    let chain_groups =
        version_chain_groups(groups.into_iter(), doc_number, doc_id, &test.section_nr);
    let specs = specs_search_link(DEFAULT_SPECS_BASE_URL, doc_number);
    let has_fields = !synthetic;
    ScasCompareSideView {
        anchor_id,
        doc_id: doc_id.to_owned(),
        version: String::new(),
        is_synthetic: synthetic,
        has_test_id: !test.test_id.is_empty(),
        test_id: test.test_id.clone(),
        section_nr_html: normalize_compare_diff_html(test.display_section_nr()),
        section_title_html: normalize_compare_diff_html(&test.section_title),
        has_fields,
        fields,
        has_ais,
        ais,
        ais_refinements,
        has_chain: !chain_groups.is_empty(),
        chain_groups,
        has_specs_search: specs.is_some(),
        specs_search_url: specs.unwrap_or_default(),
    }
}

fn scas_truthy(value: Option<&str>) -> bool {
    matches!(
        value.unwrap_or("").to_ascii_lowercase().as_str(),
        "1" | "true" | "yes"
    )
}

fn compare_view(
    result: &glue_scas::compare::CompareResult,
    doc_number: &str,
    shell: PageShell,
) -> ScasCompareTemplate {
    let left = &result.left_doc;
    let right = &result.right_doc;
    let left_doc_id = left.doc_id().to_owned();
    let right_doc_id = right.doc_id().to_owned();
    let compare_url = format!(
        "/{doc_number}/{}/{}",
        encode_segment(&left_doc_id),
        encode_segment(&right_doc_id)
    );
    let options = result.options;
    let doc_options = left
        .family
        .iter()
        .map(|doc| ScasCompareDocOption {
            doc_id: doc.doc_id().to_owned(),
            label: format!("{} ({})", doc.version_string(), doc.doc_id()),
            selected_left: doc.doc_id() == left_doc_id.as_str(),
            selected_right: doc.doc_id() == right_doc_id.as_str(),
        })
        .collect::<Vec<_>>();
    let only_toggle_label = if options.only_changed {
        "Show all".to_owned()
    } else {
        "Show only changed".to_owned()
    };
    let only_toggle_href = if options.only_changed {
        if options.ais_only {
            format!("{compare_url}?ais_only=1")
        } else {
            compare_url.clone()
        }
    } else {
        let mut href = format!("{compare_url}?only_changed=1");
        if options.ais_only {
            href.push_str("&ais_only=1");
        }
        href
    };
    let ais_toggle_label = if options.ais_only {
        "Show all".to_owned()
    } else {
        "Show AIS N2 only".to_owned()
    };
    let ais_toggle_href = if options.ais_only {
        if options.only_changed {
            format!("{compare_url}?only_changed=1")
        } else {
            compare_url.clone()
        }
    } else {
        let mut href = format!("{compare_url}?ais_only=1");
        if options.only_changed {
            href.push_str("&only_changed=1");
        }
        href
    };
    let export_suffix = if options.only_changed {
        "&only_changed=1"
    } else {
        ""
    };
    let export_links = vec![
        ScasLinkView {
            label: "CSV".to_owned(),
            href: format!("{compare_url}?format=csv{export_suffix}"),
        },
        ScasLinkView {
            label: "JSON".to_owned(),
            href: format!("{compare_url}?format=json{export_suffix}"),
        },
        ScasLinkView {
            label: "Markdown".to_owned(),
            href: format!("{compare_url}?format=markdown{export_suffix}"),
        },
    ];
    let swap_href = format!(
        "/{doc_number}/{}/{}",
        encode_segment(&right_doc_id),
        encode_segment(&left_doc_id)
    );
    let count = result.diff_count;
    let last_change_id = if count > 0 {
        format!("change_{}", count - 1)
    } else {
        String::new()
    };
    let anchors = result
        .anchors
        .iter()
        .map(|anchor| {
            let divisor = count.max(1);
            let prev = (anchor.index + divisor - 1) % divisor;
            let next = (anchor.index + 1) % divisor;
            ScasAnchorView {
                index: anchor.index,
                id: anchor.id.clone(),
                label: anchor.label.clone(),
                prev_id: format!("change_{prev}"),
                next_id: format!("change_{next}"),
            }
        })
        .collect::<Vec<_>>();
    let visible_pairs = result
        .visible_pairs
        .iter()
        .map(|pair| {
            let mut left_view = compare_side_view(&pair.left, &left_doc_id, doc_number, false);
            let mut right_view = compare_side_view(&pair.right, &right_doc_id, doc_number, true);
            left_view.version = left.version();
            right_view.version = right.version();
            ScasComparePairView {
                status: pair.status.as_str().to_owned(),
                swap_href: format!(
                    "/{doc_number}/{}/{}#{}",
                    encode_segment(&right_doc_id),
                    encode_segment(&left_doc_id),
                    left_view.anchor_id
                ),
                left: left_view,
                right: right_view,
                has_changed_fields: !pair.changed_fields.is_empty(),
                changed_fields: pair.changed_fields.clone(),
            }
        })
        .collect::<Vec<_>>();
    let has_visible_pairs = !visible_pairs.is_empty();
    ScasCompareTemplate {
        shell,
        nf_name: left.nf_name().to_owned(),
        doc_number: doc_number.to_owned(),
        left_doc_id,
        right_doc_id,
        left_version: left.version(),
        right_version: right.version(),
        doc_options,
        compare_url,
        only_changed: options.only_changed,
        ais_only: options.ais_only,
        only_toggle_label,
        only_toggle_href,
        ais_toggle_label,
        ais_toggle_href,
        export_links,
        swap_href,
        summary_changed: result.summary.changed,
        summary_added: result.summary.added,
        summary_removed: result.summary.removed,
        summary_unchanged: result.summary.unchanged,
        has_anchors: !anchors.is_empty(),
        diff_count: count,
        anchors,
        last_change_id,
        visible_pairs,
        has_visible_pairs,
    }
}

async fn scas_compare(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((doc_number, doc_id1, doc_id2)): Path<(String, String, String)>,
    Query(params): Query<ScasCompareQuery>,
) -> Response {
    let Some(db) = scas_db(&state) else {
        return error_page(
            &state,
            &headers,
            StatusCode::SERVICE_UNAVAILABLE,
            "SCAS unavailable",
            "SCAS database paths are unavailable.",
        );
    };
    let options = CompareOptions {
        only_changed: scas_truthy(params.only_changed.as_deref()),
        ais_only: scas_truthy(params.ais_only.as_deref()),
    };
    let result = match compare_docs_with_specs_base(
        &db,
        &doc_number,
        &doc_id1,
        &doc_id2,
        options,
        DEFAULT_SPECS_BASE_URL,
    ) {
        Ok(Some(result)) => result,
        Ok(None) => {
            return error_page(
                &state,
                &headers,
                StatusCode::NOT_FOUND,
                "Comparison not found",
                format!(
                    "Both editions {doc_id1} and {doc_id2} must exist in document family {doc_number}."
                ),
            );
        }
        Err(error) => {
            return error_page(
                &state,
                &headers,
                StatusCode::SERVICE_UNAVAILABLE,
                "SCAS database unavailable",
                error.to_string(),
            );
        }
    };
    if let Some(format) = params.format.as_deref().and_then(ExportFormat::parse) {
        return export_response(export_compare(&result, format));
    }
    let session = auth::session_for_request(&state, &headers);
    let shell = PageShell::new(
        &state,
        session.as_ref(),
        "home",
        &format!("/{doc_number}/{doc_id1}/{doc_id2}"),
    );
    let template = compare_view(&result, &doc_number, shell);
    render_response(&template, StatusCode::OK)
}

#[derive(Debug, Default, Deserialize)]
struct ScasComparePickerQuery {
    doc_id1: Option<String>,
    doc_id2: Option<String>,
}

async fn scas_compare_picker(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(doc_number): Path<String>,
    Query(params): Query<ScasComparePickerQuery>,
) -> Response {
    let doc_id1 = params.doc_id1.unwrap_or_default();
    let doc_id2 = params.doc_id2.unwrap_or_default();
    let Some(db) = scas_db(&state) else {
        return error_page(
            &state,
            &headers,
            StatusCode::SERVICE_UNAVAILABLE,
            "SCAS unavailable",
            "SCAS database paths are unavailable.",
        );
    };
    let documents = match db.documents_by_number(&doc_number) {
        Ok(documents) => documents,
        Err(error) => {
            return error_page(
                &state,
                &headers,
                StatusCode::BAD_REQUEST,
                "Invalid comparison request",
                error.to_string(),
            );
        }
    };
    let valid_doc_ids: BTreeSet<&str> = documents.iter().map(glue_scas::Doc::doc_id).collect();
    if doc_id1.is_empty()
        || doc_id2.is_empty()
        || !valid_doc_ids.contains(doc_id1.as_str())
        || !valid_doc_ids.contains(doc_id2.as_str())
    {
        return error_page(
            &state,
            &headers,
            StatusCode::BAD_REQUEST,
            "Invalid comparison request",
            "Select two valid editions from this document family.",
        );
    }
    let location = format!(
        "/{}/{}/{}",
        encode_segment(&doc_number),
        encode_segment(&doc_id1),
        encode_segment(&doc_id2)
    );
    match HeaderValue::from_str(&location) {
        Ok(value) => (StatusCode::FOUND, [(header::LOCATION, value)]).into_response(),
        Err(_) => error_page(
            &state,
            &headers,
            StatusCode::BAD_REQUEST,
            "Invalid comparison request",
            "The requested comparison path is not a valid URL.",
        ),
    }
}

// ---------------------------------------------------------------------------
// Router
// ---------------------------------------------------------------------------

async fn scas_not_found() -> Response {
    (StatusCode::NOT_FOUND, "not found").into_response()
}

/// Public SCAS page/export routes; health, status, auth and shared static
/// assets are mounted by the role router.
pub(crate) fn scas_page_routes() -> Router<AppState> {
    Router::new()
        .route("/", get(scas_matrix))
        .route("/search", get(scas_search))
        .route("/updates", get(scas_updates))
        .route("/compare/{doc_number}", get(scas_compare_picker))
        .route("/doc/{doc_number}", get(scas_document))
        .route("/scas/{doc}", get(scas_alias_redirect))
        .route("/internal", any(scas_not_found))
        .route("/internal/{*path}", any(scas_not_found))
        .route("/api/{*path}", get(scas_not_found))
        .route("/static/{*path}", get(scas_not_found))
        .route("/{doc_number}", get(scas_document))
        .route("/{doc_number}/{doc_id}", get(scas_edition))
        .route("/{doc_number}/{doc_id1}/{doc_id2}", get(scas_compare))
}

#[cfg(test)]
mod compare_display_tests {
    use super::normalize_compare_diff_html;

    #[test]
    fn inline_and_paragraph_diffs_keep_text_flow() {
        assert_eq!(
            normalize_compare_diff_html(
                "Intro\n<div id='change_0' class='diff'>\n<p>New <strong>purpose</strong></p>\n</div>\n<p>Tail</p>"
            ),
            "Intro\n<p id='change_0'><span class='diff-mark diff'>New <strong>purpose</strong></span></p>\n<p>Tail</p>"
        );
        assert_eq!(
            normalize_compare_diff_html("<div id='change_1' class='diff-del'>Old title</div>"),
            "<del id='change_1' class='diff-mark diff-del'>Old title</del>"
        );
    }

    #[test]
    fn list_diffs_restore_valid_list_structure_without_block_wrappers() {
        let html = "<ul>\n<li>\n<p>Before</p>\n</li>\n<li>\n<div id='change_0' class='diff'>\n<p>Changed item</p>\n</div>\n</li>\n<div id='change_1' class='diff-ins'><ins>\n</li>\n<li>\n</ins></div>\n<li>\n<p>After</p>\n</li>\n</ul>";
        let normalized = normalize_compare_diff_html(html);
        assert!(!normalized.contains("<div id='change_"));
        assert!(normalized.contains("<li id='change_1'>"));
        assert!(normalized
            .contains("<p id='change_0'><span class='diff-mark diff'>Changed item</span></p>"));
        assert!(normalized.contains("</li>\n<li id='change_1'>\n<li>\n<p>After</p>"));
    }
}
