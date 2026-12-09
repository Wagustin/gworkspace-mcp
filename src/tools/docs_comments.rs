//! Tools ported in this module: listComments, getComment, addComment, replyToComment, resolveComment, deleteComment.
//!
//! Differences from original-dist (`tools/docs/comments/*.js`):
//! - Rejects empty, `"."`, and `".."` values for `documentId` and `commentId` via `util::validate_resource_id` before making API requests, and percent-encodes path segments via `util::seg`.
//! - `addComment` and `replyToComment` return an explicit `Error::User` if the Drive API create response omits `id`, instead of formatting `"undefined"`.
//! - `resolveComment` reports honestly in the error message if the `PATCH` update (`resolved: true`) succeeded and only the subsequent verification `GET` failed.

use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::auth::Ctx;
use crate::error::{Error, Result};
use crate::google::Api;
use crate::util;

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

fn wrap_comment_error(err: Error, log_label: &str, fail_label: &str) -> Error {
    if matches!(err, Error::Auth(_)) {
        return err;
    }
    let msg = api_error_message(&err);
    eprintln!("Error {log_label}: {msg}");
    Error::User(format!("Failed to {fail_label}: {msg}"))
}

fn to_pretty_json<T: Serialize>(value: &T) -> Result<String> {
    serde_json::to_string_pretty(value)
        .map_err(|err| Error::User(format!("Failed to serialize response: {err}")))
}

fn non_empty_str_or_null(val: Option<&Value>) -> Value {
    match val.and_then(Value::as_str) {
        Some(s) if !s.is_empty() => Value::String(s.to_string()),
        _ => Value::Null,
    }
}

fn slice_utf16(text: &str, start_u16: usize, end_u16: usize) -> String {
    if start_u16 >= end_u16 {
        return String::new();
    }
    let slice: Vec<u16> = text
        .encode_utf16()
        .skip(start_u16)
        .take(end_u16 - start_u16)
        .collect();
    String::from_utf16_lossy(&slice)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct DocumentIdArgs {
    document_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct DocumentAndCommentIdArgs {
    document_id: String,
    comment_id: String,
}

// ============================================================================
// listComments
// ============================================================================

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CommentListItem {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<Value>,
    author: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<Value>,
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
    comments: Vec<CommentListItem>,
}

pub async fn list_comments(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: DocumentIdArgs = parse_args(args)?;
    util::validate_resource_id("documentId", &parsed.document_id)?;

    let client = ctx.client().await?;
    eprintln!("Listing comments for document {}", parsed.document_id);

    let seg_doc_id = util::seg(&parsed.document_id);
    let doc_path = format!("documents/{seg_doc_id}");
    client
        .get_json(Api::Docs, &doc_path, &[])
        .await
        .map_err(|err| wrap_comment_error(err, "listing comments", "list comments"))?;

    let comments_path = format!("files/{seg_doc_id}/comments");
    let query = [
        (
            "fields",
            "comments(id,content,quotedFileContent,author,createdTime,resolved)".to_string(),
        ),
        ("pageSize", "100".to_string()),
    ];
    let response = client
        .get_json(Api::Drive, &comments_path, &query)
        .await
        .map_err(|err| wrap_comment_error(err, "listing comments", "list comments"))?;

    let comments = response
        .get("comments")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .map(|comment| CommentListItem {
                    id: comment.get("id").cloned(),
                    author: non_empty_str_or_null(
                        comment.get("author").and_then(|a| a.get("displayName")),
                    ),
                    content: comment.get("content").cloned(),
                    quoted_text: non_empty_str_or_null(
                        comment
                            .get("quotedFileContent")
                            .and_then(|q| q.get("value")),
                    ),
                    resolved: comment
                        .get("resolved")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    created_time: comment.get("createdTime").cloned(),
                    modified_time: comment.get("modifiedTime").cloned(),
                    reply_count: comment
                        .get("replies")
                        .and_then(Value::as_array)
                        .map_or(0, Vec::len),
                })
                .collect()
        })
        .unwrap_or_default();

    to_pretty_json(&ListCommentsOut { comments })
}

// ============================================================================
// getComment
// ============================================================================

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CommentReplyOut {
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
    quoted_text: Value,
    resolved: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    created_time: Option<Value>,
    replies: Vec<CommentReplyOut>,
}

