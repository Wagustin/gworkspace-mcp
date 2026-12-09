//! Google Drive tools (`searchDriveFiles`, `listDriveFiles`, `listDocuments`, `getDocumentInfo`,
//! `downloadFile`, `createFolder`, `listFolderContents`, `createDocument`, `renameFile`,
//! `setFilePermission`, `searchDocuments`).
//!
//! Differences from original TypeScript:
//! - `downloadFile` validates path safety and `unsafeSegmentBelowRoot` before touching disk,
//!   stages writes to a `.part` file with `O_CREAT|O_EXCL|O_NOFOLLOW`, and captures `textContent`
//!   during streaming.
//! - `searchDocuments` normalizes `modifiedAfter` via `normalize_iso_utc` to RFC 3339 UTC
//!   (matching `searchDriveFiles`, `listDriveFiles`, and `listDocuments`), so date-only inputs
//!   like `"2024-01-01"` are accepted by Google Drive API v3.
//! - `createDocument` reports partial writes honestly if `execute_with_splitting` fails after
//!   at least one `batchUpdate` succeeded.
//! - Optional Drive response fields (`id`, `name`, `mimeType`, `createdTime`, `modifiedTime`,
//!   `webViewLink`) are omitted from the JSON output when the API does not return them, while
//!   fields that are coerced in the original (`size`, `owner`, `lastModifyingUser`, `shared`,
//!   `description`) are always emitted, using `null` when absent.
//! - Error mapping keeps `Error::Auth` unwrapped and formats `Error::Api` with its message only,
//!   without the `Google API error (<status>): ` prefix.

use std::path::{Path, PathBuf};

use reqwest::Method;
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::auth::Ctx;
use crate::docs_batch;
use crate::error::{Error, Result};
use crate::google::Api;
use crate::guards;
use crate::markdown::to_docs;
use crate::util;

const MAX_TEXT_CAPTURE_BYTES: usize = 150_004;
const MAX_TEXT_EXTRACT_UTF16: usize = 50_000;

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

fn resolve_mime_type(input: &str) -> &str {
    match input {
        "document" => "application/vnd.google-apps.document",
        "spreadsheet" => "application/vnd.google-apps.spreadsheet",
        "presentation" => "application/vnd.google-apps.presentation",
        "folder" => "application/vnd.google-apps.folder",
        "form" => "application/vnd.google-apps.form",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        other => other,
    }
}

fn workspace_export_default(mime: &str) -> Option<&'static str> {
    match mime {
        "application/vnd.google-apps.document" => Some("text/markdown"),
        "application/vnd.google-apps.spreadsheet" => Some("text/csv"),
        "application/vnd.google-apps.presentation" => Some("text/plain"),
        "application/vnd.google-apps.drawing" => Some("image/png"),
        "application/vnd.google-apps.script" => Some("application/vnd.google-apps.script+json"),
        _ => None,
    }
}

fn export_mime_to_extension(mime: &str) -> Option<&'static str> {
    match mime {
        "text/markdown" => Some(".md"),
        "text/plain" => Some(".txt"),
        "text/csv" => Some(".csv"),
        "text/tab-separated-values" => Some(".tsv"),
        "application/pdf" => Some(".pdf"),
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => Some(".docx"),
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => Some(".xlsx"),
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => {
            Some(".pptx")
        }
        "image/png" => Some(".png"),
        "image/jpeg" => Some(".jpg"),
        "application/vnd.google-apps.script+json" => Some(".json"),
        _ => None,
    }
}

fn is_text_mime_type(mime: &str) -> bool {
    mime.starts_with("text/")
        || mime == "application/json"
        || mime == "application/vnd.google-apps.script+json"
}

fn is_workspace_mime_type(mime: &str) -> bool {
    mime.starts_with("application/vnd.google-apps.")
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m_adj = if month > 2 { month - 3 } else { month + 9 } as i64;
    let doy = (153 * m_adj + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}

fn parse_two_digits(s: &str) -> Option<u32> {
    if s.len() != 2 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// Normalizes an ISO 8601 date or timestamp into UTC `YYYY-MM-DDTHH:MM:SS.mmmZ`,
/// matching `new Date(input).toISOString()` in JavaScript.
fn normalize_iso_utc(raw: &str) -> Result<String> {
    let s = raw.trim();
    if s.len() < 10 {
        return Err(Error::User(format!("Invalid modifiedAfter date: {raw}")));
    }

    let (date_part, time_part) = match s.find(['T', 't', ' ']) {
        Some(idx) => (&s[..idx], Some(&s[idx + 1..])),
        None => (s, None),
    };

    let mut date_parts = date_part.split('-');
    let year_str = date_parts
        .next()
        .ok_or_else(|| Error::User(format!("Invalid modifiedAfter date: {raw}")))?;
    let month_str = date_parts
        .next()
        .ok_or_else(|| Error::User(format!("Invalid modifiedAfter date: {raw}")))?;
    let day_str = date_parts
        .next()
        .ok_or_else(|| Error::User(format!("Invalid modifiedAfter date: {raw}")))?;
    if date_parts.next().is_some()
        || year_str.len() != 4
        || !year_str.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(Error::User(format!("Invalid modifiedAfter date: {raw}")));
    }

    let year: i64 = year_str
        .parse()
        .map_err(|_| Error::User(format!("Invalid modifiedAfter date: {raw}")))?;
    let month = parse_two_digits(month_str)
        .ok_or_else(|| Error::User(format!("Invalid modifiedAfter date: {raw}")))?;
    let day = parse_two_digits(day_str)
        .ok_or_else(|| Error::User(format!("Invalid modifiedAfter date: {raw}")))?;

    if !(1..=12).contains(&month) || day == 0 || day > days_in_month(year, month) {
        return Err(Error::User(format!("Invalid modifiedAfter date: {raw}")));
    }

    let (hour, min, sec, millis, offset_secs) = match time_part {
        None => (0u32, 0u32, 0u32, 0u32, 0i64),
        Some(tp) => {
            let (clock_and_frac, offset_secs) = if let Some(stripped) = tp.strip_suffix(['Z', 'z'])
            {
                (stripped, 0i64)
            } else if let Some(pos) = tp.rfind(['+', '-']) {
                let tz = &tp[pos..];
                let sign = if tz.starts_with('-') { -1i64 } else { 1i64 };
                let tz_digits = &tz[1..];
                let (oh, om) = if let Some((h, m)) = tz_digits.split_once(':') {
                    (parse_two_digits(h), parse_two_digits(m))
                } else if tz_digits.is_ascii() && tz_digits.len() == 4 {
                    (
                        parse_two_digits(&tz_digits[..2]),
                        parse_two_digits(&tz_digits[2..]),
                    )
                } else {
                    (None, None)
                };
                let (Some(oh), Some(om)) = (oh, om) else {
                    return Err(Error::User(format!("Invalid modifiedAfter date: {raw}")));
                };
                if oh > 23 || om > 59 {
                    return Err(Error::User(format!("Invalid modifiedAfter date: {raw}")));
                }
                (
                    &tp[..pos],
                    sign * (i64::from(oh) * 3600 + i64::from(om) * 60),
                )
            } else {
                (tp, 0i64)
            };

            let (hms, frac_ms) = match clock_and_frac.split_once('.') {
                Some((left, right)) => {
                    if right.is_empty() || !right.bytes().all(|b| b.is_ascii_digit()) {
                        return Err(Error::User(format!("Invalid modifiedAfter date: {raw}")));
                    }
                    let padded = format!("{right}000");
                    let ms: u32 = padded[..3]
                        .parse()
                        .map_err(|_| Error::User(format!("Invalid modifiedAfter date: {raw}")))?;
                    (left, ms)
                }
                None => (clock_and_frac, 0u32),
            };

            let mut hms_parts = hms.split(':');
            let h = hms_parts.next().and_then(parse_two_digits);
            let m = hms_parts.next().and_then(parse_two_digits);
            let sec_opt = hms_parts.next().map(parse_two_digits);
            if hms_parts.next().is_some() {
                return Err(Error::User(format!("Invalid modifiedAfter date: {raw}")));
            }
            let (Some(hour), Some(min)) = (h, m) else {
                return Err(Error::User(format!("Invalid modifiedAfter date: {raw}")));
            };
            let sec = match sec_opt {
                Some(Some(v)) => v,
                Some(None) => {
                    return Err(Error::User(format!("Invalid modifiedAfter date: {raw}")));
                }
                None => 0,
            };
            if hour > 23 || min > 59 || sec > 59 {
                return Err(Error::User(format!("Invalid modifiedAfter date: {raw}")));
            }
            (hour, min, sec, frac_ms, offset_secs)
        }
    };

    let days = days_from_civil(year, month, day);
    let local_secs = days * 86_400 + i64::from(hour) * 3600 + i64::from(min) * 60 + i64::from(sec);
    let utc_secs = local_secs - offset_secs;
    let total_millis = utc_secs * 1000 + i64::from(millis);

    let norm_secs = total_millis.div_euclid(1000);
    let norm_ms = total_millis.rem_euclid(1000) as u32;
    let norm_days = norm_secs.div_euclid(86_400);
    let rem = norm_secs.rem_euclid(86_400) as u32;
    let norm_h = rem / 3600;
    let norm_m = (rem % 3600) / 60;
    let norm_s = rem % 60;
    let (ny, nm, nd) = civil_from_days(norm_days);

    Ok(format!(
        "{ny:04}-{nm:02}-{nd:02}T{norm_h:02}:{norm_m:02}:{norm_s:02}.{norm_ms:03}Z"
    ))
}

fn parse_drive_size(v: Option<&Value>) -> Value {
    match v {
        Some(Value::Number(n)) => Value::Number(n.clone()),
        Some(Value::String(s)) => {
            if let Ok(u) = s.parse::<u64>() {
                json!(u)
            } else if let Ok(i) = s.parse::<i64>() {
                json!(i)
            } else if let Ok(f) = s.parse::<f64>() {
                json!(f)
            } else {
                Value::Null
            }
        }
        _ => Value::Null,
    }
}

fn first_owner_display_name(file: &Value) -> Value {
    let name = file
        .get("owners")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|owner| owner.get("displayName"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    match name {
        Some(s) => Value::String(s.to_string()),
        None => Value::Null,
    }
}

fn non_empty_str_or_null(v: Option<&Value>) -> Value {
    match v.and_then(Value::as_str) {
        Some(s) if !s.is_empty() => Value::String(s.to_string()),
        _ => Value::Null,
    }
}

/// Copies `field` from `source` into `map` only when the API response contains it, so absent
/// optional fields are omitted instead of serialized as `null`.
fn insert_if_present(map: &mut Map<String, Value>, key: &str, source: &Value, field: &str) {
    if let Some(value) = source.get(field) {
        map.insert(key.to_string(), value.clone());
    }
}

fn map_drive_file_summary(file: &Value) -> Value {
    let mut summary = Map::new();
    insert_if_present(&mut summary, "id", file, "id");
    insert_if_present(&mut summary, "name", file, "name");
    insert_if_present(&mut summary, "mimeType", file, "mimeType");
    summary.insert("size".to_string(), parse_drive_size(file.get("size")));
    insert_if_present(&mut summary, "modifiedTime", file, "modifiedTime");
    insert_if_present(&mut summary, "createdTime", file, "createdTime");
    summary.insert("owner".to_string(), first_owner_display_name(file));
    insert_if_present(&mut summary, "url", file, "webViewLink");
    Value::Object(summary)
}

fn search_in_clause(search_in: &SearchIn, escaped_query: &str) -> String {
    match search_in {
        SearchIn::Name => format!("name contains '{escaped_query}'"),
        SearchIn::Content => format!("fullText contains '{escaped_query}'"),
        SearchIn::Both => {
            format!("(name contains '{escaped_query}' or fullText contains '{escaped_query}')")
        }
    }
}

fn format_document_summaries(response: &Value) -> String {
    let documents: Vec<Value> = response
        .get("files")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|file| {
                    let mut document = Map::new();
                    insert_if_present(&mut document, "id", file, "id");
                    insert_if_present(&mut document, "name", file, "name");
                    insert_if_present(&mut document, "modifiedTime", file, "modifiedTime");
                    document.insert("owner".to_string(), first_owner_display_name(file));
                    insert_if_present(&mut document, "url", file, "webViewLink");
                    Value::Object(document)
                })
                .collect()
        })
        .unwrap_or_default();

    serde_json::to_string_pretty(&json!({ "documents": documents }))
        .unwrap_or_else(|_| "{\"documents\":[]}".to_string())
}

