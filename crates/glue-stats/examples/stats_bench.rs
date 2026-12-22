//! Phase 4 Stats render/run-generation benchmark (P4-20b, `B`).
//!
//! Run offline in release mode:
//!
//! `cargo run --release -p glue-stats --example stats_bench`
//!
//! Builds a deterministic synthetic dataset in memory + a temporary SQLite
//! attendance DB, then exercises the P4-16b recipe executor + P4-16a
//! immutable run store for static PNG charts, a GIF animation (plus raw frame
//! CSV), attendance/country charts and contribution charts. No network,
//! subprocess, system clock or real/private data is used; the temporary
//! directory is removed on exit. RSS values are read from `/proc/self/status`
//! (`VmRSS`/`VmHWM`) and `peak_rss_mib` is the process high-water mark.

use std::error::Error;
use std::fs;
use std::path::Path;
use std::time::Instant;

use chrono::{DateTime, Utc};
use glue_stats::recipes::{
    AnimationScaleOption, AnimationVariant, BasisOption, ContributionChartRecipe,
    CountryContributionsParams, CountryPieParams, CountryTimelineParams, GrainOption,
    OutcomeChartParams, PlotVariant, PresenceOption, Recipe, RecipeExecutionContext, RecipeInputs,
    Sa3AnimateParams, Sa3PlotParams,
};
use glue_stats::runs::{RunStatus, RunStore};
use glue_stats::sa3::{AnimationMode, AnimationSort, MeetingEntry, TdocWorkbook, REQUIRED_COLUMNS};
use glue_stats::schema::ensure_stats_schema;
use rusqlite::{params, Connection};
use tempfile::tempdir;

const SA3_MEETINGS: usize = 12;
const SA3_ROWS_PER_MEETING: usize = 36;
const ATTENDANCE_MEETINGS: i64 = 24;
const ATTENDANCE_PERSONS: i64 = 120;
const ATTENDANCE_ORGS: i64 = 60;
const ATTENDANCE_ROWS: i64 = 1200;
const IDLE_TARGET_MIB: f64 = 50.0;
const HEAVY_TARGET_MIB: f64 = 300.0;

