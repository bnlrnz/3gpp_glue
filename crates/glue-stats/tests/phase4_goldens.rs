#![forbid(unsafe_code)]
//! Phase 4 end-to-end golden replays (P4-20b, `G-STATS` and
//! `G-STATS-EXPECTED-CHANGE`).
//!
//! Replays committed synthetic Stats fixtures through the P4-16b recipe
//! executor and the P4-16a immutable run/artifact store, pinning full run
//! manifests, artifact names/kinds/sidecar associations, exact `.txt`
//! sidecar text, raw animation frame CSV text, deterministic image
//! dimensions/SHA-256 signatures and immutable rerun/reuse behavior. All
//! inputs live under `fixtures/stats/` and are synthetic/fictional; see
//! `fixtures/stats/README.md` for provenance and regeneration instructions.

use std::collections::BTreeMap;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use glue_core::sidecar::Sidecar;
use glue_stats::recipes::{
    AnimationScaleOption, AnimationVariant, BasisOption, ContributionChartKey,
    ContributionChartRecipe, CountryContributionsParams, CountryPieParams, OutcomeChartParams,
    PlotVariant, PresenceOption, Recipe, RecipeExecutionContext, RecipeInputs, Sa3AnimateParams,
    Sa3PlotParams,
};
use glue_stats::runs::{RunOrigin, RunStatus, RunStore};
use glue_stats::sa3::{MeetingEntry, TdocWorkbook, REQUIRED_COLUMNS};
use glue_stats::schema::ensure_stats_schema;
use glue_stats::{ArtifactKind, RunManifest};
use rusqlite::{params, Connection};
use serde_json::{json, Map, Value};
use tempfile::tempdir;

type TestResult = Result<(), Box<dyn Error>>;

type FixtureResult = Result<(Vec<MeetingEntry>, Vec<TdocWorkbook>, Value), Box<dyn Error>>;

const DATASET_FIXTURE: &str = "fixtures/stats/dataset.json";
const EXPECTED_CHANGE_FIXTURE: &str = "fixtures/stats/expected_change.json";
const REGENERATE_HINT: &str =
    "cargo test -p glue-stats --test phase4_goldens regenerate_phase4_goldens -- --ignored";

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/stats")
}

fn golden_dir() -> PathBuf {
    fixtures_dir().join("phase4")
}

fn ts(raw: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(raw)
        .expect("valid timestamp")
        .with_timezone(&Utc)
}

fn read_json(path: &Path) -> Result<Value, Box<dyn Error>> {
    let text = fs::read_to_string(path)?;
    Ok(serde_json::from_str(&text)?)
}

fn parse_sa3(
    entries_value: &Value,
    workbooks_value: &Value,
) -> Result<(Vec<MeetingEntry>, Vec<TdocWorkbook>), Box<dyn Error>> {
    let entries_value = entries_value
        .as_array()
        .ok_or("entries must be a JSON array")?;
    let workbooks_value = workbooks_value
        .as_array()
        .ok_or("workbooks must be a JSON array")?;
    if entries_value.len() != workbooks_value.len() {
        return Err(format!(
            "entries/workbooks length mismatch: {} vs {}",
            entries_value.len(),
            workbooks_value.len()
        )
        .into());
    }

    let mut entries = Vec::with_capacity(entries_value.len());
    for entry in entries_value {
        let file = entry
            .get("file")
            .and_then(Value::as_str)
            .ok_or("entry missing file")?;
        let label = entry
            .get("label")
            .and_then(Value::as_str)
            .ok_or("entry missing label")?;
        let date = entry.get("date").and_then(Value::as_str).map(str::to_owned);
        entries.push(MeetingEntry::new(file, label, date));
    }

    let mut workbooks = Vec::with_capacity(workbooks_value.len());
    for workbook in workbooks_value {
        let rows_value = workbook
            .get("rows")
            .and_then(Value::as_array)
            .ok_or("workbook missing rows")?;
        let mut rows: Vec<Vec<String>> = Vec::with_capacity(rows_value.len());
        for row in rows_value {
            let cells = row.as_array().ok_or("workbook row must be an array")?;
            let mut row_cells = Vec::with_capacity(cells.len());
            for cell in cells {
                row_cells.push(
                    cell.as_str()
                        .ok_or("workbook cell must be a string")?
                        .to_owned(),
                );
            }
            rows.push(row_cells);
        }
        let row_refs: Vec<Vec<&str>> = rows
            .iter()
            .map(|row| row.iter().map(String::as_str).collect())
            .collect();
        workbooks.push(TdocWorkbook::from_rows(
            REQUIRED_COLUMNS.iter().copied(),
            row_refs.iter().map(|row| row.iter().copied()),
        )?);
    }
    Ok((entries, workbooks))
}

