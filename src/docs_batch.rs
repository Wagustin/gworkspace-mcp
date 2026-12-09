//! Google Docs `batchUpdate` helpers, splitting requests across delete/insert/format phases.
//!
//! Differences from original TypeScript:
//! - `execute_with_splitting` tracks per-phase applied batches/requests and wraps errors after any
//!   successful `batchUpdate` (`total_api_calls > 0`) with partial-modification details and a retry warning.

use std::collections::HashSet;
use std::time::Instant;

use reqwest::Method;
use serde_json::{json, Map, Value};

use crate::error::{Error, Result};
use crate::google::{Api, GoogleClient};
use crate::util::{seg, validate_resource_id};

pub const MAX_BATCH_UPDATE_REQUESTS: usize = 50;

pub const TAB_ID_PROPERTIES: &str = "tabProperties(tabId)";

pub const TAB_BODY_RANGE_FIELDS: &str = concat!(
    "tabs(tabProperties(tabId),documentTab(body(content(startIndex,endIndex))),",
    "childTabs(tabProperties(tabId),documentTab(body(content(startIndex,endIndex))),",
    "childTabs(tabProperties(tabId),documentTab(body(content(startIndex,endIndex))),",
    "childTabs(tabProperties(tabId),documentTab(body(content(startIndex,endIndex)))))))"
);

pub const TAB_BODY_END_INDEX_FIELDS: &str = concat!(
    "tabs(tabProperties(tabId),documentTab(body(content(endIndex))),",
    "childTabs(tabProperties(tabId),documentTab(body(content(endIndex))),",
    "childTabs(tabProperties(tabId),documentTab(body(content(endIndex))),",
    "childTabs(tabProperties(tabId),documentTab(body(content(endIndex)))))))"
);

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PhaseStats {
    pub requests: usize,
    pub api_calls: usize,
    pub elapsed_ms: u64,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct BatchStats {
    pub total_requests: usize,
    pub delete: PhaseStats,
    pub insert: PhaseStats,
    pub format: PhaseStats,
    pub total_api_calls: usize,
    pub total_elapsed_ms: u64,
    pub suggestion_responses: Vec<Value>,
    pub comment_update_state: Option<String>,
}

#[derive(Debug, Default, Clone)]
pub struct TextStyleOptions<'a> {
    pub bold: Option<bool>,
    pub italic: Option<bool>,
    pub underline: Option<bool>,
    pub strikethrough: Option<bool>,
    pub font_size: Option<f64>,
    pub font_family: Option<&'a str>,
    pub foreground_color: Option<&'a str>,
    pub background_color: Option<&'a str>,
    pub link_url: Option<&'a str>,
}

#[derive(Debug, Default, Clone)]
pub struct ParagraphStyleOptions<'a> {
    pub alignment: Option<&'a str>,
    pub indent_start: Option<f64>,
    pub indent_end: Option<f64>,
    pub space_above: Option<f64>,
    pub space_below: Option<f64>,
    pub named_style_type: Option<&'a str>,
    pub keep_with_next: Option<bool>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StyleRequest {
    pub request: Value,
    pub fields: Vec<&'static str>,
}

/// Builds a tabs field mask with 3 levels of `childTabs` recursion so
/// `find_tab_by_id` can locate tabs nested at any depth.
pub fn build_tabs_field_mask(document_tab_fields: &str) -> String {
    let child3 = format!("childTabs({TAB_ID_PROPERTIES},{document_tab_fields})");
    let child2 = format!("childTabs({TAB_ID_PROPERTIES},{document_tab_fields},{child3})");
    let child1 = format!("childTabs({TAB_ID_PROPERTIES},{document_tab_fields},{child2})");
    format!("tabs({TAB_ID_PROPERTIES},{document_tab_fields},{child1})")
}

/// Searches `doc["tabs"]` recursively (including `childTabs`) for a tab matching `tab_id`.
pub fn find_tab_by_id<'a>(doc: &'a Value, tab_id: &str) -> Option<&'a Value> {
    fn search_tabs<'a>(tabs: &'a [Value], tab_id: &str) -> Option<&'a Value> {
        for tab in tabs {
            let current_id = tab
                .get("tabProperties")
                .and_then(|tp| tp.get("tabId"))
                .and_then(Value::as_str);
            if current_id == Some(tab_id) {
                return Some(tab);
            }
            if let Some(children) = tab.get("childTabs").and_then(Value::as_array) {
                if let Some(found) = search_tabs(children, tab_id) {
                    return Some(found);
                }
            }
        }
        None
    }

    let tabs = doc.get("tabs").and_then(Value::as_array)?;
    search_tabs(tabs, tab_id)
}

