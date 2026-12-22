//! Phase 5 SA3 release benchmark (`S5-17`, `B`).
//!
//! Run offline in release mode:
//!
//! `cargo run --release -p glue-sa3 --example sa3_bench`
//!
//! Generates a deterministic synthetic SA3 meeting-index workbook in memory
//! (10,000 TDoc rows) and a temporary workspace, then measures index workbook
//! loading with Spec repair + filter-option extraction, complex filter
//! evaluation, contribution table build + Markdown render, cached-index status
//! scan, and MCP `search`/`table` tool calls over the larger cached index. No
//! network, subprocess or real/private data is used; the temporary directory
//! is removed on exit. RSS values come from `/proc/self/status`
//! (`VmRSS`/`VmHWM`); `peak_rss_mib` is the monotonic process high-water mark.

use std::collections::HashMap;
use std::error::Error;
use std::fs;
use std::io::{Cursor, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use chrono::{DateTime, FixedOffset, TimeZone, Utc};
use glue_3gpp::transport::{
    sha256_hex_bytes, DownloadOptions, DownloadOutcome, DownloadStatus, RemoteEntry,
    RemoteMetadata, RemoteTransport, TransportError,
};
use glue_sa3::config::Sa3Settings;
use glue_sa3::filter::{evaluate_legacy_filter, filter_options_from_workbook, parse_legacy_filter};
use glue_sa3::index::MeetingIndex;
use glue_sa3::mcp::{McpServer, Sa3ToolBackend};
use glue_sa3::operations::SearchRequest;
use glue_sa3::paths::Sa3Paths;
use glue_sa3::runtime::Sa3Runtime;
use glue_sa3::status::collect_status;
use glue_sa3::table::{build_contribution_table_from_index, TableOptions, TableSelection};
use glue_sa3::workbook::Sa3IndexWorkbook;
use serde_json::json;
use tempfile::tempdir;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime as ZipDateTime, ZipWriter};

const BASE_PATH: &str = "/tsg_sa/WG3_Security";
const MEETING: &str = "TSGS3_903_Synthetic";
const INDEX_ROWS: usize = 10_000;
const CACHED_INDEXES: usize = 12;
const FILTER_ITERATIONS: usize = 50;
const IDLE_TARGET_MIB: f64 = 50.0;
const HEAVY_TARGET_MIB: f64 = 300.0;

const HEADERS: [&str; 11] = [
    "TDoc",
    "Agenda item",
    "Spec",
    "Title",
    "Source",
    "Type",
    "Agenda item description",
    "Release",
    "Current Version",
    "Related WIs",
    "TDoc Status",
];