fn main() -> Result<(), Box<dyn Error>> {
    let dir = tempdir()?;
    let workspace = dir.path().join("workspace");
    let store = RunStore::open(
        dir.path().join("artifacts"),
        dir.path().join("operations.db"),
    )?;

    let (entries, workbooks) = synthetic_sa3()?;
    let conn = build_attendance_db(&dir.path().join("attendance.sqlite"))?;
    let sa3_docs: usize = workbooks.iter().map(|workbook| workbook.rows().len()).sum();

    println!(
        "dataset=synthetic_stats_bench sa3_meetings={} sa3_docs={} attendance_meetings={} persons={} orgs={} attendance_rows={}",
        entries.len(),
        sa3_docs,
        ATTENDANCE_MEETINGS,
        ATTENDANCE_PERSONS,
        ATTENDANCE_ORGS,
        ATTENDANCE_ROWS
    );
    let (baseline_rss, baseline_peak) = rss_mib()?;
    println!(
        "operation=baseline elapsed_ms=0.00 peak_rss_mib={baseline_peak:.2} rss_current_mib={baseline_rss:.2} idle_target_mib={IDLE_TARGET_MIB:.0}"
    );

    let created_at = parse_ts("2026-01-01T00:00:00Z")?;
    let sa3_inputs = RecipeInputs::new().with_sa3(&entries, &workbooks);
    let db_inputs = RecipeInputs::new().with_db(&conn);

    let sa3_plot = Recipe::Sa3Plot(Sa3PlotParams {
        variant: PlotVariant::Both,
        only: None,
        skip: None,
        dpi: 72,
        figsize: Some((6.0, 4.0)),
        source: "bsi".to_owned(),
        no_data: false,
    });
    measure_recipe(
        "sa3_plot_static_png_all_clean_unclean",
        &store,
        &sa3_plot,
        &sa3_inputs,
        &workspace,
        created_at,
    )?;

    let sa3_animate = Recipe::Sa3Animate(Sa3AnimateParams {
        graph: "meetings".to_owned(),
        variant: AnimationVariant::Clean,
        source: "bsi".to_owned(),
        from: None,
        to: None,
        last: None,
        step: 1,
        mode: AnimationMode::Cumulative,
        top: 10,
        min_value: None,
        sort: AnimationSort::Final,
        scale: AnimationScaleOption::Fixed,
        frame_duration: 0.5,
        fps: None,
        hold_last: 1.0,
        hold_first: 0.25,
        dpi: 72,
        figsize: Some((6.0, 3.5)),
        no_loop: false,
        no_labels: false,
        title: None,
        save_data: true,
        no_data: false,
        dry_run: false,
    });
    measure_recipe(
        "sa3_animate_gif_and_frames_csv",
        &store,
        &sa3_animate,
        &sa3_inputs,
        &workspace,
        created_at,
    )?;

    let country_pie = Recipe::CountryPie(CountryPieParams {
        version: 1,
        basis: BasisOption::Owner,
        presence: PresenceOption::ConfirmedF2f,
        weighted: false,
        period: None,
        top: 8,
        dpi: 72,
        figsize: (4.0, 3.0),
    });
    measure_recipe(
        "attendance_country_pie_png",
        &store,
        &country_pie,
        &db_inputs,
        &workspace,
        created_at,
    )?;

    let country_timeline = Recipe::CountryTimeline(CountryTimelineParams {
        version: 1,
        basis: BasisOption::Owner,
        presence: PresenceOption::Confirmed,
        weighted: false,
        grain: GrainOption::Quarter,
        top: 6,
        smooth: 2,
        min_attendees: 0.0,
        period: None,
        dpi: 72,
        figsize: (6.0, 3.0),
    });
    measure_recipe(
        "attendance_country_timeline_png",
        &store,
        &country_timeline,
        &db_inputs,
        &workspace,
        created_at,
    )?;

    let country_contributions = Recipe::ContributionChart(
        ContributionChartRecipe::CountryContributions(CountryContributionsParams {
            top: 10,
            dpi: 72,
            figsize: (6.0, 3.0),
        }),
    );
    measure_recipe(
        "contributions_country_contributions_png",
        &store,
        &country_contributions,
        &sa3_inputs,
        &workspace,
        created_at,
    )?;

    let company_outcomes = Recipe::ContributionChart(ContributionChartRecipe::CompanyOutcomes(
        OutcomeChartParams {
            top: 10,
            dpi: 72,
            figsize: (6.0, 3.0),
        },
    ));
    measure_recipe(
        "contributions_company_outcomes_png",
        &store,
        &company_outcomes,
        &sa3_inputs,
        &workspace,
        created_at,
    )?;

    let (final_rss, final_peak) = rss_mib()?;
    let idle_ok = baseline_peak <= IDLE_TARGET_MIB;
    let heavy_ok = final_peak <= HEAVY_TARGET_MIB;
    println!(
        "rss_target_idle_mib={IDLE_TARGET_MIB:.0} rss_target_heavy_mib={HEAVY_TARGET_MIB:.0} baseline_peak_rss_mib={baseline_peak:.2} final_rss_mib={final_rss:.2} final_peak_rss_mib={final_peak:.2} idle_within_target={idle_ok} heavy_within_target={heavy_ok} runs={} benchmark_ok=true",
        store.count_runs()?
    );
    if !idle_ok {
        eprintln!(
            "warning: baseline peak RSS {baseline_peak:.2} MiB exceeds the {IDLE_TARGET_MIB:.0} MiB Stats idle target"
        );
    }
    if !heavy_ok {
        eprintln!(
            "warning: final peak RSS {final_peak:.2} MiB exceeds the {HEAVY_TARGET_MIB:.0} MiB heavy-operation target"
        );
    }
    Ok(())
}

fn parse_ts(raw: &str) -> Result<DateTime<Utc>, Box<dyn Error>> {
    Ok(DateTime::parse_from_rfc3339(raw)
        .map_err(|error| format!("invalid timestamp {raw}: {error}"))?
        .with_timezone(&Utc))
}