/// Converts a `#RGB` or `#RRGGBB` (with or without leading `#`) hex string into a
/// Google Docs `RgbColor` JSON object `{ red, green, blue }`.
pub fn hex_to_rgb_color(hex: &str) -> Option<Value> {
    if hex.is_empty() {
        return None;
    }
    let clean = hex.strip_prefix('#').unwrap_or(hex);
    let expanded = if clean.chars().count() == 3 {
        let mut s = String::with_capacity(6);
        for ch in clean.chars() {
            s.push(ch);
            s.push(ch);
        }
        s
    } else if clean.chars().count() == 6 {
        clean.to_string()
    } else {
        return None;
    };

    if !expanded.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }

    let bigint = u32::from_str_radix(&expanded, 16).ok()?;
    let r = f64::from((bigint >> 16) & 255) / 255.0;
    let g = f64::from((bigint >> 8) & 255) / 255.0;
    let b = f64::from(bigint & 255) / 255.0;
    Some(json!({ "red": r, "green": g, "blue": b }))
}

fn build_range(start_index: u32, end_index: u32, tab_id: Option<&str>) -> Value {
    let mut range = Map::new();
    range.insert("startIndex".to_string(), json!(start_index));
    range.insert("endIndex".to_string(), json!(end_index));
    if let Some(id) = tab_id.filter(|s| !s.is_empty()) {
        range.insert("tabId".to_string(), json!(id));
    }
    Value::Object(range)
}

/// Builds an `updateTextStyle` batch request and its field list.
pub fn build_update_text_style_request(
    start_index: u32,
    end_index: u32,
    style: &TextStyleOptions<'_>,
    tab_id: Option<&str>,
) -> Result<Option<StyleRequest>> {
    let mut text_style = Map::new();
    let mut fields = Vec::new();

    if let Some(bold) = style.bold {
        text_style.insert("bold".to_string(), json!(bold));
        fields.push("bold");
    }
    if let Some(italic) = style.italic {
        text_style.insert("italic".to_string(), json!(italic));
        fields.push("italic");
    }
    if let Some(underline) = style.underline {
        text_style.insert("underline".to_string(), json!(underline));
        fields.push("underline");
    }
    if let Some(strikethrough) = style.strikethrough {
        text_style.insert("strikethrough".to_string(), json!(strikethrough));
        fields.push("strikethrough");
    }
    if let Some(font_size) = style.font_size {
        text_style.insert(
            "fontSize".to_string(),
            json!({ "magnitude": font_size, "unit": "PT" }),
        );
        fields.push("fontSize");
    }
    if let Some(font_family) = style.font_family {
        text_style.insert(
            "weightedFontFamily".to_string(),
            json!({ "fontFamily": font_family }),
        );
        fields.push("weightedFontFamily");
    }
    if let Some(fg) = style.foreground_color {
        let rgb = hex_to_rgb_color(fg)
            .ok_or_else(|| Error::User(format!("Invalid foreground hex color format: {fg}")))?;
        text_style.insert(
            "foregroundColor".to_string(),
            json!({ "color": { "rgbColor": rgb } }),
        );
        fields.push("foregroundColor");
    }
    if let Some(bg) = style.background_color {
        let rgb = hex_to_rgb_color(bg)
            .ok_or_else(|| Error::User(format!("Invalid background hex color format: {bg}")))?;
        text_style.insert(
            "backgroundColor".to_string(),
            json!({ "color": { "rgbColor": rgb } }),
        );
        fields.push("backgroundColor");
    }
    if let Some(link_url) = style.link_url {
        text_style.insert("link".to_string(), json!({ "url": link_url }));
        fields.push("link");
    }

    if fields.is_empty() {
        return Ok(None);
    }

    let range = build_range(start_index, end_index, tab_id);
    let fields_str = fields.join(",");
    let request = json!({
        "updateTextStyle": {
            "range": range,
            "textStyle": Value::Object(text_style),
            "fields": fields_str,
        }
    });

    Ok(Some(StyleRequest { request, fields }))
}