fn load_dataset_sa3() -> FixtureResult {
    let raw = read_json(&fixtures_dir().join("dataset.json"))?;
    let sa3 = raw.get("sa3").ok_or("dataset missing sa3")?;
    let (entries, workbooks) = parse_sa3(
        sa3.get("entries").ok_or("dataset missing sa3.entries")?,
        sa3.get("workbooks")
            .ok_or("dataset missing sa3.workbooks")?,
    )?;
    Ok((entries, workbooks, raw))
}

fn load_expected_change_sa3() -> FixtureResult {
    let raw = read_json(&fixtures_dir().join("expected_change.json"))?;
    let (entries, workbooks) = parse_sa3(
        raw.get("entries").ok_or("fixture missing entries")?,
        raw.get("workbooks").ok_or("fixture missing workbooks")?,
    )?;
    Ok((entries, workbooks, raw))
}

/// Builds the synthetic attendance SQLite fixture from `dataset.json` using
/// the production schema.
fn build_attendance_db(dataset: &Value) -> Result<(tempfile::TempDir, Connection), Box<dyn Error>> {
    let db = dataset
        .get("attendance_db")
        .ok_or("dataset missing attendance_db")?;
    let dir = tempdir()?;
    let path = dir.path().join("attendance.sqlite");
    let mut conn = Connection::open(&path)?;
    ensure_stats_schema(&mut conn)?;

    for meeting in db["meetings"].as_array().ok_or("meetings not array")? {
        conn.execute(
            "INSERT INTO meeting(meeting_id, group_code, start_date, cancelled, weight) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                meeting["meeting_id"].as_i64().ok_or("meeting_id")?,
                meeting["group_code"].as_str().ok_or("group_code")?,
                meeting["start_date"].as_str().ok_or("start_date")?,
                meeting["cancelled"].as_i64().ok_or("cancelled")?,
                meeting["weight"].as_f64().ok_or("weight")?,
            ],
        )?;
    }
    for person in db["persons"].as_array().ok_or("persons not array")? {
        conn.execute(
            "INSERT INTO person(person_id, display) VALUES (?1, ?2)",
            params![
                person["person_id"].as_i64().ok_or("person_id")?,
                person["display"].as_str().ok_or("display")?,
            ],
        )?;
    }
    for org in db["orgs"].as_array().ok_or("orgs not array")? {
        conn.execute(
            "INSERT INTO org(org_id, canonical_name) VALUES (?1, ?2)",
            params![
                org["org_id"].as_i64().ok_or("org_id")?,
                org["canonical_name"].as_str().ok_or("canonical_name")?,
            ],
        )?;
    }
    for ownership in db["ownership"].as_array().ok_or("ownership not array")? {
        conn.execute(
            "INSERT INTO org_ownership(org_id, version, registration_country, owner_country, \
             method, confidence, decided_at, decided_by) \
             VALUES (?1, ?2, ?3, ?4, 'test', 1.0, '2026-01-01T00:00:00Z', 'test')",
            params![
                ownership["org_id"].as_i64().ok_or("org_id")?,
                ownership["version"].as_i64().ok_or("version")?,
                ownership
                    .get("registration_country")
                    .and_then(Value::as_str),
                ownership.get("owner_country").and_then(Value::as_str),
            ],
        )?;
    }
    for attendance in db["attendance"].as_array().ok_or("attendance not array")? {
        conn.execute(
            "INSERT INTO attendance(participant_id, person_id, meeting_id, hiring_org_id, \
             role_class, presence_type, presence_confirmed, registration_country, \
             legacy_owner_country, resolution_version) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 1)",
            params![
                attendance["participant_id"]
                    .as_i64()
                    .ok_or("participant_id")?,
                attendance["person_id"].as_i64().ok_or("person_id")?,
                attendance["meeting_id"].as_i64().ok_or("meeting_id")?,
                attendance["org_id"].as_i64().ok_or("org_id")?,
                attendance["role_class"].as_str().ok_or("role_class")?,
                attendance.get("presence_type").and_then(Value::as_i64),
                attendance["presence_confirmed"]
                    .as_i64()
                    .ok_or("presence_confirmed")?,
                attendance
                    .get("registration_country")
                    .and_then(Value::as_str),
                attendance
                    .get("legacy_owner_country")
                    .and_then(Value::as_str),
            ],
        )?;
    }
    Ok((dir, conn))
}