fn map_drive_list_error(action: &str, err: Error) -> Error {
    match err {
        err @ (Error::User(_) | Error::Auth(_)) => err,
        other => match other.code() {
            Some(403) => Error::User(
                "Permission denied. Make sure you have granted Google Drive access to the application."
                    .to_string(),
            ),
            _ => Error::User(format!(
                "Failed to {action}: {}",
                api_error_message(&other)
            )),
        },
    }
}

// ============================================================================
// searchDriveFiles
// ============================================================================

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum SearchIn {
    Name,
    Content,
    Both,
}

fn default_search_in() -> SearchIn {
    SearchIn::Both
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
enum SearchOrderBy {
    #[serde(rename = "name")]
    Name,
    #[serde(rename = "modifiedTime")]
    ModifiedTime,
    #[serde(rename = "createdTime")]
    CreatedTime,
}

impl SearchOrderBy {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::ModifiedTime => "modifiedTime",
            Self::CreatedTime => "createdTime",
        }
    }
}

fn default_search_order_by() -> SearchOrderBy {
    SearchOrderBy::ModifiedTime
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum SortDirection {
    Asc,
    Desc,
}

fn default_sort_direction() -> SortDirection {
    SortDirection::Desc
}

fn default_max_results_10() -> i64 {
    10
}

fn default_max_results_20() -> i64 {
    20
}

fn default_max_results_50() -> i64 {
    50
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct SearchDriveFilesArgs {
    query: String,
    #[serde(default = "default_search_in")]
    search_in: SearchIn,
    mime_type: Option<String>,
    folder_id: Option<String>,
    #[serde(default = "default_search_order_by")]
    order_by: SearchOrderBy,
    #[serde(default = "default_sort_direction")]
    sort_direction: SortDirection,
    #[serde(default = "default_max_results_10")]
    max_results: i64,
    modified_after: Option<String>,
    page_token: Option<String>,
}

pub async fn search_drive_files(ctx: &Ctx, args: Value) -> Result<String> {
    let args: SearchDriveFilesArgs = parse_args(args)?;
    if args.query.is_empty() {
        return Err(Error::User("query must not be empty.".to_string()));
    }
    if !(1..=100).contains(&args.max_results) {
        return Err(Error::User(
            "maxResults must be between 1 and 100.".to_string(),
        ));
    }

    let mut conditions = vec!["trashed=false".to_string()];
    let escaped_query = util::escape_drive_query(&args.query);
    conditions.push(search_in_clause(&args.search_in, &escaped_query));

    if let Some(mime) = args.mime_type.as_deref().filter(|s| !s.is_empty()) {
        let resolved = resolve_mime_type(mime);
        conditions.push(format!("mimeType='{}'", util::escape_drive_query(resolved)));
    }

    if let Some(folder_id) = args.folder_id.as_deref().filter(|s| !s.is_empty()) {
        conditions.push(format!(
            "'{}' in ancestors",
            util::escape_drive_query(folder_id)
        ));
    }

    if let Some(modified_after) = args.modified_after.as_deref().filter(|s| !s.is_empty()) {
        let cutoff = normalize_iso_utc(modified_after)?;
        conditions.push(format!(
            "modifiedTime > '{}'",
            util::escape_drive_query(&cutoff)
        ));
    }

    let query_string = conditions.join(" and ");
    let order_by_param = match args.sort_direction {
        SortDirection::Desc => format!("{} desc", args.order_by.as_str()),
        SortDirection::Asc => args.order_by.as_str().to_string(),
    };
    let includes_full_text = args.search_in != SearchIn::Name;

    let mut query_params = vec![
        ("q", query_string),
        ("pageSize", args.max_results.to_string()),
    ];
    if !includes_full_text {
        query_params.push(("orderBy", order_by_param));
    }
    if let Some(token) = args.page_token.as_deref().filter(|s| !s.is_empty()) {
        query_params.push(("pageToken", token.to_string()));
    }
    query_params.push((
        "fields",
        "nextPageToken,files(id,name,mimeType,size,modifiedTime,createdTime,webViewLink,owners(displayName,emailAddress),parents)"
            .to_string(),
    ));
    query_params.push(("supportsAllDrives", "true".to_string()));
    query_params.push(("includeItemsFromAllDrives", "true".to_string()));

    let client = ctx.client().await?;
    let response = client
        .get_json(Api::Drive, "files", &query_params)
        .await
        .map_err(|err| map_drive_list_error("search files", err))?;

    let files: Vec<Value> = response
        .get("files")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(map_drive_file_summary).collect())
        .unwrap_or_default();

    let mut result = Map::new();
    let total = files.len();
    result.insert("files".to_string(), Value::Array(files));
    result.insert("total".to_string(), json!(total));
    if let Some(next_token) = response
        .get("nextPageToken")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        result.insert(
            "nextPageToken".to_string(),
            Value::String(next_token.to_string()),
        );
        result.insert("hasMore".to_string(), Value::Bool(true));
    } else {
        result.insert("hasMore".to_string(), Value::Bool(false));
    }

    Ok(serde_json::to_string_pretty(&Value::Object(result))
        .unwrap_or_else(|_| "{\"files\":[],\"total\":0,\"hasMore\":false}".to_string()))
}

// ============================================================================
// listDriveFiles
// ============================================================================

#[derive(Debug, Deserialize, PartialEq, Eq)]
enum ListDriveOrderBy {
    #[serde(rename = "name")]
    Name,
    #[serde(rename = "modifiedTime")]
    ModifiedTime,
    #[serde(rename = "createdTime")]
    CreatedTime,
    #[serde(rename = "quotaBytesUsed")]
    QuotaBytesUsed,
}

impl ListDriveOrderBy {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::ModifiedTime => "modifiedTime",
            Self::CreatedTime => "createdTime",
            Self::QuotaBytesUsed => "quotaBytesUsed",
        }
    }
}

fn default_list_drive_order_by() -> ListDriveOrderBy {
    ListDriveOrderBy::ModifiedTime
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ListDriveFilesArgs {
    #[serde(default = "default_max_results_20")]
    max_results: i64,
    mime_type: Option<String>,
    folder_id: Option<String>,
    #[serde(default = "default_list_drive_order_by")]
    order_by: ListDriveOrderBy,
    #[serde(default = "default_sort_direction")]
    sort_direction: SortDirection,
    owned_by_me: Option<bool>,
    shared_with_me: Option<bool>,
    modified_after: Option<String>,
}

pub async fn list_drive_files(ctx: &Ctx, args: Value) -> Result<String> {
    let args: ListDriveFilesArgs = parse_args(args)?;
    if !(1..=100).contains(&args.max_results) {
        return Err(Error::User(
            "maxResults must be between 1 and 100.".to_string(),
        ));
    }
    if args.owned_by_me == Some(true) && args.shared_with_me == Some(true) {
        return Err(Error::User(
            "ownedByMe and sharedWithMe cannot both be true.".to_string(),
        ));
    }

    let mut conditions = vec!["trashed=false".to_string()];

    if let Some(mime) = args.mime_type.as_deref().filter(|s| !s.is_empty()) {
        let resolved = resolve_mime_type(mime);
        conditions.push(format!("mimeType='{}'", util::escape_drive_query(resolved)));
    }

    if let Some(folder_id) = args.folder_id.as_deref().filter(|s| !s.is_empty()) {
        conditions.push(format!(
            "'{}' in parents",
            util::escape_drive_query(folder_id)
        ));
    }

    if args.owned_by_me == Some(true) {
        conditions.push("'me' in owners".to_string());
    } else if args.shared_with_me == Some(true) {
        conditions.push("sharedWithMe=true".to_string());
    }

    if let Some(modified_after) = args.modified_after.as_deref().filter(|s| !s.is_empty()) {
        let cutoff = normalize_iso_utc(modified_after)?;
        conditions.push(format!(
            "modifiedTime > '{}'",
            util::escape_drive_query(&cutoff)
        ));
    }

    let query_string = conditions.join(" and ");
    let order_by_param = match args.sort_direction {
        SortDirection::Desc => format!("{} desc", args.order_by.as_str()),
        SortDirection::Asc => args.order_by.as_str().to_string(),
    };

    let query_params = vec![
        ("q", query_string),
        ("pageSize", args.max_results.to_string()),
        ("orderBy", order_by_param),
        (
            "fields",
            "files(id,name,mimeType,size,modifiedTime,createdTime,webViewLink,owners(displayName,emailAddress))"
                .to_string(),
        ),
        ("supportsAllDrives", "true".to_string()),
        ("includeItemsFromAllDrives", "true".to_string()),
    ];

    let client = ctx.client().await?;
    let response = client
        .get_json(Api::Drive, "files", &query_params)
        .await
        .map_err(|err| map_drive_list_error("list files", err))?;

    let files: Vec<Value> = response
        .get("files")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(map_drive_file_summary).collect())
        .unwrap_or_default();

    let result = json!({
        "files": files,
        "total": files.len(),
    });
    Ok(serde_json::to_string_pretty(&result)
        .unwrap_or_else(|_| "{\"files\":[],\"total\":0}".to_string()))
}

