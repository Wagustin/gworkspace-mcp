//! Tools ported in this module: copyFile, createDocumentFromTemplate, deleteFile, getFolderInfo, moveFile, createMarkdownFile, readMarkdownFile, updateMarkdownFile.
//!
//! Differences from original JS:
//! - `getFolderInfo`: includes `mimeType` in the Drive `files.get` `fields` parameter (the original omitted `mimeType` from `fields`, which caused the folder MIME check to fail against the real Drive API) and returns the non-folder error directly as a user error.
//! - `createDocumentFromTemplate`: rejects non-string values in `replacements` during validation, and if Drive returns an invalid `documentId` after `files.copy` succeeds when replacements are requested, surfaces an explicit partial-write error identifying the already-created document.
//! - `readMarkdownFile`: enforces `maxLength` in UTF-16 code units via `util::u16len` and `util::truncate_utf16` so multi-byte UTF-8 characters and UTF-16 surrogate pairs are never split.
//! - `updateMarkdownFile`: rejects CR, LF, or NUL bytes in Drive-returned `mimeType` metadata before constructing the upload `Content-Type` header.

use std::time::Duration;

use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::auth::Ctx;
use crate::error::{Error, Result};
use crate::google::{extract_api_error_message, Api, GoogleClient};
use crate::util;

const MARKDOWN_MIME: &str = "text/markdown";
const DEFAULT_READ_MARKDOWN_MAX_LENGTH: i64 = 100_000;
const DRIVE_UPLOAD_TIMEOUT: Duration = Duration::from_secs(300);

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

fn drive_upload_url(client: &GoogleClient, path: &str) -> String {
    let drive_base = client.endpoints().drive.trim_end_matches('/');
    let upload_base = if let Some(prefix) = drive_base.strip_suffix("/drive/v3") {
        format!("{prefix}/upload/drive/v3")
    } else {
        format!("{drive_base}/upload")
    };
    let path = path.trim_start_matches('/');
    format!("{upload_base}/{path}")
}

async fn parse_upload_json_response(resp: reqwest::Response) -> Result<Value> {
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| Error::Io(std::io::Error::other(e)))?;
    if text.trim().is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(&text).map_err(|e| Error::Api {
        status: status.as_u16(),
        message: format!("Invalid JSON response: {e}"),
    })
}

async fn send_drive_upload(
    client: &GoogleClient,
    method: Method,
    url: &str,
    query: &[(&str, String)],
    content_type: &str,
    body: Vec<u8>,
) -> Result<Value> {
    let mut token = client
        .auth()
        .access_token_at(&client.endpoints().oauth_token)
        .await?;

    // Drive uploads use POST or PATCH and must never be retried on 408/429/5xx,
    // except a single retry after refreshing an expired access token on HTTP 401.
    let mut auth_refreshed = false;
    loop {
        let resp = client
            .http()
            .request(method.clone(), url)
            .timeout(DRIVE_UPLOAD_TIMEOUT)
            .bearer_auth(&token)
            .query(query)
            .header(reqwest::header::CONTENT_TYPE, content_type)
            .body(body.clone())
            .send()
            .await
            .map_err(|e| Error::Io(std::io::Error::other(e)))?;

        let status = resp.status();
        if status.is_success() {
            return parse_upload_json_response(resp).await;
        }
        let err_body = resp.text().await.unwrap_or_default();
        if status == reqwest::StatusCode::UNAUTHORIZED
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
        let message = extract_api_error_message(status, &err_body);
        return Err(Error::Api {
            status: status.as_u16(),
            message,
        });
    }
}

fn ensure_markdown_file_name(name: &str) -> String {
    let trimmed = name.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.ends_with(".md") || lower.ends_with(".markdown") {
        trimmed.to_string()
    } else {
        format!("{trimmed}.md")
    }
}

fn is_editable_markdown_mime(mime: &str) -> bool {
    matches!(mime, "text/markdown" | "text/x-markdown" | "text/plain") || mime.starts_with("text/")
}

fn truncate_content(content: &str, max_length: usize) -> (&str, bool) {
    let u16_count = util::u16len(content) as usize;
    if u16_count <= max_length {
        (content, false)
    } else {
        (util::truncate_utf16(content, max_length), true)
    }
}

// ============================================================================
// copyFile
// ============================================================================

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct CopyFileArgs {
    file_id: String,
    new_name: Option<String>,
    parent_folder_id: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CopyFileOut {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<Value>,
}

fn map_copy_file_error(err: Error) -> Error {
    match err {
        err @ (Error::User(_) | Error::Auth(_)) => err,
        other => match other.code() {
            Some(404) => Error::User(
                "Original file or destination folder not found. Check the IDs.".to_string(),
            ),
            Some(403) => Error::User(
                "Permission denied. Make sure you have read access to the original file and write access to the destination."
                    .to_string(),
            ),
            _ => Error::User(format!("Failed to copy file: {}", api_error_message(&other))),
        },
    }
}

pub async fn copy_file(ctx: &Ctx, args: Value) -> Result<String> {
    let args: CopyFileArgs = parse_args(args)?;
    util::validate_resource_id("fileId", &args.file_id)?;

    let name_log = args
        .new_name
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|s| format!("as \"{s}\""))
        .unwrap_or_default();
    eprintln!("Copying file {} {name_log}", args.file_id);

    let client = ctx.client().await?;
    let seg_id = util::seg(&args.file_id);
    let get_path = format!("files/{seg_id}");
    let get_query = [
        ("fields", "name,parents".to_string()),
        ("supportsAllDrives", "true".to_string()),
    ];

    let original_file = client
        .get_json(Api::Drive, &get_path, &get_query)
        .await
        .map_err(map_copy_file_error)?;

    let copy_name = match args.new_name.as_deref().filter(|s| !s.is_empty()) {
        Some(name) => name.to_string(),
        None => {
            let orig_name = original_file
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("");
            format!("Copy of {orig_name}")
        }
    };

    let mut copy_metadata = Map::new();
    copy_metadata.insert("name".to_string(), Value::String(copy_name));
    if let Some(parent_id) = args.parent_folder_id.as_deref().filter(|s| !s.is_empty()) {
        copy_metadata.insert(
            "parents".to_string(),
            Value::Array(vec![Value::String(parent_id.to_string())]),
        );
    } else if let Some(parents) = original_file.get("parents").filter(|v| !v.is_null()) {
        copy_metadata.insert("parents".to_string(), parents.clone());
    }

    let copy_path = format!("files/{seg_id}/copy");
    let copy_query = [
        ("fields", "id,name,webViewLink".to_string()),
        ("supportsAllDrives", "true".to_string()),
    ];
    let copied_file = client
        .send_json(
            Method::POST,
            Api::Drive,
            &copy_path,
            &copy_query,
            Some(&Value::Object(copy_metadata)),
        )
        .await
        .map_err(map_copy_file_error)?;

    to_pretty_json(&CopyFileOut {
        id: copied_file.get("id").cloned(),
        name: copied_file.get("name").cloned(),
        url: copied_file.get("webViewLink").cloned(),
    })
}

// ============================================================================
// createDocumentFromTemplate
// ============================================================================

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct CreateFromTemplateArgs {
    template_id: String,
    new_title: String,
    parent_folder_id: Option<String>,
    replacements: Option<Map<String, Value>>,
}

