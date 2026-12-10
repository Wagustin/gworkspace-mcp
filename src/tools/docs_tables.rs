//! Tools ported in this module: cloneTable, deleteTableRows, getTableStructure, insertTable, insertTableWithData, listDocumentTables, replaceTableRowData, findSectionsByHeading, addTab, renameTab, listTabs.
//!
//! Differences from original TypeScript implementation:
//! - UTF-16 code-unit lengths (`util::u16len`) are used instead of UTF-8 byte lengths for table cell text offsets, header bold ranges, and tab character counts.
//! - `validate_resource_id` is enforced on `documentId` and `sourceDocumentId` before interpolating into Google Docs API URL paths.
//! - Multi-step/multi-batch write operations (`cloneTable`, `insertTableWithData`) report partial writes explicitly when a failure occurs after earlier batches or table insertion have already been applied.
//! - Unknown input arguments are rejected (`#[serde(deny_unknown_fields)]`), and Zod bounds/constraints are validated explicitly.
//! - Transient HTTP retries apply only to GET requests (via `GoogleClient`); POST `batchUpdate` requests never retry.

use std::collections::HashSet;
use std::time::Instant;

use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::auth::Ctx;
use crate::docs_batch::{self, TextStyleOptions};
use crate::error::{Error, Result};
use crate::google::{Api, GoogleClient};
use crate::util;

const TAB_LIST_PROPERTIES: &str = "tabProperties(tabId,title,index,parentTabId)";
const TAB_LIST_CHILD_FIELDS: &str = "childTabs(tabProperties(tabId,title,index,parentTabId),childTabs(tabProperties(tabId,title,index,parentTabId),childTabs(tabProperties(tabId,title,index,parentTabId))))";
const TAB_LIST_FIELDS: &str = "title,tabs(tabProperties(tabId,title,index,parentTabId),childTabs(tabProperties(tabId,title,index,parentTabId),childTabs(tabProperties(tabId,title,index,parentTabId),childTabs(tabProperties(tabId,title,index,parentTabId)))))";
const TAB_LIST_WITH_CONTENT_FIELDS: &str = concat!(
    "title,tabs(tabProperties(tabId,title,index,parentTabId),",
    "documentTab(body(content(paragraph(elements(textRun(content))),table(tableRows(tableCells(content(paragraph(elements(textRun(content)))))))))),",
    "childTabs(tabProperties(tabId,title,index,parentTabId),",
    "documentTab(body(content(paragraph(elements(textRun(content))),table(tableRows(tableCells(content(paragraph(elements(textRun(content)))))))))),",
    "childTabs(tabProperties(tabId,title,index,parentTabId),",
    "documentTab(body(content(paragraph(elements(textRun(content))),table(tableRows(tableCells(content(paragraph(elements(textRun(content)))))))))),",
    "childTabs(tabProperties(tabId,title,index,parentTabId),",
    "documentTab(body(content(paragraph(elements(textRun(content))),table(tableRows(tableCells(content(paragraph(elements(textRun(content))))))))))",
    "))))"
);

const TABLE_CONTENT_BASIC_BODY_FIELDS: &str = "body(content(startIndex,endIndex,table(tableRows(tableCells(startIndex,endIndex,content(paragraph(elements(textRun(content)))))))))";
const TABLE_CONTENT_INDEXED_BODY_FIELDS: &str = "body(content(startIndex,endIndex,table(tableRows(tableCells(startIndex,endIndex,content(startIndex,endIndex,paragraph(elements(startIndex,endIndex,textRun(content)))))))))";
const HEADING_BODY_FIELDS: &str = "body(content(startIndex,endIndex,paragraph(paragraphStyle(namedStyleType),elements(textRun(content))),table(tableRows(tableCells(startIndex,endIndex,content(paragraph(elements(textRun(content)))))))))";
const CLONE_TABLE_SOURCE_BODY_FIELDS: &str = "body(content(startIndex,endIndex,table(rows,columns,tableStyle(tableColumnProperties(width,widthType)),tableRows(startIndex,endIndex,tableRowStyle(minRowHeight,preventOverflow,tableHeader),tableCells(startIndex,endIndex,tableCellStyle(backgroundColor,borderTop(color,width,dashStyle),borderBottom(color,width,dashStyle),borderLeft(color,width,dashStyle),borderRight(color,width,dashStyle),contentAlignment,paddingTop,paddingBottom,paddingLeft,paddingRight,rowSpan,columnSpan),content(paragraph(elements(startIndex,endIndex,textRun(content,textStyle(bold))))))))))";
const CLONE_TABLE_TARGET_BODY_FIELDS: &str = "body(content(startIndex,endIndex,table(rows,columns,tableRows(tableCells(startIndex,endIndex,content(paragraph(elements(startIndex,endIndex,textRun(content)))))))))";

const MAX_INSERT_TABLE_ROWS: usize = 200;
const MAX_TABLE_COLUMNS: usize = 50;
const MAX_HEADING_QUERIES: usize = 50;

fn default_true() -> bool {
    true
}

fn parse_args<T: for<'de> Deserialize<'de>>(args: Value, tool_name: &str) -> Result<T> {
    serde_json::from_value(args)
        .map_err(|e| Error::User(format!("Invalid arguments for {tool_name}: {e}")))
}

fn non_empty_opt(opt: Option<&str>) -> Option<&str> {
    opt.filter(|s| !s.is_empty())
}

fn validate_min_usize(field: &str, value: i64, min: i64) -> Result<usize> {
    if value < min {
        return Err(Error::User(format!("{field} must be an integer >= {min}.")));
    }
    usize::try_from(value).map_err(|_| Error::User(format!("{field} is out of range.")))
}

fn validate_min_u32(field: &str, value: i64, min: i64) -> Result<u32> {
    if value < min {
        return Err(Error::User(format!("{field} must be an integer >= {min}.")));
    }
    u32::try_from(value).map_err(|_| Error::User(format!("{field} exceeds u32 range.")))
}

fn api_error_message(err: &Error) -> String {
    match err {
        Error::Api { message, .. } if !message.is_empty() => message.clone(),
        Error::Api { .. } => "Unknown error".to_string(),
        other => {
            let msg = other.to_string();
            if msg.is_empty() {
                "Unknown error".to_string()
            } else {
                msg
            }
        }
    }
}

fn map_doc_get_error(err: Error, doc_id: &str, action: &str) -> Error {
    match err {
        e @ (Error::User(_) | Error::Auth(_) | Error::NotImplemented(_)) => e,
        Error::Api { status: 404, .. } => {
            Error::User(format!("Document not found (ID: {doc_id})."))
        }
        Error::Api { status: 403, .. } => {
            Error::User(format!("Permission denied for document (ID: {doc_id})."))
        }
        other => Error::User(format!("Failed to {action}: {}", api_error_message(&other))),
    }
}

fn map_doc_action_error(err: Error, action: &str) -> Error {
    match err {
        e @ (Error::User(_) | Error::Auth(_) | Error::NotImplemented(_)) => e,
        other => Error::User(format!("Failed to {action}: {}", api_error_message(&other))),
    }
}

fn to_pretty_json<T: Serialize>(value: &T) -> Result<String> {
    serde_json::to_string_pretty(value)
        .map_err(|e| Error::User(format!("Failed to serialize response: {e}")))
}

fn build_document_get_fields(body_fields: &str, tab_id: Option<&str>) -> String {
    match tab_id {
        Some(tid) if !tid.is_empty() => {
            docs_batch::build_tabs_field_mask(&format!("documentTab({body_fields})"))
        }
        _ => body_fields.to_string(),
    }
}

async fn fetch_document(
    client: &GoogleClient,
    doc_id: &str,
    tab_id: Option<&str>,
    body_fields: &str,
) -> Result<Value> {
    let path = format!("documents/{}", util::seg(doc_id));
    let mut query = Vec::new();
    if tab_id.is_some() {
        query.push(("includeTabsContent", "true".to_string()));
    }
    query.push(("fields", build_document_get_fields(body_fields, tab_id)));
    client.get_json(Api::Docs, &path, &query).await
}

async fn get_document_tab(client: &GoogleClient, doc_id: &str, tab_id: &str) -> Result<()> {
    let path = format!("documents/{}", util::seg(doc_id));
    let query = [
        ("includeTabsContent", "true".to_string()),
        (
            "suggestionsViewMode",
            "PREVIEW_WITHOUT_SUGGESTIONS".to_string(),
        ),
        ("fields", docs_batch::TAB_BODY_END_INDEX_FIELDS.to_string()),
    ];
    let doc = client.get_json(Api::Docs, &path, &query).await?;
    let tab = docs_batch::find_tab_by_id(&doc, tab_id)
        .ok_or_else(|| Error::User(format!("Tab with ID \"{tab_id}\" not found in document.")))?;
    if tab.get("documentTab").filter(|v| !v.is_null()).is_none() {
        return Err(Error::User(format!(
            "Tab \"{tab_id}\" does not have content (may not be a document tab)."
        )));
    }
    Ok(())
}

// --- Structure & Table Helpers ---

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct TableCellInfo {
    row_index: usize,
    column_index: usize,
    start_index: Option<i64>,
    end_index: Option<i64>,
    content_start_index: Option<i64>,
    content_end_index: Option<i64>,
    text: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct TableStructureInfo {
    table_id: String,
    ordinal: usize,
    start_index: Option<i64>,
    end_index: Option<i64>,
    row_count: usize,
    column_count: usize,
    cells: Vec<TableCellInfo>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct TableSummary {
    table_id: String,
    start_index: Option<i64>,
    end_index: Option<i64>,
    row_count: usize,
    column_count: usize,
}

#[derive(Debug, Serialize)]
struct ListTablesOut {
    tables: Vec<TableSummary>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct HeadingSection {
    heading_text: String,
    heading_level: String,
    start_index: Option<i64>,
    end_index: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    table_id_following: Option<String>,
}

#[derive(Debug, Serialize)]
struct FindSectionsOut {
    sections: Vec<HeadingSection>,
}

#[derive(Debug, Clone)]
struct ColumnStyleSnapshot {
    column_index: usize,
    width_pt: Option<f64>,
    width_type: Option<String>,
}

#[derive(Debug, Clone)]
struct RowStyleSnapshot {
    row_index: usize,
    min_row_height_pt: Option<f64>,
    prevent_overflow: Option<bool>,
}

#[derive(Debug, Clone)]
struct CellStyleSnapshot {
    row_index: usize,
    column_index: usize,
    background_color: Option<Value>,
    content_alignment: Option<String>,
    padding_top_pt: Option<f64>,
    padding_bottom_pt: Option<f64>,
    padding_left_pt: Option<f64>,
    padding_right_pt: Option<f64>,
    border_top: Option<Value>,
    border_bottom: Option<Value>,
    border_left: Option<Value>,
    border_right: Option<Value>,
    has_bold_text: bool,
}

#[derive(Debug, Clone)]
struct TableSnapshot {
    row_count: usize,
    column_count: usize,
    data: Vec<Vec<String>>,
    column_styles: Vec<ColumnStyleSnapshot>,
    row_styles: Vec<RowStyleSnapshot>,
    cell_styles: Vec<CellStyleSnapshot>,
    pinned_header_rows_count: usize,
}

fn get_content_source<'a>(doc: &'a Value, tab_id: Option<&str>) -> &'a [Value] {
    if let Some(tid) = tab_id {
        return docs_batch::find_tab_by_id(doc, tid)
            .and_then(|t| t.get("documentTab"))
            .and_then(|dt| dt.get("body"))
            .and_then(|b| b.get("content"))
            .and_then(Value::as_array)
            .map_or(&[], Vec::as_slice);
    }
    if let Some(arr) = doc
        .get("body")
        .and_then(|b| b.get("content"))
        .and_then(Value::as_array)
    {
        return arr.as_slice();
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

fn extract_paragraph_text(paragraph: &Value) -> String {
    let mut text = String::new();
    if let Some(elements) = paragraph.get("elements").and_then(Value::as_array) {
        for element in elements {
            if let Some(s) = element
                .get("textRun")
                .and_then(|tr| tr.get("content"))
                .and_then(Value::as_str)
            {
                text.push_str(s);
            }
        }
    }
    text.trim_end_matches('\n').to_string()
}

fn extract_cell_text(content: &[Value]) -> String {
    let mut parts = Vec::new();
    for element in content {
        if let Some(paragraph) = element.get("paragraph").filter(|v| !v.is_null()) {
            let text = extract_paragraph_text(paragraph);
            if !text.is_empty() {
                parts.push(text);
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
                            let nested = extract_cell_text(cell_content);
                            if !nested.is_empty() {
                                parts.push(nested);
                            }
                        }
                    }
                }
            }
        }
    }
    parts.join("\n").trim().to_string()
}

