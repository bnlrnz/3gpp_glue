//! S5-15 offline process-level tests for the real SA3 MCP tools in `glue mcp`.
//!
//! A synthetic workbook is written through the public `IndexCache` manual
//! upload API into a temporary SA3 state directory (plus a local download
//! artifact), then the real binary serves stdio and loopback HTTP JSON-RPC
//! requests over the cached index. The test config points the FTP transport at
//! a closed loopback port and the read-only tools never contact it. No test
//! uses an external network.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use glue_core::config::Config;
use glue_sa3::runtime::Sa3Runtime;
use serde_json::{json, Value};
use tempfile::tempdir;

const MEETING: &str = "TSGS3_125_Dallas";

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

fn glue() -> &'static str {
    env!("CARGO_BIN_EXE_glue")
}

// ---------------------------------------------------------------------------
// Synthetic XLSX builder (stored ZIP, std-only)
// ---------------------------------------------------------------------------

fn xml_escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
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

fn row_xml(row_number: usize, cells: &[&str]) -> String {
    let mut row = format!(r#"<row r="{row_number}">"#);
    for (column, value) in cells.iter().enumerate() {
        let reference = format!("{}{}", column_name(column), row_number);
        row.push_str(&format!(
            r#"<c r="{reference}" t="inlineStr"><is><t xml:space="preserve">{}</t></is></c>"#,
            xml_escape(value)
        ));
    }
    row.push_str("</row>");
    row
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFF_u32;
    for byte in data {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn push_u16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn push_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn build_stored_zip(entries: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data) in entries {
        let name_bytes = name.as_bytes();
        let crc = crc32(data);
        let size = u32::try_from(data.len()).expect("fixture entry fits u32");
        let name_len = u16::try_from(name_bytes.len()).expect("fixture name fits u16");
        let offset = u32::try_from(out.len()).expect("fixture offset fits u32");

        // Local file header.
        push_u32(&mut out, 0x0403_4b50);
        push_u16(&mut out, 20);
        push_u16(&mut out, 0);
        push_u16(&mut out, 0);
        push_u16(&mut out, 0);
        push_u16(&mut out, 0);
        push_u32(&mut out, crc);
        push_u32(&mut out, size);
        push_u32(&mut out, size);
        push_u16(&mut out, name_len);
        push_u16(&mut out, 0);
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);

        // Central directory file header.
        push_u32(&mut central, 0x0201_4b50);
        push_u16(&mut central, 20);
        push_u16(&mut central, 20);
        push_u16(&mut central, 0);
        push_u16(&mut central, 0);
        push_u16(&mut central, 0);
        push_u16(&mut central, 0);
        push_u32(&mut central, crc);
        push_u32(&mut central, size);
        push_u32(&mut central, size);
        push_u16(&mut central, name_len);
        push_u16(&mut central, 0);
        push_u16(&mut central, 0);
        push_u16(&mut central, 0);
        push_u16(&mut central, 0);
        push_u32(&mut central, 0);
        push_u32(&mut central, offset);
        central.extend_from_slice(name_bytes);
    }

    let central_offset = u32::try_from(out.len()).expect("central offset fits u32");
    let central_size = u32::try_from(central.len()).expect("central size fits u32");
    out.extend_from_slice(&central);
    let count = u16::try_from(entries.len()).expect("fixture entry count fits u16");

    // End of central directory record.
    push_u32(&mut out, 0x0605_4b50);
    push_u16(&mut out, 0);
    push_u16(&mut out, 0);
    push_u16(&mut out, count);
    push_u16(&mut out, count);
    push_u32(&mut out, central_size);
    push_u32(&mut out, central_offset);
    push_u16(&mut out, 0);
    out
}

fn workbook_bytes() -> Vec<u8> {
    let rows = [
        [
            "S3-250001",
            "6.1",
            "33.328",
            "SCAS Security",
            "BSI",
            "CR",
            "Security | Assurance",
            "Rel-18",
            "1",
            "WI1",
            "available",
        ],
        [
            "S3-250002",
            "7.2",
            "33.501",
            "Other security title",
            "Nokia, Ericsson",
            "TDoc",
            "Network Slicing",
            "Rel-19",
            "2",
            "WI2",
            "revised",
        ],
        [
            "S3-250003",
            "6.1",
            "33.328",
            "S3-250001 overview",
            "BSI",
            "CR",
            "Security Assurance",
            "Rel-18",
            "1",
            "WI3",
            "available",
        ],
    ];
    let mut sheet_data = row_xml(1, &HEADERS);
    for (index, row) in rows.iter().enumerate() {
        sheet_data.push_str(&row_xml(index + 2, row));
    }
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
    let sheet = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>{sheet_data}</sheetData>
</worksheet>
"#
    );
    build_stored_zip(&[
        (
            "[Content_Types].xml".to_owned(),
            content_types.as_bytes().to_vec(),
        ),
        ("_rels/.rels".to_owned(), package_rels.as_bytes().to_vec()),
        ("xl/workbook.xml".to_owned(), workbook.as_bytes().to_vec()),
        (
            "xl/_rels/workbook.xml.rels".to_owned(),
            workbook_rels.as_bytes().to_vec(),
        ),
        ("xl/styles.xml".to_owned(), styles.as_bytes().to_vec()),
        ("xl/worksheets/sheet1.xml".to_owned(), sheet.into_bytes()),
    ])
}

