//! Tools ported in this module: createSheetsComment, createSheetsCellNote, listSheetsComments, getSheetsComment, replyToSheetsComment, resolveSheetsComment, deleteSheetsComment.
//!
//! Differences from original JS (`tools/sheets/comments/*.js`, `googleSheetsApiHelpers.js`):
//! - All 7 tools enforce `#[serde(deny_unknown_fields)]` (including `createSheetsComment` and `createSheetsCellNote`, which used `z.object` in JS) and validate `spreadsheetId`, `commentId`, and path-interpolated `range` via `util::validate_resource_id` before making API calls.
//! - Input validation failures (empty content, both `cell` and `range`, missing `sheetName`, invalid A1/range syntax, non-positive `row`/`rows`) return `Error::User` directly prior to contacting Google APIs rather than being wrapped inside a `Failed to ...:` catch block.
//! - `a1_to_row_col`, `validate_a1_cell`, and `parse_a1_to_grid_range` reject row `0` (e.g., `A0`) and overflowing column letters instead of underflowing or returning negative indices; `parse_deep_link` returns `None` on malformed percent-encoding instead of throwing.
//! - `resolveSheetsComment` reports partial writes explicitly: if `PATCH` succeeds and the follow-up verification `GET` fails, the error states that the resolve update was already applied before verification failed.
//! - Authentication errors from `ctx.client()` propagate directly instead of being wrapped in tool error messages.
//! - `parse_sheets_anchor` accepts a sheet id serialized as a JSON string as well as a number.
//! - `listSheetsComments` keeps the `row` / `rows` filter active when a requested row falls outside
//!   the `u32` range, so such a row matches no comment instead of disabling the filter.
//! - `row_col_to_a1` renders the 1-based row number in `u64`, so an anchor row of `u32::MAX`
//!   cannot overflow.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::auth::Ctx;
use crate::error::{Error, Result};
use crate::google::{Api, GoogleClient};
use crate::tools::sheets::parse_sheet_range as parse_range_for_note;
use crate::util;

const COMMENT_FIELDS: &str = "id,content,anchor,quotedFileContent,author,createdTime,modifiedTime,resolved,replies(id,content,author,createdTime)";
const COMMENT_LIST_FIELDS: &str = "comments(id,content,anchor,quotedFileContent,author,createdTime,modifiedTime,resolved,replies(id,content,author,createdTime)),nextPageToken";
const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";

fn default_true() -> bool {
    true
}

fn default_false() -> bool {
    false
}

fn parse_args<T: for<'de> Deserialize<'de>>(args: Value) -> Result<T> {
    serde_json::from_value(args).map_err(|err| Error::User(format!("Invalid arguments: {err}")))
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

fn to_pretty_json<T: Serialize>(value: &T) -> Result<String> {
    serde_json::to_string_pretty(value)
        .map_err(|err| Error::User(format!("Failed to serialize response: {err}")))
}

fn encode_uri_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for &b in value.as_bytes() {
        if b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            )
        {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX_UPPER[(b >> 4) as usize] as char);
            out.push(HEX_UPPER[(b & 0x0f) as usize] as char);
        }
    }
    out
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = hex_val(bytes[i + 1])?;
            let lo = hex_val(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

// ============================================================================
// commentAnchor helpers (ported from tools/sheets/comments/commentAnchor.js)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CommentLocation {
    sheet_id: i64,
    row: u32,
    col: u32,
}

fn extract_comment_location(comment: &Value) -> Option<CommentLocation> {
    if let Some(anchor) = comment.get("anchor").and_then(Value::as_str) {
        if !anchor.is_empty() {
            if let Some(loc) = parse_sheets_anchor(anchor) {
                return Some(loc);
            }
        }
    }
    if let Some(content) = comment.get("content").and_then(Value::as_str) {
        if !content.is_empty() {
            return parse_deep_link(content);
        }
    }
    None
}

fn parse_sheets_anchor(anchor_str: &str) -> Option<CommentLocation> {
    let anchor: Value = serde_json::from_str(anchor_str).ok()?;
    let actions = anchor.get("a")?.as_array()?;
    for action in actions {
        if let Some(sht) = action.get("sht").filter(|v| v.is_object()) {
            let sid = sht.get("sid").and_then(|v| {
                v.as_i64()
                    .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
            });
            let rng = sht.get("rng").filter(|v| v.is_object());
            if let (Some(sheet_id), Some(rng_obj)) = (sid, rng) {
                let row = rng_obj
                    .get("r")
                    .and_then(Value::as_u64)
                    .and_then(|n| u32::try_from(n).ok())
                    .unwrap_or(0);
                let col = rng_obj
                    .get("c")
                    .and_then(Value::as_u64)
                    .and_then(|n| u32::try_from(n).ok())
                    .unwrap_or(0);
                return Some(CommentLocation { sheet_id, row, col });
            }
        }
    }
    None
}

fn parse_deep_link(content: &str) -> Option<CommentLocation> {
    static DEEP_LINK_RE: OnceLock<Regex> = OnceLock::new();
    let re = DEEP_LINK_RE.get_or_init(|| {
        Regex::new(r"#gid=([0-9]+)&range=([^&\s)]+)").expect("valid deep-link regex")
    });
    let caps = re.captures(content)?;
    let sheet_id: i64 = caps.get(1)?.as_str().parse().ok()?;
    let decoded = percent_decode(caps.get(2)?.as_str())?;
    let a1_range = match decoded.rsplit_once('!') {
        Some((_, after)) => after,
        None => decoded.as_str(),
    };
    let top_left = a1_range.split(':').next().unwrap_or("");
    let (row, col) = a1_to_row_col(top_left)?;
    Some(CommentLocation { sheet_id, row, col })
}

fn col_letters_to_index(col_str: &str) -> Option<u32> {
    if col_str.is_empty() {
        return None;
    }
    let mut col = 0u32;
    for b in col_str.bytes() {
        let upper = b.to_ascii_uppercase();
        if !upper.is_ascii_uppercase() {
            return None;
        }
        col = col
            .checked_mul(26)?
            .checked_add(u32::from(upper - b'A') + 1)?;
    }
    col.checked_sub(1)
}

fn a1_to_row_col(a1: &str) -> Option<(u32, u32)> {
    static A1_RE: OnceLock<Regex> = OnceLock::new();
    let re = A1_RE.get_or_init(|| Regex::new(r"^([A-Za-z]+)([0-9]+)$").expect("valid A1 regex"));
    let caps = re.captures(a1.trim())?;
    let col = col_letters_to_index(caps.get(1)?.as_str())?;
    let row_one_based: u32 = caps.get(2)?.as_str().parse().ok()?;
    let row = row_one_based.checked_sub(1)?;
    Some((row, col))
}

fn row_col_to_a1(row: u32, col: u32) -> String {
    let mut col_chars = Vec::new();
    let mut c = i64::from(col);
    loop {
        let rem = (c % 26) as u8;
        col_chars.push((b'A' + rem) as char);
        c = (c / 26) - 1;
        if c < 0 {
            break;
        }
    }
    let col_str: String = col_chars.into_iter().rev().collect();
    format!("{col_str}{}", u64::from(row) + 1)
}

fn non_empty_str_or_null(val: Option<&Value>) -> Value {
    match val.and_then(Value::as_str) {
        Some(s) if !s.is_empty() => Value::String(s.to_string()),
        _ => Value::Null,
    }
}

fn author_display_name(container: &Value) -> Value {
    non_empty_str_or_null(container.get("author").and_then(|a| a.get("displayName")))
}

fn quoted_text_value(comment: &Value) -> Value {
    non_empty_str_or_null(
        comment
            .get("quotedFileContent")
            .and_then(|q| q.get("value")),
    )
}

// ============================================================================
// createSheetsComment
// ============================================================================

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct CreateSheetsCommentArgs {
    spreadsheet_id: String,
    content: String,
    sheet_name: Option<String>,
    cell: Option<String>,
    range: Option<String>,
    #[serde(default = "default_true")]
    include_cell_link: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct QuotedFileContentBody<'a> {
    value: &'a str,
    mime_type: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CreateCommentBody<'a> {
    content: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    quoted_file_content: Option<QuotedFileContentBody<'a>>,
}

struct ParsedCommentLocation {
    sheet_name: String,
    a1_range: String,
}