/// Builds an `updateParagraphStyle` batch request and its field list.
pub fn build_update_paragraph_style_request(
    start_index: u32,
    end_index: u32,
    style: &ParagraphStyleOptions<'_>,
    tab_id: Option<&str>,
) -> Option<StyleRequest> {
    let mut paragraph_style = Map::new();
    let mut fields = Vec::new();

    if let Some(alignment) = style.alignment {
        paragraph_style.insert("alignment".to_string(), json!(alignment));
        fields.push("alignment");
    }
    if let Some(indent_start) = style.indent_start {
        paragraph_style.insert(
            "indentStart".to_string(),
            json!({ "magnitude": indent_start, "unit": "PT" }),
        );
        fields.push("indentStart");
    }
    if let Some(indent_end) = style.indent_end {
        paragraph_style.insert(
            "indentEnd".to_string(),
            json!({ "magnitude": indent_end, "unit": "PT" }),
        );
        fields.push("indentEnd");
    }
    if let Some(space_above) = style.space_above {
        paragraph_style.insert(
            "spaceAbove".to_string(),
            json!({ "magnitude": space_above, "unit": "PT" }),
        );
        fields.push("spaceAbove");
    }
    if let Some(space_below) = style.space_below {
        paragraph_style.insert(
            "spaceBelow".to_string(),
            json!({ "magnitude": space_below, "unit": "PT" }),
        );
        fields.push("spaceBelow");
    }
    if let Some(named_style_type) = style.named_style_type {
        paragraph_style.insert("namedStyleType".to_string(), json!(named_style_type));
        fields.push("namedStyleType");
    }
    if let Some(keep_with_next) = style.keep_with_next {
        paragraph_style.insert("keepWithNext".to_string(), json!(keep_with_next));
        fields.push("keepWithNext");
    }

    if fields.is_empty() {
        return None;
    }

    let range = build_range(start_index, end_index, tab_id);
    let fields_str = fields.join(",");
    let request = json!({
        "updateParagraphStyle": {
            "range": range,
            "paragraphStyle": Value::Object(paragraph_style),
            "fields": fields_str,
        }
    });

    Some(StyleRequest { request, fields })
}

/// Renders `commentUpdateState` for a suggest-mode response. Advisory, never a gate.
pub fn describe_comment_update_state(comment_state: Option<&str>, all_noops: bool) -> String {
    if comment_state == Some("ALL_SAVED") {
        return " Applied as suggested edits (comment_update_state: ALL_SAVED).".to_string();
    }
    if comment_state == Some("NO_UPDATES_REQUESTED") && all_noops {
        return " No suggestion updates were required (comment_update_state: NO_UPDATES_REQUESTED, nothing matched).".to_string();
    }
    let rendered = comment_state.unwrap_or("MISSING");
    format!(
        " WARNING: the API did not confirm suggestion threads were saved (comment_update_state: {rendered}). The edits may be LIVE rather than pending. Verify with listSuggestions, and undo in the Docs UI (Edit > Undo) if they were not meant to be live."
    )
}

/// Summarizes per-request `suggestionResponses` IDs.
pub fn describe_suggestion_responses(responses: &[Value]) -> String {
    if responses.is_empty() {
        return String::new();
    }

    let field_map = [
        ("createdSuggestionIds", "created"),
        ("updatedSummarySuggestionIds", "updated"),
        ("deletedSuggestionIds", "deleted"),
        ("acceptedSuggestionIds", "accepted"),
        ("rejectedSuggestionIds", "rejected"),
    ];

    let mut parts = Vec::new();
    for (field, label) in field_map {
        let mut ids = HashSet::new();
        for resp in responses {
            if let Some(arr) = resp.get(field).and_then(Value::as_array) {
                for item in arr {
                    if let Some(id) = item.as_str() {
                        ids.insert(id);
                    }
                }
            }
        }
        if !ids.is_empty() {
            parts.push(format!("{label}: {}", ids.len()));
        }
    }

    if parts.is_empty() {
        String::new()
    } else {
        format!(" Suggestion results: {}.", parts.join(", "))
    }
}

/// Aggregates per-batch `commentUpdateState` values in suggest mode.
/// Returns `"ALL_SAVED"` only when every batch confirmed `"ALL_SAVED"`.
pub(crate) fn combine_comment_update_states(states: &[Option<String>]) -> String {
    if states.iter().all(|s| s.as_deref() == Some("ALL_SAVED")) {
        "ALL_SAVED".to_string()
    } else {
        let first_non_saved = states
            .iter()
            .find(|s| s.as_deref() != Some("ALL_SAVED"))
            .and_then(|s| s.as_deref());
        first_non_saved.unwrap_or("MISSING").to_string()
    }
}

/// Wraps a suggest-mode `batchUpdate` outcome with the advisory state sentence.
pub fn suggest_mode_note(comment_state: Option<&str>, suggestion_responses: &[Value]) -> String {
    suggest_mode_note_with_noops(comment_state, suggestion_responses, false)
}

/// Same as `suggest_mode_note`, with explicit `all_noops` flag.
pub fn suggest_mode_note_with_noops(
    comment_state: Option<&str>,
    suggestion_responses: &[Value],
    all_noops: bool,
) -> String {
    format!(
        "{}{}",
        describe_comment_update_state(comment_state, all_noops),
        describe_suggestion_responses(suggestion_responses)
    )
}

