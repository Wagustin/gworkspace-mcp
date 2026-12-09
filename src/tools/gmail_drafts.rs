//! Tools ported in this module: deleteDraft, getDraft, listDrafts, sendDraft, updateDraft, modifyMessageLabels, trashMessage.
//!
//! Differences from original JS:
//! - Resource IDs interpolated into URL paths (`draftId`, `messageId`, `replyToMessageId`, and draft
//!   IDs returned by `listDrafts`) are validated with `validate_resource_id` to reject empty strings,
//!   `"."`, and `".."` before making HTTP requests.
//! - `updateDraft` rejects CR/LF characters in `to`, `cc`, `bcc`, and `subject` headers (returning
//!   `Error::User`), and unfolds RFC 5322 folded whitespace (`\r?\n[ \t]+`) in `In-Reply-To` and
//!   `References` headers while rejecting non-folded CR/LF sequences.
//! - `modifyMessageLabels` uses `serde` `deny_unknown_fields` consistently with all other tools.

use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use futures_util::future::try_join_all;
use regex::Regex;
use reqwest::{Method, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::auth::Ctx;
use crate::error::{Error, Result};
use crate::gmail_mime::{
    attachment_content_type, build_mime_message, encode_raw_message, sanitize_attachment_filename,
    MimeAttachment, MimeMessageOptions,
};
use crate::google::{
    backoff_duration, extract_api_error_message, is_retryable_reqwest_error, is_retryable_status,
    Api, GoogleClient,
};
use crate::guards::{load_attachments, parse_attachment_roots};
use crate::util::{rand_hex, seg, validate_resource_id};

const UPLOAD_REQUEST_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_RETRY_ATTEMPTS: usize = 3;

fn default_list_drafts_max_results() -> i64 {
    25
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum StringOrVec {
    One(String),
    Many(Vec<String>),
}

impl StringOrVec {
    fn into_vec(self) -> Result<Vec<String>> {
        match self {
            Self::One(s) => Ok(vec![s]),
            Self::Many(v) => {
                if v.is_empty() {
                    return Err(Error::User(
                        "\"to\" must contain at least one recipient email address.".to_string(),
                    ));
                }
                Ok(v)
            }
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct DraftIdArgs {
    draft_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ListDraftsArgs {
    #[serde(default = "default_list_drafts_max_results")]
    max_results: i64,
    q: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct UpdateDraftArgs {
    draft_id: String,
    to: StringOrVec,
    subject: String,
    body: String,
    #[serde(default)]
    cc: Option<Vec<String>>,
    #[serde(default)]
    bcc: Option<Vec<String>>,
    #[serde(default)]
    reply_to_message_id: Option<String>,
    #[serde(default)]
    attachments: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ModifyMessageLabelsArgs {
    message_id: String,
    #[serde(default)]
    add_label_ids: Option<Vec<String>>,
    #[serde(default)]
    remove_label_ids: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct TrashMessageArgs {
    message_id: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct DeleteDraftOutput<'a> {
    success: bool,
    draft_id: &'a str,
    message: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct DraftHeaderSummary {
    from: Option<String>,
    to: Option<String>,
    cc: Option<String>,
    bcc: Option<String>,
    subject: Option<String>,
    date: Option<String>,
}

#[derive(Debug, Serialize)]
struct MessageBody {
    text: String,
    html: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct AttachmentMeta {
    part_id: Option<String>,
    filename: String,
    mime_type: String,
    size: u64,
    attachment_id: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct GetDraftOutput {
    #[serde(skip_serializing_if = "Option::is_none")]
    draft_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thread_id: Option<String>,
    label_ids: Vec<String>,
    snippet: String,
    headers: DraftHeaderSummary,
    body: MessageBody,
    attachments: Vec<AttachmentMeta>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ListDraftItem {
    #[serde(skip_serializing_if = "Option::is_none")]
    draft_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thread_id: Option<String>,
    snippet: String,
    to: Option<String>,
    cc: Option<String>,
    subject: Option<String>,
    date: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ListDraftsOutput {
    drafts: Vec<ListDraftItem>,
    result_size_estimate: u64,
    next_page_token: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SendDraftOutput<'a> {
    success: bool,
    draft_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    message_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thread_id: Option<&'a str>,
    label_ids: Vec<String>,
    message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct AttachmentSummary {
    filename: String,
    content_type: String,
    size: usize,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct UpdateDraftOutput<'a> {
    success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    draft_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thread_id: Option<&'a str>,
    to: &'a [String],
    subject: &'a str,
    attachments: Vec<AttachmentSummary>,
    message: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ModifyLabelsRequest<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    add_label_ids: Option<&'a [String]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    remove_label_ids: Option<&'a [String]>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct MessageMutationOutput<'a> {
    success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thread_id: Option<&'a str>,
    label_ids: Vec<String>,
    message: String,
}

struct ThreadContext {
    thread_id: Option<String>,
    in_reply_to: Option<String>,
    references: Option<String>,
}

struct PrepareMimeInput<'a> {
    draft_id: &'a str,
    to_list: Vec<String>,
    cc: Option<&'a [String]>,
    bcc: Option<&'a [String]>,
    subject: &'a str,
    body: &'a str,
    reply_to_message_id: Option<&'a str>,
    attachment_paths: Option<&'a [String]>,
    roots_override: Option<&'a [PathBuf]>,
}

struct PreparedMime {
    message: Value,
    media_mime: Option<String>,
    to_list: Vec<String>,
    attachments: Vec<AttachmentSummary>,
}

fn parse_args<T: for<'de> Deserialize<'de>>(args: Value) -> Result<T> {
    let normalized = if args.is_null() {
        Value::Object(Default::default())
    } else {
        args
    };
    serde_json::from_value(normalized)
        .map_err(|err| Error::User(format!("Invalid arguments: {err}")))
}

fn to_pretty_json<T: Serialize>(value: &T) -> Result<String> {
    serde_json::to_string_pretty(value)
        .map_err(|err| Error::User(format!("Failed to serialize response: {err}")))
}

fn non_empty_or<'a>(s: &'a str, fallback: &'a str) -> &'a str {
    if s.trim().is_empty() {
        fallback
    } else {
        s
    }
}

fn api_error_message(err: &Error, fallback: &str) -> String {
    match err {
        Error::Api { message, .. } => non_empty_or(message, fallback).to_string(),
        other => other.to_string(),
    }
}

fn map_gmail_error(
    err: Error,
    msg_400: Option<(&str, &str)>,
    msg_403: &str,
    msg_404: Option<String>,
    fallback_prefix: &str,
) -> Error {
    if matches!(err, Error::User(_) | Error::Auth(_)) {
        return err;
    }
    match (err.code(), msg_400, msg_404) {
        (Some(400), Some((prefix, suffix)), _) => {
            let detail = api_error_message(&err, "Bad request");
            Error::User(format!("{prefix}{detail}{suffix}"))
        }
        (Some(403), _, _) => Error::User(msg_403.to_string()),
        (Some(404), _, Some(msg)) => Error::User(msg),
        _ => Error::User(format!(
            "{fallback_prefix}: {}",
            api_error_message(&err, "Unknown error")
        )),
    }
}

fn header_array(msg: Option<&Value>) -> Option<&[Value]> {
    msg.and_then(|m| m.get("payload"))
        .and_then(|p| p.get("headers"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
}

fn find_header_value(headers: Option<&[Value]>, name: &str) -> Option<String> {
    let headers = headers?;
    headers.iter().find_map(|h| {
        let header_name = h.get("name").and_then(Value::as_str)?;
        if header_name.eq_ignore_ascii_case(name) {
            h.get("value").and_then(Value::as_str).map(str::to_string)
        } else {
            None
        }
    })
}

fn string_array(val: Option<&Value>) -> Vec<String> {
    val.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn opt_string(val: Option<&Value>, key: &str) -> Option<String> {
    val.and_then(|v| v.get(key))
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn decode_base64url(data: &str) -> String {
    if data.is_empty() {
        return String::new();
    }
    let trimmed = data.trim_end_matches('=');
    match URL_SAFE_NO_PAD.decode(trimmed) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(_) => String::new(),
    }
}

fn extract_message_body(payload: Option<&Value>) -> (String, String) {
    let mut text = String::new();
    let mut html = String::new();
    if let Some(root) = payload {
        walk_body(root, &mut text, &mut html);
    }
    (text, html)
}

fn walk_body(part: &Value, text: &mut String, html: &mut String) {
    let mime = part.get("mimeType").and_then(Value::as_str).unwrap_or("");
    let data = part
        .get("body")
        .and_then(|b| b.get("data"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());

    if let Some(data) = data {
        if mime == "text/plain" {
            text.push_str(&decode_base64url(data));
        } else if mime == "text/html" {
            html.push_str(&decode_base64url(data));
        }
    }

    if let Some(parts) = part.get("parts").and_then(Value::as_array) {
        for sub in parts {
            walk_body(sub, text, html);
        }
    }
}

fn collect_attachments(payload: Option<&Value>) -> Vec<AttachmentMeta> {
    let mut out = Vec::new();
    if let Some(root) = payload {
        walk_attachments(root, &mut out);
    }
    out
}

fn walk_attachments(part: &Value, out: &mut Vec<AttachmentMeta>) {
    let filename = part
        .get("filename")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let body = part.get("body");
    let attachment_id = body
        .and_then(|b| b.get("attachmentId"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());

    if let (Some(filename), Some(attachment_id)) = (filename, attachment_id) {
        out.push(AttachmentMeta {
            part_id: opt_string(Some(part), "partId"),
            filename: filename.to_string(),
            mime_type: part
                .get("mimeType")
                .and_then(Value::as_str)
                .unwrap_or("application/octet-stream")
                .to_string(),
            size: body
                .and_then(|b| b.get("size"))
                .and_then(Value::as_u64)
                .unwrap_or(0),
            attachment_id: Some(attachment_id.to_string()),
        });
    }

    if let Some(parts) = part.get("parts").and_then(Value::as_array) {
        for sub in parts {
            walk_attachments(sub, out);
        }
    }
}

fn validate_no_header_crlf(
    to: &[String],
    cc: Option<&[String]>,
    bcc: Option<&[String]>,
    subject: &str,
) -> Result<()> {
    let check = |field: &str, value: &str| -> Result<()> {
        if value.contains(['\r', '\n']) {
            return Err(Error::User(format!(
                "Invalid {field}: header values must not contain CR or LF characters."
            )));
        }
        Ok(())
    };
    for addr in to {
        check("to", addr)?;
    }
    if let Some(list) = cc {
        for addr in list {
            check("cc", addr)?;
        }
    }
    if let Some(list) = bcc {
        for addr in list {
            check("bcc", addr)?;
        }
    }
    check("subject", subject)?;
    Ok(())
}

fn unfold_header(value: &str) -> String {
    static FOLD_RE: OnceLock<Regex> = OnceLock::new();
    let re =
        FOLD_RE.get_or_init(|| Regex::new(r"\r?\n[ \t]+").expect("valid RFC 5322 folding regex"));
    re.replace_all(value, " ")
        .trim_matches([' ', '\t'])
        .to_string()
}

async fn get_reply_context(client: &GoogleClient, message_id: &str) -> Result<ThreadContext> {
    validate_resource_id("replyToMessageId", message_id)?;
    let query = [
        ("format", "metadata".to_string()),
        ("metadataHeaders", "Message-Id".to_string()),
        ("metadataHeaders", "References".to_string()),
        ("metadataHeaders", "Subject".to_string()),
    ];
    let path = format!("users/me/messages/{}", seg(message_id));
    let original = client.get_json(Api::Gmail, &path, &query).await?;

    let thread_id = original
        .get("threadId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let headers = header_array(Some(&original));
    let in_reply_to = find_header_value(headers, "Message-Id").map(|s| unfold_header(&s));
    let orig_refs = find_header_value(headers, "References").map(|s| unfold_header(&s));

    let mut refs_parts: Vec<&str> = Vec::new();
    if let Some(r) = orig_refs.as_deref().filter(|s| !s.is_empty()) {
        refs_parts.push(r);
    }
    if let Some(m) = in_reply_to.as_deref().filter(|s| !s.is_empty()) {
        refs_parts.push(m);
    }
    let references = if refs_parts.is_empty() {
        None
    } else {
        Some(refs_parts.join(" "))
    };

    Ok(ThreadContext {
        thread_id,
        in_reply_to,
        references,
    })
}

async fn get_draft_thread_context(client: &GoogleClient, draft_id: &str) -> Result<ThreadContext> {
    let path = format!("users/me/drafts/{}", seg(draft_id));
    let query = [("format", "metadata".to_string())];
    let draft = client.get_json(Api::Gmail, &path, &query).await?;
    let message = draft.get("message");
    let thread_id = message
        .and_then(|m| m.get("threadId"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let headers = header_array(message);
    Ok(ThreadContext {
        thread_id,
        in_reply_to: find_header_value(headers, "In-Reply-To").map(|s| unfold_header(&s)),
        references: find_header_value(headers, "References").map(|s| unfold_header(&s)),
    })
}

async fn prepare_mime_request(
    client: &GoogleClient,
    input: PrepareMimeInput<'_>,
) -> Result<PreparedMime> {
    validate_no_header_crlf(&input.to_list, input.cc, input.bcc, input.subject)?;

    let loaded = match input.attachment_paths {
        Some(paths) if !paths.is_empty() => {
            let paths_owned = paths.to_vec();
            let roots_owned = input.roots_override.map(|r| r.to_vec());
            tokio::task::spawn_blocking(move || match roots_owned {
                Some(roots) => load_attachments(&paths_owned, &roots),
                None => {
                    let roots = parse_attachment_roots()?;
                    load_attachments(&paths_owned, &roots)
                }
            })
            .await
            .map_err(|e| {
                Error::Io(std::io::Error::other(format!(
                    "Attachment loading task failed: {e}"
                )))
            })??
        }
        _ => Vec::new(),
    };

    let mut mime_attachments = Vec::with_capacity(loaded.len());
    let mut summary = Vec::with_capacity(loaded.len());
    for file in loaded {
        let content_type = attachment_content_type(&file.filename).to_string();
        let filename = sanitize_attachment_filename(&file.filename);
        let size = file.content.len();
        summary.push(AttachmentSummary {
            filename: filename.clone(),
            content_type: content_type.clone(),
            size,
        });
        mime_attachments.push(MimeAttachment {
            filename,
            content_type,
            content: file.content,
        });
    }

    let thread_ctx = match input.reply_to_message_id.filter(|s| !s.is_empty()) {
        Some(id) => get_reply_context(client, id).await?,
        None => get_draft_thread_context(client, input.draft_id).await?,
    };

    let mime = build_mime_message(&MimeMessageOptions {
        to: &input.to_list,
        cc: input.cc,
        bcc: input.bcc,
        subject: input.subject,
        body: input.body,
        in_reply_to: thread_ctx.in_reply_to.as_deref(),
        references: thread_ctx.references.as_deref(),
        attachments: &mime_attachments,
    })?;

    if mime_attachments.is_empty() {
        let mut msg = json!({ "raw": encode_raw_message(&mime) });
        if let Some(tid) = thread_ctx.thread_id {
            msg["threadId"] = Value::String(tid);
        }
        Ok(PreparedMime {
            message: msg,
            media_mime: None,
            to_list: input.to_list,
            attachments: summary,
        })
    } else {
        let mut msg = json!({});
        if let Some(tid) = thread_ctx.thread_id {
            msg["threadId"] = Value::String(tid);
        }
        Ok(PreparedMime {
            message: msg,
            media_mime: Some(mime),
            to_list: input.to_list,
            attachments: summary,
        })
    }
}

/// Performs a `multipart/related` PUT upload for `users.drafts.update`.
/// Because `PUT` is idempotent, it retries up to `MAX_RETRY_ATTEMPTS` on 408/429/5xx
/// or transient connection errors, and refreshes once on 401.
async fn put_upload_related(
    client: &GoogleClient,
    api: Api,
    path: &str,
    query: &[(&str, String)],
    metadata: &Value,
    media_content_type: &str,
    media_bytes: &[u8],
) -> Result<Value> {
    let url = client.endpoints().url(api, path);
    let mut token = client
        .auth()
        .access_token_at(&client.endpoints().oauth_token)
        .await?;

    let mut effective_query: Vec<(&str, String)> = query.to_vec();
    if !effective_query.iter().any(|(k, _)| *k == "uploadType") {
        effective_query.push(("uploadType", "multipart".to_string()));
    }

    let boundary = format!("gwmcp-related-{}", rand_hex(16));
    let meta_json = serde_json::to_string(metadata)
        .map_err(|e| Error::User(format!("Failed to serialize upload metadata: {e}")))?;

    let mut body = Vec::with_capacity(256 + meta_json.len() + media_bytes.len());
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(b"Content-Type: application/json; charset=UTF-8\r\n\r\n");
    body.extend_from_slice(meta_json.as_bytes());
    body.extend_from_slice(b"\r\n");
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(format!("Content-Type: {media_content_type}\r\n\r\n").as_bytes());
    body.extend_from_slice(media_bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

    let mut attempt = 0usize;
    let mut auth_refreshed = false;
    loop {
        let req = client
            .http()
            .put(&url)
            .timeout(UPLOAD_REQUEST_TIMEOUT)
            .bearer_auth(&token)
            .query(&effective_query)
            .header(
                reqwest::header::CONTENT_TYPE,
                format!("multipart/related; boundary={boundary}"),
            )
            .body(body.clone());

        match req.send().await {
            Ok(resp) => {
                let status = resp.status();
                if status.is_success() {
                    let text = resp
                        .text()
                        .await
                        .map_err(|e| Error::Io(std::io::Error::other(e)))?;
                    if text.trim().is_empty() {
                        return Ok(Value::Null);
                    }
                    return serde_json::from_str(&text).map_err(|e| Error::Api {
                        status: status.as_u16(),
                        message: format!("Invalid JSON response: {e}"),
                    });
                }
                let err_body = resp.text().await.unwrap_or_default();
                if status == StatusCode::UNAUTHORIZED
                    && !auth_refreshed
                    && client.auth().invalidate_access_token(&token).await
                {
                    auth_refreshed = true;
                    token = client
                        .auth()
                        .access_token_at(&client.endpoints().oauth_token)
                        .await?;
                    continue;
                }
                if is_retryable_status(status) && attempt + 1 < MAX_RETRY_ATTEMPTS {
                    tokio::time::sleep(backoff_duration(attempt)).await;
                    attempt += 1;
                    continue;
                }
                let message = extract_api_error_message(status, &err_body);
                return Err(Error::Api {
                    status: status.as_u16(),
                    message,
                });
            }
            Err(err) => {
                if is_retryable_reqwest_error(&err) && attempt + 1 < MAX_RETRY_ATTEMPTS {
                    tokio::time::sleep(backoff_duration(attempt)).await;
                    attempt += 1;
                    continue;
                }
                return Err(Error::Io(std::io::Error::other(err)));
            }
        }
    }
}

/// Permanently deletes a Gmail draft.
pub async fn delete_draft(ctx: &Ctx, args: Value) -> Result<String> {
    let args: DraftIdArgs = parse_args(args)?;
    validate_resource_id("draftId", &args.draft_id)?;

    let client = ctx.client().await?;
    eprintln!("Deleting Gmail draft {}", args.draft_id);

    let path = format!("users/me/drafts/{}", seg(&args.draft_id));
    client
        .send_json(Method::DELETE, Api::Gmail, &path, &[], None)
        .await
        .map_err(|err| {
            map_gmail_error(
                err,
                None,
                "Permission denied. Confirm the gmail.modify scope was granted.",
                Some(format!("Draft not found (ID: {}).", args.draft_id)),
                "Failed to delete draft",
            )
        })?;

    to_pretty_json(&DeleteDraftOutput {
        success: true,
        draft_id: &args.draft_id,
        message: format!("Draft {} permanently deleted.", args.draft_id),
    })
}

/// Fetches a single Gmail draft by ID with full headers, body, and attachment metadata.
pub async fn get_draft(ctx: &Ctx, args: Value) -> Result<String> {
    let args: DraftIdArgs = parse_args(args)?;
    validate_resource_id("draftId", &args.draft_id)?;

    let client = ctx.client().await?;
    eprintln!("Getting Gmail draft {}", args.draft_id);

    let path = format!("users/me/drafts/{}", seg(&args.draft_id));
    let query = [("format", "full".to_string())];
    let draft = client
        .get_json(Api::Gmail, &path, &query)
        .await
        .map_err(|err| {
            map_gmail_error(
                err,
                None,
                "Permission denied. Confirm the gmail.modify scope was granted.",
                Some(format!("Draft not found (ID: {}).", args.draft_id)),
                "Failed to get draft",
            )
        })?;

    let msg = draft.get("message");
    let headers = header_array(msg);
    let payload = msg.and_then(|m| m.get("payload"));
    let (text, html) = extract_message_body(payload);

    to_pretty_json(&GetDraftOutput {
        draft_id: opt_string(Some(&draft), "id"),
        message_id: opt_string(msg, "id"),
        thread_id: opt_string(msg, "threadId"),
        label_ids: string_array(msg.and_then(|m| m.get("labelIds"))),
        snippet: msg
            .and_then(|m| m.get("snippet"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        headers: DraftHeaderSummary {
            from: find_header_value(headers, "From"),
            to: find_header_value(headers, "To"),
            cc: find_header_value(headers, "Cc"),
            bcc: find_header_value(headers, "Bcc"),
            subject: find_header_value(headers, "Subject"),
            date: find_header_value(headers, "Date"),
        },
        body: MessageBody { text, html },
        attachments: collect_attachments(payload),
    })
}

/// Lists Gmail drafts for the authenticated user along with metadata headers.
pub async fn list_drafts(ctx: &Ctx, args: Value) -> Result<String> {
    let args: ListDraftsArgs = parse_args(args)?;
    if !(1..=100).contains(&args.max_results) {
        return Err(Error::User(
            "maxResults must be an integer between 1 and 100.".to_string(),
        ));
    }

    let client = ctx.client().await?;
    eprintln!("Listing Gmail drafts (max={})", args.max_results);

    let mut query = vec![("maxResults", args.max_results.to_string())];
    if let Some(ref q) = args.q {
        query.push(("q", q.clone()));
    }

    let map_list_err = |err: Error| {
        map_gmail_error(
            err,
            None,
            "Permission denied. Confirm the gmail.modify scope was granted.",
            None,
            "Failed to list drafts",
        )
    };

    let list_res = client
        .get_json(Api::Gmail, "users/me/drafts", &query)
        .await
        .map_err(map_list_err)?;

    let next_page_token = opt_string(Some(&list_res), "nextPageToken");
    let estimate = list_res.get("resultSizeEstimate").and_then(Value::as_u64);

    let draft_ids: Vec<&str> = list_res
        .get("drafts")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.get("id").and_then(Value::as_str))
                .collect()
        })
        .unwrap_or_default();

    for id in &draft_ids {
        validate_resource_id("draftId", id)?;
    }

    if draft_ids.is_empty() {
        return to_pretty_json(&ListDraftsOutput {
            drafts: Vec::new(),
            result_size_estimate: estimate.unwrap_or(0),
            next_page_token,
        });
    }

    let detail_query = [("format", "metadata".to_string())];
    let detailed = try_join_all(draft_ids.into_iter().map(|id| {
        let query = &detail_query;
        async move {
            let path = format!("users/me/drafts/{}", seg(id));
            client.get_json(Api::Gmail, &path, query).await
        }
    }))
    .await
    .map_err(map_list_err)?;

    let drafts: Vec<ListDraftItem> = detailed
        .iter()
        .map(|draft| {
            let msg = draft.get("message");
            let headers = header_array(msg);
            ListDraftItem {
                draft_id: opt_string(Some(draft), "id"),
                message_id: opt_string(msg, "id"),
                thread_id: opt_string(msg, "threadId"),
                snippet: msg
                    .and_then(|m| m.get("snippet"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                to: find_header_value(headers, "To"),
                cc: find_header_value(headers, "Cc"),
                subject: find_header_value(headers, "Subject"),
                date: find_header_value(headers, "Date"),
            }
        })
        .collect();

    let result_size_estimate = estimate.unwrap_or(drafts.len() as u64);
    to_pretty_json(&ListDraftsOutput {
        drafts,
        result_size_estimate,
        next_page_token,
    })
}

/// Sends an existing Gmail draft.
pub async fn send_draft(ctx: &Ctx, args: Value) -> Result<String> {
    let args: DraftIdArgs = parse_args(args)?;
    validate_resource_id("draftId", &args.draft_id)?;

    let client = ctx.client().await?;
    eprintln!("Sending Gmail draft {}", args.draft_id);

    let body = json!({ "id": args.draft_id });
    let response = client
        .send_json(
            Method::POST,
            Api::Gmail,
            "users/me/drafts/send",
            &[],
            Some(&body),
        )
        .await
        .map_err(|err| {
            map_gmail_error(
                err,
                Some((
                    "Gmail rejected the send: ",
                    ". Verify the draft has at least one recipient and a subject.",
                )),
                "Permission denied. The account does not have permission to send mail via this OAuth client.",
                Some(format!("Draft not found (ID: {}).", args.draft_id)),
                "Failed to send draft",
            )
        })?;

    let message_id = response.get("id").and_then(Value::as_str);
    let thread_id = response.get("threadId").and_then(Value::as_str);
    let id_display = message_id.unwrap_or("");

    to_pretty_json(&SendDraftOutput {
        success: true,
        draft_id: &args.draft_id,
        message_id,
        thread_id,
        label_ids: string_array(response.get("labelIds")),
        message: format!("Draft {} sent. Message ID: {id_display}.", args.draft_id),
    })
}

/// Replaces the contents of an existing Gmail draft (including attachments).
pub async fn update_draft(ctx: &Ctx, args: Value) -> Result<String> {
    update_draft_with_roots(ctx, args, None).await
}

async fn update_draft_with_roots(
    ctx: &Ctx,
    args: Value,
    roots_override: Option<&[PathBuf]>,
) -> Result<String> {
    let parsed: UpdateDraftArgs = parse_args(args)?;
    validate_resource_id("draftId", &parsed.draft_id)?;
    let to_list = parsed.to.into_vec()?;
    validate_no_header_crlf(
        &to_list,
        parsed.cc.as_deref(),
        parsed.bcc.as_deref(),
        &parsed.subject,
    )?;
    if let Some(reply_id) = parsed
        .reply_to_message_id
        .as_deref()
        .filter(|s| !s.is_empty())
    {
        validate_resource_id("replyToMessageId", reply_id)?;
    }

    let client = ctx.client().await?;
    eprintln!("Updating Gmail draft {}", parsed.draft_id);

    let draft_id_for_err = parsed.draft_id.clone();
    let result: Result<String> = async {
        let prepared = prepare_mime_request(
            client,
            PrepareMimeInput {
                draft_id: &parsed.draft_id,
                to_list,
                cc: parsed.cc.as_deref(),
                bcc: parsed.bcc.as_deref(),
                subject: &parsed.subject,
                body: &parsed.body,
                reply_to_message_id: parsed.reply_to_message_id.as_deref(),
                attachment_paths: parsed.attachments.as_deref(),
                roots_override,
            },
        )
        .await?;

        for att in &prepared.attachments {
            eprintln!("Attaching {} ({} bytes)", att.filename, att.size);
        }

        let path = format!("users/me/drafts/{}", seg(&parsed.draft_id));
        let request_body = json!({ "message": prepared.message });
        let response = match prepared.media_mime.as_deref() {
            Some(mime) => {
                let query = [("uploadType", "multipart".to_string())];
                put_upload_related(
                    client,
                    Api::GmailUpload,
                    &path,
                    &query,
                    &request_body,
                    "message/rfc822",
                    mime.as_bytes(),
                )
                .await?
            }
            None => {
                client
                    .send_json(Method::PUT, Api::Gmail, &path, &[], Some(&request_body))
                    .await?
            }
        };

        let resp_msg = response.get("message");
        to_pretty_json(&UpdateDraftOutput {
            success: true,
            draft_id: response.get("id").and_then(Value::as_str),
            message_id: resp_msg.and_then(|m| m.get("id")).and_then(Value::as_str),
            thread_id: resp_msg
                .and_then(|m| m.get("threadId"))
                .and_then(Value::as_str),
            to: &prepared.to_list,
            subject: &parsed.subject,
            attachments: prepared.attachments,
            message: format!("Draft {} updated.", parsed.draft_id),
        })
    }
    .await;

    result.map_err(|err| {
        map_gmail_error(
            err,
            Some(("Gmail rejected the draft update: ", "")),
            "Permission denied. Confirm the gmail.modify scope was granted.",
            Some(format!("Draft not found (ID: {draft_id_for_err}).")),
            "Failed to update draft",
        )
    })
}

/// Adds and/or removes labels on a Gmail message.
pub async fn modify_message_labels(ctx: &Ctx, args: Value) -> Result<String> {
    let args: ModifyMessageLabelsArgs = parse_args(args)?;
    validate_resource_id("messageId", &args.message_id)?;

    let has_add = args.add_label_ids.as_ref().is_some_and(|v| !v.is_empty());
    let has_remove = args
        .remove_label_ids
        .as_ref()
        .is_some_and(|v| !v.is_empty());
    if !has_add && !has_remove {
        return Err(Error::User(
            "Provide at least one of addLabelIds or removeLabelIds.".to_string(),
        ));
    }

    let client = ctx.client().await?;
    let add_log = args
        .add_label_ids
        .as_deref()
        .map(|v| v.join(","))
        .unwrap_or_else(|| "none".to_string());
    let remove_log = args
        .remove_label_ids
        .as_deref()
        .map(|v| v.join(","))
        .unwrap_or_else(|| "none".to_string());
    eprintln!(
        "Modifying labels on {} (add={}, remove={})",
        args.message_id, add_log, remove_log
    );

    let path = format!("users/me/messages/{}/modify", seg(&args.message_id));
    let req_body = serde_json::to_value(ModifyLabelsRequest {
        add_label_ids: args.add_label_ids.as_deref(),
        remove_label_ids: args.remove_label_ids.as_deref(),
    })
    .map_err(|e| Error::User(format!("Failed to serialize request: {e}")))?;

    let response = client
        .send_json(Method::POST, Api::Gmail, &path, &[], Some(&req_body))
        .await
        .map_err(|err| {
            map_gmail_error(
                err,
                Some((
                    "Gmail rejected the label change: ",
                    ". Some system labels (e.g. DRAFT, SENT) cannot be applied manually.",
                )),
                "Permission denied. Confirm the gmail.modify scope was granted.",
                Some(
                    "Gmail message or label not found. Verify messageId and label IDs (use listLabels)."
                        .to_string(),
                ),
                "Failed to modify labels",
            )
        })?;

    to_pretty_json(&MessageMutationOutput {
        success: true,
        id: response.get("id").and_then(Value::as_str),
        thread_id: response.get("threadId").and_then(Value::as_str),
        label_ids: string_array(response.get("labelIds")),
        message: format!("Labels updated on message {}.", args.message_id),
    })
}

/// Moves a Gmail message to Trash (reversible for 30 days).
pub async fn trash_message(ctx: &Ctx, args: Value) -> Result<String> {
    let args: TrashMessageArgs = parse_args(args)?;
    validate_resource_id("messageId", &args.message_id)?;

    let client = ctx.client().await?;
    eprintln!("Trashing Gmail message {}", args.message_id);

    let path = format!("users/me/messages/{}/trash", seg(&args.message_id));
    let response = client
        .send_json(Method::POST, Api::Gmail, &path, &[], None)
        .await
        .map_err(|err| {
            map_gmail_error(
                err,
                None,
                "Permission denied. Confirm the gmail.modify scope was granted.",
                Some(format!(
                    "Gmail message not found (ID: {}).",
                    args.message_id
                )),
                "Failed to trash message",
            )
        })?;

    to_pretty_json(&MessageMutationOutput {
        success: true,
        id: response.get("id").and_then(Value::as_str),
        thread_id: response.get("threadId").and_then(Value::as_str),
        label_ids: string_array(response.get("labelIds")),
        message: format!(
            "Message {} moved to Trash. Recoverable from the Trash folder in the Gmail UI.",
            args.message_id
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use crate::google::Endpoints;

    fn mock_ctx(server: &MockServer) -> Ctx {
        Ctx::with_token(Endpoints::mock(&server.uri()), "test-token")
    }

    fn b64url(s: &str) -> String {
        URL_SAFE_NO_PAD.encode(s.as_bytes())
    }

    #[tokio::test]
    async fn delete_draft_happy_path_and_errors() {
        let server = MockServer::start().await;
        let ctx = mock_ctx(&server);

        Mock::given(method("DELETE"))
            .and(path("/gmail/v1/users/me/drafts/r-draft-1"))
            .and(header("authorization", "Bearer test-token"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let out = delete_draft(&ctx, json!({ "draftId": "r-draft-1" }))
            .await
            .expect("delete_draft succeeds");
        let parsed: Value = serde_json::from_str(&out).expect("valid json");
        assert_eq!(
            parsed,
            json!({
                "success": true,
                "draftId": "r-draft-1",
                "message": "Draft r-draft-1 permanently deleted."
            })
        );

        server.reset().await;
        for (status, expected) in [
            (404u16, "Draft not found (ID: r-missing)."),
            (
                403u16,
                "Permission denied. Confirm the gmail.modify scope was granted.",
            ),
            (400u16, "Failed to delete draft: Invalid draftId"),
        ] {
            Mock::given(method("DELETE"))
                .and(path("/gmail/v1/users/me/drafts/r-missing"))
                .respond_with(ResponseTemplate::new(status).set_body_json(json!({
                    "error": { "message": "Invalid draftId" }
                })))
                .mount(&server)
                .await;

            let err = delete_draft(&ctx, json!({ "draftId": "r-missing" }))
                .await
                .unwrap_err();
            assert!(
                matches!(err, Error::User(ref m) if m == expected),
                "got {err:?}"
            );
            server.reset().await;
        }
    }

    #[tokio::test]
    async fn get_draft_happy_path_and_errors() {
        let server = MockServer::start().await;
        let ctx = mock_ctx(&server);

        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/drafts/d-100"))
            .and(query_param("format", "full"))
            .and(header("authorization", "Bearer test-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "d-100",
                "message": {
                    "id": "m-100",
                    "threadId": "t-100",
                    "labelIds": ["DRAFT"],
                    "snippet": "Draft snippet",
                    "payload": {
                        "mimeType": "multipart/mixed",
                        "headers": [
                            { "name": "From", "value": "sender@example.com" },
                            { "name": "To", "value": "alice@example.com" },
                            { "name": "Subject", "value": "Proposal" },
                            { "name": "Date", "value": "Mon, 1 Jan 2026 00:00:00 +0000" }
                        ],
                        "parts": [
                            { "mimeType": "text/plain", "body": { "data": b64url("Plain body") } },
                            { "mimeType": "text/html", "body": { "data": b64url("<p>HTML</p>") } },
                            {
                                "partId": "2",
                                "filename": "spec.pdf",
                                "mimeType": "application/pdf",
                                "body": { "size": 2048, "attachmentId": "att-1" }
                            }
                        ]
                    }
                }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let out = get_draft(&ctx, json!({ "draftId": "d-100" }))
            .await
            .expect("get_draft succeeds");
        let parsed: Value = serde_json::from_str(&out).expect("valid json");
        assert_eq!(parsed["draftId"], "d-100");
        assert_eq!(parsed["messageId"], "m-100");
        assert_eq!(parsed["threadId"], "t-100");
        assert_eq!(parsed["labelIds"], json!(["DRAFT"]));
        assert_eq!(parsed["snippet"], "Draft snippet");
        assert_eq!(parsed["headers"]["from"], "sender@example.com");
        assert_eq!(parsed["headers"]["to"], "alice@example.com");
        assert_eq!(parsed["headers"]["cc"], Value::Null);
        assert_eq!(parsed["headers"]["bcc"], Value::Null);
        assert_eq!(parsed["headers"]["subject"], "Proposal");
        assert_eq!(parsed["body"]["text"], "Plain body");
        assert_eq!(parsed["body"]["html"], "<p>HTML</p>");
        assert_eq!(
            parsed["attachments"],
            json!([{
                "partId": "2",
                "filename": "spec.pdf",
                "mimeType": "application/pdf",
                "size": 2048,
                "attachmentId": "att-1"
            }])
        );

        server.reset().await;
        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/drafts/d-missing"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "error": { "message": "Not found" }
            })))
            .mount(&server)
            .await;

        let err = get_draft(&ctx, json!({ "draftId": "d-missing" }))
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "Draft not found (ID: d-missing).");
    }

    #[tokio::test]
    async fn list_drafts_empty_populated_and_errors() {
        let server = MockServer::start().await;
        let ctx = mock_ctx(&server);

        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/drafts"))
            .and(query_param("maxResults", "25"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "resultSizeEstimate": 0
            })))
            .expect(1)
            .mount(&server)
            .await;

        let empty_out = list_drafts(&ctx, json!({}))
            .await
            .expect("empty list_drafts succeeds");
        let empty_val: Value = serde_json::from_str(&empty_out).expect("valid json");
        assert_eq!(
            empty_val,
            json!({
                "drafts": [],
                "resultSizeEstimate": 0,
                "nextPageToken": null
            })
        );

        server.reset().await;

        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/drafts"))
            .and(query_param("maxResults", "5"))
            .and(query_param("q", "subject:proposal"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "drafts": [{ "id": "d-1" }],
                "resultSizeEstimate": 1,
                "nextPageToken": "page-2"
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/drafts/d-1"))
            .and(query_param("format", "metadata"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "d-1",
                "message": {
                    "id": "m-1",
                    "threadId": "t-1",
                    "snippet": "Hello",
                    "payload": {
                        "headers": [
                            { "name": "To", "value": "bob@example.com" },
                            { "name": "Subject", "value": "Proposal" }
                        ]
                    }
                }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let out = list_drafts(&ctx, json!({ "maxResults": 5, "q": "subject:proposal" }))
            .await
            .expect("populated list_drafts succeeds");
        let val: Value = serde_json::from_str(&out).expect("valid json");
        assert_eq!(val["resultSizeEstimate"], 1);
        assert_eq!(val["nextPageToken"], "page-2");
        assert_eq!(val["drafts"][0]["draftId"], "d-1");
        assert_eq!(val["drafts"][0]["messageId"], "m-1");
        assert_eq!(val["drafts"][0]["threadId"], "t-1");
        assert_eq!(val["drafts"][0]["to"], "bob@example.com");
        assert_eq!(val["drafts"][0]["cc"], Value::Null);
        assert_eq!(val["drafts"][0]["subject"], "Proposal");
        assert_eq!(val["drafts"][0]["date"], Value::Null);

        server.reset().await;
        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/drafts"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": { "message": "Forbidden" }
            })))
            .mount(&server)
            .await;

        let err = list_drafts(&ctx, json!({})).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "Permission denied. Confirm the gmail.modify scope was granted."
        );
    }

    #[tokio::test]
    async fn send_draft_happy_path_and_errors() {
        let server = MockServer::start().await;
        let ctx = mock_ctx(&server);

        Mock::given(method("POST"))
            .and(path("/gmail/v1/users/me/drafts/send"))
            .and(header("authorization", "Bearer test-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "sent-1",
                "threadId": "thr-1",
                "labelIds": ["SENT"]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let out = send_draft(&ctx, json!({ "draftId": "d-send-1" }))
            .await
            .expect("send_draft succeeds");
        let parsed: Value = serde_json::from_str(&out).expect("valid json");
        assert_eq!(
            parsed,
            json!({
                "success": true,
                "draftId": "d-send-1",
                "messageId": "sent-1",
                "threadId": "thr-1",
                "labelIds": ["SENT"],
                "message": "Draft d-send-1 sent. Message ID: sent-1."
            })
        );

        let reqs = server.received_requests().await.expect("requests");
        assert_eq!(reqs.len(), 1);
        let req_body: Value = serde_json::from_slice(&reqs[0].body).expect("json body");
        assert_eq!(req_body, json!({ "id": "d-send-1" }));

        server.reset().await;
        for (status, expected_substr) in [
            (404u16, "Draft not found (ID: d-bad)."),
            (
                403u16,
                "Permission denied. The account does not have permission to send mail via this OAuth client.",
            ),
            (
                400u16,
                "Gmail rejected the send: Missing recipient. Verify the draft has at least one recipient and a subject.",
            ),
        ] {
            Mock::given(method("POST"))
                .and(path("/gmail/v1/users/me/drafts/send"))
                .respond_with(ResponseTemplate::new(status).set_body_json(json!({
                    "error": { "message": "Missing recipient" }
                })))
                .mount(&server)
                .await;

            let err = send_draft(&ctx, json!({ "draftId": "d-bad" }))
                .await
                .unwrap_err();
            assert_eq!(err.to_string(), expected_substr);
            server.reset().await;
        }
    }

    #[tokio::test]
    async fn update_draft_preserves_existing_thread_context_and_replaces_mime() {
        let server = MockServer::start().await;
        let ctx = mock_ctx(&server);

        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/drafts/d-upd-1"))
            .and(query_param("format", "metadata"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "d-upd-1",
                "message": {
                    "id": "m-old",
                    "threadId": "thr-existing",
                    "payload": {
                        "headers": [
                            { "name": "In-Reply-To", "value": "<orig@example.com>" },
                            { "name": "References", "value": "<root@example.com>\r\n <orig@example.com>" }
                        ]
                    }
                }
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("PUT"))
            .and(path("/gmail/v1/users/me/drafts/d-upd-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "d-upd-1",
                "message": {
                    "id": "m-new",
                    "threadId": "thr-existing"
                }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let out = update_draft(
            &ctx,
            json!({
                "draftId": "d-upd-1",
                "to": ["alice@example.com", "bob@example.com"],
                "cc": ["carol@example.com"],
                "subject": "Re: Thread",
                "body": "Updated body"
            }),
        )
        .await
        .expect("update_draft succeeds");

        let parsed: Value = serde_json::from_str(&out).expect("valid json");
        assert_eq!(
            parsed,
            json!({
                "success": true,
                "draftId": "d-upd-1",
                "messageId": "m-new",
                "threadId": "thr-existing",
                "to": ["alice@example.com", "bob@example.com"],
                "subject": "Re: Thread",
                "attachments": [],
                "message": "Draft d-upd-1 updated."
            })
        );

        let reqs = server.received_requests().await.expect("requests");
        assert_eq!(reqs.len(), 2);
        let put_body: Value = serde_json::from_slice(&reqs[1].body).expect("put json");
        assert_eq!(put_body["message"]["threadId"], "thr-existing");
        let raw_bytes = URL_SAFE_NO_PAD
            .decode(put_body["message"]["raw"].as_str().expect("raw"))
            .expect("base64url");
        let mime = String::from_utf8(raw_bytes).expect("utf8");
        assert!(mime.contains("To: alice@example.com, bob@example.com\r\n"));
        assert!(mime.contains("Cc: carol@example.com\r\n"));
        assert!(mime.contains("In-Reply-To: <orig@example.com>\r\n"));
        assert!(mime.contains("References: <root@example.com> <orig@example.com>\r\n"));
        assert!(mime.ends_with("\r\n\r\nUpdated body"));
    }

    #[tokio::test]
    async fn update_draft_with_reply_to_and_attachments_uses_put_multipart_related() {
        let tmp = TempDir::new().expect("temp dir");
        let root = std::fs::canonicalize(tmp.path()).expect("canonicalize temp dir");
        let file_path = root.join("report.txt");
        std::fs::write(&file_path, b"draft attachment").expect("write file");

        let server = MockServer::start().await;
        let ctx = mock_ctx(&server);

        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/messages/msg-orig"))
            .and(query_param("format", "metadata"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "msg-orig",
                "threadId": "thr-reply",
                "payload": {
                    "headers": [
                        { "name": "Message-Id", "value": "<m2@example.com>" },
                        { "name": "References", "value": "<m1@example.com>" }
                    ]
                }
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("PUT"))
            .and(path("/upload/gmail/v1/users/me/drafts/d-att"))
            .and(query_param("uploadType", "multipart"))
            .respond_with(ResponseTemplate::new(503).set_body_string("transient"))
            .up_to_n_times(1)
            .mount(&server)
            .await;

        Mock::given(method("PUT"))
            .and(path("/upload/gmail/v1/users/me/drafts/d-att"))
            .and(query_param("uploadType", "multipart"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "d-att",
                "message": {
                    "id": "m-att",
                    "threadId": "thr-reply"
                }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let out = update_draft_with_roots(
            &ctx,
            json!({
                "draftId": "d-att",
                "to": "alice@example.com",
                "subject": "Re: Attached",
                "body": "See attached.",
                "replyToMessageId": "msg-orig",
                "attachments": [file_path.to_string_lossy()]
            }),
            Some(&[root]),
        )
        .await
        .expect("update_draft with attachment succeeds");

        let parsed: Value = serde_json::from_str(&out).expect("valid json");
        assert_eq!(parsed["draftId"], "d-att");
        assert_eq!(parsed["threadId"], "thr-reply");
        assert_eq!(
            parsed["attachments"],
            json!([{
                "filename": "report.txt",
                "contentType": "text/plain",
                "size": 16
            }])
        );

        let reqs = server.received_requests().await.expect("requests");
        let put_req = reqs
            .iter()
            .find(|r| r.url.path() == "/upload/gmail/v1/users/me/drafts/d-att")
            .expect("upload request");
        assert_eq!(put_req.method, reqwest::Method::PUT);
        let ct = put_req
            .headers
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .expect("content-type");
        assert!(ct.starts_with("multipart/related; boundary=gwmcp-related-"));
        let body_str = String::from_utf8_lossy(&put_req.body);
        assert!(body_str.contains("application/json; charset=UTF-8"));
        assert!(body_str.contains(r#"{"message":{"threadId":"thr-reply"}}"#));
        assert!(body_str.contains("Content-Type: message/rfc822"));
        assert!(body_str.contains("In-Reply-To: <m2@example.com>"));
        assert!(body_str.contains("References: <m1@example.com> <m2@example.com>"));
        assert!(body_str.contains("ZHJhZnQgYXR0YWNobWVudA=="));
    }

    #[tokio::test]
    async fn modify_message_labels_happy_path_and_errors() {
        let server = MockServer::start().await;
        let ctx = mock_ctx(&server);

        Mock::given(method("POST"))
            .and(path("/gmail/v1/users/me/messages/msg-1/modify"))
            .and(header("authorization", "Bearer test-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "msg-1",
                "threadId": "thr-1",
                "labelIds": ["INBOX", "STARRED"]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let out = modify_message_labels(
            &ctx,
            json!({
                "messageId": "msg-1",
                "addLabelIds": ["STARRED"],
                "removeLabelIds": ["UNREAD"]
            }),
        )
        .await
        .expect("modify_message_labels succeeds");

        let parsed: Value = serde_json::from_str(&out).expect("valid json");
        assert_eq!(
            parsed,
            json!({
                "success": true,
                "id": "msg-1",
                "threadId": "thr-1",
                "labelIds": ["INBOX", "STARRED"],
                "message": "Labels updated on message msg-1."
            })
        );

        let reqs = server.received_requests().await.expect("requests");
        assert_eq!(reqs.len(), 1);
        let req_body: Value = serde_json::from_slice(&reqs[0].body).expect("json body");
        assert_eq!(
            req_body,
            json!({
                "addLabelIds": ["STARRED"],
                "removeLabelIds": ["UNREAD"]
            })
        );

        server.reset().await;
        for (status, expected) in [
            (
                404u16,
                "Gmail message or label not found. Verify messageId and label IDs (use listLabels).",
            ),
            (
                400u16,
                "Gmail rejected the label change: Invalid label. Some system labels (e.g. DRAFT, SENT) cannot be applied manually.",
            ),
            (
                403u16,
                "Permission denied. Confirm the gmail.modify scope was granted.",
            ),
        ] {
            Mock::given(method("POST"))
                .and(path("/gmail/v1/users/me/messages/msg-1/modify"))
                .respond_with(ResponseTemplate::new(status).set_body_json(json!({
                    "error": { "message": "Invalid label" }
                })))
                .mount(&server)
                .await;

            let err = modify_message_labels(
                &ctx,
                json!({
                    "messageId": "msg-1",
                    "addLabelIds": ["SENT"]
                }),
            )
            .await
            .unwrap_err();
            assert_eq!(err.to_string(), expected);
            server.reset().await;
        }
    }

    #[tokio::test]
    async fn trash_message_happy_path_and_errors() {
        let server = MockServer::start().await;
        let ctx = mock_ctx(&server);

        Mock::given(method("POST"))
            .and(path("/gmail/v1/users/me/messages/msg-trash/trash"))
            .and(header("authorization", "Bearer test-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "msg-trash",
                "threadId": "thr-trash",
                "labelIds": ["TRASH"]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let out = trash_message(&ctx, json!({ "messageId": "msg-trash" }))
            .await
            .expect("trash_message succeeds");
        let parsed: Value = serde_json::from_str(&out).expect("valid json");
        assert_eq!(
            parsed,
            json!({
                "success": true,
                "id": "msg-trash",
                "threadId": "thr-trash",
                "labelIds": ["TRASH"],
                "message": "Message msg-trash moved to Trash. Recoverable from the Trash folder in the Gmail UI."
            })
        );

        server.reset().await;
        Mock::given(method("POST"))
            .and(path("/gmail/v1/users/me/messages/msg-none/trash"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "error": { "message": "Not found" }
            })))
            .mount(&server)
            .await;

        let err = trash_message(&ctx, json!({ "messageId": "msg-none" }))
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "Gmail message not found (ID: msg-none).");

        server.reset().await;
        Mock::given(method("POST"))
            .and(path("/gmail/v1/users/me/messages/msg-denied/trash"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": { "message": "Forbidden" }
            })))
            .mount(&server)
            .await;

        let err = trash_message(&ctx, json!({ "messageId": "msg-denied" }))
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Permission denied. Confirm the gmail.modify scope was granted."
        );
    }

    #[tokio::test]
    async fn update_draft_maps_404_403_400_and_refreshes_401_on_upload() {
        for (status, expected) in [
            (404u16, "Draft not found (ID: d-err)."),
            (
                403u16,
                "Permission denied. Confirm the gmail.modify scope was granted.",
            ),
            (400u16, "Gmail rejected the draft update: Bad MIME"),
        ] {
            let server = MockServer::start().await;
            let ctx = mock_ctx(&server);

            Mock::given(method("GET"))
                .and(path("/gmail/v1/users/me/drafts/d-err"))
                .and(query_param("format", "metadata"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "id": "d-err",
                    "message": { "id": "m-err" }
                })))
                .mount(&server)
                .await;

            Mock::given(method("PUT"))
                .and(path("/gmail/v1/users/me/drafts/d-err"))
                .respond_with(ResponseTemplate::new(status).set_body_json(json!({
                    "error": { "message": "Bad MIME" }
                })))
                .mount(&server)
                .await;

            let err = update_draft(
                &ctx,
                json!({
                    "draftId": "d-err",
                    "to": "alice@example.com",
                    "subject": "Hi",
                    "body": "Body"
                }),
            )
            .await
            .unwrap_err();
            assert_eq!(err.to_string(), expected);
        }

        // Verify put_upload_related refreshes token once on 401 and succeeds.
        let tmp = TempDir::new().expect("temp dir");
        let root = std::fs::canonicalize(tmp.path()).expect("canonicalize root");
        let file_path = root.join("att.txt");
        std::fs::write(&file_path, b"abc").expect("write");

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "old-tok",
                "expires_in": 3600
            })))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "new-tok",
                "expires_in": 3600
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/drafts/d-401"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "d-401",
                "message": { "id": "m-401" }
            })))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/upload/gmail/v1/users/me/drafts/d-401"))
            .and(header("authorization", "Bearer old-tok"))
            .respond_with(ResponseTemplate::new(401).set_body_json(json!({
                "error": { "message": "Expired" }
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/upload/gmail/v1/users/me/drafts/d-401"))
            .and(header("authorization", "Bearer new-tok"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "d-401",
                "message": { "id": "m-401-new" }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let endpoints = Endpoints::mock(&server.uri());
        let auth = std::sync::Arc::new(crate::auth::Auth::from_refresh_credentials(
            "cid",
            "csec",
            "rt",
            endpoints.oauth_token.clone(),
        ));
        let cell = tokio::sync::OnceCell::new();
        let _ = cell.set(GoogleClient::new(auth, endpoints.clone()));
        let ctx = Ctx {
            client: cell,
            endpoints,
        };

        let out = update_draft_with_roots(
            &ctx,
            json!({
                "draftId": "d-401",
                "to": "alice@example.com",
                "subject": "Refresh",
                "body": "Body",
                "attachments": [file_path.to_string_lossy()]
            }),
            Some(&[root]),
        )
        .await
        .expect("401 refresh succeeds on put_upload_related");
        let parsed: Value = serde_json::from_str(&out).expect("valid json");
        assert_eq!(parsed["messageId"], "m-401-new");
    }

    #[tokio::test]
    async fn validation_rejects_bad_inputs_with_zero_api_calls() {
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
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);

        for bad in ["", ".", ".."] {
            assert!(matches!(
                delete_draft(&ctx, json!({ "draftId": bad }))
                    .await
                    .unwrap_err(),
                Error::User(_)
            ));
            assert!(matches!(
                get_draft(&ctx, json!({ "draftId": bad }))
                    .await
                    .unwrap_err(),
                Error::User(_)
            ));
            assert!(matches!(
                send_draft(&ctx, json!({ "draftId": bad }))
                    .await
                    .unwrap_err(),
                Error::User(_)
            ));
            assert!(matches!(
                update_draft(
                    &ctx,
                    json!({
                        "draftId": bad,
                        "to": "alice@example.com",
                        "subject": "Hi",
                        "body": "Body"
                    })
                )
                .await
                .unwrap_err(),
                Error::User(_)
            ));
            assert!(matches!(
                modify_message_labels(
                    &ctx,
                    json!({ "messageId": bad, "addLabelIds": ["STARRED"] })
                )
                .await
                .unwrap_err(),
                Error::User(_)
            ));
            assert!(matches!(
                trash_message(&ctx, json!({ "messageId": bad }))
                    .await
                    .unwrap_err(),
                Error::User(_)
            ));
        }

        // listDrafts maxResults bounds & unknown fields
        for bad_args in [
            json!({ "maxResults": 0 }),
            json!({ "maxResults": 101 }),
            json!({ "maxResults": 2.5 }),
            json!({ "extra": true }),
        ] {
            assert!(matches!(
                list_drafts(&ctx, bad_args).await.unwrap_err(),
                Error::User(_)
            ));
        }

        // modifyMessageLabels requires at least one non-empty label array
        for bad_args in [
            json!({ "messageId": "m1" }),
            json!({ "messageId": "m1", "addLabelIds": [], "removeLabelIds": [] }),
            json!({ "messageId": "m1", "addLabelIds": ["STARRED"], "extra": 1 }),
        ] {
            assert!(matches!(
                modify_message_labels(&ctx, bad_args).await.unwrap_err(),
                Error::User(_)
            ));
        }

        // updateDraft header CRLF, empty `to`, bad `replyToMessageId`, and outside attachment root
        let tmp = TempDir::new().expect("temp dir");
        let root = std::fs::canonicalize(tmp.path()).expect("canonicalize root");
        let outside = TempDir::new().expect("outside dir");
        let outside_file = outside.path().join("secret.txt");
        std::fs::write(&outside_file, b"nope").expect("write");

        for bad_args in [
            json!({
                "draftId": "d1",
                "to": [],
                "subject": "Hi",
                "body": "Body"
            }),
            json!({
                "draftId": "d1",
                "to": "alice@example.com",
                "subject": "Bad\r\nBcc: evil@example.com",
                "body": "Body"
            }),
            json!({
                "draftId": "d1",
                "to": "alice@example.com\nX-Inject: 1",
                "subject": "Hi",
                "body": "Body"
            }),
            json!({
                "draftId": "d1",
                "to": "alice@example.com",
                "subject": "Hi",
                "body": "Body",
                "replyToMessageId": ".."
            }),
            json!({
                "draftId": "d1",
                "to": "alice@example.com",
                "subject": "Hi",
                "body": "Body",
                "attachments": [outside_file.to_string_lossy()]
            }),
        ] {
            assert!(matches!(
                update_draft_with_roots(&ctx, bad_args, Some(std::slice::from_ref(&root)))
                    .await
                    .unwrap_err(),
                Error::User(_)
            ));
        }
    }
}
