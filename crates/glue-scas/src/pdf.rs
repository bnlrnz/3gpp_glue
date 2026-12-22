//! Pure-Rust PDF adapter prototype (`lopdf`) producing the structured IR.
//!
//! The prototype decodes page content streams and extracts:
//!
//! - positioned text tokens from `Tf`/`Tm`/`Td`/`TD`/`T*`/`Tj`/`TJ`/`'`/`"`
//!   using the page's font resources and their `Encoding`/`ToUnicode` maps
//!   (via `lopdf`), with an estimated Helvetica-like glyph width because
//!   font program metrics are not loaded;
//! - thin ruling lines from stroked horizontal paths (`m`/`l`/`S`) and thin
//!   filled rectangles (`re`/`f`), filtered like the legacy AIS extractor
//!   (width 3..480 pt, excluding page header/footer bands);
//! - AIS strike/underline classification per token from ruling geometry;
//! - reconstructed headings (ETSI Helvetica size thresholds and running
//!   header/footer dropping), paragraphs with flattened `Label: value` fields
//!   and continuation lines, and page breaks;
//! - Verzeichnisse spec/version rows via [`crate::ir::extract_verzeichnisse_versions`].
//!
//! Known prototype limits (documented in `docs/decisions/DOC_IR.md`): no full
//! font-program width metrics, no rotated/scaled text transforms, no Form
//! XObject text, no CID/CMap coverage beyond what `lopdf` decodes, and no
//! geometric table-grid reconstruction.

use std::collections::BTreeMap;
use std::path::Path;

use lopdf::content::Content;
use lopdf::{Dictionary, Document as PdfDocument, Encoding, Object};

use crate::ir::{
    collapse_ws, extract_heading_number, finalize_ir, is_preamble_label, plain_runs,
    split_label_value, DocumentIr, DocumentMetadata, IrBlock, IrError, IrRange, IrResult,
    PositionedToken, RulingLine,
};

/// Safety limits for PDF parsing.
#[derive(Debug, Clone, PartialEq)]
pub struct PdfLimits {
    pub max_pages: usize,
    pub max_page_content_bytes: usize,
    pub max_tokens: usize,
}

impl Default for PdfLimits {
    fn default() -> Self {
        Self {
            max_pages: 2_000,
            max_page_content_bytes: 16 * 1024 * 1024,
            max_tokens: 500_000,
        }
    }
}

/// Parse PDF bytes into the structured document IR.
pub fn parse_pdf(bytes: &[u8]) -> IrResult<DocumentIr> {
    parse_pdf_with_limits(bytes, &PdfLimits::default())
}