fn measure_recipe(
    operation: &str,
    store: &RunStore,
    recipe: &Recipe,
    inputs: &RecipeInputs<'_>,
    workspace: &Path,
    created_at: DateTime<Utc>,
) -> Result<(), Box<dyn Error>> {
    let started = Instant::now();
    let outcome = glue_stats::recipes::execute_recipe(
        recipe,
        inputs,
        store,
        &RecipeExecutionContext::new(created_at).with_temp_root(workspace),
    )?;
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    if outcome.reused {
        return Err(format!("operation {operation} unexpectedly reused an existing run").into());
    }
    if outcome.run.status != RunStatus::Succeeded {
        return Err(format!(
            "operation {operation} finished with status {}: {:?}",
            outcome.run.status, outcome.run.error
        )
        .into());
    }
    if outcome.artifacts.is_empty() {
        return Err(format!("operation {operation} produced no artifacts").into());
    }
    let (rss, peak) = rss_mib()?;
    println!(
        "operation={operation} elapsed_ms={elapsed_ms:.2} peak_rss_mib={peak:.2} rss_current_mib={rss:.2} artifacts={} run_id={}",
        outcome.artifacts.len(),
        outcome.run_id()
    );
    Ok(())
}

fn synthetic_sa3() -> Result<(Vec<MeetingEntry>, Vec<TdocWorkbook>), Box<dyn Error>> {
    let sources = [
        "BSI (DE), Nokia",
        "BSI (DE), Vivo",
        "Huawei",
        "PML",
        "CMCC",
        "ST Engineering iDirect",
        "NDRE",
        "Vaan Megam",
        "ISSDU",
        "Novamint",
        "Montsecure GmbH",
        "BSI (DE), Nokia Shanghai Bell",
    ];
    let specs = ["33.501", "33.226", "33.117", "33.128"];
    let types = ["CR", "pCR", "draftCR"];
    let statuses = ["approved", "agreed", "merged", "revised"];
    let wis = [
        "SCAS_5G",
        "FS_SEC",
        "SCAS_5G_Maint",
        "SCAS_5G, FS_SEC",
        "SCAS_WI",
    ];
    let contacts = [
        "Joerg Andreas",
        "Ben Lorenz",
        "Michael Doubrava",
        "Andreas Pashalidis",
        "Lisanne Gebhardt",
        "Synthetic Contact",
    ];

    let mut entries = Vec::with_capacity(SA3_MEETINGS);
    let mut workbooks = Vec::with_capacity(SA3_MEETINGS);
    for meeting_index in 0..SA3_MEETINGS {
        let number = 900 + meeting_index;
        let file = format!("TDoc_List_Meeting_SA3#{number}.xlsx");
        let label = format!("SA3#{number}-Synthetic{}", meeting_index + 1);
        let date = Some(format!("2024-{:02}-15", (meeting_index % 12) + 1));
        entries.push(MeetingEntry::new(file, label, date));

        let mut rows: Vec<Vec<String>> = Vec::with_capacity(SA3_ROWS_PER_MEETING);
        for row_index in 0..SA3_ROWS_PER_MEETING {
            let index = meeting_index * SA3_ROWS_PER_MEETING + row_index;
            let source = if row_index % 5 == 0 {
                "BSI (DE), Nokia"
            } else if row_index % 7 == 0 {
                "BSI (DE), Vivo"
            } else {
                sources[index % sources.len()]
            };
            rows.push(vec![
                source.to_owned(),
                specs[index % specs.len()].to_owned(),
                types[index % types.len()].to_owned(),
                statuses[index % statuses.len()].to_owned(),
                wis[index % wis.len()].to_owned(),
                format!("Synthetic agenda item {}", row_index % 9),
                contacts[index % contacts.len()].to_owned(),
                format!("Synthetic TDoc {index}"),
            ]);
        }
        let row_refs: Vec<Vec<&str>> = rows
            .iter()
            .map(|row| row.iter().map(String::as_str).collect())
            .collect();
        let workbook = TdocWorkbook::from_rows(
            REQUIRED_COLUMNS.iter().copied(),
            row_refs.iter().map(|row| row.iter().copied()),
        )?;
        workbooks.push(workbook);
    }
    Ok((entries, workbooks))
}

