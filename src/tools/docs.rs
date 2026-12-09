//! Google Docs tools (`readDocument`, `replaceDocumentWithMarkdown`, `appendMarkdown`).
//!
//! Differences from original TypeScript:
//! - `readDocument` uses UTF-16 code units (`util::u16len` / `util::truncate_utf16`) for `maxLength`
//!   and character counts, and includes `lists` when reading a specific `tabId`.
//! - `replaceDocumentWithMarkdown` and `appendMarkdown` reject whitespace-only or no-op markdown
//!   before mutating the document.
//! - `appendMarkdown` clamps `start_index` to at least `1` and folds the `"\n\n"` spacing insert
//!   into `requests` sent to `execute_with_splitting` (making batch 1 atomic and preserving
//!   `suggestMode` state/suggestions across spacing and markdown).

use std::time::Instant;

use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::auth::Ctx;
use crate::docs_batch;
use crate::error::{Error, Result};
use crate::google::{Api, GoogleClient};
use crate::markdown::{from_docs, to_docs};
use crate::util;

const MAX_MARKDOWN_U16_LEN: u32 = 500_000;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum ReadFormat {
    #[default]
    Text,
    Json,
    Markdown,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum SuggestionsViewMode {
    Default,
    SuggestionsInline,
    PreviewSuggestionsAccepted,
    #[default]
    PreviewWithoutSuggestions,
}

impl SuggestionsViewMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Default => "DEFAULT",
            Self::SuggestionsInline => "SUGGESTIONS_INLINE",
            Self::PreviewSuggestionsAccepted => "PREVIEW_SUGGESTIONS_ACCEPTED",
            Self::PreviewWithoutSuggestions => "PREVIEW_WITHOUT_SUGGESTIONS",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadDocumentArgs {
    #[serde(rename = "documentId")]
    document_id: String,
    #[serde(default)]
    format: ReadFormat,
    #[serde(rename = "maxLength")]
    max_length: Option<f64>,
    #[serde(rename = "tabId")]
    tab_id: Option<String>,
    #[serde(rename = "suggestionsViewMode", default)]
    suggestions_view_mode: SuggestionsViewMode,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplaceDocumentWithMarkdownArgs {
    #[serde(rename = "documentId")]
    document_id: String,
    markdown: String,
    #[serde(rename = "preserveTitle", default)]
    preserve_title: bool,
    #[serde(rename = "tabId")]
    tab_id: Option<String>,
    #[serde(rename = "firstHeadingAsTitle", default = "default_true")]
    first_heading_as_title: bool,
    #[serde(rename = "suggestMode", default)]
    suggest_mode: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AppendMarkdownArgs {
    #[serde(rename = "documentId")]
    document_id: String,
    markdown: String,
    #[serde(rename = "addNewlineIfNeeded", default = "default_true")]
    add_newline_if_needed: bool,
    #[serde(rename = "tabId")]
    tab_id: Option<String>,
    #[serde(rename = "firstHeadingAsTitle", default)]
    first_heading_as_title: bool,
    #[serde(rename = "suggestMode", default)]
    suggest_mode: bool,
}

fn default_true() -> bool {
    true
}

pub async fn read_document(ctx: &Ctx, args: Value) -> Result<String> {
    let args: ReadDocumentArgs = serde_json::from_value(args)
        .map_err(|e| Error::User(format!("Invalid arguments for readDocument: {e}")))?;
    util::validate_resource_id("documentId", &args.document_id)?;

    let max_len: Option<usize> = if let Some(v) = args.max_length {
        if !v.is_finite() || v < 0.0 {
            return Err(Error::User(
                "maxLength must be a non-negative number".to_string(),
            ));
        }
        (v > 0.0).then(|| v.trunc() as usize)
    } else {
        None
    };

    let tab_id = args.tab_id.as_deref().filter(|s| !s.is_empty());
    let needs_tabs_content = tab_id.is_some();

    let fields = if needs_tabs_content {
        format!(
            "title,documentId,{}",
            docs_batch::build_tabs_field_mask("documentTab(body,documentStyle,namedStyles,lists)")
        )
    } else if matches!(args.format, ReadFormat::Json | ReadFormat::Markdown) {
        "*".to_string()
    } else {
        "body(content(paragraph(elements(textRun(content)))))".to_string()
    };

    let client = ctx.client().await?;
    let doc_path = format!("documents/{}", util::seg(&args.document_id));
    let query = [
        (
            "includeTabsContent",
            if needs_tabs_content { "true" } else { "false" }.to_string(),
        ),
        (
            "suggestionsViewMode",
            args.suggestions_view_mode.as_str().to_string(),
        ),
        ("fields", fields),
    ];

    let doc = match client.get_json(Api::Docs, &doc_path, &query).await {
        Ok(d) => d,
        Err(err) if err.code() == Some(404) => {
            return Err(Error::User(format!(
                "Doc not found (ID: {}).",
                args.document_id
            )));
        }
        Err(err) if err.code() == Some(403) => {
            if args.format == ReadFormat::Text {
                let export_path = format!("files/{}/export", util::seg(&args.document_id));
                let export_query = [("mimeType", "text/plain".to_string())];
                if let Ok(exported) = client
                    .get_text(Api::Drive, &export_path, &export_query)
                    .await
                {
                    return Ok(format_text_response(&exported, max_len, true));
                }
            }
            return Err(Error::User(format!(
                "Permission denied for doc (ID: {}). The Google Docs API may be restricted by your Workspace admin.",
                args.document_id
            )));
        }
        Err(Error::Api { status, message }) => {
            return Err(Error::User(format!(
                "Failed to read doc: {message} (Code: {status})"
            )));
        }
        Err(err @ (Error::User(_) | Error::Auth(_) | Error::NotImplemented(_))) => {
            return Err(err);
        }
        Err(Error::Io(err)) => {
            return Err(Error::User(format!("Failed to read doc: {err}")));
        }
    };

    let content_source = if let Some(tid) = tab_id {
        let target_tab = docs_batch::find_tab_by_id(&doc, tid)
            .ok_or_else(|| Error::User(format!("Tab with ID \"{tid}\" not found in document.")))?;
        let doc_tab = target_tab
            .get("documentTab")
            .filter(|v| !v.is_null())
            .ok_or_else(|| {
                Error::User(format!(
                    "Tab \"{tid}\" does not have content (may not be a document tab)."
                ))
            })?;
        // Include `lists` alongside `body` so ordered/unordered list markers survive tab reads.
        let mut map = Map::new();
        if let Some(body) = doc_tab.get("body") {
            map.insert("body".to_string(), body.clone());
        }
        if let Some(lists) = doc_tab.get("lists") {
            map.insert("lists".to_string(), lists.clone());
        }
        Value::Object(map)
    } else {
        doc
    };

    match args.format {
        ReadFormat::Json => {
            let json_content = serde_json::to_string_pretty(&content_source)
                .map_err(|e| Error::User(format!("Failed to serialize document JSON: {e}")))?;
            let total_len = util::u16len(&json_content) as usize;
            if let Some(limit) = max_len.filter(|&limit| total_len > limit) {
                let truncated = util::truncate_utf16(&json_content, limit);
                return Ok(format!(
                    "{truncated}\n... [JSON truncated: {total_len} total chars]"
                ));
            }
            Ok(json_content)
        }
        ReadFormat::Markdown => {
            let markdown_content = from_docs::docs_to_markdown(&content_source);
            let total_len = util::u16len(&markdown_content) as usize;
            if let Some(limit) = max_len.filter(|&limit| total_len > limit) {
                let truncated = util::truncate_utf16(&markdown_content, limit);
                return Ok(format!(
                    "{truncated}\n\n... [Markdown truncated to {limit} chars of {total_len} total. Use maxLength parameter to adjust limit or remove it to get full content.]"
                ));
            }
            Ok(markdown_content)
        }
        ReadFormat::Text => {
            let mut text_content = String::new();
            if let Some(elements) = content_source
                .get("body")
                .and_then(|b| b.get("content"))
                .and_then(Value::as_array)
            {
                extract_plain_text(elements, &mut text_content);
            }
            Ok(format_text_response(&text_content, max_len, false))
        }
    }
}

fn extract_plain_text(elements: &[Value], out: &mut String) {
    for element in elements {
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
                    out.push_str(s);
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
                            extract_plain_text(cell_content, out);
                        }
                    }
                }
            }
        }
    }
}

