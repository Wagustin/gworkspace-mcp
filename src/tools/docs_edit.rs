//! Tools ported in this module: insertText, appendText, deleteRange, modifyText, findAndReplace, findElement, insertPageBreak, insertSectionBreak, updateSectionStyle, listSuggestions, manageSuggestions, replaceRangeWithMarkdown.
//!
//! Differences from original-dist:
//! - Input schemas are validated via serde `deny_unknown_fields` with explicit range/bound checks and UTF-16 lengths (`util::u16len`, `util::truncate_utf16`) instead of Zod and JS string indices.
//! - `validate_resource_id` rejects empty, `.`, and `..` `documentId` values before issuing HTTP requests, and path segments are percent-encoded with `util::seg`.
//! - `append_text` clamps `endIndex - 1` with `.max(1)` so a body ending at `endIndex <= 1` never sends an invalid `index: 0`.
//! - `find_element` rejects unsupported `elementType` values (`"list"`, `"image"`) during validation before making a `documents.get` request.
//! - `replace_range_with_markdown` parses markdown before deleting the target range so conversion errors do not destroy existing content, reports partial-write state if insertion fails after deletion, and combines `deleteContentRange` + insert `commentUpdateState`/`suggestionResponses` in `suggestMode`.

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::auth::Ctx;
use crate::docs_batch::{self, TextStyleOptions};
use crate::error::{Error, Result};
use crate::google::{Api, GoogleClient};
use crate::markdown::to_docs;
use crate::util;

const MAX_MARKDOWN_U16_LEN: u32 = 500_000;
const SUGGEST_MODE_UNSUPPORTED_REQUEST_KEYS: &[&str] = &[
    "addDocumentTab",
    "deleteTab",
    "updateDocumentTabProperties",
    "createNamedRange",
    "deleteNamedRange",
    "deleteNamedRangeByName",
    "updateTableColumnProperties",
    "createHeader",
    "createFooter",
];

const SUGGEST_MODE_FORBIDDEN_DOC_STYLE_KEYS: &[&str] = &[
    "documentMode",
    "useEvenPageHeaderFooter",
    "useFirstPageHeaderFooter",
];

const SUGGESTION_CHANGE_MAPS: &[(&str, &str)] = &[
    ("suggestedTextStyleChanges", "style"),
    ("suggestedParagraphStyleChanges", "paragraph-style"),
    ("suggestedBulletChanges", "bullet"),
    ("suggestedPositionedObjectIds", "positioned-object"),
    ("suggestedTableRowStyleChanges", "table-row-style"),
    ("suggestedTableCellStyleChanges", "table-cell-style"),
    ("suggestedDocumentStyleChanges", "document-style"),
    ("suggestedNamedStylesChanges", "named-styles"),
    ("suggestedListPropertiesChanges", "list-properties"),
    (
        "suggestedInlineObjectPropertiesChanges",
        "inline-object-properties",
    ),
    (
        "suggestedPositionedObjectPropertiesChanges",
        "positioned-object-properties",
    ),
];

const FIND_TEXT_RANGE_BODY_FIELDS: &str = "body(content(paragraph(elements(startIndex,endIndex,textRun(content))),table,sectionBreak,tableOfContents,startIndex,endIndex))";
const FIND_ELEMENT_FIELDS: &str = "body(content(startIndex,endIndex,table(rows,columns,tableRows(tableCells(content(paragraph(elements(startIndex,endIndex,textRun(content))))))),paragraph(elements(startIndex,endIndex,textRun(content)))))";

fn default_true() -> bool {
    true
}

fn default_one_i64() -> i64 {
    1
}

fn parse_args<T: for<'de> Deserialize<'de>>(tool_name: &str, args: Value) -> Result<T> {
    serde_json::from_value(args)
        .map_err(|e| Error::User(format!("Invalid arguments for {tool_name}: {e}")))
}

fn non_empty_tab(tab_id: Option<&str>) -> Option<&str> {
    tab_id.filter(|s| !s.is_empty())
}

fn validate_positive_u32(field: &str, value: i64) -> Result<u32> {
    if value < 1 {
        return Err(Error::User(format!("{field} must be an integer >= 1.")));
    }
    if value > i64::from(i32::MAX) {
        return Err(Error::User(format!(
            "{field} must be <= {} (i32::MAX).",
            i32::MAX
        )));
    }
    u32::try_from(value).map_err(|_| Error::User(format!("{field} exceeds i32 range.")))
}

fn validate_range(start: i64, end: i64) -> Result<(u32, u32)> {
    let s = validate_positive_u32("startIndex", start)?;
    let e = validate_positive_u32("endIndex", end)?;
    if e <= s {
        return Err(Error::User(
            "endIndex must be greater than startIndex.".to_string(),
        ));
    }
    Ok((s, e))
}

fn validate_non_negative_f64(field: &str, value: f64) -> Result<f64> {
    if !value.is_finite() || value < 0.0 {
        return Err(Error::User(format!(
            "{field} must be a non-negative finite number."
        )));
    }
    Ok(value)
}