fn visit_cell_content_range(
    elements: &[Value],
    min_start: &mut Option<i64>,
    max_end: &mut Option<i64>,
) {
    for element in elements {
        if let Some(pe_list) = element
            .get("paragraph")
            .and_then(|p| p.get("elements"))
            .and_then(Value::as_array)
        {
            for pe in pe_list {
                if let Some(start_idx) = pe.get("startIndex").and_then(Value::as_i64) {
                    *min_start = Some(min_start.map_or(start_idx, |cur| cur.min(start_idx)));
                }
                if let Some(end_idx) = pe.get("endIndex").and_then(Value::as_i64) {
                    *max_end = Some(max_end.map_or(end_idx, |cur| cur.max(end_idx)));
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
                            visit_cell_content_range(cell_content, min_start, max_end);
                        }
                    }
                }
            }
        }
    }
}

fn extract_cell_content_range(content: &[Value]) -> (Option<i64>, Option<i64>) {
    let mut min_start = None;
    let mut max_end = None;
    visit_cell_content_range(content, &mut min_start, &mut max_end);
    (min_start, max_end)
}

fn dimension_to_pt(dimension: Option<&Value>) -> Option<f64> {
    let dim = dimension?;
    let unit = dim.get("unit").and_then(Value::as_str)?;
    if unit != "PT" {
        return None;
    }
    let mag = dim.get("magnitude").and_then(Value::as_f64)?;
    if !mag.is_finite() || mag == 0.0 {
        return None;
    }
    Some(mag)
}

fn normalize_cell_style(
    row_index: usize,
    column_index: usize,
    cell: &Value,
) -> Option<CellStyleSnapshot> {
    let style = cell.get("tableCellStyle").filter(|v| !v.is_null());
    let has_bold_text = cell
        .get("content")
        .and_then(Value::as_array)
        .is_some_and(|content| {
            content.iter().any(|element| {
                element
                    .get("paragraph")
                    .and_then(|p| p.get("elements"))
                    .and_then(Value::as_array)
                    .is_some_and(|pes| {
                        pes.iter().any(|pe| {
                            pe.get("textRun")
                                .and_then(|tr| tr.get("textStyle"))
                                .and_then(|ts| ts.get("bold"))
                                .and_then(Value::as_bool)
                                .unwrap_or(false)
                        })
                    })
            })
        });

    if style.is_none() && !has_bold_text {
        return None;
    }

    let content_alignment = style
        .and_then(|s| s.get("contentAlignment"))
        .and_then(Value::as_str)
        .filter(|a| {
            matches!(
                *a,
                "TOP" | "MIDDLE" | "BOTTOM" | "CONTENT_ALIGNMENT_UNSPECIFIED"
            )
        })
        .map(str::to_string);

    let background_color = style
        .and_then(|s| s.get("backgroundColor"))
        .and_then(|bg| bg.get("color"))
        .and_then(|c| c.get("rgbColor"))
        .filter(|v| !v.is_null())
        .cloned();

    Some(CellStyleSnapshot {
        row_index,
        column_index,
        background_color,
        content_alignment,
        padding_top_pt: dimension_to_pt(style.and_then(|s| s.get("paddingTop"))),
        padding_bottom_pt: dimension_to_pt(style.and_then(|s| s.get("paddingBottom"))),
        padding_left_pt: dimension_to_pt(style.and_then(|s| s.get("paddingLeft"))),
        padding_right_pt: dimension_to_pt(style.and_then(|s| s.get("paddingRight"))),
        border_top: style
            .and_then(|s| s.get("borderTop"))
            .filter(|v| !v.is_null())
            .cloned(),
        border_bottom: style
            .and_then(|s| s.get("borderBottom"))
            .filter(|v| !v.is_null())
            .cloned(),
        border_left: style
            .and_then(|s| s.get("borderLeft"))
            .filter(|v| !v.is_null())
            .cloned(),
        border_right: style
            .and_then(|s| s.get("borderRight"))
            .filter(|v| !v.is_null())
            .cloned(),
        has_bold_text,
    })
}

fn extract_document_tables(doc: &Value, tab_id: Option<&str>) -> Vec<TableStructureInfo> {
    let content = get_content_source(doc, tab_id);
    let tab_key = tab_id.unwrap_or("body");
    let mut tables = Vec::new();

    for element in content {
        let Some(rows) = element
            .get("table")
            .and_then(|t| t.get("tableRows"))
            .and_then(Value::as_array)
        else {
            continue;
        };

        let ordinal = tables.len();
        let mut cells = Vec::new();
        let mut column_count = 0usize;

        for (row_index, row) in rows.iter().enumerate() {
            let row_cells = row
                .get("tableCells")
                .and_then(Value::as_array)
                .map_or(&[][..], Vec::as_slice);
            column_count = column_count.max(row_cells.len());

            for (column_index, cell) in row_cells.iter().enumerate() {
                let cell_content = cell
                    .get("content")
                    .and_then(Value::as_array)
                    .map_or(&[][..], Vec::as_slice);
                let (content_start_index, content_end_index) =
                    extract_cell_content_range(cell_content);
                cells.push(TableCellInfo {
                    row_index,
                    column_index,
                    start_index: cell.get("startIndex").and_then(Value::as_i64),
                    end_index: cell.get("endIndex").and_then(Value::as_i64),
                    content_start_index,
                    content_end_index,
                    text: extract_cell_text(cell_content),
                });
            }
        }

        tables.push(TableStructureInfo {
            table_id: format!("table:{tab_key}:{ordinal}"),
            ordinal,
            start_index: element.get("startIndex").and_then(Value::as_i64),
            end_index: element.get("endIndex").and_then(Value::as_i64),
            row_count: rows.len(),
            column_count,
            cells,
        });
    }

    tables
}

fn get_table_by_id(
    doc: &Value,
    table_id: &str,
    tab_id: Option<&str>,
) -> Option<TableStructureInfo> {
    extract_document_tables(doc, tab_id)
        .into_iter()
        .find(|t| t.table_id == table_id)
}