fn open_store(dir: &Path) -> RunStore {
    RunStore::open(dir.join("artifacts"), dir.join("operations.db")).expect("open run store")
}

fn image_dimensions(name: &str, bytes: &[u8]) -> Result<(u32, u32), Box<dyn Error>> {
    if name.ends_with(".png") {
        if bytes.len() < 24 || &bytes[..8] != b"\x89PNG\r\n\x1a\n" {
            return Err(format!("{name} is not a PNG").into());
        }
        let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        Ok((width, height))
    } else if name.ends_with(".gif") {
        if bytes.len() < 10 || (&bytes[..6] != b"GIF89a" && &bytes[..6] != b"GIF87a") {
            return Err(format!("{name} is not a GIF").into());
        }
        let width = u32::from(u16::from_le_bytes([bytes[6], bytes[7]]));
        let height = u32::from(u16::from_le_bytes([bytes[8], bytes[9]]));
        Ok((width, height))
    } else {
        Err(format!("{name} is not an image artifact").into())
    }
}

fn assert_no_temp_leftovers(store: &RunStore, temp_root: &Path) -> TestResult {
    let staging = store.artifacts_root().join("runs").join(".staging");
    assert_eq!(fs::read_dir(&staging)?.count(), 0, "staging must be empty");
    if temp_root.exists() {
        assert_eq!(
            fs::read_dir(temp_root)?.count(),
            0,
            "workspace temp root must be empty"
        );
    }
    Ok(())
}