pub async fn get_comment(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: DocumentAndCommentIdArgs = parse_args(args)?;
    util::validate_resource_id("documentId", &parsed.document_id)?;
    util::validate_resource_id("commentId", &parsed.comment_id)?;

    let client = ctx.client().await?;
    eprintln!(
        "Getting comment {} from document {}",
        parsed.comment_id, parsed.document_id
    );

    let path = format!(
        "files/{}/comments/{}",
        util::seg(&parsed.document_id),
        util::seg(&parsed.comment_id)
    );
    let query = [(
        "fields",
        "id,content,quotedFileContent,author,createdTime,resolved,replies(id,content,author,createdTime)"
            .to_string(),
    )];

    let comment = client
        .get_json(Api::Drive, &path, &query)
        .await
        .map_err(|err| wrap_comment_error(err, "getting comment", "get comment"))?;

    let replies = comment
        .get("replies")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .map(|reply| CommentReplyOut {
                    id: reply.get("id").cloned(),
                    author: non_empty_str_or_null(
                        reply.get("author").and_then(|a| a.get("displayName")),
                    ),
                    content: reply.get("content").cloned(),
                    created_time: reply.get("createdTime").cloned(),
                })
                .collect()
        })
        .unwrap_or_default();

    let out = GetCommentOut {
        id: comment.get("id").cloned(),
        author: non_empty_str_or_null(comment.get("author").and_then(|a| a.get("displayName"))),
        content: comment.get("content").cloned(),
        quoted_text: non_empty_str_or_null(
            comment
                .get("quotedFileContent")
                .and_then(|q| q.get("value")),
        ),
        resolved: comment
            .get("resolved")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        created_time: comment.get("createdTime").cloned(),
        replies,
    };

    to_pretty_json(&out)
}

// ============================================================================
// addComment
// ============================================================================

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct AddCommentArgs {
    document_id: String,
    start_index: i64,
    end_index: i64,
    content: String,
}

fn extract_quoted_text(doc: &Value, start_index: i64, end_index: i64) -> String {
    let mut quoted_text = String::new();
    let Some(content) = doc
        .get("body")
        .and_then(|b| b.get("content"))
        .and_then(Value::as_array)
    else {
        return quoted_text;
    };

    for element in content {
        let Some(elements) = element
            .get("paragraph")
            .and_then(|p| p.get("elements"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        for text_element in elements {
            let Some(text_run) = text_element.get("textRun").filter(|v| !v.is_null()) else {
                continue;
            };
            let element_start = text_element
                .get("startIndex")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let element_end = text_element
                .get("endIndex")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            if element_end > start_index && element_start < end_index {
                let text = text_run
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let text_u16_len = i64::from(util::u16len(text));
                let start_offset = start_index.saturating_sub(element_start).max(0) as usize;
                let end_offset = end_index
                    .saturating_sub(element_start)
                    .min(text_u16_len)
                    .max(0) as usize;
                if end_offset > start_offset {
                    quoted_text.push_str(&slice_utf16(text, start_offset, end_offset));
                }
            }
        }
    }

    quoted_text
}

pub async fn add_comment(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: AddCommentArgs = parse_args(args)?;
    util::validate_resource_id("documentId", &parsed.document_id)?;
    if parsed.start_index < 1 {
        return Err(Error::User(
            "startIndex must be an integer >= 1.".to_string(),
        ));
    }
    if parsed.end_index < 1 {
        return Err(Error::User("endIndex must be an integer >= 1.".to_string()));
    }
    if parsed.end_index <= parsed.start_index {
        return Err(Error::User(
            "endIndex must be greater than startIndex".to_string(),
        ));
    }
    if parsed.content.is_empty() {
        return Err(Error::User("content must not be empty.".to_string()));
    }

    let client = ctx.client().await?;
    eprintln!(
        "Adding comment to range {}-{} in doc {}",
        parsed.start_index, parsed.end_index, parsed.document_id
    );

    let seg_doc_id = util::seg(&parsed.document_id);
    let doc_path = format!("documents/{seg_doc_id}");
    let doc = client
        .get_json(Api::Docs, &doc_path, &[])
        .await
        .map_err(|err| wrap_comment_error(err, "adding comment", "add comment"))?;

    let quoted_text = extract_quoted_text(&doc, parsed.start_index, parsed.end_index);
    let length = parsed.end_index - parsed.start_index;
    let anchor_value = json!({
        "r": parsed.document_id,
        "a": [
            {
                "txt": {
                    "o": parsed.start_index - 1,
                    "l": length,
                    "ml": length,
                }
            }
        ]
    });
    let anchor = serde_json::to_string(&anchor_value)
        .map_err(|err| Error::User(format!("Failed to serialize comment anchor: {err}")))?;

    let request_body = json!({
        "content": parsed.content,
        "quotedFileContent": {
            "value": quoted_text,
            "mimeType": "text/html",
        },
        "anchor": anchor,
    });

    let comments_path = format!("files/{seg_doc_id}/comments");
    let query = [(
        "fields",
        "id,content,quotedFileContent,author,createdTime,resolved".to_string(),
    )];
    let response = client
        .send_json(
            Method::POST,
            Api::Drive,
            &comments_path,
            &query,
            Some(&request_body),
        )
        .await
        .map_err(|err| wrap_comment_error(err, "adding comment", "add comment"))?;

    let comment_id = response
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            Error::User("Failed to add comment: Drive API response missing comment id".to_string())
        })?;

    Ok(format!(
        "Comment added successfully. Comment ID: {comment_id}"
    ))
}