// ---------------------------------------------------------------------------
// Config and cache setup
// ---------------------------------------------------------------------------

fn write_sa3_config(root: &Path, state_dir: &Path) -> PathBuf {
    let public_socket = root.join("run/public.sock");
    let internal_socket = root.join("run/internal.sock");
    let token = root.join("operator.token");
    fs::write(&token, "test-operator-secret\n").expect("write token");
    let config_path = root.join("sa3.toml");
    fs::write(
        &config_path,
        format!(
            "role = \"sa3\"\nstate_dir = \"{}\"\npublic_listener = \"{}\"\ninternal_listener = \"{}\"\n\n[auth]\noperator_credential = {{ file = \"{}\" }}\nsecure_cookie = false\n\n[sa3]\nftp_server = \"127.0.0.1\"\nftp_port = 1\ntimeout_secs = 1\n",
            state_dir.display(),
            public_socket.display(),
            internal_socket.display(),
            token.display()
        ),
    )
    .expect("write sa3 config");
    config_path
}

fn prepopulate_cache(config_path: &Path) {
    let config = Config::load(config_path).expect("load SA3 config");
    let runtime = Sa3Runtime::from_config(&config).expect("build SA3 runtime");
    let now = DateTime::parse_from_rfc3339("2025-01-03T12:00:00Z")
        .expect("valid timestamp")
        .with_timezone(&Utc);
    runtime
        .index_cache()
        .save_manual_upload(MEETING, workbook_bytes(), Some("TDoc_List.xlsx"), now)
        .expect("save synthetic cached workbook");
    fs::write(runtime.downloads_dir().join("S3-250001.pdf"), b"%PDF-test")
        .expect("write local artifact");
}

// ---------------------------------------------------------------------------
// JSON-RPC helpers
// ---------------------------------------------------------------------------

fn tool_json(result: &Value) -> Value {
    assert_eq!(result["isError"], false, "unexpected tool error: {result}");
    let text = result["content"][0]["text"].as_str().expect("tool text");
    assert!(!text.contains('\n'), "tool text must be compact JSON");
    let value: Value = serde_json::from_str(text)
        .unwrap_or_else(|error| panic!("tool text is not JSON: {error}\n{text:?}"));
    assert_eq!(result["structuredContent"], value);
    value
}