fn validate_http_url(url: &str) -> Result<()> {
    if url.is_empty() || url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(Error::User(format!("Invalid URL: {url}")));
    }
    let parsed =
        reqwest::Url::parse(url).map_err(|_| Error::User(format!("Invalid URL: {url}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(Error::User("Only http/https URLs are allowed.".to_string()));
    }
    if parsed.host_str().is_none() {
        return Err(Error::User(format!("Invalid URL: {url}")));
    }
    Ok(())
}

fn validate_suggest_mode_requests(requests: &[Value]) -> Result<()> {
    let mut problems = Vec::new();
    for (i, req) in requests.iter().enumerate() {
        let Some(obj) = req.as_object() else {
            continue;
        };
        for key in obj.keys() {
            if SUGGEST_MODE_UNSUPPORTED_REQUEST_KEYS.contains(&key.as_str()) {
                problems.push(format!("request {i} ('{key}') cannot run in suggest mode"));
            }
            if key == "updateDocumentStyle" {
                if let Some(style_obj) = obj
                    .get("updateDocumentStyle")
                    .and_then(|u| u.get("documentStyle"))
                    .and_then(Value::as_object)
                {
                    let bad_keys: Vec<&str> = style_obj
                        .keys()
                        .map(String::as_str)
                        .filter(|k| SUGGEST_MODE_FORBIDDEN_DOC_STYLE_KEYS.contains(k))
                        .collect();
                    if !bad_keys.is_empty() {
                        problems.push(format!(
                            "request {i} ('updateDocumentStyle') sets {}, which cannot be suggested",
                            bad_keys.join(", ")
                        ));
                    }
                }
            }
        }
    }
    if problems.is_empty() {
        return Ok(());
    }
    Err(Error::User(format!(
        "suggestMode=true but this batch includes operations the Docs API cannot apply as suggestions: {}. Remove them or run with suggestMode=false.",
        problems.join("; ")
    )))
}

fn wrap_docs_error(fallback: &str, err: Error) -> Error {
    match err {
        e @ (Error::User(_) | Error::Auth(_) | Error::NotImplemented(_)) => e,
        Error::Api { status, message } => Error::User(format!(
            "{fallback}: Google API Error ({status}): {message}"
        )),
        Error::Io(e) => Error::User(format!("{fallback}: {e}")),
    }
}

async fn get_document_tab(
    client: &GoogleClient,
    doc_id: &str,
    tab_id: &str,
    fallback: &str,
) -> Result<()> {
    let path = format!("documents/{}", util::seg(doc_id));
    let query = [
        ("includeTabsContent", "true".to_string()),
        (
            "suggestionsViewMode",
            "PREVIEW_WITHOUT_SUGGESTIONS".to_string(),
        ),
        ("fields", docs_batch::TAB_BODY_END_INDEX_FIELDS.to_string()),
    ];
    let doc = client
        .get_json(Api::Docs, &path, &query)
        .await
        .map_err(|e| wrap_docs_error(fallback, e))?;
    let target_tab = docs_batch::find_tab_by_id(&doc, tab_id)
        .ok_or_else(|| Error::User(format!("Tab with ID \"{tab_id}\" not found in document.")))?;
    let has_doc_tab = target_tab.get("documentTab").is_some_and(|v| !v.is_null());
    if !has_doc_tab {
        return Err(Error::User(format!(
            "Tab \"{tab_id}\" does not have content (may not be a document tab)."
        )));
    }
    Ok(())
}

fn build_location(index: u32, tab_id: Option<&str>) -> Value {
    let mut loc = json!({ "index": index });
    if let Some(tid) = tab_id {
        loc["tabId"] = Value::String(tid.to_string());
    }
    loc
}

fn build_range(start_index: u32, end_index: u32, tab_id: Option<&str>) -> Value {
    let mut range = json!({
        "startIndex": start_index,
        "endIndex": end_index,
    });
    if let Some(tid) = tab_id {
        range["tabId"] = Value::String(tid.to_string());
    }
    range
}

fn extract_suggest_fields(res: &Value) -> (Option<&str>, Vec<Value>) {
    let comment_state = res.get("commentUpdateState").and_then(Value::as_str);
    let suggestion_responses = res
        .get("suggestionResponses")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    (comment_state, suggestion_responses)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct InsertTextArgs {
    document_id: String,
    text: String,
    index: i64,
    tab_id: Option<String>,
    #[serde(default)]
    suggest_mode: bool,
}

pub async fn insert_text(ctx: &Ctx, args: Value) -> Result<String> {
    let args: InsertTextArgs = parse_args("insertText", args)?;
    util::validate_resource_id("documentId", &args.document_id)?;
    if util::u16len(&args.text) == 0 {
        return Err(Error::User(
            "text must contain at least 1 character.".to_string(),
        ));
    }
    let index = validate_positive_u32("index", args.index)?;
    let tab_id = non_empty_tab(args.tab_id.as_deref());

    let request = json!({
        "insertText": {
            "location": build_location(index, tab_id),
            "text": args.text,
        }
    });
    if args.suggest_mode {
        validate_suggest_mode_requests(std::slice::from_ref(&request))?;
    }

    let client = ctx.client().await?;
    if let Some(tid) = tab_id {
        get_document_tab(client, &args.document_id, tid, "Failed to insert text").await?;
    }

    let res = docs_batch::execute_batch_update(
        client,
        &args.document_id,
        vec![request],
        args.suggest_mode,
    )
    .await
    .map_err(|e| wrap_docs_error("Failed to insert text", e))?;

    let tab_suffix = tab_id
        .map(|tid| format!(" in tab {tid}"))
        .unwrap_or_default();
    if args.suggest_mode {
        let (state, responses) = extract_suggest_fields(&res);
        let note = docs_batch::suggest_mode_note(state, &responses);
        Ok(format!(
            "Successfully inserted text at index {index}{tab_suffix} as a suggestion.{note}"
        ))
    } else {
        Ok(format!(
            "Successfully inserted text at index {index}{tab_suffix}."
        ))
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct AppendTextArgs {
    document_id: String,
    text: String,
    #[serde(default = "default_true")]
    add_newline_if_needed: bool,
    tab_id: Option<String>,
    #[serde(default)]
    suggest_mode: bool,
}

pub async fn append_text(ctx: &Ctx, args: Value) -> Result<String> {
    let args: AppendTextArgs = parse_args("appendText", args)?;
    util::validate_resource_id("documentId", &args.document_id)?;
    if util::u16len(&args.text) == 0 {
        return Err(Error::User(
            "text must contain at least 1 character.".to_string(),
        ));
    }
    let tab_id = non_empty_tab(args.tab_id.as_deref());
    let needs_tabs_content = tab_id.is_some();

    let client = ctx.client().await?;
    let path = format!("documents/{}", util::seg(&args.document_id));
    let query = [
        (
            "includeTabsContent",
            if needs_tabs_content { "true" } else { "false" }.to_string(),
        ),
        (
            "suggestionsViewMode",
            if args.suggest_mode {
                "SUGGESTIONS_INLINE"
            } else {
                "PREVIEW_WITHOUT_SUGGESTIONS"
            }
            .to_string(),
        ),
        (
            "fields",
            if needs_tabs_content {
                docs_batch::TAB_BODY_END_INDEX_FIELDS.to_string()
            } else {
                "body(content(endIndex)),documentStyle(pageSize)".to_string()
            },
        ),
    ];

    let doc_info = client
        .get_json(Api::Docs, &path, &query)
        .await
        .map_err(|e| wrap_docs_error("Failed to append to doc", e))?;

    let body_content = if let Some(tid) = tab_id {
        let target_tab = docs_batch::find_tab_by_id(&doc_info, tid)
            .ok_or_else(|| Error::User(format!("Tab with ID \"{tid}\" not found in document.")))?;
        let doc_tab = target_tab
            .get("documentTab")
            .filter(|v| !v.is_null())
            .ok_or_else(|| {
                Error::User(format!(
                    "Tab \"{tid}\" does not have content (may not be a document tab)."
                ))
            })?;
        doc_tab
            .get("body")
            .and_then(|b| b.get("content"))
            .and_then(Value::as_array)
    } else {
        doc_info
            .get("body")
            .and_then(|b| b.get("content"))
            .and_then(Value::as_array)
    };

    let mut end_index: u32 = 1;
    if let Some(content) = body_content {
        if let Some(last_end) = content
            .last()
            .and_then(|el| el.get("endIndex"))
            .and_then(Value::as_u64)
            .filter(|&n| n > 0)
        {
            let clamped = u32::try_from(last_end).unwrap_or(u32::MAX);
            end_index = clamped.saturating_sub(1).max(1);
        }
    }

    let text_to_insert = if args.add_newline_if_needed && end_index > 1 {
        format!("\n{}", args.text)
    } else {
        args.text.clone()
    };

    let request = json!({
        "insertText": {
            "location": build_location(end_index, tab_id),
            "text": text_to_insert,
        }
    });
    if args.suggest_mode {
        validate_suggest_mode_requests(std::slice::from_ref(&request))?;
    }

    let res = docs_batch::execute_batch_update(
        client,
        &args.document_id,
        vec![request],
        args.suggest_mode,
    )
    .await
    .map_err(|e| wrap_docs_error("Failed to append to doc", e))?;

    let tab_part = tab_id
        .map(|tid| format!("tab {tid} in "))
        .unwrap_or_default();
    let base = format!(
        "Successfully appended text to {tab_part}document {}",
        args.document_id
    );
    if args.suggest_mode {
        let (state, responses) = extract_suggest_fields(&res);
        let note = docs_batch::suggest_mode_note(state, &responses);
        Ok(format!("{base} as a suggestion.{note}"))
    } else {
        Ok(format!("{base}."))
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct DeleteRangeArgs {
    document_id: String,
    start_index: i64,
    end_index: i64,
    tab_id: Option<String>,
    #[serde(default)]
    suggest_mode: bool,
}

pub async fn delete_range(ctx: &Ctx, args: Value) -> Result<String> {
    let args: DeleteRangeArgs = parse_args("deleteRange", args)?;
    util::validate_resource_id("documentId", &args.document_id)?;
    let (start_index, end_index) = validate_range(args.start_index, args.end_index)?;
    let tab_id = non_empty_tab(args.tab_id.as_deref());

    let request = json!({
        "deleteContentRange": {
            "range": build_range(start_index, end_index, tab_id),
        }
    });
    if args.suggest_mode {
        validate_suggest_mode_requests(std::slice::from_ref(&request))?;
    }

    let client = ctx.client().await?;
    if let Some(tid) = tab_id {
        get_document_tab(client, &args.document_id, tid, "Failed to delete range").await?;
    }

    let res = docs_batch::execute_batch_update(
        client,
        &args.document_id,
        vec![request],
        args.suggest_mode,
    )
    .await
    .map_err(|e| wrap_docs_error("Failed to delete range", e))?;

    let tab_suffix = tab_id
        .map(|tid| format!(" in tab {tid}"))
        .unwrap_or_default();
    let base =
        format!("Successfully deleted content in range {start_index}-{end_index}{tab_suffix}");
    if args.suggest_mode {
        let (state, responses) = extract_suggest_fields(&res);
        let note = docs_batch::suggest_mode_note(state, &responses);
        Ok(format!("{base} as a suggestion.{note}"))
    } else {
        Ok(format!("{base}."))
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RangeTarget {
    start_index: i64,
    end_index: i64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct TextFindTarget {
    text_to_find: String,
    #[serde(default = "default_one_i64")]
    match_instance: i64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct InsertionTarget {
    insertion_index: i64,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum ModifyTextTarget {
    Range(RangeTarget),
    Find(TextFindTarget),
    Insertion(InsertionTarget),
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
        if let Some(fs) = self.font_size {
            if !fs.is_finite() || fs < 1.0 {
                return Err(Error::User("fontSize must be a number >= 1.".to_string()));
            }
        }
        if let Some(fg) = self.foreground_color.as_deref() {
            if docs_batch::hex_to_rgb_color(fg).is_none() {
                return Err(Error::User(format!(
                    "Invalid foreground hex color format: {fg}"
                )));
            }
        }
        if let Some(bg) = self.background_color.as_deref() {
            if docs_batch::hex_to_rgb_color(bg).is_none() {
                return Err(Error::User(format!(
                    "Invalid background hex color format: {bg}"
                )));
            }
        }
        if let Some(url) = self.link_url.as_deref() {
            validate_http_url(url)?;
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

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ModifyTextArgs {
    document_id: String,
    target: ModifyTextTarget,
    text: Option<String>,
    style: Option<TextStyleArgs>,
    tab_id: Option<String>,
    #[serde(default)]
    suggest_mode: bool,
}

struct TextSegment {
    u16_units: Vec<u16>,
    start: u32,
}

fn collect_text_segments(content: &[Value], segments: &mut Vec<TextSegment>) {
    for element in content {
        if let Some(pe_list) = element
            .get("paragraph")
            .and_then(|p| p.get("elements"))
            .and_then(Value::as_array)
        {
            for pe in pe_list {
                let text = pe
                    .get("textRun")
                    .and_then(|tr| tr.get("content"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty());
                let start = pe
                    .get("startIndex")
                    .and_then(Value::as_u64)
                    .and_then(|n| u32::try_from(n).ok());
                let end = pe
                    .get("endIndex")
                    .and_then(Value::as_u64)
                    .and_then(|n| u32::try_from(n).ok());
                if let (Some(s), Some(st), true) = (text, start, end.is_some()) {
                    segments.push(TextSegment {
                        u16_units: s.encode_utf16().collect(),
                        start: st,
                    });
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
    doc_id: &str,
    text_to_find: &str,
    instance: usize,
    tab_id: Option<&str>,
) -> Result<Option<(u32, u32)>> {
    let needs_tabs_content = tab_id.is_some();
    let path = format!("documents/{}", util::seg(doc_id));
    let mut query = Vec::new();
    if needs_tabs_content {
        query.push(("includeTabsContent", "true".to_string()));
    }
    let fields = if needs_tabs_content {
        docs_batch::build_tabs_field_mask(&format!("documentTab({FIND_TEXT_RANGE_BODY_FIELDS})"))
    } else {
        FIND_TEXT_RANGE_BODY_FIELDS.to_string()
    };
    query.push(("fields", fields));

    let res = client
        .get_json(Api::Docs, &path, &query)
        .await
        .map_err(|e| match e {
            Error::Api { status: 404, .. } => Error::User(format!(
                "Document not found while searching text (ID: {doc_id})."
            )),
            Error::Api { status: 403, .. } => Error::User(format!(
                "Permission denied while searching text in doc {doc_id}."
            )),
            other => wrap_docs_error("Failed to retrieve doc for text searching", other),
        })?;

    let body_content = if let Some(tid) = tab_id {
        let target_tab = docs_batch::find_tab_by_id(&res, tid)
            .ok_or_else(|| Error::User(format!("Tab with ID \"{tid}\" not found in document.")))?;
        target_tab
            .get("documentTab")
            .and_then(|dt| dt.get("body"))
            .and_then(|b| b.get("content"))
            .and_then(Value::as_array)
            .ok_or_else(|| {
                Error::User(format!(
                    "Tab \"{tid}\" does not have content (may not be a document tab)."
                ))
            })?
    } else {
        let Some(c) = res
            .get("body")
            .and_then(|b| b.get("content"))
            .and_then(Value::as_array)
        else {
            return Ok(None);
        };
        c
    };

    let mut segments = Vec::new();
    collect_text_segments(body_content, &mut segments);
    segments.sort_by_key(|s| s.start);

    let full_u16: Vec<u16> = segments
        .iter()
        .flat_map(|s| s.u16_units.iter().copied())
        .collect();
    let needle_u16: Vec<u16> = text_to_find.encode_utf16().collect();
    if needle_u16.is_empty() || needle_u16.len() > full_u16.len() {
        return Ok(None);
    }

    let mut found_count = 0usize;
    let mut search_start = 0usize;
    while search_start + needle_u16.len() <= full_u16.len() {
        let Some(rel_idx) = full_u16[search_start..]
            .windows(needle_u16.len())
            .position(|w| w == needle_u16.as_slice())
        else {
            break;
        };
        let current_idx = search_start + rel_idx;
        found_count += 1;
        if found_count == instance {
            let target_start = u32::try_from(current_idx)
                .map_err(|_| Error::User("Document text index overflows u32.".to_string()))?;
            let target_end = current_idx
                .checked_add(needle_u16.len())
                .and_then(|v| u32::try_from(v).ok())
                .ok_or_else(|| Error::User("Document text index overflows u32.".to_string()))?;
            let mut mapped_start: Option<u32> = None;
            let mut mapped_end: Option<u32> = None;
            let mut current_pos: u32 = 0;

            for seg in &segments {
                let seg_start = current_pos;
                let seg_len = u32::try_from(seg.u16_units.len()).map_err(|_| {
                    Error::User("Document text segment length overflows u32.".to_string())
                })?;
                let seg_end = seg_start
                    .checked_add(seg_len)
                    .ok_or_else(|| Error::User("Document text index overflows u32.".to_string()))?;
                if mapped_start.is_none() && (seg_start..seg_end).contains(&target_start) {
                    let mapped =
                        seg.start
                            .checked_add(target_start - seg_start)
                            .ok_or_else(|| {
                                Error::User("Document text index overflows u32.".to_string())
                            })?;
                    mapped_start = Some(mapped);
                }
                if seg_end > seg_start {
                    let after_start = seg_start.checked_add(1).ok_or_else(|| {
                        Error::User("Document text index overflows u32.".to_string())
                    })?;
                    if (after_start..=seg_end).contains(&target_end) {
                        let mapped =
                            seg.start
                                .checked_add(target_end - seg_start)
                                .ok_or_else(|| {
                                    Error::User("Document text index overflows u32.".to_string())
                                })?;
                        mapped_end = Some(mapped);
                        break;
                    }
                }
                current_pos = seg_end;
            }

            if let (Some(s), Some(e)) = (mapped_start, mapped_end) {
                return Ok(Some((s, e)));
            }
            return Ok(None);
        }
        search_start = current_idx + 1;
    }

    Ok(None)
}

fn build_modify_text_requests(
    start_index: u32,
    end_index: Option<u32>,
    text: Option<&str>,
    style: Option<&TextStyleArgs>,
    tab_id: Option<&str>,
) -> Result<Vec<Value>> {
    let normalized_text = text.map(util::normalize_line_endings);
    let text_ref = normalized_text.as_deref();

    let mut requests = Vec::new();
    let has_non_empty_text = text_ref.is_some_and(|t| !t.is_empty());
    if !has_non_empty_text && style.is_none() {
        return Ok(requests);
    }

    if let (Some(end), Some(_)) = (end_index, text_ref) {
        requests.push(json!({
            "deleteContentRange": {
                "range": build_range(start_index, end, tab_id),
            }
        }));
    }

    if let Some(t) = text_ref.filter(|t| !t.is_empty()) {
        requests.push(json!({
            "insertText": {
                "location": build_location(start_index, tab_id),
                "text": t,
            }
        }));
    }

    if let Some(s) = style {
        let format_start = start_index;
        let format_end = if let Some(t) = text_ref {
            start_index.saturating_add(util::u16len(t))
        } else if let Some(end) = end_index {
            end
        } else {
            start_index
        };
        if format_end > format_start {
            let opts = s.as_options();
            if let Some(built) = docs_batch::build_update_text_style_request(
                format_start,
                format_end,
                &opts,
                tab_id,
            )? {
                requests.push(built.request);
            }
        }
    }

    Ok(requests)
}

pub async fn modify_text(ctx: &Ctx, args: Value) -> Result<String> {
    let args: ModifyTextArgs = parse_args("modifyText", args)?;
    util::validate_resource_id("documentId", &args.document_id)?;

    if args.text.is_none() && args.style.is_none() {
        return Err(Error::User(
            "At least one of text or style must be provided.".to_string(),
        ));
    }
    if let Some(style) = &args.style {
        style.validate()?;
    }

    match &args.target {
        ModifyTextTarget::Range(r) => {
            validate_range(r.start_index, r.end_index)?;
        }
        ModifyTextTarget::Find(f) => {
            if util::u16len(&f.text_to_find) == 0 {
                return Err(Error::User(
                    "textToFind must contain at least 1 character.".to_string(),
                ));
            }
            if f.match_instance < 1 {
                return Err(Error::User(
                    "matchInstance must be an integer >= 1.".to_string(),
                ));
            }
        }
        ModifyTextTarget::Insertion(ins) => {
            validate_positive_u32("insertionIndex", ins.insertion_index)?;
            if !args.text.as_deref().is_some_and(|t| !t.is_empty()) {
                return Err(Error::User(
                    "text is required when using insertionIndex target (no existing range to format)."
                        .to_string(),
                ));
            }
        }
    }

    let tab_id = non_empty_tab(args.tab_id.as_deref());
    let tab_suffix = tab_id
        .map(|tid| format!(" in tab {tid}"))
        .unwrap_or_default();
    let client = ctx.client().await?;

    if let Some(tid) = tab_id {
        get_document_tab(client, &args.document_id, tid, "Failed to modify text").await?;
    }

    let (start_index, end_index): (u32, Option<u32>) = match &args.target {
        ModifyTextTarget::Insertion(ins) => (
            validate_positive_u32("insertionIndex", ins.insertion_index)?,
            None,
        ),
        ModifyTextTarget::Range(r) => {
            let (s, e) = validate_range(r.start_index, r.end_index)?;
            (s, Some(e))
        }
        ModifyTextTarget::Find(f) => {
            let instance = usize::try_from(f.match_instance)
                .map_err(|_| Error::User("matchInstance is out of range.".to_string()))?;
            let found =
                find_text_range(client, &args.document_id, &f.text_to_find, instance, tab_id)
                    .await?
                    .ok_or_else(|| {
                        Error::User(format!(
                            "Could not find instance {} of text \"{}\"{tab_suffix}.",
                            f.match_instance, f.text_to_find
                        ))
                    })?;
            (found.0.max(1), Some(found.1))
        }
    };

    let requests = build_modify_text_requests(
        start_index,
        end_index,
        args.text.as_deref(),
        args.style.as_ref(),
        tab_id,
    )?;

    if requests.is_empty() {
        return Ok("No operations to perform.".to_string());
    }

    if args.suggest_mode {
        validate_suggest_mode_requests(&requests)?;
    }

    let res =
        docs_batch::execute_batch_update(client, &args.document_id, requests, args.suggest_mode)
            .await
            .map_err(|e| wrap_docs_error("Failed to modify text", e))?;

    let mut actions = Vec::new();
    if end_index.is_some() && args.text.is_some() {
        actions.push("replaced text");
    } else if args.text.is_some() {
        actions.push("inserted text");
    }
    if args.style.is_some() {
        actions.push("applied formatting");
    }

    let display_end = end_index.unwrap_or_else(|| {
        start_index.saturating_add(
            args.text
                .as_deref()
                .map(|t| util::u16len(&util::normalize_line_endings(t)))
                .unwrap_or(0),
        )
    });
    let base = format!(
        "Successfully {} at range {start_index}-{display_end}{tab_suffix}",
        actions.join(" and ")
    );
    if args.suggest_mode {
        let (state, responses) = extract_suggest_fields(&res);
        let note = docs_batch::suggest_mode_note(state, &responses);
        Ok(format!("{base} as suggestions.{note}"))
    } else {
        Ok(format!("{base}."))
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct FindAndReplaceArgs {
    document_id: String,
    find_text: String,
    replace_text: String,
    match_case: Option<bool>,
    tab_id: Option<String>,
    #[serde(default)]
    suggest_mode: bool,
}

pub async fn find_and_replace(ctx: &Ctx, args: Value) -> Result<String> {
    let args: FindAndReplaceArgs = parse_args("findAndReplace", args)?;
    util::validate_resource_id("documentId", &args.document_id)?;
    if util::u16len(&args.find_text) == 0 {
        return Err(Error::User(
            "findText must contain at least 1 character.".to_string(),
        ));
    }
    let tab_id = non_empty_tab(args.tab_id.as_deref());

    let mut replace_all = json!({
        "containsText": {
            "text": args.find_text,
            "matchCase": args.match_case.unwrap_or(false),
        },
        "replaceText": args.replace_text,
    });
    if let Some(tid) = tab_id {
        replace_all["tabsCriteria"] = json!({ "tabIds": [tid] });
    }
    let request = json!({ "replaceAllText": replace_all });

    if args.suggest_mode {
        validate_suggest_mode_requests(std::slice::from_ref(&request))?;
    }

    let client = ctx.client().await?;
    let res = docs_batch::execute_batch_update(
        client,
        &args.document_id,
        vec![request],
        args.suggest_mode,
    )
    .await
    .map_err(|e| wrap_docs_error("Failed to find and replace", e))?;

    let changed = res
        .get("replies")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|r| r.get("replaceAllText"))
        .and_then(|rat| rat.get("occurrencesChanged"))
        .and_then(Value::as_u64)
        .unwrap_or(0);

    let base = format!(
        "Replaced {changed} occurrence(s) of \"{}\" with \"{}\"",
        args.find_text, args.replace_text
    );
    if args.suggest_mode {
        let (state, responses) = extract_suggest_fields(&res);
        let note = docs_batch::suggest_mode_note_with_noops(state, &responses, changed == 0);
        Ok(format!("{base} as suggestions.{note}"))
    } else {
        Ok(format!("{base}."))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum ElementType {
    Paragraph,
    Table,
    List,
    Image,
}

impl ElementType {
    fn as_str(self) -> &'static str {
        match self {
            Self::Paragraph => "paragraph",
            Self::Table => "table",
            Self::List => "list",
            Self::Image => "image",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct FindElementArgs {
    document_id: String,
    text_query: Option<String>,
    element_type: Option<ElementType>,
}

struct ContiguousTextUnit {
    text_u16: Vec<u16>,
    map: Vec<u32>,
    first_index: u32,
}

fn collect_contiguous_units(items: &[Value], units: &mut Vec<ContiguousTextUnit>) -> Result<()> {
    for element in items {
        if let Some(pe_list) = element
            .get("paragraph")
            .and_then(|p| p.get("elements"))
            .and_then(Value::as_array)
        {
            let mut text_u16: Vec<u16> = Vec::new();
            let mut map: Vec<u32> = Vec::new();
            let flush = |text_u16: &mut Vec<u16>,
                         map: &mut Vec<u32>,
                         units: &mut Vec<ContiguousTextUnit>| {
                if let Some(&first_index) = map.first() {
                    units.push(ContiguousTextUnit {
                        text_u16: std::mem::take(text_u16),
                        map: std::mem::take(map),
                        first_index,
                    });
                } else {
                    text_u16.clear();
                    map.clear();
                }
            };

            for pe in pe_list {
                let content = pe
                    .get("textRun")
                    .and_then(|tr| tr.get("content"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty());
                let start = pe
                    .get("startIndex")
                    .and_then(Value::as_u64)
                    .and_then(|n| u32::try_from(n).ok());

                if let (Some(c), Some(pe_start)) = (content, start) {
                    if let Some(&last_idx) = map.last() {
                        if Some(pe_start) != last_idx.checked_add(1) {
                            flush(&mut text_u16, &mut map, units);
                        }
                    }
                    for (offset, code_unit) in c.encode_utf16().enumerate() {
                        let offset_u32 = u32::try_from(offset).map_err(|_| {
                            Error::User("Document text index overflows u32.".to_string())
                        })?;
                        let idx = pe_start.checked_add(offset_u32).ok_or_else(|| {
                            Error::User("Document text index overflows u32.".to_string())
                        })?;
                        text_u16.push(code_unit);
                        map.push(idx);
                    }
                } else {
                    flush(&mut text_u16, &mut map, units);
                }
            }
            flush(&mut text_u16, &mut map, units);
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
                            collect_contiguous_units(cell_content, units)?;
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

pub async fn find_element(ctx: &Ctx, args: Value) -> Result<String> {
    let args: FindElementArgs = parse_args("findElement", args)?;
    util::validate_resource_id("documentId", &args.document_id)?;

    if let Some(ref q) = args.text_query {
        if util::u16len(q) == 0 {
            return Err(Error::User(
                "textQuery must contain at least 1 character.".to_string(),
            ));
        }
    }
    if args.text_query.is_none() && args.element_type.is_none() {
        return Err(Error::User(
            "findElement requires at least one of \"textQuery\" or \"elementType\".".to_string(),
        ));
    }
    if let Some(et @ (ElementType::List | ElementType::Image)) = args.element_type {
        return Err(Error::User(format!(
            "elementType \"{}\" is not supported. Omit elementType and pass textQuery to locate content by text.",
            et.as_str()
        )));
    }

    let client = ctx.client().await?;
    let path = format!("documents/{}", util::seg(&args.document_id));
    let query = [("fields", FIND_ELEMENT_FIELDS.to_string())];
    let doc = client
        .get_json(Api::Docs, &path, &query)
        .await
        .map_err(|e| match e {
            Error::Api { status: 404, .. } => {
                Error::User(format!("Document not found (ID: {}).", args.document_id))
            }
            Error::Api { status: 403, .. } => Error::User(format!(
                "Permission denied for document {}.",
                args.document_id
            )),
            other => wrap_docs_error(
                "Failed to find elements: Failed to retrieve document for findElement",
                other,
            ),
        })?;

    let mut results: Vec<Value> = Vec::new();
    if let Some(content) = doc
        .get("body")
        .and_then(|b| b.get("content"))
        .and_then(Value::as_array)
    {
        if matches!(
            args.element_type,
            Some(ElementType::Paragraph | ElementType::Table)
        ) {
            for element in content {
                let (Some(start), Some(end)) = (
                    element.get("startIndex").and_then(Value::as_u64),
                    element.get("endIndex").and_then(Value::as_u64),
                ) else {
                    continue;
                };
                if args.element_type == Some(ElementType::Paragraph) {
                    if let Some(pe_list) = element
                        .get("paragraph")
                        .and_then(|p| p.get("elements"))
                        .and_then(Value::as_array)
                    {
                        let mut text = String::new();
                        for pe in pe_list {
                            if let Some(s) = pe
                                .get("textRun")
                                .and_then(|tr| tr.get("content"))
                                .and_then(Value::as_str)
                            {
                                text.push_str(s);
                            }
                        }
                        let trimmed = text.strip_suffix('\n').unwrap_or(&text);
                        let preview = util::truncate_utf16(trimmed, 120);
                        results.push(json!({
                            "type": "paragraph",
                            "startIndex": start,
                            "endIndex": end,
                            "text": preview,
                        }));
                    }
                } else if args.element_type == Some(ElementType::Table) {
                    if let Some(table) = element.get("table").filter(|v| !v.is_null()) {
                        let rows = table
                            .get("rows")
                            .and_then(Value::as_u64)
                            .map_or_else(|| "?".to_string(), |n| n.to_string());
                        let cols = table
                            .get("columns")
                            .and_then(Value::as_u64)
                            .map_or_else(|| "?".to_string(), |n| n.to_string());
                        results.push(json!({
                            "type": "table",
                            "startIndex": start,
                            "endIndex": end,
                            "text": format!("table {rows}x{cols}"),
                        }));
                    }
                }
            }
        }

        if let Some(ref text_query) = args.text_query {
            let mut units = Vec::new();
            collect_contiguous_units(content, &mut units)?;
            units.sort_by_key(|u| u.first_index);

            let query_u16: Vec<u16> = text_query.encode_utf16().collect();
            let mut instance: u32 = 0;
            for unit in &units {
                let mut from = 0usize;
                while from + query_u16.len() <= unit.text_u16.len() {
                    let Some(rel) = unit.text_u16[from..]
                        .windows(query_u16.len())
                        .position(|w| w == query_u16.as_slice())
                    else {
                        break;
                    };
                    let at = from + rel;
                    instance += 1;
                    let end_index = unit.map[at + query_u16.len() - 1]
                        .checked_add(1)
                        .ok_or_else(|| {
                            Error::User("Document text index overflows u32.".to_string())
                        })?;
                    results.push(json!({
                        "type": "text",
                        "instance": instance,
                        "startIndex": unit.map[at],
                        "endIndex": end_index,
                        "text": text_query,
                    }));
                    from = at + query_u16.len();
                }
            }
        }
    }

    if results.is_empty() {
        return Ok(format!(
            "No matching elements found (textQuery={}, elementType={}).",
            args.text_query.as_deref().unwrap_or("none"),
            args.element_type.map(ElementType::as_str).unwrap_or("none"),
        ));
    }

    serde_json::to_string_pretty(&json!({
        "count": results.len(),
        "elements": results,
    }))
    .map_err(|e| Error::User(format!("Failed to serialize findElement result: {e}")))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct InsertPageBreakArgs {
    document_id: String,
    index: i64,
    tab_id: Option<String>,
}

pub async fn insert_page_break(ctx: &Ctx, args: Value) -> Result<String> {
    let args: InsertPageBreakArgs = parse_args("insertPageBreak", args)?;
    util::validate_resource_id("documentId", &args.document_id)?;
    let index = validate_positive_u32("index", args.index)?;
    let tab_id = non_empty_tab(args.tab_id.as_deref());

    let client = ctx.client().await?;
    if let Some(tid) = tab_id {
        get_document_tab(
            client,
            &args.document_id,
            tid,
            "Failed to insert page break",
        )
        .await?;
    }

    let request = json!({
        "insertPageBreak": {
            "location": build_location(index, tab_id),
        }
    });
    docs_batch::execute_batch_update(client, &args.document_id, vec![request], false)
        .await
        .map_err(|e| wrap_docs_error("Failed to insert page break", e))?;

    let tab_suffix = tab_id
        .map(|tid| format!(" in tab {tid}"))
        .unwrap_or_default();
    Ok(format!(
        "Successfully inserted page break at index {index}{tab_suffix}."
    ))
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum InsertSectionType {
    #[default]
    NextPage,
    Continuous,
}

impl InsertSectionType {
    fn as_str(self) -> &'static str {
        match self {
            Self::NextPage => "NEXT_PAGE",
            Self::Continuous => "CONTINUOUS",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct InsertSectionBreakArgs {
    document_id: String,
    index: i64,
    #[serde(default)]
    section_type: InsertSectionType,
    tab_id: Option<String>,
}

pub async fn insert_section_break(ctx: &Ctx, args: Value) -> Result<String> {
    let args: InsertSectionBreakArgs = parse_args("insertSectionBreak", args)?;
    util::validate_resource_id("documentId", &args.document_id)?;
    let index = validate_positive_u32("index", args.index)?;
    let tab_id = non_empty_tab(args.tab_id.as_deref());

    let client = ctx.client().await?;
    if let Some(tid) = tab_id {
        get_document_tab(
            client,
            &args.document_id,
            tid,
            "Failed to insert section break",
        )
        .await?;
    }

    let st = args.section_type.as_str();
    let request = json!({
        "insertSectionBreak": {
            "location": build_location(index, tab_id),
            "sectionType": st,
        }
    });
    docs_batch::execute_batch_update(client, &args.document_id, vec![request], false)
        .await
        .map_err(|e| wrap_docs_error("Failed to insert section break", e))?;

    let tab_suffix = tab_id
        .map(|tid| format!(" in tab {tid}"))
        .unwrap_or_default();
    Ok(format!(
        "Successfully inserted {st} section break at index {index}{tab_suffix}."
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum UpdateSectionType {
    SectionTypeUnspecified,
    Continuous,
    NextPage,
}

impl UpdateSectionType {
    fn as_str(self) -> &'static str {
        match self {
            Self::SectionTypeUnspecified => "SECTION_TYPE_UNSPECIFIED",
            Self::Continuous => "CONTINUOUS",
            Self::NextPage => "NEXT_PAGE",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct UpdateSectionStyleArgs {
    document_id: String,
    start_index: i64,
    end_index: i64,
    flip_page_orientation: Option<bool>,
    section_type: Option<UpdateSectionType>,
    margin_top: Option<f64>,
    margin_bottom: Option<f64>,
    margin_left: Option<f64>,
    margin_right: Option<f64>,
    page_number_start: Option<i64>,
    tab_id: Option<String>,
}

pub async fn update_section_style(ctx: &Ctx, args: Value) -> Result<String> {
    let args: UpdateSectionStyleArgs = parse_args("updateSectionStyle", args)?;
    util::validate_resource_id("documentId", &args.document_id)?;
    let (start_index, end_index) = validate_range(args.start_index, args.end_index)?;
    let tab_id = non_empty_tab(args.tab_id.as_deref());

    let mut section_style = Map::new();
    let mut fields: Vec<&'static str> = Vec::new();

    if let Some(flip) = args.flip_page_orientation {
        section_style.insert("flipPageOrientation".to_string(), json!(flip));
        fields.push("flipPageOrientation");
    }
    if let Some(st) = args.section_type {
        section_style.insert("sectionType".to_string(), json!(st.as_str()));
        fields.push("sectionType");
    }
    for (field, val) in [
        ("marginTop", args.margin_top),
        ("marginBottom", args.margin_bottom),
        ("marginLeft", args.margin_left),
        ("marginRight", args.margin_right),
    ] {
        if let Some(v) = val {
            let mag = validate_non_negative_f64(field, v)?;
            section_style.insert(field.to_string(), json!({ "magnitude": mag, "unit": "PT" }));
            fields.push(field);
        }
    }
    if let Some(pns) = args.page_number_start {
        let p = validate_positive_u32("pageNumberStart", pns)?;
        section_style.insert("pageNumberStart".to_string(), json!(p));
        fields.push("pageNumberStart");
    }

    if fields.is_empty() {
        return Err(Error::User(
            "No section style options were provided. Set at least one of: flipPageOrientation, sectionType, marginTop, marginBottom, marginLeft, marginRight, pageNumberStart."
                .to_string(),
        ));
    }

    let client = ctx.client().await?;
    if let Some(tid) = tab_id {
        get_document_tab(
            client,
            &args.document_id,
            tid,
            "Failed to update section style",
        )
        .await?;
    }

    let request = json!({
        "updateSectionStyle": {
            "range": build_range(start_index, end_index, tab_id),
            "sectionStyle": Value::Object(section_style),
            "fields": fields.join(","),
        }
    });
    docs_batch::execute_batch_update(client, &args.document_id, vec![request], false)
        .await
        .map_err(|e| wrap_docs_error("Failed to update section style", e))?;

    let tab_suffix = tab_id
        .map(|tid| format!(" in tab {tid}"))
        .unwrap_or_default();
    Ok(format!(
        "Successfully updated section style ({}) for range {start_index}-{end_index}{tab_suffix}.",
        fields.join(", ")
    ))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ListSuggestionsArgs {
    document_id: String,
}

#[derive(Default)]
struct MarkerEntry {
    types: Vec<&'static str>,
    text_preview: String,
    tab_id: Option<String>,
}

#[derive(Default)]
struct OrderedMarkers {
    entries: Vec<(String, MarkerEntry)>,
    index: HashMap<String, usize>,
}

impl OrderedMarkers {
    fn entry_mut(&mut self, sid: &str, tab_id: Option<&str>) -> &mut MarkerEntry {
        if let Some(&idx) = self.index.get(sid) {
            &mut self.entries[idx].1
        } else {
            let idx = self.entries.len();
            self.index.insert(sid.to_string(), idx);
            self.entries.push((
                sid.to_string(),
                MarkerEntry {
                    types: Vec::new(),
                    text_preview: String::new(),
                    tab_id: tab_id.map(str::to_string),
                },
            ));
            &mut self.entries[idx].1
        }
    }

    fn add_type(&mut self, sid: &str, tab_id: Option<&str>, label: &'static str) {
        let entry = self.entry_mut(sid, tab_id);
        if !entry.types.contains(&label) {
            entry.types.push(label);
        }
    }

    fn apply_preview(
        &mut self,
        sid: &str,
        tab_id: Option<&str>,
        preview: &str,
        accumulate: bool,
        contributed: &mut HashSet<String>,
    ) {
        if preview.is_empty() || contributed.contains(sid) {
            return;
        }
        contributed.insert(sid.to_string());
        let entry = self.entry_mut(sid, tab_id);
        if accumulate {
            entry.text_preview.push_str(preview);
        } else if entry.text_preview.is_empty() {
            entry.text_preview = preview.to_string();
        }
    }

    fn get(&self, sid: &str) -> Option<&MarkerEntry> {
        self.index.get(sid).map(|&idx| &self.entries[idx].1)
    }
}

fn collect_markers(
    node: &Value,
    acc: &mut OrderedMarkers,
    tab_id: Option<&str>,
    preview: &str,
    accumulate: bool,
) {
    let Some(obj) = node.as_object() else {
        return;
    };
    let mut contributed = HashSet::new();

    for (field, label) in [
        ("suggestedInsertionIds", "insertion"),
        ("suggestedDeletionIds", "deletion"),
    ] {
        if let Some(arr) = obj.get(field).and_then(Value::as_array) {
            for sid_val in arr {
                if let Some(sid) = sid_val.as_str() {
                    acc.add_type(sid, tab_id, label);
                    acc.apply_preview(sid, tab_id, preview, accumulate, &mut contributed);
                }
            }
        }
    }

    if let Some(single) = obj
        .get("suggestedInsertionId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        acc.add_type(single, tab_id, "insertion");
        acc.apply_preview(single, tab_id, preview, accumulate, &mut contributed);
    }

    for &(field, label) in SUGGESTION_CHANGE_MAPS {
        if let Some(map) = obj.get(field).and_then(Value::as_object) {
            for sid in map.keys() {
                acc.add_type(sid, tab_id, label);
                acc.apply_preview(sid, tab_id, preview, accumulate, &mut contributed);
            }
        }
    }
}

fn collect_from_elements(elements: &[Value], acc: &mut OrderedMarkers, tab_id: Option<&str>) {
    for el in elements {
        if let Some(sb) = el.get("sectionBreak").filter(|v| v.is_object()) {
            collect_markers(sb, acc, tab_id, "", false);
        }
        if let Some(toc) = el.get("tableOfContents").filter(|v| v.is_object()) {
            collect_markers(toc, acc, tab_id, "", false);
            if let Some(toc_content) = toc.get("content").and_then(Value::as_array) {
                collect_from_elements(toc_content, acc, tab_id);
            }
        }
        if let Some(para) = el.get("paragraph").filter(|v| v.is_object()) {
            let pe_list = para.get("elements").and_then(Value::as_array);
            let mut text = String::new();
            if let Some(pes) = pe_list {
                for pe in pes {
                    if let Some(obj) = pe.as_object() {
                        for val in obj.values() {
                            if let Some(c) = val.get("content").and_then(Value::as_str) {
                                text.push_str(c);
                                break;
                            }
                        }
                    }
                }
            }
            collect_markers(para, acc, tab_id, &text, false);
            if let Some(pes) = pe_list {
                for pe in pes {
                    if let Some(obj) = pe.as_object() {
                        for sub in obj.values() {
                            if sub.is_object() {
                                let sub_content =
                                    sub.get("content").and_then(Value::as_str).unwrap_or("");
                                collect_markers(sub, acc, tab_id, sub_content, true);
                            }
                        }
                    }
                }
            }
        }
        if let Some(table) = el.get("table").filter(|v| v.is_object()) {
            collect_markers(table, acc, tab_id, "", false);
            if let Some(rows) = table.get("tableRows").and_then(Value::as_array) {
                for row in rows {
                    collect_markers(row, acc, tab_id, "", false);
                    if let Some(cells) = row.get("tableCells").and_then(Value::as_array) {
                        for cell in cells {
                            collect_markers(cell, acc, tab_id, "", false);
                            if let Some(cell_content) =
                                cell.get("content").and_then(Value::as_array)
                            {
                                collect_from_elements(cell_content, acc, tab_id);
                            }
                        }
                    }
                }
            }
        }
    }
}

fn collect_container_markers(
    container: &Value,
    acc: &mut OrderedMarkers,
    tab_id: Option<&str>,
    include_segments_and_resources: bool,
) {
    collect_markers(container, acc, tab_id, "", false);
    if let Some(body_content) = container
        .get("body")
        .and_then(|b| b.get("content"))
        .and_then(Value::as_array)
    {
        collect_from_elements(body_content, acc, tab_id);
    }
    if !include_segments_and_resources {
        return;
    }
    for seg_key in ["headers", "footers", "footnotes"] {
        if let Some(seg_map) = container.get(seg_key).and_then(Value::as_object) {
            for seg_val in seg_map.values() {
                if let Some(seg_content) = seg_val.get("content").and_then(Value::as_array) {
                    collect_from_elements(seg_content, acc, tab_id);
                }
            }
        }
    }
    for rm_key in ["lists", "inlineObjects", "positionedObjects"] {
        if let Some(rm_map) = container.get(rm_key).and_then(Value::as_object) {
            for res_val in rm_map.values() {
                collect_markers(res_val, acc, tab_id, "", false);
            }
        }
    }
}

fn walk_tabs_for_markers(
    tabs: &[Value],
    acc: &mut OrderedMarkers,
    include_segments_and_resources: bool,
) {
    for tab in tabs {
        if let Some(doc_tab) = tab.get("documentTab").filter(|v| v.is_object()) {
            let tid = tab
                .get("tabProperties")
                .and_then(|tp| tp.get("tabId"))
                .and_then(Value::as_str);
            collect_container_markers(doc_tab, acc, tid, include_segments_and_resources);
        }
        if let Some(children) = tab.get("childTabs").and_then(Value::as_array) {
            walk_tabs_for_markers(children, acc, include_segments_and_resources);
        }
    }
}

fn collect_top_level_tab_markers(tabs: &[Value], acc: &mut OrderedMarkers) {
    for tab in tabs {
        if let Some(doc_tab) = tab.get("documentTab").filter(|v| v.is_object()) {
            let tid = tab
                .get("tabProperties")
                .and_then(|tp| tp.get("tabId"))
                .and_then(Value::as_str);
            collect_container_markers(doc_tab, acc, tid, false);
        }
    }
}

struct SuggestionInfo {
    id: String,
    types: Vec<&'static str>,
    text_preview: String,
    tab_id: Option<String>,
    author: Option<String>,
    create_time: Option<String>,
}

fn is_comments_view_mode_error(err: &Error) -> bool {
    match err {
        Error::Api {
            status: 400,
            message,
        } => {
            let lower = message.to_ascii_lowercase();
            lower.contains("comments_view_mode") || lower.contains("commentsviewmode")
        }
        _ => false,
    }
}

fn markers_to_suggestion_list(markers: OrderedMarkers) -> Vec<SuggestionInfo> {
    markers
        .entries
        .into_iter()
        .map(|(id, entry)| SuggestionInfo {
            id,
            types: entry.types,
            text_preview: entry.text_preview,
            tab_id: entry.tab_id,
            author: None,
            create_time: None,
        })
        .collect()
}

pub async fn list_suggestions(ctx: &Ctx, args: Value) -> Result<String> {
    let args: ListSuggestionsArgs = parse_args("listSuggestions", args)?;
    util::validate_resource_id("documentId", &args.document_id)?;

    let client = ctx.client().await?;
    let path = format!("documents/{}", util::seg(&args.document_id));
    let query_with_comments = [
        ("includeTabsContent", "true".to_string()),
        ("suggestionsViewMode", "SUGGESTIONS_INLINE".to_string()),
        (
            "commentsViewMode",
            "COMMENTS_VIEW_MODE_INCLUDED".to_string(),
        ),
    ];

    let (suggestions, preview_degraded) = match client
        .get_json(Api::Docs, &path, &query_with_comments)
        .await
    {
        Ok(doc) => {
            let mut markers = OrderedMarkers::default();
            collect_container_markers(&doc, &mut markers, None, true);
            if let Some(tabs) = doc.get("tabs").and_then(Value::as_array) {
                walk_tabs_for_markers(tabs, &mut markers, true);
            }

            if let Some(threads) = doc.get("suggestions").and_then(Value::as_array) {
                let mut out: Vec<SuggestionInfo> = Vec::new();
                let mut index_by_id: HashMap<String, usize> = HashMap::new();
                for t in threads {
                    let is_open = t.get("status").and_then(Value::as_str) == Some("OPEN");
                    let Some(sid) = t.get("suggestionId").and_then(Value::as_str) else {
                        continue;
                    };
                    if !is_open {
                        continue;
                    }
                    let marker = markers.get(sid);
                    let author_obj = t.get("headPost").and_then(|hp| hp.get("author"));
                    let author = author_obj
                        .and_then(|a| a.get("displayName"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .or_else(|| {
                            author_obj
                                .and_then(|a| a.get("anonymous"))
                                .and_then(Value::as_bool)
                                .filter(|&anon| anon)
                                .map(|_| "Anonymous".to_string())
                        });
                    let text_preview = t
                        .get("summaryText")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .or_else(|| marker.map(|m| m.text_preview.clone()))
                        .unwrap_or_default();
                    let info = SuggestionInfo {
                        id: sid.to_string(),
                        types: marker.map(|m| m.types.clone()).unwrap_or_default(),
                        text_preview,
                        tab_id: marker.and_then(|m| m.tab_id.clone()),
                        author,
                        create_time: t
                            .get("headPost")
                            .and_then(|hp| hp.get("createTime"))
                            .and_then(Value::as_str)
                            .map(str::to_string),
                    };
                    if let Some(&pos) = index_by_id.get(sid) {
                        out[pos] = info;
                    } else {
                        index_by_id.insert(sid.to_string(), out.len());
                        out.push(info);
                    }
                }
                (out, false)
            } else {
                (markers_to_suggestion_list(markers), true)
            }
        }
        Err(err) if is_comments_view_mode_error(&err) => {
            let query_fallback = [
                ("includeTabsContent", "true".to_string()),
                ("suggestionsViewMode", "SUGGESTIONS_INLINE".to_string()),
            ];
            let doc = client
                .get_json(Api::Docs, &path, &query_fallback)
                .await
                .map_err(|e| wrap_docs_error("Failed to list suggestions", e))?;
            let mut markers = OrderedMarkers::default();
            collect_container_markers(&doc, &mut markers, None, false);
            if let Some(tabs) = doc.get("tabs").and_then(Value::as_array) {
                collect_top_level_tab_markers(tabs, &mut markers);
            }
            (markers_to_suggestion_list(markers), true)
        }
        Err(err) => {
            return Err(wrap_docs_error("Failed to list suggestions", err));
        }
    };

    let link = format!(
        "https://docs.google.com/document/d/{}/edit",
        args.document_id
    );
    if suggestions.is_empty() {
        return Ok(format!(
            "No pending suggestions found in document {}. Link: {link}",
            args.document_id
        ));
    }

    let mut lines = Vec::new();
    if preview_degraded {
        lines.push(
            "Note: suggestion-thread metadata unavailable. Showing inline markers only; author/dates unavailable."
                .to_string(),
        );
    }
    lines.push(format!(
        "Pending suggestions in document {}:",
        args.document_id
    ));
    for info in &suggestions {
        let types = if info.types.is_empty() {
            "suggestion".to_string()
        } else {
            info.types.join("+")
        };
        let tab = info
            .tab_id
            .as_deref()
            .map(|t| format!(" (tab: {t})"))
            .unwrap_or_default();
        let preview = info.text_preview.replace('\n', "\\n");
        let short = if util::u16len(&preview) > 80 {
            format!("{}...", util::truncate_utf16(&preview, 80))
        } else {
            preview
        };
        let rendered = if short.is_empty() {
            "(no text preview)".to_string()
        } else {
            format!("\"{short}\"")
        };
        let mut meta = Vec::new();
        if let Some(ref author) = info.author {
            meta.push(format!("author: {author}"));
        }
        if let Some(ref created) = info.create_time {
            meta.push(format!("created: {created}"));
        }
        let meta_str = if meta.is_empty() {
            String::new()
        } else {
            format!(" | {}", meta.join(", "))
        };
        lines.push(format!(
            "  {} | {types}{tab} | {rendered}{meta_str}",
            info.id
        ));
    }
    lines.push(format!("Link: {link}"));
    Ok(lines.join("\n"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum SuggestionAction {
    Accept,
    Reject,
    Delete,
}

impl SuggestionAction {
    fn as_str(self) -> &'static str {
        match self {
            Self::Accept => "accept",
            Self::Reject => "reject",
            Self::Delete => "delete",
        }
    }

    fn request_key(self) -> &'static str {
        match self {
            Self::Accept => "acceptSuggestion",
            Self::Reject => "rejectSuggestion",
            Self::Delete => "deleteSuggestion",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ManageSuggestionsArgs {
    document_id: String,
    action: SuggestionAction,
    suggestion_ids: Vec<String>,
}

pub async fn manage_suggestions(ctx: &Ctx, args: Value) -> Result<String> {
    let args: ManageSuggestionsArgs = parse_args("manageSuggestions", args)?;
    util::validate_resource_id("documentId", &args.document_id)?;
    if args.suggestion_ids.is_empty() {
        return Err(Error::User(
            "suggestionIds must contain at least 1 suggestion ID.".to_string(),
        ));
    }
    if args.suggestion_ids.iter().any(|sid| util::u16len(sid) == 0) {
        return Err(Error::User(
            "Each suggestion ID in suggestionIds must be non-empty.".to_string(),
        ));
    }

    let key = args.action.request_key();
    let requests: Vec<Value> = args
        .suggestion_ids
        .iter()
        .map(|sid| json!({ key: { "suggestionId": sid } }))
        .collect();

    let client = ctx.client().await?;
    let res = docs_batch::execute_batch_update(client, &args.document_id, requests, false)
        .await
        .map_err(|e| wrap_docs_error("Failed to manage suggestions", e))?;

    let state = res.get("commentUpdateState").and_then(Value::as_str);
    let link = format!(
        "https://docs.google.com/document/d/{}/edit",
        args.document_id
    );
    let action_str = args.action.as_str();
    let count = args.suggestion_ids.len();

    if state == Some("ALL_SAVED") {
        Ok(format!(
            "Successfully applied '{action_str}' to {count} suggestion(s) in document {}. Link: {link}",
            args.document_id
        ))
    } else {
        let rendered_state = state.unwrap_or("MISSING");
        Ok(format!(
            "Requested '{action_str}' on {count} suggestion(s), but the API did not confirm the change was saved (comment_update_state: {rendered_state}). Re-check with listSuggestions before assuming it applied. Link: {link}"
        ))
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ReplaceRangeWithMarkdownArgs {
    document_id: String,
    start_index: i64,
    end_index: i64,
    markdown: String,
    tab_id: Option<String>,
    #[serde(default)]
    suggest_mode: bool,
}

fn elapsed_ms(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

pub async fn replace_range_with_markdown(ctx: &Ctx, args: Value) -> Result<String> {
    let args: ReplaceRangeWithMarkdownArgs = parse_args("replaceRangeWithMarkdown", args)?;
    util::validate_resource_id("documentId", &args.document_id)?;
    let (start_index, end_index) = validate_range(args.start_index, args.end_index)?;

    let md_len = util::u16len(&args.markdown);
    if md_len == 0 {
        return Err(Error::User(
            "markdown must contain at least 1 character.".to_string(),
        ));
    }
    if md_len > MAX_MARKDOWN_U16_LEN {
        return Err(Error::User(format!(
            "markdown must be at most {MAX_MARKDOWN_U16_LEN} characters (got {md_len})."
        )));
    }
    let tab_id = non_empty_tab(args.tab_id.as_deref());

    let overall_start = Instant::now();
    let parse_start = Instant::now();
    let requests = to_docs::markdown_to_requests(&args.markdown, start_index, tab_id, false)?;
    let parse_elapsed_ms = elapsed_ms(parse_start);
    if requests.is_empty() {
        return Err(Error::User(
            "markdown must contain content that produces document updates.".to_string(),
        ));
    }

    if args.suggest_mode {
        validate_suggest_mode_requests(&requests)?;
    }

    let client = ctx.client().await?;
    let delete_request = json!({
        "deleteContentRange": {
            "range": build_range(start_index, end_index, tab_id),
        }
    });
    let delete_res = docs_batch::execute_batch_update(
        client,
        &args.document_id,
        vec![delete_request],
        args.suggest_mode,
    )
    .await
    .map_err(|e| wrap_docs_error("Failed to replace range with markdown", e))?;

    let requests_snapshot = requests.clone();
    let batch =
        docs_batch::execute_with_splitting(client, &args.document_id, requests, args.suggest_mode)
            .await
            .map_err(|err| {
                let base = wrap_docs_error("Failed to insert replacement markdown", err);
                if args.suggest_mode {
                    Error::User(format!(
                        "Deletion suggestion for range {start_index}-{end_index} in document (ID: {}) was already created, so the document is partially updated. {base}",
                        args.document_id
                    ))
                } else {
                    Error::User(format!(
                        "Range {start_index}-{end_index} in document (ID: {}) was already deleted, so the document is partially updated. {base}",
                        args.document_id
                    ))
                }
            })?;

    let total_elapsed_ms = elapsed_ms(overall_start);
    let debug_summary = docs_batch::format_insert_result(
        &requests_snapshot,
        parse_elapsed_ms,
        &batch,
        total_elapsed_ms,
    );
    let base = format!(
        "Successfully replaced range {start_index}-{end_index} with {md_len} characters of markdown.\n\n{debug_summary}"
    );
    if args.suggest_mode {
        let mut combined_suggestions = Vec::new();
        let mut combined_states = Vec::new();
        if let Some(arr) = delete_res
            .get("suggestionResponses")
            .and_then(Value::as_array)
        {
            combined_suggestions.extend(arr.iter().cloned());
        }
        combined_states.push(
            delete_res
                .get("commentUpdateState")
                .and_then(Value::as_str)
                .map(str::to_string),
        );
        combined_suggestions.extend(batch.suggestion_responses);
        if let Some(batch_state) = batch.comment_update_state {
            combined_states.push(Some(batch_state));
        }
        let final_state = docs_batch::combine_comment_update_states(&combined_states);
        let note = docs_batch::suggest_mode_note(Some(&final_state), &combined_suggestions);
        Ok(format!("{base}{note}"))
    } else {
        Ok(base)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::Ctx;
    use crate::google::Endpoints;
    use wiremock::matchers::{body_json, method, path, query_param, query_param_is_missing};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn mock_ctx(server: &MockServer) -> Ctx {
        Ctx::with_token(Endpoints::mock(&server.uri()), "test-token")
    }

    #[tokio::test]
    async fn insert_text_happy_path_suggest_mode_and_errors() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-1:batchUpdate"))
            .and(body_json(json!({
                "requests": [{
                    "insertText": {
                        "location": { "index": 5 },
                        "text": "Hello 🚀"
                    }
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let res = insert_text(
            &ctx,
            json!({ "documentId": "doc-1", "text": "Hello 🚀", "index": 5 }),
        )
        .await
        .expect("insert_text succeeds");
        assert_eq!(res, "Successfully inserted text at index 5.");

        // With tabId + suggestMode
        let server2 = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-2"))
            .and(query_param("includeTabsContent", "true"))
            .and(query_param(
                "suggestionsViewMode",
                "PREVIEW_WITHOUT_SUGGESTIONS",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "tabs": [{
                    "tabProperties": { "tabId": "t.1" },
                    "documentTab": { "body": { "content": [{ "endIndex": 10 }] } }
                }]
            })))
            .expect(1)
            .mount(&server2)
            .await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-2:batchUpdate"))
            .and(body_json(json!({
                "requests": [{
                    "insertText": {
                        "location": { "index": 3, "tabId": "t.1" },
                        "text": "Note"
                    }
                }],
                "writeControl": { "writeMode": "SUGGEST" }
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "commentUpdateState": "ALL_SAVED",
                "suggestionResponses": [{ "createdSuggestionIds": ["s-1"] }]
            })))
            .expect(1)
            .mount(&server2)
            .await;

        let ctx2 = mock_ctx(&server2);
        let sug_res = insert_text(
            &ctx2,
            json!({
                "documentId": "doc-2",
                "text": "Note",
                "index": 3,
                "tabId": "t.1",
                "suggestMode": true
            }),
        )
        .await
        .expect("suggest insert_text succeeds");
        assert_eq!(
            sug_res,
            "Successfully inserted text at index 3 in tab t.1 as a suggestion. Applied as suggested edits (comment_update_state: ALL_SAVED). Suggestion results: created: 1."
        );

        // Validation and 404 error mapping
        assert!(
            insert_text(&ctx, json!({ "documentId": ".", "text": "x", "index": 1 }))
                .await
                .is_err()
        );
        assert!(
            insert_text(&ctx, json!({ "documentId": "d", "text": "", "index": 1 }))
                .await
                .is_err()
        );
        assert!(
            insert_text(&ctx, json!({ "documentId": "d", "text": "x", "index": 0 }))
                .await
                .is_err()
        );
        assert!(insert_text(
            &ctx,
            json!({ "documentId": "d", "text": "x", "index": 1, "extra": true })
        )
        .await
        .is_err());

        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/missing:batchUpdate"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "error": { "code": 404, "message": "Requested entity was not found." }
            })))
            .mount(&server)
            .await;
        let err = insert_text(
            &ctx,
            json!({ "documentId": "missing", "text": "x", "index": 1 }),
        )
        .await
        .expect_err("404 mapped");
        assert_eq!(
            err.to_string(),
            "Document not found (ID: missing). Check the ID."
        );
    }

    #[tokio::test]
    async fn append_text_newline_empty_doc_clamping_and_suggest_mode() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-1"))
            .and(query_param("includeTabsContent", "false"))
            .and(query_param(
                "suggestionsViewMode",
                "PREVIEW_WITHOUT_SUGGESTIONS",
            ))
            .and(query_param(
                "fields",
                "body(content(endIndex)),documentStyle(pageSize)",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "body": { "content": [{ "endIndex": 12 }] }
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-1:batchUpdate"))
            .and(body_json(json!({
                "requests": [{
                    "insertText": {
                        "location": { "index": 11 },
                        "text": "\nMore text"
                    }
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let res = append_text(&ctx, json!({ "documentId": "doc-1", "text": "More text" }))
            .await
            .expect("append succeeds");
        assert_eq!(res, "Successfully appended text to document doc-1.");

        // Degenerate endIndex: 1 must clamp to index 1 and not add leading newline
        let server2 = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-empty"))
            .and(query_param("includeTabsContent", "true"))
            .and(query_param("suggestionsViewMode", "SUGGESTIONS_INLINE"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "tabs": [{
                    "tabProperties": { "tabId": "t.a" },
                    "documentTab": { "body": { "content": [{ "endIndex": 1 }] } }
                }]
            })))
            .mount(&server2)
            .await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-empty:batchUpdate"))
            .and(body_json(json!({
                "requests": [{
                    "insertText": {
                        "location": { "index": 1, "tabId": "t.a" },
                        "text": "First"
                    }
                }],
                "writeControl": { "writeMode": "SUGGEST" }
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "commentUpdateState": "ALL_SAVED"
            })))
            .mount(&server2)
            .await;

        let ctx2 = mock_ctx(&server2);
        let res2 = append_text(
            &ctx2,
            json!({
                "documentId": "doc-empty",
                "text": "First",
                "tabId": "t.a",
                "suggestMode": true
            }),
        )
        .await
        .expect("append tab suggest succeeds");
        assert!(res2.starts_with(
            "Successfully appended text to tab t.a in document doc-empty as a suggestion. Applied as suggested edits"
        ));

        // Validation & GET 403 error wrapping
        assert!(
            append_text(&ctx, json!({ "documentId": "doc-1", "text": "" }))
                .await
                .is_err()
        );
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-403"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": { "code": 403, "message": "Forbidden" }
            })))
            .mount(&server)
            .await;
        let err = append_text(&ctx, json!({ "documentId": "doc-403", "text": "x" }))
            .await
            .expect_err("403 wrapped");
        let expected_403 = "Failed to append to doc: Google API Error (403): Forbidden";
        assert_eq!(err.to_string(), expected_403);
    }

    #[tokio::test]
    async fn delete_range_happy_path_validation_and_errors() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-del:batchUpdate"))
            .and(body_json(json!({
                "requests": [{
                    "deleteContentRange": {
                        "range": { "startIndex": 2, "endIndex": 8 }
                    }
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let res = delete_range(
            &ctx,
            json!({ "documentId": "doc-del", "startIndex": 2, "endIndex": 8 }),
        )
        .await
        .expect("delete_range succeeds");
        assert_eq!(res, "Successfully deleted content in range 2-8.");

        // Validation
        assert!(delete_range(
            &ctx,
            json!({ "documentId": "d", "startIndex": 5, "endIndex": 5 })
        )
        .await
        .is_err());
        assert!(delete_range(
            &ctx,
            json!({ "documentId": "d", "startIndex": 0, "endIndex": 5 })
        )
        .await
        .is_err());

        // 403 error mapping
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-403:batchUpdate"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": { "code": 403, "message": "Forbidden" }
            })))
            .mount(&server)
            .await;
        let err = delete_range(
            &ctx,
            json!({ "documentId": "doc-403", "startIndex": 1, "endIndex": 4 }),
        )
        .await
        .expect_err("403 mapped");
        assert!(err.to_string().contains("Permission denied for document"));
    }

    #[tokio::test]
    async fn modify_text_range_find_insertion_and_utf16_indices() {
        let server = MockServer::start().await;
        // "🚀 café" -> 🚀(2) + ' '(1) + c(1) + a(1) + f(1) + é(1) = 7 UTF-16 code units
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-mod:batchUpdate"))
            .and(body_json(json!({
                "requests": [
                    {
                        "deleteContentRange": {
                            "range": { "startIndex": 3, "endIndex": 8 }
                        }
                    },
                    {
                        "insertText": {
                            "location": { "index": 3 },
                            "text": "🚀 café"
                        }
                    },
                    {
                        "updateTextStyle": {
                            "range": { "startIndex": 3, "endIndex": 10 },
                            "textStyle": {
                                "bold": true,
                                "foregroundColor": {
                                    "color": {
                                        "rgbColor": { "red": 1.0, "green": 0.0, "blue": 0.0 }
                                    }
                                },
                                "link": { "url": "https://example.com/docs" }
                            },
                            "fields": "bold,foregroundColor,link"
                        }
                    }
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let res = modify_text(
            &ctx,
            json!({
                "documentId": "doc-mod",
                "target": { "startIndex": 3, "endIndex": 8 },
                "text": "🚀 café",
                "style": {
                    "bold": true,
                    "foregroundColor": "#F00",
                    "linkUrl": "https://example.com/docs"
                }
            }),
        )
        .await
        .expect("modify_text range succeeds");
        assert_eq!(
            res,
            "Successfully replaced text and applied formatting at range 3-8."
        );

        // Text find target with matchInstance: 2 and surrogate pair offset
        let server2 = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-find"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "body": {
                    "content": [{
                        "paragraph": {
                            "elements": [
                                { "startIndex": 1, "endIndex": 10, "textRun": { "content": "🚀 hit a " } },
                                { "startIndex": 10, "endIndex": 15, "textRun": { "content": "hit!\n" } }
                            ]
                        }
                    }]
                }
            })))
            .mount(&server2)
            .await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-find:batchUpdate"))
            .and(body_json(json!({
                "requests": [{
                    "updateTextStyle": {
                        "range": { "startIndex": 10, "endIndex": 13 },
                        "textStyle": { "italic": true },
                        "fields": "italic"
                    }
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .mount(&server2)
            .await;

        let ctx2 = mock_ctx(&server2);
        let res2 = modify_text(
            &ctx2,
            json!({
                "documentId": "doc-find",
                "target": { "textToFind": "hit", "matchInstance": 2 },
                "style": { "italic": true }
            }),
        )
        .await
        .expect("modify_text find succeeds");
        assert_eq!(res2, "Successfully applied formatting at range 10-13.");

        // Validation checks
        assert!(modify_text(
            &ctx,
            json!({ "documentId": "d", "target": { "startIndex": 1, "endIndex": 3 } })
        )
        .await
        .is_err());
        assert!(modify_text(
            &ctx,
            json!({
                "documentId": "d",
                "target": { "insertionIndex": 1 },
                "style": { "bold": true }
            })
        )
        .await
        .is_err());
        assert!(modify_text(
            &ctx,
            json!({
                "documentId": "d",
                "target": { "startIndex": 1, "endIndex": 3 },
                "style": { "linkUrl": "javascript:alert(1)" }
            })
        )
        .await
        .is_err());
        assert!(modify_text(
            &ctx,
            json!({
                "documentId": "d",
                "target": { "startIndex": 1, "endIndex": 3 },
                "style": { "foregroundColor": "bad" }
            })
        )
        .await
        .is_err());

        // Not found error
        let not_found = modify_text(
            &ctx2,
            json!({
                "documentId": "doc-find",
                "target": { "textToFind": "absent" },
                "style": { "bold": true }
            }),
        )
        .await
        .expect_err("absent text errors");
        assert!(not_found.to_string().contains("Could not find instance 1"));

        // Insertion target
        let server3 = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-ins:batchUpdate"))
            .and(body_json(json!({
                "requests": [
                    {
                        "insertText": {
                            "location": { "index": 4 },
                            "text": "abc"
                        }
                    },
                    {
                        "updateTextStyle": {
                            "range": { "startIndex": 4, "endIndex": 7 },
                            "textStyle": { "underline": true },
                            "fields": "underline"
                        }
                    }
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server3)
            .await;
        let ctx3 = mock_ctx(&server3);
        let ins_out = modify_text(
            &ctx3,
            json!({
                "documentId": "doc-ins",
                "target": { "insertionIndex": 4 },
                "text": "abc",
                "style": { "underline": true }
            }),
        )
        .await
        .expect("modify_text insertion succeeds");
        assert_eq!(
            ins_out,
            "Successfully inserted text and applied formatting at range 4-7."
        );
    }

    #[tokio::test]
    async fn find_and_replace_happy_path_noop_suggest_and_validation() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-rep:batchUpdate"))
            .and(body_json(json!({
                "requests": [{
                    "replaceAllText": {
                        "containsText": { "text": "foo", "matchCase": true },
                        "replaceText": "bar",
                        "tabsCriteria": { "tabIds": ["t.1"] }
                    }
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "replies": [{ "replaceAllText": { "occurrencesChanged": 3 } }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let res = find_and_replace(
            &ctx,
            json!({
                "documentId": "doc-rep",
                "findText": "foo",
                "replaceText": "bar",
                "matchCase": true,
                "tabId": "t.1"
            }),
        )
        .await
        .expect("find_and_replace succeeds");
        assert_eq!(res, "Replaced 3 occurrence(s) of \"foo\" with \"bar\".");

        // Suggest mode zero matches -> NO_UPDATES_REQUESTED should not emit WARNING
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-noop:batchUpdate"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "replies": [{ "replaceAllText": { "occurrencesChanged": 0 } }],
                "commentUpdateState": "NO_UPDATES_REQUESTED"
            })))
            .mount(&server)
            .await;

        let noop_res = find_and_replace(
            &ctx,
            json!({
                "documentId": "doc-noop",
                "findText": "zzz",
                "replaceText": "",
                "suggestMode": true
            }),
        )
        .await
        .expect("noop suggest succeeds");
        assert!(noop_res.contains("nothing matched"));
        assert!(!noop_res.contains("WARNING"));

        // Validation & error mapping
        assert!(find_and_replace(
            &ctx,
            json!({ "documentId": "d", "findText": "", "replaceText": "a" })
        )
        .await
        .is_err());
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-404:batchUpdate"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "error": { "code": 404, "message": "Not found" }
            })))
            .mount(&server)
            .await;
        assert!(find_and_replace(
            &ctx,
            json!({ "documentId": "doc-404", "findText": "a", "replaceText": "b" })
        )
        .await
        .is_err());
    }

    #[tokio::test]
    async fn find_element_structural_text_query_and_utf16_gap_handling() {
        let server = MockServer::start().await;
        let long_para = format!("{}日本語\n", "🚀".repeat(65)); // 130 UTF-16 units before 日本語
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-fe"))
            .and(query_param("fields", FIND_ELEMENT_FIELDS))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "body": {
                    "content": [
                        {
                            "startIndex": 1,
                            "endIndex": 135,
                            "paragraph": {
                                "elements": [
                                    { "startIndex": 1, "endIndex": 135, "textRun": { "content": long_para } }
                                ]
                            }
                        },
                        {
                            "startIndex": 135,
                            "endIndex": 155,
                            "paragraph": {
                                "elements": [
                                    { "startIndex": 135, "endIndex": 137, "textRun": { "content": "ab" } },
                                    { "startIndex": 137, "endIndex": 140, "textRun": { "content": "cd " } },
                                    { "startIndex": 140, "endIndex": 142, "textRun": { "content": "ab" } },
                                    { "startIndex": 142, "endIndex": 143, "inlineObjectElement": {} },
                                    { "startIndex": 143, "endIndex": 145, "textRun": { "content": "cd" } },
                                    { "startIndex": 145, "endIndex": 150, "textRun": { "content": "abcd\n" } }
                                ]
                            }
                        },
                        {
                            "startIndex": 155,
                            "endIndex": 180,
                            "table": {
                                "rows": 2,
                                "columns": 3,
                                "tableRows": [{
                                    "tableCells": [
                                        {
                                            "content": [{
                                                "paragraph": {
                                                    "elements": [
                                                        { "startIndex": 160, "endIndex": 166, "textRun": { "content": "abcd\n" } }
                                                    ]
                                                }
                                            }]
                                        },
                                        {
                                            "content": [{
                                                "paragraph": {
                                                    "elements": [
                                                        { "startIndex": 170, "endIndex": 172, "textRun": { "content": "ab" } },
                                                        { "startIndex": 175, "endIndex": 177, "textRun": { "content": "cd\n" } }
                                                    ]
                                                }
                                            }]
                                        }
                                    ]
                                }]
                            }
                        }
                    ]
                }
            })))
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let para_out = find_element(
            &ctx,
            json!({ "documentId": "doc-fe", "elementType": "paragraph" }),
        )
        .await
        .expect("paragraph listing succeeds");
        let parsed: Value = serde_json::from_str(&para_out).expect("valid json");
        assert_eq!(parsed["count"], 2);
        assert_eq!(parsed["elements"][0]["type"], "paragraph");
        assert_eq!(
            util::u16len(
                parsed["elements"][0]["text"]
                    .as_str()
                    .expect("paragraph text")
            ),
            120
        );

        let text_out = find_element(&ctx, json!({ "documentId": "doc-fe", "textQuery": "abcd" }))
            .await
            .expect("text search succeeds");
        let parsed_text: Value = serde_json::from_str(&text_out).expect("valid json");
        assert_eq!(parsed_text["count"], 3);
        assert_eq!(parsed_text["elements"][0]["startIndex"], 135);
        assert_eq!(parsed_text["elements"][0]["endIndex"], 139);
        assert_eq!(parsed_text["elements"][1]["startIndex"], 145);
        assert_eq!(parsed_text["elements"][1]["endIndex"], 149);
        assert_eq!(parsed_text["elements"][2]["startIndex"], 160);
        assert_eq!(parsed_text["elements"][2]["endIndex"], 164);

        let none_out = find_element(
            &ctx,
            json!({ "documentId": "doc-fe", "textQuery": "missing" }),
        )
        .await
        .expect("empty search succeeds");
        assert_eq!(
            none_out,
            "No matching elements found (textQuery=missing, elementType=none)."
        );

        // Validation & errors
        assert!(find_element(&ctx, json!({ "documentId": "doc-fe" }))
            .await
            .is_err());
        assert!(find_element(
            &ctx,
            json!({ "documentId": "doc-fe", "elementType": "list" })
        )
        .await
        .is_err());
        assert!(
            find_element(&ctx, json!({ "documentId": "doc-fe", "textQuery": "" }))
                .await
                .is_err()
        );
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-404"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "error": { "code": 404, "message": "Missing" }
            })))
            .mount(&server)
            .await;
        assert_eq!(
            find_element(&ctx, json!({ "documentId": "doc-404", "textQuery": "a" }))
                .await
                .expect_err("404 mapped")
                .to_string(),
            "Document not found (ID: doc-404)."
        );
    }

    #[tokio::test]
    async fn insert_page_break_and_section_break_happy_paths_and_errors() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-pb:batchUpdate"))
            .and(body_json(json!({
                "requests": [{ "insertPageBreak": { "location": { "index": 4 } } }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let pb = insert_page_break(&ctx, json!({ "documentId": "doc-pb", "index": 4 }))
            .await
            .expect("page break ok");
        assert_eq!(pb, "Successfully inserted page break at index 4.");

        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-sb"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "tabs": [{
                    "tabProperties": { "tabId": "t.2" },
                    "documentTab": { "body": { "content": [{ "endIndex": 20 }] } }
                }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-sb:batchUpdate"))
            .and(body_json(json!({
                "requests": [{
                    "insertSectionBreak": {
                        "location": { "index": 10, "tabId": "t.2" },
                        "sectionType": "CONTINUOUS"
                    }
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let sb = insert_section_break(
            &ctx,
            json!({
                "documentId": "doc-sb",
                "index": 10,
                "sectionType": "CONTINUOUS",
                "tabId": "t.2"
            }),
        )
        .await
        .expect("section break ok");
        assert_eq!(
            sb,
            "Successfully inserted CONTINUOUS section break at index 10 in tab t.2."
        );

        assert!(
            insert_page_break(&ctx, json!({ "documentId": "d", "index": 0 }))
                .await
                .is_err()
        );
        assert!(insert_section_break(
            &ctx,
            json!({ "documentId": "d", "index": 1, "sectionType": "BAD" })
        )
        .await
        .is_err());

        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-403:batchUpdate"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": { "code": 403, "message": "Forbidden" }
            })))
            .mount(&server)
            .await;
        assert!(
            insert_page_break(&ctx, json!({ "documentId": "doc-403", "index": 1 }))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn update_section_style_happy_path_validation_and_errors() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-sec:batchUpdate"))
            .and(body_json(json!({
                "requests": [{
                    "updateSectionStyle": {
                        "range": { "startIndex": 5, "endIndex": 25 },
                        "sectionStyle": {
                            "flipPageOrientation": true,
                            "sectionType": "NEXT_PAGE",
                            "marginTop": { "magnitude": 36.0, "unit": "PT" },
                            "pageNumberStart": 1
                        },
                        "fields": "flipPageOrientation,sectionType,marginTop,pageNumberStart"
                    }
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let res = update_section_style(
            &ctx,
            json!({
                "documentId": "doc-sec",
                "startIndex": 5,
                "endIndex": 25,
                "flipPageOrientation": true,
                "sectionType": "NEXT_PAGE",
                "marginTop": 36.0,
                "pageNumberStart": 1
            }),
        )
        .await
        .expect("update_section_style ok");
        assert_eq!(
            res,
            "Successfully updated section style (flipPageOrientation, sectionType, marginTop, pageNumberStart) for range 5-25."
        );

        // Validation
        assert!(update_section_style(
            &ctx,
            json!({ "documentId": "d", "startIndex": 1, "endIndex": 5 })
        )
        .await
        .is_err());
        assert!(update_section_style(
            &ctx,
            json!({
                "documentId": "d",
                "startIndex": 5,
                "endIndex": 5,
                "flipPageOrientation": true
            })
        )
        .await
        .is_err());
        assert!(update_section_style(
            &ctx,
            json!({
                "documentId": "d",
                "startIndex": 1,
                "endIndex": 5,
                "marginLeft": -1.0
            })
        )
        .await
        .is_err());

        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-400:batchUpdate"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "error": { "code": 400, "message": "Invalid requests[0]: bad range" }
            })))
            .mount(&server)
            .await;
        let err = update_section_style(
            &ctx,
            json!({
                "documentId": "doc-400",
                "startIndex": 1,
                "endIndex": 5,
                "flipPageOrientation": true
            }),
        )
        .await
        .expect_err("400 invalid requests mapped");
        assert!(err
            .to_string()
            .contains("Invalid request sent to Google Docs API"));
    }

    #[tokio::test]
    async fn list_suggestions_full_degraded_and_empty() {
        let server = MockServer::start().await;
        let long_preview = format!("{}end", "🚀".repeat(45)); // > 80 UTF-16 units
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-sug"))
            .and(query_param("includeTabsContent", "true"))
            .and(query_param("suggestionsViewMode", "SUGGESTIONS_INLINE"))
            .and(query_param(
                "commentsViewMode",
                "COMMENTS_VIEW_MODE_INCLUDED",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "tabs": [{
                    "tabProperties": { "tabId": "t.0" },
                    "childTabs": [{
                        "tabProperties": { "tabId": "t.child" },
                        "documentTab": {
                            "body": {
                                "content": [{
                                    "paragraph": {
                                        "elements": [{
                                            "textRun": {
                                                "content": long_preview,
                                                "suggestedInsertionIds": ["sug.1"]
                                            }
                                        }]
                                    }
                                }]
                            }
                        }
                    }]
                }],
                "suggestions": [
                    {
                        "suggestionId": "sug.1",
                        "status": "OPEN",
                        "headPost": {
                            "author": { "displayName": "Example Author" },
                            "createTime": "2026-01-01T00:00:00Z"
                        }
                    },
                    {
                        "suggestionId": "sug.closed",
                        "status": "ACCEPTED"
                    }
                ]
            })))
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let out = list_suggestions(&ctx, json!({ "documentId": "doc-sug" }))
            .await
            .expect("list_suggestions full ok");
        assert!(out.contains("Pending suggestions in document doc-sug:"));
        assert!(out.contains("sug.1 | insertion (tab: t.child) |"));
        assert!(out.contains("...\" | author: Example Author, created: 2026-01-01T00:00:00Z"));
        assert!(!out.contains("sug.closed"));

        // Degraded fallback when commentsViewMode is rejected with 400
        let server2 = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-deg"))
            .and(query_param(
                "commentsViewMode",
                "COMMENTS_VIEW_MODE_INCLUDED",
            ))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "error": { "code": 400, "message": "Invalid value for comments_view_mode" }
            })))
            .mount(&server2)
            .await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-deg"))
            .and(query_param_is_missing("commentsViewMode"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "body": {
                    "content": [{
                        "paragraph": {
                            "elements": [{
                                "textRun": {
                                    "content": "Deleted phrase",
                                    "suggestedDeletionIds": ["sug.2"]
                                }
                            }]
                        }
                    }]
                }
            })))
            .mount(&server2)
            .await;

        let ctx2 = mock_ctx(&server2);
        let deg_out = list_suggestions(&ctx2, json!({ "documentId": "doc-deg" }))
            .await
            .expect("degraded fallback ok");
        assert!(deg_out.contains("Note: suggestion-thread metadata unavailable."));
        assert!(deg_out.contains("sug.2 | deletion | \"Deleted phrase\""));

        // Empty suggestions + validation
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-none"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "suggestions": []
            })))
            .mount(&server2)
            .await;
        let none_out = list_suggestions(&ctx2, json!({ "documentId": "doc-none" }))
            .await
            .expect("empty suggestions ok");
        assert_eq!(
            none_out,
            "No pending suggestions found in document doc-none. Link: https://docs.google.com/document/d/doc-none/edit"
        );
        assert!(list_suggestions(&ctx2, json!({ "documentId": "" }))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn manage_suggestions_accept_reject_warning_and_validation() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-ms:batchUpdate"))
            .and(body_json(json!({
                "requests": [
                    { "acceptSuggestion": { "suggestionId": "s1" } },
                    { "acceptSuggestion": { "suggestionId": "s2" } }
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "commentUpdateState": "ALL_SAVED"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let ok_msg = manage_suggestions(
            &ctx,
            json!({
                "documentId": "doc-ms",
                "action": "accept",
                "suggestionIds": ["s1", "s2"]
            }),
        )
        .await
        .expect("accept ok");
        assert_eq!(
            ok_msg,
            "Successfully applied 'accept' to 2 suggestion(s) in document doc-ms. Link: https://docs.google.com/document/d/doc-ms/edit"
        );

        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-warn:batchUpdate"))
            .and(body_json(json!({
                "requests": [{ "deleteSuggestion": { "suggestionId": "s9" } }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .mount(&server)
            .await;
        let warn_msg = manage_suggestions(
            &ctx,
            json!({
                "documentId": "doc-warn",
                "action": "delete",
                "suggestionIds": ["s9"]
            }),
        )
        .await
        .expect("delete warn ok");
        assert!(warn_msg.contains("comment_update_state: MISSING"));

        // Validation & error mapping
        assert!(manage_suggestions(
            &ctx,
            json!({ "documentId": "d", "action": "accept", "suggestionIds": [] })
        )
        .await
        .is_err());
        assert!(manage_suggestions(
            &ctx,
            json!({ "documentId": "d", "action": "accept", "suggestionIds": [""] })
        )
        .await
        .is_err());
        assert!(manage_suggestions(
            &ctx,
            json!({ "documentId": "d", "action": "merge", "suggestionIds": ["s1"] })
        )
        .await
        .is_err());
    }

    #[tokio::test]
    async fn replace_range_with_markdown_happy_path_partial_write_and_suggest_mode() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-rrm:batchUpdate"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let md = "Hello **🚀**";
        let out = replace_range_with_markdown(
            &ctx,
            json!({
                "documentId": "doc-rrm",
                "startIndex": 5,
                "endIndex": 12,
                "markdown": md
            }),
        )
        .await
        .expect("replace_range_with_markdown succeeds");
        let expected_len = util::u16len(md);
        assert!(out.starts_with(&format!(
            "Successfully replaced range 5-12 with {expected_len} characters of markdown."
        )));
        assert!(out.contains("Markdown insert completed in"));

        let received = server.received_requests().await.expect("requests");
        assert!(received.len() >= 2);
        let del_body: Value = serde_json::from_slice(&received[0].body).expect("delete json");
        assert_eq!(
            del_body,
            json!({
                "requests": [{
                    "deleteContentRange": {
                        "range": { "startIndex": 5, "endIndex": 12 }
                    }
                }]
            })
        );

        // Partial write: delete succeeds, insert fails -> must report deletion happened
        let server2 = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-partial:batchUpdate"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .up_to_n_times(1)
            .mount(&server2)
            .await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-partial:batchUpdate"))
            .respond_with(ResponseTemplate::new(500).set_body_json(json!({
                "error": { "code": 500, "message": "Backend Error" }
            })))
            .mount(&server2)
            .await;

        let ctx2 = mock_ctx(&server2);
        let partial_err = replace_range_with_markdown(
            &ctx2,
            json!({
                "documentId": "doc-partial",
                "startIndex": 2,
                "endIndex": 9,
                "markdown": "New **text**"
            }),
        )
        .await
        .expect_err("partial failure returns error");
        let msg = partial_err.to_string();
        assert!(msg.contains("Range 2-9 in document (ID: doc-partial) was already deleted"));

        // Suggest mode combines delete commentUpdateState with insert commentUpdateState
        let server3 = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-sugmix:batchUpdate"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "commentUpdateState": "PARTIAL_SAVE",
                "suggestionResponses": [{ "createdSuggestionIds": ["s-del"] }]
            })))
            .up_to_n_times(1)
            .mount(&server3)
            .await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-sugmix:batchUpdate"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "commentUpdateState": "ALL_SAVED",
                "suggestionResponses": [{ "createdSuggestionIds": ["s-ins"] }]
            })))
            .mount(&server3)
            .await;

        let ctx3 = mock_ctx(&server3);
        let mix_out = replace_range_with_markdown(
            &ctx3,
            json!({
                "documentId": "doc-sugmix",
                "startIndex": 1,
                "endIndex": 4,
                "markdown": "Hi",
                "suggestMode": true
            }),
        )
        .await
        .expect("suggest mode mixed state ok");
        assert!(mix_out.contains("comment_update_state: PARTIAL_SAVE"));
        assert!(mix_out.contains("created: 2"));

        // Validation
        assert!(replace_range_with_markdown(
            &ctx,
            json!({ "documentId": "d", "startIndex": 5, "endIndex": 5, "markdown": "a" })
        )
        .await
        .is_err());
        assert!(replace_range_with_markdown(
            &ctx,
            json!({ "documentId": "d", "startIndex": 1, "endIndex": 3, "markdown": "" })
        )
        .await
        .is_err());
    }

    #[tokio::test]
    async fn documents_get_failures_use_tool_error_prefix() {
        let server = MockServer::start().await;
        for doc_path in [
            "/docs/v1/documents/doc-it",
            "/docs/v1/documents/doc-at",
            "/docs/v1/documents/doc-dr",
            "/docs/v1/documents/doc-mt",
            "/docs/v1/documents/doc-pb",
            "/docs/v1/documents/doc-sb",
            "/docs/v1/documents/doc-us",
            "/docs/v1/documents/doc-ls",
        ] {
            Mock::given(method("GET"))
                .and(path(doc_path))
                .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                    "error": { "code": 404, "message": "Requested entity was not found." }
                })))
                .mount(&server)
                .await;
        }
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-it-403"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": { "code": 403, "message": "Insufficient permissions." }
            })))
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let not_found = "Google API Error (404): Requested entity was not found.";

        assert_eq!(
            insert_text(
                &ctx,
                json!({ "documentId": "doc-it", "text": "hola", "index": 1, "tabId": "t.0" })
            )
            .await
            .expect_err("insertText GET 404")
            .to_string(),
            format!("Failed to insert text: {not_found}")
        );
        assert_eq!(
            insert_text(
                &ctx,
                json!({ "documentId": "doc-it-403", "text": "hola", "index": 1, "tabId": "t.0" })
            )
            .await
            .expect_err("insertText GET 403")
            .to_string(),
            "Failed to insert text: Google API Error (403): Insufficient permissions."
        );
        assert_eq!(
            append_text(&ctx, json!({ "documentId": "doc-at", "text": "hola" }))
                .await
                .expect_err("appendText GET 404")
                .to_string(),
            format!("Failed to append to doc: {not_found}")
        );
        assert_eq!(
            delete_range(
                &ctx,
                json!({ "documentId": "doc-dr", "startIndex": 1, "endIndex": 2, "tabId": "t.0" })
            )
            .await
            .expect_err("deleteRange GET 404")
            .to_string(),
            format!("Failed to delete range: {not_found}")
        );
        assert_eq!(
            modify_text(
                &ctx,
                json!({
                    "documentId": "doc-mt",
                    "target": { "startIndex": 1, "endIndex": 2 },
                    "text": "x",
                    "tabId": "t.0"
                })
            )
            .await
            .expect_err("modifyText GET 404")
            .to_string(),
            format!("Failed to modify text: {not_found}")
        );
        assert_eq!(
            insert_page_break(
                &ctx,
                json!({ "documentId": "doc-pb", "index": 1, "tabId": "t.0" })
            )
            .await
            .expect_err("insertPageBreak GET 404")
            .to_string(),
            format!("Failed to insert page break: {not_found}")
        );
        assert_eq!(
            insert_section_break(
                &ctx,
                json!({ "documentId": "doc-sb", "index": 1, "tabId": "t.0" })
            )
            .await
            .expect_err("insertSectionBreak GET 404")
            .to_string(),
            format!("Failed to insert section break: {not_found}")
        );
        assert_eq!(
            update_section_style(
                &ctx,
                json!({
                    "documentId": "doc-us",
                    "startIndex": 1,
                    "endIndex": 2,
                    "marginTop": 10,
                    "tabId": "t.0"
                })
            )
            .await
            .expect_err("updateSectionStyle GET 404")
            .to_string(),
            format!("Failed to update section style: {not_found}")
        );
        assert_eq!(
            list_suggestions(&ctx, json!({ "documentId": "doc-ls" }))
                .await
                .expect_err("listSuggestions GET 404")
                .to_string(),
            format!("Failed to list suggestions: {not_found}")
        );
    }

    #[tokio::test]
    async fn find_element_get_error_prefixes() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-fe-403"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": { "code": 403, "message": "Insufficient permissions." }
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-fe-400"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "error": { "code": 400, "message": "Invalid field selection." }
            })))
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        assert_eq!(
            find_element(
                &ctx,
                json!({ "documentId": "doc-fe-403", "textQuery": "x" })
            )
            .await
            .expect_err("403 mapped")
            .to_string(),
            "Permission denied for document doc-fe-403."
        );
        assert_eq!(
            find_element(&ctx, json!({ "documentId": "doc-fe-400", "textQuery": "x" }))
                .await
                .expect_err("generic error wrapped")
                .to_string(),
            "Failed to find elements: Failed to retrieve document for findElement: Google API Error (400): Invalid field selection."
        );
    }

    #[tokio::test]
    async fn list_suggestions_degraded_fallback_skips_child_tabs() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-deg-tabs"))
            .and(query_param(
                "commentsViewMode",
                "COMMENTS_VIEW_MODE_INCLUDED",
            ))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "error": { "code": 400, "message": "Invalid value for comments_view_mode" }
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-deg-tabs"))
            .and(query_param_is_missing("commentsViewMode"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "tabs": [{
                    "tabProperties": { "tabId": "t.0" },
                    "documentTab": {
                        "body": {
                            "content": [{
                                "paragraph": {
                                    "elements": [{
                                        "textRun": {
                                            "content": "Parent text",
                                            "suggestedInsertionIds": ["sug.parent"]
                                        }
                                    }]
                                }
                            }]
                        }
                    },
                    "childTabs": [{
                        "tabProperties": { "tabId": "t.child" },
                        "documentTab": {
                            "body": {
                                "content": [{
                                    "paragraph": {
                                        "elements": [{
                                            "textRun": {
                                                "content": "Child text",
                                                "suggestedInsertionIds": ["sug.child"]
                                            }
                                        }]
                                    }
                                }]
                            }
                        }
                    }]
                }]
            })))
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let out = list_suggestions(&ctx, json!({ "documentId": "doc-deg-tabs" }))
            .await
            .expect("degraded fallback ok");
        assert!(out.contains("Note: suggestion-thread metadata unavailable."));
        assert!(out.contains("sug.parent | insertion (tab: t.0) | \"Parent text\""));
        assert!(!out.contains("sug.child"));
        assert!(!out.contains("t.child"));
    }

    #[tokio::test]
    async fn replace_range_with_markdown_rejects_noop_and_overflow_without_mutating() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(0)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        for noop_md in ["   \n  ", "![x](https://a.com/i.png)"] {
            let err = replace_range_with_markdown(
                &ctx,
                json!({
                    "documentId": "doc-noop",
                    "startIndex": 5,
                    "endIndex": 50,
                    "markdown": noop_md
                }),
            )
            .await
            .expect_err("noop markdown must fail before delete");
            assert!(matches!(err, Error::User(_)));
            assert!(err.to_string().contains("produces document updates"));
        }

        let err_u32 = replace_range_with_markdown(
            &ctx,
            json!({
                "documentId": "doc-ovf",
                "startIndex": 4_294_967_290_i64,
                "endIndex": 4_294_967_295_i64,
                "markdown": "Hello world"
            }),
        )
        .await
        .expect_err("indices above i32::MAX must fail");
        assert!(matches!(err_u32, Error::User(_)));

        let err_i32_expand = replace_range_with_markdown(
            &ctx,
            json!({
                "documentId": "doc-ovf-i32",
                "startIndex": i64::from(i32::MAX) - 1,
                "endIndex": i64::from(i32::MAX),
                "markdown": "Hello world"
            }),
        )
        .await
        .expect_err("markdown expansion past i32::MAX must fail");
        assert!(matches!(err_i32_expand, Error::User(_)));

        let oversized = "a".repeat(500_001);
        let err_size = replace_range_with_markdown(
            &ctx,
            json!({
                "documentId": "doc-big",
                "startIndex": 1,
                "endIndex": 5,
                "markdown": oversized
            }),
        )
        .await
        .expect_err("oversized markdown must fail");
        assert!(matches!(err_size, Error::User(_)));
    }

    #[tokio::test]
    async fn modify_text_handles_empty_text_without_empty_insert_text() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-mt-empty:batchUpdate"))
            .and(body_json(json!({
                "requests": [
                    {
                        "deleteContentRange": {
                            "range": { "startIndex": 5, "endIndex": 10 }
                        }
                    }
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let err_ins = modify_text(
            &ctx,
            json!({
                "documentId": "doc-mt-empty",
                "target": { "insertionIndex": 5 },
                "text": "",
                "style": { "bold": true }
            }),
        )
        .await
        .expect_err("empty text for insertionIndex must fail");
        assert!(matches!(err_ins, Error::User(_)));

        let out = modify_text(
            &ctx,
            json!({
                "documentId": "doc-mt-empty",
                "target": { "startIndex": 5, "endIndex": 10 },
                "text": "",
                "style": { "bold": true }
            }),
        )
        .await
        .expect("empty text on range deletes without empty insertText");
        assert!(out.contains("at range 5-10"));
    }

    #[tokio::test]
    async fn find_element_and_modify_text_reject_u32_overflow_in_corrupt_doc() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-corrupt"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "body": {
                    "content": [{
                        "paragraph": {
                            "elements": [{
                                "startIndex": 4_294_967_295_u64,
                                "endIndex": 4_294_967_296_u64,
                                "textRun": { "content": "ab" }
                            }]
                        }
                    }]
                }
            })))
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let err_fe = find_element(
            &ctx,
            json!({ "documentId": "doc-corrupt", "textQuery": "a" }),
        )
        .await
        .expect_err("corrupt startIndex in findElement must return Error::User");
        assert!(matches!(err_fe, Error::User(_)));

        let err_mt = modify_text(
            &ctx,
            json!({
                "documentId": "doc-corrupt",
                "target": { "textToFind": "a" },
                "style": { "bold": true }
            }),
        )
        .await
        .expect_err("corrupt startIndex in modifyText must return Error::User");
        assert!(matches!(err_mt, Error::User(_)));

        let server2 = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-corrupt-single"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "body": {
                    "content": [{
                        "paragraph": {
                            "elements": [{
                                "startIndex": 4_294_967_295_u64,
                                "endIndex": 4_294_967_296_u64,
                                "textRun": { "content": "a" }
                            }]
                        }
                    }]
                }
            })))
            .mount(&server2)
            .await;
        let ctx2 = mock_ctx(&server2);
        let err_fe_single = find_element(
            &ctx2,
            json!({ "documentId": "doc-corrupt-single", "textQuery": "a" }),
        )
        .await
        .expect_err("unit.map + 1 overflow must return Error::User");
        assert!(matches!(err_fe_single, Error::User(_)));
    }

    #[tokio::test]
    async fn modify_text_normalizes_crlf_and_rejects_malformed_http_urls() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-mt-crlf:batchUpdate"))
            .and(body_json(json!({
                "requests": [
                    {
                        "insertText": {
                            "location": { "index": 1 },
                            "text": "A\nB"
                        }
                    },
                    {
                        "updateTextStyle": {
                            "range": { "startIndex": 1, "endIndex": 4 },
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
        let out = modify_text(
            &ctx,
            json!({
                "documentId": "doc-mt-crlf",
                "target": { "insertionIndex": 1 },
                "text": "A\r\nB",
                "style": { "bold": true }
            }),
        )
        .await
        .expect("modify_text CRLF succeeds");
        assert_eq!(
            out,
            "Successfully inserted text and applied formatting at range 1-4."
        );

        for bad_url in [
            "https://user@",
            "https://:8080",
            "https://example.com:99999",
        ] {
            let err = modify_text(
                &ctx,
                json!({
                    "documentId": "doc-mt-crlf",
                    "target": { "startIndex": 1, "endIndex": 5 },
                    "style": { "linkUrl": bad_url }
                }),
            )
            .await
            .expect_err("malformed URL must fail");
            assert!(
                matches!(err, Error::User(_)),
                "expected User error for {bad_url}"
            );
        }
    }
}