/// Parse a PDF file from disk.
pub fn parse_pdf_file(path: &Path) -> IrResult<DocumentIr> {
    let bytes = std::fs::read(path).map_err(|source| IrError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    parse_pdf(&bytes)
}

/// Parse PDF bytes with explicit limits.
pub fn parse_pdf_with_limits(bytes: &[u8], limits: &PdfLimits) -> IrResult<DocumentIr> {
    let header_window = &bytes[..bytes.len().min(1024)];
    if !header_window.windows(5).any(|window| window == b"%PDF-") {
        return Err(IrError::InvalidPdf("missing %PDF- header".to_string()));
    }
    if !bytes.windows(5).any(|window| window == b"%%EOF") {
        return Err(IrError::InvalidPdf(
            "truncated PDF: missing %%EOF trailer marker".to_string(),
        ));
    }
    let document =
        PdfDocument::load_mem(bytes).map_err(|error| IrError::InvalidPdf(error.to_string()))?;
    let pages = document.get_pages();
    if pages.is_empty() {
        return Err(IrError::InvalidPdf(
            "PDF has no pages or no page tree".to_string(),
        ));
    }
    if pages.len() > limits.max_pages {
        return Err(IrError::InvalidPdf(format!(
            "PDF has {} pages, exceeding limit {}",
            pages.len(),
            limits.max_pages
        )));
    }

    let mut ir = DocumentIr::new();
    ir.metadata = DocumentMetadata {
        title: None,
        section_count: 0,
        page_count: pages.len() as u32,
    };

    for (page_number, page_id) in pages {
        let page_height = page_media_box_height(&document, page_id).unwrap_or(842.0);
        let font_dicts = document.get_page_fonts(page_id).unwrap_or_default();
        let mut font_names: BTreeMap<Vec<u8>, String> = BTreeMap::new();
        let mut encodings: BTreeMap<Vec<u8>, Encoding<'_>> = BTreeMap::new();
        for (name, font) in &font_dicts {
            if let Some(base) = font_base_name(font) {
                font_names.insert(name.clone(), base);
            }
            if let Ok(encoding) = font.get_font_encoding(&document) {
                encodings.insert(name.clone(), encoding);
            }
        }

        let content_data = document
            .get_page_content_with_limit(page_id, limits.max_page_content_bytes)
            .map_err(|error| IrError::InvalidPdf(format!("page {page_number}: {error}")))?;
        let content = Content::decode(&content_data)
            .map_err(|error| IrError::InvalidPdf(format!("page {page_number}: {error}")))?;

        let mut page_tokens = Vec::new();
        let state = PageTextState::new(page_number);
        process_page_content(&content, state, &font_names, &encodings, &mut page_tokens);
        if ir.tokens.len() + page_tokens.len() > limits.max_tokens {
            return Err(IrError::InvalidPdf(format!(
                "PDF token count exceeds limit {}",
                limits.max_tokens
            )));
        }

        let mut page_rulings = Vec::new();
        // Rulings are extracted in a second pass over the same decoded content
        // so path geometry and text classification stay independent.
        extract_page_rulings(&content, page_number, page_height, &mut page_rulings);
        crate::ir::classify_token_marks(&mut page_tokens, &page_rulings);

        ir.tokens.extend(page_tokens);
        ir.rulings.extend(page_rulings);
    }

    let lines = ir.lines();
    ir.blocks = build_blocks(&lines);
    finalize_ir(&mut ir);
    Ok(ir)
}

fn font_base_name(font: &Dictionary) -> Option<String> {
    font.get(b"BaseFont")
        .ok()
        .and_then(|object| object.as_name().ok())
        .map(|name| String::from_utf8_lossy(name).to_string())
}

fn page_media_box_height(document: &PdfDocument, page_id: lopdf::ObjectId) -> Option<f64> {
    let page = document.get_dictionary(page_id).ok()?;
    let media = page.get_deref(b"MediaBox", document).ok()?;
    let array = media.as_array().ok()?;
    if array.len() != 4 {
        return None;
    }
    let y1 = array[1].as_float_f64().ok()?;
    let y2 = array[3].as_float_f64().ok()?;
    Some((y2 - y1).abs())
}

fn clean(value: f64) -> f64 {
    let rounded = (value * 10_000.0).round() / 10_000.0;
    if rounded == 0.0 {
        0.0
    } else {
        rounded
    }
}

fn decode_fallback(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|byte| char::from_u32(u32::from(*byte)).unwrap_or('\u{fffd}'))
        .collect()
}

fn estimate_width(text: &str, font_size: f64) -> f64 {
    // Helvetica-like average glyph width approximation (0.5 em per char).
    text.chars().count() as f64 * 0.5 * font_size
}

fn op_f64(operands: &[Object], index: usize) -> Option<f64> {
    operands
        .get(index)
        .and_then(|object| object.as_float_f64().ok())
}

fn op_name(operands: &[Object], index: usize) -> Option<&[u8]> {
    operands.get(index).and_then(|object| object.as_name().ok())
}

fn op_string(operands: &[Object], index: usize) -> Option<&[u8]> {
    operands.get(index).and_then(|object| object.as_str().ok())
}