fn unquote_sheet_name(sheet_name: &str) -> String {
    let trimmed = sheet_name.trim();
    if let Some(inner) = trimmed
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
    {
        return inner.replace("''", "'");
    }
    trimmed.to_string()
}

fn quote_sheet_name(sheet_name: &str) -> String {
    format!("'{}'", sheet_name.replace('\'', "''"))
}

fn validate_a1_cell(a1: &str) -> Result<()> {
    if a1_to_row_col(a1).is_none() {
        return Err(Error::User(format!("Invalid A1 cell reference: {a1}")));
    }
    Ok(())
}

fn parse_comment_location(
    value: &str,
    fallback_sheet_name: Option<&str>,
) -> Result<ParsedCommentLocation> {
    let (raw_sheet_name, a1_range) = match value.rsplit_once('!') {
        Some((left, right)) => (Some(unquote_sheet_name(left)), right),
        None => (fallback_sheet_name.map(str::to_string), value),
    };
    let sheet_name = raw_sheet_name.filter(|s| !s.is_empty()).ok_or_else(|| {
        Error::User(
            "Could not determine the target sheet name for the spreadsheet comment.".to_string(),
        )
    })?;
    let start_cell = a1_range.split(':').next().unwrap_or("");
    validate_a1_cell(start_cell)?;
    Ok(ParsedCommentLocation {
        sheet_name,
        a1_range: a1_range.to_string(),
    })
}

fn build_cell_url(spreadsheet_id: &str, sheet_id: i64, a1_range: &str) -> String {
    format!(
        "https://docs.google.com/spreadsheets/d/{}/edit#gid={}&range={}",
        spreadsheet_id,
        sheet_id,
        encode_uri_component(a1_range)
    )
}

async fn resolve_sheet_id_for_comment(
    client: &GoogleClient,
    spreadsheet_id: &str,
    sheet_name: &str,
) -> Result<i64> {
    let path = format!("spreadsheets/{}", util::seg(spreadsheet_id));
    let query = [("fields", "sheets.properties(sheetId,title)".to_string())];
    let response = client
        .get_json(Api::Sheets, &path, &query)
        .await
        .map_err(|err| {
            Error::User(format!(
                "Failed to create spreadsheet comment: {}",
                api_error_message(&err)
            ))
        })?;

    let sheets = response
        .get("sheets")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    for sheet in sheets {
        let props = sheet.get("properties");
        let title = props.and_then(|p| p.get("title")).and_then(Value::as_str);
        let sheet_id = props.and_then(|p| p.get("sheetId")).and_then(Value::as_i64);
        if title == Some(sheet_name) {
            if let Some(id) = sheet_id {
                return Ok(id);
            }
        }
    }
    Err(Error::User(format!(
        "Failed to create spreadsheet comment: Sheet \"{sheet_name}\" was not found in spreadsheet {spreadsheet_id}."
    )))
}

fn format_cell_js_string(cell: &Value) -> String {
    match cell {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => {
            if *b {
                "true".to_string()
            } else {
                "false".to_string()
            }
        }
        Value::Null => "null".to_string(),
        other => other.to_string(),
    }
}

async fn read_range_text(
    client: &GoogleClient,
    spreadsheet_id: &str,
    range: &str,
) -> Result<Option<String>> {
    util::validate_resource_id("range", range)?;
    let path = format!(
        "spreadsheets/{}/values/{}",
        util::seg(spreadsheet_id),
        util::seg(range)
    );
    let query = [("valueRenderOption", "FORMATTED_VALUE".to_string())];
    let response = client
        .get_json(Api::Sheets, &path, &query)
        .await
        .map_err(|err| {
            Error::User(format!(
                "Failed to create spreadsheet comment: {}",
                api_error_message(&err)
            ))
        })?;

    let values = response
        .get("values")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if values.is_empty() {
        return Ok(None);
    }

    let lines: Vec<String> = values
        .iter()
        .filter_map(|row| {
            let row_arr = row.as_array()?;
            let line = row_arr
                .iter()
                .map(format_cell_js_string)
                .collect::<Vec<_>>()
                .join("\t");
            let trimmed = line.trim_end().to_string();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        })
        .collect();

    if lines.is_empty() {
        Ok(None)
    } else {
        Ok(Some(lines.join("\n")))
    }
}

pub async fn create_sheets_comment(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: CreateSheetsCommentArgs = parse_args(args)?;
    util::validate_resource_id("spreadsheetId", &parsed.spreadsheet_id)?;
    if util::u16len(&parsed.content) == 0 {
        return Err(Error::User(
            "content must be at least 1 character.".to_string(),
        ));
    }

    let cell_opt = parsed.cell.as_deref().filter(|s| !s.is_empty());
    let range_opt = parsed.range.as_deref().filter(|s| !s.is_empty());
    let sheet_name_opt = parsed.sheet_name.as_deref().filter(|s| !s.is_empty());

    if cell_opt.is_some() && range_opt.is_some() {
        return Err(Error::User(
            "Provide either cell or range, not both.".to_string(),
        ));
    }

    let parsed_location = if let Some(target) = cell_opt.or(range_opt) {
        if sheet_name_opt.is_none() && !target.contains('!') {
            return Err(Error::User(
                "sheetName is required when cell or range does not include a sheet prefix."
                    .to_string(),
            ));
        }
        Some(parse_comment_location(target, sheet_name_opt)?)
    } else {
        None
    };

    let client = ctx.client().await?;
    eprintln!("Creating spreadsheet comment in {}", parsed.spreadsheet_id);

    let mut quoted_text: Option<String> = None;
    let mut location_label: Option<String> = None;
    let mut cell_url: Option<String> = None;

    if let Some(loc) = parsed_location {
        let sheet_id =
            resolve_sheet_id_for_comment(client, &parsed.spreadsheet_id, &loc.sheet_name).await?;
        let full_range = format!("{}!{}", quote_sheet_name(&loc.sheet_name), loc.a1_range);
        quoted_text = read_range_text(client, &parsed.spreadsheet_id, &full_range).await?;
        location_label = Some(format!("{}!{}", loc.sheet_name, loc.a1_range));
        cell_url = Some(build_cell_url(
            &parsed.spreadsheet_id,
            sheet_id,
            &loc.a1_range,
        ));
    }

    let final_content = match (parsed.include_cell_link, &cell_url, &location_label) {
        (true, Some(url), Some(label)) => format!("{}\n\n→ {label}: {url}", parsed.content),
        _ => parsed.content.clone(),
    };

    let body = serde_json::to_value(CreateCommentBody {
        content: &final_content,
        quoted_file_content: quoted_text.as_deref().map(|qt| QuotedFileContentBody {
            value: qt,
            mime_type: "text/plain",
        }),
    })
    .map_err(|err| Error::User(format!("Failed to serialize comment body: {err}")))?;

    let path = format!("files/{}/comments", util::seg(&parsed.spreadsheet_id));
    let query = [("fields", "id,quotedFileContent,createdTime".to_string())];
    let response = client
        .send_json(Method::POST, Api::Drive, &path, &query, Some(&body))
        .await
        .map_err(|err| {
            let msg = api_error_message(&err);
            eprintln!("Error creating sheets comment: {msg}");
            Error::User(format!("Failed to create spreadsheet comment: {msg}"))
        })?;

    let comment_id = response.get("id").and_then(Value::as_str).unwrap_or("");
    let link_note = match (parsed.include_cell_link, &cell_url, &location_label) {
        (true, Some(_), Some(label)) => format!(
            " A click-through link to {label} was added to the comment body so users can jump to the target cell."
        ),
        (_, _, Some(label)) => format!(" Target location: {label}."),
        _ => String::new(),
    };

    Ok(format!(
        "Comment added successfully. Comment ID: {comment_id}.{link_note} Note: the Drive API cannot natively anchor spreadsheet comments to a cell in the Sheets UI; use the click-through link to navigate to the location."
    ))
}