/// Executes one recipe through the run store with fixed timestamps, pins the
/// manifest and artifact metadata/text, decodes image dimensions and checks
/// immutable rerun/reuse, returning a snapshot suitable for comparison with a
/// committed golden.
fn run_snapshot(
    fixture_path: &str,
    recipe: &Recipe,
    inputs: &RecipeInputs<'_>,
    created_at: &str,
) -> Result<Value, Box<dyn Error>> {
    let dir = tempdir()?;
    let store = open_store(dir.path());
    let temp_root = dir.path().join("workspace");
    let created = ts(created_at);
    let context = RecipeExecutionContext::new(created).with_temp_root(&temp_root);
    let outcome = glue_stats::recipes::execute_recipe(recipe, inputs, &store, &context)?;

    assert!(!outcome.reused, "first execution must create a run");
    assert_eq!(outcome.run.status, RunStatus::Succeeded);
    assert_eq!(outcome.run.origin, RunOrigin::Generated);
    assert_eq!(outcome.run.created_at, "2026-01-01T00:00:00.000Z");
    assert_eq!(
        outcome.run.finished_at.as_deref(),
        Some("2026-01-01T00:00:00.000Z")
    );
    assert_eq!(outcome.run.recipe, recipe.recipe_name());

    let manifest_path = store.manifest_path(outcome.run_id())?;
    let manifest_text = fs::read_to_string(&manifest_path)?;
    let canonical_manifest = outcome.manifest.to_canonical_json()?;
    assert_eq!(manifest_text, canonical_manifest);
    let parsed_manifest = RunManifest::from_json(&manifest_text)?;
    assert_eq!(parsed_manifest, outcome.manifest);
    assert_eq!(store.get_manifest(outcome.run_id())?, outcome.manifest);
    assert_eq!(outcome.manifest.artifacts, outcome.artifacts);
    assert_eq!(store.list_artifacts(outcome.run_id())?, outcome.artifacts);

    let names: Vec<&str> = outcome
        .artifacts
        .iter()
        .map(|artifact| artifact.name.as_str())
        .collect();
    let mut sorted = names.clone();
    sorted.sort_unstable();
    assert_eq!(names, sorted, "manifest artifacts must be sorted by name");

    let mut image_signatures = Map::new();
    let mut sidecar_texts = Map::new();
    let mut text_artifacts = Map::new();

    for artifact in &outcome.artifacts {
        assert!(
            artifact.visible,
            "artifact must be visible: {}",
            artifact.name
        );
        assert_eq!(artifact.relative_path, format!("files/{}", artifact.name));
        assert_eq!(
            artifact.kind,
            glue_stats::classify_artifact_kind(&artifact.name)
        );
        assert_eq!(artifact.media_type, artifact.kind.media_type());
        let bytes = store.read_artifact_bytes(outcome.run_id(), &artifact.name, true)?;
        assert_eq!(bytes.len() as u64, artifact.size_bytes);
        assert!(
            !bytes.is_empty(),
            "artifact must not be empty: {}",
            artifact.name
        );
        assert_eq!(
            glue_stats::artifacts::sha256_hex(&bytes),
            artifact.sha256,
            "sha256 mismatch for {}",
            artifact.name
        );

        if artifact.kind.is_image() {
            let (width, height) = image_dimensions(&artifact.name, &bytes)?;
            assert!(width > 0 && height > 0, "zero image dimensions");
            image_signatures.insert(
                artifact.name.clone(),
                json!({
                    "format": artifact.kind.as_str(),
                    "width": width,
                    "height": height,
                    "size_bytes": artifact.size_bytes,
                    "sha256": artifact.sha256,
                }),
            );
        } else if artifact.kind == ArtifactKind::Sidecar {
            let text = String::from_utf8(bytes)?;
            assert!(!text.contains('\r'), "sidecars use LF endings");
            let parsed = Sidecar::parse(&text)?;
            assert!(!parsed.rows().is_empty(), "sidecar has a CSV header row");
            let image = artifact
                .sidecar_for
                .as_deref()
                .ok_or_else(|| format!("sidecar {} must associate an image", artifact.name))?;
            assert!(
                outcome
                    .artifacts
                    .iter()
                    .any(|candidate| candidate.name == image && candidate.kind.is_image()),
                "sidecar {} target {image} must be a stored image",
                artifact.name
            );
            assert_eq!(
                store
                    .verify_sidecar(outcome.run_id(), &artifact.name)?
                    .rows(),
                parsed.rows()
            );
            sidecar_texts.insert(artifact.name.clone(), Value::String(text));
        } else {
            let text = String::from_utf8(bytes)?;
            text_artifacts.insert(artifact.name.clone(), Value::String(text));
        }
    }

    // A second execution with the same recipe+params and a later timestamp
    // must return the existing immutable run and rewrite nothing.
    let rerun = glue_stats::recipes::execute_recipe(
        recipe,
        inputs,
        &store,
        &RecipeExecutionContext::new(ts("2026-01-02T00:00:00Z")).with_temp_root(&temp_root),
    )?;
    assert!(
        rerun.reused,
        "second execution must reuse the immutable run"
    );
    assert_eq!(rerun.run_id(), outcome.run_id());
    assert_eq!(rerun.manifest, outcome.manifest);
    assert_eq!(rerun.artifacts, outcome.artifacts);
    assert_eq!(fs::read_to_string(&manifest_path)?, manifest_text);
    assert_eq!(store.count_runs()?, 1);
    assert_no_temp_leftovers(&store, &temp_root)?;

    Ok(json!({
        "input_fixture": fixture_path,
        "run_id": outcome.run_id(),
        "recipe": outcome.run.recipe,
        "params": outcome.run.params,
        "manifest": serde_json::to_value(&outcome.manifest)?,
        "image_signatures": Value::Object(image_signatures),
        "sidecar_texts": Value::Object(sidecar_texts),
        "text_artifacts": Value::Object(text_artifacts),
        "rerun": {
            "created_at": "2026-01-02T00:00:00Z",
            "reused": true,
            "run_id_unchanged": true,
            "manifest_bytes_unchanged": true,
            "artifacts_unchanged": true,
            "run_count": 1,
        },
    }))
}

fn with_header(body: Value, provenance: &str) -> Value {
    let mut object = Map::new();
    object.insert("schema_version".to_owned(), json!(1));
    object.insert("synthetic".to_owned(), json!(true));
    object.insert("provenance".to_owned(), json!(provenance));
    if let Value::Object(entries) = body {
        for (key, value) in entries {
            object.insert(key, value);
        }
    } else {
        object.insert("result".to_owned(), body);
    }
    Value::Object(object)
}

fn assert_json_golden(file_name: &str, actual: &Value) -> TestResult {
    let path = golden_dir().join(file_name);
    let golden =
        fs::read_to_string(&path).map_err(|error| format!("read {}: {error}", path.display()))?;
    let mut actual_text = serde_json::to_string_pretty(actual)?;
    actual_text.push('\n');
    assert_eq!(
        actual_text,
        golden,
        "golden mismatch for {}; regenerate with: {REGENERATE_HINT}",
        path.display()
    );
    let expected: Value = serde_json::from_str(&golden)?;
    assert_eq!(&expected, actual, "golden JSON roundtrip mismatch");
    Ok(())
}

fn write_json_golden(file_name: &str, value: &Value) -> TestResult {
    let dir = golden_dir();
    fs::create_dir_all(&dir)?;
    let mut text = serde_json::to_string_pretty(value)?;
    text.push('\n');
    fs::write(dir.join(file_name), text)?;
    Ok(())
}