/// Executes a single `documents.batchUpdate` call against Google Docs API v1.
pub async fn execute_batch_update(
    client: &GoogleClient,
    doc_id: &str,
    requests: Vec<Value>,
    suggest_mode: bool,
) -> Result<Value> {
    validate_resource_id("documentId", doc_id)?;
    if requests.is_empty() {
        return Ok(json!({}));
    }

    let path = format!("documents/{}:batchUpdate", seg(doc_id));
    let body = if suggest_mode {
        json!({
            "requests": requests,
            "writeControl": { "writeMode": "SUGGEST" },
        })
    } else {
        json!({
            "requests": requests,
        })
    };

    let res = client
        .send_json(Method::POST, Api::Docs, &path, &[], Some(&body))
        .await;

    match res {
        Ok(val) => Ok(val),
        Err(Error::Api { status, message }) => {
            if status == 400 && message.contains("Invalid requests") {
                Err(Error::User(format!(
                    "Invalid request sent to Google Docs API. Details: {message}"
                )))
            } else if status == 404 {
                Err(Error::User(format!(
                    "Document not found (ID: {doc_id}). Check the ID."
                )))
            } else if status == 403 {
                Err(Error::User(format!(
                    "Permission denied for document (ID: {doc_id}). Ensure the authenticated user has edit access."
                )))
            } else {
                Err(Error::Api { status, message })
            }
        }
        Err(err) => Err(err),
    }
}

fn is_delete_request(req: &Value) -> bool {
    req.get("deleteContentRange").is_some()
}

fn is_insert_request(req: &Value) -> bool {
    req.get("insertText").is_some()
        || req.get("insertTable").is_some()
        || req.get("insertPageBreak").is_some()
        || req.get("insertInlineImage").is_some()
        || req.get("insertSectionBreak").is_some()
}

fn elapsed_ms(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

#[derive(Debug, Clone, Copy)]
enum BatchPhase {
    Delete,
    Insert,
    Format,
}

impl BatchPhase {
    fn as_str(self) -> &'static str {
        match self {
            Self::Delete => "delete",
            Self::Insert => "insert",
            Self::Format => "format",
        }
    }
}

#[derive(Debug, Default)]
struct PhaseProgress {
    batches_applied: usize,
    requests_applied: usize,
}

#[derive(Debug, Default)]
struct ExecutionProgress {
    delete: PhaseProgress,
    insert: PhaseProgress,
    format: PhaseProgress,
}

impl ExecutionProgress {
    fn record(&mut self, phase: BatchPhase, requests: usize) {
        let target = match phase {
            BatchPhase::Delete => &mut self.delete,
            BatchPhase::Insert => &mut self.insert,
            BatchPhase::Format => &mut self.format,
        };
        target.batches_applied += 1;
        target.requests_applied += requests;
    }

    fn total_api_calls(&self) -> usize {
        self.delete.batches_applied + self.insert.batches_applied + self.format.batches_applied
    }

    fn total_requests_applied(&self) -> usize {
        self.delete.requests_applied + self.insert.requests_applied + self.format.requests_applied
    }
}

#[derive(Debug, Default)]
struct BatchExecState {
    progress: ExecutionProgress,
    suggestion_responses: Vec<Value>,
    batch_states: Vec<Option<String>>,
}

fn pluralize(count: usize, singular: &'static str, plural: &'static str) -> &'static str {
    if count == 1 {
        singular
    } else {
        plural
    }
}

fn format_partial_write_error(
    doc_id: &str,
    failed_phase: BatchPhase,
    batch_info: (usize, usize),
    progress: &ExecutionProgress,
    suggest_mode: bool,
    err: &Error,
) -> Error {
    let (failed_batch, total_batches) = batch_info;
    let mut applied = Vec::new();
    for (name, p) in [
        ("delete", &progress.delete),
        ("insert", &progress.insert),
        ("format", &progress.format),
    ] {
        if p.batches_applied > 0 {
            let batch_word = pluralize(p.batches_applied, "batch", "batches");
            let req_word = pluralize(p.requests_applied, "request", "requests");
            applied.push(format!(
                "{name}: {} {batch_word} ({} {req_word})",
                p.batches_applied, p.requests_applied
            ));
        }
    }
    let applied_summary = applied.join(", ");
    let total_batches_applied = progress.total_api_calls();
    let total_requests_applied = progress.total_requests_applied();
    let total_batch_word = pluralize(total_batches_applied, "batch", "batches");
    let total_req_word = pluralize(total_requests_applied, "request", "requests");
    let mode_note = if suggest_mode {
        " (suggestMode was enabled; earlier batches may be pending suggestions or live edits)"
    } else {
        ""
    };
    Error::User(format!(
        "Document (ID: {doc_id}) was partially modified: failed during {} phase (batch {failed_batch}/{total_batches}). \
         Already applied: {applied_summary} ({total_batches_applied} total {total_batch_word}, {total_requests_applied} total {total_req_word}){mode_note}. \
         Review the document before retrying to avoid duplicating changes. Underlying error: {err}",
        failed_phase.as_str(),
    ))
}