fn identity_matrix() -> [f64; 6] {
    [1.0, 0.0, 0.0, 1.0, 0.0, 0.0]
}

fn translate_matrix(matrix: &mut [f64; 6], tx: f64, ty: f64) {
    let [a, b, c, d, e, f] = *matrix;
    matrix[4] = tx * a + ty * c + e;
    matrix[5] = tx * b + ty * d + f;
}

struct PageTextState {
    page: u32,
    font_name: Option<Vec<u8>>,
    font_size: f64,
    leading: f64,
    line_matrix: [f64; 6],
    text_matrix: [f64; 6],
}

impl PageTextState {
    fn new(page: u32) -> Self {
        Self {
            page,
            font_name: None,
            font_size: 0.0,
            leading: 0.0,
            line_matrix: identity_matrix(),
            text_matrix: identity_matrix(),
        }
    }

    fn newline(&mut self) {
        let leading = self.leading;
        translate_matrix(&mut self.line_matrix, 0.0, -leading);
        self.text_matrix = self.line_matrix;
    }

    #[allow(clippy::too_many_arguments)]
    fn show_text(
        &mut self,
        bytes: &[u8],
        font_names: &BTreeMap<Vec<u8>, String>,
        encodings: &BTreeMap<Vec<u8>, Encoding<'_>>,
        tokens: &mut Vec<PositionedToken>,
    ) {
        let size = if self.font_size > 0.0 {
            self.font_size
        } else {
            11.0
        };
        let font = self.font_name.as_deref();
        let text = match font.and_then(|name| encodings.get(name)) {
            Some(encoding) => encoding
                .bytes_to_string(bytes)
                .unwrap_or_else(|_| decode_fallback(bytes)),
            None => decode_fallback(bytes),
        };
        if text.is_empty() {
            return;
        }
        let width = estimate_width(&text, size);
        let x = clean(self.text_matrix[4]);
        let baseline = self.text_matrix[5];
        let y = clean(baseline - 0.2 * size);
        let font_label = font.map(|name| {
            font_names
                .get(name)
                .cloned()
                .unwrap_or_else(|| String::from_utf8_lossy(name).into_owned())
        });
        tokens.push(PositionedToken {
            text,
            x,
            y,
            width: clean(width),
            height: clean(size),
            page: self.page,
            font: font_label,
            font_size: Some(clean(size)),
            mark: None,
        });
        translate_matrix(&mut self.text_matrix, width, 0.0);
    }
}