// ============================================================================
// listDocuments
// ============================================================================

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ListDocumentsArgs {
    #[serde(default = "default_max_results_20")]
    max_results: i64,
    query: Option<String>,
    #[serde(default = "default_search_order_by")]
    order_by: SearchOrderBy,
    modified_after: Option<String>,
}

pub async fn list_documents(ctx: &Ctx, args: Value) -> Result<String> {
    let args: ListDocumentsArgs = parse_args(args)?;
    if !(1..=100).contains(&args.max_results) {
        return Err(Error::User(
            "maxResults must be between 1 and 100.".to_string(),
        ));
    }

    let mut query_string =
        "mimeType='application/vnd.google-apps.document' and trashed=false".to_string();

    let query_filter = args.query.as_deref().filter(|s| !s.is_empty());
    if let Some(q) = query_filter {
        let escaped = util::escape_drive_query(q);
        query_string.push_str(&format!(
            " and (name contains '{escaped}' or fullText contains '{escaped}')"
        ));
    }

    if let Some(modified_after) = args.modified_after.as_deref().filter(|s| !s.is_empty()) {
        let cutoff = normalize_iso_utc(modified_after)?;
        query_string.push_str(&format!(
            " and modifiedTime > '{}'",
            util::escape_drive_query(&cutoff)
        ));
    }

    let mut query_params = vec![
        ("q", query_string),
        ("pageSize", args.max_results.to_string()),
    ];
    if query_filter.is_none() {
        query_params.push(("orderBy", args.order_by.as_str().to_string()));
    }
    query_params.push((
        "fields",
        "files(id,name,modifiedTime,createdTime,size,webViewLink,owners(displayName,emailAddress))"
            .to_string(),
    ));
    query_params.push(("supportsAllDrives", "true".to_string()));
    query_params.push(("includeItemsFromAllDrives", "true".to_string()));

    let client = ctx.client().await?;
    let response = client
        .get_json(Api::Drive, "files", &query_params)
        .await
        .map_err(|err| map_drive_list_error("list documents", err))?;

    Ok(format_document_summaries(&response))
}

// ============================================================================
// searchDocuments
// ============================================================================

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct SearchDocumentsArgs {
    query: String,
    #[serde(default = "default_search_in")]
    search_in: SearchIn,
    #[serde(default = "default_max_results_10")]
    max_results: i64,
    modified_after: Option<String>,
}

pub async fn search_documents(ctx: &Ctx, args: Value) -> Result<String> {
    let args: SearchDocumentsArgs = parse_args(args)?;
    if args.query.is_empty() {
        return Err(Error::User("query must not be empty.".to_string()));
    }
    if !(1..=50).contains(&args.max_results) {
        return Err(Error::User(
            "maxResults must be between 1 and 50.".to_string(),
        ));
    }

    let escaped_query = util::escape_drive_query(&args.query);
    let mut query_string = format!(
        "mimeType='application/vnd.google-apps.document' and trashed=false and {}",
        search_in_clause(&args.search_in, &escaped_query)
    );

    if let Some(modified_after) = args.modified_after.as_deref().filter(|s| !s.is_empty()) {
        let cutoff = normalize_iso_utc(modified_after)?;
        query_string.push_str(&format!(
            " and modifiedTime > '{}'",
            util::escape_drive_query(&cutoff)
        ));
    }

    let mut query_params = vec![
        ("q", query_string),
        ("pageSize", args.max_results.to_string()),
    ];
    if args.search_in == SearchIn::Name {
        query_params.push(("orderBy", "modifiedTime desc".to_string()));
    }
    query_params.push((
        "fields",
        "files(id,name,modifiedTime,createdTime,webViewLink,owners(displayName),parents)"
            .to_string(),
    ));
    query_params.push(("supportsAllDrives", "true".to_string()));
    query_params.push(("includeItemsFromAllDrives", "true".to_string()));

    let client = ctx.client().await?;
    let response = client
        .get_json(Api::Drive, "files", &query_params)
        .await
        .map_err(|err| map_drive_list_error("search documents", err))?;

    Ok(format_document_summaries(&response))
}

// ============================================================================
// getDocumentInfo
// ============================================================================

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct GetDocumentInfoArgs {
    document_id: String,
}

pub async fn get_document_info(ctx: &Ctx, args: Value) -> Result<String> {
    let args: GetDocumentInfoArgs = parse_args(args)?;
    util::validate_resource_id("documentId", &args.document_id)?;

    let path = format!("files/{}", util::seg(&args.document_id));
    let query_params = vec![
        (
            "fields",
            "id,name,description,mimeType,size,createdTime,modifiedTime,webViewLink,owners(displayName,emailAddress),lastModifyingUser(displayName,emailAddress),shared,parents,version"
                .to_string(),
        ),
        ("supportsAllDrives", "true".to_string()),
    ];

    let client = ctx.client().await?;
    let file = client
        .get_json(Api::Drive, &path, &query_params)
        .await
        .map_err(|err| match err {
            err @ (Error::User(_) | Error::Auth(_)) => err,
            other => match other.code() {
                Some(404) => Error::User(format!("Document not found (ID: {}).", args.document_id)),
                Some(403) => Error::User(
                    "Permission denied. Make sure you have access to this document.".to_string(),
                ),
                _ => Error::User(format!(
                    "Failed to get document info: {}",
                    api_error_message(&other)
                )),
            },
        })?;

    if !file.is_object() {
        return Err(Error::User(format!(
            "Document with ID {} not found.",
            args.document_id
        )));
    }

    let last_modifying_user = file
        .get("lastModifyingUser")
        .and_then(|u| u.get("displayName"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map_or(Value::Null, |s| Value::String(s.to_string()));

    let mut info = Map::new();
    insert_if_present(&mut info, "id", &file, "id");
    insert_if_present(&mut info, "name", &file, "name");
    insert_if_present(&mut info, "mimeType", &file, "mimeType");
    insert_if_present(&mut info, "createdTime", &file, "createdTime");
    insert_if_present(&mut info, "modifiedTime", &file, "modifiedTime");
    info.insert("owner".to_string(), first_owner_display_name(&file));
    info.insert("lastModifyingUser".to_string(), last_modifying_user);
    info.insert(
        "shared".to_string(),
        json!(file.get("shared").and_then(Value::as_bool).unwrap_or(false)),
    );
    insert_if_present(&mut info, "url", &file, "webViewLink");
    info.insert(
        "description".to_string(),
        non_empty_str_or_null(file.get("description")),
    );

    Ok(serde_json::to_string_pretty(&Value::Object(info)).unwrap_or_else(|_| "{}".to_string()))
}

// ============================================================================
// downloadFile
// ============================================================================

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum ReturnAs {
    Url,
    Content,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct DownloadFileArgs {
    file_id: String,
    save_path: Option<String>,
    export_mime_type: Option<String>,
    #[serde(default = "default_true")]
    extract_text: bool,
    #[serde(default)]
    #[allow(dead_code)]
    return_as: Option<ReturnAs>,
}

fn map_download_error(file_id: &str, err: Error) -> Error {
    match err {
        err @ (Error::User(_) | Error::Auth(_)) => err,
        other => match other.code() {
            Some(404) => Error::User(format!(
                "File not found (ID: {file_id}). Check the file ID."
            )),
            Some(403) => Error::User(format!(
                "Permission denied for file {file_id}. Ensure the authenticated user has access."
            )),
            _ => Error::User(format!(
                "Failed to download file: {}",
                api_error_message(&other)
            )),
        },
    }
}

fn resolve_save_path(raw: &str, cwd: &Path) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    }
}

fn sanitize_basename(raw_name: &str) -> String {
    let name = Path::new(raw_name)
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("download");
    name.to_string()
}

pub async fn download_file(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: DownloadFileArgs = parse_args(args)?;
    download_file_inner(ctx, parsed, None).await
}

async fn download_file_inner(
    ctx: &Ctx,
    args: DownloadFileArgs,
    roots_override: Option<&[PathBuf]>,
) -> Result<String> {
    util::validate_resource_id("fileId", &args.file_id)?;

    let roots_override_owned = roots_override.map(|r| r.to_vec());
    let save_path_raw = args.save_path.clone();
    let (roots, cwd, explicit_save_path) = tokio::task::spawn_blocking(move || -> Result<_> {
        let roots = match roots_override_owned {
            Some(r) => r,
            None => guards::parse_download_roots()?,
        };
        let cwd = std::env::current_dir()?;
        let explicit = save_path_raw
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|s| resolve_save_path(s, &cwd));

        // Validate caller-supplied savePath before making network calls or touching disk.
        if let Some(ref save_path) = explicit {
            guards::validate_download_path(save_path, &roots)?;
        }
        Ok((roots, cwd, explicit))
    })
    .await
    .map_err(|e| {
        Error::Io(std::io::Error::other(format!(
            "Download path task failed: {e}"
        )))
    })??;

    let client = ctx.client().await?;
    let seg_id = util::seg(&args.file_id);

    // 1. Fetch file metadata
    let meta_path = format!("files/{seg_id}");
    let meta_query = vec![
        ("fields", "name,mimeType,size".to_string()),
        ("supportsAllDrives", "true".to_string()),
    ];
    let metadata = client
        .get_json(Api::Drive, &meta_path, &meta_query)
        .await
        .map_err(|err| map_download_error(&args.file_id, err))?;

    let raw_name = metadata
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("download");
    let file_name = sanitize_basename(raw_name);

    let original_mime_type = metadata
        .get("mimeType")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("application/octet-stream");
    let is_workspace = is_workspace_mime_type(original_mime_type);

    // 2. Resolve export MIME type for Google Workspace files
    let export_mime: Option<&str> = if is_workspace {
        let chosen = args
            .export_mime_type
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| workspace_export_default(original_mime_type));
        match chosen {
            Some(m) => Some(m),
            None => {
                let short_type = original_mime_type
                    .strip_prefix("application/vnd.google-apps.")
                    .unwrap_or(original_mime_type);
                return Err(Error::User(format!(
                    "Unsupported Google Workspace type \"{short_type}\". Provide an exportMimeType parameter to specify the desired export format."
                )));
            }
        }
    } else {
        None
    };

    // 3. Determine final savePath (if omitted, derive from file_name + export extension)
    let target_save_path = match explicit_save_path {
        Some(p) => p,
        None => {
            let target_file_name = if let Some(em) = export_mime {
                let stem = Path::new(&file_name)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or(&file_name);
                let ext = export_mime_to_extension(em).unwrap_or("");
                format!("{stem}{ext}")
            } else {
                file_name.clone()
            };
            cwd.join(target_file_name)
        }
    };

    // 4. Validate and stage atomic .part file (validates again before mkdir/open)
    let mut staged = tokio::task::spawn_blocking(move || {
        guards::StagedDownload::prepare(&target_save_path, &roots)
    })
    .await
    .map_err(|e| Error::Io(std::io::Error::other(format!("Stage task failed: {e}"))))??;

    let output_mime = export_mime.unwrap_or(original_mime_type);
    let want_text = args.extract_text && is_text_mime_type(output_mime);
    let mut text_buf: Vec<u8> = Vec::new();
    let mut on_chunk = |chunk: &[u8]| {
        if want_text && text_buf.len() < MAX_TEXT_CAPTURE_BYTES {
            let remaining = MAX_TEXT_CAPTURE_BYTES - text_buf.len();
            let take = remaining.min(chunk.len());
            text_buf.extend_from_slice(&chunk[..take]);
        }
    };

    // 5. Stream download to .part file while capturing up to 150_004 bytes for textContent
    let size_bytes = if let Some(em) = export_mime {
        let export_path = format!("files/{seg_id}/export");
        let export_query = vec![("mimeType", em.to_string())];
        client
            .download(
                Api::Drive,
                &export_path,
                &export_query,
                staged.file_mut(),
                &mut on_chunk,
            )
            .await
            .map_err(|err| map_download_error(&args.file_id, err))?
    } else {
        let media_path = format!("files/{seg_id}");
        let media_query = vec![
            ("alt", "media".to_string()),
            ("supportsAllDrives", "true".to_string()),
        ];
        client
            .download(
                Api::Drive,
                &media_path,
                &media_query,
                staged.file_mut(),
                &mut on_chunk,
            )
            .await
            .map_err(|err| map_download_error(&args.file_id, err))?
    };

    // 6. Atomically rename .part -> final destination
    let saved_to = tokio::task::spawn_blocking(move || staged.commit())
        .await
        .map_err(|e| Error::Io(std::io::Error::other(format!("Commit task failed: {e}"))))??;

    let mut result = Map::new();
    result.insert(
        "savedTo".to_string(),
        Value::String(saved_to.to_string_lossy().into_owned()),
    );
    result.insert("fileName".to_string(), Value::String(file_name));
    result.insert(
        "originalMimeType".to_string(),
        Value::String(original_mime_type.to_string()),
    );
    result.insert("sizeBytes".to_string(), json!(size_bytes));
    if let Some(em) = export_mime {
        result.insert("exportedAs".to_string(), Value::String(em.to_string()));
    }
    if want_text {
        let lossy = String::from_utf8_lossy(&text_buf);
        let truncated = util::truncate_utf16(&lossy, MAX_TEXT_EXTRACT_UTF16);
        result.insert(
            "textContent".to_string(),
            Value::String(truncated.to_string()),
        );
    }

    Ok(serde_json::to_string_pretty(&Value::Object(result)).unwrap_or_else(|_| "{}".to_string()))
}