async fn run_phase(
    client: &GoogleClient,
    doc_id: &str,
    phase: BatchPhase,
    requests: Vec<Value>,
    suggest_mode: bool,
    state: &mut BatchExecState,
) -> Result<PhaseStats> {
    let count = requests.len();
    if count == 0 {
        return Ok(PhaseStats::default());
    }

    let total_batches = count.div_ceil(MAX_BATCH_UPDATE_REQUESTS);
    let start = Instant::now();
    let mut api_calls = 0usize;
    let mut iter = requests.into_iter();
    loop {
        let batch: Vec<Value> = iter.by_ref().take(MAX_BATCH_UPDATE_REQUESTS).collect();
        if batch.is_empty() {
            break;
        }
        let batch_len = batch.len();
        let batch_num = api_calls + 1;
        let res = match execute_batch_update(client, doc_id, batch, suggest_mode).await {
            Ok(val) => val,
            Err(err) => {
                if state.progress.total_api_calls() == 0 {
                    return Err(err);
                }
                return Err(format_partial_write_error(
                    doc_id,
                    phase,
                    (batch_num, total_batches),
                    &state.progress,
                    suggest_mode,
                    &err,
                ));
            }
        };
        if suggest_mode {
            if let Some(arr) = res.get("suggestionResponses").and_then(Value::as_array) {
                state.suggestion_responses.extend(arr.iter().cloned());
            }
            let comment_state = res
                .get("commentUpdateState")
                .and_then(Value::as_str)
                .map(str::to_string);
            state.batch_states.push(comment_state);
        }
        api_calls += 1;
        state.progress.record(phase, batch_len);
    }

    Ok(PhaseStats {
        requests: count,
        api_calls,
        elapsed_ms: elapsed_ms(start),
    })
}

/// Splits `requests` into delete -> insert -> format phases and executes each
/// phase in batches of up to 50 requests.
pub async fn execute_with_splitting(
    client: &GoogleClient,
    doc_id: &str,
    requests: Vec<Value>,
    suggest_mode: bool,
) -> Result<BatchStats> {
    if requests.is_empty() {
        return Ok(BatchStats::default());
    }

    let overall_start = Instant::now();
    let total_requests = requests.len();

    let mut delete_requests = Vec::new();
    let mut insert_requests = Vec::new();
    let mut format_requests = Vec::new();
    for req in requests {
        if is_delete_request(&req) {
            delete_requests.push(req);
        } else if is_insert_request(&req) {
            insert_requests.push(req);
        } else {
            format_requests.push(req);
        }
    }

    let mut state = BatchExecState::default();

    let delete = run_phase(
        client,
        doc_id,
        BatchPhase::Delete,
        delete_requests,
        suggest_mode,
        &mut state,
    )
    .await?;

    let insert = run_phase(
        client,
        doc_id,
        BatchPhase::Insert,
        insert_requests,
        suggest_mode,
        &mut state,
    )
    .await?;

    let format = run_phase(
        client,
        doc_id,
        BatchPhase::Format,
        format_requests,
        suggest_mode,
        &mut state,
    )
    .await?;

    let total_api_calls = delete.api_calls + insert.api_calls + format.api_calls;
    let total_elapsed_ms = elapsed_ms(overall_start);

    let comment_update_state = if suggest_mode {
        Some(combine_comment_update_states(&state.batch_states))
    } else {
        None
    };

    Ok(BatchStats {
        total_requests,
        delete,
        insert,
        format,
        total_api_calls,
        total_elapsed_ms,
        suggestion_responses: state.suggestion_responses,
        comment_update_state,
    })
}