pub async fn create_document_from_template(ctx: &Ctx, args: Value) -> Result<String> {
    let args: CreateFromTemplateArgs = parse_args(args)?;
    util::validate_resource_id("templateId", &args.template_id)?;
    if args.new_title.is_empty() {
        return Err(Error::User("newTitle must not be empty.".to_string()));
    }

    let replacements: Vec<(String, String)> = match args.replacements {
        Some(map) => {
            let mut pairs = Vec::with_capacity(map.len());
            for (k, v) in map {
                let Some(s) = v.as_str() else {
                    return Err(Error::User(format!(
                        "Invalid replacement value for \"{k}\": expected string."
                    )));
                };
                pairs.push((k, s.to_string()));
            }
            pairs
        }
        None => Vec::new(),
    };

    eprintln!(
        "Creating document from template {} with title \"{}\"",
        args.template_id, args.new_title
    );

    let mut copy_metadata = Map::new();
    copy_metadata.insert("name".to_string(), Value::String(args.new_title.clone()));
    if let Some(parent_id) = args.parent_folder_id.as_deref().filter(|s| !s.is_empty()) {
        copy_metadata.insert(
            "parents".to_string(),
            Value::Array(vec![Value::String(parent_id.to_string())]),
        );
    }

    let client = ctx.client().await?;
    let copy_path = format!("files/{}/copy", util::seg(&args.template_id));
    let copy_query = [
        ("fields", "id,name,webViewLink".to_string()),
        ("supportsAllDrives", "true".to_string()),
    ];

    let document = client
        .send_json(
            Method::POST,
            Api::Drive,
            &copy_path,
            &copy_query,
            Some(&Value::Object(copy_metadata)),
        )
        .await
        .map_err(|err| match err {
            err @ (Error::User(_) | Error::Auth(_)) => err,
            other => match other.code() {
                Some(404) => Error::User(
                    "Template document or parent folder not found. Check the IDs.".to_string(),
                ),
                Some(403) => Error::User(
                    "Permission denied. Make sure you have read access to the template and write access to the destination folder."
                        .to_string(),
                ),
                _ => Error::User(format!(
                    "Failed to create document from template: {}",
                    api_error_message(&other)
                )),
            },
        })?;

    let doc_name = document
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or(&args.new_title);
    let doc_id = document.get("id").and_then(Value::as_str).unwrap_or("");
    let doc_link = document
        .get("webViewLink")
        .and_then(Value::as_str)
        .unwrap_or("");

    let mut result = format!(
        "Successfully created document \"{doc_name}\" from template (ID: {doc_id})\nView Link: {doc_link}"
    );

    if !replacements.is_empty() {
        if let Err(id_err) = util::validate_resource_id("documentId", doc_id) {
            return Err(Error::User(format!(
                "Document \"{doc_name}\" was created from template (ID: \"{doc_id}\", View Link: {doc_link}), \
                 but applying text replacements could not proceed due to an invalid returned document ID: {id_err}"
            )));
        }

        let requests: Vec<Value> = replacements
            .iter()
            .map(|(search_text, replace_text)| {
                json!({
                    "replaceAllText": {
                        "containsText": {
                            "text": search_text,
                            "matchCase": false,
                        },
                        "replaceText": replace_text,
                    }
                })
            })
            .collect();

        let batch_path = format!("documents/{}:batchUpdate", util::seg(doc_id));
        let batch_body = json!({ "requests": requests });
        match client
            .send_json(Method::POST, Api::Docs, &batch_path, &[], Some(&batch_body))
            .await
        {
            Ok(_) => {
                let count = replacements.len();
                let suffix = if count != 1 { "s" } else { "" };
                result.push_str(&format!(
                    "\n\nApplied {count} text replacement{suffix} to the document."
                ));
            }
            Err(replacement_err) => {
                eprintln!(
                    "Document created but failed to apply replacements: {}",
                    api_error_message(&replacement_err)
                );
                result.push_str(
                    "\n\nDocument created but failed to apply text replacements. You can make changes manually.",
                );
            }
        }
    }

    Ok(result)
}

// ============================================================================
// deleteFile
// ============================================================================

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct DeleteFileArgs {
    file_id: String,
    #[serde(default)]
    permanent: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DeleteFileOut<'a> {
    success: bool,
    action: &'static str,
    file_id: &'a str,
    file_name: &'a str,
    #[serde(rename = "type")]
    item_type: &'static str,
    message: String,
}

fn map_delete_file_error(err: Error) -> Error {
    match err {
        err @ (Error::User(_) | Error::Auth(_)) => err,
        other => match other.code() {
            Some(404) => Error::User("File not found. Check the file ID.".to_string()),
            Some(403) => Error::User(
                "Permission denied. Make sure you have delete access to this file.".to_string(),
            ),
            _ => Error::User(format!(
                "Failed to delete file: {}",
                api_error_message(&other)
            )),
        },
    }
}

pub async fn delete_file(ctx: &Ctx, args: Value) -> Result<String> {
    let args: DeleteFileArgs = parse_args(args)?;
    util::validate_resource_id("fileId", &args.file_id)?;

    eprintln!(
        "Deleting file {} {}",
        args.file_id,
        if args.permanent {
            "(permanent)"
        } else {
            "(to trash)"
        }
    );

    let client = ctx.client().await?;
    let path = format!("files/{}", util::seg(&args.file_id));
    let info_query = [
        ("fields", "name,mimeType".to_string()),
        ("supportsAllDrives", "true".to_string()),
    ];

    let file_info = client
        .get_json(Api::Drive, &path, &info_query)
        .await
        .map_err(map_delete_file_error)?;

    let file_name = file_info.get("name").and_then(Value::as_str).unwrap_or("");
    let is_folder = file_info.get("mimeType").and_then(Value::as_str)
        == Some("application/vnd.google-apps.folder");
    let item_type = if is_folder { "folder" } else { "file" };

    let mutate_query = [("supportsAllDrives", "true".to_string())];
    if args.permanent {
        client
            .send_json(Method::DELETE, Api::Drive, &path, &mutate_query, None)
            .await
            .map_err(map_delete_file_error)?;

        to_pretty_json(&DeleteFileOut {
            success: true,
            action: "permanently_deleted",
            file_id: &args.file_id,
            file_name,
            item_type,
            message: format!("Permanently deleted {item_type} \"{file_name}\"."),
        })
    } else {
        let body = json!({ "trashed": true });
        client
            .send_json(Method::PATCH, Api::Drive, &path, &mutate_query, Some(&body))
            .await
            .map_err(map_delete_file_error)?;

        to_pretty_json(&DeleteFileOut {
            success: true,
            action: "trashed",
            file_id: &args.file_id,
            file_name,
            item_type,
            message: format!(
                "Moved {item_type} \"{file_name}\" to trash. It can be restored from the trash."
            ),
        })
    }
}