fn sidecar_numeric_rows(text: &str) -> Result<BTreeMap<String, i64>, Box<dyn Error>> {
    let parsed = Sidecar::parse(text)?;
    let rows = parsed.rows();
    if rows.len() < 2 {
        return Err("sidecar has no data rows".into());
    }
    let mut out = BTreeMap::new();
    for row in &rows[1..] {
        let label = row.first().ok_or("sidecar row missing label")?.clone();
        let value: i64 = row.get(1).ok_or("sidecar row missing count")?.parse()?;
        out.insert(label, value);
    }
    Ok(out)
}

fn expected_change_snapshot() -> Result<Value, Box<dyn Error>> {
    let (entries, workbooks, fixture) = load_expected_change_sa3()?;
    let inputs = RecipeInputs::new().with_sa3(&entries, &workbooks);
    let recipe = Recipe::Sa3Plot(Sa3PlotParams {
        variant: PlotVariant::Both,
        only: Some(vec!["delegate".to_owned(), "coop".to_owned()]),
        skip: None,
        dpi: 40,
        figsize: Some((5.0, 3.0)),
        source: "bsi".to_owned(),
        no_data: false,
    });
    let run = run_snapshot(
        EXPECTED_CHANGE_FIXTURE,
        &recipe,
        &inputs,
        "2026-01-01T00:00:00Z",
    )?;

    let mut body = Map::new();
    body.insert("input_fixture".to_owned(), json!(EXPECTED_CHANGE_FIXTURE));
    body.insert(
        "intentional_change_note".to_owned(),
        fixture
            .get("intentional_change_note")
            .cloned()
            .ok_or("fixture missing intentional_change_note")?,
    );
    body.insert(
        "expected_numeric".to_owned(),
        fixture
            .get("expected_numeric")
            .cloned()
            .ok_or("fixture missing expected_numeric")?,
    );
    body.insert("run".to_owned(), run);
    Ok(with_header(
        Value::Object(body),
        "Synthetic G-STATS-EXPECTED-CHANGE fixture replay generated by crates/glue-stats/tests/phase4_goldens.rs; no real portal/workbook/private data.",
    ))
}

// --- snapshot builders ------------------------------------------------------

fn sa3_plot_snapshot() -> Result<Value, Box<dyn Error>> {
    let (entries, workbooks, _) = load_dataset_sa3()?;
    let inputs = RecipeInputs::new().with_sa3(&entries, &workbooks);
    let recipe = Recipe::Sa3Plot(Sa3PlotParams {
        variant: PlotVariant::Both,
        only: Some(vec![
            "meetings".to_owned(),
            "delegate".to_owned(),
            "coop".to_owned(),
        ]),
        skip: None,
        dpi: 40,
        figsize: Some((5.0, 3.0)),
        source: "bsi".to_owned(),
        no_data: false,
    });
    let run = run_snapshot(DATASET_FIXTURE, &recipe, &inputs, "2026-01-01T00:00:00Z")?;
    Ok(with_header(
        json!({
            "input_fixture": DATASET_FIXTURE,
            "runs": {"sa3_plot_clean_unclean": run},
        }),
        "Synthetic Phase 4 Stats golden replay generated by crates/glue-stats/tests/phase4_goldens.rs; no real portal/workbook/private data.",
    ))
}

fn sa3_animate_snapshot() -> Result<Value, Box<dyn Error>> {
    let (entries, workbooks, _) = load_dataset_sa3()?;
    let inputs = RecipeInputs::new().with_sa3(&entries, &workbooks);
    let mut runs = Map::new();
    for (key, variant) in [
        ("clean", AnimationVariant::Clean),
        ("unclean", AnimationVariant::Unclean),
    ] {
        let recipe = Recipe::Sa3Animate(Sa3AnimateParams {
            graph: "delegate".to_owned(),
            variant,
            source: "bsi".to_owned(),
            step: 1,
            mode: glue_stats::sa3::AnimationMode::Cumulative,
            top: 5,
            sort: glue_stats::sa3::AnimationSort::Name,
            scale: AnimationScaleOption::Fixed,
            fps: Some(2.0),
            hold_last: 1.0,
            hold_first: 0.5,
            dpi: 40,
            figsize: Some((5.0, 3.5)),
            no_loop: true,
            no_labels: false,
            title: Some(format!("Synthetic delegate timeline ({key})")),
            save_data: true,
            ..Sa3AnimateParams::default()
        });
        let run = run_snapshot(DATASET_FIXTURE, &recipe, &inputs, "2026-01-01T00:00:00Z")?;
        runs.insert(key.to_owned(), run);
    }
    Ok(with_header(
        json!({
            "input_fixture": DATASET_FIXTURE,
            "runs": Value::Object(runs),
        }),
        "Synthetic Phase 4 Stats golden replay generated by crates/glue-stats/tests/phase4_goldens.rs; no real portal/workbook/private data.",
    ))
}

