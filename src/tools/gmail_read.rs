use std::collections::HashMap;
use std::sync::OnceLock;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use futures_util::future::{join_all, try_join_all};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::auth::Ctx;
use crate::error::{Error, Result};
use crate::google::Api;
use crate::util::{seg, truncate_utf16, u16len, validate_resource_id};

fn default_list_max_results() -> i64 {
    10
}

fn default_triage_max_results() -> i64 {
    20
}

fn default_body_excerpt_length() -> i64 {
    400
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ListMessagesArgs {
    #[serde(default = "default_list_max_results")]
    max_results: i64,
    q: Option<String>,
    label_ids: Option<Vec<String>>,
    #[serde(default)]
    include_spam_trash: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum MessageFormat {
    #[default]
    Full,
    Metadata,
    Minimal,
}

impl MessageFormat {
    fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Metadata => "metadata",
            Self::Minimal => "minimal",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct GetMessageArgs {
    message_id: String,
    #[serde(default)]
    format: MessageFormat,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListLabelsArgs {}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct TriageInboxArgs {
    #[serde(default = "default_triage_max_results")]
    max_results: i64,
    additional_query: Option<String>,
    #[serde(default = "default_body_excerpt_length")]
    body_excerpt_length: i64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ListMessageItem {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thread_id: Option<String>,
    label_ids: Vec<String>,
    snippet: String,
    from: Option<String>,
    to: Option<String>,
    subject: Option<String>,
    date: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ListMessagesOutput {
    messages: Vec<ListMessageItem>,
    result_size_estimate: u64,
    next_page_token: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct MessageBase {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thread_id: Option<String>,
    label_ids: Vec<String>,
    snippet: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    history_id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    internal_date: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    size_estimate: Option<Value>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct HeaderSummary {
    from: Option<String>,
    to: Option<String>,
    cc: Option<String>,
    bcc: Option<String>,
    subject: Option<String>,
    date: Option<String>,
    message_id_header: Option<String>,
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
struct GetMessageMetadataOutput {
    #[serde(flatten)]
    base: MessageBase,
    headers: HeaderSummary,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct GetMessageFullOutput {
    #[serde(flatten)]
    base: MessageBase,
    headers: HeaderSummary,
    body: MessageBody,
    attachments: Vec<AttachmentMeta>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct LabelInfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    r#type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message_list_visibility: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    label_list_visibility: Option<String>,
}

#[derive(Debug, Serialize)]
struct ListLabelsOutput {
    labels: Vec<LabelInfo>,
    count: usize,
}

#[derive(Debug, Serialize)]
struct TopSender {
    from: String,
    count: usize,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct TriageSummary {
    total_unread: u64,
    fetched: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    failed_fetches: Option<usize>,
    top_senders: Vec<TopSender>,
    newsletter_count: usize,
    meeting_reference_count: usize,
    question_count: usize,
    action_requested_count: usize,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct TriageMessage {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thread_id: Option<String>,
    from: Option<String>,
    domain: Option<String>,
    to: Option<String>,
    subject: String,
    date: Option<String>,
    snippet: String,
    body_excerpt: String,
    labels: Vec<String>,
    is_newsletter: bool,
    contains_meeting_reference: bool,
    contains_question: bool,
    action_requested: bool,
}

#[derive(Debug, Serialize)]
struct TriageInboxOutput {
    summary: TriageSummary,
    messages: Vec<TriageMessage>,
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

fn api_error_message(err: &Error) -> String {
    match err {
        Error::Api { message, .. } if !message.is_empty() => message.clone(),
        Error::Api { .. } => "Unknown error".to_string(),
        _ => err.to_string(),
    }
}

fn map_gmail_error(
    err: Error,
    msg_401: Option<&str>,
    msg_403: &str,
    msg_404: Option<String>,
    fallback_prefix: &str,
) -> Error {
    if matches!(err, Error::User(_) | Error::Auth(_)) {
        return err;
    }
    match (err.code(), msg_401, msg_404) {
        (Some(401), Some(msg), _) => Error::User(msg.to_string()),
        (Some(403), _, _) => Error::User(msg_403.to_string()),
        (Some(404), _, Some(msg)) => Error::User(msg),
        _ => Error::User(format!("{fallback_prefix}: {}", api_error_message(&err))),
    }
}

fn extract_message_ids(list_res: &Value) -> Vec<&str> {
    list_res
        .get("messages")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.get("id").and_then(Value::as_str))
                .collect()
        })
        .unwrap_or_default()
}

fn header_array(msg: &Value) -> Option<&[Value]> {
    msg.get("payload")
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

fn opt_string(val: &Value, key: &str) -> Option<String> {
    val.get(key).and_then(Value::as_str).map(str::to_string)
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
            part_id: opt_string(part, "partId"),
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

fn extract_domain(from_header: Option<&str>) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let header = from_header.filter(|s| !s.is_empty())?;
    let re = RE.get_or_init(|| {
        Regex::new(r"<?([^@<>\s]+)@([^>\s]+)>?").expect("valid email domain regex")
    });
    re.captures(header)
        .and_then(|caps| caps.get(2))
        .map(|m| m.as_str().to_lowercase())
}

fn extract_text_body(payload: Option<&Value>) -> String {
    static HTML_STRIP_RE: OnceLock<Regex> = OnceLock::new();
    let (text, html) = extract_message_body(payload);
    if !text.is_empty() {
        return text;
    }
    let re = HTML_STRIP_RE.get_or_init(|| {
        Regex::new(r"<style[\s\S]*?</style>|<script[\s\S]*?</script>|<[^>]+>")
            .expect("valid HTML strip regex")
    });
    re.replace_all(&html, " ").into_owned()
}

fn truncate_excerpt(text: &str, max_u16: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if (u16len(&collapsed) as usize) <= max_u16 {
        return collapsed;
    }
    let prefix = truncate_utf16(&collapsed, max_u16);
    format!("{prefix}…")
}

fn meeting_keyword_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // "reschedul" is intentionally truncated to catch both "reschedule" and "rescheduling".
        Regex::new(
            r"(?i)\b(?:meeting|call|invite|invitation|calendar|schedule|reschedul|zoom|google meet|teams)\b",
        )
        .expect("valid meeting keyword regex")
    })
}

fn action_keyword_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(?:please|could you|can you|let me know|need|review|approve|sign|deadline|by (?:mon|tue|wed|thu|fri|sat|sun|today|tomorrow|next week|eod|cob))\b",
        )
        .expect("valid action keyword regex")
    })
}

pub async fn list_messages(ctx: &Ctx, args: Value) -> Result<String> {
    let args: ListMessagesArgs = parse_args(args)?;
    if !(1..=100).contains(&args.max_results) {
        return Err(Error::User(
            "maxResults must be an integer between 1 and 100.".to_string(),
        ));
    }

    let client = ctx.client().await?;
    let mut query: Vec<(&str, String)> = vec![
        ("maxResults", args.max_results.to_string()),
        ("includeSpamTrash", args.include_spam_trash.to_string()),
    ];
    if let Some(ref q) = args.q {
        query.push(("q", q.clone()));
    }
    if let Some(ref label_ids) = args.label_ids {
        for label_id in label_ids {
            query.push(("labelIds", label_id.clone()));
        }
    }

    let list_res = client
        .get_json(Api::Gmail, "users/me/messages", &query)
        .await
        .map_err(|err| {
            map_gmail_error(
                err,
                Some("Gmail authorization failed. Re-authorize the MCP server (scopes may have changed)."),
                "Permission denied. Confirm the Gmail API is enabled and the gmail.modify scope was granted during consent.",
                None,
                "Failed to list Gmail messages",
            )
        })?;

    let ids = extract_message_ids(&list_res);

    let next_page_token = opt_string(&list_res, "nextPageToken");
    let estimate = list_res.get("resultSizeEstimate").and_then(Value::as_u64);

    if ids.is_empty() {
        return to_pretty_json(&ListMessagesOutput {
            messages: Vec::new(),
            result_size_estimate: estimate.unwrap_or(0),
            next_page_token,
        });
    }

    let detail_query: Vec<(&str, String)> = vec![
        ("format", "metadata".to_string()),
        ("metadataHeaders", "From".to_string()),
        ("metadataHeaders", "To".to_string()),
        ("metadataHeaders", "Subject".to_string()),
        ("metadataHeaders", "Date".to_string()),
    ];

    let detailed = try_join_all(ids.into_iter().map(|id| {
        let query = &detail_query;
        async move {
            let path = format!("users/me/messages/{}", seg(id));
            client.get_json(Api::Gmail, &path, query).await
        }
    }))
    .await
    .map_err(|err| {
        map_gmail_error(
            err,
            Some("Gmail authorization failed. Re-authorize the MCP server (scopes may have changed)."),
            "Permission denied. Confirm the Gmail API is enabled and the gmail.modify scope was granted during consent.",
            None,
            "Failed to list Gmail messages",
        )
    })?;

    let messages: Vec<ListMessageItem> = detailed
        .iter()
        .map(|msg| {
            let headers = header_array(msg);
            ListMessageItem {
                id: opt_string(msg, "id"),
                thread_id: opt_string(msg, "threadId"),
                label_ids: string_array(msg.get("labelIds")),
                snippet: msg
                    .get("snippet")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                from: find_header_value(headers, "From"),
                to: find_header_value(headers, "To"),
                subject: find_header_value(headers, "Subject"),
                date: find_header_value(headers, "Date"),
            }
        })
        .collect();

    let result_size_estimate = estimate.unwrap_or(messages.len() as u64);
    to_pretty_json(&ListMessagesOutput {
        messages,
        result_size_estimate,
        next_page_token,
    })
}

pub async fn get_message(ctx: &Ctx, args: Value) -> Result<String> {
    let args: GetMessageArgs = parse_args(args)?;
    validate_resource_id("messageId", &args.message_id)?;

    let client = ctx.client().await?;
    let path = format!("users/me/messages/{}", seg(&args.message_id));
    let query = [("format", args.format.as_str().to_string())];

    let msg = client
        .get_json(Api::Gmail, &path, &query)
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
                "Failed to get Gmail message",
            )
        })?;

    let base = MessageBase {
        id: opt_string(&msg, "id"),
        thread_id: opt_string(&msg, "threadId"),
        label_ids: string_array(msg.get("labelIds")),
        snippet: msg
            .get("snippet")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        history_id: msg.get("historyId").cloned(),
        internal_date: msg.get("internalDate").cloned(),
        size_estimate: msg.get("sizeEstimate").cloned(),
    };

    if args.format == MessageFormat::Minimal {
        return to_pretty_json(&base);
    }

    let headers = header_array(&msg);
    let header_summary = HeaderSummary {
        from: find_header_value(headers, "From"),
        to: find_header_value(headers, "To"),
        cc: find_header_value(headers, "Cc"),
        bcc: find_header_value(headers, "Bcc"),
        subject: find_header_value(headers, "Subject"),
        date: find_header_value(headers, "Date"),
        message_id_header: find_header_value(headers, "Message-Id"),
    };

    if args.format == MessageFormat::Metadata {
        return to_pretty_json(&GetMessageMetadataOutput {
            base,
            headers: header_summary,
        });
    }

    let payload = msg.get("payload");
    let (text, html) = extract_message_body(payload);
    let attachments = collect_attachments(payload);

    to_pretty_json(&GetMessageFullOutput {
        base,
        headers: header_summary,
        body: MessageBody { text, html },
        attachments,
    })
}

pub async fn list_labels(ctx: &Ctx, args: Value) -> Result<String> {
    let _: ListLabelsArgs = parse_args(args)?;

    let client = ctx.client().await?;
    let response = client
        .get_json(Api::Gmail, "users/me/labels", &[])
        .await
        .map_err(|err| {
            map_gmail_error(
                err,
                None,
                "Permission denied. Confirm the gmail.modify scope was granted.",
                None,
                "Failed to list Gmail labels",
            )
        })?;

    let labels: Vec<LabelInfo> = response
        .get("labels")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|label| LabelInfo {
                    id: opt_string(label, "id"),
                    name: opt_string(label, "name"),
                    r#type: opt_string(label, "type"),
                    message_list_visibility: opt_string(label, "messageListVisibility"),
                    label_list_visibility: opt_string(label, "labelListVisibility"),
                })
                .collect()
        })
        .unwrap_or_default();

    let count = labels.len();
    to_pretty_json(&ListLabelsOutput { labels, count })
}

