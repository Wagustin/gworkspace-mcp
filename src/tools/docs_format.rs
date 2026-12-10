//! Tools ported in this module: applyTextStyle, batchApplyTextStyle, applyParagraphStyle, updateTableCellStyle, updateTableBorders, updateTableColumnWidth, updateTableRowStyle.
//!
//! Differences from original-dist:
//! - Unknown fields are rejected via `#[serde(deny_unknown_fields)]` on input argument structs (matching DECISIONES.md).
//! - Validation checks (`documentId` resource ID check, style option presence, numeric bounds, hex colors, and http/https `linkUrl`) run before making any Google Docs API requests.
//! - `find_text_range` and `get_paragraph_range` propagate `Error::User` directly for missing `tabId` or 403/404 responses, and `batch_apply_text_style` propagates `Error::Auth` rather than swallowing auth failures into `skipped`.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::auth::Ctx;
use crate::docs_batch::{
    build_tabs_field_mask, build_update_paragraph_style_request, build_update_text_style_request,
    combine_comment_update_states, execute_batch_update, find_tab_by_id, hex_to_rgb_color,
    suggest_mode_note, ParagraphStyleOptions, TextStyleOptions, MAX_BATCH_UPDATE_REQUESTS,
};
use crate::error::{Error, Result};
use crate::google::{Api, GoogleClient};
use crate::util;

const MAX_BATCH_TEXT_STYLE_OPS: usize = 500;
const TABLE_INDEX_BODY_FIELDS: &str =
    "body(content(startIndex,endIndex,table(tableRows(tableCells(startIndex,endIndex)))))";
const TEXT_SEARCH_BODY_FIELDS: &str =
    "body(content(paragraph(elements(startIndex,endIndex,textRun(content))),table,sectionBreak,tableOfContents,startIndex,endIndex))";
const PARAGRAPH_SEARCH_BODY_FIELDS: &str =
    "body(content(startIndex,endIndex,paragraph,table,sectionBreak,tableOfContents))";

fn parse_args<T: for<'de> Deserialize<'de>>(tool_name: &str, args: Value) -> Result<T> {
    serde_json::from_value(args)
        .map_err(|err| Error::User(format!("Invalid arguments for {tool_name}: {err}")))
}

fn normalize_tab_id(tab_id: Option<&str>) -> Option<&str> {
    tab_id.filter(|s| !s.is_empty())
}

fn wrap_action_error(action: &str, err: Error) -> Error {
    match err {
        e @ (Error::User(_) | Error::Auth(_) | Error::NotImplemented(_)) => e,
        Error::Api { status, message } => Error::User(format!(
            "Failed to {action}: Google API Error ({status}): {message}"
        )),
        Error::Io(e) => Error::User(format!("Failed to {action}: {e}")),
    }
}

fn error_summary(err: &Error) -> String {
    match err {
        Error::Api { status, message } => format!("Google API Error ({status}): {message}"),
        other => other.to_string(),
    }
}

fn to_u32_checked(field: &str, value: i64, min: i64) -> Result<u32> {
    if value < min {
        return Err(Error::User(format!("{field} must be at least {min}.")));
    }
    u32::try_from(value).map_err(|_| Error::User(format!("{field} exceeds supported u32 range.")))
}

fn validate_min_f64(field: &str, value: Option<f64>, min: f64) -> Result<()> {
    if let Some(v) = value {
        if !v.is_finite() || v < min {
            return Err(Error::User(format!(
                "{field} must be a finite number >= {min}."
            )));
        }
    }
    Ok(())
}