fn process_page_content(
    content: &Content,
    mut state: PageTextState,
    font_names: &BTreeMap<Vec<u8>, String>,
    encodings: &BTreeMap<Vec<u8>, Encoding<'_>>,
    tokens: &mut Vec<PositionedToken>,
) {
    for operation in &content.operations {
        match operation.operator.as_str() {
            "BT" => {
                state.line_matrix = identity_matrix();
                state.text_matrix = identity_matrix();
            }
            "ET" => {}
            "Tf" => {
                if let Some(name) = op_name(&operation.operands, 0) {
                    state.font_name = Some(name.to_vec());
                }
                if let Some(size) = op_f64(&operation.operands, 1) {
                    state.font_size = size;
                }
            }
            "TL" => {
                if let Some(leading) = op_f64(&operation.operands, 0) {
                    state.leading = leading;
                }
            }
            "Tm" => {
                if let (Some(a), Some(b), Some(c), Some(d), Some(e), Some(f)) = (
                    op_f64(&operation.operands, 0),
                    op_f64(&operation.operands, 1),
                    op_f64(&operation.operands, 2),
                    op_f64(&operation.operands, 3),
                    op_f64(&operation.operands, 4),
                    op_f64(&operation.operands, 5),
                ) {
                    state.line_matrix = [a, b, c, d, e, f];
                    state.text_matrix = state.line_matrix;
                }
            }
            "Td" => {
                if let (Some(tx), Some(ty)) = (
                    op_f64(&operation.operands, 0),
                    op_f64(&operation.operands, 1),
                ) {
                    translate_matrix(&mut state.line_matrix, tx, ty);
                    state.text_matrix = state.line_matrix;
                }
            }
            "TD" => {
                if let (Some(tx), Some(ty)) = (
                    op_f64(&operation.operands, 0),
                    op_f64(&operation.operands, 1),
                ) {
                    state.leading = -ty;
                    translate_matrix(&mut state.line_matrix, tx, ty);
                    state.text_matrix = state.line_matrix;
                }
            }
            "T*" => state.newline(),
            "Tj" => {
                if let Some(bytes) = op_string(&operation.operands, 0) {
                    state.show_text(bytes, font_names, encodings, tokens);
                }
            }
            "TJ" => {
                if let Some(array) = operation
                    .operands
                    .first()
                    .and_then(|object| object.as_array().ok())
                {
                    for element in array {
                        match element {
                            Object::String(bytes, _) => {
                                state.show_text(bytes, font_names, encodings, tokens);
                            }
                            Object::Integer(number) => {
                                let size = if state.font_size > 0.0 {
                                    state.font_size
                                } else {
                                    11.0
                                };
                                let adjust = -(*number as f64) / 1000.0 * size;
                                translate_matrix(&mut state.text_matrix, adjust, 0.0);
                            }
                            Object::Real(number) => {
                                let size = if state.font_size > 0.0 {
                                    state.font_size
                                } else {
                                    11.0
                                };
                                let adjust = -*number / 1000.0 * size;
                                translate_matrix(&mut state.text_matrix, adjust, 0.0);
                            }
                            _ => {}
                        }
                    }
                }
            }
            "'" => {
                state.newline();
                if let Some(bytes) = op_string(&operation.operands, 0) {
                    state.show_text(bytes, font_names, encodings, tokens);
                }
            }
            "\"" => {
                state.newline();
                if let Some(bytes) = op_string(&operation.operands, 2) {
                    state.show_text(bytes, font_names, encodings, tokens);
                }
            }
            _ => {}
        }
    }
}