// ============================================================================
// createSheetsCellNote
// ============================================================================

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct CreateSheetsCellNoteArgs {
    spreadsheet_id: String,
    range: String,
    content: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct GridRange {
    sheet_id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    start_row_index: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    end_row_index: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    start_column_index: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    end_column_index: Option<u32>,
}

fn parse_a1_to_grid_range(a1_range: &str, sheet_id: i64) -> Result<GridRange> {
    static ROW_ONLY_RE: OnceLock<Regex> = OnceLock::new();
    static COL_ONLY_RE: OnceLock<Regex> = OnceLock::new();
    static STANDARD_RE: OnceLock<Regex> = OnceLock::new();

    let row_only_re = ROW_ONLY_RE
        .get_or_init(|| Regex::new(r"^([0-9]+)(?::([0-9]+))?$").expect("valid row-only regex"));
    if let Some(caps) = row_only_re.captures(a1_range) {
        let start_1: u32 = caps
            .get(1)
            .and_then(|m| m.as_str().parse().ok())
            .filter(|&n: &u32| n >= 1)
            .ok_or_else(|| {
                Error::User(format!(
                    "Invalid range format: \"{a1_range}\". Expected \"A1:B2\", \"1:1\" (whole row), or \"A:A\" (whole column)."
                ))
            })?;
        let start_row = start_1 - 1;
        let end_row = match caps.get(2) {
            Some(m) => m
                .as_str()
                .parse::<u32>()
                .ok()
                .filter(|&n| n >= 1)
                .ok_or_else(|| {
                    Error::User(format!(
                        "Invalid range format: \"{a1_range}\". Expected \"A1:B2\", \"1:1\" (whole row), or \"A:A\" (whole column)."
                    ))
                })?,
            None => start_row + 1,
        };
        return Ok(GridRange {
            sheet_id,
            start_row_index: Some(start_row),
            end_row_index: Some(end_row),
            start_column_index: None,
            end_column_index: None,
        });
    }

    let col_only_re = COL_ONLY_RE.get_or_init(|| {
        Regex::new(r"^([A-Za-z]+)(?::([A-Za-z]+))?$").expect("valid col-only regex")
    });
    if let Some(caps) = col_only_re.captures(a1_range) {
        let start_col = caps
            .get(1)
            .and_then(|m| col_letters_to_index(m.as_str()))
            .ok_or_else(|| {
                Error::User(format!(
                    "Invalid range format: \"{a1_range}\". Expected \"A1:B2\", \"1:1\" (whole row), or \"A:A\" (whole column)."
                ))
            })?;
        let end_col = match caps.get(2) {
            Some(m) => col_letters_to_index(m.as_str())
                .and_then(|c| c.checked_add(1))
                .ok_or_else(|| {
                    Error::User(format!(
                        "Invalid range format: \"{a1_range}\". Expected \"A1:B2\", \"1:1\" (whole row), or \"A:A\" (whole column)."
                    ))
                })?,
            None => start_col + 1,
        };
        return Ok(GridRange {
            sheet_id,
            start_row_index: None,
            end_row_index: None,
            start_column_index: Some(start_col),
            end_column_index: Some(end_col),
        });
    }

    let standard_re = STANDARD_RE.get_or_init(|| {
        Regex::new(r"^([A-Za-z]+)([0-9]+)(?::([A-Za-z]+)([0-9]+))?$").expect("valid A1 range regex")
    });
    if let Some(caps) = standard_re.captures(a1_range) {
        let start_col = caps
            .get(1)
            .and_then(|m| col_letters_to_index(m.as_str()))
            .ok_or_else(|| {
                Error::User(format!(
                    "Invalid range format: \"{a1_range}\". Expected \"A1:B2\", \"1:1\" (whole row), or \"A:A\" (whole column)."
                ))
            })?;
        let start_1: u32 = caps
            .get(2)
            .and_then(|m| m.as_str().parse().ok())
            .filter(|&n: &u32| n >= 1)
            .ok_or_else(|| {
                Error::User(format!(
                    "Invalid range format: \"{a1_range}\". Expected \"A1:B2\", \"1:1\" (whole row), or \"A:A\" (whole column)."
                ))
            })?;
        let start_row = start_1 - 1;
        let end_col = match caps.get(3) {
            Some(m) => col_letters_to_index(m.as_str())
                .and_then(|c| c.checked_add(1))
                .ok_or_else(|| {
                    Error::User(format!(
                        "Invalid range format: \"{a1_range}\". Expected \"A1:B2\", \"1:1\" (whole row), or \"A:A\" (whole column)."
                    ))
                })?,
            None => start_col + 1,
        };
        let end_row = match caps.get(4) {
            Some(m) => m
                .as_str()
                .parse::<u32>()
                .ok()
                .filter(|&n| n >= 1)
                .ok_or_else(|| {
                    Error::User(format!(
                        "Invalid range format: \"{a1_range}\". Expected \"A1:B2\", \"1:1\" (whole row), or \"A:A\" (whole column)."
                    ))
                })?,
            None => start_row + 1,
        };
        return Ok(GridRange {
            sheet_id,
            start_row_index: Some(start_row),
            end_row_index: Some(end_row),
            start_column_index: Some(start_col),
            end_column_index: Some(end_col),
        });
    }

    Err(Error::User(format!(
        "Invalid range format: \"{a1_range}\". Expected \"A1:B2\", \"1:1\" (whole row), or \"A:A\" (whole column)."
    )))
}

async fn resolve_sheet_id_for_note(
    client: &GoogleClient,
    spreadsheet_id: &str,
    sheet_name: Option<&str>,
) -> Result<i64> {
    let path = format!("spreadsheets/{}", util::seg(spreadsheet_id));
    let query = [("includeGridData", "false".to_string())];
    let metadata = client
        .get_json(Api::Sheets, &path, &query)
        .await
        .map_err(|err| match err.code() {
            Some(404) => Error::User(format!(
                "Spreadsheet not found (ID: {spreadsheet_id}). Check the ID."
            )),
            Some(403) => Error::User(format!(
                "Permission denied for spreadsheet (ID: {spreadsheet_id}). Ensure you have read access."
            )),
            _ => Error::User(format!(
                "Failed to get spreadsheet metadata: {}",
                api_error_message(&err)
            )),
        })?;

    let sheets = metadata
        .get("sheets")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    if let Some(target_name) = sheet_name {
        for sheet in sheets {
            let props = sheet.get("properties");
            if props.and_then(|p| p.get("title")).and_then(Value::as_str) == Some(target_name) {
                if let Some(id) = props.and_then(|p| p.get("sheetId")).and_then(Value::as_i64) {
                    return Ok(id);
                }
            }
        }
        return Err(Error::User(format!(
            "Sheet \"{target_name}\" not found in spreadsheet."
        )));
    }

    sheets
        .first()
        .and_then(|s| s.get("properties"))
        .and_then(|p| p.get("sheetId"))
        .and_then(Value::as_i64)
        .ok_or_else(|| Error::User("Spreadsheet has no sheets.".to_string()))
}

pub async fn create_sheets_cell_note(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: CreateSheetsCellNoteArgs = parse_args(args)?;
    util::validate_resource_id("spreadsheetId", &parsed.spreadsheet_id)?;
    if util::u16len(&parsed.content) == 0 {
        return Err(Error::User(
            "content must be at least 1 character.".to_string(),
        ));
    }

    let (sheet_name, a1_range) = parse_range_for_note(&parsed.range);
    // Validate range syntax before making network calls.
    let _ = parse_a1_to_grid_range(a1_range, 0)?;

    let client = ctx.client().await?;
    eprintln!(
        "Creating native cell note on {} in {}",
        parsed.range, parsed.spreadsheet_id
    );

    let sheet_id =
        resolve_sheet_id_for_note(client, &parsed.spreadsheet_id, sheet_name.as_deref()).await?;
    let grid_range = parse_a1_to_grid_range(a1_range, sheet_id)?;

    let body = json!({
        "requests": [
            {
                "repeatCell": {
                    "range": grid_range,
                    "cell": { "note": parsed.content },
                    "fields": "note"
                }
            }
        ]
    });
    let path = format!(
        "spreadsheets/{}:batchUpdate",
        util::seg(&parsed.spreadsheet_id)
    );

    client
        .send_json(Method::POST, Api::Sheets, &path, &[], Some(&body))
        .await
        .map_err(|err| {
            let msg = api_error_message(&err);
            eprintln!("Error creating sheets cell note: {msg}");
            match err.code() {
                Some(404) => Error::User(format!(
                    "Spreadsheet not found (ID: {}). Check the ID.",
                    parsed.spreadsheet_id
                )),
                Some(403) => Error::User(format!(
                    "Permission denied for spreadsheet (ID: {}). Ensure you have write access.",
                    parsed.spreadsheet_id
                )),
                _ => Error::User(format!("Failed to create cell note: {msg}")),
            }
        })?;

    Ok(format!(
        "Cell note added successfully to range \"{}\".",
        parsed.range
    ))
}

// ============================================================================
// listSheetsComments
// ============================================================================

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ListSheetsCommentsArgs {
    spreadsheet_id: String,
    sheet_name: Option<String>,
    row: Option<i64>,
    rows: Option<Vec<i64>>,
    cell: Option<String>,
    range: Option<String>,
    #[serde(default = "default_false")]
    include_resolved: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ListCommentOut {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<Value>,
    author: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<Value>,
    cell: Value,
    sheet_name: Value,
    quoted_text: Value,
    resolved: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    created_time: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    modified_time: Option<Value>,
    reply_count: usize,
}

#[derive(Serialize)]
struct ListCommentsOut {
    comments: Vec<ListCommentOut>,
    total: usize,
}

#[derive(Debug, Clone, Copy)]
struct ParsedA1FilterRange {
    start_row: u32,
    end_row: u32,
    start_col: u32,
    end_col: u32,
}

fn parse_corner_for_filter(s: &str) -> (Option<u32>, Option<u32>) {
    static COL_ONLY_RE: OnceLock<Regex> = OnceLock::new();
    static ROW_ONLY_RE: OnceLock<Regex> = OnceLock::new();

    let col_only_re =
        COL_ONLY_RE.get_or_init(|| Regex::new(r"^[A-Za-z]+$").expect("valid col regex"));
    let row_only_re = ROW_ONLY_RE.get_or_init(|| Regex::new(r"^[0-9]+$").expect("valid row regex"));

    if col_only_re.is_match(s) {
        return (None, col_letters_to_index(s));
    }
    if row_only_re.is_match(s) {
        let row = s.parse::<u32>().ok().and_then(|r| r.checked_sub(1));
        return (row, None);
    }
    match a1_to_row_col(s) {
        Some((row, col)) => (Some(row), Some(col)),
        None => (None, None),
    }
}

fn parse_a1_filter_range(range: &str) -> ParsedA1FilterRange {
    let stripped = match range.rsplit_once('!') {
        Some((_, after)) => after,
        None => range,
    };
    let mut parts = stripped.split(':');
    let first = parts.next().unwrap_or("");
    let second = parts.next();

    let (start_r, start_c) = parse_corner_for_filter(first);
    let (end_r, end_c) = match second {
        Some(s) => parse_corner_for_filter(s),
        None => (start_r, start_c),
    };

    ParsedA1FilterRange {
        start_row: start_r.unwrap_or(0),
        end_row: end_r.unwrap_or(999_999),
        start_col: start_c.unwrap_or(0),
        end_col: end_c.unwrap_or(999_999),
    }
}

pub async fn list_sheets_comments(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: ListSheetsCommentsArgs = parse_args(args)?;
    util::validate_resource_id("spreadsheetId", &parsed.spreadsheet_id)?;

    if let Some(r) = parsed.row {
        if r < 1 {
            return Err(Error::User("row must be an integer >= 1.".to_string()));
        }
    }
    if let Some(ref rs) = parsed.rows {
        if rs.iter().any(|&r| r < 1) {
            return Err(Error::User(
                "rows entries must be integers >= 1.".to_string(),
            ));
        }
    }

    let client = ctx.client().await?;
    eprintln!("Listing comments for spreadsheet {}", parsed.spreadsheet_id);

    let comments_path = format!("files/{}/comments", util::seg(&parsed.spreadsheet_id));
    let mut comments: Vec<Value> = Vec::new();
    let mut page_token: Option<String> = None;

    loop {
        let mut query = vec![
            ("fields", COMMENT_LIST_FIELDS.to_string()),
            ("pageSize", "100".to_string()),
        ];
        if let Some(ref pt) = page_token {
            query.push(("pageToken", pt.clone()));
        }

        let response = client
            .get_json(Api::Drive, &comments_path, &query)
            .await
            .map_err(|err| {
                let msg = api_error_message(&err);
                eprintln!("Error listing sheets comments: {msg}");
                Error::User(format!("Failed to list spreadsheet comments: {msg}"))
            })?;

        if let Some(items) = response.get("comments").and_then(Value::as_array) {
            comments.extend(items.iter().cloned());
        }

        page_token = response
            .get("nextPageToken")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if page_token.is_none() {
            break;
        }
    }

    let sheet_name_opt = parsed.sheet_name.as_deref().filter(|s| !s.is_empty());
    let cell_opt = parsed.cell.as_deref().filter(|s| !s.is_empty());
    let range_opt = parsed.range.as_deref().filter(|s| !s.is_empty());

    let need_sheet_meta = sheet_name_opt.is_some()
        || parsed.row.is_some()
        || parsed.rows.is_some()
        || cell_opt.is_some()
        || range_opt.is_some();

    let mut sheet_gid_map: HashMap<i64, String> = HashMap::new();
    if need_sheet_meta {
        let meta_path = format!("spreadsheets/{}", util::seg(&parsed.spreadsheet_id));
        let meta_query = [("fields", "sheets.properties".to_string())];
        let meta = client
            .get_json(Api::Sheets, &meta_path, &meta_query)
            .await
            .map_err(|err| {
                let msg = api_error_message(&err);
                eprintln!("Error listing sheets comments: {msg}");
                Error::User(format!("Failed to list spreadsheet comments: {msg}"))
            })?;

        if let Some(sheets) = meta.get("sheets").and_then(Value::as_array) {
            for sheet in sheets {
                let props = sheet.get("properties");
                let sid = props.and_then(|p| p.get("sheetId")).and_then(Value::as_i64);
                let title = props
                    .and_then(|p| p.get("title"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty());
                if let (Some(id), Some(name)) = (sid, title) {
                    sheet_gid_map.insert(id, name.to_string());
                }
            }
        }
    }

    let range_filter = range_opt.map(parse_a1_filter_range);
    let cell_filter = cell_opt.and_then(a1_to_row_col);
    let row_set: Option<HashSet<u32>> = if let Some(r) = parsed.row {
        // A row outside the u32 range cannot match any anchor, so keep an empty set instead of
        // dropping the filter.
        let mut set = HashSet::new();
        if let Ok(idx) = u32::try_from(r - 1) {
            set.insert(idx);
        }
        Some(set)
    } else {
        parsed.rows.as_ref().map(|rs| {
            rs.iter()
                .filter_map(|&r| u32::try_from(r - 1).ok())
                .collect()
        })
    };

    let result: Vec<ListCommentOut> = comments
        .iter()
        .filter(|comment| {
            let resolved = comment
                .get("resolved")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !parsed.include_resolved && resolved {
                return false;
            }
            let cell_info = extract_comment_location(comment);
            if let (Some(target_sheet), Some(ci)) = (sheet_name_opt, cell_info) {
                if let Some(resolved_name) = sheet_gid_map.get(&ci.sheet_id) {
                    if resolved_name != target_sheet {
                        return false;
                    }
                }
            }
            let Some(ci) = cell_info else {
                return range_filter.is_none() && cell_filter.is_none() && row_set.is_none();
            };
            if let Some(rf) = range_filter {
                return ci.row >= rf.start_row
                    && ci.row <= rf.end_row
                    && ci.col >= rf.start_col
                    && ci.col <= rf.end_col;
            }
            if let Some((cf_row, cf_col)) = cell_filter {
                return ci.row == cf_row && ci.col == cf_col;
            }
            if let Some(ref rs) = row_set {
                return rs.contains(&ci.row);
            }
            true
        })
        .map(|comment| {
            let cell_info = extract_comment_location(comment);
            let (cell_ref, sheet_title) = match cell_info {
                Some(ci) => {
                    let a1 = Value::String(row_col_to_a1(ci.row, ci.col));
                    let title = if !sheet_gid_map.is_empty() {
                        sheet_gid_map
                            .get(&ci.sheet_id)
                            .map(|s| Value::String(s.clone()))
                            .unwrap_or(Value::Null)
                    } else {
                        Value::Null
                    };
                    (a1, title)
                }
                None => (Value::Null, Value::Null),
            };
            let reply_count = comment
                .get("replies")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);

            ListCommentOut {
                id: comment.get("id").cloned(),
                author: author_display_name(comment),
                content: comment.get("content").cloned(),
                cell: cell_ref,
                sheet_name: sheet_title,
                quoted_text: quoted_text_value(comment),
                resolved: comment
                    .get("resolved")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                created_time: comment.get("createdTime").cloned(),
                modified_time: comment.get("modifiedTime").cloned(),
                reply_count,
            }
        })
        .collect();

    let total = result.len();
    to_pretty_json(&ListCommentsOut {
        comments: result,
        total,
    })
}

// ============================================================================
// getSheetsComment
// ============================================================================

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct GetSheetsCommentArgs {
    spreadsheet_id: String,
    comment_id: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GetCommentReplyOut {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<Value>,
    author: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    created_time: Option<Value>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GetCommentOut {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<Value>,
    author: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<Value>,
    cell: Value,
    quoted_text: Value,
    resolved: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    created_time: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    modified_time: Option<Value>,
    replies: Vec<GetCommentReplyOut>,
}

pub async fn get_sheets_comment(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: GetSheetsCommentArgs = parse_args(args)?;
    util::validate_resource_id("spreadsheetId", &parsed.spreadsheet_id)?;
    util::validate_resource_id("commentId", &parsed.comment_id)?;

    let client = ctx.client().await?;
    eprintln!(
        "Getting comment {} from spreadsheet {}",
        parsed.comment_id, parsed.spreadsheet_id
    );

    let path = format!(
        "files/{}/comments/{}",
        util::seg(&parsed.spreadsheet_id),
        util::seg(&parsed.comment_id)
    );
    let query = [("fields", COMMENT_FIELDS.to_string())];
    let comment = client
        .get_json(Api::Drive, &path, &query)
        .await
        .map_err(|err| {
            let msg = api_error_message(&err);
            eprintln!("Error getting sheets comment: {msg}");
            Error::User(format!("Failed to get comment: {msg}"))
        })?;

    let cell = extract_comment_location(&comment)
        .map(|ci| Value::String(row_col_to_a1(ci.row, ci.col)))
        .unwrap_or(Value::Null);

    let replies = comment
        .get("replies")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|r| GetCommentReplyOut {
                    id: r.get("id").cloned(),
                    author: author_display_name(r),
                    content: r.get("content").cloned(),
                    created_time: r.get("createdTime").cloned(),
                })
                .collect()
        })
        .unwrap_or_default();

    to_pretty_json(&GetCommentOut {
        id: comment.get("id").cloned(),
        author: author_display_name(&comment),
        content: comment.get("content").cloned(),
        cell,
        quoted_text: quoted_text_value(&comment),
        resolved: comment
            .get("resolved")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        created_time: comment.get("createdTime").cloned(),
        modified_time: comment.get("modifiedTime").cloned(),
        replies,
    })
}

// ============================================================================
// replyToSheetsComment
// ============================================================================

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ReplyToSheetsCommentArgs {
    spreadsheet_id: String,
    comment_id: String,
    content: String,
}

pub async fn reply_to_sheets_comment(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: ReplyToSheetsCommentArgs = parse_args(args)?;
    util::validate_resource_id("spreadsheetId", &parsed.spreadsheet_id)?;
    util::validate_resource_id("commentId", &parsed.comment_id)?;
    if util::u16len(&parsed.content) == 0 {
        return Err(Error::User(
            "content must be at least 1 character.".to_string(),
        ));
    }

    let client = ctx.client().await?;
    eprintln!(
        "Adding reply to comment {} in spreadsheet {}",
        parsed.comment_id, parsed.spreadsheet_id
    );

    let path = format!(
        "files/{}/comments/{}/replies",
        util::seg(&parsed.spreadsheet_id),
        util::seg(&parsed.comment_id)
    );
    let query = [("fields", "id,content,author,createdTime".to_string())];
    let body = json!({ "content": parsed.content });

    let response = client
        .send_json(Method::POST, Api::Drive, &path, &query, Some(&body))
        .await
        .map_err(|err| {
            let msg = api_error_message(&err);
            eprintln!("Error adding reply to sheets comment: {msg}");
            Error::User(format!("Failed to add reply: {msg}"))
        })?;

    let reply_id = response.get("id").and_then(Value::as_str).unwrap_or("");
    Ok(format!("Reply added successfully. Reply ID: {reply_id}"))
}

// ============================================================================
// resolveSheetsComment
// ============================================================================

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ResolveSheetsCommentArgs {
    spreadsheet_id: String,
    comment_id: String,
}

#[derive(Serialize)]
struct ResolveCommentBody {
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<Value>,
    resolved: bool,
}

pub async fn resolve_sheets_comment(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: ResolveSheetsCommentArgs = parse_args(args)?;
    util::validate_resource_id("spreadsheetId", &parsed.spreadsheet_id)?;
    util::validate_resource_id("commentId", &parsed.comment_id)?;

    let client = ctx.client().await?;
    eprintln!(
        "Resolving comment {} in spreadsheet {}",
        parsed.comment_id, parsed.spreadsheet_id
    );

    let path = format!(
        "files/{}/comments/{}",
        util::seg(&parsed.spreadsheet_id),
        util::seg(&parsed.comment_id)
    );

    let current_comment = client
        .get_json(Api::Drive, &path, &[("fields", "content".to_string())])
        .await
        .map_err(|err| {
            let msg = api_error_message(&err);
            eprintln!("Error resolving sheets comment: {msg}");
            Error::User(format!("Failed to resolve comment: {msg}"))
        })?;

    let update_body = serde_json::to_value(ResolveCommentBody {
        content: current_comment.get("content").cloned(),
        resolved: true,
    })
    .map_err(|err| Error::User(format!("Failed to serialize resolve body: {err}")))?;

    client
        .send_json(
            Method::PATCH,
            Api::Drive,
            &path,
            &[("fields", "id,resolved".to_string())],
            Some(&update_body),
        )
        .await
        .map_err(|err| {
            let msg = api_error_message(&err);
            eprintln!("Error resolving sheets comment: {msg}");
            Error::User(format!("Failed to resolve comment: {msg}"))
        })?;

    let verify_comment = client
        .get_json(Api::Drive, &path, &[("fields", "resolved".to_string())])
        .await
        .map_err(|err| {
            let msg = api_error_message(&err);
            eprintln!("Error verifying resolved sheets comment: {msg}");
            Error::User(format!(
                "Resolve update for comment {} was applied, but verifying the resolved status failed: {msg}",
                parsed.comment_id
            ))
        })?;

    if verify_comment
        .get("resolved")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        Ok(format!(
            "Comment {} has been marked as resolved.",
            parsed.comment_id
        ))
    } else {
        Ok(format!(
            "Attempted to resolve comment {}, but the resolved status may not persist in the Sheets UI due to API limitations. The comment can be resolved manually in the Google Sheets interface.",
            parsed.comment_id
        ))
    }
}