fn validate_link_url(url: &str) -> Result<()> {
    let parsed =
        reqwest::Url::parse(url).map_err(|_| Error::User(format!("Invalid linkUrl: {url}")))?;
    if !parsed.scheme().eq_ignore_ascii_case("http")
        && !parsed.scheme().eq_ignore_ascii_case("https")
    {
        return Err(Error::User(
            "Only http/https URLs are allowed for linkUrl.".to_string(),
        ));
    }
    if parsed.host_str().is_none() {
        return Err(Error::User(format!("Invalid linkUrl: {url}")));
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RangeTargetArgs {
    start_index: i64,
    end_index: i64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct TextFindTargetArgs {
    text_to_find: String,
    #[serde(default = "default_match_instance")]
    match_instance: i64,
}

fn default_match_instance() -> i64 {
    1
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct IndexWithinParagraphTargetArgs {
    index_within_paragraph: i64,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum TextTargetArgs {
    Range(RangeTargetArgs),
    TextFind(TextFindTargetArgs),
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum ParagraphTargetArgs {
    Range(RangeTargetArgs),
    TextFind(TextFindTargetArgs),
    IndexWithin(IndexWithinParagraphTargetArgs),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct TextStyleArgs {
    bold: Option<bool>,
    italic: Option<bool>,
    underline: Option<bool>,
    strikethrough: Option<bool>,
    font_size: Option<f64>,
    font_family: Option<String>,
    foreground_color: Option<String>,
    background_color: Option<String>,
    link_url: Option<String>,
}

impl TextStyleArgs {
    fn validate(&self) -> Result<()> {
        let has_any = self.bold.is_some()
            || self.italic.is_some()
            || self.underline.is_some()
            || self.strikethrough.is_some()
            || self.font_size.is_some()
            || self.font_family.is_some()
            || self.foreground_color.is_some()
            || self.background_color.is_some()
            || self.link_url.is_some();
        if !has_any {
            return Err(Error::User(
                "At least one text style option must be provided.".to_string(),
            ));
        }
        validate_min_f64("style.fontSize", self.font_size, 1.0)?;
        if let Some(ref fg) = self.foreground_color {
            if hex_to_rgb_color(fg).is_none() {
                return Err(Error::User(format!(
                    "Invalid foreground hex color format: {fg}"
                )));
            }
        }
        if let Some(ref bg) = self.background_color {
            if hex_to_rgb_color(bg).is_none() {
                return Err(Error::User(format!(
                    "Invalid background hex color format: {bg}"
                )));
            }
        }
        if let Some(ref url) = self.link_url {
            validate_link_url(url)?;
        }
        Ok(())
    }

    fn as_options(&self) -> TextStyleOptions<'_> {
        TextStyleOptions {
            bold: self.bold,
            italic: self.italic,
            underline: self.underline,
            strikethrough: self.strikethrough,
            font_size: self.font_size,
            font_family: self.font_family.as_deref(),
            foreground_color: self.foreground_color.as_deref(),
            background_color: self.background_color.as_deref(),
            link_url: self.link_url.as_deref(),
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum ParagraphAlignment {
    Start,
    End,
    Center,
    Justified,
}

impl ParagraphAlignment {
    fn as_str(self) -> &'static str {
        match self {
            Self::Start => "START",
            Self::End => "END",
            Self::Center => "CENTER",
            Self::Justified => "JUSTIFIED",
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize)]
enum NamedStyleType {
    #[serde(rename = "NORMAL_TEXT")]
    NormalText,
    #[serde(rename = "TITLE")]
    Title,
    #[serde(rename = "SUBTITLE")]
    Subtitle,
    #[serde(rename = "HEADING_1")]
    Heading1,
    #[serde(rename = "HEADING_2")]
    Heading2,
    #[serde(rename = "HEADING_3")]
    Heading3,
    #[serde(rename = "HEADING_4")]
    Heading4,
    #[serde(rename = "HEADING_5")]
    Heading5,
    #[serde(rename = "HEADING_6")]
    Heading6,
}

impl NamedStyleType {
    fn as_str(self) -> &'static str {
        match self {
            Self::NormalText => "NORMAL_TEXT",
            Self::Title => "TITLE",
            Self::Subtitle => "SUBTITLE",
            Self::Heading1 => "HEADING_1",
            Self::Heading2 => "HEADING_2",
            Self::Heading3 => "HEADING_3",
            Self::Heading4 => "HEADING_4",
            Self::Heading5 => "HEADING_5",
            Self::Heading6 => "HEADING_6",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ParagraphStyleArgs {
    alignment: Option<ParagraphAlignment>,
    indent_start: Option<f64>,
    indent_end: Option<f64>,
    space_above: Option<f64>,
    space_below: Option<f64>,
    named_style_type: Option<NamedStyleType>,
    keep_with_next: Option<bool>,
}

impl ParagraphStyleArgs {
    fn validate(&self) -> Result<()> {
        let has_any = self.alignment.is_some()
            || self.indent_start.is_some()
            || self.indent_end.is_some()
            || self.space_above.is_some()
            || self.space_below.is_some()
            || self.named_style_type.is_some()
            || self.keep_with_next.is_some();
        if !has_any {
            return Err(Error::User(
                "At least one paragraph style option must be provided.".to_string(),
            ));
        }
        validate_min_f64("style.indentStart", self.indent_start, 0.0)?;
        validate_min_f64("style.indentEnd", self.indent_end, 0.0)?;
        validate_min_f64("style.spaceAbove", self.space_above, 0.0)?;
        validate_min_f64("style.spaceBelow", self.space_below, 0.0)?;
        Ok(())
    }

    fn as_options(&self) -> ParagraphStyleOptions<'_> {
        ParagraphStyleOptions {
            alignment: self.alignment.map(ParagraphAlignment::as_str),
            indent_start: self.indent_start,
            indent_end: self.indent_end,
            space_above: self.space_above,
            space_below: self.space_below,
            named_style_type: self.named_style_type.map(NamedStyleType::as_str),
            keep_with_next: self.keep_with_next,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ApplyTextStyleArgs {
    document_id: String,
    target: TextTargetArgs,
    style: TextStyleArgs,
    tab_id: Option<String>,
    #[serde(default)]
    suggest_mode: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct BatchApplyTextStyleOp {
    target: TextTargetArgs,
    style: TextStyleArgs,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct BatchApplyTextStyleArgs {
    document_id: String,
    operations: Vec<BatchApplyTextStyleOp>,
    tab_id: Option<String>,
    #[serde(default)]
    suggest_mode: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ApplyParagraphStyleArgs {
    document_id: String,
    target: ParagraphTargetArgs,
    style: ParagraphStyleArgs,
    tab_id: Option<String>,
    #[serde(default)]
    suggest_mode: bool,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum CellContentAlignment {
    Top,
    Middle,
    Bottom,
}

impl CellContentAlignment {
    fn as_str(self) -> &'static str {
        match self {
            Self::Top => "TOP",
            Self::Middle => "MIDDLE",
            Self::Bottom => "BOTTOM",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct UpdateTableCellStyleArgs {
    document_id: String,
    table_id: String,
    row_start: i64,
    row_end: i64,
    column_start: i64,
    column_end: i64,
    background_color: Option<String>,
    content_alignment: Option<CellContentAlignment>,
    padding_top_pt: Option<f64>,
    padding_bottom_pt: Option<f64>,
    padding_left_pt: Option<f64>,
    padding_right_pt: Option<f64>,
    tab_id: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum BorderDashStyle {
    #[default]
    Solid,
    Dashed,
    Dotted,
}

impl BorderDashStyle {
    fn as_str(self) -> &'static str {
        match self {
            Self::Solid => "SOLID",
            Self::Dashed => "DASH",
            Self::Dotted => "DOT",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct BorderSideArgs {
    color: Option<String>,
    width_pt: Option<f64>,
    dash_style: Option<BorderDashStyle>,
}

impl BorderSideArgs {
    fn validate(&self, side: &str) -> Result<()> {
        if let Some(ref c) = self.color {
            if hex_to_rgb_color(c).is_none() {
                return Err(Error::User(format!(
                    "Invalid hex color format for {side} border (e.g., #000000): {c}"
                )));
            }
        }
        validate_min_f64(&format!("{side}.widthPt"), self.width_pt, 0.0)?;
        Ok(())
    }

    fn to_border_json(&self) -> Result<Value> {
        let color_hex = self.color.as_deref().unwrap_or("#000000");
        let rgb = hex_to_rgb_color(color_hex).ok_or_else(|| {
            Error::User(format!(
                "Invalid hex color format (e.g., #000000): {color_hex}"
            ))
        })?;
        let width_pt = self.width_pt.unwrap_or(1.0);
        let dash_style = self.dash_style.unwrap_or_default().as_str();
        Ok(json!({
            "color": { "color": { "rgbColor": rgb } },
            "width": point_dimension(width_pt),
            "dashStyle": dash_style,
        }))
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct UpdateTableBordersArgs {
    document_id: String,
    table_id: String,
    row_start: i64,
    row_end: i64,
    column_start: i64,
    column_end: i64,
    top: Option<BorderSideArgs>,
    bottom: Option<BorderSideArgs>,
    left: Option<BorderSideArgs>,
    right: Option<BorderSideArgs>,
    tab_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct UpdateTableColumnWidthArgs {
    document_id: String,
    table_id: String,
    column_indices: Vec<i64>,
    width_pt: f64,
    tab_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct UpdateTableRowStyleArgs {
    document_id: String,
    table_id: String,
    row_indices: Vec<i64>,
    min_row_height_pt: Option<f64>,
    prevent_overflow: Option<bool>,
    pinned_header_rows_count: Option<i64>,
    tab_id: Option<String>,
}

#[derive(Debug, Serialize)]
struct SkippedOperation {
    index: usize,
    reason: String,
}

#[derive(Debug)]
struct TextSegment {
    text: String,
    start: u32,
}

#[derive(Debug)]
struct TableSummary {
    table_id: String,
    start_index: Option<u32>,
    row_count: u32,
    column_count: u32,
}

fn point_dimension(magnitude: f64) -> Value {
    json!({ "magnitude": magnitude, "unit": "PT" })
}

fn build_table_start_location(table_start_index: u32, tab_id: Option<&str>) -> Value {
    let mut loc = Map::new();
    loc.insert("index".to_string(), json!(table_start_index));
    if let Some(tid) = normalize_tab_id(tab_id) {
        loc.insert("tabId".to_string(), json!(tid));
    }
    Value::Object(loc)
}

fn validate_range_target(range: &RangeTargetArgs) -> Result<(u32, u32)> {
    let start = to_u32_checked("startIndex", range.start_index, 1)?;
    let end = to_u32_checked("endIndex", range.end_index, 1)?;
    if end <= start {
        return Err(Error::User(
            "End index must be greater than start index for styling.".to_string(),
        ));
    }
    Ok((start, end))
}

fn validate_text_find_target(find: &TextFindTargetArgs) -> Result<(&str, u32)> {
    if find.text_to_find.is_empty() {
        return Err(Error::User(
            "textToFind must contain at least 1 character.".to_string(),
        ));
    }
    let instance = to_u32_checked("matchInstance", find.match_instance, 1)?;
    Ok((&find.text_to_find, instance))
}

fn validate_cell_bounds(
    row_start: i64,
    row_end: i64,
    column_start: i64,
    column_end: i64,
) -> Result<(u32, u32, u32, u32)> {
    let rs = to_u32_checked("rowStart", row_start, 0)?;
    let re = to_u32_checked("rowEnd", row_end, 0)?;
    let cs = to_u32_checked("columnStart", column_start, 0)?;
    let ce = to_u32_checked("columnEnd", column_end, 0)?;
    if re < rs {
        return Err(Error::User(
            "rowEnd must be greater than or equal to rowStart".to_string(),
        ));
    }
    if ce < cs {
        return Err(Error::User(
            "columnEnd must be greater than or equal to columnStart".to_string(),
        ));
    }
    Ok((rs, re, cs, ce))
}

fn extract_tab_or_body_content<'a>(
    doc: &'a Value,
    tab_id: Option<&str>,
) -> Result<Option<&'a [Value]>> {
    if let Some(tid) = normalize_tab_id(tab_id) {
        let target_tab = find_tab_by_id(doc, tid)
            .ok_or_else(|| Error::User(format!("Tab with ID \"{tid}\" not found in document.")))?;
        let doc_tab = target_tab
            .get("documentTab")
            .filter(|v| !v.is_null())
            .ok_or_else(|| {
                Error::User(format!(
                    "Tab \"{tid}\" does not have content (may not be a document tab)."
                ))
            })?;
        Ok(doc_tab
            .get("body")
            .and_then(|b| b.get("content"))
            .and_then(Value::as_array)
            .map(Vec::as_slice))
    } else {
        Ok(doc
            .get("body")
            .and_then(|b| b.get("content"))
            .and_then(Value::as_array)
            .map(Vec::as_slice))
    }
}

fn build_doc_get_query(body_fields: &str, tab_id: Option<&str>) -> Vec<(&'static str, String)> {
    if normalize_tab_id(tab_id).is_some() {
        vec![
            ("includeTabsContent", "true".to_string()),
            (
                "fields",
                build_tabs_field_mask(&format!("documentTab({body_fields})")),
            ),
        ]
    } else {
        vec![("fields", body_fields.to_string())]
    }
}

fn collect_text_segments(content: &[Value], segments: &mut Vec<TextSegment>) {
    for element in content {
        if let Some(elements) = element
            .get("paragraph")
            .and_then(|p| p.get("elements"))
            .and_then(Value::as_array)
        {
            for pe in elements {
                let text = pe
                    .get("textRun")
                    .and_then(|tr| tr.get("content"))
                    .and_then(Value::as_str);
                let start = pe
                    .get("startIndex")
                    .and_then(Value::as_u64)
                    .and_then(|n| u32::try_from(n).ok());
                let end = pe
                    .get("endIndex")
                    .and_then(Value::as_u64)
                    .and_then(|n| u32::try_from(n).ok());
                if let (Some(content_str), Some(start_idx), Some(_end_idx)) = (text, start, end) {
                    if !content_str.is_empty() {
                        segments.push(TextSegment {
                            text: content_str.to_string(),
                            start: start_idx,
                        });
                    }
                }
            }
        }
        if let Some(rows) = element
            .get("table")
            .and_then(|t| t.get("tableRows"))
            .and_then(Value::as_array)
        {
            for row in rows {
                if let Some(cells) = row.get("tableCells").and_then(Value::as_array) {
                    for cell in cells {
                        if let Some(cell_content) = cell.get("content").and_then(Value::as_array) {
                            collect_text_segments(cell_content, segments);
                        }
                    }
                }
            }
        }
    }
}

async fn find_text_range(
    client: &GoogleClient,
    document_id: &str,
    text_to_find: &str,
    instance: u32,
    tab_id: Option<&str>,
) -> Result<Option<(u32, u32)>> {
    let doc_path = format!("documents/{}", util::seg(document_id));
    let query = build_doc_get_query(TEXT_SEARCH_BODY_FIELDS, tab_id);
    let doc = client
        .get_json(Api::Docs, &doc_path, &query)
        .await
        .map_err(|err| match err.code() {
            Some(404) => Error::User(format!(
                "Document not found while searching text (ID: {document_id})."
            )),
            Some(403) => Error::User(format!(
                "Permission denied while searching text in doc {document_id}."
            )),
            _ => match err {
                Error::Auth(_) => err,
                other => Error::User(format!(
                    "Failed to retrieve doc for text searching: {}",
                    error_summary(&other)
                )),
            },
        })?;

    let Some(body_content) = extract_tab_or_body_content(&doc, tab_id)? else {
        return Ok(None);
    };

    let mut segments = Vec::new();
    collect_text_segments(body_content, &mut segments);
    segments.sort_by_key(|s| s.start);
    let full_text: String = segments.iter().map(|s| s.text.as_str()).collect();

    let target_u16_len = util::u16len(text_to_find);
    let mut byte_start = 0usize;
    let mut u16_start = 0u32;
    let mut found_count = 0u32;

    while found_count < instance {
        let Some(tail) = full_text.get(byte_start..) else {
            break;
        };
        let Some(rel_byte) = tail.find(text_to_find) else {
            break;
        };
        let prefix = tail.get(..rel_byte).unwrap_or("");
        let current_u16 = u16_start + util::u16len(prefix);
        found_count += 1;

        if found_count == instance {
            let target_start = current_u16;
            let target_end = current_u16 + target_u16_len;
            let mut mapped_start: Option<u32> = None;
            let mut mapped_end: Option<u32> = None;
            let mut current_pos = 0u32;

            for seg in &segments {
                let seg_start = current_pos;
                let seg_end = seg_start + util::u16len(&seg.text);
                if mapped_start.is_none() && target_start >= seg_start && target_start < seg_end {
                    mapped_start = Some(seg.start + (target_start - seg_start));
                }
                if target_end > seg_start && target_end <= seg_end {
                    mapped_end = Some(seg.start + (target_end - seg_start));
                    break;
                }
                current_pos = seg_end;
            }

            return Ok(mapped_start.zip(mapped_end));
        }

        let abs_match_byte = byte_start + rel_byte;
        let Some(first_ch) = full_text
            .get(abs_match_byte..)
            .and_then(|s| s.chars().next())
        else {
            break;
        };
        byte_start = abs_match_byte + first_ch.len_utf8();
        u16_start = current_u16 + first_ch.len_utf16() as u32;
    }

    Ok(None)
}

fn find_paragraph_in_content(content: &[Value], index_within: u32) -> Option<(u32, u32)> {
    for element in content {
        let start = element
            .get("startIndex")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok());
        let end = element
            .get("endIndex")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok());

        if let (Some(start_idx), Some(end_idx)) = (start, end) {
            if index_within >= start_idx && index_within < end_idx {
                if element.get("paragraph").is_some_and(|v| !v.is_null()) {
                    return Some((start_idx, end_idx));
                }
                if let Some(rows) = element
                    .get("table")
                    .and_then(|t| t.get("tableRows"))
                    .and_then(Value::as_array)
                {
                    for row in rows {
                        if let Some(cells) = row.get("tableCells").and_then(Value::as_array) {
                            for cell in cells {
                                if let Some(cell_content) =
                                    cell.get("content").and_then(Value::as_array)
                                {
                                    if let Some(found) =
                                        find_paragraph_in_content(cell_content, index_within)
                                    {
                                        return Some(found);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    None
}

async fn get_paragraph_range(
    client: &GoogleClient,
    document_id: &str,
    index_within: u32,
    tab_id: Option<&str>,
) -> Result<Option<(u32, u32)>> {
    let doc_path = format!("documents/{}", util::seg(document_id));
    let query = build_doc_get_query(PARAGRAPH_SEARCH_BODY_FIELDS, tab_id);
    let doc = client
        .get_json(Api::Docs, &doc_path, &query)
        .await
        .map_err(|err| match err.code() {
            Some(404) => Error::User(format!(
                "Document not found while finding paragraph (ID: {document_id})."
            )),
            Some(403) => Error::User(format!(
                "Permission denied while accessing doc {document_id}."
            )),
            _ => match err {
                Error::Auth(_) => err,
                other => Error::User(format!(
                    "Failed to find paragraph: {}",
                    error_summary(&other)
                )),
            },
        })?;

    let Some(body_content) = extract_tab_or_body_content(&doc, tab_id)? else {
        return Ok(None);
    };
    Ok(find_paragraph_in_content(body_content, index_within))
}

fn get_table_content_source<'a>(doc: &'a Value, tab_id: Option<&str>) -> &'a [Value] {
    if let Some(tid) = normalize_tab_id(tab_id) {
        return find_tab_by_id(doc, tid)
            .and_then(|t| t.get("documentTab"))
            .and_then(|dt| dt.get("body"))
            .and_then(|b| b.get("content"))
            .and_then(Value::as_array)
            .map_or(&[], Vec::as_slice);
    }
    if let Some(content) = doc
        .get("body")
        .and_then(|b| b.get("content"))
        .and_then(Value::as_array)
    {
        return content.as_slice();
    }
    doc.get("tabs")
        .and_then(Value::as_array)
        .and_then(|tabs| tabs.first())
        .and_then(|t| t.get("documentTab"))
        .and_then(|dt| dt.get("body"))
        .and_then(|b| b.get("content"))
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn get_table_by_id(doc: &Value, table_id: &str, tab_id: Option<&str>) -> Option<TableSummary> {
    let tab_id = normalize_tab_id(tab_id);
    let content = get_table_content_source(doc, tab_id);
    let tab_key = tab_id.unwrap_or("body");
    let mut ordinal = 0usize;

    for element in content {
        let Some(rows) = element
            .get("table")
            .and_then(|t| t.get("tableRows"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        let current_id = format!("table:{tab_key}:{ordinal}");
        ordinal += 1;
        if current_id != table_id {
            continue;
        }
        let start_index = element
            .get("startIndex")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok());
        let row_count = u32::try_from(rows.len()).unwrap_or(u32::MAX);
        let column_count = rows
            .iter()
            .filter_map(|row| row.get("tableCells").and_then(Value::as_array))
            .map(|cells| u32::try_from(cells.len()).unwrap_or(u32::MAX))
            .max()
            .unwrap_or(0);
        return Some(TableSummary {
            table_id: current_id,
            start_index,
            row_count,
            column_count,
        });
    }
    None
}

async fn fetch_table_for_update(
    client: &GoogleClient,
    document_id: &str,
    table_id: &str,
    tab_id: Option<&str>,
    action: &str,
) -> Result<(TableSummary, u32)> {
    let doc_path = format!("documents/{}", util::seg(document_id));
    let query = build_doc_get_query(TABLE_INDEX_BODY_FIELDS, tab_id);
    let doc = client
        .get_json(Api::Docs, &doc_path, &query)
        .await
        .map_err(|err| wrap_action_error(action, err))?;

    let table = get_table_by_id(&doc, table_id, tab_id)
        .ok_or_else(|| Error::User(format!("Table \"{table_id}\" not found in document.")))?;
    let start_index = table.start_index.ok_or_else(|| {
        Error::User(format!(
            "Table \"{}\" does not expose a valid table start index.",
            table.table_id
        ))
    })?;
    Ok((table, start_index))
}

pub async fn apply_text_style(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: ApplyTextStyleArgs = parse_args("applyTextStyle", args)?;
    util::validate_resource_id("documentId", &parsed.document_id)?;
    parsed.style.validate()?;
    let tab_id = normalize_tab_id(parsed.tab_id.as_deref());

    let resolved_range = match &parsed.target {
        TextTargetArgs::Range(r) => Some(validate_range_target(r)?),
        TextTargetArgs::TextFind(f) => {
            validate_text_find_target(f)?;
            None
        }
    };

    let client = ctx.client().await?;
    let (start_index, end_index) = match (&parsed.target, resolved_range) {
        (_, Some(range)) => range,
        (TextTargetArgs::TextFind(f), None) => {
            let instance = to_u32_checked("matchInstance", f.match_instance, 1)?;
            match find_text_range(
                client,
                &parsed.document_id,
                &f.text_to_find,
                instance,
                tab_id,
            )
            .await
            .map_err(|e| wrap_action_error("apply text style", e))?
            {
                Some(range) => range,
                None => {
                    let tab_part = tab_id.map_or(String::new(), |t| format!(" in tab {t}"));
                    return Err(Error::User(format!(
                        "Could not find instance {instance} of text \"{}\"{tab_part}.",
                        f.text_to_find
                    )));
                }
            }
        }
        (TextTargetArgs::Range(_), None) => {
            return Err(Error::User(
                "Target range could not be determined.".to_string(),
            ));
        }
    };

    if end_index <= start_index {
        return Err(Error::User(
            "End index must be greater than start index for styling.".to_string(),
        ));
    }

    let Some(req_info) = build_update_text_style_request(
        start_index,
        end_index,
        &parsed.style.as_options(),
        tab_id,
    )?
    else {
        return Ok("No valid text styling options were provided.".to_string());
    };

    let res = execute_batch_update(
        client,
        &parsed.document_id,
        vec![req_info.request],
        parsed.suggest_mode,
    )
    .await
    .map_err(|e| wrap_action_error("apply text style", e))?;

    let tab_part = tab_id.map_or(String::new(), |t| format!(" in tab {t}"));
    let base = format!(
        "Successfully applied text style ({}) to range {start_index}-{end_index}{tab_part}",
        req_info.fields.join(", ")
    );
    if parsed.suggest_mode {
        let comment_state = res.get("commentUpdateState").and_then(Value::as_str);
        let suggestion_responses = res
            .get("suggestionResponses")
            .and_then(Value::as_array)
            .map_or(&[][..], Vec::as_slice);
        return Ok(format!(
            "{base} as suggestions.{}",
            suggest_mode_note(comment_state, suggestion_responses)
        ));
    }
    Ok(format!("{base}."))
}

pub async fn batch_apply_text_style(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: BatchApplyTextStyleArgs = parse_args("batchApplyTextStyle", args)?;
    util::validate_resource_id("documentId", &parsed.document_id)?;
    if parsed.operations.is_empty() || parsed.operations.len() > MAX_BATCH_TEXT_STYLE_OPS {
        return Err(Error::User(format!(
            "operations must contain between 1 and {MAX_BATCH_TEXT_STYLE_OPS} items."
        )));
    }
    for op in &parsed.operations {
        match &op.target {
            TextTargetArgs::Range(r) => {
                validate_range_target(r)?;
            }
            TextTargetArgs::TextFind(f) => {
                validate_text_find_target(f)?;
            }
        }
        op.style.validate()?;
    }

    let tab_id = normalize_tab_id(parsed.tab_id.as_deref());
    let client = ctx.client().await?;

    let mut requests = Vec::new();
    let mut skipped = Vec::new();
    let mut fields_seen: Vec<&'static str> = Vec::new();

    for (i, op) in parsed.operations.iter().enumerate() {
        let range_res: Result<(u32, u32)> = match &op.target {
            TextTargetArgs::Range(r) => validate_range_target(r),
            TextTargetArgs::TextFind(f) => {
                let instance = to_u32_checked("matchInstance", f.match_instance, 1)?;
                match find_text_range(
                    client,
                    &parsed.document_id,
                    &f.text_to_find,
                    instance,
                    tab_id,
                )
                .await
                {
                    Ok(Some(range)) => Ok(range),
                    Ok(None) => {
                        skipped.push(SkippedOperation {
                            index: i,
                            reason: format!(
                                "Could not find instance {instance} of text \"{}\".",
                                f.text_to_find
                            ),
                        });
                        continue;
                    }
                    Err(err @ Error::Auth(_)) => return Err(err),
                    Err(err) => Err(err),
                }
            }
        };

        let (start_index, end_index) = match range_res {
            Ok(r) => r,
            Err(err) => {
                skipped.push(SkippedOperation {
                    index: i,
                    reason: error_summary(&err),
                });
                continue;
            }
        };

        if end_index <= start_index {
            skipped.push(SkippedOperation {
                index: i,
                reason: "Target range could not be determined.".to_string(),
            });
            continue;
        }

        match build_update_text_style_request(
            start_index,
            end_index,
            &op.style.as_options(),
            tab_id,
        ) {
            Ok(Some(req_info)) => {
                requests.push(req_info.request);
                for field in req_info.fields {
                    if !fields_seen.contains(&field) {
                        fields_seen.push(field);
                    }
                }
            }
            Ok(None) => {
                skipped.push(SkippedOperation {
                    index: i,
                    reason: "No valid text styling options were provided.".to_string(),
                });
            }
            Err(err) => {
                skipped.push(SkippedOperation {
                    index: i,
                    reason: error_summary(&err),
                });
            }
        }
    }

    if requests.is_empty() {
        let skipped_json = serde_json::to_string(&skipped).unwrap_or_else(|_| "[]".to_string());
        return Err(Error::User(format!(
            "No operations could be applied. Skipped: {skipped_json}"
        )));
    }

    let total_requests = requests.len();
    let total_chunks = total_requests.div_ceil(MAX_BATCH_UPDATE_REQUESTS);
    let mut api_calls = 0usize;
    let mut chunk_states = Vec::new();
    let mut suggestion_responses = Vec::new();

    for chunk in requests.chunks(MAX_BATCH_UPDATE_REQUESTS) {
        match execute_batch_update(
            client,
            &parsed.document_id,
            chunk.to_vec(),
            parsed.suggest_mode,
        )
        .await
        {
            Ok(res) => {
                if let Some(arr) = res.get("suggestionResponses").and_then(Value::as_array) {
                    suggestion_responses.extend(arr.iter().cloned());
                }
                if parsed.suggest_mode {
                    chunk_states.push(
                        res.get("commentUpdateState")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                    );
                }
                api_calls += 1;
            }
            Err(err) => {
                if api_calls == 0 && matches!(err, Error::Auth(_)) {
                    return Err(err);
                }
                let applied_ops = (api_calls * MAX_BATCH_UPDATE_REQUESTS).min(total_requests);
                return Err(Error::User(format!(
                    "Batch failed after {api_calls} of {total_chunks} chunk(s) succeeded ({applied_ops} of {total_requests} operations applied before the error). Error: {}",
                    error_summary(&err)
                )));
            }
        }
    }

    let tail = if parsed.suggest_mode {
        let comment_state = combine_comment_update_states(&chunk_states);
        format!(
            " as suggestions.{}",
            suggest_mode_note(Some(&comment_state), &suggestion_responses)
        )
    } else {
        ".".to_string()
    };

    let summary = format!(
        "Applied {total_requests}/{} text style operation(s) ({}) to doc {} in {api_calls} Docs API call(s){tail}",
        parsed.operations.len(),
        fields_seen.join(", "),
        parsed.document_id
    );
    if !skipped.is_empty() {
        let skipped_json = serde_json::to_string(&skipped).unwrap_or_else(|_| "[]".to_string());
        return Ok(format!(
            "{summary} Skipped {}: {skipped_json}",
            skipped.len()
        ));
    }
    Ok(summary)
}

pub async fn apply_paragraph_style(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: ApplyParagraphStyleArgs = parse_args("applyParagraphStyle", args)?;
    util::validate_resource_id("documentId", &parsed.document_id)?;
    parsed.style.validate()?;
    let tab_id = normalize_tab_id(parsed.tab_id.as_deref());

    match &parsed.target {
        ParagraphTargetArgs::Range(r) => {
            let start = to_u32_checked("startIndex", r.start_index, 1)?;
            let end = to_u32_checked("endIndex", r.end_index, 1)?;
            if end <= start {
                return Err(Error::User(format!(
                    "Invalid paragraph range: end index ({end}) must be greater than start index ({start})."
                )));
            }
        }
        ParagraphTargetArgs::TextFind(f) => {
            validate_text_find_target(f)?;
        }
        ParagraphTargetArgs::IndexWithin(idx) => {
            to_u32_checked("indexWithinParagraph", idx.index_within_paragraph, 1)?;
        }
    }

    let client = ctx.client().await?;
    let (start_index, end_index) = match &parsed.target {
        ParagraphTargetArgs::Range(r) => (
            to_u32_checked("startIndex", r.start_index, 1)?,
            to_u32_checked("endIndex", r.end_index, 1)?,
        ),
        ParagraphTargetArgs::TextFind(f) => {
            let instance = to_u32_checked("matchInstance", f.match_instance, 1)?;
            let text_range = find_text_range(
                client,
                &parsed.document_id,
                &f.text_to_find,
                instance,
                tab_id,
            )
            .await
            .map_err(|e| wrap_action_error("apply paragraph style", e))?
            .ok_or_else(|| {
                let tab_part = tab_id.map_or(String::new(), |t| format!(" (tab: {t})"));
                Error::User(format!(
                    "Could not find \"{}\" in the document{tab_part}.",
                    f.text_to_find
                ))
            })?;

            get_paragraph_range(client, &parsed.document_id, text_range.0, tab_id)
                .await
                .map_err(|e| wrap_action_error("apply paragraph style", e))?
                .ok_or_else(|| {
                    Error::User(
                        "Found the text but could not determine the paragraph boundaries."
                            .to_string(),
                    )
                })?
        }
        ParagraphTargetArgs::IndexWithin(idx) => {
            let index_within =
                to_u32_checked("indexWithinParagraph", idx.index_within_paragraph, 1)?;
            get_paragraph_range(client, &parsed.document_id, index_within, tab_id)
                .await
                .map_err(|e| wrap_action_error("apply paragraph style", e))?
                .ok_or_else(|| {
                    let tab_part = tab_id.map_or(String::new(), |t| format!(" (tab: {t})"));
                    Error::User(format!(
                        "Could not find paragraph containing index {index_within}{tab_part}."
                    ))
                })?
        }
    };

    if end_index <= start_index {
        return Err(Error::User(format!(
            "Invalid paragraph range: end index ({end_index}) must be greater than start index ({start_index})."
        )));
    }

    let Some(req_info) = build_update_paragraph_style_request(
        start_index,
        end_index,
        &parsed.style.as_options(),
        tab_id,
    ) else {
        return Ok("No valid paragraph styling options were provided.".to_string());
    };

    let res = execute_batch_update(
        client,
        &parsed.document_id,
        vec![req_info.request],
        parsed.suggest_mode,
    )
    .await
    .map_err(|e| wrap_action_error("apply paragraph style", e))?;

    let tab_part = tab_id.map_or(String::new(), |t| format!(" in tab {t}"));
    let base = format!(
        "Successfully applied paragraph styles ({}) to the paragraph{tab_part}",
        req_info.fields.join(", ")
    );
    if parsed.suggest_mode {
        let comment_state = res.get("commentUpdateState").and_then(Value::as_str);
        let suggestion_responses = res
            .get("suggestionResponses")
            .and_then(Value::as_array)
            .map_or(&[][..], Vec::as_slice);
        return Ok(format!(
            "{base} as suggestions.{}",
            suggest_mode_note(comment_state, suggestion_responses)
        ));
    }
    Ok(format!("{base}."))
}

fn validate_table_range_bounds(table: &TableSummary, row_end: u32, col_end: u32) -> Result<()> {
    if row_end >= table.row_count {
        return Err(Error::User(format!(
            "rowEnd {row_end} exceeds table row count {}.",
            table.row_count
        )));
    }
    if col_end >= table.column_count {
        return Err(Error::User(format!(
            "columnEnd {col_end} exceeds table column count {}.",
            table.column_count
        )));
    }
    Ok(())
}

pub async fn update_table_cell_style(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: UpdateTableCellStyleArgs = parse_args("updateTableCellStyle", args)?;
    util::validate_resource_id("documentId", &parsed.document_id)?;
    if parsed.table_id.is_empty() {
        return Err(Error::User("tableId must not be empty.".to_string()));
    }
    let (row_start, row_end, col_start, col_end) = validate_cell_bounds(
        parsed.row_start,
        parsed.row_end,
        parsed.column_start,
        parsed.column_end,
    )?;

    validate_min_f64("paddingTopPt", parsed.padding_top_pt, 0.0)?;
    validate_min_f64("paddingBottomPt", parsed.padding_bottom_pt, 0.0)?;
    validate_min_f64("paddingLeftPt", parsed.padding_left_pt, 0.0)?;
    validate_min_f64("paddingRightPt", parsed.padding_right_pt, 0.0)?;

    let mut cell_style = Map::new();
    let mut fields = Vec::new();
    if let Some(ref bg) = parsed.background_color {
        let rgb = hex_to_rgb_color(bg).ok_or_else(|| {
            Error::User(format!("Invalid hex color format (e.g., #D9E2F3): {bg}"))
        })?;
        cell_style.insert(
            "backgroundColor".to_string(),
            json!({ "color": { "rgbColor": rgb } }),
        );
        fields.push("backgroundColor");
    }
    if let Some(align) = parsed.content_alignment {
        cell_style.insert("contentAlignment".to_string(), json!(align.as_str()));
        fields.push("contentAlignment");
    }
    if let Some(v) = parsed.padding_top_pt {
        cell_style.insert("paddingTop".to_string(), point_dimension(v));
        fields.push("paddingTop");
    }
    if let Some(v) = parsed.padding_bottom_pt {
        cell_style.insert("paddingBottom".to_string(), point_dimension(v));
        fields.push("paddingBottom");
    }
    if let Some(v) = parsed.padding_left_pt {
        cell_style.insert("paddingLeft".to_string(), point_dimension(v));
        fields.push("paddingLeft");
    }
    if let Some(v) = parsed.padding_right_pt {
        cell_style.insert("paddingRight".to_string(), point_dimension(v));
        fields.push("paddingRight");
    }
    if fields.is_empty() {
        return Err(Error::User(
            "No table cell style options were provided.".to_string(),
        ));
    }

    let tab_id = normalize_tab_id(parsed.tab_id.as_deref());
    let client = ctx.client().await?;
    let (table, table_start_index) = fetch_table_for_update(
        client,
        &parsed.document_id,
        &parsed.table_id,
        tab_id,
        "update table cell style",
    )
    .await?;

    validate_table_range_bounds(&table, row_end, col_end)?;

    let fields_joined = fields.join(", ");
    let request = json!({
        "updateTableCellStyle": {
            "tableRange": {
                "tableCellLocation": {
                    "tableStartLocation": build_table_start_location(table_start_index, tab_id),
                    "rowIndex": row_start,
                    "columnIndex": col_start,
                },
                "rowSpan": u64::from(row_end - row_start) + 1,
                "columnSpan": u64::from(col_end - col_start) + 1,
            },
            "tableCellStyle": Value::Object(cell_style),
            "fields": fields.join(","),
        }
    });

    execute_batch_update(client, &parsed.document_id, vec![request], false)
        .await
        .map_err(|e| wrap_action_error("update table cell style", e))?;

    Ok(format!(
        "Successfully updated table cell style ({fields_joined}) for {}.",
        parsed.table_id
    ))
}

pub async fn update_table_borders(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: UpdateTableBordersArgs = parse_args("updateTableBorders", args)?;
    util::validate_resource_id("documentId", &parsed.document_id)?;
    if parsed.table_id.is_empty() {
        return Err(Error::User("tableId must not be empty.".to_string()));
    }
    let (row_start, row_end, col_start, col_end) = validate_cell_bounds(
        parsed.row_start,
        parsed.row_end,
        parsed.column_start,
        parsed.column_end,
    )?;

    let mut cell_style = Map::new();
    let mut fields = Vec::new();
    for (side_name, field_name, side) in [
        ("top", "borderTop", &parsed.top),
        ("bottom", "borderBottom", &parsed.bottom),
        ("left", "borderLeft", &parsed.left),
        ("right", "borderRight", &parsed.right),
    ] {
        if let Some(border) = side {
            border.validate(side_name)?;
            cell_style.insert(field_name.to_string(), border.to_border_json()?);
            fields.push(field_name);
        }
    }
    if fields.is_empty() {
        return Err(Error::User(
            "No border style options were provided.".to_string(),
        ));
    }

    let tab_id = normalize_tab_id(parsed.tab_id.as_deref());
    let client = ctx.client().await?;
    let (table, table_start_index) = fetch_table_for_update(
        client,
        &parsed.document_id,
        &parsed.table_id,
        tab_id,
        "update table borders",
    )
    .await?;
    validate_table_range_bounds(&table, row_end, col_end)?;

    let fields_joined = fields.join(", ");
    let request = json!({
        "updateTableCellStyle": {
            "tableRange": {
                "tableCellLocation": {
                    "tableStartLocation": build_table_start_location(table_start_index, tab_id),
                    "rowIndex": row_start,
                    "columnIndex": col_start,
                },
                "rowSpan": u64::from(row_end - row_start) + 1,
                "columnSpan": u64::from(col_end - col_start) + 1,
            },
            "tableCellStyle": Value::Object(cell_style),
            "fields": fields.join(","),
        }
    });

    execute_batch_update(client, &parsed.document_id, vec![request], false)
        .await
        .map_err(|e| wrap_action_error("update table borders", e))?;

    Ok(format!(
        "Successfully updated table borders ({fields_joined}) for {}.",
        parsed.table_id
    ))
}

pub async fn update_table_column_width(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: UpdateTableColumnWidthArgs = parse_args("updateTableColumnWidth", args)?;
    util::validate_resource_id("documentId", &parsed.document_id)?;
    if parsed.table_id.is_empty() {
        return Err(Error::User("tableId must not be empty.".to_string()));
    }
    if parsed.column_indices.is_empty() {
        return Err(Error::User(
            "columnIndices must contain at least 1 column index.".to_string(),
        ));
    }
    let mut column_indices = Vec::with_capacity(parsed.column_indices.len());
    for &idx in &parsed.column_indices {
        column_indices.push(to_u32_checked("columnIndices", idx, 0)?);
    }
    validate_min_f64("widthPt", Some(parsed.width_pt), 1.0)?;

    let tab_id = normalize_tab_id(parsed.tab_id.as_deref());
    let client = ctx.client().await?;
    let (table, table_start_index) = fetch_table_for_update(
        client,
        &parsed.document_id,
        &parsed.table_id,
        tab_id,
        "update table column width",
    )
    .await?;

    if column_indices.iter().any(|&idx| idx >= table.column_count) {
        return Err(Error::User(format!(
            "One or more column indices exceed table {} column count {}.",
            parsed.table_id, table.column_count
        )));
    }

    let col_count = column_indices.len();
    let request = json!({
        "updateTableColumnProperties": {
            "tableStartLocation": build_table_start_location(table_start_index, tab_id),
            "columnIndices": column_indices,
            "tableColumnProperties": {
                "widthType": "FIXED_WIDTH",
                "width": point_dimension(parsed.width_pt),
            },
            "fields": "widthType,width",
        }
    });

    execute_batch_update(client, &parsed.document_id, vec![request], false)
        .await
        .map_err(|e| wrap_action_error("update table column width", e))?;

    Ok(format!(
        "Successfully updated width for {col_count} column(s) in {}.",
        parsed.table_id
    ))
}

pub async fn update_table_row_style(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: UpdateTableRowStyleArgs = parse_args("updateTableRowStyle", args)?;
    util::validate_resource_id("documentId", &parsed.document_id)?;
    if parsed.table_id.is_empty() {
        return Err(Error::User("tableId must not be empty.".to_string()));
    }
    if parsed.row_indices.is_empty() {
        return Err(Error::User(
            "rowIndices must contain at least 1 row index.".to_string(),
        ));
    }
    let mut row_indices = Vec::with_capacity(parsed.row_indices.len());
    for &idx in &parsed.row_indices {
        row_indices.push(to_u32_checked("rowIndices", idx, 0)?);
    }
    if parsed.min_row_height_pt.is_none()
        && parsed.prevent_overflow.is_none()
        && parsed.pinned_header_rows_count.is_none()
    {
        return Err(Error::User(
            "At least one row style option must be provided.".to_string(),
        ));
    }
    validate_min_f64("minRowHeightPt", parsed.min_row_height_pt, 0.0)?;
    let pinned_count = parsed
        .pinned_header_rows_count
        .map(|c| to_u32_checked("pinnedHeaderRowsCount", c, 0))
        .transpose()?;

    let tab_id = normalize_tab_id(parsed.tab_id.as_deref());
    let client = ctx.client().await?;
    let (table, table_start_index) = fetch_table_for_update(
        client,
        &parsed.document_id,
        &parsed.table_id,
        tab_id,
        "update table row style",
    )
    .await?;

    if row_indices.iter().any(|&idx| idx >= table.row_count) {
        return Err(Error::User(format!(
            "One or more row indices exceed table {} row count {}.",
            parsed.table_id, table.row_count
        )));
    }

    let mut requests = Vec::new();
    let mut row_style = Map::new();
    let mut style_fields = Vec::new();
    if let Some(min_h) = parsed.min_row_height_pt {
        row_style.insert("minRowHeight".to_string(), point_dimension(min_h));
        style_fields.push("minRowHeight");
    }
    if let Some(prevent) = parsed.prevent_overflow {
        row_style.insert("preventOverflow".to_string(), json!(prevent));
        style_fields.push("preventOverflow");
    }
    if !style_fields.is_empty() {
        requests.push(json!({
            "updateTableRowStyle": {
                "tableStartLocation": build_table_start_location(table_start_index, tab_id),
                "rowIndices": row_indices,
                "tableRowStyle": Value::Object(row_style),
                "fields": style_fields.join(","),
            }
        }));
    }
    if let Some(count) = pinned_count {
        requests.push(json!({
            "pinTableHeaderRows": {
                "tableStartLocation": build_table_start_location(table_start_index, tab_id),
                "pinnedHeaderRowsCount": count,
            }
        }));
    }

    execute_batch_update(client, &parsed.document_id, requests, false)
        .await
        .map_err(|e| wrap_action_error("update table row style", e))?;

    Ok(format!(
        "Successfully updated row style for {}.",
        parsed.table_id
    ))
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};
    use wiremock::matchers::{body_json, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::google::Endpoints;

    fn mock_ctx(server: &MockServer) -> Ctx {
        Ctx::with_token(Endpoints::mock(&server.uri()), "test-token")
    }

    fn sample_table_doc() -> Value {
        json!({
            "body": {
                "content": [
                    {
                        "startIndex": 5,
                        "endIndex": 40,
                        "table": {
                            "tableRows": [
                                {
                                    "tableCells": [
                                        { "startIndex": 6, "endIndex": 15 },
                                        { "startIndex": 15, "endIndex": 22 }
                                    ]
                                },
                                {
                                    "tableCells": [
                                        { "startIndex": 23, "endIndex": 31 },
                                        { "startIndex": 31, "endIndex": 39 }
                                    ]
                                }
                            ]
                        }
                    }
                ]
            }
        })
    }

    fn sample_tab_table_doc() -> Value {
        json!({
            "tabs": [
                {
                    "tabProperties": { "tabId": "t.root" },
                    "childTabs": [
                        {
                            "tabProperties": { "tabId": "t.child" },
                            "documentTab": {
                                "body": {
                                    "content": [
                                        {
                                            "startIndex": 12,
                                            "endIndex": 50,
                                            "table": {
                                                "tableRows": [
                                                    {
                                                        "tableCells": [
                                                            { "startIndex": 13, "endIndex": 20 },
                                                            { "startIndex": 20, "endIndex": 28 },
                                                            { "startIndex": 28, "endIndex": 35 }
                                                        ]
                                                    },
                                                    {
                                                        "tableCells": [
                                                            { "startIndex": 36, "endIndex": 42 },
                                                            { "startIndex": 42, "endIndex": 46 },
                                                            { "startIndex": 46, "endIndex": 49 }
                                                        ]
                                                    }
                                                ]
                                            }
                                        }
                                    ]
                                }
                            }
                        }
                    ]
                }
            ]
        })
    }

    #[tokio::test]
    async fn apply_text_style_by_range_and_http_body() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-1:batchUpdate"))
            .and(body_json(json!({
                "requests": [
                    {
                        "updateTextStyle": {
                            "range": { "startIndex": 2, "endIndex": 9 },
                            "textStyle": {
                                "bold": true,
                                "fontSize": { "magnitude": 14.0, "unit": "PT" },
                                "foregroundColor": {
                                    "color": {
                                        "rgbColor": { "red": 1.0, "green": 0.0, "blue": 0.0 }
                                    }
                                },
                                "link": { "url": "https://example.com/docs" }
                            },
                            "fields": "bold,fontSize,foregroundColor,link"
                        }
                    }
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let res = apply_text_style(
            &ctx,
            json!({
                "documentId": "doc-1",
                "target": { "startIndex": 2, "endIndex": 9 },
                "style": {
                    "bold": true,
                    "fontSize": 14,
                    "foregroundColor": "#FF0000",
                    "linkUrl": "https://example.com/docs"
                }
            }),
        )
        .await
        .expect("apply_text_style ok");

        assert_eq!(
            res,
            "Successfully applied text style (bold, fontSize, foregroundColor, link) to range 2-9."
        );
    }

    #[tokio::test]
    async fn apply_text_style_by_text_utf16_tab_and_suggest_mode() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-u16"))
            .and(query_param("includeTabsContent", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "tabs": [
                    {
                        "tabProperties": { "tabId": "t.1" },
                        "documentTab": {
                            "body": {
                                "content": [
                                    {
                                        "paragraph": {
                                            "elements": [
                                                {
                                                    "startIndex": 1,
                                                    "endIndex": 15,
                                                    "textRun": { "content": "Café 🚀 日本語 🚀\n" }
                                                }
                                            ]
                                        }
                                    }
                                ]
                            }
                        }
                    }
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        // "Café " = 5 UTF-16 units -> index 6; "🚀" = 2 units -> 6..8; " 日本語 " = 5 units -> 8..13; 2nd "🚀" = 13..15
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-u16:batchUpdate"))
            .and(body_json(json!({
                "requests": [
                    {
                        "updateTextStyle": {
                            "range": { "startIndex": 13, "endIndex": 15, "tabId": "t.1" },
                            "textStyle": { "italic": true },
                            "fields": "italic"
                        }
                    }
                ],
                "writeControl": { "writeMode": "SUGGEST" }
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "commentUpdateState": "ALL_SAVED",
                "suggestionResponses": [{ "createdSuggestionIds": ["sug-1"] }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let res = apply_text_style(
            &ctx,
            json!({
                "documentId": "doc-u16",
                "target": { "textToFind": "🚀", "matchInstance": 2 },
                "style": { "italic": true },
                "tabId": "t.1",
                "suggestMode": true
            }),
        )
        .await
        .expect("utf16 textToFind ok");

        assert!(res.starts_with(
            "Successfully applied text style (italic) to range 13-15 in tab t.1 as suggestions."
        ));
        assert!(res.contains("comment_update_state: ALL_SAVED"));
        assert!(res.contains("created: 1"));
    }

    #[tokio::test]
    async fn apply_text_style_validation_and_error_mapping() {
        let server = MockServer::start().await;
        let ctx = mock_ctx(&server);

        assert!(apply_text_style(
            &ctx,
            json!({
                "documentId": "..",
                "target": { "startIndex": 1, "endIndex": 5 },
                "style": { "bold": true }
            })
        )
        .await
        .is_err());

        assert!(apply_text_style(
            &ctx,
            json!({
                "documentId": "doc-1",
                "target": { "startIndex": 5, "endIndex": 5 },
                "style": { "bold": true }
            })
        )
        .await
        .is_err());

        assert!(apply_text_style(
            &ctx,
            json!({
                "documentId": "doc-1",
                "target": { "startIndex": 1, "endIndex": 5 },
                "style": {}
            })
        )
        .await
        .is_err());

        assert!(apply_text_style(
            &ctx,
            json!({
                "documentId": "doc-1",
                "target": { "startIndex": 1, "endIndex": 5 },
                "style": { "linkUrl": "ftp://example.com" }
            })
        )
        .await
        .is_err());

        assert!(apply_text_style(
            &ctx,
            json!({
                "documentId": "doc-1",
                "target": { "startIndex": 1, "endIndex": 5 },
                "style": { "foregroundColor": "not-hex" }
            })
        )
        .await
        .is_err());

        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-404:batchUpdate"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "error": { "code": 404, "message": "Not found" }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let err = apply_text_style(
            &ctx,
            json!({
                "documentId": "doc-404",
                "target": { "startIndex": 1, "endIndex": 3 },
                "style": { "bold": true }
            }),
        )
        .await
        .expect_err("404 mapped");
        assert!(err.to_string().contains("Document not found"));
    }

    #[tokio::test]
    async fn batch_apply_text_style_chunks_by_50_and_reports_partial_write_on_error() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-batch:batchUpdate"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(2)
            .mount(&server)
            .await;

        let ops: Vec<Value> = (0..52u32)
            .map(|i| {
                json!({
                    "target": { "startIndex": i + 1, "endIndex": i + 2 },
                    "style": { "bold": true }
                })
            })
            .collect();

        let ctx = mock_ctx(&server);
        let out = batch_apply_text_style(
            &ctx,
            json!({
                "documentId": "doc-batch",
                "operations": ops
            }),
        )
        .await
        .expect("52 ops chunked into 2 calls");
        assert_eq!(
            out,
            "Applied 52/52 text style operation(s) (bold) to doc doc-batch in 2 Docs API call(s)."
        );

        let received = server.received_requests().await.expect("requests");
        assert_eq!(received.len(), 2);
        let b1: Value = serde_json::from_slice(&received[0].body).expect("json 1");
        let b2: Value = serde_json::from_slice(&received[1].body).expect("json 2");
        assert_eq!(b1["requests"].as_array().map_or(0, Vec::len), 50);
        assert_eq!(b2["requests"].as_array().map_or(0, Vec::len), 2);

        // Partial failure: chunk 1 succeeds, chunk 2 returns 503 (never retried on POST).
        let server_fail = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-partial:batchUpdate"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .up_to_n_times(1)
            .mount(&server_fail)
            .await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-partial:batchUpdate"))
            .respond_with(ResponseTemplate::new(503).set_body_json(json!({
                "error": { "code": 503, "message": "Backend Error" }
            })))
            .expect(1)
            .mount(&server_fail)
            .await;

        let ctx_fail = mock_ctx(&server_fail);
        let err = batch_apply_text_style(
            &ctx_fail,
            json!({
                "documentId": "doc-partial",
                "operations": ops
            }),
        )
        .await
        .expect_err("2nd chunk fails");
        let msg = err.to_string();
        assert!(msg.contains("1 of 2 chunk(s) succeeded"));
        assert!(msg.contains("50 of 52 operations applied before the error"));
        assert!(msg.contains("Backend Error"));
    }

    #[tokio::test]
    async fn batch_apply_text_style_skips_missing_text_aggregates_suggest_and_validates() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-skip"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "body": {
                    "content": [
                        {
                            "paragraph": {
                                "elements": [
                                    { "startIndex": 1, "endIndex": 6, "textRun": { "content": "Hello" } }
                                ]
                            }
                        }
                    ]
                }
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-skip:batchUpdate"))
            .and(body_json(json!({
                "requests": [
                    {
                        "updateTextStyle": {
                            "range": { "startIndex": 1, "endIndex": 4 },
                            "textStyle": { "underline": true },
                            "fields": "underline"
                        }
                    }
                ],
                "writeControl": { "writeMode": "SUGGEST" }
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "commentUpdateState": "PARTIAL_SAVE",
                "suggestionResponses": [{ "createdSuggestionIds": ["s1"] }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let out = batch_apply_text_style(
            &ctx,
            json!({
                "documentId": "doc-skip",
                "suggestMode": true,
                "operations": [
                    {
                        "target": { "textToFind": "Missing" },
                        "style": { "bold": true }
                    },
                    {
                        "target": { "startIndex": 1, "endIndex": 4 },
                        "style": { "underline": true }
                    }
                ]
            }),
        )
        .await
        .expect("partial skip succeeds");
        assert!(out.contains("Applied 1/2 text style operation(s) (underline) to doc doc-skip in 1 Docs API call(s) as suggestions."));
        assert!(out.contains("PARTIAL_SAVE"));
        assert!(out.contains("Skipped 1:"));
        assert!(out.contains("Could not find instance 1 of text \\\"Missing\\\""));

        let err_empty = batch_apply_text_style(
            &ctx,
            json!({
                "documentId": "doc-skip",
                "operations": []
            }),
        )
        .await
        .expect_err("empty operations");
        assert!(err_empty.to_string().contains("between 1 and 500"));
    }

    #[tokio::test]
    async fn apply_paragraph_style_by_text_index_and_range() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-para"))
            .and(query_param("fields", TEXT_SEARCH_BODY_FIELDS))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "body": {
                    "content": [
                        {
                            "paragraph": {
                                "elements": [
                                    { "startIndex": 10, "endIndex": 22, "textRun": { "content": "Section One\n" } }
                                ]
                            }
                        }
                    ]
                }
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-para"))
            .and(query_param("fields", PARAGRAPH_SEARCH_BODY_FIELDS))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "body": {
                    "content": [
                        {
                            "startIndex": 10,
                            "endIndex": 22,
                            "paragraph": {}
                        }
                    ]
                }
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-para:batchUpdate"))
            .and(body_json(json!({
                "requests": [
                    {
                        "updateParagraphStyle": {
                            "range": { "startIndex": 10, "endIndex": 22 },
                            "paragraphStyle": {
                                "alignment": "CENTER",
                                "indentStart": { "magnitude": 18.0, "unit": "PT" },
                                "namedStyleType": "HEADING_2",
                                "keepWithNext": true
                            },
                            "fields": "alignment,indentStart,namedStyleType,keepWithNext"
                        }
                    }
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let out = apply_paragraph_style(
            &ctx,
            json!({
                "documentId": "doc-para",
                "target": { "textToFind": "Section One" },
                "style": {
                    "alignment": "CENTER",
                    "indentStart": 18,
                    "namedStyleType": "HEADING_2",
                    "keepWithNext": true
                }
            }),
        )
        .await
        .expect("paragraph style by text");
        assert_eq!(
            out,
            "Successfully applied paragraph styles (alignment, indentStart, namedStyleType, keepWithNext) to the paragraph."
        );

        // Index within table cell paragraph in tab + suggestMode
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-para-tab"))
            .and(query_param("includeTabsContent", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "tabs": [
                    {
                        "tabProperties": { "tabId": "t.9" },
                        "documentTab": {
                            "body": {
                                "content": [
                                    {
                                        "startIndex": 1,
                                        "endIndex": 20,
                                        "table": {
                                            "tableRows": [
                                                {
                                                    "tableCells": [
                                                        {
                                                            "content": [
                                                                { "startIndex": 4, "endIndex": 12, "paragraph": {} }
                                                            ]
                                                        }
                                                    ]
                                                }
                                            ]
                                        }
                                    }
                                ]
                            }
                        }
                    }
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-para-tab:batchUpdate"))
            .and(body_json(json!({
                "requests": [
                    {
                        "updateParagraphStyle": {
                            "range": { "startIndex": 4, "endIndex": 12, "tabId": "t.9" },
                            "paragraphStyle": {
                                "spaceBelow": { "magnitude": 6.0, "unit": "PT" }
                            },
                            "fields": "spaceBelow"
                        }
                    }
                ],
                "writeControl": { "writeMode": "SUGGEST" }
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "commentUpdateState": "ALL_SAVED",
                "suggestionResponses": []
            })))
            .expect(1)
            .mount(&server)
            .await;

        let out_tab = apply_paragraph_style(
            &ctx,
            json!({
                "documentId": "doc-para-tab",
                "target": { "indexWithinParagraph": 6 },
                "style": { "spaceBelow": 6 },
                "tabId": "t.9",
                "suggestMode": true
            }),
        )
        .await
        .expect("paragraph style in tab cell");
        assert!(out_tab.starts_with(
            "Successfully applied paragraph styles (spaceBelow) to the paragraph in tab t.9 as suggestions."
        ));
        assert!(out_tab.contains("ALL_SAVED"));
    }

    #[tokio::test]
    async fn apply_paragraph_style_validation_and_404() {
        let server = MockServer::start().await;
        let ctx = mock_ctx(&server);

        assert!(apply_paragraph_style(
            &ctx,
            json!({
                "documentId": "doc-1",
                "target": { "startIndex": 5, "endIndex": 3 },
                "style": { "alignment": "START" }
            })
        )
        .await
        .is_err());

        assert!(apply_paragraph_style(
            &ctx,
            json!({
                "documentId": "doc-1",
                "target": { "indexWithinParagraph": 1 },
                "style": {}
            })
        )
        .await
        .is_err());

        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/missing"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "error": { "code": 404, "message": "Not found" }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let err = apply_paragraph_style(
            &ctx,
            json!({
                "documentId": "missing",
                "target": { "indexWithinParagraph": 2 },
                "style": { "alignment": "END" }
            }),
        )
        .await
        .expect_err("404 lookup");
        assert!(err.to_string().contains("Document not found"));
    }

    #[tokio::test]
    async fn update_table_cell_style_happy_tab_validation_and_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-tbl"))
            .and(query_param("fields", TABLE_INDEX_BODY_FIELDS))
            .respond_with(ResponseTemplate::new(200).set_body_json(sample_table_doc()))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-tbl:batchUpdate"))
            .and(body_json(json!({
                "requests": [
                    {
                        "updateTableCellStyle": {
                            "tableRange": {
                                "tableCellLocation": {
                                    "tableStartLocation": { "index": 5 },
                                    "rowIndex": 0,
                                    "columnIndex": 0
                                },
                                "rowSpan": 1,
                                "columnSpan": 2
                            },
                            "tableCellStyle": {
                                "backgroundColor": {
                                    "color": { "rgbColor": { "red": 1.0, "green": 1.0, "blue": 1.0 } }
                                },
                                "contentAlignment": "MIDDLE",
                                "paddingTop": { "magnitude": 4.0, "unit": "PT" },
                                "paddingBottom": { "magnitude": 4.0, "unit": "PT" }
                            },
                            "fields": "backgroundColor,contentAlignment,paddingTop,paddingBottom"
                        }
                    }
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let out = update_table_cell_style(
            &ctx,
            json!({
                "documentId": "doc-tbl",
                "tableId": "table:body:0",
                "rowStart": 0,
                "rowEnd": 0,
                "columnStart": 0,
                "columnEnd": 1,
                "backgroundColor": "#FFF",
                "contentAlignment": "MIDDLE",
                "paddingTopPt": 4,
                "paddingBottomPt": 4
            }),
        )
        .await
        .expect("update_table_cell_style ok");
        assert_eq!(
            out,
            "Successfully updated table cell style (backgroundColor, contentAlignment, paddingTop, paddingBottom) for table:body:0."
        );

        // Validation errors (no HTTP calls)
        assert!(update_table_cell_style(
            &ctx,
            json!({
                "documentId": "doc-tbl",
                "tableId": "table:body:0",
                "rowStart": 1,
                "rowEnd": 0,
                "columnStart": 0,
                "columnEnd": 0,
                "contentAlignment": "TOP"
            })
        )
        .await
        .is_err());

        assert!(update_table_cell_style(
            &ctx,
            json!({
                "documentId": "doc-tbl",
                "tableId": "table:body:0",
                "rowStart": 0,
                "rowEnd": 0,
                "columnStart": 0,
                "columnEnd": 0
            })
        )
        .await
        .is_err());

        // Row out of bounds after GET
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-tbl-oob"))
            .respond_with(ResponseTemplate::new(200).set_body_json(sample_table_doc()))
            .expect(1)
            .mount(&server)
            .await;
        let err_oob = update_table_cell_style(
            &ctx,
            json!({
                "documentId": "doc-tbl-oob",
                "tableId": "table:body:0",
                "rowStart": 0,
                "rowEnd": 2,
                "columnStart": 0,
                "columnEnd": 0,
                "contentAlignment": "BOTTOM"
            }),
        )
        .await
        .expect_err("rowEnd exceeds rowCount");
        assert!(err_oob.to_string().contains("exceeds table row count 2"));
    }

    #[tokio::test]
    async fn update_table_borders_happy_validation_and_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-brd"))
            .and(query_param("includeTabsContent", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(sample_tab_table_doc()))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-brd:batchUpdate"))
            .and(body_json(json!({
                "requests": [
                    {
                        "updateTableCellStyle": {
                            "tableRange": {
                                "tableCellLocation": {
                                    "tableStartLocation": { "index": 12, "tabId": "t.child" },
                                    "rowIndex": 0,
                                    "columnIndex": 0
                                },
                                "rowSpan": 2,
                                "columnSpan": 3
                            },
                            "tableCellStyle": {
                                "borderTop": {
                                    "color": { "color": { "rgbColor": { "red": 0.0, "green": 0.0, "blue": 0.0 } } },
                                    "width": { "magnitude": 1.0, "unit": "PT" },
                                    "dashStyle": "SOLID"
                                },
                                "borderBottom": {
                                    "color": { "color": { "rgbColor": { "red": 0.0, "green": 0.0, "blue": 1.0 } } },
                                    "width": { "magnitude": 2.5, "unit": "PT" },
                                    "dashStyle": "DASH"
                                }
                            },
                            "fields": "borderTop,borderBottom"
                        }
                    }
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let out = update_table_borders(
            &ctx,
            json!({
                "documentId": "doc-brd",
                "tableId": "table:t.child:0",
                "rowStart": 0,
                "rowEnd": 1,
                "columnStart": 0,
                "columnEnd": 2,
                "top": {},
                "bottom": { "color": "#0000FF", "widthPt": 2.5, "dashStyle": "DASHED" },
                "tabId": "t.child"
            }),
        )
        .await
        .expect("update_table_borders ok");
        assert_eq!(
            out,
            "Successfully updated table borders (borderTop, borderBottom) for table:t.child:0."
        );

        assert!(update_table_borders(
            &ctx,
            json!({
                "documentId": "doc-brd",
                "tableId": "table:t.child:0",
                "rowStart": 0,
                "rowEnd": 0,
                "columnStart": 0,
                "columnEnd": 0
            })
        )
        .await
        .is_err());

        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-brd-403"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": { "code": 403, "message": "Forbidden" }
            })))
            .expect(1)
            .mount(&server)
            .await;
        let err = update_table_borders(
            &ctx,
            json!({
                "documentId": "doc-brd-403",
                "tableId": "table:body:0",
                "rowStart": 0,
                "rowEnd": 0,
                "columnStart": 0,
                "columnEnd": 0,
                "left": { "dashStyle": "DOTTED" }
            }),
        )
        .await
        .expect_err("403 mapped");
        assert!(err.to_string().contains("Failed to update table borders"));
    }

    #[tokio::test]
    async fn update_table_column_width_happy_validation_and_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-col"))
            .and(query_param("includeTabsContent", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(sample_tab_table_doc()))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-col:batchUpdate"))
            .and(body_json(json!({
                "requests": [
                    {
                        "updateTableColumnProperties": {
                            "tableStartLocation": { "index": 12, "tabId": "t.child" },
                            "columnIndices": [0, 2],
                            "tableColumnProperties": {
                                "widthType": "FIXED_WIDTH",
                                "width": { "magnitude": 120.0, "unit": "PT" }
                            },
                            "fields": "widthType,width"
                        }
                    }
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let out = update_table_column_width(
            &ctx,
            json!({
                "documentId": "doc-col",
                "tableId": "table:t.child:0",
                "columnIndices": [0, 2],
                "widthPt": 120,
                "tabId": "t.child"
            }),
        )
        .await
        .expect("update_table_column_width ok");
        assert_eq!(
            out,
            "Successfully updated width for 2 column(s) in table:t.child:0."
        );

        assert!(update_table_column_width(
            &ctx,
            json!({
                "documentId": "doc-col",
                "tableId": "table:t.child:0",
                "columnIndices": [],
                "widthPt": 50
            })
        )
        .await
        .is_err());

        assert!(update_table_column_width(
            &ctx,
            json!({
                "documentId": "doc-col",
                "tableId": "table:t.child:0",
                "columnIndices": [0],
                "widthPt": 0.5
            })
        )
        .await
        .is_err());

        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-col-oob"))
            .respond_with(ResponseTemplate::new(200).set_body_json(sample_table_doc()))
            .expect(1)
            .mount(&server)
            .await;
        let err = update_table_column_width(
            &ctx,
            json!({
                "documentId": "doc-col-oob",
                "tableId": "table:body:0",
                "columnIndices": [2],
                "widthPt": 80
            }),
        )
        .await
        .expect_err("column out of bounds");
        assert!(err
            .to_string()
            .contains("exceed table table:body:0 column count 2"));
    }

    #[tokio::test]
    async fn update_table_row_style_happy_pin_only_validation_and_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-row"))
            .respond_with(ResponseTemplate::new(200).set_body_json(sample_table_doc()))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-row:batchUpdate"))
            .and(body_json(json!({
                "requests": [
                    {
                        "updateTableRowStyle": {
                            "tableStartLocation": { "index": 5 },
                            "rowIndices": [0],
                            "tableRowStyle": {
                                "minRowHeight": { "magnitude": 24.0, "unit": "PT" },
                                "preventOverflow": true
                            },
                            "fields": "minRowHeight,preventOverflow"
                        }
                    },
                    {
                        "pinTableHeaderRows": {
                            "tableStartLocation": { "index": 5 },
                            "pinnedHeaderRowsCount": 1
                        }
                    }
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let out = update_table_row_style(
            &ctx,
            json!({
                "documentId": "doc-row",
                "tableId": "table:body:0",
                "rowIndices": [0],
                "minRowHeightPt": 24,
                "preventOverflow": true,
                "pinnedHeaderRowsCount": 1
            }),
        )
        .await
        .expect("update_table_row_style ok");
        assert_eq!(out, "Successfully updated row style for table:body:0.");

        // Pin-only request (no updateTableRowStyle emitted)
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-pin"))
            .respond_with(ResponseTemplate::new(200).set_body_json(sample_table_doc()))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-pin:batchUpdate"))
            .and(body_json(json!({
                "requests": [
                    {
                        "pinTableHeaderRows": {
                            "tableStartLocation": { "index": 5 },
                            "pinnedHeaderRowsCount": 1
                        }
                    }
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let out_pin = update_table_row_style(
            &ctx,
            json!({
                "documentId": "doc-pin",
                "tableId": "table:body:0",
                "rowIndices": [0],
                "pinnedHeaderRowsCount": 1
            }),
        )
        .await
        .expect("pin-only ok");
        assert_eq!(out_pin, "Successfully updated row style for table:body:0.");

        // Validation errors
        assert!(update_table_row_style(
            &ctx,
            json!({
                "documentId": "doc-row",
                "tableId": "table:body:0",
                "rowIndices": [0]
            })
        )
        .await
        .is_err());

        assert!(update_table_row_style(
            &ctx,
            json!({
                "documentId": "doc-row",
                "tableId": "table:body:0",
                "rowIndices": []
            })
        )
        .await
        .is_err());

        // Missing table error
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-no-tbl"))
            .respond_with(ResponseTemplate::new(200).set_body_json(sample_table_doc()))
            .expect(1)
            .mount(&server)
            .await;
        let err_missing = update_table_row_style(
            &ctx,
            json!({
                "documentId": "doc-no-tbl",
                "tableId": "table:body:9",
                "rowIndices": [0],
                "preventOverflow": true
            }),
        )
        .await
        .expect_err("missing table");
        assert!(err_missing.to_string().contains("not found in document"));
    }

    #[tokio::test]
    async fn update_table_borders_maps_dash_style_and_validates_table_bounds() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-brd-dot"))
            .respond_with(ResponseTemplate::new(200).set_body_json(sample_table_doc()))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-brd-dot:batchUpdate"))
            .and(body_json(json!({
                "requests": [
                    {
                        "updateTableCellStyle": {
                            "tableRange": {
                                "tableCellLocation": {
                                    "tableStartLocation": { "index": 5 },
                                    "rowIndex": 0,
                                    "columnIndex": 0
                                },
                                "rowSpan": 1,
                                "columnSpan": 1
                            },
                            "tableCellStyle": {
                                "borderTop": {
                                    "color": { "color": { "rgbColor": { "red": 0.0, "green": 0.0, "blue": 0.0 } } },
                                    "width": { "magnitude": 1.0, "unit": "PT" },
                                    "dashStyle": "DASH"
                                },
                                "borderLeft": {
                                    "color": { "color": { "rgbColor": { "red": 0.0, "green": 0.0, "blue": 0.0 } } },
                                    "width": { "magnitude": 1.0, "unit": "PT" },
                                    "dashStyle": "DOT"
                                }
                            },
                            "fields": "borderTop,borderLeft"
                        }
                    }
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let out = update_table_borders(
            &ctx,
            json!({
                "documentId": "doc-brd-dot",
                "tableId": "table:body:0",
                "rowStart": 0,
                "rowEnd": 0,
                "columnStart": 0,
                "columnEnd": 0,
                "top": { "dashStyle": "DASHED" },
                "left": { "dashStyle": "DOTTED" }
            }),
        )
        .await
        .expect("DASHED/DOTTED map to DASH/DOT");
        assert!(out.contains("borderTop, borderLeft"));

        let err_row = update_table_borders(
            &ctx,
            json!({
                "documentId": "doc-brd-dot",
                "tableId": "table:body:0",
                "rowStart": 0,
                "rowEnd": 5,
                "columnStart": 0,
                "columnEnd": 0,
                "top": { "dashStyle": "SOLID" }
            }),
        )
        .await
        .expect_err("rowEnd out of bounds must fail before POST");
        assert!(err_row.to_string().contains("exceeds table row count 2"));

        let err_col = update_table_borders(
            &ctx,
            json!({
                "documentId": "doc-brd-dot",
                "tableId": "table:body:0",
                "rowStart": 0,
                "rowEnd": 0,
                "columnStart": 0,
                "columnEnd": 2_147_483_647_i64,
                "left": { "dashStyle": "DOTTED" }
            }),
        )
        .await
        .expect_err("columnEnd out of bounds must fail before POST");
        assert!(err_col.to_string().contains("exceeds table column count 2"));
    }

    #[tokio::test]
    async fn find_text_range_builds_full_text_after_sorting_out_of_order_segments() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-ooo"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "body": {
                    "content": [
                        {
                            "paragraph": {
                                "elements": [
                                    { "startIndex": 20, "endIndex": 23, "textRun": { "content": "bar" } },
                                    { "startIndex": 10, "endIndex": 13, "textRun": { "content": "foo" } }
                                ]
                            }
                        }
                    ]
                }
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-ooo:batchUpdate"))
            .and(body_json(json!({
                "requests": [
                    {
                        "updateTextStyle": {
                            "range": { "startIndex": 10, "endIndex": 13 },
                            "textStyle": { "bold": true },
                            "fields": "bold"
                        }
                    }
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let out = apply_text_style(
            &ctx,
            json!({
                "documentId": "doc-ooo",
                "target": { "textToFind": "foo" },
                "style": { "bold": true }
            }),
        )
        .await
        .expect("out-of-order segment search maps to 10-13");
        assert_eq!(
            out,
            "Successfully applied text style (bold) to range 10-13."
        );
    }
}
