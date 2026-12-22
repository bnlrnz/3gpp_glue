//! Pure-Rust DOCX adapter producing the structured document IR.
//!
//! The `.docx` container is parsed safely in memory: every ZIP member is
//! checked for path traversal/symlink/encryption, entry/size/compression-ratio
//! limits and CRC (by reading every regular member), and only
//! `word/document.xml` plus optional `docProps/core.xml` are retained for XML
//! parsing. The WordprocessingML body is parsed with `quick-xml` into
//! headings, paragraphs (with styled spans and `Label: value` extraction),
//! page breaks and tables.

use std::collections::HashSet;
use std::io::{Cursor, Read};
use std::path::Path;

use quick_xml::escape::{resolve_predefined_entity, unescape};
use quick_xml::events::Event;
use quick_xml::reader::Reader;
use quick_xml::XmlVersion;
use zip::read::ZipArchive;

use crate::ir::{
    extract_heading_number, finalize_ir, split_label_value, DocumentIr, DocumentMetadata, IrBlock,
    IrError, IrRange, IrResult, IrSpan, IrTableCell, IrTableRow,
};

/// Limits applied while opening a DOCX ZIP container.
#[derive(Debug, Clone, PartialEq)]
pub struct DocxLimits {
    pub max_entries: usize,
    pub max_member_bytes: u64,
    pub max_total_bytes: u64,
    pub max_compression_ratio: f64,
    pub max_filename_bytes: usize,
}

impl Default for DocxLimits {
    fn default() -> Self {
        Self {
            max_entries: 2_048,
            max_member_bytes: 64 * 1024 * 1024,
            max_total_bytes: 128 * 1024 * 1024,
            max_compression_ratio: 200.0,
            max_filename_bytes: 255,
        }
    }
}

/// Parse DOCX bytes into the structured document IR.
pub fn parse_docx(bytes: &[u8]) -> IrResult<DocumentIr> {
    parse_docx_with_limits(bytes, &DocxLimits::default())
}