// ============================================================================
// createFolder
// ============================================================================

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct CreateFolderArgs {
    name: String,
    parent_folder_id: Option<String>,
}

pub async fn create_folder(ctx: &Ctx, args: Value) -> Result<String> {
    let args: CreateFolderArgs = parse_args(args)?;
    if args.name.is_empty() {
        return Err(Error::User("name must not be empty.".to_string()));
    }

    let mut body = Map::new();
    body.insert("name".to_string(), Value::String(args.name));
    body.insert(
        "mimeType".to_string(),
        Value::String("application/vnd.google-apps.folder".to_string()),
    );
    if let Some(parent_id) = args.parent_folder_id.as_deref().filter(|s| !s.is_empty()) {
        body.insert(
            "parents".to_string(),
            Value::Array(vec![Value::String(parent_id.to_string())]),
        );
    }

    let query_params = vec![
        ("fields", "id,name,parents,webViewLink".to_string()),
        ("supportsAllDrives", "true".to_string()),
    ];

    let client = ctx.client().await?;
    let folder = client
        .send_json(
            Method::POST,
            Api::Drive,
            "files",
            &query_params,
            Some(&Value::Object(body)),
        )
        .await
        .map_err(|err| match err {
            err @ (Error::User(_) | Error::Auth(_)) => err,
            other => match other.code() {
                Some(404) => {
                    Error::User("Parent folder not found. Check the parent folder ID.".to_string())
                }
                Some(403) => Error::User(
                    "Permission denied. Make sure you have write access to the parent folder."
                        .to_string(),
                ),
                _ => Error::User(format!(
                    "Failed to create folder: {}",
                    api_error_message(&other)
                )),
            },
        })?;

    let mut result = Map::new();
    insert_if_present(&mut result, "id", &folder, "id");
    insert_if_present(&mut result, "name", &folder, "name");
    insert_if_present(&mut result, "url", &folder, "webViewLink");
    Ok(serde_json::to_string_pretty(&Value::Object(result)).unwrap_or_else(|_| "{}".to_string()))
}

// ============================================================================
// listFolderContents
// ============================================================================

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ListFolderContentsArgs {
    folder_id: String,
    #[serde(default = "default_true")]
    include_subfolders: bool,
    #[serde(default = "default_true")]
    include_files: bool,
    #[serde(default = "default_max_results_50")]
    max_results: i64,
}

pub async fn list_folder_contents(ctx: &Ctx, args: Value) -> Result<String> {
    let args: ListFolderContentsArgs = parse_args(args)?;
    util::validate_resource_id("folderId", &args.folder_id)?;
    if !(1..=100).contains(&args.max_results) {
        return Err(Error::User(
            "maxResults must be between 1 and 100.".to_string(),
        ));
    }
    if !args.include_subfolders && !args.include_files {
        return Err(Error::User(
            "At least one of includeSubfolders or includeFiles must be true.".to_string(),
        ));
    }

    let mut query_string = format!(
        "'{}' in parents and trashed=false",
        util::escape_drive_query(&args.folder_id)
    );
    if !args.include_subfolders {
        query_string.push_str(" and mimeType!='application/vnd.google-apps.folder'");
    } else if !args.include_files {
        query_string.push_str(" and mimeType='application/vnd.google-apps.folder'");
    }

    let query_params = vec![
        ("q", query_string),
        ("pageSize", args.max_results.to_string()),
        ("orderBy", "folder,name".to_string()),
        (
            "fields",
            "files(id,name,mimeType,size,modifiedTime,webViewLink,owners(displayName))".to_string(),
        ),
        ("supportsAllDrives", "true".to_string()),
        ("includeItemsFromAllDrives", "true".to_string()),
    ];

    let client = ctx.client().await?;
    let response = client
        .get_json(Api::Drive, "files", &query_params)
        .await
        .map_err(|err| match err {
            err @ (Error::User(_) | Error::Auth(_)) => err,
            other => match other.code() {
                Some(404) => Error::User("Folder not found. Check the folder ID.".to_string()),
                Some(403) => Error::User(
                    "Permission denied. Make sure you have access to this folder.".to_string(),
                ),
                _ => Error::User(format!(
                    "Failed to list folder contents: {}",
                    api_error_message(&other)
                )),
            },
        })?;

    let items = response
        .get("files")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();

    let mut folders = Vec::new();
    let mut files = Vec::new();
    for item in items {
        let mime = item.get("mimeType").and_then(Value::as_str);
        if mime == Some("application/vnd.google-apps.folder") {
            let mut folder = Map::new();
            insert_if_present(&mut folder, "id", item, "id");
            insert_if_present(&mut folder, "name", item, "name");
            insert_if_present(&mut folder, "modifiedTime", item, "modifiedTime");
            folders.push(Value::Object(folder));
        } else {
            let mut file = Map::new();
            insert_if_present(&mut file, "id", item, "id");
            insert_if_present(&mut file, "name", item, "name");
            insert_if_present(&mut file, "mimeType", item, "mimeType");
            insert_if_present(&mut file, "modifiedTime", item, "modifiedTime");
            files.push(Value::Object(file));
        }
    }

    let result = json!({
        "folders": folders,
        "files": files,
    });
    Ok(serde_json::to_string_pretty(&result)
        .unwrap_or_else(|_| "{\"folders\":[],\"files\":[]}".to_string()))
}

// ============================================================================
// createDocument
// ============================================================================

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum ContentFormat {
    Markdown,
    Raw,
}