fn extract_table_snapshot(
    doc: &Value,
    table_id: &str,
    tab_id: Option<&str>,
) -> Option<TableSnapshot> {
    let content = get_content_source(doc, tab_id);
    let tab_key = tab_id.unwrap_or("body");
    let mut ordinal = 0usize;

    for element in content {
        let Some(table) = element.get("table").filter(|v| !v.is_null()) else {
            continue;
        };
        let Some(rows) = table.get("tableRows").and_then(Value::as_array) else {
            continue;
        };

        let current_id = format!("table:{tab_key}:{ordinal}");
        ordinal += 1;
        if current_id != table_id {
            continue;
        }

        let mut data = Vec::with_capacity(rows.len());
        let mut row_styles = Vec::new();
        let mut cell_styles = Vec::new();
        let mut pinned_header_rows_count = 0usize;

        for (row_index, row) in rows.iter().enumerate() {
            let mut row_data = Vec::new();
            let row_style = row.get("tableRowStyle").filter(|v| !v.is_null());
            if let Some(rs) = row_style {
                row_styles.push(RowStyleSnapshot {
                    row_index,
                    min_row_height_pt: dimension_to_pt(rs.get("minRowHeight")),
                    prevent_overflow: rs.get("preventOverflow").and_then(Value::as_bool),
                });
            }
            let is_header = row_style
                .and_then(|rs| rs.get("tableHeader"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if is_header && pinned_header_rows_count == row_index {
                pinned_header_rows_count += 1;
            }

            let row_cells = row
                .get("tableCells")
                .and_then(Value::as_array)
                .map_or(&[][..], Vec::as_slice);
            for (column_index, cell) in row_cells.iter().enumerate() {
                let cell_content = cell
                    .get("content")
                    .and_then(Value::as_array)
                    .map_or(&[][..], Vec::as_slice);
                row_data.push(extract_cell_text(cell_content));
                if let Some(cs) = normalize_cell_style(row_index, column_index, cell) {
                    cell_styles.push(cs);
                }
            }
            data.push(row_data);
        }

        let column_styles = table
            .get("tableStyle")
            .and_then(|ts| ts.get("tableColumnProperties"))
            .and_then(Value::as_array)
            .map(|cols| {
                cols.iter()
                    .enumerate()
                    .map(|(column_index, col)| ColumnStyleSnapshot {
                        column_index,
                        width_pt: dimension_to_pt(col.get("width")),
                        width_type: col
                            .get("widthType")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                    })
                    .collect()
            })
            .unwrap_or_default();

        let data_max_cols = data.iter().map(Vec::len).max().unwrap_or(0);
        let row_count = table
            .get("rows")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(data.len());
        let column_count = table
            .get("columns")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(data_max_cols);

        return Some(TableSnapshot {
            row_count,
            column_count,
            data,
            column_styles,
            row_styles,
            cell_styles,
            pinned_header_rows_count,
        });
    }

    None
}

fn find_headings(doc: &Value, headings: &[String], tab_id: Option<&str>) -> Vec<HeadingSection> {
    let content = get_content_source(doc, tab_id);
    let normalized_targets: HashSet<&str> = headings.iter().map(|h| h.trim()).collect();
    let tables = extract_document_tables(doc, tab_id);
    let mut results = Vec::new();
    let mut seen_tables = 0usize;

    for (index, element) in content.iter().enumerate() {
        if element
            .get("table")
            .and_then(|t| t.get("tableRows"))
            .and_then(Value::as_array)
            .is_some()
        {
            seen_tables += 1;
            continue;
        }

        let Some(paragraph) = element.get("paragraph").filter(|v| !v.is_null()) else {
            continue;
        };
        let Some(named_style_type) = paragraph
            .get("paragraphStyle")
            .and_then(|ps| ps.get("namedStyleType"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        if !named_style_type.starts_with("HEADING_") {
            continue;
        }

        let heading_text = extract_paragraph_text(paragraph).trim().to_string();
        if !normalized_targets.contains(heading_text.as_str()) {
            continue;
        }

        let mut table_id_following = None;
        for next_element in &content[index + 1..] {
            if next_element
                .get("table")
                .and_then(|t| t.get("tableRows"))
                .and_then(Value::as_array)
                .is_some()
            {
                table_id_following = tables.get(seen_tables).map(|t| t.table_id.clone());
                break;
            }
            if next_element
                .get("paragraph")
                .and_then(|p| p.get("paragraphStyle"))
                .and_then(|ps| ps.get("namedStyleType"))
                .and_then(Value::as_str)
                .is_some_and(|s| s.starts_with("HEADING_"))
            {
                break;
            }
        }

        results.push(HeadingSection {
            heading_text,
            heading_level: named_style_type.to_string(),
            start_index: element.get("startIndex").and_then(Value::as_i64),
            end_index: element.get("endIndex").and_then(Value::as_i64),
            table_id_following,
        });
    }

    results
}

// --- Table Request Builders ---

fn build_table_start_location(table_start_index: u32, tab_id: Option<&str>) -> Value {
    let mut loc = Map::new();
    loc.insert("index".to_string(), json!(table_start_index));
    if let Some(tid) = non_empty_opt(tab_id) {
        loc.insert("tabId".to_string(), json!(tid));
    }
    Value::Object(loc)
}

fn build_delete_table_row_request(
    table_start_index: u32,
    row_index: usize,
    tab_id: Option<&str>,
) -> Value {
    json!({
        "deleteTableRow": {
            "tableCellLocation": {
                "tableStartLocation": build_table_start_location(table_start_index, tab_id),
                "rowIndex": row_index,
                "columnIndex": 0,
            }
        }
    })
}

fn point_dimension(magnitude: f64) -> Value {
    json!({ "magnitude": magnitude, "unit": "PT" })
}

fn build_table_column_width_request(
    table_start_index: u32,
    column_indices: &[usize],
    width_pt: f64,
    tab_id: Option<&str>,
) -> Value {
    json!({
        "updateTableColumnProperties": {
            "tableStartLocation": build_table_start_location(table_start_index, tab_id),
            "columnIndices": column_indices,
            "tableColumnProperties": {
                "widthType": "FIXED_WIDTH",
                "width": point_dimension(width_pt),
            },
            "fields": "widthType,width",
        }
    })
}

fn build_table_row_style_request(
    table_start_index: u32,
    row_indices: &[usize],
    min_row_height_pt: Option<f64>,
    prevent_overflow: Option<bool>,
    tab_id: Option<&str>,
) -> Option<Value> {
    let mut table_row_style = Map::new();
    let mut fields = Vec::new();
    if let Some(h) = min_row_height_pt {
        table_row_style.insert("minRowHeight".to_string(), point_dimension(h));
        fields.push("minRowHeight");
    }
    if let Some(po) = prevent_overflow {
        table_row_style.insert("preventOverflow".to_string(), json!(po));
        fields.push("preventOverflow");
    }
    if fields.is_empty() {
        return None;
    }
    Some(json!({
        "updateTableRowStyle": {
            "tableStartLocation": build_table_start_location(table_start_index, tab_id),
            "rowIndices": row_indices,
            "tableRowStyle": Value::Object(table_row_style),
            "fields": fields.join(","),
        }
    }))
}

fn build_pin_table_header_rows_request(
    table_start_index: u32,
    pinned_header_rows_count: usize,
    tab_id: Option<&str>,
) -> Value {
    json!({
        "pinTableHeaderRows": {
            "tableStartLocation": build_table_start_location(table_start_index, tab_id),
            "pinnedHeaderRowsCount": pinned_header_rows_count,
        }
    })
}

fn build_table_cell_style_request(
    table_start_index: u32,
    style: &CellStyleSnapshot,
    tab_id: Option<&str>,
) -> Option<Value> {
    let mut table_cell_style = Map::new();
    let mut fields = Vec::new();

    if let Some(ref bg) = style.background_color {
        table_cell_style.insert(
            "backgroundColor".to_string(),
            json!({ "color": { "rgbColor": bg } }),
        );
        fields.push("backgroundColor");
    }
    if let Some(ref align) = style.content_alignment {
        table_cell_style.insert("contentAlignment".to_string(), json!(align));
        fields.push("contentAlignment");
    }
    if let Some(pt) = style.padding_top_pt {
        table_cell_style.insert("paddingTop".to_string(), point_dimension(pt));
        fields.push("paddingTop");
    }
    if let Some(pt) = style.padding_bottom_pt {
        table_cell_style.insert("paddingBottom".to_string(), point_dimension(pt));
        fields.push("paddingBottom");
    }
    if let Some(pt) = style.padding_left_pt {
        table_cell_style.insert("paddingLeft".to_string(), point_dimension(pt));
        fields.push("paddingLeft");
    }
    if let Some(pt) = style.padding_right_pt {
        table_cell_style.insert("paddingRight".to_string(), point_dimension(pt));
        fields.push("paddingRight");
    }
    if let Some(ref b) = style.border_top {
        table_cell_style.insert("borderTop".to_string(), b.clone());
        fields.push("borderTop");
    }
    if let Some(ref b) = style.border_bottom {
        table_cell_style.insert("borderBottom".to_string(), b.clone());
        fields.push("borderBottom");
    }
    if let Some(ref b) = style.border_left {
        table_cell_style.insert("borderLeft".to_string(), b.clone());
        fields.push("borderLeft");
    }
    if let Some(ref b) = style.border_right {
        table_cell_style.insert("borderRight".to_string(), b.clone());
        fields.push("borderRight");
    }

    if fields.is_empty() {
        return None;
    }

    Some(json!({
        "updateTableCellStyle": {
            "tableRange": {
                "tableCellLocation": {
                    "tableStartLocation": build_table_start_location(table_start_index, tab_id),
                    "rowIndex": style.row_index,
                    "columnIndex": style.column_index,
                },
                "rowSpan": 1,
                "columnSpan": 1,
            },
            "tableCellStyle": Value::Object(table_cell_style),
            "fields": fields.join(","),
        }
    }))
}

fn build_insert_table_with_data_requests(
    data: &[Vec<String>],
    index: u32,
    has_header_row: bool,
    tab_id: Option<&str>,
) -> Result<(Vec<Value>, Vec<Value>)> {
    let num_rows = data.len();
    let num_cols = data.iter().map(Vec::len).max().unwrap_or(0);
    if num_rows == 0 || num_cols == 0 {
        return Err(Error::User(
            "Table data must contain at least one non-empty row with at least one cell."
                .to_string(),
        ));
    }

    let num_cols_u32 = u32::try_from(num_cols)
        .map_err(|_| Error::User("Table column count exceeds u32 range.".to_string()))?;

    let mut location = Map::new();
    location.insert("index".to_string(), json!(index));
    if let Some(tid) = non_empty_opt(tab_id) {
        location.insert("tabId".to_string(), json!(tid));
    }

    let mut insert_requests = vec![json!({
        "insertTable": {
            "location": Value::Object(location),
            "rows": num_rows,
            "columns": num_cols,
        }
    })];
    let mut format_requests = Vec::new();
    let mut cumulative_u16_len: u32 = 0;

    for (r, row) in data.iter().enumerate() {
        let r_u32 = u32::try_from(r)
            .map_err(|_| Error::User("Table row index exceeds u32 range.".to_string()))?;
        for c in 0..num_cols {
            let raw_cell_text = row.get(c).map_or("", String::as_str);
            if raw_cell_text.is_empty() {
                continue;
            }
            let cell_text = util::normalize_line_endings(raw_cell_text);
            let c_u32 = u32::try_from(c)
                .map_err(|_| Error::User("Table column index exceeds u32 range.".to_string()))?;

            // Google Docs table layout index formula: T + 4 + r * (1 + 2 * C) + 2 * c
            let row_stride = 1u32
                .checked_add(
                    2u32.checked_mul(num_cols_u32).ok_or_else(|| {
                        Error::User("Table index calculation overflow.".to_string())
                    })?,
                )
                .ok_or_else(|| Error::User("Table index calculation overflow.".to_string()))?;
            let base_cell_index = index
                .checked_add(4)
                .and_then(|v| {
                    r_u32
                        .checked_mul(row_stride)
                        .and_then(|off| v.checked_add(off))
                })
                .and_then(|v| 2u32.checked_mul(c_u32).and_then(|off| v.checked_add(off)))
                .ok_or_else(|| Error::User("Table index calculation overflow.".to_string()))?;
            let adjusted_index = base_cell_index
                .checked_add(cumulative_u16_len)
                .ok_or_else(|| Error::User("Table index calculation overflow.".to_string()))?;

            let mut cell_loc = Map::new();
            cell_loc.insert("index".to_string(), json!(adjusted_index));
            if let Some(tid) = non_empty_opt(tab_id) {
                cell_loc.insert("tabId".to_string(), json!(tid));
            }
            insert_requests.push(json!({
                "insertText": {
                    "location": Value::Object(cell_loc),
                    "text": cell_text.as_ref(),
                }
            }));

            let cell_u16_len = util::u16len(cell_text.as_ref());
            if has_header_row && r == 0 {
                let end_idx = adjusted_index
                    .checked_add(cell_u16_len)
                    .ok_or_else(|| Error::User("Table index calculation overflow.".to_string()))?;
                if let Some(style_req) = docs_batch::build_update_text_style_request(
                    adjusted_index,
                    end_idx,
                    &TextStyleOptions {
                        bold: Some(true),
                        ..Default::default()
                    },
                    non_empty_opt(tab_id),
                )? {
                    format_requests.push(style_req.request);
                }
            }

            cumulative_u16_len = cumulative_u16_len
                .checked_add(cell_u16_len)
                .ok_or_else(|| Error::User("Table text length overflow.".to_string()))?;
        }
    }

    Ok((insert_requests, format_requests))
}

fn build_replace_table_cell_content_requests(
    cell: &TableCellInfo,
    next_value: &str,
    tab_id: Option<&str>,
) -> Result<Vec<Value>> {
    let mut requests = Vec::new();
    let insertion_index = cell
        .content_start_index
        .or(cell.start_index)
        .ok_or_else(|| {
            Error::User(format!(
                "Cell [row={}, col={}] does not have a writable insertion index.",
                cell.row_index, cell.column_index
            ))
        })?;

    let delete_range = if !cell.text.is_empty() {
        match (cell.content_start_index, cell.content_end_index) {
            (Some(cs), Some(ce)) if ce.saturating_sub(1) > cs => Some((cs, ce - 1)),
            _ => None,
        }
    } else {
        None
    };
    if let Some((start, end)) = delete_range {
        let mut range = Map::new();
        range.insert("startIndex".to_string(), json!(start));
        range.insert("endIndex".to_string(), json!(end));
        if let Some(tid) = non_empty_opt(tab_id) {
            range.insert("tabId".to_string(), json!(tid));
        }
        requests.push(json!({
            "deleteContentRange": {
                "range": Value::Object(range),
            }
        }));
    }

    if !next_value.is_empty() {
        let mut location = Map::new();
        location.insert("index".to_string(), json!(insertion_index));
        if let Some(tid) = non_empty_opt(tab_id) {
            location.insert("tabId".to_string(), json!(tid));
        }
        requests.push(json!({
            "insertText": {
                "location": Value::Object(location),
                "text": next_value,
            }
        }));
    }

    Ok(requests)
}

fn build_replace_table_row_requests(
    table: &TableStructureInfo,
    row_index: usize,
    values: &[String],
    tab_id: Option<&str>,
) -> Result<Vec<Value>> {
    if row_index >= table.row_count {
        return Err(Error::User(format!(
            "Row index {row_index} is out of bounds for table {} with {} rows.",
            table.table_id, table.row_count
        )));
    }
    if values.len() > table.column_count {
        return Err(Error::User(format!(
            "Received {} values for table {}, but the table only has {} columns.",
            values.len(),
            table.table_id,
            table.column_count
        )));
    }

    let mut row_cells: Vec<&TableCellInfo> = table
        .cells
        .iter()
        .filter(|c| c.row_index == row_index)
        .collect();
    // Process right-to-left so earlier cell index shifts do not invalidate remaining cells.
    row_cells.sort_by_key(|c| std::cmp::Reverse(c.column_index));

    let mut requests = Vec::new();
    for cell in row_cells {
        let next_val = values.get(cell.column_index).map_or("", String::as_str);
        requests.extend(build_replace_table_cell_content_requests(
            cell, next_val, tab_id,
        )?);
    }
    Ok(requests)
}

/// Runs `requests` in chunks of `MAX_BATCH_UPDATE_REQUESTS`, returning `(api_calls_completed, Result<()>)`
/// so callers know accurately whether any earlier batches were already applied before a failure.
async fn execute_batches_counted(
    client: &GoogleClient,
    doc_id: &str,
    requests: Vec<Value>,
) -> (usize, Result<()>) {
    let mut completed = 0usize;
    let mut iter = requests.into_iter();
    loop {
        let batch: Vec<Value> = iter
            .by_ref()
            .take(docs_batch::MAX_BATCH_UPDATE_REQUESTS)
            .collect();
        if batch.is_empty() {
            break;
        }
        if let Err(err) = docs_batch::execute_batch_update(client, doc_id, batch, false).await {
            return (completed, Err(err));
        }
        completed += 1;
    }
    (completed, Ok(()))
}

// --- Tab Helpers ---

fn get_all_tabs(doc: &Value) -> Vec<&Value> {
    fn collect_tabs<'a>(tabs: &'a [Value], out: &mut Vec<&'a Value>) {
        for tab in tabs {
            out.push(tab);
            if let Some(children) = tab.get("childTabs").and_then(Value::as_array) {
                collect_tabs(children, out);
            }
        }
    }

    let mut all = Vec::new();
    if let Some(tabs) = doc.get("tabs").and_then(Value::as_array) {
        collect_tabs(tabs, &mut all);
    }
    all
}

fn paragraph_u16_len(element: &Value) -> u32 {
    let mut len: u32 = 0;
    if let Some(pe_list) = element
        .get("paragraph")
        .and_then(|p| p.get("elements"))
        .and_then(Value::as_array)
    {
        for pe in pe_list {
            if let Some(s) = pe
                .get("textRun")
                .and_then(|tr| tr.get("content"))
                .and_then(Value::as_str)
            {
                len = len.saturating_add(util::u16len(s));
            }
        }
    }
    len
}

fn get_tab_text_length(document_tab: &Value) -> u32 {
    let mut total: u32 = 0;
    let Some(content) = document_tab
        .get("body")
        .and_then(|b| b.get("content"))
        .and_then(Value::as_array)
    else {
        return 0;
    };

    for element in content {
        total = total.saturating_add(paragraph_u16_len(element));
        if let Some(rows) = element
            .get("table")
            .and_then(|t| t.get("tableRows"))
            .and_then(Value::as_array)
        {
            for row in rows {
                if let Some(cells) = row.get("tableCells").and_then(Value::as_array) {
                    for cell in cells {
                        if let Some(cell_content) = cell.get("content").and_then(Value::as_array) {
                            for cell_el in cell_content {
                                total = total.saturating_add(paragraph_u16_len(cell_el));
                            }
                        }
                    }
                }
            }
        }
    }
    total
}

// --- Tool Argument & Output Structs ---

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct CloneTableArgs {
    document_id: String,
    source_document_id: String,
    source_table_id: String,
    index: i64,
    source_tab_id: Option<String>,
    target_tab_id: Option<String>,
    #[serde(default = "default_true")]
    copy_column_widths: bool,
    #[serde(default = "default_true")]
    copy_row_styles: bool,
    #[serde(default = "default_true")]
    copy_cell_styles: bool,
    #[serde(default = "default_true")]
    copy_pinned_header_rows: bool,
    #[serde(default = "default_true")]
    copy_header_bold: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct DeleteTableRowsArgs {
    document_id: String,
    table_id: String,
    row_start: i64,
    row_count: i64,
    tab_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct GetTableStructureArgs {
    document_id: String,
    table_id: String,
    tab_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct InsertTableArgs {
    document_id: String,
    rows: i64,
    columns: i64,
    index: i64,
    tab_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct InsertTableWithDataArgs {
    document_id: String,
    data: Vec<Vec<String>>,
    index: i64,
    #[serde(default)]
    has_header_row: bool,
    tab_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ListDocumentTablesArgs {
    document_id: String,
    tab_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ReplaceTableRowDataArgs {
    document_id: String,
    table_id: String,
    row_index: i64,
    values: Vec<String>,
    tab_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct FindSectionsByHeadingArgs {
    document_id: String,
    headings: Vec<String>,
    tab_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct AddTabArgs {
    document_id: String,
    title: Option<String>,
    parent_tab_id: Option<String>,
    index: Option<i64>,
    icon_emoji: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct AddTabProperties<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_tab_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    index: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    icon_emoji: Option<&'a str>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct AddTabOut {
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    tab_id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    index: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_tab_id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    nesting_level: Option<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RenameTabArgs {
    document_id: String,
    tab_id: String,
    new_title: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ListTabsArgs {
    document_id: String,
    #[serde(default)]
    include_content: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct TabEntryOut {
    id: Value,
    title: Value,
    index: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_tab_id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    character_count: Option<u32>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ListTabsOut {
    document_title: String,
    tabs: Vec<TabEntryOut>,
}

// --- Public Tool Implementations ---

pub async fn clone_table(ctx: &Ctx, args: Value) -> Result<String> {
    let args: CloneTableArgs = parse_args(args, "cloneTable")?;
    util::validate_resource_id("documentId", &args.document_id)?;
    if args.source_document_id.is_empty() {
        return Err(Error::User(
            "sourceDocumentId must contain at least 1 character.".to_string(),
        ));
    }
    util::validate_resource_id("sourceDocumentId", &args.source_document_id)?;
    if args.source_table_id.is_empty() {
        return Err(Error::User(
            "sourceTableId must contain at least 1 character.".to_string(),
        ));
    }
    let index = validate_min_u32("index", args.index, 1)?;
    let source_tab_id = non_empty_opt(args.source_tab_id.as_deref());
    let target_tab_id = non_empty_opt(args.target_tab_id.as_deref());

    let client = ctx.client().await?;
    let source_doc = fetch_document(
        client,
        &args.source_document_id,
        source_tab_id,
        CLONE_TABLE_SOURCE_BODY_FIELDS,
    )
    .await
    .map_err(|e| map_doc_action_error(e, "clone table"))?;

    let snapshot = extract_table_snapshot(&source_doc, &args.source_table_id, source_tab_id)
        .ok_or_else(|| {
            Error::User(format!(
                "Source table \"{}\" was not found in source document {}.",
                args.source_table_id, args.source_document_id
            ))
        })?;

    if snapshot.row_count == 0 || snapshot.column_count == 0 {
        return Err(Error::User(format!(
            "Source table \"{}\" is empty and cannot be cloned.",
            args.source_table_id
        )));
    }

    if let Some(tid) = target_tab_id {
        get_document_tab(client, &args.document_id, tid)
            .await
            .map_err(|e| map_doc_action_error(e, "clone table"))?;
    }

    let (insert_requests, _) =
        build_insert_table_with_data_requests(&snapshot.data, index, false, target_tab_id)?;
    let (insert_batches, insert_res) =
        execute_batches_counted(client, &args.document_id, insert_requests).await;
    if let Err(err) = insert_res {
        let wrapped = map_doc_action_error(err, "clone table");
        if insert_batches > 0 {
            return Err(Error::User(format!(
                "Partial write in document {}: {insert_batches} batchUpdate batch(es) already inserted cloned table structure/text at index {index}, then inserting remaining cell data failed: {wrapped}",
                args.document_id
            )));
        }
        return Err(wrapped);
    }

    let target_doc = fetch_document(
        client,
        &args.document_id,
        target_tab_id,
        CLONE_TABLE_TARGET_BODY_FIELDS,
    )
    .await
    .map_err(|err| {
        let base = map_doc_action_error(err, "clone table");
        Error::User(format!(
            "Cloned table and cell data were already inserted into document {} at index {index}, but re-fetching the document for style copying failed: {base}",
            args.document_id
        ))
    })?;

    let mut matching_tables: Vec<TableStructureInfo> =
        extract_document_tables(&target_doc, target_tab_id)
            .into_iter()
            .filter(|t| {
                t.start_index.is_some_and(|s| s >= i64::from(index))
                    && t.row_count == snapshot.row_count
                    && t.column_count == snapshot.column_count
            })
            .collect();
    matching_tables.sort_by_key(|t| t.start_index.unwrap_or(i64::MAX));

    let target_table = matching_tables.first().ok_or_else(|| {
        Error::User(
            "Cloned target table was inserted, but could not be re-located safely for style copying."
                .to_string(),
        )
    })?;
    let target_start_index = target_table
        .start_index
        .and_then(|s| u32::try_from(s).ok())
        .ok_or_else(|| {
            Error::User(
                "Cloned target table was inserted, but could not be re-located safely for style copying."
                    .to_string(),
            )
        })?;

    let style_requests = build_clone_style_requests(
        &args,
        &snapshot,
        target_table,
        target_start_index,
        target_tab_id,
    )?;

    if !style_requests.is_empty() {
        let (style_batches, style_res) =
            execute_batches_counted(client, &args.document_id, style_requests).await;
        if let Err(err) = style_res {
            let base = map_doc_action_error(err, "clone table");
            return Err(Error::User(format!(
                "Cloned table and cell data were already inserted into document {} at index {index} ({style_batches} style batch(es) applied), but applying styles failed: {base}",
                args.document_id
            )));
        }
    }

    Ok(format!(
        "Successfully cloned {} into {} at index {index}.",
        args.source_table_id, args.document_id
    ))
}

fn build_clone_style_requests(
    args: &CloneTableArgs,
    snapshot: &TableSnapshot,
    target_table: &TableStructureInfo,
    target_start_index: u32,
    target_tab_id: Option<&str>,
) -> Result<Vec<Value>> {
    let mut style_requests = Vec::new();

    if args.copy_column_widths {
        for col in &snapshot.column_styles {
            if col.width_type.as_deref() != Some("FIXED_WIDTH") {
                continue;
            }
            let Some(width_pt) = col.width_pt else {
                continue;
            };
            style_requests.push(build_table_column_width_request(
                target_start_index,
                &[col.column_index],
                width_pt,
                target_tab_id,
            ));
        }
    }

    if args.copy_row_styles {
        for row in &snapshot.row_styles {
            if let Some(req) = build_table_row_style_request(
                target_start_index,
                &[row.row_index],
                row.min_row_height_pt,
                row.prevent_overflow,
                target_tab_id,
            ) {
                style_requests.push(req);
            }
        }
    }

    if args.copy_pinned_header_rows && snapshot.pinned_header_rows_count > 0 {
        style_requests.push(build_pin_table_header_rows_request(
            target_start_index,
            snapshot.pinned_header_rows_count,
            target_tab_id,
        ));
    }

    if args.copy_cell_styles {
        for cs in &snapshot.cell_styles {
            if let Some(req) = build_table_cell_style_request(target_start_index, cs, target_tab_id)
            {
                style_requests.push(req);
            }
        }
    }

    if args.copy_header_bold {
        for cs in &snapshot.cell_styles {
            if !cs.has_bold_text {
                continue;
            }
            let Some(target_cell) = target_table
                .cells
                .iter()
                .find(|c| c.row_index == cs.row_index && c.column_index == cs.column_index)
            else {
                continue;
            };
            let Some(csi) = target_cell
                .content_start_index
                .filter(|&v| v > 0)
                .and_then(|v| u32::try_from(v).ok())
            else {
                continue;
            };
            let target_text = snapshot
                .data
                .get(cs.row_index)
                .and_then(|r| r.get(cs.column_index))
                .map_or("", String::as_str);
            if target_text.is_empty() {
                continue;
            }
            let end_idx = csi
                .checked_add(util::u16len(target_text))
                .ok_or_else(|| Error::User("Table text length overflow.".to_string()))?;
            if let Some(style_req) = docs_batch::build_update_text_style_request(
                csi,
                end_idx,
                &TextStyleOptions {
                    bold: Some(true),
                    ..Default::default()
                },
                target_tab_id,
            )? {
                style_requests.push(style_req.request);
            }
        }
    }

    Ok(style_requests)
}

pub async fn delete_table_rows(ctx: &Ctx, args: Value) -> Result<String> {
    let args: DeleteTableRowsArgs = parse_args(args, "deleteTableRows")?;
    util::validate_resource_id("documentId", &args.document_id)?;
    if args.table_id.is_empty() {
        return Err(Error::User(
            "tableId must contain at least 1 character.".to_string(),
        ));
    }
    let row_start = validate_min_usize("rowStart", args.row_start, 0)?;
    let row_count = validate_min_usize("rowCount", args.row_count, 1)?;
    let tab_id = non_empty_opt(args.tab_id.as_deref());

    let client = ctx.client().await?;
    let doc = fetch_document(
        client,
        &args.document_id,
        tab_id,
        TABLE_CONTENT_BASIC_BODY_FIELDS,
    )
    .await
    .map_err(|e| map_doc_get_error(e, &args.document_id, "delete table rows"))?;

    let table = get_table_by_id(&doc, &args.table_id, tab_id).ok_or_else(|| {
        Error::User(format!(
            "Table \"{}\" not found in document.",
            args.table_id
        ))
    })?;
    let start_index = table
        .start_index
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(|| {
            Error::User(format!(
                "Table \"{}\" does not expose a valid table start index.",
                args.table_id
            ))
        })?;

    let row_end_exclusive = row_start
        .checked_add(row_count)
        .ok_or_else(|| Error::User("rowStart + rowCount overflows.".to_string()))?;
    if row_end_exclusive > table.row_count {
        return Err(Error::User(format!(
            "Requested rows {row_start}-{} exceed table {} row count {}.",
            row_end_exclusive - 1,
            args.table_id,
            table.row_count
        )));
    }

    let mut requests = Vec::with_capacity(row_count);
    for row_index in (row_start..row_end_exclusive).rev() {
        requests.push(build_delete_table_row_request(
            start_index,
            row_index,
            tab_id,
        ));
    }

    docs_batch::execute_batch_update(client, &args.document_id, requests, false)
        .await
        .map_err(|e| map_doc_get_error(e, &args.document_id, "delete table rows"))?;

    Ok(format!(
        "Successfully deleted {row_count} row(s) from table {}.",
        args.table_id
    ))
}

pub async fn get_table_structure(ctx: &Ctx, args: Value) -> Result<String> {
    let args: GetTableStructureArgs = parse_args(args, "getTableStructure")?;
    util::validate_resource_id("documentId", &args.document_id)?;
    if args.table_id.is_empty() {
        return Err(Error::User(
            "tableId must contain at least 1 character.".to_string(),
        ));
    }
    let tab_id = non_empty_opt(args.tab_id.as_deref());

    let client = ctx.client().await?;
    let doc = fetch_document(
        client,
        &args.document_id,
        tab_id,
        TABLE_CONTENT_INDEXED_BODY_FIELDS,
    )
    .await
    .map_err(|e| map_doc_get_error(e, &args.document_id, "get table structure"))?;

    let table = get_table_by_id(&doc, &args.table_id, tab_id).ok_or_else(|| {
        Error::User(format!(
            "Table \"{}\" not found in document.",
            args.table_id
        ))
    })?;

    to_pretty_json(&table)
}

pub async fn insert_table(ctx: &Ctx, args: Value) -> Result<String> {
    let args: InsertTableArgs = parse_args(args, "insertTable")?;
    util::validate_resource_id("documentId", &args.document_id)?;
    let rows = validate_min_u32("rows", args.rows, 1)?;
    let columns = validate_min_u32("columns", args.columns, 1)?;
    let index = validate_min_u32("index", args.index, 1)?;
    let tab_id = non_empty_opt(args.tab_id.as_deref());

    let client = ctx.client().await?;
    if let Some(tid) = tab_id {
        get_document_tab(client, &args.document_id, tid)
            .await
            .map_err(|e| map_doc_action_error(e, "insert table"))?;
    }

    let mut location = Map::new();
    location.insert("index".to_string(), json!(index));
    if let Some(tid) = tab_id {
        location.insert("tabId".to_string(), json!(tid));
    }
    let request = json!({
        "insertTable": {
            "location": Value::Object(location),
            "rows": rows,
            "columns": columns,
        }
    });

    docs_batch::execute_batch_update(client, &args.document_id, vec![request], false)
        .await
        .map_err(|e| map_doc_action_error(e, "insert table"))?;

    let tab_suffix = tab_id.map_or_else(String::new, |tid| format!(" in tab {tid}"));
    Ok(format!(
        "Successfully inserted a {rows}x{columns} table at index {index}{tab_suffix}."
    ))
}

pub async fn insert_table_with_data(ctx: &Ctx, args: Value) -> Result<String> {
    let args: InsertTableWithDataArgs = parse_args(args, "insertTableWithData")?;
    util::validate_resource_id("documentId", &args.document_id)?;
    if args.data.is_empty() || args.data.len() > MAX_INSERT_TABLE_ROWS {
        return Err(Error::User(format!(
            "data must contain between 1 and {MAX_INSERT_TABLE_ROWS} rows."
        )));
    }
    for (i, row) in args.data.iter().enumerate() {
        if row.len() > MAX_TABLE_COLUMNS {
            return Err(Error::User(format!(
                "Row {i} has {} columns, exceeding maximum {MAX_TABLE_COLUMNS}.",
                row.len()
            )));
        }
    }
    let index = validate_min_u32("index", args.index, 1)?;
    let tab_id = non_empty_opt(args.tab_id.as_deref());

    let num_rows = args.data.len();
    let num_cols = args.data.iter().map(Vec::len).max().unwrap_or(0);
    let (insert_requests, format_requests) =
        build_insert_table_with_data_requests(&args.data, index, args.has_header_row, tab_id)?;
    let total_requests = insert_requests.len() + format_requests.len();

    let client = ctx.client().await?;
    if let Some(tid) = tab_id {
        get_document_tab(client, &args.document_id, tid)
            .await
            .map_err(|e| map_doc_action_error(e, "insert table with data"))?;
    }

    let start = Instant::now();
    let (insert_calls, insert_res) =
        execute_batches_counted(client, &args.document_id, insert_requests).await;
    if let Err(err) = insert_res {
        let base = map_doc_action_error(err, "insert table with data");
        if insert_calls > 0 {
            return Err(Error::User(format!(
                "Partial write in document {}: {insert_calls} batchUpdate batch(es) already applied (table and partial cell text inserted at index {index}), then remaining inserts failed: {base}",
                args.document_id
            )));
        }
        return Err(base);
    }

    let (format_calls, format_res) =
        execute_batches_counted(client, &args.document_id, format_requests).await;
    if let Err(err) = format_res {
        let base = map_doc_action_error(err, "insert table with data");
        return Err(Error::User(format!(
            "Table and cell data were already inserted into document {} at index {index} ({format_calls} formatting batch(es) applied), then applying header bold formatting failed: {base}",
            args.document_id
        )));
    }

    let total_api_calls = insert_calls + format_calls;
    let total_elapsed_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    let tab_suffix = tab_id.map_or_else(String::new, |tid| format!(" in tab {tid}"));
    let header_note = if args.has_header_row {
        "Header row bolded. "
    } else {
        ""
    };

    Ok(format!(
        "Successfully inserted a {num_rows}x{num_cols} table with data at index {index}{tab_suffix}. {header_note}({total_requests} requests in {total_api_calls} API calls, {total_elapsed_ms}ms)"
    ))
}

pub async fn list_document_tables(ctx: &Ctx, args: Value) -> Result<String> {
    let args: ListDocumentTablesArgs = parse_args(args, "listDocumentTables")?;
    util::validate_resource_id("documentId", &args.document_id)?;
    let tab_id = non_empty_opt(args.tab_id.as_deref());

    let client = ctx.client().await?;
    let doc = fetch_document(
        client,
        &args.document_id,
        tab_id,
        TABLE_CONTENT_BASIC_BODY_FIELDS,
    )
    .await
    .map_err(|e| map_doc_get_error(e, &args.document_id, "list document tables"))?;

    let tables = extract_document_tables(&doc, tab_id)
        .into_iter()
        .map(|t| TableSummary {
            table_id: t.table_id,
            start_index: t.start_index,
            end_index: t.end_index,
            row_count: t.row_count,
            column_count: t.column_count,
        })
        .collect();

    to_pretty_json(&ListTablesOut { tables })
}

pub async fn replace_table_row_data(ctx: &Ctx, args: Value) -> Result<String> {
    let args: ReplaceTableRowDataArgs = parse_args(args, "replaceTableRowData")?;
    util::validate_resource_id("documentId", &args.document_id)?;
    if args.table_id.is_empty() {
        return Err(Error::User(
            "tableId must contain at least 1 character.".to_string(),
        ));
    }
    let row_index = validate_min_usize("rowIndex", args.row_index, 0)?;
    if args.values.len() > MAX_TABLE_COLUMNS {
        return Err(Error::User(format!(
            "values must contain at most {MAX_TABLE_COLUMNS} items (got {}).",
            args.values.len()
        )));
    }
    let tab_id = non_empty_opt(args.tab_id.as_deref());

    let client = ctx.client().await?;
    let doc = fetch_document(
        client,
        &args.document_id,
        tab_id,
        TABLE_CONTENT_INDEXED_BODY_FIELDS,
    )
    .await
    .map_err(|e| map_doc_get_error(e, &args.document_id, "replace table row data"))?;

    let table = get_table_by_id(&doc, &args.table_id, tab_id).ok_or_else(|| {
        Error::User(format!(
            "Table \"{}\" not found in document.",
            args.table_id
        ))
    })?;

    let requests = build_replace_table_row_requests(&table, row_index, &args.values, tab_id)?;
    if !requests.is_empty() {
        docs_batch::execute_batch_update(client, &args.document_id, requests, false)
            .await
            .map_err(|e| map_doc_get_error(e, &args.document_id, "replace table row data"))?;
    }

    Ok(format!(
        "Successfully replaced row {row_index} in table {}.",
        args.table_id
    ))
}

pub async fn find_sections_by_heading(ctx: &Ctx, args: Value) -> Result<String> {
    let args: FindSectionsByHeadingArgs = parse_args(args, "findSectionsByHeading")?;
    util::validate_resource_id("documentId", &args.document_id)?;
    if args.headings.is_empty() || args.headings.len() > MAX_HEADING_QUERIES {
        return Err(Error::User(format!(
            "headings must contain between 1 and {MAX_HEADING_QUERIES} items."
        )));
    }
    for heading in &args.headings {
        if heading.is_empty() {
            return Err(Error::User(
                "Each heading in headings must contain at least 1 character.".to_string(),
            ));
        }
    }
    let tab_id = non_empty_opt(args.tab_id.as_deref());

    let client = ctx.client().await?;
    let doc = fetch_document(client, &args.document_id, tab_id, HEADING_BODY_FIELDS)
        .await
        .map_err(|e| map_doc_get_error(e, &args.document_id, "find sections by heading"))?;

    let sections = find_headings(&doc, &args.headings, tab_id);
    to_pretty_json(&FindSectionsOut { sections })
}

pub async fn add_tab(ctx: &Ctx, args: Value) -> Result<String> {
    let args: AddTabArgs = parse_args(args, "addTab")?;
    util::validate_resource_id("documentId", &args.document_id)?;
    if args.index.is_some_and(|idx| idx < 0) {
        return Err(Error::User("index must be an integer >= 0.".to_string()));
    }
    let parent_tab_id = non_empty_opt(args.parent_tab_id.as_deref());

    let client = ctx.client().await?;
    if let Some(pid) = parent_tab_id {
        get_document_tab(client, &args.document_id, pid)
            .await
            .map_err(|e| map_doc_get_error(e, &args.document_id, "add tab"))?;
    }

    let tab_properties = AddTabProperties {
        title: args.title.as_deref(),
        parent_tab_id,
        index: args.index,
        icon_emoji: args.icon_emoji.as_deref(),
    };
    let path = format!("documents/{}:batchUpdate", util::seg(&args.document_id));
    let body = json!({
        "requests": [
            {
                "addDocumentTab": {
                    "tabProperties": tab_properties,
                }
            }
        ]
    });

    let response = client
        .send_json(Method::POST, Api::Docs, &path, &[], Some(&body))
        .await
        .map_err(|e| map_doc_get_error(e, &args.document_id, "add tab"))?;

    let new_tab_props = response
        .get("replies")
        .and_then(Value::as_array)
        .and_then(|r| r.first())
        .and_then(|r| r.get("addDocumentTab"))
        .and_then(|a| a.get("tabProperties"))
        .filter(|v| v.is_object());

    if let Some(props) = new_tab_props {
        let title_str = props
            .get("title")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("(untitled)");
        let out = AddTabOut {
            message: format!("Successfully added new tab \"{title_str}\""),
            tab_id: props.get("tabId").filter(|v| !v.is_null()).cloned(),
            title: props.get("title").filter(|v| !v.is_null()).cloned(),
            index: props.get("index").filter(|v| !v.is_null()).cloned(),
            parent_tab_id: props.get("parentTabId").filter(|v| !v.is_null()).cloned(),
            nesting_level: props.get("nestingLevel").filter(|v| !v.is_null()).cloned(),
        };
        return to_pretty_json(&out);
    }

    Ok("Tab created successfully, but could not retrieve the new tab details.".to_string())
}

pub async fn rename_tab(ctx: &Ctx, args: Value) -> Result<String> {
    let args: RenameTabArgs = parse_args(args, "renameTab")?;
    util::validate_resource_id("documentId", &args.document_id)?;
    if args.new_title.is_empty() {
        return Err(Error::User(
            "newTitle must contain at least 1 character.".to_string(),
        ));
    }

    let client = ctx.client().await?;
    get_document_tab(client, &args.document_id, &args.tab_id)
        .await
        .map_err(|e| map_doc_get_error(e, &args.document_id, "rename tab"))?;

    let request = json!({
        "updateDocumentTabProperties": {
            "tabProperties": {
                "tabId": args.tab_id,
                "title": args.new_title,
            },
            "fields": "title",
        }
    });

    docs_batch::execute_batch_update(client, &args.document_id, vec![request], false)
        .await
        .map_err(|e| map_doc_get_error(e, &args.document_id, "rename tab"))?;

    Ok(format!(
        "Successfully renamed tab \"{}\" to \"{}\".",
        args.tab_id, args.new_title
    ))
}

pub async fn list_tabs(ctx: &Ctx, args: Value) -> Result<String> {
    let args: ListTabsArgs = parse_args(args, "listTabs")?;
    util::validate_resource_id("documentId", &args.document_id)?;

    let client = ctx.client().await?;
    let path = format!("documents/{}", util::seg(&args.document_id));
    let fields = if args.include_content {
        TAB_LIST_WITH_CONTENT_FIELDS
    } else {
        TAB_LIST_FIELDS
    };
    let query = [
        ("includeTabsContent", "true".to_string()),
        ("fields", fields.to_string()),
    ];

    let doc = client
        .get_json(Api::Docs, &path, &query)
        .await
        .map_err(|e| map_doc_get_error(e, &args.document_id, "list tabs"))?;

    let document_title = doc
        .get("title")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("Untitled Document")
        .to_string();

    let tabs = get_all_tabs(&doc)
        .into_iter()
        .map(|tab| {
            let props = tab.get("tabProperties");
            let id = props
                .and_then(|tp| tp.get("tabId"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map_or(Value::Null, |s| Value::String(s.to_string()));
            let title = props
                .and_then(|tp| tp.get("title"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map_or(Value::Null, |s| Value::String(s.to_string()));
            let index = props
                .and_then(|tp| tp.get("index"))
                .filter(|v| !v.is_null())
                .cloned()
                .unwrap_or(Value::Null);
            let parent_tab_id = props
                .and_then(|tp| tp.get("parentTabId"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|s| Value::String(s.to_string()));
            let character_count = if args.include_content {
                tab.get("documentTab")
                    .filter(|v| !v.is_null())
                    .map(get_tab_text_length)
            } else {
                None
            };

            TabEntryOut {
                id,
                title,
                index,
                parent_tab_id,
                character_count,
            }
        })
        .collect();

    // Keep TAB_LIST_CHILD_FIELDS aligned with TAB_LIST_FIELDS definition.
    let _ = TAB_LIST_PROPERTIES;
    let _ = TAB_LIST_CHILD_FIELDS;

    to_pretty_json(&ListTabsOut {
        document_title,
        tabs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::google::Endpoints;
    use wiremock::matchers::{body_json, method, path, query_param, query_param_is_missing};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn mock_ctx(server: &MockServer) -> Ctx {
        Ctx::with_token(Endpoints::mock(&server.uri()), "test-token")
    }

    #[test]
    fn tab_field_masks_match_expected() {
        let content_mask = "documentTab(body(content(paragraph(elements(textRun(content))),table(tableRows(tableCells(content(paragraph(elements(textRun(content))))))))))";
        let leaf_child = format!("childTabs({TAB_LIST_PROPERTIES},{content_mask})");
        let mid_child = format!("childTabs({TAB_LIST_PROPERTIES},{content_mask},{leaf_child})");
        let top_child = format!("childTabs({TAB_LIST_PROPERTIES},{content_mask},{mid_child})");
        assert_eq!(
            TAB_LIST_FIELDS,
            format!("title,tabs({TAB_LIST_PROPERTIES},{TAB_LIST_CHILD_FIELDS})")
        );
        assert_eq!(
            TAB_LIST_WITH_CONTENT_FIELDS,
            format!("title,tabs({TAB_LIST_PROPERTIES},{content_mask},{top_child})")
        );
        assert_eq!(
            build_document_get_fields(TABLE_CONTENT_BASIC_BODY_FIELDS, None),
            TABLE_CONTENT_BASIC_BODY_FIELDS
        );
        assert_eq!(
            build_document_get_fields(TABLE_CONTENT_BASIC_BODY_FIELDS, Some("t.1")),
            docs_batch::build_tabs_field_mask(&format!(
                "documentTab({TABLE_CONTENT_BASIC_BODY_FIELDS})"
            ))
        );
    }

    #[tokio::test]
    async fn insert_table_happy_path_with_and_without_tab() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-1:batchUpdate"))
            .and(body_json(json!({
                "requests": [{
                    "insertTable": {
                        "location": { "index": 5 },
                        "rows": 3,
                        "columns": 4
                    }
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let out = insert_table(
            &ctx,
            json!({ "documentId": "doc-1", "rows": 3, "columns": 4, "index": 5 }),
        )
        .await
        .expect("insert_table body");
        assert_eq!(out, "Successfully inserted a 3x4 table at index 5.");

        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-2"))
            .and(query_param("includeTabsContent", "true"))
            .and(query_param(
                "suggestionsViewMode",
                "PREVIEW_WITHOUT_SUGGESTIONS",
            ))
            .and(query_param("fields", docs_batch::TAB_BODY_END_INDEX_FIELDS))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "tabs": [{
                    "tabProperties": { "tabId": "t.9" },
                    "documentTab": { "body": { "content": [{ "endIndex": 2 }] } }
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-2:batchUpdate"))
            .and(body_json(json!({
                "requests": [{
                    "insertTable": {
                        "location": { "index": 1, "tabId": "t.9" },
                        "rows": 2,
                        "columns": 2
                    }
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let out_tab = insert_table(
            &ctx,
            json!({ "documentId": "doc-2", "rows": 2, "columns": 2, "index": 1, "tabId": "t.9" }),
        )
        .await
        .expect("insert_table tab");
        assert_eq!(
            out_tab,
            "Successfully inserted a 2x2 table at index 1 in tab t.9."
        );
    }

    #[tokio::test]
    async fn insert_table_validation_and_error_mapping() {
        let server = MockServer::start().await;
        let ctx = mock_ctx(&server);

        for bad in ["", ".", ".."] {
            assert!(matches!(
                insert_table(
                    &ctx,
                    json!({ "documentId": bad, "rows": 1, "columns": 1, "index": 1 })
                )
                .await
                .unwrap_err(),
                Error::User(_)
            ));
        }
        assert!(matches!(
            insert_table(
                &ctx,
                json!({ "documentId": "d", "rows": 0, "columns": 2, "index": 1 })
            )
            .await
            .unwrap_err(),
            Error::User(_)
        ));
        assert!(matches!(
            insert_table(
                &ctx,
                json!({ "documentId": "d", "rows": 2, "columns": 2, "index": 0 })
            )
            .await
            .unwrap_err(),
            Error::User(_)
        ));
        assert!(matches!(
            insert_table(
                &ctx,
                json!({ "documentId": "d", "rows": 2, "columns": 2, "index": 1, "extra": 1 })
            )
            .await
            .unwrap_err(),
            Error::User(_)
        ));

        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/missing:batchUpdate"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "error": { "code": 404, "message": "Not found" }
            })))
            .expect(1)
            .mount(&server)
            .await;
        let err = insert_table(
            &ctx,
            json!({ "documentId": "missing", "rows": 1, "columns": 1, "index": 1 }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Document not found (ID: missing). Check the ID."
        );
    }

    #[tokio::test]
    async fn insert_table_with_data_utf16_ragged_padding_and_header_bold() {
        let server = MockServer::start().await;
        // Row 0: ["🚀", "Café"] (ragged, col count = 3 -> padded with "")
        // Row 1: ["A", "日本語", "Z"]
        // Table at index 1, num_cols = 3, row_stride = 1 + 2*3 = 7
        // (0,0): 1 + 4 + 0 + 0 = 5, "🚀" has u16len = 2 -> cumulative = 2
        // (0,1): 1 + 4 + 0 + 2 + 2 = 9, "Café" has u16len = 4 -> cumulative = 6
        // (0,2): "" skipped
        // (1,0): 1 + 4 + 7 + 0 + 6 = 18, "A" has u16len = 1 -> cumulative = 7
        // (1,1): 1 + 4 + 7 + 2 + 7 = 21, "日本語" has u16len = 3 -> cumulative = 10
        // (1,2): 1 + 4 + 7 + 4 + 10 = 26, "Z" has u16len = 1
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-u16:batchUpdate"))
            .and(body_json(json!({
                "requests": [
                    { "insertTable": { "location": { "index": 1 }, "rows": 2, "columns": 3 } },
                    { "insertText": { "location": { "index": 5 }, "text": "🚀" } },
                    { "insertText": { "location": { "index": 9 }, "text": "Café" } },
                    { "insertText": { "location": { "index": 18 }, "text": "A" } },
                    { "insertText": { "location": { "index": 21 }, "text": "日本語" } },
                    { "insertText": { "location": { "index": 26 }, "text": "Z" } }
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-u16:batchUpdate"))
            .and(body_json(json!({
                "requests": [
                    {
                        "updateTextStyle": {
                            "range": { "startIndex": 5, "endIndex": 7 },
                            "textStyle": { "bold": true },
                            "fields": "bold"
                        }
                    },
                    {
                        "updateTextStyle": {
                            "range": { "startIndex": 9, "endIndex": 13 },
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
        let out = insert_table_with_data(
            &ctx,
            json!({
                "documentId": "doc-u16",
                "data": [["🚀", "Café"], ["A", "日本語", "Z"]],
                "index": 1,
                "hasHeaderRow": true
            }),
        )
        .await
        .expect("insert_table_with_data succeeds");
        assert!(out.starts_with(
            "Successfully inserted a 2x3 table with data at index 1. Header row bolded. (8 requests in 2 API calls,"
        ));
    }

    #[tokio::test]
    async fn insert_table_with_data_partial_write_on_format_failure_and_validation() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-part:batchUpdate"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-part:batchUpdate"))
            .respond_with(ResponseTemplate::new(500).set_body_json(json!({
                "error": { "code": 500, "message": "Internal error" }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let err = insert_table_with_data(
            &ctx,
            json!({
                "documentId": "doc-part",
                "data": [["Header"]],
                "index": 1,
                "hasHeaderRow": true
            }),
        )
        .await
        .unwrap_err();
        assert!(err
            .to_string()
            .contains("Table and cell data were already inserted into document doc-part"));

        let err_empty =
            insert_table_with_data(&ctx, json!({ "documentId": "d", "data": [[]], "index": 1 }))
                .await
                .unwrap_err();
        assert!(err_empty
            .to_string()
            .contains("at least one non-empty row with at least one cell"));
    }

    #[tokio::test]
    async fn list_document_tables_and_get_table_structure_key_order_and_errors() {
        let server = MockServer::start().await;
        let doc_payload = json!({
            "body": {
                "content": [
                    {
                        "startIndex": 1,
                        "endIndex": 2,
                        "paragraph": { "elements": [{ "textRun": { "content": "\n" } }] }
                    },
                    {
                        "startIndex": 2,
                        "endIndex": 30,
                        "table": {
                            "tableRows": [
                                {
                                    "tableCells": [
                                        {
                                            "startIndex": 3,
                                            "endIndex": 12,
                                            "content": [{
                                                "paragraph": {
                                                    "elements": [{
                                                        "startIndex": 4,
                                                        "endIndex": 11,
                                                        "textRun": { "content": "Header\n" }
                                                    }]
                                                }
                                            }]
                                        },
                                        {
                                            "startIndex": 12,
                                            "endIndex": 18,
                                            "content": [{
                                                "paragraph": {
                                                    "elements": [{
                                                        "startIndex": 13,
                                                        "endIndex": 17,
                                                        "textRun": { "content": "Val\n" }
                                                    }]
                                                }
                                            }]
                                        }
                                    ]
                                }
                            ]
                        }
                    }
                ]
            }
        });

        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-tbl"))
            .and(query_param_is_missing("includeTabsContent"))
            .and(query_param("fields", TABLE_CONTENT_BASIC_BODY_FIELDS))
            .respond_with(ResponseTemplate::new(200).set_body_json(doc_payload.clone()))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-tbl"))
            .and(query_param_is_missing("includeTabsContent"))
            .and(query_param("fields", TABLE_CONTENT_INDEXED_BODY_FIELDS))
            .respond_with(ResponseTemplate::new(200).set_body_json(doc_payload))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let list_out = list_document_tables(&ctx, json!({ "documentId": "doc-tbl" }))
            .await
            .expect("list_document_tables");
        let list_val: Value = serde_json::from_str(&list_out).unwrap();
        let keys: Vec<&str> = list_val["tables"][0]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            vec![
                "tableId",
                "startIndex",
                "endIndex",
                "rowCount",
                "columnCount"
            ]
        );
        assert_eq!(list_val["tables"][0]["tableId"], "table:body:0");

        let struct_out = get_table_structure(
            &ctx,
            json!({ "documentId": "doc-tbl", "tableId": "table:body:0" }),
        )
        .await
        .expect("get_table_structure");
        let struct_val: Value = serde_json::from_str(&struct_out).unwrap();
        let struct_keys: Vec<&str> = struct_val
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            struct_keys,
            vec![
                "tableId",
                "ordinal",
                "startIndex",
                "endIndex",
                "rowCount",
                "columnCount",
                "cells"
            ]
        );
        assert_eq!(struct_val["cells"][0]["text"], "Header");
        assert_eq!(struct_val["cells"][0]["contentStartIndex"], 4);
        assert_eq!(struct_val["cells"][0]["contentEndIndex"], 11);

        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-403"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": { "code": 403, "message": "Forbidden" }
            })))
            .expect(1)
            .mount(&server)
            .await;
        let err_403 = get_table_structure(
            &ctx,
            json!({ "documentId": "doc-403", "tableId": "table:body:0" }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err_403.to_string(),
            "Permission denied for document (ID: doc-403)."
        );
    }

    #[tokio::test]
    async fn delete_table_rows_deletes_reverse_order_and_validates_bounds() {
        let server = MockServer::start().await;
        let doc_payload = json!({
            "tabs": [{
                "tabProperties": { "tabId": "t.1" },
                "documentTab": {
                    "body": {
                        "content": [{
                            "startIndex": 10,
                            "endIndex": 50,
                            "table": {
                                "tableRows": [
                                    { "tableCells": [{ "startIndex": 11, "endIndex": 20, "content": [] }] },
                                    { "tableCells": [{ "startIndex": 21, "endIndex": 30, "content": [] }] },
                                    { "tableCells": [{ "startIndex": 31, "endIndex": 40, "content": [] }] }
                                ]
                            }
                        }]
                    }
                }
            }]
        });

        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-del"))
            .and(query_param("includeTabsContent", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(doc_payload))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-del:batchUpdate"))
            .and(body_json(json!({
                "requests": [
                    {
                        "deleteTableRow": {
                            "tableCellLocation": {
                                "tableStartLocation": { "index": 10, "tabId": "t.1" },
                                "rowIndex": 2,
                                "columnIndex": 0
                            }
                        }
                    },
                    {
                        "deleteTableRow": {
                            "tableCellLocation": {
                                "tableStartLocation": { "index": 10, "tabId": "t.1" },
                                "rowIndex": 1,
                                "columnIndex": 0
                            }
                        }
                    }
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let out = delete_table_rows(
            &ctx,
            json!({
                "documentId": "doc-del",
                "tableId": "table:t.1:0",
                "rowStart": 1,
                "rowCount": 2,
                "tabId": "t.1"
            }),
        )
        .await
        .expect("delete_table_rows");
        assert_eq!(out, "Successfully deleted 2 row(s) from table table:t.1:0.");

        let err_oob = delete_table_rows(
            &ctx,
            json!({
                "documentId": "doc-del",
                "tableId": "table:t.1:0",
                "rowStart": 2,
                "rowCount": 2,
                "tabId": "t.1"
            }),
        )
        .await
        .unwrap_err();
        assert!(err_oob
            .to_string()
            .contains("exceed table table:t.1:0 row count 3"));
    }

    #[tokio::test]
    async fn replace_table_row_data_replaces_right_to_left_and_validates() {
        let server = MockServer::start().await;
        let doc_payload = json!({
            "body": {
                "content": [{
                    "startIndex": 2,
                    "endIndex": 40,
                    "table": {
                        "tableRows": [{
                            "tableCells": [
                                {
                                    "startIndex": 3,
                                    "endIndex": 12,
                                    "content": [{
                                        "paragraph": {
                                            "elements": [{
                                                "startIndex": 4,
                                                "endIndex": 11,
                                                "textRun": { "content": "OldOne\n" }
                                            }]
                                        }
                                    }]
                                },
                                {
                                    "startIndex": 12,
                                    "endIndex": 15,
                                    "content": [{
                                        "paragraph": {
                                            "elements": [{
                                                "startIndex": 13,
                                                "endIndex": 14,
                                                "textRun": { "content": "\n" }
                                            }]
                                        }
                                    }]
                                }
                            ]
                        }]
                    }
                }]
            }
        });

        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-rep"))
            .respond_with(ResponseTemplate::new(200).set_body_json(doc_payload))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-rep:batchUpdate"))
            .and(body_json(json!({
                "requests": [
                    { "insertText": { "location": { "index": 13 }, "text": "NewTwo" } },
                    { "deleteContentRange": { "range": { "startIndex": 4, "endIndex": 10 } } },
                    { "insertText": { "location": { "index": 4 }, "text": "NewOne" } }
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let out = replace_table_row_data(
            &ctx,
            json!({
                "documentId": "doc-rep",
                "tableId": "table:body:0",
                "rowIndex": 0,
                "values": ["NewOne", "NewTwo"]
            }),
        )
        .await
        .expect("replace_table_row_data");
        assert_eq!(out, "Successfully replaced row 0 in table table:body:0.");

        let err_cols = replace_table_row_data(
            &ctx,
            json!({
                "documentId": "doc-rep",
                "tableId": "table:body:0",
                "rowIndex": 0,
                "values": ["1", "2", "3"]
            }),
        )
        .await
        .unwrap_err();
        assert!(err_cols.to_string().contains(
            "Received 3 values for table table:body:0, but the table only has 2 columns."
        ));
    }

    #[tokio::test]
    async fn clone_table_copies_data_and_styles_with_utf16_and_reports_partial_write() {
        let server = MockServer::start().await;
        let source_doc = json!({
            "body": {
                "content": [{
                    "startIndex": 2,
                    "endIndex": 50,
                    "table": {
                        "rows": 2,
                        "columns": 1,
                        "tableStyle": {
                            "tableColumnProperties": [
                                { "widthType": "FIXED_WIDTH", "width": { "magnitude": 120.0, "unit": "PT" } }
                            ]
                        },
                        "tableRows": [
                            {
                                "tableRowStyle": { "tableHeader": true, "minRowHeight": { "magnitude": 24.0, "unit": "PT" }, "preventOverflow": true },
                                "tableCells": [{
                                    "startIndex": 3,
                                    "endIndex": 15,
                                    "tableCellStyle": {
                                        "backgroundColor": { "color": { "rgbColor": { "red": 0.9, "green": 0.9, "blue": 0.9 } } },
                                        "contentAlignment": "MIDDLE"
                                    },
                                    "content": [{
                                        "paragraph": {
                                            "elements": [{
                                                "startIndex": 4,
                                                "endIndex": 12,
                                                "textRun": { "content": "🚀 Head\n", "textStyle": { "bold": true } }
                                            }]
                                        }
                                    }]
                                }]
                            },
                            {
                                "tableCells": [{
                                    "startIndex": 16,
                                    "endIndex": 25,
                                    "content": [{
                                        "paragraph": {
                                            "elements": [{
                                                "startIndex": 17,
                                                "endIndex": 23,
                                                "textRun": { "content": "Row 1\n" }
                                            }]
                                        }
                                    }]
                                }]
                            }
                        ]
                    }
                }]
            }
        });

        let target_doc_after_insert = json!({
            "body": {
                "content": [{
                    "startIndex": 10,
                    "endIndex": 40,
                    "table": {
                        "rows": 2,
                        "columns": 1,
                        "tableRows": [
                            {
                                "tableCells": [{
                                    "startIndex": 11,
                                    "endIndex": 22,
                                    "content": [{
                                        "paragraph": {
                                            "elements": [{
                                                "startIndex": 14,
                                                "endIndex": 22,
                                                "textRun": { "content": "🚀 Head\n" }
                                            }]
                                        }
                                    }]
                                }]
                            },
                            {
                                "tableCells": [{
                                    "startIndex": 23,
                                    "endIndex": 30,
                                    "content": [{
                                        "paragraph": {
                                            "elements": [{
                                                "startIndex": 24,
                                                "endIndex": 30,
                                                "textRun": { "content": "Row 1\n" }
                                            }]
                                        }
                                    }]
                                }]
                            }
                        ]
                    }
                }]
            }
        });

        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/src-doc"))
            .and(query_param("fields", CLONE_TABLE_SOURCE_BODY_FIELDS))
            .respond_with(ResponseTemplate::new(200).set_body_json(source_doc))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/dst-doc:batchUpdate"))
            .and(body_json(json!({
                "requests": [
                    { "insertTable": { "location": { "index": 10 }, "rows": 2, "columns": 1 } },
                    { "insertText": { "location": { "index": 14 }, "text": "🚀 Head" } },
                    { "insertText": { "location": { "index": 24 }, "text": "Row 1" } }
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/dst-doc"))
            .and(query_param("fields", CLONE_TABLE_TARGET_BODY_FIELDS))
            .respond_with(ResponseTemplate::new(200).set_body_json(target_doc_after_insert))
            .expect(1)
            .mount(&server)
            .await;

        // "🚀 Head" has UTF-16 length 2 + 1 + 4 = 7 -> range 14..21
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/dst-doc:batchUpdate"))
            .and(body_json(json!({
                "requests": [
                    {
                        "updateTableColumnProperties": {
                            "tableStartLocation": { "index": 10 },
                            "columnIndices": [0],
                            "tableColumnProperties": {
                                "widthType": "FIXED_WIDTH",
                                "width": { "magnitude": 120.0, "unit": "PT" }
                            },
                            "fields": "widthType,width"
                        }
                    },
                    {
                        "updateTableRowStyle": {
                            "tableStartLocation": { "index": 10 },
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
                            "tableStartLocation": { "index": 10 },
                            "pinnedHeaderRowsCount": 1
                        }
                    },
                    {
                        "updateTableCellStyle": {
                            "tableRange": {
                                "tableCellLocation": {
                                    "tableStartLocation": { "index": 10 },
                                    "rowIndex": 0,
                                    "columnIndex": 0
                                },
                                "rowSpan": 1,
                                "columnSpan": 1
                            },
                            "tableCellStyle": {
                                "backgroundColor": { "color": { "rgbColor": { "red": 0.9, "green": 0.9, "blue": 0.9 } } },
                                "contentAlignment": "MIDDLE"
                            },
                            "fields": "backgroundColor,contentAlignment"
                        }
                    },
                    {
                        "updateTextStyle": {
                            "range": { "startIndex": 14, "endIndex": 21 },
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
        let out = clone_table(
            &ctx,
            json!({
                "documentId": "dst-doc",
                "sourceDocumentId": "src-doc",
                "sourceTableId": "table:body:0",
                "index": 10
            }),
        )
        .await
        .expect("clone_table");
        assert_eq!(
            out,
            "Successfully cloned table:body:0 into dst-doc at index 10."
        );

        // Partial write scenario: insert succeeds, target GET fails with 500
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/src-doc-p"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "body": {
                    "content": [{
                        "startIndex": 2,
                        "endIndex": 20,
                        "table": {
                            "rows": 1,
                            "columns": 1,
                            "tableRows": [{
                                "tableCells": [{
                                    "content": [{
                                        "paragraph": {
                                            "elements": [{ "textRun": { "content": "X\n" } }]
                                        }
                                    }]
                                }]
                            }]
                        }
                    }]
                }
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/dst-doc-p:batchUpdate"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/dst-doc-p"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;

        let err = clone_table(
            &ctx,
            json!({
                "documentId": "dst-doc-p",
                "sourceDocumentId": "src-doc-p",
                "sourceTableId": "table:body:0",
                "index": 5
            }),
        )
        .await
        .unwrap_err();
        assert!(err
            .to_string()
            .contains("Cloned table and cell data were already inserted into document dst-doc-p"));
    }

    #[tokio::test]
    async fn find_sections_by_heading_omits_missing_table_following() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-hd"))
            .and(query_param("fields", HEADING_BODY_FIELDS))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "body": {
                    "content": [
                        {
                            "startIndex": 1,
                            "endIndex": 10,
                            "paragraph": {
                                "paragraphStyle": { "namedStyleType": "HEADING_1" },
                                "elements": [{ "textRun": { "content": "Budget\n" } }]
                            }
                        },
                        {
                            "startIndex": 10,
                            "endIndex": 30,
                            "table": { "tableRows": [{ "tableCells": [] }] }
                        },
                        {
                            "startIndex": 30,
                            "endIndex": 40,
                            "paragraph": {
                                "paragraphStyle": { "namedStyleType": "HEADING_2" },
                                "elements": [{ "textRun": { "content": "Notes\n" } }]
                            }
                        }
                    ]
                }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let out = find_sections_by_heading(
            &ctx,
            json!({ "documentId": "doc-hd", "headings": ["Budget", "Notes"] }),
        )
        .await
        .expect("find_sections_by_heading");
        let val: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(val["sections"][0]["headingText"], "Budget");
        assert_eq!(val["sections"][0]["tableIdFollowing"], "table:body:0");
        assert_eq!(val["sections"][1]["headingText"], "Notes");
        assert!(val["sections"][1].get("tableIdFollowing").is_none());

        let err = find_sections_by_heading(&ctx, json!({ "documentId": "d", "headings": [] }))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::User(_)));
    }

    #[tokio::test]
    async fn add_rename_and_list_tabs_happy_paths_and_errors() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-tabs"))
            .and(query_param("includeTabsContent", "true"))
            .and(query_param("fields", docs_batch::TAB_BODY_END_INDEX_FIELDS))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "tabs": [{
                    "tabProperties": { "tabId": "t.parent", "title": "Root" },
                    "documentTab": { "body": { "content": [{ "endIndex": 2 }] } }
                }]
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-tabs:batchUpdate"))
            .and(body_json(json!({
                "requests": [{
                    "addDocumentTab": {
                        "tabProperties": {
                            "title": "Child Tab",
                            "parentTabId": "t.parent",
                            "index": 0,
                            "iconEmoji": "📋"
                        }
                    }
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "replies": [{
                    "addDocumentTab": {
                        "tabProperties": {
                            "tabId": "t.child",
                            "title": "Child Tab",
                            "index": 0,
                            "parentTabId": "t.parent",
                            "nestingLevel": 1
                        }
                    }
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let added = add_tab(
            &ctx,
            json!({
                "documentId": "doc-tabs",
                "title": "Child Tab",
                "parentTabId": "t.parent",
                "index": 0,
                "iconEmoji": "📋"
            }),
        )
        .await
        .expect("add_tab");
        let added_val: Value = serde_json::from_str(&added).unwrap();
        let added_keys: Vec<&str> = added_val
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            added_keys,
            vec![
                "message",
                "tabId",
                "title",
                "index",
                "parentTabId",
                "nestingLevel"
            ]
        );
        assert_eq!(added_val["tabId"], "t.child");

        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-tabs:batchUpdate"))
            .and(body_json(json!({
                "requests": [{
                    "updateDocumentTabProperties": {
                        "tabProperties": {
                            "tabId": "t.parent",
                            "title": "Renamed Root"
                        },
                        "fields": "title"
                    }
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let renamed = rename_tab(
            &ctx,
            json!({
                "documentId": "doc-tabs",
                "tabId": "t.parent",
                "newTitle": "Renamed Root"
            }),
        )
        .await
        .expect("rename_tab");
        assert_eq!(
            renamed,
            "Successfully renamed tab \"t.parent\" to \"Renamed Root\"."
        );

        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-tabs"))
            .and(query_param("includeTabsContent", "true"))
            .and(query_param("fields", TAB_LIST_WITH_CONTENT_FIELDS))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "title": "My Doc",
                "tabs": [{
                    "tabProperties": { "tabId": "t.0", "title": "Main", "index": 0 },
                    "documentTab": {
                        "body": {
                            "content": [{
                                "paragraph": {
                                    "elements": [{ "textRun": { "content": "Hi 🚀\n" } }]
                                }
                            }]
                        }
                    },
                    "childTabs": [{
                        "tabProperties": { "tabId": "t.1", "title": "Sub", "index": 0, "parentTabId": "t.0" },
                        "documentTab": { "body": { "content": [] } }
                    }]
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let listed = list_tabs(
            &ctx,
            json!({ "documentId": "doc-tabs", "includeContent": true }),
        )
        .await
        .expect("list_tabs");
        let listed_val: Value = serde_json::from_str(&listed).unwrap();
        assert_eq!(listed_val["documentTitle"], "My Doc");
        // "Hi 🚀\n" has UTF-16 length 6 (not UTF-8 byte length 8)
        assert_eq!(listed_val["tabs"][0]["characterCount"], 6);
        assert!(listed_val["tabs"][0].get("parentTabId").is_none());
        assert_eq!(listed_val["tabs"][1]["parentTabId"], "t.0");
        assert_eq!(listed_val["tabs"][1]["characterCount"], 0);
    }

    #[tokio::test]
    async fn remaining_tools_validation_and_error_mapping() {
        let server = MockServer::start().await;
        let ctx = mock_ctx(&server);

        // validate_resource_id checks on documentId and sourceDocumentId
        for bad in ["", ".", ".."] {
            assert!(matches!(
                clone_table(
                    &ctx,
                    json!({
                        "documentId": bad,
                        "sourceDocumentId": "src",
                        "sourceTableId": "table:body:0",
                        "index": 1
                    })
                )
                .await
                .unwrap_err(),
                Error::User(_)
            ));
            assert!(matches!(
                clone_table(
                    &ctx,
                    json!({
                        "documentId": "dst",
                        "sourceDocumentId": bad,
                        "sourceTableId": "table:body:0",
                        "index": 1
                    })
                )
                .await
                .unwrap_err(),
                Error::User(_)
            ));
            assert!(matches!(
                delete_table_rows(
                    &ctx,
                    json!({ "documentId": bad, "tableId": "t", "rowStart": 0, "rowCount": 1 })
                )
                .await
                .unwrap_err(),
                Error::User(_)
            ));
            assert!(matches!(
                get_table_structure(&ctx, json!({ "documentId": bad, "tableId": "t" }))
                    .await
                    .unwrap_err(),
                Error::User(_)
            ));
            assert!(matches!(
                insert_table_with_data(
                    &ctx,
                    json!({ "documentId": bad, "data": [["a"]], "index": 1 })
                )
                .await
                .unwrap_err(),
                Error::User(_)
            ));
            assert!(matches!(
                list_document_tables(&ctx, json!({ "documentId": bad }))
                    .await
                    .unwrap_err(),
                Error::User(_)
            ));
            assert!(matches!(
                replace_table_row_data(
                    &ctx,
                    json!({ "documentId": bad, "tableId": "t", "rowIndex": 0, "values": [] })
                )
                .await
                .unwrap_err(),
                Error::User(_)
            ));
            assert!(matches!(
                find_sections_by_heading(&ctx, json!({ "documentId": bad, "headings": ["H"] }))
                    .await
                    .unwrap_err(),
                Error::User(_)
            ));
            assert!(matches!(
                add_tab(&ctx, json!({ "documentId": bad }))
                    .await
                    .unwrap_err(),
                Error::User(_)
            ));
            assert!(matches!(
                rename_tab(
                    &ctx,
                    json!({ "documentId": bad, "tabId": "t", "newTitle": "X" })
                )
                .await
                .unwrap_err(),
                Error::User(_)
            ));
            assert!(matches!(
                list_tabs(&ctx, json!({ "documentId": bad }))
                    .await
                    .unwrap_err(),
                Error::User(_)
            ));
        }

        // Field validation
        assert!(matches!(
            add_tab(&ctx, json!({ "documentId": "d", "index": -1 }))
                .await
                .unwrap_err(),
            Error::User(_)
        ));
        assert!(matches!(
            rename_tab(
                &ctx,
                json!({ "documentId": "d", "tabId": "t", "newTitle": "" })
            )
            .await
            .unwrap_err(),
            Error::User(_)
        ));
        assert!(matches!(
            find_sections_by_heading(&ctx, json!({ "documentId": "d", "headings": [""] }))
                .await
                .unwrap_err(),
            Error::User(_)
        ));

        // 404 mapping across GET/POST tools
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-404"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "error": { "code": 404, "message": "Not found" }
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-404:batchUpdate"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "error": { "code": 404, "message": "Not found" }
            })))
            .mount(&server)
            .await;

        assert_eq!(
            list_document_tables(&ctx, json!({ "documentId": "doc-404" }))
                .await
                .unwrap_err()
                .to_string(),
            "Document not found (ID: doc-404)."
        );
        assert_eq!(
            delete_table_rows(
                &ctx,
                json!({ "documentId": "doc-404", "tableId": "t", "rowStart": 0, "rowCount": 1 })
            )
            .await
            .unwrap_err()
            .to_string(),
            "Document not found (ID: doc-404)."
        );
        assert_eq!(
            replace_table_row_data(
                &ctx,
                json!({ "documentId": "doc-404", "tableId": "t", "rowIndex": 0, "values": [] })
            )
            .await
            .unwrap_err()
            .to_string(),
            "Document not found (ID: doc-404)."
        );
        assert_eq!(
            find_sections_by_heading(&ctx, json!({ "documentId": "doc-404", "headings": ["H"] }))
                .await
                .unwrap_err()
                .to_string(),
            "Document not found (ID: doc-404)."
        );
        assert_eq!(
            add_tab(&ctx, json!({ "documentId": "doc-404", "title": "New" }))
                .await
                .unwrap_err()
                .to_string(),
            "Document not found (ID: doc-404)."
        );
        assert_eq!(
            rename_tab(
                &ctx,
                json!({ "documentId": "doc-404", "tabId": "t", "newTitle": "New" })
            )
            .await
            .unwrap_err()
            .to_string(),
            "Document not found (ID: doc-404)."
        );
        assert_eq!(
            list_tabs(&ctx, json!({ "documentId": "doc-404" }))
                .await
                .unwrap_err()
                .to_string(),
            "Document not found (ID: doc-404)."
        );

        // Multi-batch (>50 insert requests) partial write in insert_table_with_data
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-big:batchUpdate"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-big:batchUpdate"))
            .respond_with(ResponseTemplate::new(500).set_body_json(json!({
                "error": { "code": 500, "message": "Boom" }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let big_rows: Vec<Vec<String>> = (0..55).map(|i| vec![format!("R{i}")]).collect();
        let big_err = insert_table_with_data(
            &ctx,
            json!({ "documentId": "doc-big", "data": big_rows, "index": 1 }),
        )
        .await
        .unwrap_err();
        assert!(big_err
            .to_string()
            .contains("1 batchUpdate batch(es) already applied"));
    }

    #[tokio::test]
    async fn clone_table_unlocatable_target_table_reports_original_message() {
        let server = MockServer::start().await;
        let expected =
            "Cloned target table was inserted, but could not be re-located safely for style copying.";

        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/src-loc"))
            .and(query_param("fields", CLONE_TABLE_SOURCE_BODY_FIELDS))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "body": {
                    "content": [{
                        "startIndex": 2,
                        "endIndex": 20,
                        "table": {
                            "rows": 1,
                            "columns": 1,
                            "tableRows": [{
                                "tableCells": [{
                                    "content": [{
                                        "paragraph": {
                                            "elements": [{ "textRun": { "content": "X\n" } }]
                                        }
                                    }]
                                }]
                            }]
                        }
                    }]
                }
            })))
            .mount(&server)
            .await;

        // Target document without a matching table.
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/dst-loc:batchUpdate"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/dst-loc"))
            .and(query_param("fields", CLONE_TABLE_TARGET_BODY_FIELDS))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "body": {
                    "content": [{
                        "startIndex": 1,
                        "endIndex": 5,
                        "paragraph": { "elements": [{ "textRun": { "content": "no tables\n" } }] }
                    }]
                }
            })))
            .mount(&server)
            .await;

        // Target document whose matching table start index exceeds the u32 range.
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/dst-loc-big:batchUpdate"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/dst-loc-big"))
            .and(query_param("fields", CLONE_TABLE_TARGET_BODY_FIELDS))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "body": {
                    "content": [{
                        "startIndex": 4_294_967_296i64,
                        "endIndex": 4_294_967_300i64,
                        "table": {
                            "rows": 1,
                            "columns": 1,
                            "tableRows": [{ "tableCells": [{ "content": [] }] }]
                        }
                    }]
                }
            })))
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        for doc_id in ["dst-loc", "dst-loc-big"] {
            let err = clone_table(
                &ctx,
                json!({
                    "documentId": doc_id,
                    "sourceDocumentId": "src-loc",
                    "sourceTableId": "table:body:0",
                    "index": 5
                }),
            )
            .await
            .unwrap_err();
            assert_eq!(err.to_string(), expected);
        }
    }

    #[tokio::test]
    async fn list_tabs_with_content_requests_text_and_table_fields_across_child_tabs() {
        let doc_tab_mask = "documentTab(body(content(paragraph(elements(textRun(content))),table(tableRows(tableCells(content(paragraph(elements(textRun(content))))))))))";
        assert_eq!(
            TAB_LIST_WITH_CONTENT_FIELDS.matches(doc_tab_mask).count(),
            4
        );
        assert_eq!(
            TAB_LIST_WITH_CONTENT_FIELDS.matches("childTabs(").count(),
            3
        );
        let opens = TAB_LIST_WITH_CONTENT_FIELDS
            .bytes()
            .filter(|&b| b == b'(')
            .count();
        let closes = TAB_LIST_WITH_CONTENT_FIELDS
            .bytes()
            .filter(|&b| b == b')')
            .count();
        assert_eq!(opens, closes);

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-tabs-deep"))
            .and(query_param("includeTabsContent", "true"))
            .and(query_param("fields", TAB_LIST_WITH_CONTENT_FIELDS))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "title": "Deep Tabs",
                "tabs": [{
                    "tabProperties": { "tabId": "t.0", "title": "Root", "index": 0 },
                    "documentTab": {
                        "body": {
                            "content": [{
                                "paragraph": { "elements": [{ "textRun": { "content": "abc" } }] }
                            }]
                        }
                    },
                    "childTabs": [{
                        "tabProperties": { "tabId": "t.1", "title": "C1", "index": 0, "parentTabId": "t.0" },
                        "documentTab": {
                            "body": {
                                "content": [{
                                    "table": {
                                        "tableRows": [{
                                            "tableCells": [{
                                                "content": [{
                                                    "paragraph": { "elements": [{ "textRun": { "content": "cell" } }] }
                                                }]
                                            }]
                                        }]
                                    }
                                }]
                            }
                        },
                        "childTabs": [{
                            "tabProperties": { "tabId": "t.2", "title": "C2", "index": 0, "parentTabId": "t.1" },
                            "documentTab": {
                                "body": {
                                    "content": [{
                                        "paragraph": { "elements": [{ "textRun": { "content": "deep" } }] }
                                    }]
                                }
                            }
                        }]
                    }]
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let out = list_tabs(
            &ctx,
            json!({ "documentId": "doc-tabs-deep", "includeContent": true }),
        )
        .await
        .expect("list_tabs deep ok");
        let val: Value = serde_json::from_str(&out).expect("json");
        assert_eq!(val["tabs"][0]["characterCount"], 3);
        assert_eq!(val["tabs"][1]["characterCount"], 4);
        assert_eq!(val["tabs"][2]["characterCount"], 4);
    }

    #[tokio::test]
    async fn insert_table_with_data_normalizes_crlf_and_cr_for_utf16_indices() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-crlf:batchUpdate"))
            .and(body_json(json!({
                "requests": [
                    { "insertTable": { "location": { "index": 1 }, "rows": 2, "columns": 2 } },
                    { "insertText": { "location": { "index": 5 }, "text": "A\nB" } },
                    { "insertText": { "location": { "index": 10 }, "text": "C" } },
                    { "insertText": { "location": { "index": 14 }, "text": "1" } },
                    { "insertText": { "location": { "index": 17 }, "text": "2" } }
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-crlf:batchUpdate"))
            .and(body_json(json!({
                "requests": [
                    {
                        "updateTextStyle": {
                            "range": { "startIndex": 5, "endIndex": 8 },
                            "textStyle": { "bold": true },
                            "fields": "bold"
                        }
                    },
                    {
                        "updateTextStyle": {
                            "range": { "startIndex": 10, "endIndex": 11 },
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
        let out = insert_table_with_data(
            &ctx,
            json!({
                "documentId": "doc-crlf",
                "index": 1,
                "hasHeaderRow": true,
                "data": [["A\r\nB", "C"], ["1", "2"]]
            }),
        )
        .await
        .expect("insert_table_with_data with CRLF succeeds");
        assert!(out.starts_with("Successfully inserted a 2x2 table with data at index 1."));

        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-cr:batchUpdate"))
            .and(body_json(json!({
                "requests": [
                    { "insertTable": { "location": { "index": 1 }, "rows": 1, "columns": 2 } },
                    { "insertText": { "location": { "index": 5 }, "text": "A\nB" } },
                    { "insertText": { "location": { "index": 10 }, "text": "C" } }
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-cr:batchUpdate"))
            .and(body_json(json!({
                "requests": [
                    {
                        "updateTextStyle": {
                            "range": { "startIndex": 5, "endIndex": 8 },
                            "textStyle": { "bold": true },
                            "fields": "bold"
                        }
                    },
                    {
                        "updateTextStyle": {
                            "range": { "startIndex": 10, "endIndex": 11 },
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

        let out_cr = insert_table_with_data(
            &ctx,
            json!({
                "documentId": "doc-cr",
                "index": 1,
                "hasHeaderRow": true,
                "data": [["A\rB", "C"]]
            }),
        )
        .await
        .expect("insert_table_with_data with CR succeeds");
        assert!(out_cr.starts_with("Successfully inserted a 1x2 table with data at index 1."));
    }
}