fn format_text_response(
    text_content: &str,
    max_len: Option<usize>,
    is_export_fallback: bool,
) -> String {
    if text_content.trim().is_empty() {
        return "Document found, but appears empty.".to_string();
    }
    let total_len = util::u16len(text_content) as usize;
    if let Some(limit) = max_len.filter(|&limit| total_len > limit) {
        let truncated = util::truncate_utf16(text_content, limit);
        if is_export_fallback {
            return format!(
                "Content (truncated to {limit} chars of {total_len} total):\n---\n{truncated}\n\n... [Document continues. Use maxLength parameter to adjust limit or remove it to get full content.]"
            );
        }
        let remaining = total_len - limit;
        return format!(
            "Content (truncated to {limit} chars of {total_len} total):\n---\n{truncated}\n\n... [Document continues for {remaining} more characters. Use maxLength parameter to adjust limit or remove it to get full content.]"
        );
    }
    format!("Content ({total_len} characters):\n---\n{text_content}")
}

pub async fn replace_document_with_markdown(ctx: &Ctx, args: Value) -> Result<String> {
    let args: ReplaceDocumentWithMarkdownArgs = serde_json::from_value(args).map_err(|e| {
        Error::User(format!(
            "Invalid arguments for replaceDocumentWithMarkdown: {e}"
        ))
    })?;
    util::validate_resource_id("documentId", &args.document_id)?;

    let md_len = util::u16len(&args.markdown);
    if md_len == 0 {
        return Err(Error::User(
            "markdown must contain at least 1 character".to_string(),
        ));
    }
    if md_len > MAX_MARKDOWN_U16_LEN {
        return Err(Error::User(format!(
            "markdown must be at most {MAX_MARKDOWN_U16_LEN} characters (got {md_len})"
        )));
    }
    if args.markdown.trim().is_empty() {
        return Err(Error::User(
            "markdown must contain non-whitespace content".to_string(),
        ));
    }

    let tab_id = args.tab_id.as_deref().filter(|s| !s.is_empty());
    let needs_tabs_content = tab_id.is_some();

    let client = ctx.client().await?;
    let range_fields = if needs_tabs_content {
        docs_batch::TAB_BODY_RANGE_FIELDS.to_string()
    } else {
        "body(content(startIndex,endIndex))".to_string()
    };
    let get_fields = if args.preserve_title {
        if needs_tabs_content {
            docs_batch::build_tabs_field_mask(
                "documentTab(body(content(startIndex,endIndex,paragraph(elements(startIndex)))))",
            )
        } else {
            "body(content(startIndex,endIndex,paragraph(elements(startIndex))))".to_string()
        }
    } else {
        range_fields.clone()
    };

    // 1. Get document structure (suggest mode needs INLINE indices per API docs).
    let doc = fetch_doc_for_markdown(
        client,
        &args.document_id,
        needs_tabs_content,
        args.suggest_mode,
        get_fields,
        "apply",
    )
    .await?;

    // 2. Calculate replacement range.
    let body_content = extract_body_content(&doc, tab_id)?;
    let last_end_index = last_body_end_index(body_content)?;
    let end_index = last_end_index.saturating_sub(1);

    let mut start_index: u32 = 1;
    if args.preserve_title {
        for element in body_content {
            if element.get("paragraph").is_some_and(|v| !v.is_null()) {
                if let Some(el_end) = element
                    .get("endIndex")
                    .and_then(Value::as_u64)
                    .filter(|&n| n > 0)
                {
                    start_index = el_end as u32;
                    break;
                }
            }
        }
    }

    // Parse markdown before mutating the document so empty/invalid conversions do not delete content.
    let parse_start = Instant::now();
    let mut requests = to_docs::markdown_to_requests(
        &args.markdown,
        start_index,
        tab_id,
        args.first_heading_as_title,
    )?;
    let parse_elapsed_ms = elapsed_ms(parse_start);
    if requests.is_empty() {
        return Err(Error::User(
            "markdown must contain content that produces document updates".to_string(),
        ));
    }

    let needs_trailing_newline = start_index >= last_end_index;
    let newline_insert_index = end_index.max(1);
    if needs_trailing_newline && args.suggest_mode {
        let mut loc = json!({ "index": newline_insert_index });
        if let Some(tid) = tab_id {
            loc["tabId"] = Value::String(tid.to_string());
        }
        requests.insert(
            0,
            json!({ "insertText": { "location": loc, "text": "\n" } }),
        );
    }

    // 3. Delete existing content.
    let mut delete_response: Option<Value> = None;
    let mut deleted_live = false;
    if end_index > start_index {
        let mut delete_range = json!({
            "startIndex": start_index,
            "endIndex": end_index,
        });
        if let Some(tid) = tab_id {
            delete_range["tabId"] = Value::String(tid.to_string());
        }
        let del_res = docs_batch::execute_batch_update(
            client,
            &args.document_id,
            vec![json!({ "deleteContentRange": { "range": delete_range } })],
            args.suggest_mode,
        )
        .await
        .map_err(wrap_apply_error)?;
        delete_response = Some(del_res);
        deleted_live = !args.suggest_mode;
    }

    let map_post_delete = |err: Error| -> Error {
        if deleted_live {
            wrap_post_delete_error(err, &args.document_id)
        } else {
            wrap_apply_error(err)
        }
    };

    // 4. Clean the surviving trailing paragraph (skipped in suggest mode).
    if !args.suggest_mode {
        if needs_trailing_newline {
            let mut loc = json!({ "index": newline_insert_index });
            if let Some(tid) = tab_id {
                loc["tabId"] = Value::String(tid.to_string());
            }
            docs_batch::execute_batch_update(
                client,
                &args.document_id,
                vec![json!({ "insertText": { "location": loc, "text": "\n" } })],
                false,
            )
            .await
            .map_err(map_post_delete)?;
        }

        let doc_after_delete = fetch_doc_for_markdown(
            client,
            &args.document_id,
            needs_tabs_content,
            false,
            range_fields,
            "apply",
        )
        .await
        .map_err(|err| {
            if deleted_live {
                Error::User(format!(
                    "Previous content in document (ID: {}) was already deleted, so the document is now empty or partially updated. {err}",
                    args.document_id
                ))
            } else {
                err
            }
        })?;

        let survivor_content = if let Some(tid) = tab_id {
            docs_batch::find_tab_by_id(&doc_after_delete, tid)
                .and_then(|t| t.get("documentTab"))
                .and_then(|dt| dt.get("body"))
                .and_then(|b| b.get("content"))
                .and_then(Value::as_array)
        } else {
            doc_after_delete
                .get("body")
                .and_then(|b| b.get("content"))
                .and_then(Value::as_array)
        };

        let survivor_end = survivor_content
            .and_then(|c| c.last())
            .and_then(|el| el.get("endIndex"))
            .and_then(Value::as_u64)
            .map(|n| n as u32)
            .unwrap_or(start_index + 1);

        let mut survivor_range = json!({
            "startIndex": start_index,
            "endIndex": survivor_end,
        });
        if let Some(tid) = tab_id {
            survivor_range["tabId"] = Value::String(tid.to_string());
        }

        let cleanup_requests = vec![
            json!({ "deleteParagraphBullets": { "range": survivor_range } }),
            json!({
                "updateTextStyle": {
                    "range": survivor_range,
                    "textStyle": {
                        "underline": false,
                        "bold": false,
                        "italic": false,
                        "strikethrough": false,
                        "foregroundColor": {},
                        "backgroundColor": {},
                    },
                    "fields": "underline,bold,italic,strikethrough,foregroundColor,backgroundColor",
                }
            }),
        ];
        let _ =
            docs_batch::execute_batch_update(client, &args.document_id, cleanup_requests, false)
                .await;
    }

    // 5. Insert and format markdown.
    let exec_start = Instant::now();
    let requests_snapshot = requests.clone();

    let batch =
        docs_batch::execute_with_splitting(client, &args.document_id, requests, args.suggest_mode)
            .await
            .map_err(map_post_delete)?;
    let total_elapsed_ms = parse_elapsed_ms.saturating_add(elapsed_ms(exec_start));

    let debug_summary = docs_batch::format_insert_result(
        &requests_snapshot,
        parse_elapsed_ms,
        &batch,
        total_elapsed_ms,
    );
    let base = format!(
        "Successfully replaced document content with {md_len} characters of markdown.\n\n{debug_summary}"
    );
    if args.suggest_mode {
        let mut combined_suggestions = Vec::new();
        let mut combined_states = Vec::new();
        if let Some(ref del_res) = delete_response {
            if let Some(arr) = del_res.get("suggestionResponses").and_then(Value::as_array) {
                combined_suggestions.extend(arr.iter().cloned());
            }
            combined_states.push(
                del_res
                    .get("commentUpdateState")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            );
        }
        combined_suggestions.extend(batch.suggestion_responses);
        if let Some(batch_state) = batch.comment_update_state {
            combined_states.push(Some(batch_state));
        }
        let final_state = docs_batch::combine_comment_update_states(&combined_states);
        let note = docs_batch::suggest_mode_note(Some(&final_state), &combined_suggestions);
        return Ok(format!("{base}{note}"));
    }
    Ok(base)
}