fn assert_tool_names(response: &Value) {
    let names: Vec<&str> = response["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .map(|tool| tool["name"].as_str().expect("tool name"))
        .collect();
    assert_eq!(names, vec!["meetings", "table", "search", "fetch"]);
}

fn assert_search_result(response: &Value, id: &Value) {
    assert_eq!(response["id"], *id);
    assert!(response.get("error").is_none());
    let parsed = tool_json(&response["result"]);
    let results = parsed["results"].as_array().expect("results array");
    assert_eq!(results.len(), 3);
    let ids: Vec<&str> = results
        .iter()
        .map(|result| result["id"].as_str().expect("result id"))
        .collect();
    assert_eq!(ids, vec!["S3-250001", "S3-250002", "S3-250003"]);
    assert_eq!(
        results[0]["url"],
        "https://127.0.0.1/tsg_sa/WG3_Security/TSGS3_125_Dallas/Docs/S3-250001.zip"
    );
}

fn assert_fetch_result(response: &Value, id: &Value) {
    assert_eq!(response["id"], *id);
    assert!(response.get("error").is_none());
    let parsed = tool_json(&response["result"]);
    assert_eq!(parsed["id"], "S3-250001");
    assert_eq!(parsed["title"], "SCAS Security");
    assert_eq!(
        parsed["url"],
        "https://127.0.0.1/tsg_sa/WG3_Security/TSGS3_125_Dallas/Docs/S3-250001.zip"
    );
    assert_eq!(parsed["artifact_available"], true);
    assert_eq!(parsed["artifact_filename"], "S3-250001.pdf");
    assert!(parsed["artifact_path"]
        .as_str()
        .expect("artifact path")
        .ends_with("S3-250001.pdf"));
}

fn assert_table_result(response: &Value, id: &Value) {
    assert_eq!(response["id"], *id);
    assert!(response.get("error").is_none());
    let parsed = tool_json(&response["result"]);
    let markdown = parsed["table"].as_str().expect("table markdown");
    assert!(markdown.starts_with("# Filtered Contributions - TSGS3_125_Dallas\n\n"));
    assert!(markdown.contains("\nFilter: source=BSI\n"));
    assert!(markdown.contains("Total contributions: 2"));
    assert!(markdown.contains(
        "[S3-250001](https://127.0.0.1/tsg_sa/WG3_Security/TSGS3_125_Dallas/Docs/S3-250001.zip)"
    ));
    assert!(markdown.contains("Security \\| Assurance"));
    let generated = markdown
        .lines()
        .find(|line| line.starts_with("Generated on: "))
        .expect("Generated on line");
    assert!(generated.len() > "Generated on: ".len());
}

// ---------------------------------------------------------------------------
// Process helpers
// ---------------------------------------------------------------------------

struct ChildGuard {
    child: Option<Child>,
    pid: u32,
}

impl ChildGuard {
    fn spawn(command: &mut Command) -> Self {
        let child = command.spawn().expect("spawn glue mcp");
        let pid = child.id();
        Self {
            child: Some(child),
            pid,
        }
    }

    fn child_mut(&mut self) -> &mut Child {
        self.child.as_mut().expect("child running")
    }

    fn terminate(mut self) -> std::process::ExitStatus {
        let mut child = self.child.take().expect("child running");
        let kill_status = Command::new("kill")
            .args(["-TERM", &self.pid.to_string()])
            .status()
            .expect("invoke kill -TERM");
        assert!(kill_status.success());
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match child.try_wait().expect("poll child") {
                Some(status) => return status,
                None => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        panic!("glue mcp did not exit after SIGTERM");
                    }
                    thread::sleep(Duration::from_millis(25));
                }
            }
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn free_loopback_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral loopback port");
    listener.local_addr().expect("ephemeral addr").port()
}

fn http_request(
    port: u16,
    method: &str,
    path: &str,
    body: &[u8],
) -> Result<(u16, Vec<u8>), String> {
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .map_err(|error| format!("connect 127.0.0.1:{port}: {error}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|error| format!("set read timeout: {error}"))?;
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .map_err(|error| format!("set write timeout: {error}"))?;
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    stream
        .write_all(head.as_bytes())
        .and_then(|_| stream.write_all(body))
        .and_then(|_| stream.flush())
        .map_err(|error| format!("write {method} {path}: {error}"))?;
    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .map_err(|error| format!("read {method} {path}: {error}"))?;
    let header_end = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| {
            format!(
                "malformed HTTP response: {:?}",
                String::from_utf8_lossy(&raw)
            )
        })?;
    let head_text = String::from_utf8_lossy(&raw[..header_end]);
    let status = head_text
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| format!("malformed HTTP status line in {head_text:?}"))?;
    let content_length = head_text
        .lines()
        .skip(1)
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.trim().eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse::<usize>().ok());
    let body_bytes = &raw[header_end + 4..];
    let body = match content_length {
        Some(length) if body_bytes.len() >= length => body_bytes[..length].to_vec(),
        _ => body_bytes.to_vec(),
    };
    Ok((status, body))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn mcp_stdio_serves_real_tools_over_cached_index_without_network() {
    let dir = tempdir().expect("tempdir");
    let config = write_sa3_config(dir.path(), &dir.path().join("state"));
    prepopulate_cache(&config);

    let mut command = Command::new(glue());
    command
        .args(["mcp", "-c"])
        .arg(&config)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().expect("spawn glue mcp");
    let mut stdin = child.stdin.take().expect("stdin pipe");
    let stdout_pipe = child.stdout.take().expect("stdout pipe");
    let mut stderr_pipe = child.stderr.take().expect("stderr pipe");
    let mut reader = BufReader::new(stdout_pipe);

    let initialize = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "mcp-tools-cli-test", "version": "1" }
        }
    });
    writeln!(stdin, "{initialize}").expect("write initialize");
    stdin.flush().expect("flush initialize");
    let mut first_line = String::new();
    reader
        .read_line(&mut first_line)
        .expect("read initialize response");
    let first: Value = serde_json::from_str(first_line.trim_end()).expect("initialize JSON");
    assert_eq!(first["id"], 1);
    assert_eq!(first["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(first["result"]["serverInfo"]["name"], "SA3 MCP");

    let requests = [
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "search", "arguments": { "query": "security", "meeting": MEETING } }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "fetch", "arguments": { "id": "S3-250001", "meeting": MEETING } }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": { "name": "table", "arguments": { "meeting_number": MEETING, "filter": "source=BSI" } }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": { "name": "no-such-tool", "arguments": {} }
        }),
    ];
    for request in &requests {
        writeln!(stdin, "{request}").expect("write request");
    }
    stdin.flush().expect("flush requests");
    drop(stdin);

    let mut remaining = String::new();
    reader
        .read_to_string(&mut remaining)
        .expect("read remaining stdout");
    let status = child.wait().expect("wait child");
    let mut stderr_text = String::new();
    stderr_pipe
        .read_to_string(&mut stderr_text)
        .expect("read stderr");
    assert!(status.success(), "stdio mcp exited with {status}");
    assert!(
        stderr_text.is_empty(),
        "stdio wrote stderr: {stderr_text:?}"
    );

    let lines: Vec<&str> = remaining.lines().collect();
    assert_eq!(lines.len(), 5, "unexpected stdout lines: {lines:?}");
    let parsed: Vec<Value> = lines
        .iter()
        .map(|line| {
            let value: Value = serde_json::from_str(line).expect("response line JSON");
            assert_eq!(*line, serde_json::to_string(&value).expect("compact line"));
            value
        })
        .collect();

    assert_eq!(parsed[0]["id"], 2);
    assert_tool_names(&parsed[0]);
    assert_search_result(&parsed[1], &json!(3));
    assert_fetch_result(&parsed[2], &json!(4));
    assert_table_result(&parsed[3], &json!(5));
    assert_eq!(parsed[4]["id"], 6);
    assert_eq!(parsed[4]["error"]["code"], -32602);

    let all_stdout = format!("{first_line}{remaining}");
    assert!(!all_stdout.contains("example.org"));
    assert!(!all_stdout.to_lowercase().contains("dummy"));
    assert!(!all_stdout.to_lowercase().contains("placeholder"));
}