/// Formats a markdown insert result into the same human-readable summary as
/// `formatInsertResult` in the original TypeScript implementation.
pub fn format_insert_result(
    requests: &[Value],
    parse_elapsed_ms: u64,
    batch: &BatchStats,
    total_elapsed_ms: u64,
) -> String {
    let mut counts: Vec<(&str, usize)> = Vec::new();
    for req in requests {
        if let Some(key) = req
            .as_object()
            .and_then(|obj| obj.keys().next())
            .map(String::as_str)
        {
            if let Some((_, count)) = counts.iter_mut().find(|(k, _)| *k == key) {
                *count += 1;
            } else {
                counts.push((key, 1));
            }
        }
    }

    let breakdown = counts
        .into_iter()
        .map(|(k, v)| format!("{v} {k}"))
        .collect::<Vec<_>>()
        .join(", ");

    let mut lines = vec![
        format!("Markdown insert completed in {total_elapsed_ms}ms"),
        format!("  Parse: {parse_elapsed_ms}ms"),
        format!("  Requests: {} total ({breakdown})", requests.len()),
        format!(
            "  API calls: {} batchUpdate calls in {}ms",
            batch.total_api_calls, batch.total_elapsed_ms
        ),
    ];

    if batch.delete.requests > 0 {
        lines.push(format!(
            "    Delete phase: {} requests, {} calls, {}ms",
            batch.delete.requests, batch.delete.api_calls, batch.delete.elapsed_ms
        ));
    }
    if batch.insert.requests > 0 {
        lines.push(format!(
            "    Insert phase: {} requests, {} calls, {}ms",
            batch.insert.requests, batch.insert.api_calls, batch.insert.elapsed_ms
        ));
    }
    if batch.format.requests > 0 {
        lines.push(format!(
            "    Format phase: {} requests, {} calls, {}ms",
            batch.format.requests, batch.format.api_calls, batch.format.elapsed_ms
        ));
    }

    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;
    use wiremock::matchers::{body_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::auth::Auth;
    use crate::google::Endpoints;

    fn test_client(server: &MockServer) -> GoogleClient {
        GoogleClient::new(
            Arc::new(Auth::static_token("test-token")),
            Endpoints::mock(&server.uri()),
        )
    }

    #[test]
    fn tab_field_masks_match_expected() {
        assert_eq!(
            build_tabs_field_mask("documentTab(body(content(startIndex,endIndex)))"),
            TAB_BODY_RANGE_FIELDS
        );
        assert_eq!(
            build_tabs_field_mask("documentTab(body(content(endIndex)))"),
            TAB_BODY_END_INDEX_FIELDS
        );
    }

    #[test]
    fn find_tab_by_id_searches_recursively() {
        let doc = json!({
            "tabs": [
                {
                    "tabProperties": { "tabId": "t.0" },
                    "childTabs": [
                        {
                            "tabProperties": { "tabId": "t.1" },
                            "childTabs": [
                                { "tabProperties": { "tabId": "t.2" } }
                            ]
                        }
                    ]
                }
            ]
        });
        assert_eq!(
            find_tab_by_id(&doc, "t.2")
                .and_then(|t| t.get("tabProperties"))
                .and_then(|tp| tp.get("tabId"))
                .and_then(Value::as_str),
            Some("t.2")
        );
        assert!(find_tab_by_id(&doc, "missing").is_none());
    }

    #[test]
    fn hex_to_rgb_color_parses_3_and_6_digits() {
        assert_eq!(
            hex_to_rgb_color("#fff"),
            Some(json!({ "red": 1.0, "green": 1.0, "blue": 1.0 }))
        );
        assert_eq!(
            hex_to_rgb_color("000000"),
            Some(json!({ "red": 0.0, "green": 0.0, "blue": 0.0 }))
        );
        assert!(hex_to_rgb_color("zzzzzz").is_none());
        assert!(hex_to_rgb_color("#12345").is_none());
    }

    #[test]
    fn build_style_requests_include_only_set_fields() {
        let text_req = build_update_text_style_request(
            1,
            5,
            &TextStyleOptions {
                bold: Some(true),
                link_url: Some("https://example.com"),
                ..Default::default()
            },
            Some("tab-1"),
        )
        .expect("valid style")
        .expect("non-empty style");
        assert_eq!(text_req.fields, vec!["bold", "link"]);
        assert_eq!(
            text_req.request,
            json!({
                "updateTextStyle": {
                    "range": { "startIndex": 1, "endIndex": 5, "tabId": "tab-1" },
                    "textStyle": {
                        "bold": true,
                        "link": { "url": "https://example.com" }
                    },
                    "fields": "bold,link"
                }
            })
        );

        let para_req = build_update_paragraph_style_request(
            1,
            10,
            &ParagraphStyleOptions {
                named_style_type: Some("HEADING_2"),
                ..Default::default()
            },
            None,
        )
        .expect("non-empty paragraph style");
        assert_eq!(para_req.fields, vec!["namedStyleType"]);
        assert_eq!(
            para_req.request,
            json!({
                "updateParagraphStyle": {
                    "range": { "startIndex": 1, "endIndex": 10 },
                    "paragraphStyle": { "namedStyleType": "HEADING_2" },
                    "fields": "namedStyleType"
                }
            })
        );
    }

    #[test]
    fn suggest_mode_note_formats_states_and_counts() {
        let responses = vec![
            json!({ "createdSuggestionIds": ["s1", "s2"] }),
            json!({ "createdSuggestionIds": ["s2", "s3"], "deletedSuggestionIds": ["d1"] }),
        ];
        assert_eq!(
            suggest_mode_note(Some("ALL_SAVED"), &responses),
            " Applied as suggested edits (comment_update_state: ALL_SAVED). Suggestion results: created: 3, deleted: 1."
        );
        let note = suggest_mode_note(None, &[]);
        assert!(note.contains(
            "WARNING: the API did not confirm suggestion threads were saved (comment_update_state: MISSING)."
        ));
    }

    #[tokio::test]
    async fn execute_with_splitting_noops_when_empty() {
        let server = MockServer::start().await;
        let client = test_client(&server);
        let stats = execute_with_splitting(&client, "doc-1", vec![], false)
            .await
            .expect("empty requests should succeed");
        assert_eq!(stats, BatchStats::default());
        assert_eq!(server.received_requests().await.map_or(0, |r| r.len()), 0);
    }

    #[tokio::test]
    async fn execute_with_splitting_orders_phases_and_splits_by_50() {
        let server = MockServer::start().await;
        let client = test_client(&server);

        let mut requests = Vec::new();
        // Deliberately push format, then insert, then delete to verify phase reordering.
        for i in 0..52u32 {
            requests.push(json!({
                "updateTextStyle": {
                    "range": { "startIndex": i + 1, "endIndex": i + 2 },
                    "textStyle": { "bold": true },
                    "fields": "bold"
                }
            }));
        }
        requests.push(json!({
            "insertText": {
                "location": { "index": 1 },
                "text": "hello"
            }
        }));
        requests.push(json!({
            "deleteContentRange": {
                "range": { "startIndex": 1, "endIndex": 5 }
            }
        }));

        // Expect 4 POST calls: 1 delete, 1 insert, 2 format (50 + 2).
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-abc:batchUpdate"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(4)
            .mount(&server)
            .await;

        let stats = execute_with_splitting(&client, "doc-abc", requests, false)
            .await
            .expect("batch update should succeed");

        assert_eq!(stats.total_requests, 54);
        assert_eq!(stats.delete.requests, 1);
        assert_eq!(stats.delete.api_calls, 1);
        assert_eq!(stats.insert.requests, 1);
        assert_eq!(stats.insert.api_calls, 1);
        assert_eq!(stats.format.requests, 52);
        assert_eq!(stats.format.api_calls, 2);
        assert_eq!(stats.total_api_calls, 4);
        assert_eq!(stats.comment_update_state, None);

        let recorded = server
            .received_requests()
            .await
            .expect("recorded requests available");
        assert_eq!(recorded.len(), 4);
        let bodies: Vec<Value> = recorded
            .into_iter()
            .map(|r| serde_json::from_slice(&r.body).expect("json body"))
            .collect();
        assert!(bodies[0]["requests"][0].get("deleteContentRange").is_some());
        assert!(bodies[1]["requests"][0].get("insertText").is_some());
        assert_eq!(bodies[2]["requests"].as_array().map_or(0, Vec::len), 50);
        assert!(bodies[2]["requests"][0].get("updateTextStyle").is_some());
        assert_eq!(bodies[3]["requests"].as_array().map_or(0, Vec::len), 2);
    }

    #[tokio::test]
    async fn execute_with_splitting_suggest_mode_aggregates_states() {
        let server = MockServer::start().await;
        let client = test_client(&server);

        let requests = vec![
            json!({ "insertText": { "location": { "index": 1 }, "text": "hi" } }),
            json!({
                "updateTextStyle": {
                    "range": { "startIndex": 1, "endIndex": 3 },
                    "textStyle": { "bold": true },
                    "fields": "bold"
                }
            }),
        ];

        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-sug:batchUpdate"))
            .and(body_json(json!({
                "requests": [requests[0]],
                "writeControl": { "writeMode": "SUGGEST" }
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "commentUpdateState": "ALL_SAVED",
                "suggestionResponses": [{ "createdSuggestionIds": ["s1"] }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-sug:batchUpdate"))
            .and(body_json(json!({
                "requests": [requests[1]],
                "writeControl": { "writeMode": "SUGGEST" }
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "commentUpdateState": "PARTIAL_SAVE",
                "suggestionResponses": [{ "createdSuggestionIds": ["s2"] }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let stats = execute_with_splitting(&client, "doc-sug", requests, true)
            .await
            .expect("suggest mode batch should succeed");

        assert_eq!(stats.comment_update_state.as_deref(), Some("PARTIAL_SAVE"));
        assert_eq!(stats.suggestion_responses.len(), 2);
        let note = suggest_mode_note(
            stats.comment_update_state.as_deref(),
            &stats.suggestion_responses,
        );
        assert!(note.contains("PARTIAL_SAVE"));
        assert!(note.contains("created: 2"));
    }

    #[tokio::test]
    async fn execute_batch_update_maps_404_and_403_to_user_error() {
        let server = MockServer::start().await;
        let client = test_client(&server);

        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/missing-doc:batchUpdate"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "error": { "code": 404, "message": "Requested entity was not found." }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let res = execute_batch_update(
            &client,
            "missing-doc",
            vec![json!({ "insertText": { "location": { "index": 1 }, "text": "x" } })],
            false,
        )
        .await;
        let err = res.expect_err("404 should fail");
        assert!(matches!(err, Error::User(ref msg) if msg.contains("Document not found")));

        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/locked-doc:batchUpdate"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": { "code": 403, "message": "The caller does not have permission" }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let res403 = execute_batch_update(
            &client,
            "locked-doc",
            vec![json!({ "insertText": { "location": { "index": 1 }, "text": "x" } })],
            false,
        )
        .await;
        let err403 = res403.expect_err("403 should fail");
        assert!(matches!(err403, Error::User(ref msg) if msg.contains("Permission denied")));
    }

    #[tokio::test]
    async fn execute_with_splitting_reports_partial_writes_on_insert_chunk_2_and_format_failures() {
        let server = MockServer::start().await;
        let client = test_client(&server);

        // 1) Failure in insert batch 2/2 after batch 1/2 (50 requests) succeeded.
        let mut big_inserts = Vec::new();
        for i in 0..52u32 {
            big_inserts.push(json!({
                "insertText": {
                    "location": { "index": i + 1 },
                    "text": "a"
                }
            }));
        }

        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-part-ins:batchUpdate"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-part-ins:batchUpdate"))
            .respond_with(ResponseTemplate::new(503).set_body_json(json!({
                "error": { "code": 503, "message": "Backend unavailable" }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let err_ins = execute_with_splitting(&client, "doc-part-ins", big_inserts, false)
            .await
            .expect_err("second insert batch fails");
        let msg_ins = err_ins.to_string();
        assert!(matches!(err_ins, Error::User(_)));
        assert!(msg_ins.contains("partially modified"));
        assert!(msg_ins.contains("insert phase (batch 2/2)"));
        assert!(msg_ins.contains("insert: 1 batch (50 requests)"));
        assert!(msg_ins.contains("Review the document before retrying"));
        assert!(msg_ins.contains("503"));

        // 2) Failure in format batch 1/1 after insert batch 1/1 succeeded.
        let mixed = vec![
            json!({ "insertText": { "location": { "index": 1 }, "text": "hello" } }),
            json!({
                "updateTextStyle": {
                    "range": { "startIndex": 1, "endIndex": 6 },
                    "textStyle": { "link": { "url": "relative.md" } },
                    "fields": "link"
                }
            }),
        ];
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-part-fmt:batchUpdate"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-part-fmt:batchUpdate"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "error": { "code": 400, "message": "Invalid requests[0]: invalid URL" }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let err_fmt = execute_with_splitting(&client, "doc-part-fmt", mixed, false)
            .await
            .expect_err("format batch fails");
        let msg_fmt = err_fmt.to_string();
        assert!(matches!(err_fmt, Error::User(_)));
        assert!(msg_fmt.contains("partially modified"));
        assert!(msg_fmt.contains("format phase (batch 1/1)"));
        assert!(msg_fmt.contains("insert: 1 batch (1 request)"));
        assert!(msg_fmt.contains("Invalid request sent to Google Docs API"));

        // 3) Failure on the very first batch does NOT claim partial modification.
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-first-fail:batchUpdate"))
            .respond_with(ResponseTemplate::new(503).set_body_json(json!({
                "error": { "code": 503, "message": "Down" }
            })))
            .expect(1)
            .mount(&server)
            .await;
        let err_first = execute_with_splitting(
            &client,
            "doc-first-fail",
            vec![json!({ "insertText": { "location": { "index": 1 }, "text": "x" } })],
            false,
        )
        .await
        .expect_err("first batch fails");
        assert!(matches!(err_first, Error::Api { status: 503, .. }));
        assert!(!err_first.to_string().contains("partially modified"));
    }
}