fn default_content_format() -> ContentFormat {
    ContentFormat::Markdown
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct CreateDocumentArgs {
    title: String,
    parent_folder_id: Option<String>,
    initial_content: Option<String>,
    #[serde(default = "default_content_format")]
    content_format: ContentFormat,
}

pub async fn create_document(ctx: &Ctx, args: Value) -> Result<String> {
    let args: CreateDocumentArgs = parse_args(args)?;
    if args.title.is_empty() {
        return Err(Error::User("title must not be empty.".to_string()));
    }

    let initial_content_opt = args.initial_content.as_deref().filter(|s| !s.is_empty());
    let prepared_markdown_requests = match (initial_content_opt, args.content_format) {
        (Some(content), ContentFormat::Markdown) => {
            Some(to_docs::markdown_to_requests(content, 1, None, true)?)
        }
        _ => None,
    };

    let mut body = Map::new();
    body.insert("name".to_string(), Value::String(args.title.clone()));
    body.insert(
        "mimeType".to_string(),
        Value::String("application/vnd.google-apps.document".to_string()),
    );
    if let Some(parent_id) = args.parent_folder_id.as_deref().filter(|s| !s.is_empty()) {
        body.insert(
            "parents".to_string(),
            Value::Array(vec![Value::String(parent_id.to_string())]),
        );
    }

    let query_params = vec![
        ("fields", "id,name,webViewLink".to_string()),
        ("supportsAllDrives", "true".to_string()),
    ];

    let client = ctx.client().await?;
    let document = client
        .send_json(
            Method::POST,
            Api::Drive,
            "files",
            &query_params,
            Some(&Value::Object(body)),
        )
        .await
        .map_err(|err| match err {
            err @ (Error::User(_) | Error::Auth(_)) => err,
            other => match other.code() {
                Some(404) => {
                    Error::User("Parent folder not found. Check the folder ID.".to_string())
                }
                Some(403) => Error::User(
                    "Permission denied. Make sure you have write access to the destination folder."
                        .to_string(),
                ),
                _ => Error::User(format!(
                    "Failed to create document: {}",
                    api_error_message(&other)
                )),
            },
        })?;

    let doc_id = document.get("id").and_then(Value::as_str).unwrap_or("");
    if doc_id.is_empty() {
        return Err(Error::User(
            "Failed to create document: Drive API did not return a document ID.".to_string(),
        ));
    }
    util::validate_resource_id("documentId", doc_id)?;
    let doc_name = document
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or(&args.title);
    let doc_url = document
        .get("webViewLink")
        .and_then(Value::as_str)
        .unwrap_or("");

    let mut content_inserted = false;
    if let Some(initial_content) = initial_content_opt {
        let insert_res: Result<()> = match prepared_markdown_requests {
            None => {
                let batch_path = format!("documents/{}:batchUpdate", util::seg(doc_id));
                let batch_body = json!({
                    "requests": [
                        {
                            "insertText": {
                                "location": { "index": 1 },
                                "text": initial_content,
                            }
                        }
                    ]
                });
                client
                    .send_json(Method::POST, Api::Docs, &batch_path, &[], Some(&batch_body))
                    .await
                    .map(|_| ())
            }
            Some(requests) => {
                if !requests.is_empty() {
                    docs_batch::execute_with_splitting(client, doc_id, requests, false)
                        .await
                        .map(|_| ())
                } else {
                    Ok(())
                }
            }
        };

        if let Err(content_err) = insert_res {
            if content_err.to_string().contains("partially modified") {
                return Err(Error::User(format!(
                    "Document \"{doc_name}\" was created (id: {doc_id}, url: {doc_url}) \
                     but inserting the initial content FAILED partway through, so it is PARTIALLY POPULATED. \
                     Inspect or update this existing document (do not create a new one). \
                     Underlying error: {content_err}"
                )));
            }
            return Err(Error::User(format!(
                "Document \"{doc_name}\" was created (id: {doc_id}, url: {doc_url}) \
                 but inserting the initial content FAILED, so it is currently EMPTY. \
                 Append the content to this existing document (do not create a new one). \
                 Underlying error: {content_err}"
            )));
        }
        content_inserted = true;
    }

    let mut result = Map::new();
    insert_if_present(&mut result, "id", &document, "id");
    insert_if_present(&mut result, "name", &document, "name");
    insert_if_present(&mut result, "url", &document, "webViewLink");
    result.insert("contentInserted".to_string(), json!(content_inserted));
    Ok(serde_json::to_string_pretty(&Value::Object(result)).unwrap_or_else(|_| "{}".to_string()))
}

// ============================================================================
// renameFile
// ============================================================================

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RenameFileArgs {
    file_id: String,
    new_name: String,
}

pub async fn rename_file(ctx: &Ctx, args: Value) -> Result<String> {
    let args: RenameFileArgs = parse_args(args)?;
    util::validate_resource_id("fileId", &args.file_id)?;
    if args.new_name.is_empty() {
        return Err(Error::User("newName must not be empty.".to_string()));
    }

    let path = format!("files/{}", util::seg(&args.file_id));
    let query_params = vec![
        ("fields", "id,name,webViewLink".to_string()),
        ("supportsAllDrives", "true".to_string()),
    ];
    let body = json!({ "name": args.new_name });

    let client = ctx.client().await?;
    let file = client
        .send_json(Method::PATCH, Api::Drive, &path, &query_params, Some(&body))
        .await
        .map_err(|err| match err {
            err @ (Error::User(_) | Error::Auth(_)) => err,
            other => match other.code() {
                Some(404) => Error::User("File not found. Check the file ID.".to_string()),
                Some(403) => Error::User(
                    "Permission denied. Make sure you have write access to this file.".to_string(),
                ),
                _ => Error::User(format!(
                    "Failed to rename file: {}",
                    api_error_message(&other)
                )),
            },
        })?;

    let name = file.get("name").and_then(Value::as_str).unwrap_or("");
    let id = file.get("id").and_then(Value::as_str).unwrap_or("");
    let link = file
        .get("webViewLink")
        .and_then(Value::as_str)
        .unwrap_or("");

    Ok(format!(
        "Successfully renamed to \"{name}\" (ID: {id})\nLink: {link}"
    ))
}

// ============================================================================
// setFilePermission
// ============================================================================

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum PermissionRole {
    Reader,
    Commenter,
    Writer,
}

impl PermissionRole {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Reader => "reader",
            Self::Commenter => "commenter",
            Self::Writer => "writer",
        }
    }
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum PermissionType {
    User,
    Group,
    Domain,
    Anyone,
}

