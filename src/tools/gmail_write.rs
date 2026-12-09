use std::path::PathBuf;
use std::sync::OnceLock;

use regex::Regex;
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::auth::Ctx;
use crate::error::{Error, Result};
use crate::gmail_mime::{
    attachment_content_type, build_mime_message, encode_raw_message, sanitize_attachment_filename,
    MimeAttachment, MimeMessageOptions,
};
use crate::google::{Api, GoogleClient};
use crate::guards::{load_attachments, parse_attachment_roots};
use crate::util::{seg, validate_resource_id};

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
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SendEmailArgs {
    to: StringOrVec,
    subject: String,
    body: String,
    #[serde(default)]
    cc: Option<Vec<String>>,
    #[serde(default)]
    bcc: Option<Vec<String>>,
    #[serde(default)]
    reply_to_message_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CreateDraftArgs {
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct AttachmentSummary {
    filename: String,
    content_type: String,
    size: usize,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SendEmailResponse<'a> {
    success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thread_id: Option<&'a str>,
    label_ids: Vec<Value>,
    to: &'a [String],
    subject: &'a str,
    message: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct CreateDraftResponse<'a> {
    success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    draft_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thread_id: Option<&'a str>,
    from: Option<String>,
    to: &'a [String],
    subject: &'a str,
    attachments: Vec<AttachmentSummary>,
    message: String,
}

struct ReplyContext {
    thread_id: Option<String>,
    in_reply_to: Option<String>,
    references: Option<String>,
}

struct PreparedMime {
    message: Value,
    media_mime: Option<String>,
    to_list: Vec<String>,
    attachments: Vec<AttachmentSummary>,
}

fn find_header_value<'a>(headers: &'a [Value], name: &str) -> Option<&'a str> {
    headers.iter().find_map(|h| {
        let h_name = h.get("name").and_then(Value::as_str)?;
        if h_name.eq_ignore_ascii_case(name) {
            h.get("value").and_then(Value::as_str)
        } else {
            None
        }
    })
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

async fn get_reply_context(client: &GoogleClient, message_id: &str) -> Result<ReplyContext> {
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
    let headers = original
        .get("payload")
        .and_then(|p| p.get("headers"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let in_reply_to = find_header_value(headers, "Message-Id").map(unfold_header);
    let orig_refs = find_header_value(headers, "References").map(unfold_header);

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

    Ok(ReplyContext {
        thread_id,
        in_reply_to,
        references,
    })
}

#[allow(clippy::too_many_arguments)]
async fn prepare_mime_request(
    client: &GoogleClient,
    to_list: Vec<String>,
    cc: Option<&[String]>,
    bcc: Option<&[String]>,
    subject: &str,
    body: &str,
    reply_to_message_id: Option<&str>,
    attachment_paths: Option<&[String]>,
    roots_override: Option<&[PathBuf]>,
) -> Result<PreparedMime> {
    validate_no_header_crlf(&to_list, cc, bcc, subject)?;

    // Validate and read attachments off the async reactor before any Gmail API call.
    let loaded = match attachment_paths {
        Some(paths) if !paths.is_empty() => {
            let paths_owned = paths.to_vec();
            let roots_owned = roots_override.map(|r| r.to_vec());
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

    let reply_ctx = match reply_to_message_id.filter(|s| !s.is_empty()) {
        Some(id) => get_reply_context(client, id).await?,
        None => ReplyContext {
            thread_id: None,
            in_reply_to: None,
            references: None,
        },
    };

    let mime = build_mime_message(&MimeMessageOptions {
        to: &to_list,
        cc,
        bcc,
        subject,
        body,
        in_reply_to: reply_ctx.in_reply_to.as_deref(),
        references: reply_ctx.references.as_deref(),
        attachments: &mime_attachments,
    })?;

    if mime_attachments.is_empty() {
        let mut msg = json!({ "raw": encode_raw_message(&mime) });
        if let Some(tid) = reply_ctx.thread_id {
            msg["threadId"] = Value::String(tid);
        }
        Ok(PreparedMime {
            message: msg,
            media_mime: None,
            to_list,
            attachments: summary,
        })
    } else {
        let mut msg = json!({});
        if let Some(tid) = reply_ctx.thread_id {
            msg["threadId"] = Value::String(tid);
        }
        Ok(PreparedMime {
            message: msg,
            media_mime: Some(mime),
            to_list,
            attachments: summary,
        })
    }
}

fn non_empty_or<'a>(s: &'a str, fallback: &'a str) -> &'a str {
    if s.trim().is_empty() {
        fallback
    } else {
        s
    }
}

fn map_send_error(err: Error) -> Error {
    match err {
        Error::Api { status: 401, .. } => Error::User(
            "Gmail authorization failed. Re-authorize to grant the gmail.modify scope.".to_string(),
        ),
        Error::Api { status: 403, .. } => Error::User(
            "Permission denied. The account does not have permission to send mail via this OAuth client."
                .to_string(),
        ),
        Error::Api {
            status: 400,
            message,
        } => Error::User(format!(
            "Gmail rejected the message: {}",
            non_empty_or(&message, "Bad request")
        )),
        Error::Api { message, .. } => Error::User(format!(
            "Failed to send email: {}",
            non_empty_or(&message, "Unknown error")
        )),
        other @ (Error::User(_) | Error::Auth(_)) => other,
        other => Error::User(format!("Failed to send email: {other}")),
    }
}

fn map_draft_error(err: Error) -> Error {
    match err {
        Error::Api { status: 401, .. } => Error::User(
            "Gmail authorization failed. Re-authorize to grant the gmail.modify scope.".to_string(),
        ),
        Error::Api { status: 403, .. } => Error::User(
            "Permission denied. Confirm the gmail.modify scope was granted.".to_string(),
        ),
        Error::Api {
            status: 400,
            message,
        } => Error::User(format!(
            "Gmail rejected the draft: {}",
            non_empty_or(&message, "Bad request")
        )),
        Error::Api { message, .. } => Error::User(format!(
            "Failed to create draft: {}",
            non_empty_or(&message, "Unknown error")
        )),
        other @ (Error::User(_) | Error::Auth(_)) => other,
        other => Error::User(format!("Failed to create draft: {other}")),
    }
}

/// Sends a plain-text email (with optional Cc/Bcc and reply threading).
pub async fn send_email(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: SendEmailArgs =
        serde_json::from_value(args).map_err(|e| Error::User(format!("Invalid arguments: {e}")))?;
    let to_list = parsed.to.into_vec()?;
    validate_no_header_crlf(
        &to_list,
        parsed.cc.as_deref(),
        parsed.bcc.as_deref(),
        &parsed.subject,
    )?;

    let client = ctx.client().await?;
    let reply_id = parsed.reply_to_message_id.as_deref();

    let result: Result<String> = async {
        let prepared = prepare_mime_request(
            client,
            to_list,
            parsed.cc.as_deref(),
            parsed.bcc.as_deref(),
            &parsed.subject,
            &parsed.body,
            reply_id,
            None,
            None,
        )
        .await?;

        let reply_note = match reply_id.filter(|s| !s.is_empty()) {
            Some(id) => format!(" (reply to {id})"),
            None => String::new(),
        };
        eprintln!(
            "Sending Gmail message to {}{}",
            prepared.to_list.join(", "),
            reply_note
        );

        let send = client
            .send_json(
                Method::POST,
                Api::Gmail,
                "users/me/messages/send",
                &[],
                Some(&prepared.message),
            )
            .await?;

        let payload = SendEmailResponse {
            success: true,
            id: send.get("id").and_then(Value::as_str),
            thread_id: send.get("threadId").and_then(Value::as_str),
            label_ids: send
                .get("labelIds")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            to: &prepared.to_list,
            subject: &parsed.subject,
            message: format!("Email sent to {}.", prepared.to_list.join(", ")),
        };
        serde_json::to_string_pretty(&payload)
            .map_err(|e| Error::User(format!("Failed to serialize response: {e}")))
    }
    .await;

    result.map_err(map_send_error)
}

/// Creates a Gmail draft (optionally threaded and/or with guarded local attachments).
pub async fn create_draft(ctx: &Ctx, args: Value) -> Result<String> {
    create_draft_with_roots(ctx, args, None).await
}

async fn create_draft_with_roots(
    ctx: &Ctx,
    args: Value,
    roots_override: Option<&[PathBuf]>,
) -> Result<String> {
    let parsed: CreateDraftArgs =
        serde_json::from_value(args).map_err(|e| Error::User(format!("Invalid arguments: {e}")))?;
    let to_list = parsed.to.into_vec()?;
    validate_no_header_crlf(
        &to_list,
        parsed.cc.as_deref(),
        parsed.bcc.as_deref(),
        &parsed.subject,
    )?;

    let client = ctx.client().await?;
    let reply_id = parsed.reply_to_message_id.as_deref();

    let result: Result<String> = async {
        let prepared = prepare_mime_request(
            client,
            to_list,
            parsed.cc.as_deref(),
            parsed.bcc.as_deref(),
            &parsed.subject,
            &parsed.body,
            reply_id,
            parsed.attachments.as_deref(),
            roots_override,
        )
        .await?;

        let reply_note = match reply_id.filter(|s| !s.is_empty()) {
            Some(id) => format!(" (reply to {id})"),
            None => String::new(),
        };
        eprintln!(
            "Creating Gmail draft to {}{}",
            prepared.to_list.join(", "),
            reply_note
        );
        for att in &prepared.attachments {
            eprintln!("Attaching {} ({} bytes)", att.filename, att.size);
        }

        let request_body = json!({ "message": prepared.message });
        let draft_fut = async {
            match prepared.media_mime.as_deref() {
                Some(mime) => {
                    let query = [("uploadType", "multipart".to_string())];
                    client
                        .upload_related(
                            Api::GmailUpload,
                            "users/me/drafts",
                            &query,
                            &request_body,
                            "message/rfc822",
                            mime.as_bytes(),
                        )
                        .await
                }
                None => {
                    client
                        .send_json(
                            Method::POST,
                            Api::Gmail,
                            "users/me/drafts",
                            &[],
                            Some(&request_body),
                        )
                        .await
                }
            }
        };
        let profile_fut = client.get_json(Api::Gmail, "users/me/profile", &[]);
        let (draft_res, profile_res) = tokio::join!(draft_fut, profile_fut);

        let draft = draft_res?;
        let from = profile_res.ok().and_then(|p| {
            p.get("emailAddress")
                .and_then(Value::as_str)
                .map(str::to_string)
        });

        let draft_id = draft.get("id").and_then(Value::as_str);
        let message_id = draft
            .get("message")
            .and_then(|m| m.get("id"))
            .and_then(Value::as_str);
        let thread_id = draft
            .get("message")
            .and_then(|m| m.get("threadId"))
            .and_then(Value::as_str);

        let id_display = draft_id.unwrap_or("");
        let payload = CreateDraftResponse {
            success: true,
            draft_id,
            message_id,
            thread_id,
            from,
            to: &prepared.to_list,
            subject: &parsed.subject,
            attachments: prepared.attachments,
            message: format!(
                "Draft created with draftId=\"{id_display}\". Review it in Gmail Drafts before sending."
            ),
        };
        serde_json::to_string_pretty(&payload)
            .map_err(|e| Error::User(format!("Failed to serialize response: {e}")))
    }
    .await;

    result.map_err(map_draft_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine as _;
    use tempfile::TempDir;
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use crate::google::Endpoints;

    fn mock_ctx(server: &MockServer) -> Ctx {
        Ctx::with_token(Endpoints::mock(&server.uri()), "test-token")
    }

    #[tokio::test]
    async fn send_email_plain_posts_raw_mime_and_formats_response() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/gmail/v1/users/me/messages/send"))
            .and(header("authorization", "Bearer test-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "msg-123",
                "threadId": "thr-456",
                "labelIds": ["SENT"]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let out = send_email(
            &ctx,
            json!({
                "to": "alice@example.com",
                "subject": "Status update",
                "body": "All green."
            }),
        )
        .await
        .expect("send_email succeeds");

        let parsed: Value = serde_json::from_str(&out).expect("valid JSON output");
        assert_eq!(parsed["success"], true);
        assert_eq!(parsed["id"], "msg-123");
        assert_eq!(parsed["threadId"], "thr-456");
        assert_eq!(parsed["labelIds"], json!(["SENT"]));
        assert_eq!(parsed["to"], json!(["alice@example.com"]));
        assert_eq!(parsed["subject"], "Status update");
        assert_eq!(parsed["message"], "Email sent to alice@example.com.");

        let reqs = server.received_requests().await.expect("requests");
        assert_eq!(reqs.len(), 1);
        let body: Value = serde_json::from_slice(&reqs[0].body).expect("JSON request body");
        assert!(body.get("threadId").is_none());
        let raw_b64 = body["raw"].as_str().expect("raw string");
        let raw_bytes = URL_SAFE_NO_PAD.decode(raw_b64).expect("base64url");
        let raw_str = String::from_utf8(raw_bytes).expect("utf8 mime");
        assert_eq!(
            raw_str,
            concat!(
                "To: alice@example.com\r\n",
                "Subject: Status update\r\n",
                "MIME-Version: 1.0\r\n",
                "Content-Type: text/plain; charset=\"UTF-8\"\r\n",
                "Content-Transfer-Encoding: 8bit\r\n",
                "\r\n",
                "All green."
            )
        );
    }

    #[tokio::test]
    async fn send_email_reply_fetches_metadata_and_sets_threading_headers() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/messages/orig-1"))
            .and(query_param("format", "metadata"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "orig-1",
                "threadId": "thr-999",
                "payload": {
                    "headers": [
                        { "name": "Message-Id", "value": "<m1@example.com>" },
                        { "name": "References", "value": "<m0@example.com>" }
                    ]
                }
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/gmail/v1/users/me/messages/send"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "msg-2",
                "threadId": "thr-999"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let out = send_email(
            &ctx,
            json!({
                "to": ["alice@example.com", "bob@example.com"],
                "cc": ["carol@example.com"],
                "bcc": ["dave@example.com"],
                "subject": "Re: Hello",
                "body": "Reply text",
                "replyToMessageId": "orig-1"
            }),
        )
        .await
        .expect("reply succeeds");

        let parsed: Value = serde_json::from_str(&out).expect("valid json");
        assert_eq!(parsed["labelIds"], json!([]));
        assert_eq!(parsed["threadId"], "thr-999");

        let reqs = server.received_requests().await.expect("requests");
        assert_eq!(reqs.len(), 2);
        let get_query = reqs[0].url.query().unwrap_or("");
        assert!(get_query.contains("metadataHeaders=Message-Id"));
        assert!(get_query.contains("metadataHeaders=References"));
        assert!(get_query.contains("metadataHeaders=Subject"));

        let send_body: Value = serde_json::from_slice(&reqs[1].body).expect("send json");
        assert_eq!(send_body["threadId"], "thr-999");
        let raw = URL_SAFE_NO_PAD
            .decode(send_body["raw"].as_str().expect("raw"))
            .expect("decode");
        let mime = String::from_utf8(raw).expect("utf8");
        assert!(mime.contains("In-Reply-To: <m1@example.com>\r\n"));
        assert!(mime.contains("References: <m0@example.com> <m1@example.com>\r\n"));
    }

    #[tokio::test]
    async fn send_email_validation_errors_make_no_requests() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);

        let err = send_email(
            &ctx,
            json!({
                "to": "alice@example.com",
                "subject": "Bad\r\nBcc: evil@example.com",
                "body": "hi"
            }),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, Error::User(_)));

        let err = send_email(
            &ctx,
            json!({
                "to": [],
                "subject": "Hi",
                "body": "hi"
            }),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, Error::User(_)));

        let err = send_email(
            &ctx,
            json!({
                "to": "alice@example.com",
                "subject": "Hi",
                "body": "hi",
                "unexpected": true
            }),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, Error::User(_)));
    }

    #[tokio::test]
    async fn send_email_maps_401_403_400_errors() {
        for (status, expected_substr) in [
            (401u16, "Gmail authorization failed"),
            (
                403u16,
                "Permission denied. The account does not have permission",
            ),
            (400u16, "Gmail rejected the message: Invalid recipient"),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/gmail/v1/users/me/messages/send"))
                .respond_with(ResponseTemplate::new(status).set_body_json(json!({
                    "error": { "message": "Invalid recipient" }
                })))
                .mount(&server)
                .await;

            let ctx = mock_ctx(&server);
            let err = send_email(
                &ctx,
                json!({
                    "to": "alice@example.com",
                    "subject": "Hi",
                    "body": "Body"
                }),
            )
            .await
            .unwrap_err();
            match err {
                Error::User(msg) => assert!(
                    msg.contains(expected_substr),
                    "status {status}: got '{msg}', expected '{expected_substr}'"
                ),
                other => panic!("expected Error::User, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn create_draft_without_attachments_joins_profile_and_omits_unported_tools() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/gmail/v1/users/me/drafts"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "draft-1",
                "message": {
                    "id": "msg-10",
                    "threadId": "thr-10"
                }
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/profile"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "emailAddress": "sender@example.com"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let out = create_draft(
            &ctx,
            json!({
                "to": "alice@example.com",
                "subject": "Draft subject",
                "body": "Draft body"
            }),
        )
        .await
        .expect("create_draft succeeds");

        let parsed: Value = serde_json::from_str(&out).expect("valid json");
        assert_eq!(parsed["success"], true);
        assert_eq!(parsed["draftId"], "draft-1");
        assert_eq!(parsed["messageId"], "msg-10");
        assert_eq!(parsed["threadId"], "thr-10");
        assert_eq!(parsed["from"], "sender@example.com");
        assert_eq!(parsed["attachments"], json!([]));
        let msg = parsed["message"].as_str().expect("message");
        assert!(msg.contains("draft-1"));
        assert!(!msg.contains("sendDraft"));
        assert!(!msg.contains("updateDraft"));
        assert!(!msg.contains("deleteDraft"));
    }

    #[tokio::test]
    async fn create_draft_with_profile_failure_returns_from_null() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/gmail/v1/users/me/drafts"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "draft-2",
                "message": {
                    "id": "msg-20",
                    "threadId": "thr-20"
                }
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/profile"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": { "message": "Forbidden" }
            })))
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let out = create_draft(
            &ctx,
            json!({
                "to": "alice@example.com",
                "subject": "Draft subject",
                "body": "Draft body"
            }),
        )
        .await
        .expect("create_draft succeeds even when profile fails");

        let parsed: Value = serde_json::from_str(&out).expect("valid json");
        assert_eq!(parsed["draftId"], "draft-2");
        assert_eq!(parsed["from"], Value::Null);
    }

    #[tokio::test]
    async fn create_draft_with_attachments_uses_multipart_related_upload() {
        let tmp = TempDir::new().expect("temp dir");
        let root = std::fs::canonicalize(tmp.path()).expect("canonicalize temp dir");
        let file_path = root.join("notes.txt");
        std::fs::write(&file_path, b"hello attachment").expect("write attachment");

        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/upload/gmail/v1/users/me/drafts"))
            .and(query_param("uploadType", "multipart"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "draft-att-1",
                "message": {
                    "id": "msg-att-1",
                    "threadId": "thr-att-1"
                }
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/profile"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "emailAddress": "sender@example.com"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let out = create_draft_with_roots(
            &ctx,
            json!({
                "to": "alice@example.com",
                "subject": "With file",
                "body": "Please see attached.",
                "attachments": [file_path.to_string_lossy()]
            }),
            Some(&[root]),
        )
        .await
        .expect("create_draft with attachment succeeds");

        let parsed: Value = serde_json::from_str(&out).expect("valid json");
        assert_eq!(parsed["draftId"], "draft-att-1");
        assert_eq!(parsed["from"], "sender@example.com");
        assert_eq!(
            parsed["attachments"],
            json!([{
                "filename": "notes.txt",
                "contentType": "text/plain",
                "size": 16
            }])
        );

        let reqs = server.received_requests().await.expect("requests");
        let upload_req = reqs
            .iter()
            .find(|r| r.url.path() == "/upload/gmail/v1/users/me/drafts")
            .expect("upload request");
        let ct = upload_req
            .headers
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .expect("content-type header");
        assert!(
            ct.starts_with("multipart/related"),
            "unexpected content-type: {ct}"
        );
        let body_str = String::from_utf8_lossy(&upload_req.body);
        assert!(body_str.contains("application/json"));
        assert!(body_str.contains("message/rfc822"));
        assert!(body_str.contains("aGVsbG8gYXR0YWNobWVudA=="));
    }

    #[tokio::test]
    async fn create_draft_attachment_rejection_costs_zero_api_calls() {
        let tmp = TempDir::new().expect("temp dir");
        let root = std::fs::canonicalize(tmp.path()).expect("canonicalize temp dir");
        let outside = TempDir::new().expect("outside dir");
        let outside_file = outside.path().join("secret.txt");
        std::fs::write(&outside_file, b"nope").expect("write");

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
        let err = create_draft_with_roots(
            &ctx,
            json!({
                "to": "alice@example.com",
                "subject": "Bad attachment",
                "body": "Body",
                "replyToMessageId": "orig-1",
                "attachments": [outside_file.to_string_lossy()]
            }),
            Some(&[root]),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, Error::User(_)));
    }

    #[tokio::test]
    async fn create_draft_maps_401_403_400_errors() {
        for (status, expected_substr) in [
            (401u16, "Gmail authorization failed"),
            (
                403u16,
                "Permission denied. Confirm the gmail.modify scope was granted.",
            ),
            (400u16, "Gmail rejected the draft: Invalid message"),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/gmail/v1/users/me/drafts"))
                .respond_with(ResponseTemplate::new(status).set_body_json(json!({
                    "error": { "message": "Invalid message" }
                })))
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/gmail/v1/users/me/profile"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "emailAddress": "sender@example.com"
                })))
                .mount(&server)
                .await;

            let ctx = mock_ctx(&server);
            let err = create_draft(
                &ctx,
                json!({
                    "to": "alice@example.com",
                    "subject": "Hi",
                    "body": "Body"
                }),
            )
            .await
            .unwrap_err();
            match err {
                Error::User(msg) => assert!(
                    msg.contains(expected_substr),
                    "status {status}: got '{msg}', expected '{expected_substr}'"
                ),
                other => panic!("expected Error::User, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn send_email_unfolds_folded_references_and_rejects_unfolded_crlf() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/messages/orig-fold"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "threadId": "thr-fold",
                "payload": {
                    "headers": [
                        { "name": "Message-Id", "value": "\r\n <cur@example.com>" },
                        { "name": "References", "value": "<a@example.com>\r\n <b@example.com>\r\n\t<c@example.com>" }
                    ]
                }
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/gmail/v1/users/me/messages/send"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "sent-fold",
                "threadId": "thr-fold"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        send_email(
            &ctx,
            json!({
                "to": "alice@example.com",
                "subject": "Re: Thread",
                "body": "Reply",
                "replyToMessageId": "orig-fold"
            }),
        )
        .await
        .expect("folded References should unfold cleanly");

        let reqs = server.received_requests().await.unwrap();
        let send_req = reqs
            .iter()
            .find(|r| r.url.path() == "/gmail/v1/users/me/messages/send")
            .unwrap();
        let body_json: Value = serde_json::from_slice(&send_req.body).unwrap();
        let raw_b64 = body_json["raw"].as_str().unwrap();
        let mime_bytes = URL_SAFE_NO_PAD.decode(raw_b64).unwrap();
        let mime = String::from_utf8(mime_bytes).unwrap();
        assert!(mime.contains("In-Reply-To: <cur@example.com>"));
        assert!(mime.contains(
            "References: <a@example.com> <b@example.com> <c@example.com> <cur@example.com>"
        ));

        // Non-folded CR/LF header injection in References must still be rejected.
        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/messages/orig-inj"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "threadId": "thr-inj",
                "payload": {
                    "headers": [
                        { "name": "Message-Id", "value": "<m@example.com>" },
                        { "name": "References", "value": "<a@example.com>\r\nBcc: evil@example.com" }
                    ]
                }
            })))
            .mount(&server)
            .await;

        let err = send_email(
            &ctx,
            json!({
                "to": "alice@example.com",
                "subject": "Re: Inj",
                "body": "Reply",
                "replyToMessageId": "orig-inj"
            }),
        )
        .await
        .expect_err("unfolded CRLF injection must fail");
        assert!(err.to_string().contains("Invalid References"));

        for bad in [".", ".."] {
            assert!(matches!(
                send_email(
                    &ctx,
                    json!({
                        "to": "alice@example.com",
                        "subject": "Re: Bad",
                        "body": "Reply",
                        "replyToMessageId": bad
                    })
                )
                .await
                .unwrap_err(),
                Error::User(_)
            ));
        }
    }
}