// ============================================================================
// getFolderInfo
// ============================================================================

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct GetFolderInfoArgs {
    folder_id: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GetFolderInfoOut {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    created_time: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    modified_time: Option<Value>,
    owner: Value,
    last_modifying_user: Value,
    shared: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<Value>,
    description: Value,
    parent_folder_id: Value,
}

pub async fn get_folder_info(ctx: &Ctx, args: Value) -> Result<String> {
    let args: GetFolderInfoArgs = parse_args(args)?;
    util::validate_resource_id("folderId", &args.folder_id)?;

    eprintln!("Getting folder info: {}", args.folder_id);
    let client = ctx.client().await?;
    let path = format!("files/{}", util::seg(&args.folder_id));
    let query = [
        (
            "fields",
            "id,name,mimeType,description,createdTime,modifiedTime,webViewLink,owners(displayName,emailAddress),lastModifyingUser(displayName),shared,parents"
                .to_string(),
        ),
        ("supportsAllDrives", "true".to_string()),
    ];

    let file = client
        .get_json(Api::Drive, &path, &query)
        .await
        .map_err(|err| match err {
            err @ (Error::User(_) | Error::Auth(_)) => err,
            other => match other.code() {
                Some(404) => Error::User(format!("Folder not found (ID: {}).", args.folder_id)),
                Some(403) => Error::User(
                    "Permission denied. Make sure you have access to this folder.".to_string(),
                ),
                _ => Error::User(format!(
                    "Failed to get folder info: {}",
                    api_error_message(&other)
                )),
            },
        })?;

    if file.get("mimeType").and_then(Value::as_str) != Some("application/vnd.google-apps.folder") {
        return Err(Error::User(
            "The specified ID does not belong to a folder.".to_string(),
        ));
    }

    let owner = file
        .get("owners")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|o| o.get("displayName"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map_or(Value::Null, |s| Value::String(s.to_string()));

    let last_modifying_user = file
        .get("lastModifyingUser")
        .and_then(|u| u.get("displayName"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map_or(Value::Null, |s| Value::String(s.to_string()));

    let description = file
        .get("description")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map_or(Value::Null, |s| Value::String(s.to_string()));

    let parent_folder_id = file
        .get("parents")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map_or(Value::Null, |s| Value::String(s.to_string()));

    to_pretty_json(&GetFolderInfoOut {
        id: file.get("id").cloned(),
        name: file.get("name").cloned(),
        created_time: file.get("createdTime").cloned(),
        modified_time: file.get("modifiedTime").cloned(),
        owner,
        last_modifying_user,
        shared: file.get("shared").and_then(Value::as_bool).unwrap_or(false),
        url: file.get("webViewLink").cloned(),
        description,
        parent_folder_id,
    })
}

// ============================================================================
// moveFile
// ============================================================================

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct MoveFileArgs {
    file_id: String,
    new_parent_id: String,
    #[serde(default)]
    remove_from_all_parents: bool,
}

fn map_move_file_error(err: Error) -> Error {
    match err {
        err @ (Error::User(_) | Error::Auth(_)) => err,
        other => match other.code() {
            Some(404) => Error::User(
                "File or destination folder not found. Check the IDs.".to_string(),
            ),
            Some(403) => Error::User(
                "Permission denied. Make sure you have write access to both source and destination."
                    .to_string(),
            ),
            _ => Error::User(format!("Failed to move file: {}", api_error_message(&other))),
        },
    }
}

pub async fn move_file(ctx: &Ctx, args: Value) -> Result<String> {
    let args: MoveFileArgs = parse_args(args)?;
    util::validate_resource_id("fileId", &args.file_id)?;
    if args.new_parent_id.is_empty() {
        return Err(Error::User("newParentId must not be empty.".to_string()));
    }

    eprintln!(
        "Moving file {} to folder {}",
        args.file_id, args.new_parent_id
    );

    let client = ctx.client().await?;
    let path = format!("files/{}", util::seg(&args.file_id));
    let info_query = [
        ("fields", "name,parents".to_string()),
        ("supportsAllDrives", "true".to_string()),
    ];

    let file_info = client
        .get_json(Api::Drive, &path, &info_query)
        .await
        .map_err(map_move_file_error)?;

    let file_name = file_info.get("name").and_then(Value::as_str).unwrap_or("");
    let current_parents: Vec<&str> = file_info
        .get("parents")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();

    let mut update_query = vec![
        ("addParents", args.new_parent_id.clone()),
        ("fields", "id,name,parents".to_string()),
        ("supportsAllDrives", "true".to_string()),
    ];
    if args.remove_from_all_parents && !current_parents.is_empty() {
        update_query.push(("removeParents", current_parents.join(",")));
    }

    let response = client
        .send_json(Method::PATCH, Api::Drive, &path, &update_query, None)
        .await
        .map_err(map_move_file_error)?;

    let action = if args.remove_from_all_parents {
        "moved"
    } else {
        "copied"
    };
    let moved_id = response.get("id").and_then(Value::as_str).unwrap_or("");

    Ok(format!(
        "Successfully {action} \"{file_name}\" to new location.\nFile ID: {moved_id}"
    ))
}

// ============================================================================
// createMarkdownFile
// ============================================================================

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct CreateMarkdownFileArgs {
    title: String,
    parent_folder_id: Option<String>,
    content: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CreateMarkdownFileOut {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mime_type: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<Value>,
}

pub async fn create_markdown_file(ctx: &Ctx, args: Value) -> Result<String> {
    let args: CreateMarkdownFileArgs = parse_args(args)?;
    if args.title.is_empty() {
        return Err(Error::User("title must not be empty.".to_string()));
    }

    eprintln!("Creating native markdown file \"{}\"", args.title);

    let mut metadata = Map::new();
    metadata.insert(
        "name".to_string(),
        Value::String(ensure_markdown_file_name(&args.title)),
    );
    metadata.insert(
        "mimeType".to_string(),
        Value::String(MARKDOWN_MIME.to_string()),
    );
    if let Some(parent_id) = args.parent_folder_id.as_deref().filter(|s| !s.is_empty()) {
        metadata.insert(
            "parents".to_string(),
            Value::Array(vec![Value::String(parent_id.to_string())]),
        );
    }

    let client = ctx.client().await?;
    let file_res = match args.content {
        Some(content) => {
            let boundary = format!("gwmcp-related-{}", util::rand_hex(16));
            let meta_json = serde_json::to_string(&Value::Object(metadata))
                .map_err(|e| Error::User(format!("Failed to serialize upload metadata: {e}")))?;
            let media_bytes = content.as_bytes();
            let mut body = Vec::with_capacity(256 + meta_json.len() + media_bytes.len());
            body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
            body.extend_from_slice(b"Content-Type: application/json; charset=UTF-8\r\n\r\n");
            body.extend_from_slice(meta_json.as_bytes());
            body.extend_from_slice(b"\r\n");
            body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
            body.extend_from_slice(format!("Content-Type: {MARKDOWN_MIME}\r\n\r\n").as_bytes());
            body.extend_from_slice(media_bytes);
            body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

            let url = drive_upload_url(client, "files");
            let query = [
                ("uploadType", "multipart".to_string()),
                ("fields", "id,name,mimeType,webViewLink".to_string()),
                ("supportsAllDrives", "true".to_string()),
            ];
            let content_type = format!("multipart/related; boundary={boundary}");
            send_drive_upload(client, Method::POST, &url, &query, &content_type, body).await
        }
        None => {
            let query = [
                ("fields", "id,name,mimeType,webViewLink".to_string()),
                ("supportsAllDrives", "true".to_string()),
            ];
            client
                .send_json(
                    Method::POST,
                    Api::Drive,
                    "files",
                    &query,
                    Some(&Value::Object(metadata)),
                )
                .await
        }
    };

    let file = file_res.map_err(|err| match err {
        err @ (Error::User(_) | Error::Auth(_)) => err,
        other => match other.code() {
            Some(404) => Error::User("Parent folder not found. Check the folder ID.".to_string()),
            Some(403) => Error::User(
                "Permission denied. Make sure you have write access to the destination folder."
                    .to_string(),
            ),
            _ => Error::User(format!(
                "Failed to create markdown file: {}",
                api_error_message(&other)
            )),
        },
    })?;

    to_pretty_json(&CreateMarkdownFileOut {
        id: file.get("id").cloned(),
        name: file.get("name").cloned(),
        mime_type: file.get("mimeType").cloned(),
        url: file.get("webViewLink").cloned(),
    })
}

// ============================================================================
// readMarkdownFile
// ============================================================================

fn default_read_markdown_max_length() -> i64 {
    DEFAULT_READ_MARKDOWN_MAX_LENGTH
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ReadMarkdownFileArgs {
    file_id: String,
    #[serde(default = "default_read_markdown_max_length")]
    max_length: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ReadMarkdownFileOut<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<Value>,
    mime_type: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    size: Option<Value>,
    truncated: bool,
    content: &'a str,
}

fn map_read_markdown_error(err: Error) -> Error {
    match err {
        err @ (Error::User(_) | Error::Auth(_)) => err,
        other => match other.code() {
            Some(404) => Error::User("File not found. Check the file ID.".to_string()),
            _ => Error::User(format!(
                "Failed to read markdown file: {}",
                api_error_message(&other)
            )),
        },
    }
}

pub async fn read_markdown_file(ctx: &Ctx, args: Value) -> Result<String> {
    let args: ReadMarkdownFileArgs = parse_args(args)?;
    util::validate_resource_id("fileId", &args.file_id)?;
    if args.max_length <= 0 {
        return Err(Error::User(
            "maxLength must be a positive integer.".to_string(),
        ));
    }

    eprintln!("Reading markdown file {}", args.file_id);
    let client = ctx.client().await?;
    let path = format!("files/{}", util::seg(&args.file_id));
    let meta_query = [
        ("fields", "id,name,mimeType,size".to_string()),
        ("supportsAllDrives", "true".to_string()),
    ];

    let meta = client
        .get_json(Api::Drive, &path, &meta_query)
        .await
        .map_err(map_read_markdown_error)?;

    let mime_type = meta
        .get("mimeType")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("application/octet-stream");

    if mime_type.starts_with("application/vnd.google-apps.") {
        return Err(Error::User(format!(
            "File is a Google Workspace document ({mime_type}), not a native .md file. Use readDocument with this ID instead."
        )));
    }
    if !is_editable_markdown_mime(mime_type) {
        return Err(Error::User(format!(
            "File MIME type {mime_type} is not editable text. readMarkdownFile supports text files such as text/markdown."
        )));
    }

    let media_query = [
        ("alt", "media".to_string()),
        ("supportsAllDrives", "true".to_string()),
    ];
    let raw = client
        .get_text(Api::Drive, &path, &media_query)
        .await
        .map_err(map_read_markdown_error)?;

    let max_len = usize::try_from(args.max_length).unwrap_or(usize::MAX);
    let (content, truncated) = truncate_content(&raw, max_len);

    to_pretty_json(&ReadMarkdownFileOut {
        id: meta.get("id").cloned(),
        name: meta.get("name").cloned(),
        mime_type,
        size: meta.get("size").cloned(),
        truncated,
        content,
    })
}

// ============================================================================
// updateMarkdownFile
// ============================================================================

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct UpdateMarkdownFileArgs {
    file_id: String,
    content: String,
    #[serde(default)]
    append: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UpdateMarkdownFileOut {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mime_type: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    modified_time: Option<Value>,
}

fn map_update_markdown_error(err: Error) -> Error {
    match err {
        err @ (Error::User(_) | Error::Auth(_)) => err,
        other => match other.code() {
            Some(404) => Error::User("File not found. Check the file ID.".to_string()),
            _ => Error::User(format!(
                "Failed to update markdown file: {}",
                api_error_message(&other)
            )),
        },
    }
}

pub async fn update_markdown_file(ctx: &Ctx, args: Value) -> Result<String> {
    let args: UpdateMarkdownFileArgs = parse_args(args)?;
    util::validate_resource_id("fileId", &args.file_id)?;

    eprintln!(
        "Updating markdown file {}{}",
        args.file_id,
        if args.append { " (append)" } else { "" }
    );

    let client = ctx.client().await?;
    let path = format!("files/{}", util::seg(&args.file_id));
    let meta_query = [
        ("fields", "id,name,mimeType".to_string()),
        ("supportsAllDrives", "true".to_string()),
    ];

    let meta = client
        .get_json(Api::Drive, &path, &meta_query)
        .await
        .map_err(map_update_markdown_error)?;

    let mime_type = meta
        .get("mimeType")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("application/octet-stream");

    if mime_type.starts_with("application/vnd.google-apps.") {
        return Err(Error::User(format!(
            "File is a Google Workspace document ({mime_type}). Edit it with the Docs tools (modifyText, replaceRangeWithMarkdown) instead."
        )));
    }
    if !is_editable_markdown_mime(mime_type) {
        return Err(Error::User(format!(
            "File MIME type {mime_type} is not editable text."
        )));
    }
    if mime_type
        .bytes()
        .any(|b| b == b'\r' || b == b'\n' || b == 0)
    {
        return Err(Error::User(format!(
            "Invalid MIME type returned by Drive metadata: {mime_type:?}"
        )));
    }

    let next_content = if args.append {
        let media_query = [
            ("alt", "media".to_string()),
            ("supportsAllDrives", "true".to_string()),
        ];
        let prev = client
            .get_text(Api::Drive, &path, &media_query)
            .await
            .map_err(map_update_markdown_error)?;
        format!("{prev}{}", args.content)
    } else {
        args.content
    };

    let url = drive_upload_url(client, &path);
    let update_query = [
        ("uploadType", "media".to_string()),
        (
            "fields",
            "id,name,mimeType,webViewLink,modifiedTime".to_string(),
        ),
        ("supportsAllDrives", "true".to_string()),
    ];

    let updated = send_drive_upload(
        client,
        Method::PATCH,
        &url,
        &update_query,
        mime_type,
        next_content.into_bytes(),
    )
    .await
    .map_err(map_update_markdown_error)?;

    to_pretty_json(&UpdateMarkdownFileOut {
        id: updated.get("id").cloned(),
        name: updated.get("name").cloned(),
        mime_type: updated.get("mimeType").cloned(),
        url: updated.get("webViewLink").cloned(),
        modified_time: updated.get("modifiedTime").cloned(),
    })
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::auth::Auth;
    use crate::google::{Endpoints, GoogleClient};
    use wiremock::matchers::{
        body_json, body_string, body_string_contains, header, method, path, query_param,
        query_param_is_missing,
    };
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn test_ctx(server: &MockServer) -> Ctx {
        Ctx::with_token(Endpoints::mock(&server.uri()), "test-token")
    }

    #[test]
    fn markdown_filename_and_utf16_truncation_helpers() {
        assert_eq!(ensure_markdown_file_name("notes"), "notes.md");
        assert_eq!(ensure_markdown_file_name("  notes.MD  "), "notes.MD");
        assert_eq!(
            ensure_markdown_file_name("guide.markdown"),
            "guide.markdown"
        );

        assert!(is_editable_markdown_mime("text/markdown"));
        assert!(is_editable_markdown_mime("text/x-markdown"));
        assert!(is_editable_markdown_mime("text/plain"));
        assert!(is_editable_markdown_mime("text/csv"));
        assert!(!is_editable_markdown_mime("application/pdf"));

        // "a😀é日": UTF-16 lengths are 1 + 2 + 1 + 1 = 5.
        let sample = "a😀é日";
        assert_eq!(truncate_content(sample, 5), ("a😀é日", false));
        // Limit 2 stops before the 2-unit surrogate pair of '😀'.
        assert_eq!(truncate_content(sample, 2), ("a", true));
        assert_eq!(truncate_content(sample, 3), ("a😀", true));
        assert_eq!(truncate_content(sample, 4), ("a😀é", true));
    }

    #[tokio::test]
    async fn copy_file_uses_original_name_and_parents_by_default() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/orig-1"))
            .and(header("authorization", "Bearer test-token"))
            .and(query_param("fields", "name,parents"))
            .and(query_param("supportsAllDrives", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "name": "Quarterly Report",
                "parents": ["folder-src"]
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/drive/v3/files/orig-1/copy"))
            .and(header("authorization", "Bearer test-token"))
            .and(query_param("fields", "id,name,webViewLink"))
            .and(query_param("supportsAllDrives", "true"))
            .and(body_json(json!({
                "name": "Copy of Quarterly Report",
                "parents": ["folder-src"]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "copy-1",
                "name": "Copy of Quarterly Report",
                "webViewLink": "https://drive.example.com/file/d/copy-1"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let out = copy_file(&test_ctx(&server), json!({ "fileId": "orig-1" }))
            .await
            .expect("copy_file succeeds");

        let parsed: Value = serde_json::from_str(&out).unwrap();
        let keys: Vec<&str> = parsed
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, vec!["id", "name", "url"]);
        assert_eq!(parsed["id"], "copy-1");
        assert_eq!(parsed["name"], "Copy of Quarterly Report");
        assert_eq!(parsed["url"], "https://drive.example.com/file/d/copy-1");
    }

    #[tokio::test]
    async fn copy_file_overrides_metadata_validates_and_maps_errors() {
        let server = MockServer::start().await;
        let ctx = test_ctx(&server);

        assert!(matches!(
            copy_file(&ctx, json!({ "fileId": "../evil" }))
                .await
                .unwrap_err(),
            Error::User(_)
        ));
        assert!(matches!(
            copy_file(&ctx, json!({ "fileId": "" })).await.unwrap_err(),
            Error::User(_)
        ));
        assert!(matches!(
            copy_file(&ctx, json!({ "fileId": "f1", "extra": 1 }))
                .await
                .unwrap_err(),
            Error::User(_)
        ));

        Mock::given(method("GET"))
            .and(path("/drive/v3/files/orig-2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "name": "Draft",
                "parents": ["old-folder"]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/drive/v3/files/orig-2/copy"))
            .and(body_json(json!({
                "name": "Final Copy",
                "parents": ["dest-folder"]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "copy-2",
                "name": "Final Copy",
                "webViewLink": "https://drive.example.com/file/d/copy-2"
            })))
            .mount(&server)
            .await;

        let out = copy_file(
            &ctx,
            json!({
                "fileId": "orig-2",
                "newName": "Final Copy",
                "parentFolderId": "dest-folder"
            }),
        )
        .await
        .unwrap();
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["id"], "copy-2");

        Mock::given(method("GET"))
            .and(path("/drive/v3/files/missing"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "error": { "message": "Not Found" }
            })))
            .mount(&server)
            .await;
        let err_404 = copy_file(&ctx, json!({ "fileId": "missing" }))
            .await
            .unwrap_err();
        assert_eq!(
            err_404.to_string(),
            "Original file or destination folder not found. Check the IDs."
        );

        Mock::given(method("GET"))
            .and(path("/drive/v3/files/forbidden"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": { "message": "Forbidden" }
            })))
            .mount(&server)
            .await;
        let err_403 = copy_file(&ctx, json!({ "fileId": "forbidden" }))
            .await
            .unwrap_err();
        assert_eq!(
            err_403.to_string(),
            "Permission denied. Make sure you have read access to the original file and write access to the destination."
        );
    }

    #[tokio::test]
    async fn create_document_from_template_copies_and_applies_replacements() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/drive/v3/files/tmpl-1/copy"))
            .and(query_param("fields", "id,name,webViewLink"))
            .and(query_param("supportsAllDrives", "true"))
            .and(body_json(json!({
                "name": "Contract for Acme",
                "parents": ["folder-contracts"]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "doc-from-tmpl",
                "name": "Contract for Acme",
                "webViewLink": "https://docs.example.com/document/d/doc-from-tmpl"
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-from-tmpl:batchUpdate"))
            .and(body_json(json!({
                "requests": [
                    {
                        "replaceAllText": {
                            "containsText": { "text": "{{NAME}}", "matchCase": false },
                            "replaceText": "Alice"
                        }
                    },
                    {
                        "replaceAllText": {
                            "containsText": { "text": "{{DATE}}", "matchCase": false },
                            "replaceText": "2026-05-01"
                        }
                    }
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "documentId": "doc-from-tmpl"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let out = create_document_from_template(
            &test_ctx(&server),
            json!({
                "templateId": "tmpl-1",
                "newTitle": "Contract for Acme",
                "parentFolderId": "folder-contracts",
                "replacements": {
                    "{{NAME}}": "Alice",
                    "{{DATE}}": "2026-05-01"
                }
            }),
        )
        .await
        .expect("create_document_from_template succeeds");

        assert_eq!(
            out,
            "Successfully created document \"Contract for Acme\" from template (ID: doc-from-tmpl)\n\
             View Link: https://docs.example.com/document/d/doc-from-tmpl\n\n\
             Applied 2 text replacements to the document."
        );
    }

    #[tokio::test]
    async fn create_document_from_template_partial_write_and_validation() {
        let server = MockServer::start().await;
        let ctx = test_ctx(&server);

        assert!(matches!(
            create_document_from_template(&ctx, json!({ "templateId": "", "newTitle": "Valid" }))
                .await
                .unwrap_err(),
            Error::User(_)
        ));
        assert!(matches!(
            create_document_from_template(&ctx, json!({ "templateId": "tmpl-1", "newTitle": "" }))
                .await
                .unwrap_err(),
            Error::User(_)
        ));
        assert!(matches!(
            create_document_from_template(
                &ctx,
                json!({
                    "templateId": "tmpl-1",
                    "newTitle": "Title",
                    "replacements": { "{{N}}": 42 }
                })
            )
            .await
            .unwrap_err(),
            Error::User(_)
        ));

        // When batchUpdate fails, response reports that the document was created and replacements failed.
        Mock::given(method("POST"))
            .and(path("/drive/v3/files/tmpl-2/copy"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "doc-partial",
                "name": "Partial Doc",
                "webViewLink": "https://docs.example.com/document/d/doc-partial"
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-partial:batchUpdate"))
            .respond_with(ResponseTemplate::new(500).set_body_json(json!({
                "error": { "message": "Docs backend failed" }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let partial = create_document_from_template(
            &ctx,
            json!({
                "templateId": "tmpl-2",
                "newTitle": "Partial Doc",
                "replacements": { "{{A}}": "B" }
            }),
        )
        .await
        .unwrap();
        assert_eq!(
            partial,
            "Successfully created document \"Partial Doc\" from template (ID: doc-partial)\n\
             View Link: https://docs.example.com/document/d/doc-partial\n\n\
             Document created but failed to apply text replacements. You can make changes manually."
        );

        // If Drive returns an invalid documentId when replacements are requested, error mentions created doc.
        Mock::given(method("POST"))
            .and(path("/drive/v3/files/tmpl-bad-id/copy"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "..",
                "name": "Weird Doc",
                "webViewLink": "https://docs.example.com/document/d/weird"
            })))
            .mount(&server)
            .await;
        let bad_id_err = create_document_from_template(
            &ctx,
            json!({
                "templateId": "tmpl-bad-id",
                "newTitle": "Weird Doc",
                "replacements": { "{{A}}": "B" }
            }),
        )
        .await
        .unwrap_err();
        assert!(bad_id_err.to_string().contains("was created from template"));

        Mock::given(method("POST"))
            .and(path("/drive/v3/files/tmpl-missing/copy"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "error": { "message": "Not Found" }
            })))
            .mount(&server)
            .await;
        let err_404 = create_document_from_template(
            &ctx,
            json!({ "templateId": "tmpl-missing", "newTitle": "X" }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err_404.to_string(),
            "Template document or parent folder not found. Check the IDs."
        );

        Mock::given(method("POST"))
            .and(path("/drive/v3/files/tmpl-forbidden/copy"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": { "message": "Forbidden" }
            })))
            .mount(&server)
            .await;
        let err_403 = create_document_from_template(
            &ctx,
            json!({ "templateId": "tmpl-forbidden", "newTitle": "X" }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err_403.to_string(),
            "Permission denied. Make sure you have read access to the template and write access to the destination folder."
        );
    }

    #[tokio::test]
    async fn delete_file_trashes_and_permanently_deletes() {
        let server = MockServer::start().await;
        let ctx = test_ctx(&server);

        assert!(matches!(
            delete_file(&ctx, json!({ "fileId": "." }))
                .await
                .unwrap_err(),
            Error::User(_)
        ));

        Mock::given(method("GET"))
            .and(path("/drive/v3/files/f-trash"))
            .and(query_param("fields", "name,mimeType"))
            .and(query_param("supportsAllDrives", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "name": "Notes.txt",
                "mimeType": "text/plain"
            })))
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/drive/v3/files/f-trash"))
            .and(query_param("supportsAllDrives", "true"))
            .and(body_json(json!({ "trashed": true })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "id": "f-trash" })))
            .expect(1)
            .mount(&server)
            .await;

        let trash_out = delete_file(&ctx, json!({ "fileId": "f-trash" }))
            .await
            .unwrap();
        let trash_json: Value = serde_json::from_str(&trash_out).unwrap();
        let trash_keys: Vec<&str> = trash_json
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            trash_keys,
            vec!["success", "action", "fileId", "fileName", "type", "message"]
        );
        assert_eq!(trash_json["action"], "trashed");
        assert_eq!(trash_json["type"], "file");
        assert_eq!(
            trash_json["message"],
            "Moved file \"Notes.txt\" to trash. It can be restored from the trash."
        );

        Mock::given(method("GET"))
            .and(path("/drive/v3/files/folder-del"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "name": "Archive",
                "mimeType": "application/vnd.google-apps.folder"
            })))
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/drive/v3/files/folder-del"))
            .and(query_param("supportsAllDrives", "true"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let perm_out = delete_file(&ctx, json!({ "fileId": "folder-del", "permanent": true }))
            .await
            .unwrap();
        let perm_json: Value = serde_json::from_str(&perm_out).unwrap();
        assert_eq!(perm_json["action"], "permanently_deleted");
        assert_eq!(perm_json["type"], "folder");
        assert_eq!(
            perm_json["message"],
            "Permanently deleted folder \"Archive\"."
        );

        Mock::given(method("GET"))
            .and(path("/drive/v3/files/missing"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "error": { "message": "Not Found" }
            })))
            .mount(&server)
            .await;
        assert_eq!(
            delete_file(&ctx, json!({ "fileId": "missing" }))
                .await
                .unwrap_err()
                .to_string(),
            "File not found. Check the file ID."
        );

        Mock::given(method("GET"))
            .and(path("/drive/v3/files/forbidden-del"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": { "message": "Forbidden" }
            })))
            .mount(&server)
            .await;
        assert_eq!(
            delete_file(&ctx, json!({ "fileId": "forbidden-del" }))
                .await
                .unwrap_err()
                .to_string(),
            "Permission denied. Make sure you have delete access to this file."
        );
    }

    #[tokio::test]
    async fn get_folder_info_returns_metadata_and_checks_mime_type() {
        let server = MockServer::start().await;
        let ctx = test_ctx(&server);

        assert!(matches!(
            get_folder_info(&ctx, json!({ "folderId": "" }))
                .await
                .unwrap_err(),
            Error::User(_)
        ));

        Mock::given(method("GET"))
            .and(path("/drive/v3/files/fld-1"))
            .and(query_param(
                "fields",
                "id,name,mimeType,description,createdTime,modifiedTime,webViewLink,owners(displayName,emailAddress),lastModifyingUser(displayName),shared,parents",
            ))
            .and(query_param("supportsAllDrives", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "fld-1",
                "name": "Projects",
                "mimeType": "application/vnd.google-apps.folder",
                "createdTime": "2026-01-01T00:00:00Z",
                "modifiedTime": "2026-02-01T00:00:00Z",
                "owners": [{ "displayName": "Alice", "emailAddress": "alice@example.com" }],
                "lastModifyingUser": { "displayName": "Bob" },
                "shared": true,
                "webViewLink": "https://drive.example.com/drive/folders/fld-1",
                "parents": ["root"]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let out = get_folder_info(&ctx, json!({ "folderId": "fld-1" }))
            .await
            .unwrap();
        let parsed: Value = serde_json::from_str(&out).unwrap();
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
                "name",
                "createdTime",
                "modifiedTime",
                "owner",
                "lastModifyingUser",
                "shared",
                "url",
                "description",
                "parentFolderId",
            ]
        );
        assert_eq!(parsed["owner"], "Alice");
        assert_eq!(parsed["lastModifyingUser"], "Bob");
        assert_eq!(parsed["description"], Value::Null);
        assert_eq!(parsed["parentFolderId"], "root");

        Mock::given(method("GET"))
            .and(path("/drive/v3/files/not-a-folder"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "not-a-folder",
                "name": "Doc",
                "mimeType": "application/vnd.google-apps.document"
            })))
            .mount(&server)
            .await;
        let non_folder = get_folder_info(&ctx, json!({ "folderId": "not-a-folder" }))
            .await
            .unwrap_err();
        assert_eq!(
            non_folder.to_string(),
            "The specified ID does not belong to a folder."
        );

        Mock::given(method("GET"))
            .and(path("/drive/v3/files/missing-fld"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "error": { "message": "Not Found" }
            })))
            .mount(&server)
            .await;
        assert_eq!(
            get_folder_info(&ctx, json!({ "folderId": "missing-fld" }))
                .await
                .unwrap_err()
                .to_string(),
            "Folder not found (ID: missing-fld)."
        );

        Mock::given(method("GET"))
            .and(path("/drive/v3/files/forbidden-fld"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": { "message": "Forbidden" }
            })))
            .mount(&server)
            .await;
        assert_eq!(
            get_folder_info(&ctx, json!({ "folderId": "forbidden-fld" }))
                .await
                .unwrap_err()
                .to_string(),
            "Permission denied. Make sure you have access to this folder."
        );
    }

    #[tokio::test]
    async fn move_file_copies_and_moves_between_parents() {
        let server = MockServer::start().await;
        let ctx = test_ctx(&server);

        assert!(matches!(
            move_file(&ctx, json!({ "fileId": "f1", "newParentId": "" }))
                .await
                .unwrap_err(),
            Error::User(_)
        ));

        Mock::given(method("GET"))
            .and(path("/drive/v3/files/f-copy-loc"))
            .and(query_param("fields", "name,parents"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "name": "Spec.md",
                "parents": ["p1", "p2"]
            })))
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/drive/v3/files/f-copy-loc"))
            .and(query_param("addParents", "p3"))
            .and(query_param("fields", "id,name,parents"))
            .and(query_param("supportsAllDrives", "true"))
            .and(query_param_is_missing("removeParents"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "f-copy-loc",
                "name": "Spec.md",
                "parents": ["p1", "p2", "p3"]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let out_copy = move_file(&ctx, json!({ "fileId": "f-copy-loc", "newParentId": "p3" }))
            .await
            .unwrap();
        assert_eq!(
            out_copy,
            "Successfully copied \"Spec.md\" to new location.\nFile ID: f-copy-loc"
        );

        Mock::given(method("GET"))
            .and(path("/drive/v3/files/f-move-loc"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "name": "Spec.md",
                "parents": ["p1", "p2"]
            })))
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/drive/v3/files/f-move-loc"))
            .and(query_param("addParents", "p3"))
            .and(query_param("removeParents", "p1,p2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "f-move-loc",
                "name": "Spec.md",
                "parents": ["p3"]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let out_move = move_file(
            &ctx,
            json!({
                "fileId": "f-move-loc",
                "newParentId": "p3",
                "removeFromAllParents": true
            }),
        )
        .await
        .unwrap();
        assert_eq!(
            out_move,
            "Successfully moved \"Spec.md\" to new location.\nFile ID: f-move-loc"
        );

        Mock::given(method("GET"))
            .and(path("/drive/v3/files/missing-mv"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "error": { "message": "Not Found" }
            })))
            .mount(&server)
            .await;
        assert_eq!(
            move_file(&ctx, json!({ "fileId": "missing-mv", "newParentId": "p3" }))
                .await
                .unwrap_err()
                .to_string(),
            "File or destination folder not found. Check the IDs."
        );

        Mock::given(method("GET"))
            .and(path("/drive/v3/files/forbidden-mv"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": { "message": "Forbidden" }
            })))
            .mount(&server)
            .await;
        assert_eq!(
            move_file(
                &ctx,
                json!({ "fileId": "forbidden-mv", "newParentId": "p3" })
            )
            .await
            .unwrap_err()
            .to_string(),
            "Permission denied. Make sure you have write access to both source and destination."
        );
    }

    #[tokio::test]
    async fn create_markdown_file_handles_empty_and_multipart_uploads_without_retry() {
        let server = MockServer::start().await;
        let ctx = test_ctx(&server);

        assert!(matches!(
            create_markdown_file(&ctx, json!({ "title": "" }))
                .await
                .unwrap_err(),
            Error::User(_)
        ));

        // 1. Metadata-only (content omitted)
        Mock::given(method("POST"))
            .and(path("/drive/v3/files"))
            .and(query_param("fields", "id,name,mimeType,webViewLink"))
            .and(query_param("supportsAllDrives", "true"))
            .and(body_json(json!({
                "name": "readme.md",
                "mimeType": "text/markdown",
                "parents": ["fld-md"]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "md-empty",
                "name": "readme.md",
                "mimeType": "text/markdown",
                "webViewLink": "https://drive.example.com/file/d/md-empty"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let out_empty = create_markdown_file(
            &ctx,
            json!({ "title": "readme", "parentFolderId": "fld-md" }),
        )
        .await
        .unwrap();
        let parsed_empty: Value = serde_json::from_str(&out_empty).unwrap();
        assert_eq!(parsed_empty["id"], "md-empty");
        assert_eq!(parsed_empty["name"], "readme.md");

        // 2. Multipart upload (content provided)
        Mock::given(method("POST"))
            .and(path("/upload/drive/v3/files"))
            .and(query_param("uploadType", "multipart"))
            .and(query_param("fields", "id,name,mimeType,webViewLink"))
            .and(query_param("supportsAllDrives", "true"))
            .and(body_string_contains(
                "Content-Type: application/json; charset=UTF-8",
            ))
            .and(body_string_contains("Content-Type: text/markdown"))
            .and(body_string_contains("# Title\n\nBody"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "md-full",
                "name": "spec.markdown",
                "mimeType": "text/markdown",
                "webViewLink": "https://drive.example.com/file/d/md-full"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let out_full = create_markdown_file(
            &ctx,
            json!({
                "title": "spec.markdown",
                "content": "# Title\n\nBody"
            }),
        )
        .await
        .unwrap();
        let parsed_full: Value = serde_json::from_str(&out_full).unwrap();
        assert_eq!(parsed_full["id"], "md-full");
        assert_eq!(
            parsed_full["url"],
            "https://drive.example.com/file/d/md-full"
        );

        // 3. POST multipart must NEVER retry on 503
        let server_err = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/upload/drive/v3/files"))
            .respond_with(ResponseTemplate::new(503).set_body_json(json!({
                "error": { "message": "Backend unavailable" }
            })))
            .expect(1)
            .mount(&server_err)
            .await;
        let err = create_markdown_file(
            &test_ctx(&server_err),
            json!({ "title": "fail", "content": "hi" }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Failed to create markdown file: Backend unavailable"
        );

        Mock::given(method("POST"))
            .and(path("/drive/v3/files"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "error": { "message": "Not Found" }
            })))
            .mount(&server_err)
            .await;
        assert_eq!(
            create_markdown_file(
                &test_ctx(&server_err),
                json!({ "title": "note", "parentFolderId": "missing-fld" })
            )
            .await
            .unwrap_err()
            .to_string(),
            "Parent folder not found. Check the folder ID."
        );
    }

    #[tokio::test]
    async fn read_markdown_file_fetches_truncates_utf16_and_validates_mime() {
        let server = MockServer::start().await;
        let ctx = test_ctx(&server);

        assert!(matches!(
            read_markdown_file(&ctx, json!({ "fileId": "md-1", "maxLength": 0 }))
                .await
                .unwrap_err(),
            Error::User(_)
        ));

        Mock::given(method("GET"))
            .and(path("/drive/v3/files/md-1"))
            .and(query_param("fields", "id,name,mimeType,size"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "md-1",
                "name": "notes.md",
                "mimeType": "text/markdown",
                "size": "12"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/md-1"))
            .and(query_param("alt", "media"))
            .and(query_param("supportsAllDrives", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_string("Hi😀日本語"))
            .mount(&server)
            .await;

        // "Hi😀日本語" = 2 + 2 + 3 = 7 UTF-16 code units; maxLength=3 cannot fit '😀' (2 units).
        let out = read_markdown_file(&ctx, json!({ "fileId": "md-1", "maxLength": 3 }))
            .await
            .unwrap();
        let parsed: Value = serde_json::from_str(&out).unwrap();
        let keys: Vec<&str> = parsed
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            vec!["id", "name", "mimeType", "size", "truncated", "content"]
        );
        assert_eq!(parsed["truncated"], true);
        assert_eq!(parsed["content"], "Hi");
        assert_eq!(parsed["size"], "12");

        Mock::given(method("GET"))
            .and(path("/drive/v3/files/gdoc"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "gdoc",
                "name": "Doc",
                "mimeType": "application/vnd.google-apps.document"
            })))
            .mount(&server)
            .await;
        let gdoc_err = read_markdown_file(&ctx, json!({ "fileId": "gdoc" }))
            .await
            .unwrap_err();
        assert!(gdoc_err.to_string().contains("Use readDocument"));

        Mock::given(method("GET"))
            .and(path("/drive/v3/files/pdf"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "pdf",
                "name": "file.pdf",
                "mimeType": "application/pdf"
            })))
            .mount(&server)
            .await;
        let pdf_err = read_markdown_file(&ctx, json!({ "fileId": "pdf" }))
            .await
            .unwrap_err();
        assert!(pdf_err.to_string().contains("is not editable text"));

        Mock::given(method("GET"))
            .and(path("/drive/v3/files/missing-md"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "error": { "message": "Not Found" }
            })))
            .mount(&server)
            .await;
        assert_eq!(
            read_markdown_file(&ctx, json!({ "fileId": "missing-md" }))
                .await
                .unwrap_err()
                .to_string(),
            "File not found. Check the file ID."
        );
    }

    #[tokio::test]
    async fn update_markdown_file_replaces_appends_and_never_retries_patch_503() {
        let server = MockServer::start().await;
        let ctx = test_ctx(&server);

        // Append to text/plain file preserving text/plain Content-Type.
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/txt-1"))
            .and(query_param("fields", "id,name,mimeType"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "txt-1",
                "name": "log.txt",
                "mimeType": "text/plain"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/txt-1"))
            .and(query_param("alt", "media"))
            .respond_with(ResponseTemplate::new(200).set_body_string("Line 1\n"))
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/upload/drive/v3/files/txt-1"))
            .and(query_param("uploadType", "media"))
            .and(query_param(
                "fields",
                "id,name,mimeType,webViewLink,modifiedTime",
            ))
            .and(query_param("supportsAllDrives", "true"))
            .and(header("content-type", "text/plain"))
            .and(body_string("Line 1\nLine 2\n"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "txt-1",
                "name": "log.txt",
                "mimeType": "text/plain",
                "webViewLink": "https://drive.example.com/file/d/txt-1",
                "modifiedTime": "2026-05-01T12:00:00Z"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let out = update_markdown_file(
            &ctx,
            json!({
                "fileId": "txt-1",
                "content": "Line 2\n",
                "append": true
            }),
        )
        .await
        .unwrap();
        let parsed: Value = serde_json::from_str(&out).unwrap();
        let keys: Vec<&str> = parsed
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, vec!["id", "name", "mimeType", "url", "modifiedTime"]);
        assert_eq!(parsed["mimeType"], "text/plain");
        assert_eq!(parsed["modifiedTime"], "2026-05-01T12:00:00Z");

        // PATCH must not retry on 503.
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/md-503"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "md-503",
                "name": "fail.md",
                "mimeType": "text/markdown"
            })))
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/upload/drive/v3/files/md-503"))
            .respond_with(ResponseTemplate::new(503).set_body_json(json!({
                "error": { "message": "Unavailable" }
            })))
            .expect(1)
            .mount(&server)
            .await;
        let err_503 = update_markdown_file(&ctx, json!({ "fileId": "md-503", "content": "# New" }))
            .await
            .unwrap_err();
        assert_eq!(
            err_503.to_string(),
            "Failed to update markdown file: Unavailable"
        );

        Mock::given(method("GET"))
            .and(path("/drive/v3/files/missing-upd"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "error": { "message": "Not Found" }
            })))
            .mount(&server)
            .await;
        assert_eq!(
            update_markdown_file(&ctx, json!({ "fileId": "missing-upd", "content": "x" }))
                .await
                .unwrap_err()
                .to_string(),
            "File not found. Check the file ID."
        );

        Mock::given(method("GET"))
            .and(path("/drive/v3/files/gdoc-upd"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "gdoc-upd",
                "name": "Doc",
                "mimeType": "application/vnd.google-apps.document"
            })))
            .mount(&server)
            .await;
        let gdoc_upd_err =
            update_markdown_file(&ctx, json!({ "fileId": "gdoc-upd", "content": "x" }))
                .await
                .unwrap_err();
        assert!(gdoc_upd_err
            .to_string()
            .contains("Edit it with the Docs tools"));
    }

    #[tokio::test]
    async fn update_markdown_file_refreshes_token_once_on_401() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "expired-tok",
                "expires_in": 3600
            })))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "fresh-tok",
                "expires_in": 3600
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/drive/v3/files/md-401"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "md-401",
                "name": "auth.md",
                "mimeType": "text/markdown"
            })))
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/upload/drive/v3/files/md-401"))
            .and(header("authorization", "Bearer expired-tok"))
            .respond_with(ResponseTemplate::new(401).set_body_json(json!({
                "error": { "message": "Invalid Credentials" }
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/upload/drive/v3/files/md-401"))
            .and(header("authorization", "Bearer fresh-tok"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "md-401",
                "name": "auth.md",
                "mimeType": "text/markdown",
                "webViewLink": "https://drive.example.com/file/d/md-401",
                "modifiedTime": "2026-05-01T13:00:00Z"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let endpoints = Endpoints::mock(&server.uri());
        let auth = Arc::new(Auth::from_refresh_credentials(
            "cid",
            "csec",
            "rt-401",
            endpoints.oauth_token.clone(),
        ));
        let client = GoogleClient::new(auth, endpoints.clone());
        let ctx = Ctx::new(endpoints);
        let _ = ctx.client.set(client);

        let out = update_markdown_file(&ctx, json!({ "fileId": "md-401", "content": "# Updated" }))
            .await
            .expect("401 triggers single refresh and retry");
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["id"], "md-401");
    }

    #[tokio::test]
    async fn get_folder_info_propagates_auth_errors_without_rewrapping() {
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
            .and(path("/drive/v3/files/folder-auth"))
            .and(header("authorization", "Bearer stale-tok"))
            .respond_with(ResponseTemplate::new(401).set_body_json(json!({
                "error": { "code": 401, "message": "Invalid Credentials" }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let endpoints = Endpoints::mock(&server.uri());
        let auth = Arc::new(Auth::from_refresh_credentials(
            "cid",
            "csec",
            "rt-auth",
            endpoints.oauth_token.clone(),
        ));
        let client = GoogleClient::new(auth, endpoints.clone());
        let ctx = Ctx::new(endpoints);
        let _ = ctx.client.set(client);

        let err = get_folder_info(&ctx, json!({ "folderId": "folder-auth" }))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Auth(_)));
        assert!(err.to_string().contains("token refresh failed"));
    }
}