fn attendance_country_pie_snapshot() -> Result<Value, Box<dyn Error>> {
    let raw = read_json(&fixtures_dir().join("dataset.json"))?;
    let (_db_dir, conn) = build_attendance_db(&raw)?;
    let inputs = RecipeInputs::new().with_db(&conn);
    let recipe = Recipe::CountryPie(CountryPieParams {
        version: 1,
        basis: BasisOption::Owner,
        presence: PresenceOption::ConfirmedF2f,
        weighted: false,
        period: Some(("2024-01-01".to_owned(), "2024-12-31".to_owned())),
        top: 5,
        dpi: 40,
        figsize: (4.0, 3.0),
    });
    let run = run_snapshot(DATASET_FIXTURE, &recipe, &inputs, "2026-01-01T00:00:00Z")?;
    Ok(with_header(
        json!({
            "input_fixture": DATASET_FIXTURE,
            "runs": {"attendance_country_pie": run},
        }),
        "Synthetic Phase 4 Stats golden replay generated by crates/glue-stats/tests/phase4_goldens.rs; no real portal/workbook/private data.",
    ))
}

fn contribution_country_contributions_snapshot() -> Result<Value, Box<dyn Error>> {
    let (entries, workbooks, _) = load_dataset_sa3()?;
    let inputs = RecipeInputs::new().with_sa3(&entries, &workbooks);
    let recipe = Recipe::ContributionChart(ContributionChartRecipe::CountryContributions(
        CountryContributionsParams {
            top: 5,
            dpi: 40,
            figsize: (5.0, 3.0),
        },
    ));
    let run = run_snapshot(DATASET_FIXTURE, &recipe, &inputs, "2026-01-01T00:00:00Z")?;
    Ok(with_header(
        json!({
            "input_fixture": DATASET_FIXTURE,
            "runs": {"contribution_country_contributions": run},
        }),
        "Synthetic Phase 4 Stats golden replay generated by crates/glue-stats/tests/phase4_goldens.rs; no real portal/workbook/private data.",
    ))
}

fn contribution_company_outcomes_snapshot() -> Result<Value, Box<dyn Error>> {
    let (entries, workbooks, _) = load_dataset_sa3()?;
    let inputs = RecipeInputs::new().with_sa3(&entries, &workbooks);
    let recipe = Recipe::ContributionChart(ContributionChartRecipe::CompanyOutcomes(
        OutcomeChartParams {
            top: 5,
            dpi: 40,
            figsize: (5.0, 3.0),
        },
    ));
    let run = run_snapshot(DATASET_FIXTURE, &recipe, &inputs, "2026-01-01T00:00:00Z")?;
    Ok(with_header(
        json!({
            "input_fixture": DATASET_FIXTURE,
            "runs": {"contribution_company_outcomes": run},
        }),
        "Synthetic Phase 4 Stats golden replay generated by crates/glue-stats/tests/phase4_goldens.rs; no real portal/workbook/private data.",
    ))
}

// --- tests ------------------------------------------------------------------