fn main() -> Result<(), Box<dyn Error>> {
    let dir = tempdir()?;
    let state_dir = dir.path().join("state");
    let settings = Sa3Settings {
        paths: Sa3Paths {
            state_dir: state_dir.clone(),
            workbooks_dir: state_dir.join("workbooks"),
            downloads_dir: state_dir.join("downloads"),
            control_db_path: state_dir.join("operations.db"),
            lock_dir: state_dir.join("locks"),
        },
        ftp_server: "ftp.example.test".to_owned(),
        ftp_port: 21,
        base_path: BASE_PATH.to_owned(),
        sync_path: "/Meetings_3GPP_SYNC/SA3".to_owned(),
        my_company: "Firma Alpha".to_owned(),
        timeout_secs: 30,
    };

    println!(
        "dataset=synthetic_sa3_bench meetings=1 index_rows={INDEX_ROWS} cached_indexes={CACHED_INDEXES} my_company=Firma Alpha"
    );
    let (baseline_rss, baseline_peak) = rss_mib()?;
    println!(
        "operation=baseline elapsed_ms=0.00 peak_rss_mib={baseline_peak:.2} rss_current_mib={baseline_rss:.2} idle_target_mib={IDLE_TARGET_MIB:.0}"
    );

    let workbook_started = Instant::now();
    let workbook_bytes = build_synthetic_workbook()?;
    let workbook_path = dir.path().join("meeting_index_TSGS3_903_Synthetic.xlsx");
    fs::write(&workbook_path, &workbook_bytes)?;
    eprintln!(
        "setup_workbook elapsed_ms={:.2} bytes={}",
        workbook_started.elapsed().as_secs_f64() * 1000.0,
        workbook_bytes.len()
    );

    // 1. Index workbook load + Spec repair + filter options.
    let started = Instant::now();
    let workbook = Sa3IndexWorkbook::load_path(&workbook_path)?;
    let options = filter_options_from_workbook(&workbook);
    let load_elapsed = started.elapsed().as_secs_f64() * 1000.0;
    let rows = &workbook.rows;
    let (rss, peak) = rss_mib()?;
    println!(
        "operation=workbook_load_spec_repair_filter_options elapsed_ms={load_elapsed:.2} peak_rss_mib={peak:.2} rss_current_mib={rss:.2} rows={} headers={} filter_option_values={}",
        rows.len(),
        workbook.headers.len(),
        options.agenda.len()
            + options.agenda_desc.len()
            + options.source.len()
            + options.doc_type.len()
            + options.release.len()
            + options.spec.len()
            + options.status.len()
            + options.wi.len()
    );

    // 2. Complex legacy filter evaluation (left-to-right boolean, regex, negation).
    let filter_text = r#"title=security & source="Firma Alpha" | type=CR & ~status=withdrawn"#;
    let plan = parse_legacy_filter(filter_text);
    let started = Instant::now();
    let mut matched = 0usize;
    let mut path = None;
    for _ in 0..FILTER_ITERATIONS {
        let result = evaluate_legacy_filter(rows, filter_text);
        matched = result.indices.len();
        path = Some(result.path);
    }
    let filter_elapsed = started.elapsed().as_secs_f64() * 1000.0;
    // Assert the parsed plan and the evaluate_legacy_filter wrapper agree on
    // the same rows (sanity check, untimed).
    let direct = glue_sa3::filter::evaluate_filter_plan(rows, &plan);
    assert_eq!(direct.indices.len(), matched);
    let (rss, peak) = rss_mib()?;
    println!(
        "operation=filter_eval_complex_boolean elapsed_ms={filter_elapsed:.2} per_iteration_ms={:.4} iterations={FILTER_ITERATIONS} peak_rss_mib={peak:.2} rss_current_mib={rss:.2} rows={} matched={matched} path={:?}",
        filter_elapsed / FILTER_ITERATIONS as f64,
        rows.len(),
        path
    );

    // 3. Contribution table build + Markdown render over filtered rows.
    let filtered_rows = glue_sa3::filter::apply_legacy_filter(rows, "title=security");
    let filtered_index = MeetingIndex {
        meeting: Some(MEETING.to_owned()),
        name: None,
        filename: Some("meeting_index_TSGS3_903_Synthetic.xlsx".to_owned()),
        headers: workbook.headers.clone(),
        rows: filtered_rows,
    };
    let generated_at = FixedOffset::east_opt(0)
        .expect("utc offset")
        .with_ymd_and_hms(2026, 12, 22, 12, 0, 0)
        .single()
        .expect("fixed timestamp");
    let table_options = TableOptions {
        my_company: "Firma Alpha".to_owned(),
        selection: TableSelection::All,
        meeting: Some(MEETING.to_owned()),
        filter_params: Some("title=security".to_owned()),
        ..TableOptions::default()
    };
    let started = Instant::now();
    let table = build_contribution_table_from_index(&filtered_index, &table_options, generated_at)?;
    let markdown = table.render_markdown();
    let table_elapsed = started.elapsed().as_secs_f64() * 1000.0;
    let (rss, peak) = rss_mib()?;
    println!(
        "operation=table_build_markdown elapsed_ms={table_elapsed:.2} peak_rss_mib={peak:.2} rss_current_mib={rss:.2} rows={} markdown_bytes={}",
        table.total_contributions,
        markdown.len()
    );

    // 4. Runtime + cached large index for MCP search/table and status scan.
    let fake = Arc::new(FakeTransport::new(workbook_bytes.clone()));
    let runtime = Sa3Runtime::from_settings_with_transport(settings.clone(), fake)?;
    runtime.list_meetings(false, 0)?;
    runtime.load_index(MEETING, parse_ts("2026-01-01T00:00:00Z")?)?;
    let small = build_small_workbook()?;
    for index in 0..(CACHED_INDEXES - 1) {
        let meeting = format!("TSGS3_{:03}_Synthetic", 950 + index);
        fs::write(
            settings
                .paths
                .workbooks_dir
                .join(format!("meeting_index_{meeting}.xlsx")),
            &small,
        )?;
    }

    let started = Instant::now();
    let status = collect_status(&settings.paths);
    let status_elapsed = started.elapsed().as_secs_f64() * 1000.0;
    let (rss, peak) = rss_mib()?;
    println!(
        "operation=status_scan elapsed_ms={status_elapsed:.2} peak_rss_mib={peak:.2} rss_current_mib={rss:.2} indexes={}",
        status.data.counts.indexes
    );

    // Direct runtime read models on the large cached index (sanity/reference).
    let started = Instant::now();
    let search_outcome = runtime.search_tdocs(&SearchRequest {
        query: "security".to_owned(),
        meeting: None,
        limit: Some(20),
    })?;
    let search_elapsed = started.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(search_outcome.results.len(), 20);
    let (rss, peak) = rss_mib()?;
    println!(
        "operation=runtime_search_cached_index elapsed_ms={search_elapsed:.2} peak_rss_mib={peak:.2} rss_current_mib={rss:.2} total_matches={} results={}",
        search_outcome.total_matches,
        search_outcome.results.len()
    );

    let server = McpServer::new(Sa3ToolBackend::new(runtime));
    let started = Instant::now();
    let search_response = server
        .handle_message(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "search", "arguments": { "query": "security", "limit": 20 } }
        }))
        .ok_or("MCP search returned no response")?;
    let mcp_search_elapsed = started.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(search_response["result"]["isError"], false);
    let (rss, peak) = rss_mib()?;
    println!(
        "operation=mcp_search_cached_index elapsed_ms={mcp_search_elapsed:.2} peak_rss_mib={peak:.2} rss_current_mib={rss:.2} results={}",
        search_response["result"]["structuredContent"]["results"]
            .as_array()
            .map_or(0, Vec::len)
    );

    let started = Instant::now();
    let table_response = server
        .handle_message(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "table",
                "arguments": {
                    "meeting_number": 903,
                    "filter": "title=security & type=CR"
                }
            }
        }))
        .ok_or("MCP table returned no response")?;
    let mcp_table_elapsed = started.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(table_response["result"]["isError"], false);
    let table_text_len = table_response["result"]["structuredContent"]["table"]
        .as_str()
        .map_or(0, str::len);
    let (rss, peak) = rss_mib()?;
    println!(
        "operation=mcp_table_filtered_markdown elapsed_ms={mcp_table_elapsed:.2} peak_rss_mib={peak:.2} rss_current_mib={rss:.2} table_bytes={table_text_len}"
    );

    let (final_rss, final_peak) = rss_mib()?;
    let idle_ok = baseline_peak <= IDLE_TARGET_MIB;
    let heavy_ok = final_peak <= HEAVY_TARGET_MIB;
    println!(
        "rss_target_idle_mib={IDLE_TARGET_MIB:.0} rss_target_heavy_mib={HEAVY_TARGET_MIB:.0} baseline_peak_rss_mib={baseline_peak:.2} final_rss_mib={final_rss:.2} final_peak_rss_mib={final_peak:.2} idle_within_target={idle_ok} heavy_within_target={heavy_ok} benchmark_ok=true"
    );
    if !idle_ok {
        eprintln!(
            "warning: baseline peak RSS {baseline_peak:.2} MiB exceeds the {IDLE_TARGET_MIB:.0} MiB SA3 idle target"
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

#[derive(Debug, Clone)]
enum BenchCell {
    Text(String),
    Number(&'static str),
    Blank,
}

fn text(value: impl Into<String>) -> BenchCell {
    BenchCell::Text(value.into())
}

fn build_synthetic_workbook() -> Result<Vec<u8>, Box<dyn Error>> {
    let mut rows: Vec<Vec<BenchCell>> = Vec::with_capacity(INDEX_ROWS);
    let sources = [
        "Firma Alpha",
        "Beta Systems",
        "Gamma Labs",
        "Delta Telecom",
        "Omega Research",
    ];
    let types = ["CR", "LS", "discussion", "report"];
    let descriptions = [
        "Security Assurance",
        "Post Quantum",
        "Machine Learning",
        "Cloud Security",
    ];
    let releases = ["Rel-17", "Rel-18", "Rel-19", "Rel-20"];
    let wis = ["WI-QUANTUM", "WI-CLOUD", "WI-ML", "WI-ML, WI-CLOUD"];
    let statuses = ["Agreed", "Revised", "Noted", "withdrawn"];
    for index in 0..INDEX_ROWS {
        let tdoc = format!("S3-27{index:05}");
        let agenda = format!("{}.{}", (index % 9) + 1, (index % 5) + 1);
        let (title, spec) = match index % 10 {
            0 => (
                format!("Synthetic security analysis {index} 33.501"),
                BenchCell::Number("33.501"),
            ),
            1 => (
                format!("Synthetic security baseline TS 33.328 note {index}"),
                BenchCell::Blank,
            ),
            _ => {
                let specs = ["33.501", "33.128", "33.328", "24.501"];
                let spec = specs[index % specs.len()];
                let keyword = if index % 2 == 0 {
                    "security"
                } else {
                    "performance"
                };
                (
                    format!("Synthetic {keyword} TDoc {index}"),
                    BenchCell::Text(spec.to_owned()),
                )
            }
        };
        let source = if index % 7 == 0 {
            "Firma Alpha, Beta Systems".to_owned()
        } else {
            sources[index % sources.len()].to_owned()
        };
        rows.push(vec![
            text(tdoc),
            text(agenda),
            spec,
            text(title),
            text(source),
            text(types[index % types.len()]),
            text(descriptions[index % descriptions.len()]),
            text(releases[index % releases.len()]),
            text(if index % 3 == 0 { "2" } else { "1" }),
            text(wis[index % wis.len()]),
            text(statuses[index % statuses.len()]),
        ]);
    }
    build_xlsx(&HEADERS, &rows)
}

fn build_small_workbook() -> Result<Vec<u8>, Box<dyn Error>> {
    let row = vec![
        text("S3-27000001"),
        text("1.1"),
        text("33.501"),
        text("Synthetic cached workbook"),
        text("Firma Alpha"),
        text("CR"),
        text("Security Assurance"),
        text("Rel-18"),
        text("1"),
        text("WI-QUANTUM"),
        text("Agreed"),
    ];
    build_xlsx(&HEADERS, &[row])
}

fn xml_escape(input: &str) -> String {
    let mut escaped = String::with_capacity(input.len());
    for character in input.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            other => escaped.push(other),
        }
    }
    escaped
}

fn column_name(index: usize) -> String {
    let mut name = String::new();
    let mut number = index + 1;
    while number > 0 {
        let remainder = (number - 1) % 26;
        name.insert(0, (b'A' + remainder as u8) as char);
        number = (number - 1) / 26;
    }
    name
}

fn row_xml(row_number: usize, cells: &[BenchCell]) -> String {
    let mut row = format!(r#"<row r="{row_number}">"#);
    for (column, cell) in cells.iter().enumerate() {
        let reference = format!("{}{}", column_name(column), row_number);
        match cell {
            BenchCell::Number(value) => {
                row.push_str(&format!(r#"<c r="{reference}"><v>{value}</v></c>"#));
            }
            BenchCell::Text(value) => row.push_str(&format!(
                r#"<c r="{reference}" t="inlineStr"><is><t xml:space="preserve">{}</t></is></c>"#,
                xml_escape(value)
            )),
            BenchCell::Blank => {}
        }
    }
    row.push_str("</row>");
    row
}

fn build_xlsx(
    headers: &[&'static str],
    rows: &[Vec<BenchCell>],
) -> Result<Vec<u8>, Box<dyn Error>> {
    let content_types = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/>
  <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
</Types>
"#;
    let package_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>
"#;
    let workbook = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets>
    <sheet name="TDoc_List" sheetId="1" r:id="rId1"/>
  </sheets>
</workbook>
"#;
    let workbook_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
</Relationships>
"#;
    let styles = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <fonts count="1"><font><sz val="11"/><name val="Calibri"/></font></fonts>
  <fills count="1"><fill><patternFill patternType="none"/></fill></fills>
  <borders count="1"><border><left/><right/><top/><bottom/><diagonal/></border></borders>
  <cellXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/></cellXfs>
</styleSheet>
"#;
    let header_cells: Vec<BenchCell> = headers.iter().map(|header| text(*header)).collect();
    let mut sheet_data = row_xml(1, &header_cells);
    for (index, row) in rows.iter().enumerate() {
        sheet_data.push_str(&row_xml(index + 2, row));
    }
    let sheet = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>{sheet_data}</sheetData>
</worksheet>
"#
    );
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, data) in [
        ("[Content_Types].xml", content_types.as_bytes()),
        ("_rels/.rels", package_rels.as_bytes()),
        ("xl/workbook.xml", workbook.as_bytes()),
        ("xl/_rels/workbook.xml.rels", workbook_rels.as_bytes()),
        ("xl/styles.xml", styles.as_bytes()),
        ("xl/worksheets/sheet1.xml", sheet.as_bytes()),
    ] {
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Stored)
            .last_modified_time(ZipDateTime::default());
        writer.start_file(name, options)?;
        writer.write_all(data)?;
    }
    Ok(writer.finish()?.into_inner())
}

struct FakeTransport {
    remote_path: String,
    bytes: Vec<u8>,
    directories: Mutex<HashMap<String, Vec<RemoteEntry>>>,
}

impl FakeTransport {
    fn new(bytes: Vec<u8>) -> Self {
        let docs_path = format!("{BASE_PATH}/{MEETING}/Docs");
        let remote_path = format!("{docs_path}/TDoc_List_903.xlsx");
        let mut directories = HashMap::new();
        directories.insert(
            BASE_PATH.to_owned(),
            vec![RemoteEntry {
                name: MEETING.to_owned(),
                size: None,
                modified: None,
                is_dir: true,
            }],
        );
        directories.insert(
            docs_path,
            vec![RemoteEntry {
                name: "TDoc_List_903.xlsx".to_owned(),
                size: None,
                modified: None,
                is_dir: false,
            }],
        );
        Self {
            remote_path,
            bytes,
            directories: Mutex::new(directories),
        }
    }
}

impl RemoteTransport for FakeTransport {
    fn list_dir(&self, remote_dir: &str) -> Result<Vec<RemoteEntry>, TransportError> {
        if let Some(entries) = self
            .directories
            .lock()
            .expect("directories lock")
            .get(remote_dir)
        {
            return Ok(entries.clone());
        }
        Err(TransportError::PermanentStatus {
            protocol: "ftp",
            status: Some(550),
            message: format!("synthetic missing directory {remote_dir}"),
        })
    }

    fn metadata(&self, remote_path: &str) -> Result<RemoteMetadata, TransportError> {
        if remote_path == self.remote_path {
            Ok(RemoteMetadata {
                size: Some(self.bytes.len() as u64),
                modified: Some(
                    DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
                        .expect("timestamp")
                        .with_timezone(&Utc),
                ),
            })
        } else {
            Ok(RemoteMetadata {
                size: None,
                modified: None,
            })
        }
    }

    fn download(
        &self,
        remote_path: &str,
        dest: &Path,
        _options: &DownloadOptions,
    ) -> Result<DownloadOutcome, TransportError> {
        if remote_path != self.remote_path {
            return Err(TransportError::PermanentStatus {
                protocol: "ftp",
                status: Some(550),
                message: format!("synthetic missing file {remote_path}"),
            });
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|source| TransportError::Io {
                context: format!("creating {}", parent.display()),
                source,
            })?;
        }
        fs::write(dest, &self.bytes).map_err(|source| TransportError::Io {
            context: format!("writing {}", dest.display()),
            source,
        })?;
        Ok(DownloadOutcome {
            path: dest.to_path_buf(),
            status: DownloadStatus::Downloaded,
            size: self.bytes.len() as u64,
            sha256: sha256_hex_bytes(&self.bytes),
        })
    }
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