/// Parse a DOCX file from disk.
pub fn parse_docx_file(path: &Path) -> IrResult<DocumentIr> {
    let bytes = std::fs::read(path).map_err(|source| IrError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    parse_docx(&bytes)
}

/// Parse DOCX bytes with explicit ZIP limits.
pub fn parse_docx_with_limits(bytes: &[u8], limits: &DocxLimits) -> IrResult<DocumentIr> {
    let parts = read_docx_parts(bytes, limits)?;
    let document_xml = parts
        .document_xml
        .ok_or(IrError::MissingDocxPart("word/document.xml"))?;
    let document_text = decode_utf8_xml(&document_xml)?;
    let document = parse_xml(&document_text)?;
    let body = document
        .find_first("body")
        .ok_or_else(|| IrError::Xml("missing w:body element".to_string()))?;

    let title = match parts.core_xml {
        Some(core_bytes) => {
            let core_text = decode_utf8_xml(&core_bytes)?;
            let core = parse_xml(&core_text)?;
            core.find_first("title")
                .map(|node| node.text.trim().to_string())
                .filter(|value| !value.is_empty())
        }
        None => None,
    };

    let mut ir = DocumentIr::new();
    ir.metadata = DocumentMetadata {
        title,
        section_count: 0,
        page_count: 1,
    };

    let mut state = BodyState {
        current_page: 1,
        blocks: Vec::new(),
    };
    walk_body(body, &mut state)?;

    ir.blocks = state.blocks;
    ir.metadata.page_count = state.current_page.max(1);
    finalize_ir(&mut ir);
    Ok(ir)
}

struct DocxParts {
    document_xml: Option<Vec<u8>>,
    core_xml: Option<Vec<u8>>,
}

fn read_docx_parts(bytes: &[u8], limits: &DocxLimits) -> IrResult<DocxParts> {
    let mut archive = ZipArchive::new(Cursor::new(bytes))
        .map_err(|error| IrError::InvalidZip(error.to_string()))?;
    let entry_count = archive.len();
    if entry_count > limits.max_entries {
        return Err(IrError::ZipLimitExceeded(format!(
            "{} entries exceeds limit of {}",
            entry_count, limits.max_entries
        )));
    }

    let mut parts = DocxParts {
        document_xml: None,
        core_xml: None,
    };
    let mut seen_names = HashSet::new();
    let mut declared_total = 0u64;
    let mut actual_total = 0u64;

    for index in 0..entry_count {
        let mut file = archive
            .by_index(index)
            .map_err(|error| IrError::InvalidZip(error.to_string()))?;
        let name = file
            .name()
            .map_err(|error| IrError::InvalidZip(error.to_string()))?
            .into_owned();
        validate_member_name(&name, limits)?;
        if !seen_names.insert(name.clone()) {
            return Err(IrError::InvalidZip(format!(
                "duplicate ZIP member name {name:?}"
            )));
        }
        if file.encrypted() {
            return Err(IrError::InvalidZip(format!(
                "encrypted ZIP member {name:?} is not supported"
            )));
        }
        if let Some(mode) = file.unix_mode() {
            let kind = mode & 0o170_000;
            if kind == 0o120_000 {
                return Err(IrError::UnsafeZipPath(format!(
                    "symlink ZIP member {name:?} is not supported"
                )));
            }
            if kind != 0 && kind != 0o100_000 && kind != 0o040_000 {
                return Err(IrError::UnsafeZipPath(format!(
                    "special ZIP member {name:?} is not supported"
                )));
            }
        }

        let declared = file.size();
        if declared > limits.max_member_bytes {
            return Err(IrError::ZipLimitExceeded(format!(
                "member {name:?} declared size {declared} exceeds limit {}",
                limits.max_member_bytes
            )));
        }
        let compressed = file.compressed_size();
        if compressed > 0 {
            let ratio = declared as f64 / compressed as f64;
            if ratio > limits.max_compression_ratio {
                return Err(IrError::ZipLimitExceeded(format!(
                    "member {name:?} compression ratio {ratio:.1} exceeds limit {:.1}",
                    limits.max_compression_ratio
                )));
            }
        }
        declared_total = declared_total.saturating_add(declared);
        if declared_total > limits.max_total_bytes {
            return Err(IrError::ZipLimitExceeded(format!(
                "declared uncompressed total {declared_total} exceeds limit {}",
                limits.max_total_bytes
            )));
        }

        if file.is_dir() {
            continue;
        }

        let mut data = Vec::new();
        let mut limited = (&mut file).take(limits.max_member_bytes.saturating_add(1));
        limited
            .read_to_end(&mut data)
            .map_err(|error| IrError::InvalidZip(format!("member {name:?}: {error}")))?;
        if data.len() as u64 > limits.max_member_bytes {
            return Err(IrError::ZipLimitExceeded(format!(
                "member {name:?} exceeds limit {} bytes",
                limits.max_member_bytes
            )));
        }
        actual_total = actual_total.saturating_add(data.len() as u64);
        if actual_total > limits.max_total_bytes {
            return Err(IrError::ZipLimitExceeded(format!(
                "uncompressed total {actual_total} exceeds limit {}",
                limits.max_total_bytes
            )));
        }

        match name.as_str() {
            "word/document.xml" => parts.document_xml = Some(data),
            "docProps/core.xml" => parts.core_xml = Some(data),
            _ => {}
        }
    }

    Ok(parts)
}

fn validate_member_name(name: &str, limits: &DocxLimits) -> IrResult<()> {
    if name.is_empty() {
        return Err(IrError::UnsafeZipPath("empty ZIP member name".to_string()));
    }
    if name.len() > limits.max_filename_bytes {
        return Err(IrError::ZipLimitExceeded(format!(
            "member name length {} exceeds limit {}",
            name.len(),
            limits.max_filename_bytes
        )));
    }
    if name.contains('\0') || name.contains('\\') || name.contains(':') || name.starts_with('/') {
        return Err(IrError::UnsafeZipPath(format!(
            "invalid member name {name:?}"
        )));
    }
    let trimmed = name.trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(IrError::UnsafeZipPath(format!(
            "invalid member name {name:?}"
        )));
    }
    for component in trimmed.split('/') {
        if component.is_empty() || component == "." || component == ".." {
            return Err(IrError::UnsafeZipPath(format!(
                "unsafe member path {name:?}"
            )));
        }
        if Path::new(component)
            .components()
            .any(|part| !matches!(part, std::path::Component::Normal(_)))
        {
            return Err(IrError::UnsafeZipPath(format!(
                "unsafe member path {name:?}"
            )));
        }
    }
    Ok(())
}