#[test]
fn mcp_http_serves_real_tools_over_cached_index_without_network() {
    let dir = tempdir().expect("tempdir");
    let config = write_sa3_config(dir.path(), &dir.path().join("state"));
    prepopulate_cache(&config);

    let port = free_loopback_port();
    let mut command = Command::new(glue());
    command
        .args(["mcp", "-c"])
        .arg(&config)
        .args(["--http", &format!("127.0.0.1:{port}")])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut guard = ChildGuard::spawn(&mut command);
    let mut stdout_pipe = guard.child_mut().stdout.take().expect("stdout pipe");
    let mut stderr_pipe = guard.child_mut().stderr.take().expect("stderr pipe");

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = guard.child_mut().try_wait().expect("poll child") {
            let mut error_text = String::new();
            let _ = stderr_pipe.read_to_string(&mut error_text);
            panic!("glue mcp --http exited early with {status}: {error_text}");
        }
        if let Ok((200, _)) = http_request(port, "GET", "/health", b"") {
            break;
        }
        if Instant::now() >= deadline {
            panic!("glue mcp --http did not become ready on 127.0.0.1:{port}");
        }
        thread::sleep(Duration::from_millis(25));
    }

    let initialize = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "http-tools", "version": "1" } }
    });
    let (status, _) = http_request(port, "POST", "/mcp", initialize.to_string().as_bytes())
        .expect("POST initialize");
    assert_eq!(status, 200);

    let list = json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" });
    let (status, body) =
        http_request(port, "POST", "/mcp", list.to_string().as_bytes()).expect("POST tools/list");
    assert_eq!(status, 200);
    let response: Value = serde_json::from_slice(&body).expect("tools/list JSON");
    assert_tool_names(&response);

    let requests = [
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "search", "arguments": { "query": "security", "meeting": MEETING } }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "fetch", "arguments": { "id": "S3-250001", "meeting": MEETING } }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": { "name": "table", "arguments": { "meeting_number": MEETING, "filter": "source=BSI" } }
        }),
    ];
    let mut responses = Vec::new();
    for request in &requests {
        let (status, body) = http_request(port, "POST", "/mcp", request.to_string().as_bytes())
            .expect("POST tools/call");
        assert_eq!(status, 200);
        responses.push(serde_json::from_slice::<Value>(&body).expect("tool response JSON"));
    }
    assert_search_result(&responses[0], &json!(3));
    assert_fetch_result(&responses[1], &json!(4));
    assert_table_result(&responses[2], &json!(5));

    let status = guard.terminate();
    assert!(status.success(), "HTTP mcp exited with {status}");
    let mut stdout_text = String::new();
    let mut stderr_text = String::new();
    stdout_pipe
        .read_to_string(&mut stdout_text)
        .expect("read stdout");
    stderr_pipe
        .read_to_string(&mut stderr_text)
        .expect("read stderr");
    assert!(stdout_text.is_empty(), "HTTP wrote stdout: {stdout_text:?}");
    assert!(stderr_text.contains(&format!("glue mcp listening http=127.0.0.1:{port}")));
    assert!(!stderr_text.to_lowercase().contains("dummy"));
}