fn extract_page_rulings(
    content: &Content,
    page: u32,
    page_height: f64,
    rulings: &mut Vec<RulingLine>,
) {
    let mut segments: Vec<(f64, f64, f64, f64)> = Vec::new();
    let mut rects: Vec<(f64, f64, f64, f64)> = Vec::new();
    let mut current: Option<(f64, f64)> = None;
    let mut subpath_start: Option<(f64, f64)> = None;
    let mut line_width = 1.0_f64;

    let flush_stroke = |segments: &mut Vec<(f64, f64, f64, f64)>,
                        line_width: f64,
                        rulings: &mut Vec<RulingLine>| {
        if line_width >= 2.0 {
            segments.clear();
            return;
        }
        for (x1, y1, x2, y2) in segments.drain(..) {
            if (y2 - y1).abs() <= 0.5 && (x2 - x1).abs() > 0.0 {
                let candidate = RulingLine {
                    x1: clean(x1.min(x2)),
                    y1: clean((y1 + y2) / 2.0),
                    x2: clean(x1.max(x2)),
                    y2: clean((y1 + y2) / 2.0),
                    page,
                };
                push_filtered_ruling(candidate, page_height, rulings);
            }
        }
    };
    let flush_fill = |rects: &mut Vec<(f64, f64, f64, f64)>, rulings: &mut Vec<RulingLine>| {
        for (x, y, w, h) in rects.drain(..) {
            let width = w.abs();
            let height = h.abs();
            if height < 2.0 && width > 0.0 {
                let x0 = x.min(x + w);
                let candidate = RulingLine {
                    x1: clean(x0),
                    y1: clean(y + h / 2.0),
                    x2: clean(x0 + width),
                    y2: clean(y + h / 2.0),
                    page,
                };
                push_filtered_ruling(candidate, page_height, rulings);
            }
        }
    };

    for operation in &content.operations {
        match operation.operator.as_str() {
            "w" => {
                if let Some(width) = op_f64(&operation.operands, 0) {
                    line_width = width;
                }
            }
            "m" => {
                if let (Some(x), Some(y)) = (
                    op_f64(&operation.operands, 0),
                    op_f64(&operation.operands, 1),
                ) {
                    current = Some((x, y));
                    subpath_start = Some((x, y));
                }
            }
            "l" => {
                if let (Some(x), Some(y)) = (
                    op_f64(&operation.operands, 0),
                    op_f64(&operation.operands, 1),
                ) {
                    if let Some((cx, cy)) = current {
                        segments.push((cx, cy, x, y));
                    }
                    current = Some((x, y));
                }
            }
            "h" => {
                if let (Some((cx, cy)), Some((sx, sy))) = (current, subpath_start) {
                    segments.push((cx, cy, sx, sy));
                    current = Some((sx, sy));
                }
            }
            "re" => {
                if let (Some(x), Some(y), Some(w), Some(h)) = (
                    op_f64(&operation.operands, 0),
                    op_f64(&operation.operands, 1),
                    op_f64(&operation.operands, 2),
                    op_f64(&operation.operands, 3),
                ) {
                    rects.push((x, y, w, h));
                }
            }
            "S" => flush_stroke(&mut segments, line_width, rulings),
            "s" => {
                if let (Some((cx, cy)), Some((sx, sy))) = (current, subpath_start) {
                    segments.push((cx, cy, sx, sy));
                }
                let _ = current;
                flush_stroke(&mut segments, line_width, rulings);
                subpath_start = None;
            }
            "f" | "F" | "f*" | "B" | "B*" | "b" | "b*" => {
                flush_fill(&mut rects, rulings);
                segments.clear();
                current = None;
                subpath_start = None;
            }
            "n" => {
                segments.clear();
                rects.clear();
                current = None;
                subpath_start = None;
            }
            "W" | "W*" => {}
            _ => {}
        }
    }
}

fn push_filtered_ruling(
    mut candidate: RulingLine,
    page_height: f64,
    rulings: &mut Vec<RulingLine>,
) {
    let width = (candidate.x2 - candidate.x1).abs();
    if width <= 3.0 || width > 480.0 {
        return;
    }
    if candidate.x1 > candidate.x2 {
        std::mem::swap(&mut candidate.x1, &mut candidate.x2);
        std::mem::swap(&mut candidate.y1, &mut candidate.y2);
    }
    let y = candidate.y();
    if y < 0.06 * page_height || y > 0.92 * page_height {
        return;
    }
    rulings.push(candidate);
}

#[derive(Debug, Clone)]
enum LineKind {
    Heading(u8),
    Body,
}

#[derive(Debug, Clone)]
struct RawLine {
    page: u32,
    kind: LineKind,
    text: String,
}