impl PermissionType {
    fn as_str(&self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Group => "group",
            Self::Domain => "domain",
            Self::Anyone => "anyone",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct SetFilePermissionArgs {
    file_id: String,
    role: PermissionRole,
    #[serde(rename = "type")]
    perm_type: PermissionType,
    email_address: Option<String>,
    domain: Option<String>,
    send_notification_email: Option<bool>,
    allow_file_discovery: Option<bool>,
}

pub async fn set_file_permission(ctx: &Ctx, args: Value) -> Result<String> {
    let args: SetFilePermissionArgs = parse_args(args)?;
    util::validate_resource_id("fileId", &args.file_id)?;

    if matches!(args.perm_type, PermissionType::User | PermissionType::Group)
        && args.email_address.as_deref().unwrap_or("").is_empty()
    {
        return Err(Error::User(format!(
            "emailAddress is required when type is \"{}\".",
            args.perm_type.as_str()
        )));
    }
    if args.perm_type == PermissionType::Domain && args.domain.as_deref().unwrap_or("").is_empty() {
        return Err(Error::User(
            "domain is required when type is \"domain\".".to_string(),
        ));
    }

    let mut body = Map::new();
    body.insert(
        "role".to_string(),
        Value::String(args.role.as_str().to_string()),
    );
    body.insert(
        "type".to_string(),
        Value::String(args.perm_type.as_str().to_string()),
    );
    if let Some(email) = args.email_address.as_deref().filter(|s| !s.is_empty()) {
        body.insert("emailAddress".to_string(), Value::String(email.to_string()));
    }
    if let Some(domain) = args.domain.as_deref().filter(|s| !s.is_empty()) {
        body.insert("domain".to_string(), Value::String(domain.to_string()));
    }
    if let Some(allow_discovery) = args.allow_file_discovery {
        body.insert(
            "allowFileDiscovery".to_string(),
            Value::Bool(allow_discovery),
        );
    }

    let path = format!("files/{}/permissions", util::seg(&args.file_id));
    let query_params = vec![
        (
            "sendNotificationEmail",
            args.send_notification_email.unwrap_or(false).to_string(),
        ),
        ("supportsAllDrives", "true".to_string()),
        (
            "fields",
            "id,type,role,emailAddress,domain,allowFileDiscovery".to_string(),
        ),
    ];

    let client = ctx.client().await?;
    let response = client
        .send_json(
            Method::POST,
            Api::Drive,
            &path,
            &query_params,
            Some(&Value::Object(body)),
        )
        .await
        .map_err(|err| match err {
            err @ (Error::User(_) | Error::Auth(_)) => err,
            other => match other.code() {
                Some(404) => Error::User("File not found. Check the file ID.".to_string()),
                Some(403) => Error::User(
                    "Permission denied. You may not have rights to share this file, or the requested permission conflicts with org policy."
                        .to_string(),
                ),
                _ => Error::User(format!(
                    "Failed to set permission: {}",
                    api_error_message(&other)
                )),
            },
        })?;

    Ok(serde_json::to_string_pretty(&response).unwrap_or_else(|_| "{}".to_string()))
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::google::Endpoints;
    use tempfile::TempDir;
    use wiremock::matchers::{body_json, header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn test_ctx(server: &MockServer) -> Ctx {
        Ctx::with_token(Endpoints::mock(&server.uri()), "test-token")
    }

    #[test]
    fn normalize_iso_utc_handles_dates_and_offsets() {
        assert_eq!(
            normalize_iso_utc("2024-01-01").unwrap(),
            "2024-01-01T00:00:00.000Z"
        );
        assert_eq!(
            normalize_iso_utc("2024-03-15T10:20:30Z").unwrap(),
            "2024-03-15T10:20:30.000Z"
        );
        assert_eq!(
            normalize_iso_utc("2024-03-15T23:30:00-02:00").unwrap(),
            "2024-03-16T01:30:00.000Z"
        );
        assert_eq!(
            normalize_iso_utc("2024-03-01T01:00:00+02:00").unwrap(),
            "2024-02-29T23:00:00.000Z"
        );
        assert!(normalize_iso_utc("2023-02-29").is_err());
        assert!(normalize_iso_utc("not-a-date").is_err());
    }

    #[test]
    fn reject_unknown_fields_and_bounds() {
        let err = parse_args::<SearchDriveFilesArgs>(json!({
            "query": "budget",
            "extraField": true
        }))
        .unwrap_err();
        assert!(matches!(err, Error::User(_)));

        let err = parse_args::<ListDriveFilesArgs>(json!({
            "unknown": 1
        }))
        .unwrap_err();
        assert!(matches!(err, Error::User(_)));
    }

    #[tokio::test]
    async fn search_drive_files_both_omits_order_by_and_formats_page_token() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .and(header("authorization", "Bearer test-token"))
            .and(query_param(
                "q",
                "trashed=false and (name contains 'q1\\'24' or fullText contains 'q1\\'24') and mimeType='application/vnd.google-apps.spreadsheet' and 'folder1' in ancestors and modifiedTime > '2024-01-01T00:00:00.000Z'",
            ))
            .and(query_param("pageSize", "15"))
            .and(query_param("supportsAllDrives", "true"))
            .and(query_param("includeItemsFromAllDrives", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "nextPageToken": "tok-2",
                "files": [{
                    "id": "f1",
                    "name": "Budget",
                    "mimeType": "application/vnd.google-apps.spreadsheet",
                    "size": "1024",
                    "modifiedTime": "2024-02-01T00:00:00Z",
                    "createdTime": "2024-01-10T00:00:00Z",
                    "webViewLink": "https://docs.example.com/spreadsheets/d/f1",
                    "owners": [{ "displayName": "Alice", "emailAddress": "alice@example.com" }]
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let out = search_drive_files(
            &test_ctx(&server),
            json!({
                "query": "q1'24",
                "mimeType": "spreadsheet",
                "folderId": "folder1",
                "maxResults": 15,
                "modifiedAfter": "2024-01-01"
            }),
        )
        .await
        .unwrap();

        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["total"], 1);
        assert_eq!(parsed["hasMore"], true);
        assert_eq!(parsed["nextPageToken"], "tok-2");
        assert_eq!(parsed["files"][0]["size"], 1024);
        assert_eq!(parsed["files"][0]["owner"], "Alice");

        let reqs = server.received_requests().await.unwrap();
        assert_eq!(reqs.len(), 1);
        assert!(!reqs[0].url.query_pairs().any(|(k, _)| k == "orderBy"));
    }

    #[tokio::test]
    async fn search_drive_files_name_only_includes_order_by() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .and(query_param("q", "trashed=false and name contains 'report'"))
            .and(query_param("orderBy", "name"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "files": []
            })))
            .expect(1)
            .mount(&server)
            .await;

        let out = search_drive_files(
            &test_ctx(&server),
            json!({
                "query": "report",
                "searchIn": "name",
                "orderBy": "name",
                "sortDirection": "asc"
            }),
        )
        .await
        .unwrap();

        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["total"], 0);
        assert_eq!(parsed["hasMore"], false);
        assert!(parsed.get("nextPageToken").is_none());
    }

    #[tokio::test]
    async fn list_drive_files_rejects_owned_and_shared_conflict() {
        let server = MockServer::start().await;
        let err = list_drive_files(
            &test_ctx(&server),
            json!({
                "ownedByMe": true,
                "sharedWithMe": true
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "ownedByMe and sharedWithMe cannot both be true."
        );
    }

    #[tokio::test]
    async fn list_drive_files_sends_filters_and_parses_response() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .and(query_param(
                "q",
                "trashed=false and mimeType='application/pdf' and 'root' in parents and 'me' in owners",
            ))
            .and(query_param("orderBy", "quotaBytesUsed desc"))
            .and(query_param("pageSize", "20"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "files": [{
                    "id": "pdf1",
                    "name": "Spec.pdf",
                    "mimeType": "application/pdf",
                    "size": "4096",
                    "modifiedTime": "2024-05-01T12:00:00Z",
                    "createdTime": "2024-05-01T10:00:00Z",
                    "webViewLink": "https://drive.example.com/file/d/pdf1"
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let out = list_drive_files(
            &test_ctx(&server),
            json!({
                "mimeType": "pdf",
                "folderId": "root",
                "ownedByMe": true,
                "orderBy": "quotaBytesUsed"
            }),
        )
        .await
        .unwrap();

        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["total"], 1);
        assert_eq!(parsed["files"][0]["id"], "pdf1");
        assert_eq!(parsed["files"][0]["size"], 4096);
        assert_eq!(parsed["files"][0]["owner"], Value::Null);
    }

    #[tokio::test]
    async fn list_documents_omits_order_by_when_query_present() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .and(query_param(
                "q",
                "mimeType='application/vnd.google-apps.document' and trashed=false and (name contains 'notes' or fullText contains 'notes')",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "files": [{
                    "id": "doc1",
                    "name": "Meeting Notes",
                    "modifiedTime": "2024-06-01T09:00:00Z",
                    "webViewLink": "https://docs.example.com/document/d/doc1",
                    "owners": [{ "displayName": "Bob" }]
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let out = list_documents(&test_ctx(&server), json!({ "query": "notes" }))
            .await
            .unwrap();
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["documents"][0]["id"], "doc1");
        assert_eq!(parsed["documents"][0]["owner"], "Bob");
        assert!(parsed.get("total").is_none());

        let reqs = server.received_requests().await.unwrap();
        assert_eq!(reqs.len(), 1);
        assert!(!reqs[0].url.query_pairs().any(|(k, _)| k == "orderBy"));
    }

    #[tokio::test]
    async fn get_document_info_returns_metadata_and_maps_404() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/doc-123"))
            .and(query_param("supportsAllDrives", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "doc-123",
                "name": "Design Doc",
                "mimeType": "application/vnd.google-apps.document",
                "createdTime": "2024-01-01T00:00:00Z",
                "modifiedTime": "2024-02-01T00:00:00Z",
                "owners": [{ "displayName": "Alice" }],
                "lastModifyingUser": { "displayName": "Bob" },
                "shared": true,
                "webViewLink": "https://docs.example.com/document/d/doc-123",
                "description": "Architecture"
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/drive/v3/files/missing"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "error": { "message": "File not found" }
            })))
            .mount(&server)
            .await;

        let out = get_document_info(&test_ctx(&server), json!({ "documentId": "doc-123" }))
            .await
            .unwrap();
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["owner"], "Alice");
        assert_eq!(parsed["lastModifyingUser"], "Bob");
        assert_eq!(parsed["shared"], true);
        assert_eq!(parsed["description"], "Architecture");

        let err = get_document_info(&test_ctx(&server), json!({ "documentId": "missing" }))
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "Document not found (ID: missing).");
    }

    #[tokio::test]
    async fn download_file_exports_workspace_doc_captures_text_and_ignores_return_as() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/gdoc-1"))
            .and(query_param("fields", "name,mimeType,size"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "name": "Quarterly Plan",
                "mimeType": "application/vnd.google-apps.document"
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/drive/v3/files/gdoc-1/export"))
            .and(query_param("mimeType", "text/markdown"))
            .respond_with(ResponseTemplate::new(200).set_body_string("# Plan\n\nHello 🚀"))
            .mount(&server)
            .await;

        let tmp = TempDir::new().unwrap();
        let save_path = tmp.path().join("sub").join("plan.md");
        let args: DownloadFileArgs = parse_args(json!({
            "fileId": "gdoc-1",
            "savePath": save_path.to_string_lossy(),
            "returnAs": "content"
        }))
        .unwrap();

        let out = download_file_inner(&test_ctx(&server), args, Some(&[tmp.path().to_path_buf()]))
            .await
            .unwrap();

        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["fileName"], "Quarterly Plan");
        assert_eq!(parsed["exportedAs"], "text/markdown");
        assert_eq!(parsed["textContent"], "# Plan\n\nHello 🚀");
        assert_eq!(
            std::fs::read_to_string(&save_path).unwrap(),
            "# Plan\n\nHello 🚀"
        );
    }

    #[tokio::test]
    async fn download_file_rejects_traversal_and_hidden_segments_without_touching_disk() {
        let server = MockServer::start().await;
        let tmp = TempDir::new().unwrap();
        let outside = tmp.path().join("outside.txt");
        std::fs::write(&outside, "keep me").unwrap();

        let root = tmp.path().join("downloads");
        std::fs::create_dir_all(&root).unwrap();

        let roots = std::slice::from_ref(&root);

        let traversal_args: DownloadFileArgs = parse_args(json!({
            "fileId": "f1",
            "savePath": outside.to_string_lossy()
        }))
        .unwrap();
        let err = download_file_inner(&test_ctx(&server), traversal_args, Some(roots))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::User(_)));
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "keep me");