pub async fn append_markdown(ctx: &Ctx, args: Value) -> Result<String> {
    let args: AppendMarkdownArgs = serde_json::from_value(args)
        .map_err(|e| Error::User(format!("Invalid arguments for appendMarkdown: {e}")))?;
    util::validate_resource_id("documentId", &args.document_id)?;

    let md_len = util::u16len(&args.markdown);
    if md_len == 0 {
        return Err(Error::User(
            "markdown must contain at least 1 character".to_string(),
        ));
    }
    if args.markdown.trim().is_empty() {
        return Err(Error::User(
            "markdown must contain non-whitespace content".to_string(),
        ));
    }

    let tab_id = args.tab_id.as_deref().filter(|s| !s.is_empty());
    let needs_tabs_content = tab_id.is_some();
    let fields = if needs_tabs_content {
        docs_batch::TAB_BODY_END_INDEX_FIELDS.to_string()
    } else {
        "body(content(endIndex))".to_string()
    };

    let client = ctx.client().await?;
    // 1. Get document end index (suggest mode needs INLINE indices per API docs).
    let doc = fetch_doc_for_markdown(
        client,
        &args.document_id,
        needs_tabs_content,
        args.suggest_mode,
        fields,
        "append",
    )
    .await?;

    let body_content = extract_body_content(&doc, tab_id)?;
    let start_index = last_body_end_index(body_content)?.saturating_sub(1).max(1);
    let needs_spacing = args.add_newline_if_needed && start_index > 1;
    let md_start_index = if needs_spacing {
        start_index
            .checked_add(2)
            .ok_or_else(|| Error::User("Document endIndex exceeds u32 range".to_string()))?
    } else {
        start_index
    };

    // 2. Parse markdown before sending any batchUpdate so no-op/invalid markdown never mutates the doc.
    let parse_start = Instant::now();
    let mut requests = to_docs::markdown_to_requests(
        &args.markdown,
        md_start_index,
        tab_id,
        args.first_heading_as_title,
    )?;
    let parse_elapsed_ms = elapsed_ms(parse_start);
    if requests.is_empty() {
        return Err(Error::User(
            "markdown must contain content that produces document updates".to_string(),
        ));
    }

    if needs_spacing {
        let mut loc = json!({ "index": start_index });
        if let Some(tid) = tab_id {
            loc["tabId"] = Value::String(tid.to_string());
        }
        requests.insert(
            0,
            json!({ "insertText": { "location": loc, "text": "\n\n" } }),
        );
    }

    // 3. Execute insert and format batches.
    let exec_start = Instant::now();
    let requests_snapshot = requests.clone();
    let batch =
        docs_batch::execute_with_splitting(client, &args.document_id, requests, args.suggest_mode)
            .await
            .map_err(|e| wrap_markdown_error("append", e))?;
    let total_elapsed_ms = parse_elapsed_ms.saturating_add(elapsed_ms(exec_start));

    let debug_summary = docs_batch::format_insert_result(
        &requests_snapshot,
        parse_elapsed_ms,
        &batch,
        total_elapsed_ms,
    );
    let base = format!("Successfully appended {md_len} characters of markdown.\n\n{debug_summary}");
    if args.suggest_mode {
        let note = docs_batch::suggest_mode_note(
            batch.comment_update_state.as_deref(),
            &batch.suggestion_responses,
        );
        return Ok(format!("{base}{note}"));
    }
    Ok(base)
}