// ============================================================================
// replyToComment
// ============================================================================

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ReplyToCommentArgs {
    document_id: String,
    comment_id: String,
    content: String,
}

pub async fn reply_to_comment(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: ReplyToCommentArgs = parse_args(args)?;
    util::validate_resource_id("documentId", &parsed.document_id)?;
    util::validate_resource_id("commentId", &parsed.comment_id)?;
    if parsed.content.is_empty() {
        return Err(Error::User("content must not be empty.".to_string()));
    }

    let client = ctx.client().await?;
    eprintln!(
        "Adding reply to comment {} in doc {}",
        parsed.comment_id, parsed.document_id
    );

    let path = format!(
        "files/{}/comments/{}/replies",
        util::seg(&parsed.document_id),
        util::seg(&parsed.comment_id)
    );
    let query = [("fields", "id,content,author,createdTime".to_string())];
    let body = json!({ "content": parsed.content });

    let response = client
        .send_json(Method::POST, Api::Drive, &path, &query, Some(&body))
        .await
        .map_err(|err| wrap_comment_error(err, "adding reply", "add reply"))?;

    let reply_id = response
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            Error::User("Failed to add reply: Drive API response missing reply id".to_string())
        })?;

    Ok(format!("Reply added successfully. Reply ID: {reply_id}"))
}

// ============================================================================
// resolveComment
// ============================================================================

#[derive(Serialize)]
struct ResolveCommentBody<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<&'a Value>,
    resolved: bool,
}

fn map_resolve_error(err: Error, update_applied: bool) -> Error {
    if !update_applied && matches!(err, Error::Auth(_)) {
        return err;
    }
    let details = api_error_message(&err);
    let code_suffix = err
        .code()
        .map(|code| format!(" (Code: {code})"))
        .unwrap_or_default();
    eprintln!("Error resolving comment: {details}");
    if update_applied {
        Error::User(format!(
            "Failed to resolve comment: comment update (resolved: true) was already applied, but verification read failed: {details}{code_suffix}"
        ))
    } else {
        Error::User(format!("Failed to resolve comment: {details}{code_suffix}"))
    }
}

pub async fn resolve_comment(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: DocumentAndCommentIdArgs = parse_args(args)?;
    util::validate_resource_id("documentId", &parsed.document_id)?;
    util::validate_resource_id("commentId", &parsed.comment_id)?;

    let client = ctx.client().await?;
    eprintln!(
        "Resolving comment {} in doc {}",
        parsed.comment_id, parsed.document_id
    );

    let comment_path = format!(
        "files/{}/comments/{}",
        util::seg(&parsed.document_id),
        util::seg(&parsed.comment_id)
    );

    let current_comment = client
        .get_json(
            Api::Drive,
            &comment_path,
            &[("fields", "content".to_string())],
        )
        .await
        .map_err(|err| map_resolve_error(err, false))?;

    let update_body = serde_json::to_value(ResolveCommentBody {
        content: current_comment.get("content"),
        resolved: true,
    })
    .map_err(|err| Error::User(format!("Failed to encode resolve comment body: {err}")))?;

    client
        .send_json(
            Method::PATCH,
            Api::Drive,
            &comment_path,
            &[("fields", "id,resolved".to_string())],
            Some(&update_body),
        )
        .await
        .map_err(|err| map_resolve_error(err, false))?;

    let verify_comment = client
        .get_json(
            Api::Drive,
            &comment_path,
            &[("fields", "resolved".to_string())],
        )
        .await
        .map_err(|err| map_resolve_error(err, true))?;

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
            "Attempted to resolve comment {}, but the resolved status may not persist in the Google Docs UI due to API limitations. The comment can be resolved manually in the Google Docs interface.",
            parsed.comment_id
        ))
    }
}