pub async fn triage_inbox(ctx: &Ctx, args: Value) -> Result<String> {
    let args: TriageInboxArgs = parse_args(args)?;
    if !(1..=50).contains(&args.max_results) {
        return Err(Error::User(
            "maxResults must be an integer between 1 and 50.".to_string(),
        ));
    }
    if !(0..=2000).contains(&args.body_excerpt_length) {
        return Err(Error::User(
            "bodyExcerptLength must be an integer between 0 and 2000.".to_string(),
        ));
    }

    let client = ctx.client().await?;
    let query_str = match args.additional_query.as_deref() {
        Some(extra) if !extra.is_empty() => format!("is:unread {extra}"),
        _ => "is:unread".to_string(),
    };
    let list_query = [
        ("maxResults", args.max_results.to_string()),
        ("q", query_str),
    ];

    let list_res = client
        .get_json(Api::Gmail, "users/me/messages", &list_query)
        .await
        .map_err(|err| {
            map_gmail_error(
                err,
                Some("Gmail authorization failed. Re-authorize to grant the gmail.modify scope."),
                "Permission denied. Confirm the gmail.modify scope was granted.",
                None,
                "Failed to triage inbox",
            )
        })?;

    let total_unread = list_res
        .get("resultSizeEstimate")
        .and_then(Value::as_u64)
        .unwrap_or(0);

    let ids = extract_message_ids(&list_res);

    if ids.is_empty() {
        return to_pretty_json(&TriageInboxOutput {
            summary: TriageSummary {
                total_unread,
                fetched: 0,
                failed_fetches: None,
                top_senders: Vec::new(),
                newsletter_count: 0,
                meeting_reference_count: 0,
                question_count: 0,
                action_requested_count: 0,
            },
            messages: Vec::new(),
        });
    }

    // Equivalent to Promise.allSettled so a single failed fetch doesn't abort triage.
    let full_query = [("format", "full".to_string())];
    let settled = join_all(ids.into_iter().map(|id| {
        let query = &full_query;
        async move {
            let path = format!("users/me/messages/{}", seg(id));
            client.get_json(Api::Gmail, &path, query).await
        }
    }))
    .await;

    let mut failed_fetches = 0usize;
    let mut detailed = Vec::with_capacity(settled.len());
    for res in settled {
        match res {
            Ok(msg) => detailed.push(msg),
            Err(_) => failed_fetches += 1,
        }
    }

    let meeting_re = meeting_keyword_regex();
    let action_re = action_keyword_regex();
    let excerpt_len = args.body_excerpt_length as usize;

    let messages: Vec<TriageMessage> = detailed
        .iter()
        .map(|msg| {
            let headers = header_array(msg);
            let from = find_header_value(headers, "From");
            let domain = extract_domain(from.as_deref());
            let subject =
                find_header_value(headers, "Subject").unwrap_or_else(|| "(no subject)".to_string());
            let has_unsubscribe = find_header_value(headers, "List-Unsubscribe").is_some()
                || find_header_value(headers, "List-Id").is_some();

            let payload = msg.get("payload");
            let text = if excerpt_len > 0 {
                extract_text_body(payload)
            } else {
                String::new()
            };
            let body_excerpt = if excerpt_len > 0 {
                truncate_excerpt(&text, excerpt_len)
            } else {
                String::new()
            };

            let search_surface = format!("{subject} {text}");
            TriageMessage {
                id: opt_string(msg, "id"),
                thread_id: opt_string(msg, "threadId"),
                from,
                domain,
                to: find_header_value(headers, "To"),
                subject,
                date: find_header_value(headers, "Date"),
                snippet: msg
                    .get("snippet")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                body_excerpt,
                labels: string_array(msg.get("labelIds")),
                is_newsletter: has_unsubscribe,
                contains_meeting_reference: meeting_re.is_match(&search_surface),
                contains_question: search_surface.contains('?'),
                action_requested: action_re.is_match(&search_surface),
            }
        })
        .collect();

    // Preserve first-seen insertion order on ties, matching JS Map + Array.prototype.sort.
    let mut sender_counts: Vec<(String, usize)> = Vec::new();
    let mut sender_idx: HashMap<String, usize> = HashMap::new();
    for m in &messages {
        if let Some(ref from) = m.from {
            if let Some(&idx) = sender_idx.get(from) {
                sender_counts[idx].1 += 1;
            } else {
                let idx = sender_counts.len();
                sender_idx.insert(from.clone(), idx);
                sender_counts.push((from.clone(), 1));
            }
        }
    }
    sender_counts.sort_by_key(|entry| std::cmp::Reverse(entry.1));
    sender_counts.truncate(5);
    let top_senders = sender_counts
        .into_iter()
        .map(|(from, count)| TopSender { from, count })
        .collect();

    let newsletter_count = messages.iter().filter(|m| m.is_newsletter).count();
    let meeting_reference_count = messages
        .iter()
        .filter(|m| m.contains_meeting_reference)
        .count();
    let question_count = messages.iter().filter(|m| m.contains_question).count();
    let action_requested_count = messages.iter().filter(|m| m.action_requested).count();

    let summary = TriageSummary {
        total_unread,
        fetched: messages.len(),
        failed_fetches: Some(failed_fetches),
        top_senders,
        newsletter_count,
        meeting_reference_count,
        question_count,
        action_requested_count,
    };

    to_pretty_json(&TriageInboxOutput { summary, messages })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::google::Endpoints;
    use serde_json::json;
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn b64url(s: &str) -> String {
        URL_SAFE_NO_PAD.encode(s.as_bytes())
    }

    fn mock_ctx(server: &MockServer) -> Ctx {
        Ctx::with_token(Endpoints::mock(&server.uri()), "test-token")
    }

    #[test]
    fn test_find_header_value_case_insensitive() {
        let headers = vec![
            json!({ "name": "From", "value": "alice@example.com" }),
            json!({ "name": "List-Unsubscribe", "value": "<mailto:unsub@example.com>" }),
        ];
        assert_eq!(
            find_header_value(Some(&headers), "from"),
            Some("alice@example.com".to_string())
        );
        assert_eq!(
            find_header_value(Some(&headers), "LIST-UNSUBSCRIBE"),
            Some("<mailto:unsub@example.com>".to_string())
        );
        assert_eq!(find_header_value(Some(&headers), "Subject"), None);
        assert_eq!(find_header_value(None, "From"), None);
    }

    #[test]
    fn test_decode_base64url_and_unicode() {
        let sample = "Café résumé — 日本語 🚀";
        let encoded = b64url(sample);
        assert_eq!(decode_base64url(&encoded), sample);
        assert_eq!(decode_base64url(&format!("{encoded}==")), sample);
        assert_eq!(decode_base64url(""), "");
    }

    #[test]
    fn test_extract_message_body_and_attachments() {
        let payload = json!({
            "mimeType": "multipart/mixed",
            "parts": [
                {
                    "mimeType": "multipart/alternative",
                    "parts": [
                        { "mimeType": "text/plain", "body": { "data": b64url("Hello ") } },
                        { "mimeType": "text/html", "body": { "data": b64url("<p>Hello</p>") } }
                    ]
                },
                {
                    "partId": "2",
                    "filename": "report.pdf",
                    "mimeType": "application/pdf",
                    "body": { "size": 1234, "attachmentId": "att-1" }
                },
                {
                    "partId": "3",
                    "filename": "",
                    "mimeType": "text/plain",
                    "body": { "data": b64url("world") }
                }
            ]
        });

        let (text, html) = extract_message_body(Some(&payload));
        assert_eq!(text, "Hello world");
        assert_eq!(html, "<p>Hello</p>");

        let attachments = collect_attachments(Some(&payload));
        assert_eq!(attachments.len(), 1);
        assert_eq!(attachments[0].filename, "report.pdf");
        assert_eq!(attachments[0].mime_type, "application/pdf");
        assert_eq!(attachments[0].size, 1234);
        assert_eq!(attachments[0].attachment_id.as_deref(), Some("att-1"));
        assert_eq!(attachments[0].part_id.as_deref(), Some("2"));
    }

    #[test]
    fn test_extract_domain() {
        assert_eq!(
            extract_domain(Some("Alice Example <alice@Example.COM>")),
            Some("example.com".to_string())
        );
        assert_eq!(
            extract_domain(Some("bob@sub.example.com")),
            Some("sub.example.com".to_string())
        );
        assert_eq!(extract_domain(Some("no-email-here")), None);
        assert_eq!(extract_domain(None), None);
    }

    #[test]
    fn test_truncate_excerpt_utf16_safe() {
        assert_eq!(truncate_excerpt("  hello \n\t world  ", 20), "hello world");
        assert_eq!(truncate_excerpt("hello world", 5), "hello…");
        // Emoji takes 2 UTF-16 code units; max_u16=1 must not split surrogate pair.
        assert_eq!(truncate_excerpt("😀abc", 1), "…");
        assert_eq!(truncate_excerpt("😀abc", 2), "😀…");
        assert_eq!(truncate_excerpt("日本語テスト", 3), "日本語…");
    }

    #[test]
    fn test_triage_regexes() {
        let m = meeting_keyword_regex();
        assert!(m.is_match("Rescheduling our Google Meet"));
        assert!(m.is_match("Zoom call tomorrow"));
        assert!(!m.is_match("Monthly invoice attached"));

        let a = action_keyword_regex();
        assert!(a.is_match("Could you please review by EOD?"));
        assert!(a.is_match("Deadline by tomorrow"));
        assert!(!a.is_match("Weekly digest"));
    }

    #[tokio::test]
    async fn test_input_validation() {
        let server = MockServer::start().await;
        let ctx = mock_ctx(&server);

        assert!(list_messages(&ctx, json!({ "unknown": true }))
            .await
            .is_err());
        assert!(list_messages(&ctx, json!({ "maxResults": 0 }))
            .await
            .is_err());
        assert!(list_messages(&ctx, json!({ "maxResults": 101 }))
            .await
            .is_err());
        assert!(list_messages(&ctx, json!({ "maxResults": 5.5 }))
            .await
            .is_err());

        assert!(get_message(&ctx, json!({})).await.is_err());
        assert!(get_message(&ctx, json!({ "messageId": "" })).await.is_err());
        assert!(
            get_message(&ctx, json!({ "messageId": "1", "format": "raw" }))
                .await
                .is_err()
        );
        assert!(get_message(&ctx, json!({ "messageId": "1", "extra": 1 }))
            .await
            .is_err());

        assert!(list_labels(&ctx, json!({ "extra": 1 })).await.is_err());

        assert!(triage_inbox(&ctx, json!({ "maxResults": 0 }))
            .await
            .is_err());
        assert!(triage_inbox(&ctx, json!({ "maxResults": 51 }))
            .await
            .is_err());
        assert!(triage_inbox(&ctx, json!({ "bodyExcerptLength": -1 }))
            .await
            .is_err());
        assert!(triage_inbox(&ctx, json!({ "bodyExcerptLength": 2001 }))
            .await
            .is_err());
        assert!(triage_inbox(&ctx, json!({ "unknown": "x" })).await.is_err());
    }

    #[tokio::test]
    async fn test_list_messages_empty_and_populated() {
        let server = MockServer::start().await;
        let ctx = mock_ctx(&server);

        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/messages"))
            .and(header("authorization", "Bearer test-token"))
            .and(query_param("maxResults", "10"))
            .and(query_param("includeSpamTrash", "false"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "resultSizeEstimate": 0
            })))
            .expect(1)
            .mount(&server)
            .await;

        let empty_out = list_messages(&ctx, json!({})).await.unwrap();
        let empty_val: Value = serde_json::from_str(&empty_out).unwrap();
        assert_eq!(
            empty_val,
            json!({
                "messages": [],
                "resultSizeEstimate": 0,
                "nextPageToken": null
            })
        );

        server.reset().await;

        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/messages"))
            .and(query_param("maxResults", "5"))
            .and(query_param("includeSpamTrash", "true"))
            .and(query_param("q", "from:alice@example.com"))
            .and(query_param("labelIds", "INBOX"))
            .and(query_param("labelIds", "STARRED"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "messages": [{ "id": "m1", "threadId": "t1" }],
                "resultSizeEstimate": 1,
                "nextPageToken": "tok-2"
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/messages/m1"))
            .and(query_param("format", "metadata"))
            .and(query_param("metadataHeaders", "From"))
            .and(query_param("metadataHeaders", "To"))
            .and(query_param("metadataHeaders", "Subject"))
            .and(query_param("metadataHeaders", "Date"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "m1",
                "threadId": "t1",
                "labelIds": ["INBOX", "STARRED"],
                "snippet": "Quick hello",
                "payload": {
                    "headers": [
                        { "name": "From", "value": "alice@example.com" },
                        { "name": "Subject", "value": "Hello" }
                    ]
                }
            })))
            .mount(&server)
            .await;

        let out = list_messages(
            &ctx,
            json!({
                "maxResults": 5,
                "q": "from:alice@example.com",
                "labelIds": ["INBOX", "STARRED"],
                "includeSpamTrash": true
            }),
        )
        .await
        .unwrap();
        let val: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(val["resultSizeEstimate"], 1);
        assert_eq!(val["nextPageToken"], "tok-2");
        assert_eq!(val["messages"][0]["from"], "alice@example.com");
        assert_eq!(val["messages"][0]["to"], Value::Null);
        assert_eq!(val["messages"][0]["subject"], "Hello");
        assert_eq!(val["messages"][0]["date"], Value::Null);
    }

    #[tokio::test]
    async fn test_get_message_formats_and_errors() {
        let server = MockServer::start().await;
        let ctx = mock_ctx(&server);

        let full_msg = json!({
            "id": "msg-1",
            "threadId": "thr-1",
            "labelIds": ["INBOX"],
            "snippet": "Hi",
            "historyId": "99",
            "internalDate": "1700000000000",
            "sizeEstimate": 512,
            "payload": {
                "mimeType": "multipart/mixed",
                "headers": [
                    { "name": "From", "value": "alice@example.com" },
                    { "name": "To", "value": "bob@example.com" },
                    { "name": "Subject", "value": "Status" },
                    { "name": "Message-Id", "value": "<m1@example.com>" }
                ],
                "parts": [
                    { "mimeType": "text/plain", "body": { "data": b64url("Plain body") } },
                    { "mimeType": "text/html", "body": { "data": b64url("<b>HTML</b>") } },
                    {
                        "partId": "2",
                        "filename": "notes.txt",
                        "mimeType": "text/plain",
                        "body": { "size": 10, "attachmentId": "att-9" }
                    }
                ]
            }
        });

        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/messages/msg-1"))
            .and(query_param("format", "full"))
            .respond_with(ResponseTemplate::new(200).set_body_json(full_msg.clone()))
            .mount(&server)
            .await;

        let out_full: Value = serde_json::from_str(
            &get_message(&ctx, json!({ "messageId": "msg-1" }))
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(out_full["body"]["text"], "Plain body");
        assert_eq!(out_full["body"]["html"], "<b>HTML</b>");
        assert_eq!(out_full["headers"]["cc"], Value::Null);
        assert_eq!(out_full["headers"]["messageIdHeader"], "<m1@example.com>");
        assert_eq!(out_full["attachments"][0]["filename"], "notes.txt");

        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/messages/msg-1"))
            .and(query_param("format", "metadata"))
            .respond_with(ResponseTemplate::new(200).set_body_json(full_msg.clone()))
            .mount(&server)
            .await;

        let out_meta: Value = serde_json::from_str(
            &get_message(&ctx, json!({ "messageId": "msg-1", "format": "metadata" }))
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(out_meta.get("headers").is_some());
        assert!(out_meta.get("body").is_none());
        assert!(out_meta.get("attachments").is_none());

        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/messages/msg-1"))
            .and(query_param("format", "minimal"))
            .respond_with(ResponseTemplate::new(200).set_body_json(full_msg))
            .mount(&server)
            .await;

        let out_min: Value = serde_json::from_str(
            &get_message(&ctx, json!({ "messageId": "msg-1", "format": "minimal" }))
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(out_min.get("headers").is_none());
        assert_eq!(out_min["sizeEstimate"], 512);

        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/messages/missing"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "error": { "code": 404, "message": "Requested entity was not found." }
            })))
            .mount(&server)
            .await;

        let err = get_message(&ctx, json!({ "messageId": "missing" }))
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "Gmail message not found (ID: missing).");
    }

    #[tokio::test]
    async fn test_list_labels_and_403() {
        let server = MockServer::start().await;
        let ctx = mock_ctx(&server);

        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/labels"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "labels": [
                    { "id": "INBOX", "name": "INBOX", "type": "system" },
                    {
                        "id": "Label_1",
                        "name": "Projects",
                        "type": "user",
                        "messageListVisibility": "show",
                        "labelListVisibility": "labelShow"
                    }
                ]
            })))
            .mount(&server)
            .await;

        let out: Value =
            serde_json::from_str(&list_labels(&ctx, json!({})).await.unwrap()).unwrap();
        assert_eq!(out["count"], 2);
        assert!(out["labels"][0].get("messageListVisibility").is_none());
        assert_eq!(out["labels"][1]["labelListVisibility"], "labelShow");

        server.reset().await;
        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/labels"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": { "code": 403, "message": "Forbidden" }
            })))
            .mount(&server)
            .await;

        let err = list_labels(&ctx, json!({})).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "Permission denied. Confirm the gmail.modify scope was granted."
        );
    }

    #[tokio::test]
    async fn test_triage_inbox_empty_and_partial_settled() {
        let server = MockServer::start().await;
        let ctx = mock_ctx(&server);

        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/messages"))
            .and(query_param("maxResults", "20"))
            .and(query_param("q", "is:unread"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "resultSizeEstimate": 0
            })))
            .mount(&server)
            .await;

        let empty_out: Value =
            serde_json::from_str(&triage_inbox(&ctx, json!({})).await.unwrap()).unwrap();
        assert_eq!(empty_out["summary"]["fetched"], 0);
        assert!(empty_out["summary"].get("failedFetches").is_none());

        server.reset().await;

        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/messages"))
            .and(query_param("maxResults", "10"))
            .and(query_param("q", "is:unread newer_than:2d"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "messages": [
                    { "id": "u1" },
                    { "id": "u2" },
                    { "id": "u3" }
                ],
                "resultSizeEstimate": 42
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/messages/u1"))
            .and(query_param("format", "full"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "u1",
                "threadId": "t1",
                "labelIds": ["UNREAD", "INBOX"],
                "snippet": "Meeting tomorrow",
                "payload": {
                    "headers": [
                        { "name": "From", "value": "Alice <alice@example.com>" },
                        { "name": "To", "value": "team@example.com" },
                        { "name": "Subject", "value": "Zoom sync" }
                    ],
                    "mimeType": "text/plain",
                    "body": { "data": b64url("Could you please review the deck before our call?") }
                }
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/messages/u2"))
            .and(query_param("format", "full"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "u2",
                "threadId": "t2",
                "labelIds": ["UNREAD"],
                "snippet": "Weekly digest",
                "payload": {
                    "headers": [
                        { "name": "From", "value": "news@example.com" },
                        { "name": "List-Unsubscribe", "value": "<https://example.com/unsub>" }
                    ],
                    "mimeType": "text/html",
                    "body": { "data": b64url("<style>body{}</style><p>Hello   world!</p>") }
                }
            })))
            .mount(&server)
            .await;

        // u3 fails permanently (404 is not retried) to verify allSettled partial success.
        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/messages/u3"))
            .and(query_param("format", "full"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "error": { "code": 404, "message": "Not found" }
            })))
            .mount(&server)
            .await;

        let out: Value = serde_json::from_str(
            &triage_inbox(
                &ctx,
                json!({
                    "maxResults": 10,
                    "additionalQuery": "newer_than:2d",
                    "bodyExcerptLength": 20
                }),
            )
            .await
            .unwrap(),
        )
        .unwrap();

        assert_eq!(out["summary"]["totalUnread"], 42);
        assert_eq!(out["summary"]["fetched"], 2);
        assert_eq!(out["summary"]["failedFetches"], 1);
        assert_eq!(out["summary"]["newsletterCount"], 1);
        assert_eq!(out["summary"]["meetingReferenceCount"], 1);
        assert_eq!(out["summary"]["questionCount"], 1);
        assert_eq!(out["summary"]["actionRequestedCount"], 1);
        assert_eq!(out["summary"]["topSenders"].as_array().unwrap().len(), 2);

        assert_eq!(out["messages"][0]["domain"], "example.com");
        assert_eq!(out["messages"][0]["isNewsletter"], false);
        assert_eq!(out["messages"][0]["containsMeetingReference"], true);
        assert_eq!(out["messages"][0]["containsQuestion"], true);
        assert_eq!(out["messages"][0]["actionRequested"], true);
        assert_eq!(out["messages"][0]["bodyExcerpt"], "Could you please rev…");

        assert_eq!(out["messages"][1]["subject"], "(no subject)");
        assert_eq!(out["messages"][1]["isNewsletter"], true);
        assert_eq!(out["messages"][1]["bodyExcerpt"], "Hello world!");
    }

    #[tokio::test]
    async fn get_message_rejects_empty_and_dot_segment_ids() {
        let server = MockServer::start().await;
        let ctx = mock_ctx(&server);
        for bad in ["", ".", ".."] {
            assert!(matches!(
                get_message(&ctx, json!({ "messageId": bad }))
                    .await
                    .unwrap_err(),
                Error::User(_)
            ));
        }
    }
}