async fn fetch_doc_for_markdown(
    client: &GoogleClient,
    doc_id: &str,
    needs_tabs_content: bool,
    suggest_mode: bool,
    fields: String,
    action: &str,
) -> Result<Value> {
    let doc_path = format!("documents/{}", util::seg(doc_id));
    let query = [
        (
            "includeTabsContent",
            if needs_tabs_content { "true" } else { "false" }.to_string(),
        ),
        (
            "suggestionsViewMode",
            if suggest_mode {
                "SUGGESTIONS_INLINE"
            } else {
                "PREVIEW_WITHOUT_SUGGESTIONS"
            }
            .to_string(),
        ),
        ("fields", fields),
    ];
    client
        .get_json(Api::Docs, &doc_path, &query)
        .await
        .map_err(|err| wrap_markdown_error(action, err))
}

fn last_body_end_index(body_content: &[Value]) -> Result<u32> {
    let end = body_content
        .last()
        .and_then(|el| el.get("endIndex"))
        .and_then(Value::as_u64)
        .ok_or_else(|| Error::User("No content found in document/tab".to_string()))?;
    u32::try_from(end).map_err(|_| Error::User("Document endIndex exceeds u32 range".to_string()))
}

fn elapsed_ms(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn extract_body_content<'a>(doc: &'a Value, tab_id: Option<&str>) -> Result<&'a [Value]> {
    let content = if let Some(tid) = tab_id {
        let target_tab = docs_batch::find_tab_by_id(doc, tid)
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
            .map(Vec::as_slice)
    } else {
        doc.get("body")
            .and_then(|b| b.get("content"))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
    };

    content
        .filter(|c| !c.is_empty())
        .ok_or_else(|| Error::User("No content found in document/tab".to_string()))
}

fn wrap_apply_error(err: Error) -> Error {
    wrap_markdown_error("apply", err)
}

fn wrap_markdown_error(action: &str, err: Error) -> Error {
    match err {
        e @ (Error::User(_) | Error::Auth(_) | Error::NotImplemented(_)) => e,
        Error::Api { status, message } => Error::User(format!(
            "Failed to {action} markdown: Google API Error ({status}): {message}"
        )),
        Error::Io(e) => Error::User(format!("Failed to {action} markdown: {e}")),
    }
}

fn wrap_post_delete_error(err: Error, doc_id: &str) -> Error {
    let base = wrap_apply_error(err);
    Error::User(format!(
        "Previous content in document (ID: {doc_id}) was already deleted, so the document is now empty or partially updated. {base}"
    ))
}

#[cfg(test)]
mod tests {
    use super::{append_markdown, read_document, replace_document_with_markdown};
    use crate::auth::Ctx;
    use crate::docs_batch;
    use crate::error::Error;
    use crate::google::Endpoints;
    use crate::util;
    use serde_json::{json, Value};
    use wiremock::matchers::{body_partial_json, body_string_contains, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn mock_ctx(server: &MockServer) -> Ctx {
        Ctx::with_token(Endpoints::mock(&server.uri()), "test-token")
    }

    #[tokio::test]
    async fn read_document_text_and_utf16_truncation_no_surrogate_split() {
        let server = MockServer::start().await;
        // "Café 🚀 日本語\n" -> C(1) a(1) f(1) é(1) ' '(1) 🚀(2) ' '(1) 日(1) 本(1) 語(1) \n(1) = 12 UTF-16 units
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-1"))
            .and(query_param("includeTabsContent", "false"))
            .and(query_param(
                "suggestionsViewMode",
                "PREVIEW_WITHOUT_SUGGESTIONS",
            ))
            .and(query_param(
                "fields",
                "body(content(paragraph(elements(textRun(content)))))",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "body": {
                    "content": [
                        {
                            "paragraph": {
                                "elements": [
                                    { "textRun": { "content": "Café 🚀 日本語\n" } }
                                ]
                            }
                        }
                    ]
                }
            })))
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let full = read_document(&ctx, json!({ "documentId": "doc-1" }))
            .await
            .expect("full read");
        assert_eq!(full, "Content (12 characters):\n---\nCafé 🚀 日本語\n");