fn build_attendance_db(path: &Path) -> Result<Connection, Box<dyn Error>> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut conn = Connection::open(path)?;
    ensure_stats_schema(&mut conn)?;
    let countries = [
        "Sweden",
        "Germany",
        "France",
        "China",
        "United States",
        "Japan",
        "India",
        "United Kingdom",
    ];
    for meeting_id in 1..=ATTENDANCE_MEETINGS {
        let year = 2023 + (meeting_id % 3);
        let month = ((meeting_id - 1) % 12) + 1;
        let date = format!("{year:04}-{month:02}-15");
        let group = if meeting_id % 4 == 0 {
            "RAN2"
        } else if meeting_id % 5 == 0 {
            "CT4"
        } else {
            "SA3"
        };
        let weight = if meeting_id % 3 == 0 { 0.5 } else { 1.0 };
        conn.execute(
            "INSERT INTO meeting(meeting_id, group_code, start_date, cancelled, weight) \
             VALUES (?1, ?2, ?3, 0, ?4)",
            params![meeting_id, group, date, weight],
        )?;
    }
    for person_id in 1..=ATTENDANCE_PERSONS {
        conn.execute(
            "INSERT INTO person(person_id, display) VALUES (?1, ?2)",
            params![person_id, format!("Synthetic Person {person_id:03}")],
        )?;
    }
    for org_id in 1..=ATTENDANCE_ORGS {
        let country = countries[(org_id as usize - 1) % countries.len()];
        conn.execute(
            "INSERT INTO org(org_id, canonical_name) VALUES (?1, ?2)",
            params![org_id, format!("Synthetic Org {org_id:02}")],
        )?;
        conn.execute(
            "INSERT INTO org_ownership(org_id, version, registration_country, owner_country, \
             method, confidence, decided_at, decided_by) \
             VALUES (?1, 1, ?2, ?2, 'test', 1.0, '2026-01-01T00:00:00Z', 'test')",
            params![org_id, country],
        )?;
    }
    for participant_id in 1..=ATTENDANCE_ROWS {
        let person_id = ((participant_id - 1) % ATTENDANCE_PERSONS) + 1;
        let meeting_id = ((participant_id - 1) % ATTENDANCE_MEETINGS) + 1;
        let org_id = ((participant_id * 7) % ATTENDANCE_ORGS) + 1;
        let role = match participant_id % 11 {
            0 => "chair",
            1 => "vice_chair",
            2 => "subgroup_chair",
            _ => "delegate",
        };
        let presence_type = if participant_id % 13 == 0 { 1 } else { 2 };
        let confirmed = if participant_id % 17 == 0 { 0 } else { 1 };
        let country = countries[(org_id as usize - 1) % countries.len()];
        conn.execute(
            "INSERT INTO attendance(participant_id, person_id, meeting_id, hiring_org_id, \
             role_class, presence_type, presence_confirmed, registration_country, \
             legacy_owner_country, resolution_version) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8, 1)",
            params![
                participant_id,
                person_id,
                meeting_id,
                org_id,
                role,
                presence_type,
                confirmed,
                country
            ],
        )?;
    }
    Ok(conn)
}

fn rss_mib() -> Result<(f64, f64), Box<dyn Error>> {
    let status = fs::read_to_string("/proc/self/status")?;
    let mut current = None;
    let mut peak = None;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            current = parse_kib(rest);
        } else if let Some(rest) = line.strip_prefix("VmHWM:") {
            peak = parse_kib(rest);
        }
    }
    let current = current.ok_or("VmRSS unavailable from /proc/self/status")?;
    let peak = peak.ok_or("VmHWM unavailable from /proc/self/status")?;
    Ok((current / 1024.0, peak / 1024.0))
}

fn parse_kib(rest: &str) -> Option<f64> {
    let value = rest.split_whitespace().next()?.parse::<f64>().ok()?;
    Some(value)
}