// ============================================================================
// deleteComment
// ============================================================================

pub async fn delete_comment(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: DocumentAndCommentIdArgs = parse_args(args)?;
    util::validate_resource_id("documentId", &parsed.document_id)?;
    util::validate_resource_id("commentId", &parsed.comment_id)?;

    let client = ctx.client().await?;
    eprintln!(
        "Deleting comment {} from doc {}",
        parsed.comment_id, parsed.document_id
    );

    let path = format!(
        "files/{}/comments/{}",
        util::seg(&parsed.document_id),
        util::seg(&parsed.comment_id)
    );
    client
        .send_json(Method::DELETE, Api::Drive, &path, &[], None)
        .await
        .map_err(|err| wrap_comment_error(err, "deleting comment", "delete comment"))?;

    Ok(format!("Comment {} has been deleted.", parsed.comment_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::google::Endpoints;
    use wiremock::matchers::{body_json, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn mock_ctx(server: &MockServer) -> Ctx {
        Ctx::with_token(Endpoints::mock(&server.uri()), "test-token")
    }

    #[tokio::test]
    async fn list_comments_fetches_doc_and_formats_key_order() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-123"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "documentId": "doc-123",
                "title": "Notes"
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/drive/v3/files/doc-123/comments"))
            .and(query_param(
                "fields",
                "comments(id,content,quotedFileContent,author,createdTime,resolved)",
            ))
            .and(query_param("pageSize", "100"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "comments": [
                    {
                        "id": "c-1",
                        "author": { "displayName": "Alice Example" },
                        "content": "Please clarify",
                        "quotedFileContent": { "value": "important phrase" },
                        "resolved": true,
                        "createdTime": "2026-04-01T10:00:00Z"
                    },
                    {
                        "id": "c-2",
                        "author": { "displayName": "" },
                        "content": "Second note",
                        "quotedFileContent": { "value": "" },
                        "createdTime": "2026-04-02T11:00:00Z",
                        "replies": [{ "id": "r-1" }, { "id": "r-2" }]
                    }
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let out = list_comments(&ctx, json!({ "documentId": "doc-123" }))
            .await
            .expect("list_comments succeeds");

        let parsed: Value = serde_json::from_str(&out).expect("valid JSON");
        let comments = parsed["comments"].as_array().expect("comments array");
        assert_eq!(comments.len(), 2);

        let keys: Vec<&str> = comments[0]
            .as_object()
            .expect("object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            vec![
                "id",
                "author",
                "content",
                "quotedText",
                "resolved",
                "createdTime",
                "replyCount"
            ]
        );
        assert_eq!(comments[0]["id"], "c-1");
        assert_eq!(comments[0]["author"], "Alice Example");
        assert_eq!(comments[0]["content"], "Please clarify");
        assert_eq!(comments[0]["quotedText"], "important phrase");
        assert_eq!(comments[0]["resolved"], true);
        assert_eq!(comments[0]["replyCount"], 0);

        assert_eq!(comments[1]["author"], Value::Null);
        assert_eq!(comments[1]["quotedText"], Value::Null);
        assert_eq!(comments[1]["resolved"], false);
        assert_eq!(comments[1]["replyCount"], 2);
    }

    #[tokio::test]
    async fn list_comments_retries_get_and_maps_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-retry"))
            .respond_with(ResponseTemplate::new(503).set_body_string("unavailable"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-retry"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({ "documentId": "doc-retry" })),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/doc-retry/comments"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": { "code": 403, "message": "Insufficient Permission" }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let err = list_comments(&ctx, json!({ "documentId": "doc-retry" }))
            .await
            .expect_err("403 fails");
        assert_eq!(
            err.to_string(),
            "Failed to list comments: Insufficient Permission"
        );
    }

    #[tokio::test]
    async fn get_comment_returns_thread_with_exact_key_order() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/doc-1/comments/c-9"))
            .and(query_param(
                "fields",
                "id,content,quotedFileContent,author,createdTime,resolved,replies(id,content,author,createdTime)",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "c-9",
                "author": { "displayName": "Bob Example" },
                "content": "Check this section",
                "quotedFileContent": { "value": "section text" },
                "resolved": false,
                "createdTime": "2026-04-03T09:00:00Z",
                "replies": [
                    {
                        "id": "r-1",
                        "author": { "displayName": "Carol Example" },
                        "content": "Updated!",
                        "createdTime": "2026-04-03T09:05:00Z"
                    },
                    {
                        "id": "r-2",
                        "content": "Anonymous reply",
                        "createdTime": "2026-04-03T09:06:00Z"
                    }
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let out = get_comment(&ctx, json!({ "documentId": "doc-1", "commentId": "c-9" }))
            .await
            .expect("get_comment succeeds");

        let parsed: Value = serde_json::from_str(&out).expect("valid JSON");
        let keys: Vec<&str> = parsed
            .as_object()
            .expect("object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            vec![
                "id",
                "author",
                "content",
                "quotedText",
                "resolved",
                "createdTime",
                "replies"
            ]
        );
        let replies = parsed["replies"].as_array().expect("replies array");
        assert_eq!(replies.len(), 2);
        let reply_keys: Vec<&str> = replies[0]
            .as_object()
            .expect("reply object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(reply_keys, vec!["id", "author", "content", "createdTime"]);
        assert_eq!(replies[0]["author"], "Carol Example");
        assert_eq!(replies[1]["author"], Value::Null);
    }

    #[tokio::test]
    async fn get_comment_maps_404_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/doc-1/comments/missing"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "error": { "code": 404, "message": "Comment not found: missing" }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let err = get_comment(
            &ctx,
            json!({ "documentId": "doc-1", "commentId": "missing" }),
        )
        .await
        .expect_err("404 fails");
        assert_eq!(
            err.to_string(),
            "Failed to get comment: Comment not found: missing"
        );
    }

    #[tokio::test]
    async fn add_comment_extracts_utf16_quoted_text_and_posts_anchor() {
        let server = MockServer::start().await;
        // "a😀é日本語" has UTF-16 lengths:
        // 'a' (1) + '😀' (2) + 'é' (1) = 4 units -> indices 1..5
        // '日本語' (3) = 3 units -> indices 5..8
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-u16"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "body": {
                    "content": [
                        {
                            "paragraph": {
                                "elements": [
                                    {
                                        "startIndex": 1,
                                        "endIndex": 5,
                                        "textRun": { "content": "a😀é" }
                                    },
                                    {
                                        "startIndex": 5,
                                        "endIndex": 8,
                                        "textRun": { "content": "日本語" }
                                    }
                                ]
                            }
                        }
                    ]
                }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let expected_anchor = serde_json::to_string(&json!({
            "r": "doc-u16",
            "a": [{ "txt": { "o": 1, "l": 4, "ml": 4 } }]
        }))
        .expect("serialize anchor");

        Mock::given(method("POST"))
            .and(path("/drive/v3/files/doc-u16/comments"))
            .and(query_param(
                "fields",
                "id,content,quotedFileContent,author,createdTime,resolved",
            ))
            .and(body_json(json!({
                "content": "Nice emoji",
                "quotedFileContent": {
                    "value": "😀é日",
                    "mimeType": "text/html"
                },
                "anchor": expected_anchor
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "comment-u16"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let out = add_comment(
            &ctx,
            json!({
                "documentId": "doc-u16",
                "startIndex": 2,
                "endIndex": 6,
                "content": "Nice emoji"
            }),
        )
        .await
        .expect("add_comment succeeds");

        assert_eq!(out, "Comment added successfully. Comment ID: comment-u16");
    }

    #[tokio::test]
    async fn add_comment_validates_inputs_and_never_retries_post() {
        let server = MockServer::start().await;
        let ctx = mock_ctx(&server);

        let err_start = add_comment(
            &ctx,
            json!({ "documentId": "d1", "startIndex": 0, "endIndex": 2, "content": "x" }),
        )
        .await
        .expect_err("startIndex < 1");
        assert!(matches!(err_start, Error::User(_)));

        let err_order = add_comment(
            &ctx,
            json!({ "documentId": "d1", "startIndex": 5, "endIndex": 5, "content": "x" }),
        )
        .await
        .expect_err("endIndex <= startIndex");
        assert_eq!(
            err_order.to_string(),
            "endIndex must be greater than startIndex"
        );

        let err_empty = add_comment(
            &ctx,
            json!({ "documentId": "d1", "startIndex": 1, "endIndex": 2, "content": "" }),
        )
        .await
        .expect_err("empty content");
        assert!(matches!(err_empty, Error::User(_)));

        let err_unknown = add_comment(
            &ctx,
            json!({ "documentId": "d1", "startIndex": 1, "endIndex": 2, "content": "x", "extra": 1 }),
        )
        .await
        .expect_err("unknown field");
        assert!(err_unknown.to_string().contains("Invalid arguments"));

        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/d-fail"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({ "body": { "content": [] } })),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/drive/v3/files/d-fail/comments"))
            .respond_with(ResponseTemplate::new(503).set_body_json(json!({
                "error": { "code": 503, "message": "Service Unavailable" }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let err_post = add_comment(
            &ctx,
            json!({ "documentId": "d-fail", "startIndex": 1, "endIndex": 3, "content": "Note" }),
        )
        .await
        .expect_err("POST 503 must not retry");
        assert_eq!(
            err_post.to_string(),
            "Failed to add comment: Service Unavailable"
        );
    }

    #[tokio::test]
    async fn reply_to_comment_posts_body_and_never_retries_post() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/drive/v3/files/doc-1/comments/c-1/replies"))
            .and(query_param("fields", "id,content,author,createdTime"))
            .and(body_json(json!({ "content": "Sounds good" })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "reply-77"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let out = reply_to_comment(
            &ctx,
            json!({ "documentId": "doc-1", "commentId": "c-1", "content": "Sounds good" }),
        )
        .await
        .expect("reply_to_comment succeeds");
        assert_eq!(out, "Reply added successfully. Reply ID: reply-77");

        let err_empty = reply_to_comment(
            &ctx,
            json!({ "documentId": "doc-1", "commentId": "c-1", "content": "" }),
        )
        .await
        .expect_err("empty reply content");
        assert!(matches!(err_empty, Error::User(_)));

        Mock::given(method("POST"))
            .and(path("/drive/v3/files/doc-1/comments/c-fail/replies"))
            .respond_with(ResponseTemplate::new(500).set_body_json(json!({
                "error": { "code": 500, "message": "Internal Error" }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let err_api = reply_to_comment(
            &ctx,
            json!({ "documentId": "doc-1", "commentId": "c-fail", "content": "Retry?" }),
        )
        .await
        .expect_err("POST 500 must not retry");
        assert_eq!(err_api.to_string(), "Failed to add reply: Internal Error");
    }

    #[tokio::test]
    async fn resolve_comment_handles_verified_and_unpersisted_states() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/doc-1/comments/c-ok"))
            .and(query_param("fields", "content"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "content": "Original text"
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/drive/v3/files/doc-1/comments/c-ok"))
            .and(query_param("fields", "id,resolved"))
            .and(body_json(json!({
                "content": "Original text",
                "resolved": true
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "c-ok",
                "resolved": true
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/doc-1/comments/c-ok"))
            .and(query_param("fields", "resolved"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "resolved": true
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let out_ok = resolve_comment(&ctx, json!({ "documentId": "doc-1", "commentId": "c-ok" }))
            .await
            .expect("resolve verified");
        assert_eq!(out_ok, "Comment c-ok has been marked as resolved.");

        Mock::given(method("GET"))
            .and(path("/drive/v3/files/doc-1/comments/c-lim"))
            .and(query_param("fields", "content"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "content": "Another comment"
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/drive/v3/files/doc-1/comments/c-lim"))
            .and(query_param("fields", "id,resolved"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "c-lim",
                "resolved": false
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/doc-1/comments/c-lim"))
            .and(query_param("fields", "resolved"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "resolved": false
            })))
            .expect(1)
            .mount(&server)
            .await;

        let out_lim = resolve_comment(&ctx, json!({ "documentId": "doc-1", "commentId": "c-lim" }))
            .await
            .expect("resolve fallback message");
        assert_eq!(
            out_lim,
            "Attempted to resolve comment c-lim, but the resolved status may not persist in the Google Docs UI due to API limitations. The comment can be resolved manually in the Google Docs interface."
        );
    }

    #[tokio::test]
    async fn resolve_comment_reports_partial_write_and_error_code() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/doc-1/comments/c-part"))
            .and(query_param("fields", "content"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "content": "Comment body"
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/drive/v3/files/doc-1/comments/c-part"))
            .and(query_param("fields", "id,resolved"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "c-part",
                "resolved": true
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/doc-1/comments/c-part"))
            .and(query_param("fields", "resolved"))
            .respond_with(ResponseTemplate::new(500).set_body_json(json!({
                "error": { "code": 500, "message": "Verification failed" }
            })))
            .expect(3)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let err_partial = resolve_comment(
            &ctx,
            json!({ "documentId": "doc-1", "commentId": "c-part" }),
        )
        .await
        .expect_err("verification failure reports partial write");
        assert_eq!(
            err_partial.to_string(),
            "Failed to resolve comment: comment update (resolved: true) was already applied, but verification read failed: Verification failed (Code: 500)"
        );

        Mock::given(method("GET"))
            .and(path("/drive/v3/files/doc-1/comments/c-patch-fail"))
            .and(query_param("fields", "content"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "content": "Body"
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/drive/v3/files/doc-1/comments/c-patch-fail"))
            .respond_with(ResponseTemplate::new(503).set_body_json(json!({
                "error": { "code": 503, "message": "Backend Error" }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let err_patch = resolve_comment(
            &ctx,
            json!({ "documentId": "doc-1", "commentId": "c-patch-fail" }),
        )
        .await
        .expect_err("PATCH 503 must not retry");
        assert_eq!(
            err_patch.to_string(),
            "Failed to resolve comment: Backend Error (Code: 503)"
        );
    }

    #[tokio::test]
    async fn delete_comment_deletes_and_retries_503() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/drive/v3/files/doc-1/comments/c-del"))
            .respond_with(ResponseTemplate::new(503).set_body_string("unavailable"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/drive/v3/files/doc-1/comments/c-del"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let out = delete_comment(&ctx, json!({ "documentId": "doc-1", "commentId": "c-del" }))
            .await
            .expect("delete_comment succeeds");
        assert_eq!(out, "Comment c-del has been deleted.");

        Mock::given(method("DELETE"))
            .and(path("/drive/v3/files/doc-1/comments/c-404"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "error": { "code": 404, "message": "Not Found" }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let err = delete_comment(&ctx, json!({ "documentId": "doc-1", "commentId": "c-404" }))
            .await
            .expect_err("404 fails");
        assert_eq!(err.to_string(), "Failed to delete comment: Not Found");
    }

    #[tokio::test]
    async fn comments_tools_reject_invalid_ids_and_encode_segments() {
        let server = MockServer::start().await;
        let ctx = mock_ctx(&server);

        for bad in ["", ".", ".."] {
            assert!(matches!(
                list_comments(&ctx, json!({ "documentId": bad }))
                    .await
                    .unwrap_err(),
                Error::User(_)
            ));
            assert!(matches!(
                get_comment(&ctx, json!({ "documentId": bad, "commentId": "c1" }))
                    .await
                    .unwrap_err(),
                Error::User(_)
            ));
            assert!(matches!(
                get_comment(&ctx, json!({ "documentId": "d1", "commentId": bad }))
                    .await
                    .unwrap_err(),
                Error::User(_)
            ));
            assert!(matches!(
                add_comment(
                    &ctx,
                    json!({ "documentId": bad, "startIndex": 1, "endIndex": 2, "content": "hi" })
                )
                .await
                .unwrap_err(),
                Error::User(_)
            ));
            assert!(matches!(
                reply_to_comment(
                    &ctx,
                    json!({ "documentId": bad, "commentId": "c1", "content": "hi" })
                )
                .await
                .unwrap_err(),
                Error::User(_)
            ));
            assert!(matches!(
                reply_to_comment(
                    &ctx,
                    json!({ "documentId": "d1", "commentId": bad, "content": "hi" })
                )
                .await
                .unwrap_err(),
                Error::User(_)
            ));
            assert!(matches!(
                resolve_comment(&ctx, json!({ "documentId": bad, "commentId": "c1" }))
                    .await
                    .unwrap_err(),
                Error::User(_)
            ));
            assert!(matches!(
                resolve_comment(&ctx, json!({ "documentId": "d1", "commentId": bad }))
                    .await
                    .unwrap_err(),
                Error::User(_)
            ));
            assert!(matches!(
                delete_comment(&ctx, json!({ "documentId": bad, "commentId": "c1" }))
                    .await
                    .unwrap_err(),
                Error::User(_)
            ));
            assert!(matches!(
                delete_comment(&ctx, json!({ "documentId": "d1", "commentId": bad }))
                    .await
                    .unwrap_err(),
                Error::User(_)
            ));
        }

        Mock::given(method("DELETE"))
            .and(path("/drive/v3/files/doc%2Fid/comments/c%201"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let encoded = delete_comment(&ctx, json!({ "documentId": "doc/id", "commentId": "c 1" }))
            .await
            .expect("segment encoding works");
        assert_eq!(encoded, "Comment c 1 has been deleted.");
    }

    #[tokio::test]
    async fn comments_tools_propagate_auth_error_and_preserve_partial_resolve() {
        use std::sync::Arc;
        use tokio::sync::OnceCell;

        use crate::auth::Auth;
        use crate::google::GoogleClient;

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": { "message": "refresh denied" }
            })))
            .mount(&server)
            .await;

        let endpoints = Endpoints::mock(&server.uri());
        let auth = Arc::new(Auth::from_refresh_credentials(
            "cid",
            "csec",
            "rtok",
            endpoints.oauth_token.clone(),
        ));
        let cell = OnceCell::new();
        let _ = cell.set(GoogleClient::new(auth, endpoints.clone()));
        let ctx = Ctx {
            client: cell,
            endpoints,
        };

        assert!(matches!(
            list_comments(&ctx, json!({ "documentId": "doc-1" }))
                .await
                .unwrap_err(),
            Error::Auth(_)
        ));
        assert!(matches!(
            get_comment(&ctx, json!({ "documentId": "doc-1", "commentId": "c-1" }))
                .await
                .unwrap_err(),
            Error::Auth(_)
        ));
        assert!(matches!(
            add_comment(
                &ctx,
                json!({ "documentId": "doc-1", "startIndex": 1, "endIndex": 2, "content": "x" })
            )
            .await
            .unwrap_err(),
            Error::Auth(_)
        ));
        assert!(matches!(
            reply_to_comment(
                &ctx,
                json!({ "documentId": "doc-1", "commentId": "c-1", "content": "x" })
            )
            .await
            .unwrap_err(),
            Error::Auth(_)
        ));
        assert!(matches!(
            resolve_comment(&ctx, json!({ "documentId": "doc-1", "commentId": "c-1" }))
                .await
                .unwrap_err(),
            Error::Auth(_)
        ));
        assert!(matches!(
            delete_comment(&ctx, json!({ "documentId": "doc-1", "commentId": "c-1" }))
                .await
                .unwrap_err(),
            Error::Auth(_)
        ));

        // After PATCH succeeds, verification GET failing with Error::Auth still reports partial write.
        let server2 = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "tok-1",
                "expires_in": 3600
            })))
            .up_to_n_times(1)
            .mount(&server2)
            .await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": { "message": "refresh denied" }
            })))
            .mount(&server2)
            .await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/doc-res/comments/c-1"))
            .and(query_param("fields", "content"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "content": "Note" })))
            .expect(1)
            .mount(&server2)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/drive/v3/files/doc-res/comments/c-1"))
            .and(query_param("fields", "id,resolved"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "c-1",
                "resolved": true
            })))
            .expect(1)
            .mount(&server2)
            .await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/doc-res/comments/c-1"))
            .and(query_param("fields", "resolved"))
            .respond_with(ResponseTemplate::new(401).set_body_json(json!({
                "error": { "code": 401, "message": "Invalid Credentials" }
            })))
            .expect(1)
            .mount(&server2)
            .await;

        let endpoints2 = Endpoints::mock(&server2.uri());
        let auth2 = Arc::new(Auth::from_refresh_credentials(
            "cid",
            "csec",
            "rtok",
            endpoints2.oauth_token.clone(),
        ));
        let cell2 = OnceCell::new();
        let _ = cell2.set(GoogleClient::new(auth2, endpoints2.clone()));
        let ctx2 = Ctx {
            client: cell2,
            endpoints: endpoints2,
        };

        let partial_err = resolve_comment(
            &ctx2,
            json!({ "documentId": "doc-res", "commentId": "c-1" }),
        )
        .await
        .expect_err("verification auth failure reports partial write");
        assert!(matches!(partial_err, Error::User(_)));
        assert!(partial_err
            .to_string()
            .contains("comment update (resolved: true) was already applied"));
    }
}