        // maxLength = 6 cuts right in the middle of the surrogate pair for 🚀 (units 5..7),
        // so truncation must stop before 🚀 ("Café ").
        let trunc = read_document(&ctx, json!({ "documentId": "doc-1", "maxLength": 6 }))
            .await
            .expect("truncated read");
        assert!(trunc.starts_with("Content (truncated to 6 chars of 12 total):\n---\nCafé \n\n"));
        assert!(trunc.contains("Document continues for 6 more characters."));
    }

    #[tokio::test]
    async fn read_document_markdown_with_tab_id_includes_lists() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-tabs"))
            .and(query_param("includeTabsContent", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "documentId": "doc-tabs",
                "title": "Tabs",
                "tabs": [
                    {
                        "tabProperties": { "tabId": "t.1", "title": "First" },
                        "documentTab": {
                            "lists": {
                                "kix.ord": {
                                    "listProperties": {
                                        "nestingLevels": [
                                            { "glyphType": "DECIMAL" }
                                        ]
                                    }
                                }
                            },
                            "body": {
                                "content": [
                                    {
                                        "paragraph": {
                                            "bullet": { "listId": "kix.ord", "nestingLevel": 0 },
                                            "elements": [{ "textRun": { "content": "Item one\n" } }]
                                        }
                                    }
                                ]
                            }
                        }
                    }
                ]
            })))
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let md = read_document(
            &ctx,
            json!({ "documentId": "doc-tabs", "format": "markdown", "tabId": "t.1" }),
        )
        .await
        .expect("markdown tab read");
        assert_eq!(md, "1. Item one");
    }

    #[tokio::test]
    async fn read_document_403_falls_back_to_drive_export_for_text() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-403"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": { "code": 403, "message": "Forbidden" }
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/drive/v3/files/doc-403/export"))
            .and(query_param("mimeType", "text/plain"))
            .respond_with(ResponseTemplate::new(200).set_body_string("Exported café 🚀"))
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let res = read_document(&ctx, json!({ "documentId": "doc-403", "maxLength": 16 }))
            .await
            .expect("drive export fallback");
        assert_eq!(res, "Content (16 characters):\n---\nExported café 🚀");
        // Verify truncation case too (and that maxLength=15 does not split the 🚀 surrogate pair)
        let trunc_emoji = read_document(&ctx, json!({ "documentId": "doc-403", "maxLength": 15 }))
            .await
            .expect("surrogate-safe truncated fallback");
        assert_eq!(
            trunc_emoji,
            "Content (truncated to 15 chars of 16 total):\n---\nExported café \n\n... [Document continues. Use maxLength parameter to adjust limit or remove it to get full content.]"
        );
        let trunc = read_document(&ctx, json!({ "documentId": "doc-403", "maxLength": 8 }))
            .await
            .expect("truncated fallback");
        assert_eq!(
            trunc,
            "Content (truncated to 8 chars of 16 total):\n---\nExported\n\n... [Document continues. Use maxLength parameter to adjust limit or remove it to get full content.]"
        );
    }

    #[tokio::test]
    async fn read_document_403_markdown_does_not_fallback_and_404_is_user_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-403"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": { "code": 403, "message": "Forbidden" }
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-404"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "error": { "code": 404, "message": "Not found" }
            })))
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let err_403 = read_document(
            &ctx,
            json!({ "documentId": "doc-403", "format": "markdown" }),
        )
        .await
        .expect_err("markdown 403");
        assert!(err_403.to_string().contains("Permission denied for doc"));

        let err_404 = read_document(&ctx, json!({ "documentId": "doc-404" }))
            .await
            .expect_err("404");
        assert_eq!(err_404.to_string(), "Doc not found (ID: doc-404).");
    }

    #[tokio::test]
    async fn read_document_rejects_unknown_fields_and_negative_max_length() {
        let server = MockServer::start().await;
        let ctx = mock_ctx(&server);

        let err = read_document(&ctx, json!({ "documentId": "d", "extra": true }))
            .await
            .expect_err("unknown field");
        assert!(err.to_string().contains("Invalid arguments"));

        let err = read_document(&ctx, json!({ "documentId": "d", "maxLength": -1 }))
            .await
            .expect_err("negative maxLength");
        assert!(err.to_string().contains("non-negative"));
    }

    #[tokio::test]
    async fn replace_document_with_markdown_executes_delete_cleanup_and_insert() {
        let server = MockServer::start().await;

        // First GET (initial doc) and second GET (after delete)
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-rep"))
            .and(query_param(
                "suggestionsViewMode",
                "PREVIEW_WITHOUT_SUGGESTIONS",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "body": {
                    "content": [
                        { "startIndex": 1, "endIndex": 12 }
                    ]
                }
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-rep:batchUpdate"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let md = "# Café 🚀\n\nHola **日本語**";
        let out = replace_document_with_markdown(
            &ctx,
            json!({ "documentId": "doc-rep", "markdown": md }),
        )
        .await
        .expect("replace ok");

        let expected_u16 = util::u16len(md);
        assert!(out.starts_with(&format!(
            "Successfully replaced document content with {expected_u16} characters of markdown."
        )));
        assert!(out.contains("Markdown insert completed in"));

        let received = server.received_requests().await.expect("requests");
        // 1: GET doc, 2: POST deleteContentRange, 3: GET survivor, 4: POST cleanup, 5+: insert/format batches
        assert!(received.len() >= 5);
        let delete_body: Value =
            serde_json::from_slice(&received[1].body).expect("delete body json");
        assert_eq!(
            delete_body["requests"][0]["deleteContentRange"]["range"],
            json!({ "startIndex": 1, "endIndex": 11 })
        );
    }

    #[tokio::test]
    async fn replace_document_with_markdown_suggest_mode_skips_cleanup_and_adds_note() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-sug"))
            .and(query_param("suggestionsViewMode", "SUGGESTIONS_INLINE"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "body": {
                    "content": [
                        { "startIndex": 1, "endIndex": 5 }
                    ]
                }
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-sug:batchUpdate"))
            .and(body_partial_json(json!({
                "writeControl": { "writeMode": "SUGGEST" }
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "commentUpdateState": "ALL_SAVED",
                "suggestionResponses": [{ "createdSuggestionIds": ["s1"] }]
            })))
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let out = replace_document_with_markdown(
            &ctx,
            json!({
                "documentId": "doc-sug",
                "markdown": "Hello",
                "suggestMode": true
            }),
        )
        .await
        .expect("suggest mode ok");

        assert!(out.contains("comment_update_state: ALL_SAVED"));
        assert!(out.contains("created: 1"));

        let received = server.received_requests().await.expect("requests");
        // Only 1 GET (no survivor GET in suggest mode)
        let get_count = received
            .iter()
            .filter(|r| r.method == reqwest::Method::GET)
            .count();
        assert_eq!(get_count, 1);
    }

    #[tokio::test]
    async fn replace_document_with_markdown_validates_u16_bounds_and_unknown_fields() {
        let server = MockServer::start().await;
        let ctx = mock_ctx(&server);

        let err_empty =
            replace_document_with_markdown(&ctx, json!({ "documentId": "d", "markdown": "" }))
                .await
                .expect_err("empty markdown");
        assert!(err_empty.to_string().contains("at least 1"));

        // 250_001 emojis = 500_002 UTF-16 code units (> 500_000)
        let too_long = "🚀".repeat(250_001);
        let err_long = replace_document_with_markdown(
            &ctx,
            json!({ "documentId": "d", "markdown": too_long }),
        )
        .await
        .expect_err("too long markdown");
        assert!(err_long.to_string().contains("500000"));

        let err_extra = replace_document_with_markdown(
            &ctx,
            json!({ "documentId": "d", "markdown": "hi", "unknown": 1 }),
        )
        .await
        .expect_err("unknown field");
        assert!(err_extra.to_string().contains("Invalid arguments"));
    }

    #[tokio::test]
    async fn read_document_json_truncation_and_preserve_title() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-json"))
            .and(query_param("fields", "*"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "body": {
                    "content": [
                        { "paragraph": { "elements": [{ "textRun": { "content": "Title\n" } }] }, "startIndex": 1, "endIndex": 7 },
                        { "paragraph": { "elements": [{ "textRun": { "content": "Body\n" } }] }, "startIndex": 7, "endIndex": 12 }
                    ]
                }
            })))
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let out = read_document(
            &ctx,
            json!({ "documentId": "doc-json", "format": "json", "maxLength": 20 }),
        )
        .await
        .expect("json truncated");
        assert!(out.contains("... [JSON truncated:"));
        assert!(out.contains("total chars]"));

        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-pres"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "body": {
                    "content": [
                        { "paragraph": { "elements": [{ "textRun": { "content": "Title\n" } }] }, "startIndex": 1, "endIndex": 7 },
                        { "paragraph": { "elements": [{ "textRun": { "content": "Old\n" } }] }, "startIndex": 7, "endIndex": 11 }
                    ]
                }
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-pres:batchUpdate"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .mount(&server)
            .await;

        let _ = replace_document_with_markdown(
            &ctx,
            json!({ "documentId": "doc-pres", "markdown": "New body", "preserveTitle": true }),
        )
        .await
        .expect("preserveTitle ok");

        let received = server.received_requests().await.expect("requests");
        let del_req = received
            .iter()
            .find(|r| {
                r.url.path() == "/docs/v1/documents/doc-pres:batchUpdate"
                    && r.method == reqwest::Method::POST
            })
            .expect("delete batchUpdate");
        let del_body: Value = serde_json::from_slice(&del_req.body).expect("json");
        assert_eq!(
            del_body["requests"][0]["deleteContentRange"]["range"],
            json!({ "startIndex": 7, "endIndex": 10 })
        );
    }

    #[tokio::test]
    async fn replace_document_preserve_title_requests_paragraph_and_title_only() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-title-only"))
            .and(query_param(
                "fields",
                "body(content(startIndex,endIndex,paragraph(elements(startIndex))))",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "body": {
                    "content": [
                        { "startIndex": 0, "endIndex": 1, "sectionBreak": {} },
                        { "paragraph": { "elements": [{ "startIndex": 1 }] }, "startIndex": 1, "endIndex": 7 }
                    ]
                }
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-title-only"))
            .and(query_param("fields", "body(content(startIndex,endIndex))"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "body": {
                    "content": [
                        { "startIndex": 0, "endIndex": 1, "sectionBreak": {} },
                        { "paragraph": { "elements": [{ "startIndex": 1 }] }, "startIndex": 1, "endIndex": 7 },
                        { "startIndex": 7, "endIndex": 8 }
                    ]
                }
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-title-only:batchUpdate"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        replace_document_with_markdown(
            &ctx,
            json!({
                "documentId": "doc-title-only",
                "markdown": "Body text",
                "preserveTitle": true
            }),
        )
        .await
        .expect("title-only preserveTitle succeeds");

        let received = server.received_requests().await.expect("requests");
        let posts: Vec<Value> = received
            .iter()
            .filter(|r| r.method == reqwest::Method::POST)
            .map(|r| serde_json::from_slice(&r.body).unwrap())
            .collect();
        // First POST must insert "\n" at index 6 (last_end_index - 1), NOT deleteContentRange.
        assert_eq!(
            posts[0]["requests"][0],
            json!({ "insertText": { "location": { "index": 6 }, "text": "\n" } })
        );
        // Markdown insert must start at index 7.
        let has_body_insert = posts.iter().any(|p| {
            p["requests"].as_array().is_some_and(|arr| {
                arr.iter().any(|req| {
                    req == &json!({
                        "insertText": { "location": { "index": 7 }, "text": "Body text" }
                    })
                })
            })
        });
        assert!(has_body_insert);
    }

    #[tokio::test]
    async fn replace_document_rejects_whitespace_only_markdown_without_deleting() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let err = replace_document_with_markdown(
            &ctx,
            json!({ "documentId": "doc-1", "markdown": "   \n\t" }),
        )
        .await
        .expect_err("whitespace-only markdown rejected");
        assert!(matches!(err, Error::User(_)));
    }

    #[tokio::test]
    async fn replace_document_suggest_mode_captures_delete_state_and_suggestions() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-sug-del"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "body": { "content": [{ "startIndex": 1, "endIndex": 10 }] }
            })))
            .mount(&server)
            .await;

        // Delete batch fails to confirm ALL_SAVED; insert and format batches return ALL_SAVED.
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-sug-del:batchUpdate"))
            .and(body_string_contains("\"deleteContentRange\""))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "commentUpdateState": "NO_UPDATES_REQUESTED",
                "suggestionResponses": [{ "deletedSuggestionIds": ["del-1"] }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-sug-del:batchUpdate"))
            .and(body_string_contains("\"insertText\""))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "commentUpdateState": "ALL_SAVED",
                "suggestionResponses": [{ "createdSuggestionIds": ["ins-1"] }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-sug-del:batchUpdate"))
            .and(body_string_contains("\"updateParagraphStyle\""))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "commentUpdateState": "ALL_SAVED",
                "suggestionResponses": []
            })))
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let out = replace_document_with_markdown(
            &ctx,
            json!({ "documentId": "doc-sug-del", "markdown": "New", "suggestMode": true }),
        )
        .await
        .expect("suggest mode succeeds with warning");
        assert!(out.contains("WARNING: the API did not confirm suggestion threads were saved"));
        assert!(out.contains("NO_UPDATES_REQUESTED"));
        assert!(out.contains("created: 1, deleted: 1"));
    }

    #[tokio::test]
    async fn replace_document_reports_deleted_content_if_insert_fails_after_delete() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-fail"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "body": { "content": [{ "startIndex": 1, "endIndex": 10 }] }
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-fail:batchUpdate"))
            .and(body_string_contains("\"deleteContentRange\""))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-fail:batchUpdate"))
            .and(body_string_contains("\"deleteParagraphBullets\""))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-fail:batchUpdate"))
            .and(body_string_contains("\"insertText\""))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "error": { "code": 400, "message": "Invalid requests[0]" }
            })))
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let err = replace_document_with_markdown(
            &ctx,
            json!({ "documentId": "doc-fail", "markdown": "Fail" }),
        )
        .await
        .expect_err("insert failure");
        let msg = err.to_string();
        assert!(msg.contains("already deleted"));
        assert!(msg.contains("empty or partially updated"));
    }

    #[tokio::test]
    async fn docs_tools_reject_empty_and_dot_segment_ids() {
        let server = MockServer::start().await;
        let ctx = mock_ctx(&server);
        for bad in ["", ".", ".."] {
            assert!(matches!(
                read_document(&ctx, json!({ "documentId": bad }))
                    .await
                    .unwrap_err(),
                Error::User(_)
            ));
            assert!(matches!(
                replace_document_with_markdown(
                    &ctx,
                    json!({ "documentId": bad, "markdown": "ok" })
                )
                .await
                .unwrap_err(),
                Error::User(_)
            ));
            assert!(matches!(
                append_markdown(&ctx, json!({ "documentId": bad, "markdown": "ok" }))
                    .await
                    .unwrap_err(),
                Error::User(_)
            ));
        }
    }

    #[tokio::test]
    async fn append_markdown_adds_spacing_uses_heading_1_default_and_counts_utf16() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-app"))
            .and(query_param("includeTabsContent", "false"))
            .and(query_param(
                "suggestionsViewMode",
                "PREVIEW_WITHOUT_SUGGESTIONS",
            ))
            .and(query_param("fields", "body(content(endIndex))"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "body": {
                    "content": [
                        { "startIndex": 0, "endIndex": 1 },
                        { "startIndex": 1, "endIndex": 12 }
                    ]
                }
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-app:batchUpdate"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let md = "# Heading 🚀\n\nBody";
        assert_eq!(util::u16len(md), 18);

        let out = append_markdown(
            &ctx,
            json!({
                "documentId": "doc-app",
                "markdown": md
            }),
        )
        .await
        .expect("append ok");

        assert!(out.starts_with("Successfully appended 18 characters of markdown.\n\n"));
        assert!(out.contains("Markdown insert completed in"));

        let received = server.received_requests().await.expect("requests");
        let posts: Vec<Value> = received
            .iter()
            .filter(|r| r.method == reqwest::Method::POST)
            .map(|r| serde_json::from_slice(&r.body).unwrap())
            .collect();
        // First POST atomically inserts "\n\n" at endIndex - 1 = 11 before markdown inserts at index 13.
        assert_eq!(
            posts[0]["requests"][0],
            json!({ "insertText": { "location": { "index": 11 }, "text": "\n\n" } })
        );
        // Markdown starts at index 13 after adding "\n\n", and firstHeadingAsTitle defaults to false -> HEADING_1.
        let has_heading_insert = posts.iter().any(|p| {
            p["requests"].as_array().is_some_and(|arr| {
                arr.iter().any(|req| {
                    req == &json!({
                        "insertText": { "location": { "index": 13 }, "text": "Heading 🚀" }
                    })
                })
            })
        });
        assert!(has_heading_insert);
        let has_heading_1_style = posts.iter().any(|p| {
            p["requests"].as_array().is_some_and(|arr| {
                arr.iter().any(|req| {
                    req.get("updateParagraphStyle")
                        .and_then(|u| u.get("paragraphStyle"))
                        .and_then(|ps| ps.get("namedStyleType"))
                        .and_then(Value::as_str)
                        == Some("HEADING_1")
                })
            })
        });
        assert!(has_heading_1_style);
    }

    #[tokio::test]
    async fn append_markdown_tab_suggest_mode_and_skip_spacing_on_empty_doc() {
        let server = MockServer::start().await;

        // Empty tab (endIndex 2 -> startIndex 1): must skip "\n\n" spacing even when addNewlineIfNeeded is true.
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-app-tab"))
            .and(query_param("includeTabsContent", "true"))
            .and(query_param("suggestionsViewMode", "SUGGESTIONS_INLINE"))
            .and(query_param("fields", docs_batch::TAB_BODY_END_INDEX_FIELDS))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "tabs": [
                    {
                        "tabProperties": { "tabId": "t.2" },
                        "documentTab": {
                            "body": {
                                "content": [{ "endIndex": 2 }]
                            }
                        }
                    }
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-app-tab:batchUpdate"))
            .and(body_partial_json(json!({
                "writeControl": { "writeMode": "SUGGEST" }
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "commentUpdateState": "ALL_SAVED",
                "suggestionResponses": [{ "createdSuggestionIds": ["s1"] }]
            })))
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let out = append_markdown(
            &ctx,
            json!({
                "documentId": "doc-app-tab",
                "markdown": "# Doc Title",
                "tabId": "t.2",
                "firstHeadingAsTitle": true,
                "suggestMode": true
            }),
        )
        .await
        .expect("tab suggest append ok");

        assert!(out.contains("comment_update_state: ALL_SAVED"));
        assert!(out.contains("created: 1"));

        let received = server.received_requests().await.expect("requests");
        let posts: Vec<Value> = received
            .iter()
            .filter(|r| r.method == reqwest::Method::POST)
            .map(|r| serde_json::from_slice(&r.body).unwrap())
            .collect();
        // No "\n\n" spacing POST because startIndex == 1; first POST inserts "Doc Title" at index 1 in tab t.2.
        assert_eq!(
            posts[0]["requests"][0],
            json!({
                "insertText": { "location": { "index": 1, "tabId": "t.2" }, "text": "Doc Title" }
            })
        );
        // firstHeadingAsTitle=true styles H1 as TITLE.
        let has_title_style = posts.iter().any(|p| {
            p["requests"].as_array().is_some_and(|arr| {
                arr.iter().any(|req| {
                    req.get("updateParagraphStyle")
                        .and_then(|u| u.get("paragraphStyle"))
                        .and_then(|ps| ps.get("namedStyleType"))
                        .and_then(Value::as_str)
                        == Some("TITLE")
                })
            })
        });
        assert!(has_title_style);
    }

    #[tokio::test]
    async fn append_markdown_respects_add_newline_false_and_validates_inputs() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-no-nl"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "body": { "content": [{ "endIndex": 10 }] }
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-no-nl:batchUpdate"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        append_markdown(
            &ctx,
            json!({
                "documentId": "doc-no-nl",
                "markdown": "Inline",
                "addNewlineIfNeeded": false
            }),
        )
        .await
        .expect("append without newline ok");

        let received = server.received_requests().await.expect("requests");
        let posts: Vec<Value> = received
            .iter()
            .filter(|r| r.method == reqwest::Method::POST)
            .map(|r| serde_json::from_slice(&r.body).unwrap())
            .collect();
        assert_eq!(
            posts[0]["requests"][0],
            json!({ "insertText": { "location": { "index": 9 }, "text": "Inline" } })
        );

        let err_empty = append_markdown(&ctx, json!({ "documentId": "d", "markdown": "" }))
            .await
            .expect_err("empty markdown");
        assert!(err_empty.to_string().contains("at least 1"));

        let err_extra = append_markdown(
            &ctx,
            json!({ "documentId": "d", "markdown": "hi", "extra": true }),
        )
        .await
        .expect_err("unknown field");
        assert!(err_extra.to_string().contains("Invalid arguments"));
    }

    #[tokio::test]
    async fn append_markdown_retries_get_only_and_reports_missing_tab() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-retry"))
            .respond_with(ResponseTemplate::new(503).set_body_json(json!({
                "error": { "code": 503, "message": "Unavailable" }
            })))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-retry"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "body": { "content": [{ "endIndex": 5 }] }
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-retry:batchUpdate"))
            .respond_with(ResponseTemplate::new(503).set_body_json(json!({
                "error": { "code": 503, "message": "Write failed" }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let err = append_markdown(
            &ctx,
            json!({ "documentId": "doc-retry", "markdown": "Text" }),
        )
        .await
        .expect_err("POST 503 must not retry");
        assert_eq!(
            err.to_string(),
            "Failed to append markdown: Google API Error (503): Write failed"
        );

        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-missing-tab"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "tabs": [{ "tabProperties": { "tabId": "t.1" }, "documentTab": { "body": { "content": [{ "endIndex": 2 }] } } }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let err_tab = append_markdown(
            &ctx,
            json!({ "documentId": "doc-missing-tab", "markdown": "Text", "tabId": "t.99" }),
        )
        .await
        .expect_err("missing tab");
        assert_eq!(
            err_tab.to_string(),
            "Tab with ID \"t.99\" not found in document."
        );
    }

    #[tokio::test]
    async fn append_markdown_reports_partial_write_when_format_fails_after_insert() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-app-fmt-fail"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "body": { "content": [{ "endIndex": 10 }] }
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-app-fmt-fail:batchUpdate"))
            .and(body_string_contains("\"insertText\""))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-app-fmt-fail:batchUpdate"))
            .and(body_string_contains("\"updateTextStyle\""))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "error": { "code": 400, "message": "Invalid requests[0]: invalid URL" }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let err = append_markdown(
            &ctx,
            json!({
                "documentId": "doc-app-fmt-fail",
                "markdown": "Summary [see](relative-file.md)"
            }),
        )
        .await
        .expect_err("format failure must report partial write");
        let msg = err.to_string();
        assert!(matches!(err, Error::User(_)));
        assert!(msg.contains("partially modified"));
        assert!(msg.contains("format phase (batch 1/1)"));
        assert!(msg.contains("insert: 1 batch"));
        assert!(msg.contains("Review the document before retrying"));
    }

    #[tokio::test]
    async fn append_markdown_reports_partial_write_when_large_insert_chunk_2_fails() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-app-big-fail"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "body": { "content": [{ "endIndex": 10 }] }
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-app-big-fail:batchUpdate"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-app-big-fail:batchUpdate"))
            .respond_with(ResponseTemplate::new(503).set_body_json(json!({
                "error": { "code": 503, "message": "Service unavailable" }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let large_md = "Para **bold**\n\n".repeat(26);
        let err = append_markdown(
            &ctx,
            json!({
                "documentId": "doc-app-big-fail",
                "markdown": large_md
            }),
        )
        .await
        .expect_err("second insert chunk fails");
        let msg = err.to_string();
        assert!(matches!(err, Error::User(_)));
        assert!(msg.contains("partially modified"));
        assert!(msg.contains("insert phase (batch 2/2)"));
        assert!(msg.contains("insert: 1 batch (50 requests)"));
        assert!(msg.contains("503"));
    }

    #[tokio::test]
    async fn append_markdown_rejects_whitespace_and_noop_markdown_without_mutating() {
        let server = MockServer::start().await;
        let ctx = mock_ctx(&server);

        // Whitespace-only must fail before any GET or POST.
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-ws"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;

        let err_ws = append_markdown(
            &ctx,
            json!({ "documentId": "doc-ws", "markdown": "   \n\t " }),
        )
        .await
        .expect_err("whitespace-only rejected");
        assert!(matches!(err_ws, Error::User(_)));

        // Non-whitespace markdown that produces zero requests must not send any POST.
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-noop"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "body": { "content": [{ "endIndex": 10 }] }
            })))
            .expect(2)
            .mount(&server)
            .await;

        for noop_md in ["> ", "[ref]: https://example.com"] {
            let err_noop = append_markdown(
                &ctx,
                json!({
                    "documentId": "doc-noop",
                    "markdown": noop_md,
                    "suggestMode": true
                }),
            )
            .await
            .expect_err("no-op markdown rejected");
            assert!(matches!(err_noop, Error::User(_)));
        }
    }

    #[tokio::test]
    async fn append_markdown_suggest_mode_captures_spacing_state_and_suggestions() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-app-sug"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "body": { "content": [{ "endIndex": 10 }] }
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-app-sug:batchUpdate"))
            .and(body_string_contains("\"\\n\\n\""))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "commentUpdateState": "PARTIAL_SAVE",
                "suggestionResponses": [{ "createdSuggestionIds": ["s-space-ins"] }]
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-app-sug:batchUpdate"))
            .and(body_string_contains("\"updateParagraphStyle\""))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "commentUpdateState": "ALL_SAVED",
                "suggestionResponses": [{ "createdSuggestionIds": ["s-fmt"] }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let out = append_markdown(
            &ctx,
            json!({
                "documentId": "doc-app-sug",
                "markdown": "# Nota",
                "suggestMode": true
            }),
        )
        .await
        .expect("suggest mode succeeds with combined warning");
        assert!(out.contains("WARNING: the API did not confirm suggestion threads were saved"));
        assert!(out.contains("PARTIAL_SAVE"));
        assert!(out.contains("created: 2"));
    }

    #[tokio::test]
    async fn append_markdown_clamps_start_index_to_one_when_body_end_index_is_one() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-min-idx"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "body": { "content": [{ "endIndex": 1 }] }
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-min-idx:batchUpdate"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(2)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        append_markdown(
            &ctx,
            json!({
                "documentId": "doc-min-idx",
                "markdown": "Hello",
                "addNewlineIfNeeded": true
            }),
        )
        .await
        .expect("clamped start index succeeds");

        let received = server.received_requests().await.expect("requests");
        let posts: Vec<Value> = received
            .iter()
            .filter(|r| r.method == reqwest::Method::POST)
            .map(|r| serde_json::from_slice(&r.body).expect("json"))
            .collect();
        assert_eq!(posts.len(), 2);
        assert_eq!(
            posts[0]["requests"][0],
            json!({ "insertText": { "location": { "index": 1 }, "text": "Hello" } })
        );
        assert_eq!(
            posts[1]["requests"][0]["updateParagraphStyle"]["range"],
            json!({ "startIndex": 1, "endIndex": 7 })
        );
    }
}