// ============================================================================
// deleteSheetsComment
// ============================================================================

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct DeleteSheetsCommentArgs {
    spreadsheet_id: String,
    comment_id: String,
}

pub async fn delete_sheets_comment(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: DeleteSheetsCommentArgs = parse_args(args)?;
    util::validate_resource_id("spreadsheetId", &parsed.spreadsheet_id)?;
    util::validate_resource_id("commentId", &parsed.comment_id)?;

    let client = ctx.client().await?;
    eprintln!(
        "Deleting comment {} from spreadsheet {}",
        parsed.comment_id, parsed.spreadsheet_id
    );

    let path = format!(
        "files/{}/comments/{}",
        util::seg(&parsed.spreadsheet_id),
        util::seg(&parsed.comment_id)
    );

    client
        .send_json(Method::DELETE, Api::Drive, &path, &[], None)
        .await
        .map_err(|err| {
            let msg = api_error_message(&err);
            eprintln!("Error deleting sheets comment: {msg}");
            Error::User(format!("Failed to delete comment: {msg}"))
        })?;

    Ok(format!("Comment {} has been deleted.", parsed.comment_id))
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::google::Endpoints;
    use wiremock::matchers::{
        body_json, header, method, path, query_param, query_param_is_missing,
    };
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn mock_ctx(server: &MockServer) -> Ctx {
        Ctx::with_token(Endpoints::mock(&server.uri()), "test-token")
    }

    #[test]
    fn comment_anchor_and_a1_helpers_work() {
        assert_eq!(a1_to_row_col("A1"), Some((0, 0)));
        assert_eq!(a1_to_row_col(" B3 "), Some((2, 1)));
        assert_eq!(a1_to_row_col("AA10"), Some((9, 26)));
        assert_eq!(a1_to_row_col("A0"), None);
        assert_eq!(a1_to_row_col("bad"), None);
        assert_eq!(a1_to_row_col("ZZZZZZZZZZ1"), None);

        assert_eq!(row_col_to_a1(0, 0), "A1");
        assert_eq!(row_col_to_a1(2, 1), "B3");
        assert_eq!(row_col_to_a1(9, 26), "AA10");
        assert_eq!(row_col_to_a1(0, 25), "Z1");

        let anchor = r#"{"a":[{"sht":{"sid":42,"rng":{"r":2,"c":3}}}]}"#;
        assert_eq!(
            parse_sheets_anchor(anchor),
            Some(CommentLocation {
                sheet_id: 42,
                row: 2,
                col: 3
            })
        );
        assert_eq!(parse_sheets_anchor("not json"), None);

        // Drive may serialize the sheet id as a JSON string.
        let string_sid = r#"{"a":[{"sht":{"sid":"42","rng":{"r":2,"c":3}}}]}"#;
        assert_eq!(
            parse_sheets_anchor(string_sid),
            Some(CommentLocation {
                sheet_id: 42,
                row: 2,
                col: 3
            })
        );

        // A u32::MAX row index must not overflow when rendered as 1-based A1.
        assert_eq!(row_col_to_a1(u32::MAX, 0), "A4294967296");

        let link_comment = json!({
            "anchor": r#"{"a":[{"sht":{"sid":7,"rng":{"r":1,"c":1}}}]}"#,
            "content": "Review\n\n→ Sheet1!D4: https://docs.google.com/spreadsheets/d/sp1/edit#gid=0&range=D4"
        });
        assert_eq!(
            extract_comment_location(&link_comment),
            Some(CommentLocation {
                sheet_id: 7,
                row: 1,
                col: 1
            })
        );

        let deep_only = json!({
            "content": "Check this\n\n→ Sheet2!B3:D5: https://docs.google.com/spreadsheets/d/sp1/edit#gid=99&range=B3%3AD5"
        });
        assert_eq!(
            extract_comment_location(&deep_only),
            Some(CommentLocation {
                sheet_id: 99,
                row: 2,
                col: 1
            })
        );

        let bad_percent = json!({
            "content": "https://docs.google.com/spreadsheets/d/sp1/edit#gid=0&range=%ZZ"
        });
        assert_eq!(extract_comment_location(&bad_percent), None);

        assert_eq!(unquote_sheet_name("'It''s Sheet'"), "It's Sheet");
        assert_eq!(unquote_sheet_name("'"), "'");
        assert_eq!(encode_uri_component("B3:D5"), "B3%3AD5");
    }

    #[tokio::test]
    async fn create_sheets_comment_without_location_happy_path() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/drive/v3/files/sp_1/comments"))
            .and(header("authorization", "Bearer test-token"))
            .and(query_param("fields", "id,quotedFileContent,createdTime"))
            .and(body_json(json!({ "content": "General feedback" })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "cmt_1",
                "createdTime": "2026-04-01T10:00:00Z"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let out = create_sheets_comment(
            &ctx,
            json!({
                "spreadsheetId": "sp_1",
                "content": "General feedback"
            }),
        )
        .await
        .expect("create_sheets_comment succeeds");

        assert_eq!(
            out,
            "Comment added successfully. Comment ID: cmt_1. Note: the Drive API cannot natively anchor spreadsheet comments to a cell in the Sheets UI; use the click-through link to navigate to the location."
        );
    }

    #[tokio::test]
    async fn create_sheets_comment_with_cell_and_link_happy_path() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/sheets/v4/spreadsheets/sp_1"))
            .and(query_param("fields", "sheets.properties(sheetId,title)"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "sheets": [
                    { "properties": { "sheetId": 0, "title": "Overview" } },
                    { "properties": { "sheetId": 123, "title": "It's Data" } }
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path(
                "/sheets/v4/spreadsheets/sp_1/values/%27It%27%27s%20Data%27%21B3%3AD4",
            ))
            .and(query_param("valueRenderOption", "FORMATTED_VALUE"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "values": [["Total", 42], ["", ""]]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let expected_content = "Verify figure\n\n→ It's Data!B3:D4: https://docs.google.com/spreadsheets/d/sp_1/edit#gid=123&range=B3%3AD4";
        Mock::given(method("POST"))
            .and(path("/drive/v3/files/sp_1/comments"))
            .and(query_param("fields", "id,quotedFileContent,createdTime"))
            .and(body_json(json!({
                "content": expected_content,
                "quotedFileContent": {
                    "value": "Total\t42",
                    "mimeType": "text/plain"
                }
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "cmt_2",
                "createdTime": "2026-04-01T10:01:00Z"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let out = create_sheets_comment(
            &ctx,
            json!({
                "spreadsheetId": "sp_1",
                "content": "Verify figure",
                "range": "'It''s Data'!B3:D4"
            }),
        )
        .await
        .expect("create_sheets_comment with range succeeds");

        assert_eq!(
            out,
            "Comment added successfully. Comment ID: cmt_2. A click-through link to It's Data!B3:D4 was added to the comment body so users can jump to the target cell. Note: the Drive API cannot natively anchor spreadsheet comments to a cell in the Sheets UI; use the click-through link to navigate to the location."
        );
    }

    #[tokio::test]
    async fn create_sheets_comment_without_link_and_validation_and_errors() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/sheets/v4/spreadsheets/sp_1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "sheets": [{ "properties": { "sheetId": 5, "title": "Sheet1" } }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(
                "/sheets/v4/spreadsheets/sp_1/values/%27Sheet1%27%21C2",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/drive/v3/files/sp_1/comments"))
            .and(body_json(json!({ "content": "No link" })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "id": "cmt_3" })))
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let out = create_sheets_comment(
            &ctx,
            json!({
                "spreadsheetId": "sp_1",
                "content": "No link",
                "sheetName": "Sheet1",
                "cell": "C2",
                "includeCellLink": false
            }),
        )
        .await
        .expect("create_sheets_comment without link succeeds");
        assert!(out.contains("Target location: Sheet1!C2."));

        // Validation errors
        assert!(matches!(
            create_sheets_comment(&ctx, json!({ "spreadsheetId": ".", "content": "hi" }))
                .await
                .unwrap_err(),
            Error::User(_)
        ));
        assert!(matches!(
            create_sheets_comment(&ctx, json!({ "spreadsheetId": "sp_1", "content": "" }))
                .await
                .unwrap_err(),
            Error::User(_)
        ));
        assert!(matches!(
            create_sheets_comment(
                &ctx,
                json!({ "spreadsheetId": "sp_1", "content": "hi", "cell": "A1", "range": "A1:B2", "sheetName": "Sheet1" })
            )
            .await
            .unwrap_err(),
            Error::User(_)
        ));
        assert!(matches!(
            create_sheets_comment(
                &ctx,
                json!({ "spreadsheetId": "sp_1", "content": "hi", "cell": "A1" })
            )
            .await
            .unwrap_err(),
            Error::User(_)
        ));
        assert!(matches!(
            create_sheets_comment(
                &ctx,
                json!({ "spreadsheetId": "sp_1", "content": "hi", "cell": "Sheet1!invalid" })
            )
            .await
            .unwrap_err(),
            Error::User(_)
        ));

        // API error mapping (403 on comment creation, does not retry POST)
        Mock::given(method("POST"))
            .and(path("/drive/v3/files/sp_err/comments"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": { "code": 403, "message": "Forbidden" }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let err =
            create_sheets_comment(&ctx, json!({ "spreadsheetId": "sp_err", "content": "hi" }))
                .await
                .expect_err("403 maps to UserError");
        assert_eq!(
            err.to_string(),
            "Failed to create spreadsheet comment: Forbidden"
        );
    }

    #[tokio::test]
    async fn create_sheets_cell_note_happy_path_validation_and_errors() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/sheets/v4/spreadsheets/sp_note"))
            .and(query_param("includeGridData", "false"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "sheets": [
                    { "properties": { "sheetId": 0, "title": "First" } },
                    { "properties": { "sheetId": 88, "title": "Review" } }
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_note:batchUpdate"))
            .and(header("authorization", "Bearer test-token"))
            .and(body_json(json!({
                "requests": [
                    {
                        "repeatCell": {
                            "range": {
                                "sheetId": 88,
                                "startRowIndex": 93,
                                "endRowIndex": 94,
                                "startColumnIndex": 5,
                                "endColumnIndex": 6
                            },
                            "cell": { "note": "Check formula" },
                            "fields": "note"
                        }
                    }
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "spreadsheetId": "sp_note",
                "replies": [{}]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let out = create_sheets_cell_note(
            &ctx,
            json!({
                "spreadsheetId": "sp_note",
                "range": "'Review'!F94",
                "content": "Check formula"
            }),
        )
        .await
        .expect("create_sheets_cell_note succeeds");
        assert_eq!(
            out,
            "Cell note added successfully to range \"'Review'!F94\"."
        );

        // Validation
        assert!(matches!(
            create_sheets_cell_note(
                &ctx,
                json!({ "spreadsheetId": "sp_note", "range": "bad!", "content": "note" })
            )
            .await
            .unwrap_err(),
            Error::User(_)
        ));
        assert!(matches!(
            create_sheets_cell_note(
                &ctx,
                json!({ "spreadsheetId": "sp_note", "range": "A1", "content": "" })
            )
            .await
            .unwrap_err(),
            Error::User(_)
        ));
        assert!(matches!(
            create_sheets_cell_note(
                &ctx,
                json!({ "spreadsheetId": "..", "range": "A1", "content": "note" })
            )
            .await
            .unwrap_err(),
            Error::User(_)
        ));

        // 404 error mapping
        Mock::given(method("GET"))
            .and(path("/sheets/v4/spreadsheets/sp_missing"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "error": { "code": 404, "message": "Not Found" }
            })))
            .mount(&server)
            .await;
        let err = create_sheets_cell_note(
            &ctx,
            json!({ "spreadsheetId": "sp_missing", "range": "A1", "content": "note" }),
        )
        .await
        .expect_err("404 maps to UserError");
        assert_eq!(
            err.to_string(),
            "Spreadsheet not found (ID: sp_missing). Check the ID."
        );
    }

    #[tokio::test]
    async fn list_sheets_comments_pagination_filters_and_key_order() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/sp_list/comments"))
            .and(query_param("fields", COMMENT_LIST_FIELDS))
            .and(query_param("pageSize", "100"))
            .and(query_param_is_missing("pageToken"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "comments": [
                    {
                        "id": "c1",
                        "content": "Anchored comment",
                        "anchor": "{\"a\":[{\"sht\":{\"sid\":0,\"rng\":{\"r\":4,\"c\":1}}}]}",
                        "quotedFileContent": { "value": "100" },
                        "author": { "displayName": "Reviewer A" },
                        "createdTime": "2026-04-01T10:00:00Z",
                        "modifiedTime": "2026-04-01T10:00:00Z",
                        "resolved": false,
                        "replies": [{ "id": "r1", "content": "Ack" }]
                    },
                    {
                        "id": "c2",
                        "content": "Resolved comment",
                        "resolved": true,
                        "createdTime": "2026-04-01T10:01:00Z",
                        "modifiedTime": "2026-04-01T10:01:00Z"
                    }
                ],
                "nextPageToken": "page_2"
            })))
            .expect(2)
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/drive/v3/files/sp_list/comments"))
            .and(query_param("pageToken", "page_2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "comments": [
                    {
                        "id": "c3",
                        "content": "Deep link\n\n→ Data!C10: https://docs.google.com/spreadsheets/d/sp_list/edit#gid=2&range=C10",
                        "createdTime": "2026-04-01T10:02:00Z",
                        "modifiedTime": "2026-04-01T10:02:00Z",
                        "resolved": false
                    }
                ]
            })))
            .expect(2)
            .mount(&server)
            .await;

        // First call: no filters -> must NOT call Sheets API
        let ctx = mock_ctx(&server);
        let raw = list_sheets_comments(&ctx, json!({ "spreadsheetId": "sp_list" }))
            .await
            .expect("list_sheets_comments without filter succeeds");
        let parsed: Value = serde_json::from_str(&raw).expect("valid JSON");
        assert_eq!(parsed["total"], 2);
        assert_eq!(parsed["comments"][0]["id"], "c1");
        assert_eq!(parsed["comments"][0]["cell"], "B5");
        assert_eq!(parsed["comments"][0]["sheetName"], Value::Null);
        assert_eq!(parsed["comments"][0]["replyCount"], 1);
        assert_eq!(parsed["comments"][1]["id"], "c3");
        assert_eq!(parsed["comments"][1]["cell"], "C10");
        assert_eq!(parsed["comments"][1]["author"], Value::Null);

        let keys: Vec<&str> = parsed["comments"][0]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            vec![
                "id",
                "author",
                "content",
                "cell",
                "sheetName",
                "quotedText",
                "resolved",
                "createdTime",
                "modifiedTime",
                "replyCount"
            ]
        );

        // Second call: filter by sheetName + row -> calls Sheets metadata
        Mock::given(method("GET"))
            .and(path("/sheets/v4/spreadsheets/sp_list"))
            .and(query_param("fields", "sheets.properties"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "sheets": [
                    { "properties": { "sheetId": 0, "title": "Summary" } },
                    { "properties": { "sheetId": 2, "title": "Data" } }
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let filtered_raw = list_sheets_comments(
            &ctx,
            json!({
                "spreadsheetId": "sp_list",
                "sheetName": "Data",
                "range": "C:C",
                "includeResolved": true
            }),
        )
        .await
        .expect("filtered list_sheets_comments succeeds");
        let filtered: Value = serde_json::from_str(&filtered_raw).expect("valid JSON");
        assert_eq!(filtered["total"], 1);
        assert_eq!(filtered["comments"][0]["id"], "c3");
        assert_eq!(filtered["comments"][0]["sheetName"], "Data");

        // Validation & error mapping
        assert!(matches!(
            list_sheets_comments(&ctx, json!({ "spreadsheetId": "sp_list", "row": 0 }))
                .await
                .unwrap_err(),
            Error::User(_)
        ));
        assert!(matches!(
            list_sheets_comments(&ctx, json!({ "spreadsheetId": "sp_list", "extra": true }))
                .await
                .unwrap_err(),
            Error::User(_)
        ));
    }

    #[tokio::test]
    async fn list_sheets_comments_row_outside_u32_range_matches_nothing() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/sp_row/comments"))
            .and(query_param("fields", COMMENT_LIST_FIELDS))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "comments": [{
                    "id": "c1",
                    "content": "Anchored comment",
                    "anchor": "{\"a\":[{\"sht\":{\"sid\":0,\"rng\":{\"r\":4,\"c\":1}}}]}",
                    "createdTime": "2026-04-01T10:00:00Z",
                    "modifiedTime": "2026-04-01T10:00:00Z",
                    "resolved": false
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/sheets/v4/spreadsheets/sp_row"))
            .and(query_param("fields", "sheets.properties"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "sheets": [{ "properties": { "sheetId": 0, "title": "Summary" } }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let raw = list_sheets_comments(
            &ctx,
            json!({ "spreadsheetId": "sp_row", "row": 5_000_000_000i64 }),
        )
        .await
        .expect("list_sheets_comments succeeds");
        let parsed: Value = serde_json::from_str(&raw).expect("valid JSON");
        assert_eq!(parsed["total"], 0);
        assert_eq!(parsed["comments"], json!([]));
    }

    #[tokio::test]
    async fn get_sheets_comment_happy_path_and_errors() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/sp_1/comments/cmt_1"))
            .and(query_param("fields", COMMENT_FIELDS))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "cmt_1",
                "content": "Check\n\n→ Sheet1!D8: https://docs.google.com/spreadsheets/d/sp_1/edit#gid=0&range=D8",
                "quotedFileContent": { "value": "99" },
                "author": { "displayName": "User One" },
                "createdTime": "2026-04-01T10:00:00Z",
                "modifiedTime": "2026-04-01T10:05:00Z",
                "resolved": false,
                "replies": [
                    {
                        "id": "rep_1",
                        "author": { "displayName": "User Two" },
                        "content": "Fixed",
                        "createdTime": "2026-04-01T10:05:00Z"
                    }
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let raw = get_sheets_comment(
            &ctx,
            json!({ "spreadsheetId": "sp_1", "commentId": "cmt_1" }),
        )
        .await
        .expect("get_sheets_comment succeeds");
        let parsed: Value = serde_json::from_str(&raw).expect("valid JSON");
        assert_eq!(parsed["id"], "cmt_1");
        assert_eq!(parsed["cell"], "D8");
        assert_eq!(parsed["quotedText"], "99");
        assert_eq!(parsed["replies"][0]["id"], "rep_1");
        assert_eq!(parsed["replies"][0]["author"], "User Two");

        let keys: Vec<&str> = parsed
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            vec![
                "id",
                "author",
                "content",
                "cell",
                "quotedText",
                "resolved",
                "createdTime",
                "modifiedTime",
                "replies"
            ]
        );

        assert!(matches!(
            get_sheets_comment(&ctx, json!({ "spreadsheetId": "sp_1", "commentId": ".." }))
                .await
                .unwrap_err(),
            Error::User(_)
        ));

        Mock::given(method("GET"))
            .and(path("/drive/v3/files/sp_1/comments/missing"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "error": { "code": 404, "message": "Comment not found" }
            })))
            .mount(&server)
            .await;
        let err = get_sheets_comment(
            &ctx,
            json!({ "spreadsheetId": "sp_1", "commentId": "missing" }),
        )
        .await
        .expect_err("404 maps to UserError");
        assert_eq!(err.to_string(), "Failed to get comment: Comment not found");
    }

    #[tokio::test]
    async fn reply_to_sheets_comment_happy_path_and_errors() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/drive/v3/files/sp_1/comments/cmt_1/replies"))
            .and(query_param("fields", "id,content,author,createdTime"))
            .and(body_json(json!({ "content": "Thanks, updated" })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "rep_9",
                "content": "Thanks, updated"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let out = reply_to_sheets_comment(
            &ctx,
            json!({
                "spreadsheetId": "sp_1",
                "commentId": "cmt_1",
                "content": "Thanks, updated"
            }),
        )
        .await
        .expect("reply_to_sheets_comment succeeds");
        assert_eq!(out, "Reply added successfully. Reply ID: rep_9");

        assert!(matches!(
            reply_to_sheets_comment(
                &ctx,
                json!({ "spreadsheetId": "sp_1", "commentId": "cmt_1", "content": "" })
            )
            .await
            .unwrap_err(),
            Error::User(_)
        ));
    }

    #[tokio::test]
    async fn resolve_sheets_comment_happy_path_fallback_and_partial_write_error() {
        let server = MockServer::start().await;
        // Case 1: resolved persists
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/sp_1/comments/cmt_ok"))
            .and(query_param("fields", "content"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "content": "Original body"
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/drive/v3/files/sp_1/comments/cmt_ok"))
            .and(query_param("fields", "id,resolved"))
            .and(body_json(
                json!({ "content": "Original body", "resolved": true }),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "cmt_ok",
                "resolved": true
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/sp_1/comments/cmt_ok"))
            .and(query_param("fields", "resolved"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "resolved": true
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let out = resolve_sheets_comment(
            &ctx,
            json!({ "spreadsheetId": "sp_1", "commentId": "cmt_ok" }),
        )
        .await
        .expect("resolve_sheets_comment succeeds");
        assert_eq!(out, "Comment cmt_ok has been marked as resolved.");

        // Case 2: resolved false after PATCH
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/sp_1/comments/cmt_lim"))
            .and(query_param("fields", "content"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "content": "Body" })))
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/drive/v3/files/sp_1/comments/cmt_lim"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({ "id": "cmt_lim", "resolved": false })),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/sp_1/comments/cmt_lim"))
            .and(query_param("fields", "resolved"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "resolved": false })))
            .mount(&server)
            .await;

        let out_lim = resolve_sheets_comment(
            &ctx,
            json!({ "spreadsheetId": "sp_1", "commentId": "cmt_lim" }),
        )
        .await
        .expect("resolve fallback succeeds");
        assert_eq!(
            out_lim,
            "Attempted to resolve comment cmt_lim, but the resolved status may not persist in the Sheets UI due to API limitations. The comment can be resolved manually in the Google Sheets interface."
        );

        // Case 3: PATCH succeeds, verify GET fails -> honest partial-write error
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/sp_1/comments/cmt_partial"))
            .and(query_param("fields", "content"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "content": "Body" })))
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/drive/v3/files/sp_1/comments/cmt_partial"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({ "id": "cmt_partial", "resolved": true })),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/sp_1/comments/cmt_partial"))
            .and(query_param("fields", "resolved"))
            .respond_with(ResponseTemplate::new(500).set_body_json(json!({
                "error": { "code": 500, "message": "Backend Error" }
            })))
            .mount(&server)
            .await;

        let err = resolve_sheets_comment(
            &ctx,
            json!({ "spreadsheetId": "sp_1", "commentId": "cmt_partial" }),
        )
        .await
        .expect_err("verify GET failure reports partial write");
        assert!(err
            .to_string()
            .contains("Resolve update for comment cmt_partial was applied, but verifying the resolved status failed"));
    }

    #[tokio::test]
    async fn delete_sheets_comment_happy_path_and_errors() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/drive/v3/files/sp_1/comments/cmt_del"))
            .and(header("authorization", "Bearer test-token"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let out = delete_sheets_comment(
            &ctx,
            json!({ "spreadsheetId": "sp_1", "commentId": "cmt_del" }),
        )
        .await
        .expect("delete_sheets_comment succeeds");
        assert_eq!(out, "Comment cmt_del has been deleted.");

        assert!(matches!(
            delete_sheets_comment(
                &ctx,
                json!({ "spreadsheetId": ".", "commentId": "cmt_del" })
            )
            .await
            .unwrap_err(),
            Error::User(_)
        ));

        Mock::given(method("DELETE"))
            .and(path("/drive/v3/files/sp_1/comments/cmt_missing"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "error": { "code": 404, "message": "Comment not found" }
            })))
            .mount(&server)
            .await;

        let err = delete_sheets_comment(
            &ctx,
            json!({ "spreadsheetId": "sp_1", "commentId": "cmt_missing" }),
        )
        .await
        .expect_err("404 maps to UserError");
        assert_eq!(
            err.to_string(),
            "Failed to delete comment: Comment not found"
        );
    }

    #[tokio::test]
    async fn cell_note_and_list_comments_handle_escaped_quotes_and_bang_in_sheet_name() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/sheets/v4/spreadsheets/sp_special"))
            .and(query_param("includeGridData", "false"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "sheets": [
                    { "properties": { "sheetId": 11, "title": "Q1's Data" } },
                    { "properties": { "sheetId": 22, "title": "Sales!2026" } }
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_special:batchUpdate"))
            .and(body_json(json!({
                "requests": [{
                    "repeatCell": {
                        "range": {
                            "sheetId": 11,
                            "startRowIndex": 0,
                            "endRowIndex": 2,
                            "startColumnIndex": 0,
                            "endColumnIndex": 2
                        },
                        "cell": { "note": "Note text" },
                        "fields": "note"
                    }
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        create_sheets_cell_note(
            &ctx,
            json!({
                "spreadsheetId": "sp_special",
                "range": "'Q1''s Data'!A1:B2",
                "content": "Note text"
            }),
        )
        .await
        .expect("cell note unescapes ''");

        Mock::given(method("GET"))
            .and(path("/drive/v3/files/sp_special/comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "comments": [
                    {
                        "id": "c_a1",
                        "content": "Outside filter",
                        "anchor": "{\"a\":[{\"sht\":{\"sid\":22,\"rng\":{\"r\":0,\"c\":0}}}]}",
                        "resolved": false
                    },
                    {
                        "id": "c_b3",
                        "content": "Inside filter",
                        "anchor": "{\"a\":[{\"sht\":{\"sid\":22,\"rng\":{\"r\":2,\"c\":1}}}]}",
                        "resolved": false
                    }
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/sheets/v4/spreadsheets/sp_special"))
            .and(query_param("fields", "sheets.properties"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "sheets": [{ "properties": { "sheetId": 22, "title": "Sales!2026" } }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let out = list_sheets_comments(
            &ctx,
            json!({
                "spreadsheetId": "sp_special",
                "range": "'Sales!2026'!B3:D5"
            }),
        )
        .await
        .expect("list_sheets_comments splits filter range on last !");
        let parsed: Value = serde_json::from_str(&out).expect("valid json");
        assert_eq!(parsed["total"], 1);
        assert_eq!(parsed["comments"][0]["id"], "c_b3");
    }
}