fn decode_utf8_xml(bytes: &[u8]) -> IrResult<String> {
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    std::str::from_utf8(bytes)
        .map(str::to_string)
        .map_err(|error| IrError::Xml(format!("invalid UTF-8 XML: {error}")))
}

#[derive(Debug, Default)]
struct XmlNode {
    name: String,
    attrs: Vec<(String, String)>,
    children: Vec<XmlNode>,
    text: String,
}

impl XmlNode {
    fn from_start(event: &quick_xml::events::BytesStart<'_>) -> IrResult<Self> {
        let name = event.local_name().as_ref().to_string();
        let mut attrs = Vec::new();
        for attr in event.attributes() {
            let attr = attr.map_err(|error| IrError::Xml(error.to_string()))?;
            let key = attr.key.local_name().as_ref().to_string();
            let value = attr
                .normalized_value(XmlVersion::Implicit1_0)
                .map_err(|error| IrError::Xml(error.to_string()))?
                .into_owned();
            attrs.push((key, value));
        }
        Ok(Self {
            name,
            attrs,
            children: Vec::new(),
            text: String::new(),
        })
    }

    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    fn child(&self, name: &str) -> Option<&XmlNode> {
        self.children.iter().find(|child| child.name == name)
    }

    fn find_first(&self, name: &str) -> Option<&XmlNode> {
        if self.name == name {
            return Some(self);
        }
        for child in &self.children {
            if let Some(found) = child.find_first(name) {
                return Some(found);
            }
        }
        None
    }
}