        let hidden_args: DownloadFileArgs = parse_args(json!({
            "fileId": "f1",
            "savePath": root.join(".git").join("config").to_string_lossy()
        }))
        .unwrap();
        let err = download_file_inner(&test_ctx(&server), hidden_args, Some(roots))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::User(_)));
        assert!(!root.join(".git").exists());
    }

    #[tokio::test]
    async fn download_file_cleans_only_part_file_on_http_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/blob-1"))
            .and(query_param("fields", "name,mimeType,size"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "name": "report.txt",
                "mimeType": "text/plain"
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/drive/v3/files/blob-1"))
            .and(query_param("alt", "media"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": { "message": "Forbidden" }
            })))
            .mount(&server)
            .await;

        let tmp = TempDir::new().unwrap();
        let dest = tmp.path().join("report.txt");
        std::fs::write(&dest, "existing").unwrap();

        let args: DownloadFileArgs = parse_args(json!({
            "fileId": "blob-1",
            "savePath": dest.to_string_lossy()
        }))
        .unwrap();
        let err = download_file_inner(&test_ctx(&server), args, Some(&[tmp.path().to_path_buf()]))
            .await
            .unwrap_err();

        assert!(err
            .to_string()
            .contains("Permission denied for file blob-1"));
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "existing");
        let leftovers: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(leftovers, vec!["report.txt"]);
    }

    #[tokio::test]
    async fn download_file_truncates_text_content_to_50000_utf16_units() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/big-text"))
            .and(query_param("fields", "name,mimeType,size"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "name": "big.txt",
                "mimeType": "text/plain"
            })))
            .mount(&server)
            .await;

        // 25_001 emojis = 50_002 UTF-16 code units (100_004 UTF-8 bytes)
        let body = "🚀".repeat(25_001);
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/big-text"))
            .and(query_param("alt", "media"))
            .respond_with(ResponseTemplate::new(200).set_body_string(body.clone()))
            .mount(&server)
            .await;

        let tmp = TempDir::new().unwrap();
        let dest = tmp.path().join("big.txt");
        let args: DownloadFileArgs = parse_args(json!({
            "fileId": "big-text",
            "savePath": dest.to_string_lossy()
        }))
        .unwrap();
        let out = download_file_inner(&test_ctx(&server), args, Some(&[tmp.path().to_path_buf()]))
            .await
            .unwrap();

        let parsed: Value = serde_json::from_str(&out).unwrap();
        let extracted = parsed["textContent"].as_str().unwrap();
        assert_eq!(util::u16len(extracted), 50_000);
        assert_eq!(parsed["sizeBytes"], body.len() as u64);
    }

    #[tokio::test]
    async fn create_folder_sends_post_and_returns_summary() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/drive/v3/files"))
            .and(query_param("supportsAllDrives", "true"))
            .and(body_json(json!({
                "name": "Projects",
                "mimeType": "application/vnd.google-apps.folder",
                "parents": ["parent-1"]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "folder-9",
                "name": "Projects",
                "webViewLink": "https://drive.example.com/drive/folders/folder-9"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let out = create_folder(
            &test_ctx(&server),
            json!({
                "name": "Projects",
                "parentFolderId": "parent-1"
            }),
        )
        .await
        .unwrap();
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["id"], "folder-9");
        assert_eq!(parsed["name"], "Projects");
    }

    #[tokio::test]
    async fn create_document_empty_and_raw_and_markdown_and_partial_failure() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/drive/v3/files"))
            .and(body_json(json!({
                "name": "Empty Doc",
                "mimeType": "application/vnd.google-apps.document"
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "doc-empty",
                "name": "Empty Doc",
                "webViewLink": "https://docs.example.com/document/d/doc-empty"
            })))
            .mount(&server)
            .await;

        let out = create_document(&test_ctx(&server), json!({ "title": "Empty Doc" }))
            .await
            .unwrap();
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["contentInserted"], false);

        // Raw initialContent
        Mock::given(method("POST"))
            .and(path("/drive/v3/files"))
            .and(body_json(json!({
                "name": "Raw Doc",
                "mimeType": "application/vnd.google-apps.document"
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "doc-raw",
                "name": "Raw Doc",
                "webViewLink": "https://docs.example.com/document/d/doc-raw"
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-raw:batchUpdate"))
            .and(body_json(json!({
                "requests": [{
                    "insertText": {
                        "location": { "index": 1 },
                        "text": "Plain text"
                    }
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "documentId": "doc-raw",
                "replies": [{}]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let out = create_document(
            &test_ctx(&server),
            json!({
                "title": "Raw Doc",
                "initialContent": "Plain text",
                "contentFormat": "raw"
            }),
        )
        .await
        .unwrap();
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["contentInserted"], true);

        // Markdown initialContent + Docs batchUpdate failure reports created-but-empty error
        Mock::given(method("POST"))
            .and(path("/drive/v3/files"))
            .and(body_json(json!({
                "name": "Md Doc",
                "mimeType": "application/vnd.google-apps.document"
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "doc-md",
                "name": "Md Doc",
                "webViewLink": "https://docs.example.com/document/d/doc-md"
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-md:batchUpdate"))
            .respond_with(ResponseTemplate::new(500).set_body_json(json!({
                "error": { "message": "Backend error" }
            })))
            .mount(&server)
            .await;

        let err = create_document(
            &test_ctx(&server),
            json!({
                "title": "Md Doc",
                "initialContent": "# Title\n\nHello **world**"
            }),
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("id: doc-md"));
        assert!(msg.contains("currently EMPTY"));
    }

    #[tokio::test]
    async fn create_document_markdown_succeeds() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/drive/v3/files"))
            .and(body_json(json!({
                "name": "Formatted Doc",
                "mimeType": "application/vnd.google-apps.document",
                "parents": ["folder-a"]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "doc-fmt",
                "name": "Formatted Doc",
                "webViewLink": "https://docs.example.com/document/d/doc-fmt"
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-fmt:batchUpdate"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "documentId": "doc-fmt",
                "replies": []
            })))
            .mount(&server)
            .await;

        let out = create_document(
            &test_ctx(&server),
            json!({
                "title": "Formatted Doc",
                "parentFolderId": "folder-a",
                "initialContent": "# Heading\n\nParagraph with **bold**."
            }),
        )
        .await
        .unwrap();
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["id"], "doc-fmt");
        assert_eq!(parsed["contentInserted"], true);

        let reqs = server.received_requests().await.unwrap();
        assert!(reqs
            .iter()
            .any(|r| r.url.path() == "/docs/v1/documents/doc-fmt:batchUpdate"));
    }

    #[tokio::test]
    async fn rename_file_sends_patch_and_returns_text() {
        let server = MockServer::start().await;
        Mock::given(method("PATCH"))
            .and(path("/drive/v3/files/f-1"))
            .and(query_param("supportsAllDrives", "true"))
            .and(body_json(json!({ "name": "New Name" })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "f-1",
                "name": "New Name",
                "webViewLink": "https://drive.example.com/file/d/f-1"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let out = rename_file(
            &test_ctx(&server),
            json!({
                "fileId": "f-1",
                "newName": "New Name"
            }),
        )
        .await
        .unwrap();
        assert_eq!(
            out,
            "Successfully renamed to \"New Name\" (ID: f-1)\nLink: https://drive.example.com/file/d/f-1"
        );
    }

    #[tokio::test]
    async fn set_file_permission_validates_conditional_fields_and_posts() {
        let server = MockServer::start().await;
        let err = set_file_permission(
            &test_ctx(&server),
            json!({
                "fileId": "f-1",
                "role": "reader",
                "type": "user"
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "emailAddress is required when type is \"user\"."
        );

        let err = set_file_permission(
            &test_ctx(&server),
            json!({
                "fileId": "f-1",
                "role": "reader",
                "type": "domain"
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "domain is required when type is \"domain\"."
        );

        Mock::given(method("POST"))
            .and(path("/drive/v3/files/f-1/permissions"))
            .and(query_param("sendNotificationEmail", "false"))
            .and(query_param("supportsAllDrives", "true"))
            .and(body_json(json!({
                "role": "reader",
                "type": "anyone",
                "allowFileDiscovery": false
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "anyoneWithLink",
                "type": "anyone",
                "role": "reader",
                "allowFileDiscovery": false
            })))
            .expect(1)
            .mount(&server)
            .await;

        let out = set_file_permission(
            &test_ctx(&server),
            json!({
                "fileId": "f-1",
                "role": "reader",
                "type": "anyone",
                "allowFileDiscovery": false
            }),
        )
        .await
        .unwrap();
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["id"], "anyoneWithLink");
        assert_eq!(parsed["role"], "reader");
    }

    #[test]
    fn normalize_iso_utc_rejects_non_ascii_4byte_tz_without_panicking() {
        for bad in [
            "2024-01-01T00:00:00+😀",
            "2024-01-01T00:00:00+日a",
            "2024-01-01T00:00:00-😀",
        ] {
            let err = normalize_iso_utc(bad).unwrap_err();
            assert!(matches!(err, Error::User(_)));
        }
    }

    #[tokio::test]
    async fn drive_tools_reject_empty_and_dot_segment_ids() {
        let server = MockServer::start().await;
        let ctx = test_ctx(&server);
        let tmp = TempDir::new().unwrap();
        let roots = [tmp.path().to_path_buf()];

        for bad in ["", ".", ".."] {
            assert!(matches!(
                get_document_info(&ctx, json!({ "documentId": bad }))
                    .await
                    .unwrap_err(),
                Error::User(_)
            ));
            let dl_args: DownloadFileArgs = parse_args(json!({ "fileId": bad })).unwrap();
            assert!(matches!(
                download_file_inner(&ctx, dl_args, Some(&roots))
                    .await
                    .unwrap_err(),
                Error::User(_)
            ));
            assert!(matches!(
                rename_file(&ctx, json!({ "fileId": bad, "newName": "x" }))
                    .await
                    .unwrap_err(),
                Error::User(_)
            ));
            assert!(matches!(
                set_file_permission(
                    &ctx,
                    json!({ "fileId": bad, "role": "reader", "type": "anyone" })
                )
                .await
                .unwrap_err(),
                Error::User(_)
            ));
            assert!(matches!(
                list_folder_contents(&ctx, json!({ "folderId": bad }))
                    .await
                    .unwrap_err(),
                Error::User(_)
            ));
        }
    }

    #[tokio::test]
    async fn list_folder_contents_separates_folders_and_files_and_supports_filters() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .and(query_param("q", "'root' in parents and trashed=false"))
            .and(query_param("pageSize", "50"))
            .and(query_param("orderBy", "folder,name"))
            .and(query_param(
                "fields",
                "files(id,name,mimeType,size,modifiedTime,webViewLink,owners(displayName))",
            ))
            .and(query_param("supportsAllDrives", "true"))
            .and(query_param("includeItemsFromAllDrives", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "files": [
                    {
                        "id": "sub-1",
                        "name": "Subfolder",
                        "mimeType": "application/vnd.google-apps.folder",
                        "modifiedTime": "2024-05-01T00:00:00Z"
                    },
                    {
                        "id": "doc-1",
                        "name": "Spec",
                        "mimeType": "application/vnd.google-apps.document",
                        "modifiedTime": "2024-05-02T00:00:00Z"
                    }
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let out = list_folder_contents(&test_ctx(&server), json!({ "folderId": "root" }))
            .await
            .unwrap();
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            parsed,
            json!({
                "folders": [{
                    "id": "sub-1",
                    "name": "Subfolder",
                    "modifiedTime": "2024-05-01T00:00:00Z"
                }],
                "files": [{
                    "id": "doc-1",
                    "name": "Spec",
                    "mimeType": "application/vnd.google-apps.document",
                    "modifiedTime": "2024-05-02T00:00:00Z"
                }]
            })
        );

        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .and(query_param(
                "q",
                "'fld\\'1' in parents and trashed=false and mimeType!='application/vnd.google-apps.folder'",
            ))
            .and(query_param("pageSize", "10"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "files": [] })))
            .expect(1)
            .mount(&server)
            .await;

        list_folder_contents(
            &test_ctx(&server),
            json!({
                "folderId": "fld'1",
                "includeSubfolders": false,
                "maxResults": 10
            }),
        )
        .await
        .unwrap();

        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .and(query_param(
                "q",
                "'fld-2' in parents and trashed=false and mimeType='application/vnd.google-apps.folder'",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "files": [] })))
            .expect(1)
            .mount(&server)
            .await;

        list_folder_contents(
            &test_ctx(&server),
            json!({
                "folderId": "fld-2",
                "includeFiles": false
            }),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn list_folder_contents_validates_flags_bounds_and_maps_404_403() {
        let server = MockServer::start().await;
        let ctx = test_ctx(&server);

        let err_both_false = list_folder_contents(
            &ctx,
            json!({
                "folderId": "root",
                "includeSubfolders": false,
                "includeFiles": false
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err_both_false.to_string(),
            "At least one of includeSubfolders or includeFiles must be true."
        );

        for bad_max in [0, 101] {
            let err =
                list_folder_contents(&ctx, json!({ "folderId": "root", "maxResults": bad_max }))
                    .await
                    .unwrap_err();
            assert_eq!(err.to_string(), "maxResults must be between 1 and 100.");
        }

        let err_extra = list_folder_contents(&ctx, json!({ "folderId": "root", "extra": 1 }))
            .await
            .unwrap_err();
        assert!(err_extra.to_string().contains("Invalid arguments"));

        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .and(query_param("q", "'missing' in parents and trashed=false"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "error": { "message": "Not found" }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let err_404 = list_folder_contents(&ctx, json!({ "folderId": "missing" }))
            .await
            .unwrap_err();
        assert_eq!(
            err_404.to_string(),
            "Folder not found. Check the folder ID."
        );

        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .and(query_param("q", "'denied' in parents and trashed=false"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": { "message": "Forbidden" }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let err_403 = list_folder_contents(&ctx, json!({ "folderId": "denied" }))
            .await
            .unwrap_err();
        assert_eq!(
            err_403.to_string(),
            "Permission denied. Make sure you have access to this folder."
        );
    }

    #[tokio::test]
    async fn search_documents_handles_search_in_modes_order_by_and_modified_after() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .and(query_param(
                "q",
                "mimeType='application/vnd.google-apps.document' and trashed=false and name contains 'it\\'s\\\\doc' and modifiedTime > '2024-01-01T00:00:00.000Z'",
            ))
            .and(query_param("pageSize", "10"))
            .and(query_param("orderBy", "modifiedTime desc"))
            .and(query_param(
                "fields",
                "files(id,name,modifiedTime,createdTime,webViewLink,owners(displayName),parents)",
            ))
            .and(query_param("supportsAllDrives", "true"))
            .and(query_param("includeItemsFromAllDrives", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "files": [{
                    "id": "d-1",
                    "name": "Doc",
                    "modifiedTime": "2024-06-01T00:00:00Z",
                    "webViewLink": "https://docs.example.com/document/d/d-1",
                    "owners": [{ "displayName": "Alice" }]
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let out = search_documents(
            &test_ctx(&server),
            json!({
                "query": "it's\\doc",
                "searchIn": "name",
                "modifiedAfter": "2024-01-01"
            }),
        )
        .await
        .unwrap();
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            parsed,
            json!({
                "documents": [{
                    "id": "d-1",
                    "name": "Doc",
                    "modifiedTime": "2024-06-01T00:00:00Z",
                    "owner": "Alice",
                    "url": "https://docs.example.com/document/d/d-1"
                }]
            })
        );

        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .and(query_param(
                "q",
                "mimeType='application/vnd.google-apps.document' and trashed=false and fullText contains 'roadmap'",
            ))
            .and(query_param("pageSize", "25"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "files": [] })))
            .expect(1)
            .mount(&server)
            .await;

        search_documents(
            &test_ctx(&server),
            json!({
                "query": "roadmap",
                "searchIn": "content",
                "maxResults": 25
            }),
        )
        .await
        .unwrap();

        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .and(query_param(
                "q",
                "mimeType='application/vnd.google-apps.document' and trashed=false and (name contains 'plan' or fullText contains 'plan')",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "files": [] })))
            .expect(1)
            .mount(&server)
            .await;

        search_documents(&test_ctx(&server), json!({ "query": "plan" }))
            .await
            .unwrap();

        let reqs = server.received_requests().await.unwrap();
        assert_eq!(reqs.len(), 3);
        assert!(reqs[0].url.query_pairs().any(|(k, _)| k == "orderBy"));
        assert!(!reqs[1].url.query_pairs().any(|(k, _)| k == "orderBy"));
        assert!(!reqs[2].url.query_pairs().any(|(k, _)| k == "orderBy"));
    }

    #[tokio::test]
    async fn search_documents_validates_inputs_and_maps_403() {
        let server = MockServer::start().await;
        let ctx = test_ctx(&server);

        let err_empty = search_documents(&ctx, json!({ "query": "" }))
            .await
            .unwrap_err();
        assert_eq!(err_empty.to_string(), "query must not be empty.");

        for bad_max in [0, 51] {
            let err = search_documents(&ctx, json!({ "query": "q", "maxResults": bad_max }))
                .await
                .unwrap_err();
            assert_eq!(err.to_string(), "maxResults must be between 1 and 50.");
        }

        let err_extra = search_documents(&ctx, json!({ "query": "q", "extra": true }))
            .await
            .unwrap_err();
        assert!(err_extra.to_string().contains("Invalid arguments"));

        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": { "message": "Forbidden" }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let err_403 = search_documents(&ctx, json!({ "query": "q" }))
            .await
            .unwrap_err();
        assert_eq!(
            err_403.to_string(),
            "Permission denied. Make sure you have granted Google Drive access to the application."
        );
    }

    #[tokio::test]
    async fn search_documents_normalizes_offset_and_rejects_invalid_modified_after() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .and(query_param(
                "q",
                "mimeType='application/vnd.google-apps.document' and trashed=false and (name contains 'spec' or fullText contains 'spec') and modifiedTime > '2024-06-15T10:30:00.000Z'",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "files": [] })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = test_ctx(&server);
        search_documents(
            &ctx,
            json!({
                "query": "spec",
                "modifiedAfter": "2024-06-15T12:30:00+02:00"
            }),
        )
        .await
        .expect("normalized offset succeeds");

        let err_bad = search_documents(
            &ctx,
            json!({
                "query": "spec",
                "modifiedAfter": "not-a-date"
            }),
        )
        .await
        .expect_err("invalid modifiedAfter must fail before HTTP call");
        assert!(matches!(err_bad, Error::User(_)));
    }

    #[tokio::test]
    async fn drive_summaries_omit_absent_optional_fields_but_keep_coerced_nulls() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "files": [{ "id": "f-min", "name": "Minimal" }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let out = search_drive_files(&test_ctx(&server), json!({ "query": "minimal" }))
            .await
            .unwrap();
        let parsed: Value = serde_json::from_str(&out).unwrap();
        let file = &parsed["files"][0];
        assert_eq!(file["id"], "f-min");
        assert_eq!(file["name"], "Minimal");
        assert!(file.get("mimeType").is_none());
        assert!(file.get("modifiedTime").is_none());
        assert!(file.get("createdTime").is_none());
        assert!(file.get("url").is_none());
        assert_eq!(file["size"], Value::Null);
        assert_eq!(file["owner"], Value::Null);

        Mock::given(method("GET"))
            .and(path("/drive/v3/files/doc-min"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "doc-min",
                "name": "Bare Doc"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let out = get_document_info(&test_ctx(&server), json!({ "documentId": "doc-min" }))
            .await
            .unwrap();
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["id"], "doc-min");
        assert_eq!(parsed["name"], "Bare Doc");
        assert!(parsed.get("mimeType").is_none());
        assert!(parsed.get("createdTime").is_none());
        assert!(parsed.get("modifiedTime").is_none());
        assert!(parsed.get("url").is_none());
        assert_eq!(parsed["owner"], Value::Null);
        assert_eq!(parsed["lastModifyingUser"], Value::Null);
        assert_eq!(parsed["shared"], false);
        assert_eq!(parsed["description"], Value::Null);
    }

    #[tokio::test]
    async fn set_file_permission_error_reports_api_message_without_status_prefix() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/drive/v3/files/f-1/permissions"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "error": { "code": 400, "message": "Bad Request. Invalid value for role." }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let err = set_file_permission(
            &test_ctx(&server),
            json!({
                "fileId": "f-1",
                "role": "reader",
                "type": "anyone"
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Failed to set permission: Bad Request. Invalid value for role."
        );
    }

    #[tokio::test]
    async fn drive_tools_propagate_auth_errors_without_rewrapping() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "stale-tok",
                "expires_in": 3600
            })))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": "unauthorized_client",
                "error_description": "Client is not authorized"
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/doc-auth"))
            .and(header("authorization", "Bearer stale-tok"))
            .respond_with(ResponseTemplate::new(401).set_body_json(json!({
                "error": { "code": 401, "message": "Invalid Credentials" }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let endpoints = Endpoints::mock(&server.uri());
        let auth = std::sync::Arc::new(crate::auth::Auth::from_refresh_credentials(
            "cid",
            "csec",
            "rt-auth",
            endpoints.oauth_token.clone(),
        ));
        let client = crate::google::GoogleClient::new(auth, endpoints.clone());
        let ctx = Ctx::new(endpoints);
        let _ = ctx.client.set(client);

        let err = get_document_info(&ctx, json!({ "documentId": "doc-auth" }))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Auth(_)));
        assert!(err.to_string().contains("token refresh failed"));
    }
}