fn build_blocks(lines: &[crate::ir::PositionedLine]) -> Vec<IrBlock> {
    let mut raw_lines = Vec::new();
    for line in lines {
        let text = collapse_ws(&line.text);
        if text.is_empty() {
            continue;
        }
        let tokens: Vec<&PositionedToken> = line
            .tokens
            .iter()
            .filter(|token| !token.text.trim().is_empty())
            .collect();
        if tokens.is_empty() {
            continue;
        }
        let all_bold = tokens.iter().all(|token| {
            token
                .font
                .as_deref()
                .is_some_and(|font| font.to_ascii_lowercase().contains("bold"))
        });
        let max_size = tokens
            .iter()
            .filter_map(|token| token.font_size)
            .fold(0.0_f64, f64::max);
        if all_bold && max_size <= 9.5 {
            // Running header/footer (legacy ETSI rule).
            continue;
        }
        let all_helvetica = tokens.iter().all(|token| {
            token
                .font
                .as_deref()
                .is_some_and(|font| font.to_ascii_lowercase().contains("helvetica"))
        });
        let kind = if all_helvetica && max_size >= 10.5 {
            let level = if max_size >= 17.5 {
                1
            } else if max_size >= 15.5 {
                2
            } else if max_size >= 13.5 {
                3
            } else if max_size >= 11.5 {
                4
            } else {
                5
            };
            if text.starts_with("Annex") {
                LineKind::Heading(5)
            } else {
                LineKind::Heading(level)
            }
        } else {
            LineKind::Body
        };
        raw_lines.push(RawLine {
            page: line.page,
            kind,
            text,
        });
    }

    // Merge consecutive same-level heading lines (number + wrapped title).
    let mut merged: Vec<RawLine> = Vec::new();
    for line in raw_lines {
        if let Some(last) = merged.last_mut() {
            if let (LineKind::Heading(level_a), LineKind::Heading(level_b)) =
                (&last.kind, &line.kind)
            {
                if level_a == level_b && last.page == line.page {
                    last.text.push(' ');
                    last.text.push_str(&line.text);
                    last.text = collapse_ws(&last.text);
                    continue;
                }
            }
        }
        merged.push(line);
    }

    let mut blocks = Vec::new();
    let mut emitted_page: Option<u32> = None;
    let mut push_block = |block: IrBlock, page: u32, blocks: &mut Vec<IrBlock>| {
        if let Some(previous) = emitted_page {
            if page > previous && !matches!(blocks.last(), Some(IrBlock::PageBreak { .. })) {
                blocks.push(IrBlock::PageBreak { page });
            }
        }
        emitted_page = Some(page);
        blocks.push(block);
    };

    let mut index = 0usize;
    while index < merged.len() {
        let line = &merged[index];
        match &line.kind {
            LineKind::Heading(level) => {
                let text = line.text.clone();
                push_block(
                    IrBlock::Heading {
                        level: *level,
                        number: extract_heading_number(&text),
                        text,
                        range: IrRange {
                            start: 0,
                            end: 0,
                            page: line.page,
                        },
                    },
                    line.page,
                    &mut blocks,
                );
                index += 1;
            }
            LineKind::Body => {
                if let Some((label, inline_value)) = split_label_value(&line.text) {
                    if is_preamble_label(&label) {
                        index += 1;
                        continue;
                    }
                    let mut parts = Vec::new();
                    if !inline_value.is_empty() {
                        parts.push(inline_value);
                    }
                    let start_page = line.page;
                    index += 1;
                    while index < merged.len() {
                        let next = &merged[index];
                        if next.page != start_page
                            || !matches!(next.kind, LineKind::Body)
                            || split_label_value(&next.text).is_some()
                        {
                            break;
                        }
                        parts.push(next.text.clone());
                        index += 1;
                    }
                    let value = collapse_ws(&parts.join(" "));
                    let text = if value.is_empty() {
                        format!("{label}:")
                    } else {
                        format!("{label}: {value}")
                    };
                    push_block(
                        IrBlock::Paragraph {
                            runs: plain_runs(&text),
                            text,
                            style: None,
                            label: Some(label),
                            value: Some(value),
                            range: IrRange {
                                start: 0,
                                end: 0,
                                page: start_page,
                            },
                        },
                        start_page,
                        &mut blocks,
                    );
                } else {
                    let text = line.text.clone();
                    let page = line.page;
                    push_block(
                        IrBlock::Paragraph {
                            runs: plain_runs(&text),
                            text,
                            style: None,
                            label: None,
                            value: None,
                            range: IrRange {
                                start: 0,
                                end: 0,
                                page,
                            },
                        },
                        page,
                        &mut blocks,
                    );
                    index += 1;
                }
            }
        }
    }
    blocks
}