fn parse_xml(xml: &str) -> IrResult<XmlNode> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut stack: Vec<XmlNode> = Vec::new();
    let mut root: Option<XmlNode> = None;

    loop {
        match reader
            .read_event()
            .map_err(|error| IrError::Xml(error.to_string()))?
        {
            Event::Start(event) => stack.push(XmlNode::from_start(&event)?),
            Event::Empty(event) => {
                let node = XmlNode::from_start(&event)?;
                append_node(&mut stack, &mut root, node)?;
            }
            Event::End(_) => {
                let node = stack
                    .pop()
                    .ok_or_else(|| IrError::Xml("unmatched closing tag".to_string()))?;
                append_node(&mut stack, &mut root, node)?;
            }
            Event::Text(event) => {
                let raw = event.into_inner();
                let text = unescape(&raw)
                    .map_err(|error| IrError::Xml(error.to_string()))?
                    .into_owned();
                if let Some(top) = stack.last_mut() {
                    top.text.push_str(&text);
                }
            }
            Event::CData(event) => {
                if let Some(top) = stack.last_mut() {
                    top.text.push_str(&event.into_inner());
                }
            }
            Event::GeneralRef(event) => {
                let resolved = if let Some(ch) = event
                    .resolve_char_ref()
                    .map_err(|error| IrError::Xml(error.to_string()))?
                {
                    ch.to_string()
                } else if let Some(entity) = resolve_predefined_entity(event.as_ref()) {
                    entity.to_string()
                } else {
                    return Err(IrError::Xml(format!(
                        "unsupported XML entity &{};",
                        event.as_ref()
                    )));
                };
                if let Some(top) = stack.last_mut() {
                    top.text.push_str(&resolved);
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }

    root.ok_or_else(|| IrError::Xml("empty XML document".to_string()))
}

fn append_node(stack: &mut [XmlNode], root: &mut Option<XmlNode>, node: XmlNode) -> IrResult<()> {
    if let Some(parent) = stack.last_mut() {
        parent.children.push(node);
    } else if root.is_none() {
        *root = Some(node);
    } else {
        return Err(IrError::Xml(
            "multiple root elements in XML document".to_string(),
        ));
    }
    Ok(())
}

struct BodyState {
    current_page: u32,
    blocks: Vec<IrBlock>,
}

fn walk_body(node: &XmlNode, state: &mut BodyState) -> IrResult<()> {
    for child in &node.children {
        match child.name.as_str() {
            "p" => emit_paragraph(child, state)?,
            "tbl" => {
                if let Some(table) = parse_table(child, state.current_page) {
                    state.blocks.push(table);
                }
            }
            "sdt" => {
                if let Some(content) = child.child("sdtContent") {
                    walk_body(content, state)?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn emit_paragraph(node: &XmlNode, state: &mut BodyState) -> IrResult<()> {
    let paragraph = parse_paragraph(node);
    let text = paragraph.text.trim().to_string();
    if !text.is_empty() {
        if let Some(level) = paragraph.heading_level {
            state.blocks.push(IrBlock::Heading {
                level,
                number: extract_heading_number(&text),
                text,
                range: IrRange {
                    start: 0,
                    end: 0,
                    page: state.current_page,
                },
            });
        } else {
            let (label, value) = match split_label_value(&text) {
                Some((label, value)) => (Some(label), Some(value)),
                None => (None, None),
            };
            state.blocks.push(IrBlock::Paragraph {
                text,
                style: paragraph.style,
                label,
                value,
                runs: paragraph.runs,
                range: IrRange {
                    start: 0,
                    end: 0,
                    page: state.current_page,
                },
            });
        }
    }
    for _ in 0..paragraph.page_breaks {
        state.current_page += 1;
        state.blocks.push(IrBlock::PageBreak {
            page: state.current_page,
        });
    }
    Ok(())
}

struct ParsedParagraph {
    style: Option<String>,
    heading_level: Option<u8>,
    runs: Vec<IrSpan>,
    text: String,
    page_breaks: u32,
}

fn parse_paragraph(node: &XmlNode) -> ParsedParagraph {
    let mut style = None;
    let mut outline_level = None;
    if let Some(props) = node.child("pPr") {
        if let Some(style_node) = props.child("pStyle") {
            style = style_node.attr("val").map(str::to_string);
        }
        if let Some(outline) = props.child("outlineLvl") {
            outline_level = outline
                .attr("val")
                .and_then(|value| value.parse::<u8>().ok())
                .filter(|value| *value <= 5)
                .map(|value| value + 1);
        }
    }
    let heading_level = style
        .as_deref()
        .and_then(heading_level_from_style)
        .or(outline_level);

    let mut runs: Vec<IrSpan> = Vec::new();
    let mut page_breaks = 0u32;
    collect_runs(node, &mut runs, &mut page_breaks);
    let text = runs
        .iter()
        .map(|span| span.text.as_str())
        .collect::<String>();
    ParsedParagraph {
        style: if heading_level.is_some() { None } else { style },
        heading_level,
        runs,
        text,
        page_breaks,
    }
}

fn heading_level_from_style(style: &str) -> Option<u8> {
    let normalized: String = style
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect();
    if normalized == "title" {
        return Some(1);
    }
    if normalized == "subtitle" {
        return Some(2);
    }
    let rest = normalized.strip_prefix("heading")?;
    let level = rest.parse::<u8>().ok()?;
    (1..=6).contains(&level).then_some(level)
}

fn collect_runs(node: &XmlNode, runs: &mut Vec<IrSpan>, page_breaks: &mut u32) {
    for child in &node.children {
        match child.name.as_str() {
            "r" => parse_run(child, runs, page_breaks),
            "pPr" => {}
            _ => collect_runs(child, runs, page_breaks),
        }
    }
}

fn parse_run(node: &XmlNode, runs: &mut Vec<IrSpan>, page_breaks: &mut u32) {
    let mut bold = false;
    let mut italic = false;
    let mut underline = false;
    let mut strike = false;
    let mut style = None;
    if let Some(props) = node.child("rPr") {
        bold = property_flag(props.child("b"));
        italic = property_flag(props.child("i"));
        underline = props.child("u").is_some_and(|node| {
            let value = node.attr("val").unwrap_or("single");
            !matches!(value.to_ascii_lowercase().as_str(), "none" | "0" | "false")
        });
        strike = property_flag(props.child("strike")) || property_flag(props.child("dstrike"));
        if let Some(r_style) = props.child("rStyle") {
            style = r_style.attr("val").map(str::to_string);
        }
    }
    for child in &node.children {
        let text = match child.name.as_str() {
            "t" => child.text.as_str(),
            "tab" => "\t",
            "cr" => "\n",
            "br" => {
                if child
                    .attr("type")
                    .is_some_and(|kind| kind.eq_ignore_ascii_case("page"))
                {
                    *page_breaks += 1;
                    continue;
                }
                "\n"
            }
            _ => continue,
        };
        if text.is_empty() {
            continue;
        }
        push_span(
            runs,
            IrSpan {
                text: text.to_string(),
                bold,
                italic,
                underline,
                strike,
                style: style.clone(),
            },
        );
    }
}

fn property_flag(node: Option<&XmlNode>) -> bool {
    let Some(node) = node else {
        return false;
    };
    match node.attr("val") {
        None => true,
        Some(value) => !matches!(
            value.to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "none"
        ),
    }
}

fn push_span(runs: &mut Vec<IrSpan>, span: IrSpan) {
    if let Some(last) = runs.last_mut() {
        if last.bold == span.bold
            && last.italic == span.italic
            && last.underline == span.underline
            && last.strike == span.strike
            && last.style == span.style
        {
            last.text.push_str(&span.text);
            return;
        }
    }
    runs.push(span);
}

fn parse_table(node: &XmlNode, page: u32) -> Option<IrBlock> {
    let mut rows = Vec::new();
    for child in &node.children {
        if child.name != "tr" {
            continue;
        }
        let row_index = rows.len();
        let mut cells = Vec::new();
        for cell_node in &child.children {
            if cell_node.name != "tc" {
                continue;
            }
            let col_index = cells.len();
            let cell_text = collect_cell_text(cell_node);
            let trimmed = cell_text.trim().to_string();
            let (label, value) = match split_label_value(&trimmed) {
                Some((label, value)) => (Some(label), Some(value)),
                None => (None, None),
            };
            cells.push(IrTableCell {
                text: trimmed,
                label,
                value,
                row: row_index,
                col: col_index,
            });
        }
        if !cells.is_empty() {
            rows.push(IrTableRow { cells });
        }
    }
    if rows.is_empty() {
        return None;
    }
    Some(IrBlock::Table {
        rows,
        range: IrRange {
            start: 0,
            end: 0,
            page,
        },
    })
}

fn collect_cell_text(node: &XmlNode) -> String {
    let mut parts = Vec::new();
    for child in &node.children {
        match child.name.as_str() {
            "p" => {
                let parsed = parse_paragraph(child);
                let text = parsed.text.trim();
                if !text.is_empty() {
                    parts.push(text.to_string());
                }
            }
            "tbl" => {
                // Nested tables are flattened into the containing cell text.
                if let Some(IrBlock::Table { rows, .. }) = parse_table(child, 1) {
                    for row in rows {
                        let cells: Vec<&str> =
                            row.cells.iter().map(|cell| cell.text.as_str()).collect();
                        parts.push(cells.join(" | "));
                    }
                }
            }
            "sdt" => {
                if let Some(content) = child.child("sdtContent") {
                    let nested = collect_cell_text(content);
                    if !nested.trim().is_empty() {
                        parts.push(nested.trim().to_string());
                    }
                }
            }
            _ => {}
        }
    }
    parts.join("\n")
}