#[test]
fn sa3_plot_recipe_golden() -> TestResult {
    let actual = sa3_plot_snapshot()?;
    let run = &actual["runs"]["sa3_plot_clean_unclean"];
    assert_eq!(run["recipe"], "sa3.plot");
    assert_eq!(run["manifest"]["artifacts"].as_array().unwrap().len(), 12);
    let names: Vec<&str> = run["manifest"]["artifacts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|artifact| artifact["name"].as_str().unwrap())
        .collect();
    for expected in [
        "contributions_per_delegate.png",
        "contributions_per_delegate.txt",
        "contributions_coop.png",
        "contributions_coop.txt",
        "contributions_per_meeting.png",
        "contributions_per_meeting.txt",
        "unclean_contributions_per_delegate.png",
        "unclean_contributions_per_delegate.txt",
        "unclean_contributions_coop.png",
        "unclean_contributions_coop.txt",
        "unclean_contributions_per_meeting.png",
        "unclean_contributions_per_meeting.txt",
    ] {
        assert!(names.contains(&expected), "missing artifact {expected}");
    }
    // G-STATS-EXPECTED-CHANGE numeric delta is visible in the pinned sidecars:
    // clean delegate excludes revised rows, unclean includes them.
    let clean = sidecar_numeric_rows(
        run["sidecar_texts"]["contributions_per_delegate.txt"]
            .as_str()
            .unwrap(),
    )?;
    let unclean = sidecar_numeric_rows(
        run["sidecar_texts"]["unclean_contributions_per_delegate.txt"]
            .as_str()
            .unwrap(),
    )?;
    assert_eq!(clean["Joerg Andreas"], 1);
    assert_eq!(unclean["Joerg Andreas"], 2);
    let clean_coop = sidecar_numeric_rows(
        run["sidecar_texts"]["contributions_coop.txt"]
            .as_str()
            .unwrap(),
    )?;
    let unclean_coop = sidecar_numeric_rows(
        run["sidecar_texts"]["unclean_contributions_coop.txt"]
            .as_str()
            .unwrap(),
    )?;
    assert_eq!(clean_coop["Vivo"], 2);
    assert_eq!(unclean_coop["Vivo"], 3);
    assert_json_golden("sa3_plot.golden.json", &actual)
}

#[test]
fn sa3_animate_recipe_golden() -> TestResult {
    let actual = sa3_animate_snapshot()?;
    let clean = &actual["runs"]["clean"];
    let unclean = &actual["runs"]["unclean"];
    for run in [clean, unclean] {
        assert_eq!(run["recipe"], "sa3.animate");
        assert_eq!(run["manifest"]["artifacts"].as_array().unwrap().len(), 3);
        let names: Vec<&str> = run["manifest"]["artifacts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|artifact| artifact["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            vec![
                "delegate_frames.csv",
                "delegate_timeline.gif",
                "delegate_timeline.txt"
            ]
        );
        assert!(run["text_artifacts"]["delegate_frames.csv"]
            .as_str()
            .unwrap()
            .starts_with("frame,meeting,series,category,value\n"));
    }
    assert_ne!(
        clean["text_artifacts"]["delegate_frames.csv"],
        unclean["text_artifacts"]["delegate_frames.csv"]
    );
    assert_json_golden("sa3_animate.golden.json", &actual)
}

#[test]
fn attendance_country_pie_recipe_golden() -> TestResult {
    let actual = attendance_country_pie_snapshot()?;
    let run = &actual["runs"]["attendance_country_pie"];
    assert_eq!(run["recipe"], "attendance.country_pie");
    assert_eq!(run["manifest"]["artifacts"].as_array().unwrap().len(), 2);
    assert!(run["sidecar_texts"]["country_shares.txt"]
        .as_str()
        .unwrap()
        .contains("chart_class: country_pie"));
    assert_json_golden("attendance_country_pie.golden.json", &actual)
}

#[test]
fn contribution_country_contributions_recipe_golden() -> TestResult {
    let actual = contribution_country_contributions_snapshot()?;
    let run = &actual["runs"]["contribution_country_contributions"];
    assert_eq!(run["recipe"], "contributions.chart");
    assert_eq!(
        run["params"]["chart"],
        ContributionChartKey::CountryContributions.as_str()
    );
    assert_eq!(run["manifest"]["artifacts"].as_array().unwrap().len(), 2);
    assert!(run["sidecar_texts"]["country_contributions.txt"]
        .as_str()
        .unwrap()
        .contains("chart_class: country_contributions"));
    assert_json_golden("contribution_country_contributions.golden.json", &actual)
}

#[test]
fn contribution_company_outcomes_recipe_golden() -> TestResult {
    let actual = contribution_company_outcomes_snapshot()?;
    let run = &actual["runs"]["contribution_company_outcomes"];
    assert_eq!(run["recipe"], "contributions.chart");
    assert_eq!(
        run["params"]["chart"],
        ContributionChartKey::CompanyOutcomes.as_str()
    );
    assert_eq!(run["manifest"]["artifacts"].as_array().unwrap().len(), 2);
    assert!(run["sidecar_texts"]["company_outcomes.txt"]
        .as_str()
        .unwrap()
        .contains("chart_class: company_outcomes"));
    assert_json_golden("contribution_company_outcomes.golden.json", &actual)
}

#[test]
fn expected_change_clean_revision_filtering_golden() -> TestResult {
    let actual = expected_change_snapshot()?;
    let run = &actual["run"];
    assert_eq!(run["recipe"], "sa3.plot");

    let clean_delegate = sidecar_numeric_rows(
        run["sidecar_texts"]["contributions_per_delegate.txt"]
            .as_str()
            .unwrap(),
    )?;
    let unclean_delegate = sidecar_numeric_rows(
        run["sidecar_texts"]["unclean_contributions_per_delegate.txt"]
            .as_str()
            .unwrap(),
    )?;
    let clean_coop = sidecar_numeric_rows(
        run["sidecar_texts"]["contributions_coop.txt"]
            .as_str()
            .unwrap(),
    )?;
    let unclean_coop = sidecar_numeric_rows(
        run["sidecar_texts"]["unclean_contributions_coop.txt"]
            .as_str()
            .unwrap(),
    )?;

    let expected = &actual["expected_numeric"];
    for (label, count) in expected["clean"]["delegate"].as_object().unwrap() {
        assert_eq!(
            clean_delegate.get(label).copied(),
            count.as_i64(),
            "clean delegate {label}"
        );
    }
    for (label, count) in expected["unclean"]["delegate"].as_object().unwrap() {
        assert_eq!(
            unclean_delegate.get(label).copied(),
            count.as_i64(),
            "unclean delegate {label}"
        );
    }
    for (label, count) in expected["clean"]["coop"].as_object().unwrap() {
        assert_eq!(
            clean_coop.get(label).copied(),
            count.as_i64(),
            "clean coop {label}"
        );
    }
    for (label, count) in expected["unclean"]["coop"].as_object().unwrap() {
        assert_eq!(
            unclean_coop.get(label).copied(),
            count.as_i64(),
            "unclean coop {label}"
        );
    }

    // Explicit intentional change: clean excludes revised TDocs for both
    // delegate and coop; unclean includes them. The legacy Python clean
    // counts recorded in the fixture match unclean (no revision filtering)
    // and differ from the new clean output.
    assert_ne!(clean_delegate, unclean_delegate);
    assert_ne!(clean_coop, unclean_coop);
    assert_eq!(clean_delegate["Joerg Andreas"], 1);
    assert_eq!(unclean_delegate["Joerg Andreas"], 2);
    assert_eq!(clean_delegate["Lisanne Gebhardt"], 0);
    assert_eq!(unclean_delegate["Lisanne Gebhardt"], 1);
    assert_eq!(clean_coop["Vivo"], 1);
    assert_eq!(unclean_coop["Vivo"], 2);
    let legacy = &expected["legacy_python_clean_documentation_only"];
    assert_eq!(legacy["delegate"], expected["unclean"]["delegate"]);
    assert_eq!(legacy["coop"], expected["unclean"]["coop"]);
    assert!(!actual["intentional_change_note"]
        .as_str()
        .unwrap()
        .is_empty());

    // The exact sidecars are pinned by the golden; also assert the rendered
    // row order explicitly (descending counts; clean tie preserves the
    // grouped-category order, unclean sorts the revised count first).
    let clean_coop_sidecar = Sidecar::parse(
        run["sidecar_texts"]["contributions_coop.txt"]
            .as_str()
            .unwrap(),
    )?;
    let clean_coop_rows = clean_coop_sidecar.rows();
    assert_eq!(
        clean_coop_rows
            .iter()
            .skip(1)
            .map(|row| row[0].as_str())
            .collect::<Vec<_>>(),
        vec!["Nokia", "Vivo"]
    );
    let unclean_coop_sidecar = Sidecar::parse(
        run["sidecar_texts"]["unclean_contributions_coop.txt"]
            .as_str()
            .unwrap(),
    )?;
    let unclean_coop_rows = unclean_coop_sidecar.rows();
    assert_eq!(
        unclean_coop_rows
            .iter()
            .skip(1)
            .map(|row| row[0].as_str())
            .collect::<Vec<_>>(),
        vec!["Vivo", "Nokia"]
    );

    assert_json_golden("expected_change.golden.json", &actual)
}

#[test]
#[ignore = "regenerates committed Phase 4 Stats goldens; run with --ignored after reviewing behavior changes"]
fn regenerate_phase4_goldens() -> TestResult {
    fs::create_dir_all(golden_dir())?;
    write_json_golden("sa3_plot.golden.json", &sa3_plot_snapshot()?)?;
    write_json_golden("sa3_animate.golden.json", &sa3_animate_snapshot()?)?;
    write_json_golden(
        "attendance_country_pie.golden.json",
        &attendance_country_pie_snapshot()?,
    )?;
    write_json_golden(
        "contribution_country_contributions.golden.json",
        &contribution_country_contributions_snapshot()?,
    )?;
    write_json_golden(
        "contribution_company_outcomes.golden.json",
        &contribution_company_outcomes_snapshot()?,
    )?;
    write_json_golden("expected_change.golden.json", &expected_change_snapshot()?)?;
    Ok(())
}
