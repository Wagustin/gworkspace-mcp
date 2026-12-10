//! Tools ported in this module: insertImage, insertPerson, insertRichLink, insertDateChip, listSmartChips.
//!
//! Differences from original-dist:
//! - Argument validation (`imageUrl`/`uri` URL format, `email` format, `index >= 1`, `width`/`height >= 1`,
//!   `date` timestamp parsing, and `APPS_SCRIPT_DEPLOYMENT_ID` resource ID check) runs before any Google API call.
//! - Local image upload validates image file extensions (`.jpg`, `.jpeg`, `.png`, `.gif`, `.bmp`, `.webp`, `.svg`),
//!   file existence, regular-file type (with `O_NOFOLLOW` on Unix), working-directory containment (refusing
//!   roots containing `$HOME` and hidden/unsafe path segments via `guards.rs`), and the 50 MiB size cap before
//!   calling Drive APIs, and sends multipart uploads to `/upload/drive/v3/files` derived from `Endpoints::drive`.
//! - Multi-step `insertImage` failures (Drive upload, public permission, `webContentLink` lookup, Docs `batchUpdate`,
//!   or Apps Script marker + execution) report which steps were already applied to Google Drive / Google Docs.
//! - `insertDateChip` parses ISO 8601 dates/timestamps deterministically: a date-only value resolves to UTC midnight,
//!   and a value that includes a time requires an explicit `Z` or `±HH:MM` designator.

use std::fs::OpenOptions;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use regex::Regex;
use reqwest::Method;
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::auth::Ctx;
use crate::docs_batch;
use crate::error::{Error, Result};
use crate::google::{extract_api_error_message, Api, Endpoints, GoogleClient};
use crate::guards;
use crate::util;

const UPLOAD_REQUEST_TIMEOUT: Duration = Duration::from_secs(300);
const SCRIPT_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_LOCAL_IMAGE_BYTES: usize = 50 * 1024 * 1024;

const SMART_CHIP_BODY_FIELDS: &str = "body(content(paragraph(elements(startIndex,endIndex,dateElement(dateId,dateElementProperties),richLink(richLinkId,richLinkProperties),person(personId,personProperties))),table(tableRows(tableCells(content(paragraph(elements(startIndex,endIndex,dateElement(dateId,dateElementProperties),richLink(richLinkId,richLinkProperties),person(personId,personProperties)))))))))";

fn parse_args<T: for<'de> Deserialize<'de>>(tool: &str, args: Value) -> Result<T> {
    serde_json::from_value(args)
        .map_err(|e| Error::User(format!("Invalid arguments for {tool}: {e}")))
}

fn validate_index(index: i64) -> Result<u32> {
    if index < 1 {
        return Err(Error::User(
            "index must be an integer greater than or equal to 1.".to_string(),
        ));
    }
    u32::try_from(index)
        .map_err(|_| Error::User("index exceeds supported 32-bit range.".to_string()))
}

fn non_empty_opt(opt: Option<&str>) -> Option<&str> {
    opt.filter(|s| !s.is_empty())
}

fn tab_suffix(tab_id: Option<&str>) -> String {
    match tab_id {
        Some(tid) => format!(" in tab {tid}"),
        None => String::new(),
    }
}

fn build_location(index: u32, tab_id: Option<&str>) -> Value {
    let mut loc = Map::new();
    loc.insert("index".to_string(), json!(index));
    if let Some(tid) = tab_id {
        loc.insert("tabId".to_string(), Value::String(tid.to_string()));
    }
    Value::Object(loc)
}

fn wrap_docs_error(action: &str, err: Error) -> Error {
    match err {
        e @ (Error::User(_) | Error::Auth(_) | Error::NotImplemented(_)) => e,
        Error::Api { status, message } => Error::User(format!(
            "Failed to {action}: Google API Error ({status}): {message}"
        )),
        Error::Io(e) => Error::User(format!("Failed to {action}: {e}")),
    }
}

async fn verify_document_tab(
    client: &GoogleClient,
    doc_id: &str,
    tab_id: &str,
    action: &str,
) -> Result<()> {
    let doc_path = format!("documents/{}", util::seg(doc_id));
    let query = [
        ("includeTabsContent", "true".to_string()),
        (
            "suggestionsViewMode",
            "PREVIEW_WITHOUT_SUGGESTIONS".to_string(),
        ),
        ("fields", docs_batch::TAB_BODY_END_INDEX_FIELDS.to_string()),
    ];
    let doc = client
        .get_json(Api::Docs, &doc_path, &query)
        .await
        .map_err(|err| match err {
            Error::Api { status: 404, .. } => {
                Error::User(format!("Document not found (ID: {doc_id}). Check the ID."))
            }
            Error::Api { status: 403, .. } => Error::User(format!(
                "Permission denied for document (ID: {doc_id}). Ensure the authenticated user has access."
            )),
            other => wrap_docs_error(action, other),
        })?;

    let tab = docs_batch::find_tab_by_id(&doc, tab_id)
        .ok_or_else(|| Error::User(format!("Tab with ID \"{tab_id}\" not found in document.")))?;
    if tab.get("documentTab").filter(|v| !v.is_null()).is_none() {
        return Err(Error::User(format!(
            "Tab \"{tab_id}\" does not have content (may not be a document tab)."
        )));
    }
    Ok(())
}

async fn execute_single_batch_update(
    client: &GoogleClient,
    doc_id: &str,
    request: Value,
    action: &str,
) -> Result<Value> {
    docs_batch::execute_batch_update(client, doc_id, vec![request], false)
        .await
        .map_err(|err| wrap_docs_error(action, err))
}

fn validate_url(field: &str, raw: &str, require_http: bool) -> Result<()> {
    let parsed = reqwest::Url::parse(raw)
        .map_err(|_| Error::User(format!("Invalid {field} URL format: {raw}")))?;
    if require_http && !matches!(parsed.scheme(), "http" | "https") {
        return Err(Error::User(format!(
            "Invalid {field} URL format: {raw} (must use http:// or https://)"
        )));
    }
    if !parsed.has_host() {
        return Err(Error::User(format!("Invalid {field} URL format: {raw}")));
    }
    Ok(())
}

fn is_valid_email(email: &str) -> bool {
    static EMAIL_RE: OnceLock<Regex> = OnceLock::new();
    let re = EMAIL_RE.get_or_init(|| {
        Regex::new(r"^[^\s@<>()\[\]\\,;:\x22]+@([A-Za-z0-9-]+\.)+[A-Za-z]{2,}$")
            .expect("valid email regex")
    });
    re.is_match(email)
}

// ============================================================================
// insertImage
// ============================================================================

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct InsertImageArgs {
    document_id: String,
    image_url: Option<String>,
    local_image_path: Option<String>,
    index: i64,
    width: Option<f64>,
    height: Option<f64>,
    tab_id: Option<String>,
}

struct LocalImageFile {
    file_name: String,
    mime_type: &'static str,
    bytes: Vec<u8>,
}

fn validate_dimension(field: &str, val: Option<f64>) -> Result<Option<f64>> {
    match val {
        Some(v) => {
            if !v.is_finite() || v < 1.0 {
                return Err(Error::User(format!(
                    "{field} must be a finite number greater than or equal to 1."
                )));
            }
            Ok(Some(v))
        }
        None => Ok(None),
    }
}

fn image_mime_type(path: &Path) -> Result<&'static str> {
    match path
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("jpg" | "jpeg") => Ok("image/jpeg"),
        Some("png") => Ok("image/png"),
        Some("gif") => Ok("image/gif"),
        Some("bmp") => Ok("image/bmp"),
        Some("webp") => Ok("image/webp"),
        Some("svg") => Ok("image/svg+xml"),
        _ => Err(Error::User(
            "Unsupported image file extension. Supported extensions: .jpg, .jpeg, .png, .gif, .bmp, .webp, .svg."
                .to_string(),
        )),
    }
}

fn read_local_image_blocking(
    raw_path: &str,
    base_dir: &Path,
    require_home: bool,
) -> Result<LocalImageFile> {
    let home = guards::home_dir_from_env();
    read_local_image_blocking_with_home(raw_path, base_dir, home.as_deref(), require_home)
}

fn read_local_image_blocking_with_home(
    raw_path: &str,
    base_dir: &Path,
    home: Option<&Path>,
    require_home: bool,
) -> Result<LocalImageFile> {
    if require_home || home.is_some() {
        guards::ensure_dir_not_home_with(base_dir, home)?;
    }

    let candidate = Path::new(raw_path);
    let _ = image_mime_type(candidate)?;
    let (real_target, stat) =
        guards::validate_existing_file_in_root(candidate, base_dir, "Image file")?;
    let mime_type = image_mime_type(&real_target)?;

    if stat.len() > MAX_LOCAL_IMAGE_BYTES as u64 {
        return Err(Error::User(format!(
            "Image file \"{raw_path}\" is {} bytes, exceeding the {MAX_LOCAL_IMAGE_BYTES}-byte (50 MiB) limit.",
            stat.len()
        )));
    }

    let file_name = candidate
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::User(format!("Invalid image file name: {raw_path}")))?
        .to_string();

    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts
        .open(&real_target)
        .map_err(|e| Error::User(format!("Failed to open image file \"{raw_path}\": {e}")))?;

    let opened = file.metadata()?;
    if !opened.is_file() {
        return Err(Error::User(format!(
            "Image file \"{raw_path}\" changed while opening."
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if opened.ino() != stat.ino() || opened.dev() != stat.dev() {
            return Err(Error::User(format!(
                "Image file \"{raw_path}\" changed while opening."
            )));
        }
    }

    if opened.len() > MAX_LOCAL_IMAGE_BYTES as u64 {
        return Err(Error::User(format!(
            "Image file \"{raw_path}\" is {} bytes, exceeding the {MAX_LOCAL_IMAGE_BYTES}-byte (50 MiB) limit.",
            opened.len()
        )));
    }

    let cap = usize::try_from(opened.len()).unwrap_or(MAX_LOCAL_IMAGE_BYTES);
    let mut bytes = Vec::with_capacity(cap);
    file.take((MAX_LOCAL_IMAGE_BYTES as u64).saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_LOCAL_IMAGE_BYTES {
        return Err(Error::User(format!(
            "Image file \"{raw_path}\" exceeds the {MAX_LOCAL_IMAGE_BYTES}-byte (50 MiB) limit."
        )));
    }

    Ok(LocalImageFile {
        file_name,
        mime_type,
        bytes,
    })
}

fn drive_upload_files_url(endpoints: &Endpoints) -> String {
    let base = endpoints.drive.trim_end_matches('/');
    if let Some(prefix) = base.strip_suffix("/drive/v3") {
        format!("{prefix}/upload/drive/v3/files")
    } else {
        format!("{base}/upload/drive/v3/files")
    }
}

fn script_run_url(endpoints: &Endpoints, deployment_id: &str) -> String {
    let base = endpoints.docs.trim_end_matches('/');
    let script_base = if base == "https://docs.googleapis.com/v1" {
        "https://script.googleapis.com/v1".to_string()
    } else if let Some(prefix) = base.strip_suffix("/docs/v1") {
        format!("{prefix}/script/v1")
    } else {
        format!("{base}/script/v1")
    };
    format!("{script_base}/scripts/{}:run", util::seg(deployment_id))
}

async fn parse_json_response(resp: reqwest::Response) -> Result<Value> {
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

async fn post_bytes_with_401_retry(
    client: &GoogleClient,
    url: &str,
    query: &[(&str, String)],
    content_type: &str,
    body: Vec<u8>,
    timeout: Duration,
) -> Result<Value> {
    let mut token = client
        .auth()
        .access_token_at(&client.endpoints().oauth_token)
        .await?;
    let mut auth_refreshed = false;

    loop {
        let resp = client
            .http()
            .post(url)
            .timeout(timeout)
            .bearer_auth(&token)
            .query(query)
            .header(reqwest::header::CONTENT_TYPE, content_type)
            .body(body.clone())
            .send()
            .await
            .map_err(|e| Error::Io(std::io::Error::other(e)))?;

        let status = resp.status();
        if status.is_success() {
            return parse_json_response(resp).await;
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

async fn upload_image_file_to_drive(
    client: &GoogleClient,
    local_image: &LocalImageFile,
    parent_folder_id: Option<&str>,
) -> Result<String> {
    let mut metadata = Map::new();
    metadata.insert(
        "name".to_string(),
        Value::String(local_image.file_name.clone()),
    );
    metadata.insert(
        "mimeType".to_string(),
        Value::String(local_image.mime_type.to_string()),
    );
    if let Some(pid) = parent_folder_id {
        metadata.insert("parents".to_string(), json!([pid]));
    }

    let meta_json = serde_json::to_string(&Value::Object(metadata))
        .map_err(|e| Error::User(format!("Failed to serialize upload metadata: {e}")))?;

    let boundary = format!("gwmcp-related-{}", util::rand_hex(16));
    let mut body = Vec::with_capacity(256 + meta_json.len() + local_image.bytes.len());
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(b"Content-Type: application/json; charset=UTF-8\r\n\r\n");
    body.extend_from_slice(meta_json.as_bytes());
    body.extend_from_slice(b"\r\n");
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(format!("Content-Type: {}\r\n\r\n", local_image.mime_type).as_bytes());
    body.extend_from_slice(&local_image.bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

    let url = drive_upload_files_url(client.endpoints());
    let query = [
        ("uploadType", "multipart".to_string()),
        ("fields", "id,webViewLink,webContentLink".to_string()),
        ("supportsAllDrives", "true".to_string()),
    ];
    let content_type = format!("multipart/related; boundary={boundary}");

    let upload_resp = post_bytes_with_401_retry(
        client,
        &url,
        &query,
        &content_type,
        body,
        UPLOAD_REQUEST_TIMEOUT,
    )
    .await
    .map_err(|err| wrap_docs_error("insert image", err))?;

    let file_id = upload_resp
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            Error::User("Failed to upload image to Drive - no file ID returned".to_string())
        })?;
    util::validate_resource_id("uploadedFileId", file_id)?;
    Ok(file_id.to_string())
}

async fn resolve_doc_parent_folder(client: &GoogleClient, doc_id: &str) -> Option<String> {
    let path = format!("files/{}", util::seg(doc_id));
    let query = [
        ("fields", "parents".to_string()),
        ("supportsAllDrives", "true".to_string()),
    ];
    match client.get_json(Api::Drive, &path, &query).await {
        Ok(info) => info
            .get("parents")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        Err(err) => {
            eprintln!("Could not determine document's parent folder, using Drive root: {err}");
            None
        }
    }
}

async fn make_drive_file_public_and_get_url(
    client: &GoogleClient,
    file_id: &str,
) -> Result<String> {
    let seg_id = util::seg(file_id);
    let perm_path = format!("files/{seg_id}/permissions");
    let perm_query = [("supportsAllDrives", "true".to_string())];
    let perm_body = json!({
        "role": "reader",
        "type": "anyone",
    });

    if let Err(err) = client
        .send_json(
            Method::POST,
            Api::Drive,
            &perm_path,
            &perm_query,
            Some(&perm_body),
        )
        .await
    {
        return Err(Error::User(format!(
            "Image was uploaded to Google Drive (fileId: {file_id}), but setting public read permission failed: {err}"
        )));
    }

    let get_path = format!("files/{seg_id}");
    let get_query = [
        ("fields", "webContentLink".to_string()),
        ("supportsAllDrives", "true".to_string()),
    ];
    let file_info = client
        .get_json(Api::Drive, &get_path, &get_query)
        .await
        .map_err(|err| {
            Error::User(format!(
                "Image was uploaded to Google Drive (fileId: {file_id}) and made publicly readable, \
                 but retrieving its public URL failed: {err}"
            ))
        })?;

    file_info
        .get("webContentLink")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            Error::User(format!(
                "Image was uploaded to Google Drive (fileId: {file_id}) and made publicly readable, \
                 but Drive API returned no webContentLink."
            ))
        })
}

async fn insert_image_via_apps_script(
    client: &GoogleClient,
    deployment_id: &str,
    doc_id: &str,
    drive_file_id: &str,
    index: u32,
    tab_id: Option<&str>,
) -> Result<()> {
    let marker = format!("[mcp-img-{drive_file_id}]");
    let marker_req = json!({
        "insertText": {
            "location": build_location(index, tab_id),
            "text": marker,
        }
    });

    if let Err(err) = execute_single_batch_update(client, doc_id, marker_req, "insert image").await
    {
        return Err(Error::User(format!(
            "Local image was uploaded to Google Drive (fileId: {drive_file_id}), \
             but inserting the image marker into document (ID: {doc_id}) failed: {err}"
        )));
    }

    let run_url = script_run_url(client.endpoints(), deployment_id);
    let payload = serde_json::to_vec(&json!({
        "function": "insertImageByFileId",
        "parameters": [doc_id, drive_file_id],
    }))
    .map_err(|e| Error::User(format!("Failed to serialize Apps Script request: {e}")))?;

    let resp = post_bytes_with_401_retry(
        client,
        &run_url,
        &[],
        "application/json",
        payload,
        SCRIPT_REQUEST_TIMEOUT,
    )
    .await
    .map_err(|err| {
        Error::User(format!(
            "Local image was uploaded to Google Drive (fileId: {drive_file_id}) and marker \
             \"{marker}\" was inserted at index {index} in document (ID: {doc_id}), \
             but Apps Script execution failed: {err}"
        ))
    })?;

    let result = resp.get("response").and_then(|r| r.get("result"));
    let succeeded = result
        .and_then(|r| r.get("success"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !succeeded {
        let msg = result
            .and_then(|r| r.get("message"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("Unknown Apps Script error");
        return Err(Error::User(format!(
            "Local image was uploaded to Google Drive (fileId: {drive_file_id}) and marker \
             \"{marker}\" was inserted at index {index} in document (ID: {doc_id}), \
             but Apps Script image insertion failed: {msg}"
        )));
    }

    Ok(())
}

pub async fn insert_image(ctx: &Ctx, args: Value) -> Result<String> {
    let deployment_id = std::env::var("APPS_SCRIPT_DEPLOYMENT_ID")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    insert_image_inner(ctx, args, None, deployment_id.as_deref()).await
}

async fn insert_image_inner(
    ctx: &Ctx,
    args: Value,
    base_dir_override: Option<&Path>,
    apps_script_deployment_id: Option<&str>,
) -> Result<String> {
    let parsed: InsertImageArgs = parse_args("insertImage", args)?;
    util::validate_resource_id("documentId", &parsed.document_id)?;
    let index = validate_index(parsed.index)?;
    let width = validate_dimension("width", parsed.width)?;
    let height = validate_dimension("height", parsed.height)?;
    let tab_id = non_empty_opt(parsed.tab_id.as_deref());

    let has_url = parsed.image_url.is_some();
    let has_local = non_empty_opt(parsed.local_image_path.as_deref()).is_some();

    if has_url && has_local {
        return Err(Error::User(
            "Provide only one of imageUrl or localImagePath, not both.".to_string(),
        ));
    }
    if !has_url && !has_local {
        return Err(Error::User(
            "Either imageUrl or localImagePath must be provided.".to_string(),
        ));
    }

    if let Some(ref url) = parsed.image_url {
        validate_url("imageUrl", url, true)?;
    }

    if let Some(dep_id) = apps_script_deployment_id.filter(|_| has_local) {
        util::validate_resource_id("APPS_SCRIPT_DEPLOYMENT_ID", dep_id)?;
    }

    let local_image = if let Some(local_path) = non_empty_opt(parsed.local_image_path.as_deref()) {
        let local_owned = local_path.to_string();
        let require_home = base_dir_override.is_none();
        let base_dir: PathBuf = match base_dir_override {
            Some(dir) => dir.to_path_buf(),
            None => std::env::current_dir().map_err(|e| {
                Error::User(format!("Cannot determine current working directory: {e}"))
            })?,
        };
        let loaded = tokio::task::spawn_blocking(move || {
            read_local_image_blocking(&local_owned, &base_dir, require_home)
        })
        .await
        .map_err(|e| {
            Error::Io(std::io::Error::other(format!(
                "Image read task failed: {e}"
            )))
        })??;
        Some(loaded)
    } else {
        None
    };

    let client = ctx.client().await?;
    if let Some(tid) = tab_id {
        verify_document_tab(client, &parsed.document_id, tid, "insert image").await?;
    }

    let (resolved_url, uploaded_file_id) = if let Some(ref image_file) = local_image {
        let parent_folder = resolve_doc_parent_folder(client, &parsed.document_id).await;
        let drive_file_id =
            upload_image_file_to_drive(client, image_file, parent_folder.as_deref()).await?;

        if let Some(dep_id) = apps_script_deployment_id {
            insert_image_via_apps_script(
                client,
                dep_id,
                &parsed.document_id,
                &drive_file_id,
                index,
                tab_id,
            )
            .await?;
            return Ok(format!(
                "Successfully inserted local image at index {index} via Apps Script{}.",
                tab_suffix(tab_id)
            ));
        }

        let public_url = make_drive_file_public_and_get_url(client, &drive_file_id).await?;
        (public_url, Some(drive_file_id))
    } else {
        (parsed.image_url.unwrap_or_default(), None)
    };

    let request = build_insert_inline_image_request(index, &resolved_url, width, height, tab_id);
    if let Err(err) =
        execute_single_batch_update(client, &parsed.document_id, request, "insert image").await
    {
        if let Some(drive_file_id) = uploaded_file_id {
            return Err(Error::User(format!(
                "Image was already uploaded to Google Drive (fileId: {drive_file_id}) and made \
                 publicly readable, but inserting it into document (ID: {}) failed: {err}",
                parsed.document_id
            )));
        }
        return Err(err);
    }

    let size_info = format_size_info(width, height);
    Ok(format!(
        "Successfully inserted image at index {index}{size_info}{}.",
        tab_suffix(tab_id)
    ))
}

fn format_size_info(width: Option<f64>, height: Option<f64>) -> String {
    match (width, height) {
        (Some(w), Some(h)) => format!(" with size {w}x{h}pt"),
        _ => String::new(),
    }
}

fn build_insert_inline_image_request(
    index: u32,
    uri: &str,
    width: Option<f64>,
    height: Option<f64>,
    tab_id: Option<&str>,
) -> Value {
    let mut inner = Map::new();
    inner.insert("location".to_string(), build_location(index, tab_id));
    inner.insert("uri".to_string(), Value::String(uri.to_string()));
    if let (Some(w), Some(h)) = (width, height) {
        inner.insert(
            "objectSize".to_string(),
            json!({
                "height": { "magnitude": h, "unit": "PT" },
                "width": { "magnitude": w, "unit": "PT" },
            }),
        );
    }
    json!({ "insertInlineImage": Value::Object(inner) })
}

// ============================================================================
// insertPerson
// ============================================================================

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct InsertPersonArgs {
    document_id: String,
    index: i64,
    email: String,
    name: Option<String>,
    tab_id: Option<String>,
}

pub async fn insert_person(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: InsertPersonArgs = parse_args("insertPerson", args)?;
    util::validate_resource_id("documentId", &parsed.document_id)?;
    let index = validate_index(parsed.index)?;
    if !is_valid_email(&parsed.email) {
        return Err(Error::User(format!(
            "Invalid email address: \"{}\"",
            parsed.email
        )));
    }
    let tab_id = non_empty_opt(parsed.tab_id.as_deref());

    let client = ctx.client().await?;
    if let Some(tid) = tab_id {
        verify_document_tab(client, &parsed.document_id, tid, "insert person chip").await?;
    }

    let mut person_props = Map::new();
    person_props.insert("email".to_string(), Value::String(parsed.email));
    if let Some(name) = parsed.name {
        person_props.insert("name".to_string(), Value::String(name));
    }

    let request = json!({
        "insertPerson": {
            "location": build_location(index, tab_id),
            "personProperties": Value::Object(person_props),
        }
    });

    execute_single_batch_update(client, &parsed.document_id, request, "insert person chip").await?;

    Ok(format!(
        "Successfully inserted a person chip at index {index}{}.",
        tab_suffix(tab_id)
    ))
}

// ============================================================================
// insertRichLink
// ============================================================================

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct InsertRichLinkArgs {
    document_id: String,
    index: i64,
    uri: String,
    mime_type: Option<String>,
    title: Option<String>,
    tab_id: Option<String>,
}

pub async fn insert_rich_link(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: InsertRichLinkArgs = parse_args("insertRichLink", args)?;
    util::validate_resource_id("documentId", &parsed.document_id)?;
    let index = validate_index(parsed.index)?;
    validate_url("uri", &parsed.uri, false)?;
    let tab_id = non_empty_opt(parsed.tab_id.as_deref());

    let client = ctx.client().await?;
    if let Some(tid) = tab_id {
        verify_document_tab(client, &parsed.document_id, tid, "insert rich link").await?;
    }

    let mut link_props = Map::new();
    link_props.insert("uri".to_string(), Value::String(parsed.uri));
    if let Some(mime_type) = parsed.mime_type {
        link_props.insert("mimeType".to_string(), Value::String(mime_type));
    }
    if let Some(title) = parsed.title {
        link_props.insert("title".to_string(), Value::String(title));
    }

    let request = json!({
        "insertRichLink": {
            "location": build_location(index, tab_id),
            "richLinkProperties": Value::Object(link_props),
        }
    });

    execute_single_batch_update(client, &parsed.document_id, request, "insert rich link").await?;

    Ok(format!(
        "Successfully inserted a rich link at index {index}{}.",
        tab_suffix(tab_id)
    ))
}

// ============================================================================
// insertDateChip
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
enum DateFormat {
    #[serde(rename = "DATE_FORMAT_UNSPECIFIED")]
    Unspecified,
    #[serde(rename = "DATE_FORMAT_MONTH_DAY_ABBREVIATED")]
    MonthDayAbbreviated,
    #[serde(rename = "DATE_FORMAT_MONTH_DAY_FULL")]
    MonthDayFull,
    #[serde(rename = "DATE_FORMAT_MONTH_DAY_YEAR_ABBREVIATED")]
    MonthDayYearAbbreviated,
    #[serde(rename = "DATE_FORMAT_ISO8601")]
    Iso8601,
}

impl DateFormat {
    fn as_str(self) -> &'static str {
        match self {
            Self::Unspecified => "DATE_FORMAT_UNSPECIFIED",
            Self::MonthDayAbbreviated => "DATE_FORMAT_MONTH_DAY_ABBREVIATED",
            Self::MonthDayFull => "DATE_FORMAT_MONTH_DAY_FULL",
            Self::MonthDayYearAbbreviated => "DATE_FORMAT_MONTH_DAY_YEAR_ABBREVIATED",
            Self::Iso8601 => "DATE_FORMAT_ISO8601",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
enum TimeFormat {
    #[serde(rename = "TIME_FORMAT_UNSPECIFIED")]
    Unspecified,
    #[serde(rename = "TIME_FORMAT_DISABLED")]
    Disabled,
    #[serde(rename = "TIME_FORMAT_HOUR_MINUTE")]
    HourMinute,
    #[serde(rename = "TIME_FORMAT_HOUR_MINUTE_TIMEZONE")]
    HourMinuteTimezone,
}

impl TimeFormat {
    fn as_str(self) -> &'static str {
        match self {
            Self::Unspecified => "TIME_FORMAT_UNSPECIFIED",
            Self::Disabled => "TIME_FORMAT_DISABLED",
            Self::HourMinute => "TIME_FORMAT_HOUR_MINUTE",
            Self::HourMinuteTimezone => "TIME_FORMAT_HOUR_MINUTE_TIMEZONE",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct InsertDateChipArgs {
    document_id: String,
    index: i64,
    date: String,
    time_zone_id: Option<String>,
    locale: Option<String>,
    date_format: Option<DateFormat>,
    time_format: Option<TimeFormat>,
    tab_id: Option<String>,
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

fn parse_two_digits(s: &str) -> Option<u32> {
    let b = s.as_bytes();
    if b.len() != 2 || !b[0].is_ascii_digit() || !b[1].is_ascii_digit() {
        return None;
    }
    Some(u32::from(b[0] - b'0') * 10 + u32::from(b[1] - b'0'))
}

fn parse_four_digits(s: &str) -> Option<(u32, u32)> {
    let b = s.as_bytes();
    if b.len() != 4 || !b.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let hi = u32::from(b[0] - b'0') * 10 + u32::from(b[1] - b'0');
    let lo = u32::from(b[2] - b'0') * 10 + u32::from(b[3] - b'0');
    Some((hi, lo))
}

fn to_google_timestamp(raw: &str) -> Result<String> {
    let invalid = || Error::User(format!("Invalid date/time value: \"{raw}\""));
    let s = raw.trim();
    if s.is_empty() {
        return Err(invalid());
    }

    let (date_part, time_part) = match s.split_once(['T', 't', ' ']) {
        Some((d, t)) => (d, Some(t)),
        None => (s, None),
    };

    let mut date_parts = date_part.split('-');
    let year_str = date_parts.next().ok_or_else(invalid)?;
    let month_str = date_parts.next().ok_or_else(invalid)?;
    let day_str = date_parts.next().ok_or_else(invalid)?;
    if date_parts.next().is_some()
        || year_str.len() != 4
        || !year_str.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(invalid());
    }

    let year: i64 = year_str.parse().map_err(|_| invalid())?;
    if !(1..=9999).contains(&year) {
        return Err(invalid());
    }
    let month = parse_two_digits(month_str).ok_or_else(invalid)?;
    let day = parse_two_digits(day_str).ok_or_else(invalid)?;
    if !(1..=12).contains(&month) || day == 0 || day > days_in_month(year, month) {
        return Err(invalid());
    }

    let (hour, min, sec, millis, offset_secs) = match time_part {
        None => (0u32, 0u32, 0u32, 0u32, 0i64),
        Some(tp) => {
            if tp.is_empty() {
                return Err(invalid());
            }
            let (clock_and_frac, offset_secs) = if let Some(stripped) = tp.strip_suffix(['Z', 'z'])
            {
                (stripped, 0i64)
            } else if let Some(pos) = tp.rfind(['+', '-']) {
                let (left, tz) = tp.split_at(pos);
                let sign = if tz.starts_with('-') { -1i64 } else { 1i64 };
                let tz_digits = tz.strip_prefix(['+', '-']).unwrap_or("");
                let (oh, om) = if let Some((h, m)) = tz_digits.split_once(':') {
                    (
                        parse_two_digits(h).ok_or_else(invalid)?,
                        parse_two_digits(m).ok_or_else(invalid)?,
                    )
                } else {
                    parse_four_digits(tz_digits).ok_or_else(invalid)?
                };
                if oh > 23 || om > 59 {
                    return Err(invalid());
                }
                (left, sign * (i64::from(oh) * 3600 + i64::from(om) * 60))
            } else {
                return Err(Error::User(format!(
                    "Date/time value \"{raw}\" requires an explicit time zone designator: append \"Z\" or an offset such as \"+09:00\", e.g. \"2026-05-07T15:30:00+09:00\"."
                )));
            };

            let (hms, frac_ms) = match clock_and_frac.split_once('.') {
                Some((left, right)) => {
                    if right.is_empty() || !right.bytes().all(|b| b.is_ascii_digit()) {
                        return Err(invalid());
                    }
                    let mut ms_val = 0u32;
                    let mut weight = 100u32;
                    for b in right.bytes().take(3) {
                        ms_val += u32::from(b - b'0') * weight;
                        weight /= 10;
                    }
                    (left, ms_val)
                }
                None => (clock_and_frac, 0u32),
            };

            let mut hms_parts = hms.split(':');
            let hour = hms_parts
                .next()
                .and_then(parse_two_digits)
                .ok_or_else(invalid)?;
            let min = hms_parts
                .next()
                .and_then(parse_two_digits)
                .ok_or_else(invalid)?;
            let sec = match hms_parts.next() {
                Some(sec_str) => parse_two_digits(sec_str).ok_or_else(invalid)?,
                None => 0,
            };
            if hms_parts.next().is_some() || hour > 23 || min > 59 || sec > 59 {
                return Err(invalid());
            }
            (hour, min, sec, frac_ms, offset_secs)
        }
    };

    let days = days_from_civil(year, month, day);
    let local_secs = days * 86_400 + i64::from(hour) * 3600 + i64::from(min) * 60 + i64::from(sec);
    let utc_secs = local_secs - offset_secs;
    if !(-62_135_596_800..=253_402_300_799).contains(&utc_secs) {
        return Err(invalid());
    }
    Ok(util::format_utc_iso_millis(utc_secs, millis))
}

pub async fn insert_date_chip(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: InsertDateChipArgs = parse_args("insertDateChip", args)?;
    util::validate_resource_id("documentId", &parsed.document_id)?;
    let index = validate_index(parsed.index)?;
    let timestamp = to_google_timestamp(&parsed.date)?;
    let tab_id = non_empty_opt(parsed.tab_id.as_deref());

    let client = ctx.client().await?;
    if let Some(tid) = tab_id {
        verify_document_tab(client, &parsed.document_id, tid, "insert date chip").await?;
    }

    let mut date_props = Map::new();
    date_props.insert("timestamp".to_string(), Value::String(timestamp));
    if let Some(tz) = parsed.time_zone_id {
        date_props.insert("timeZoneId".to_string(), Value::String(tz));
    }
    if let Some(locale) = parsed.locale {
        date_props.insert("locale".to_string(), Value::String(locale));
    }
    if let Some(df) = parsed.date_format {
        date_props.insert(
            "dateFormat".to_string(),
            Value::String(df.as_str().to_string()),
        );
    }
    if let Some(tf) = parsed.time_format {
        date_props.insert(
            "timeFormat".to_string(),
            Value::String(tf.as_str().to_string()),
        );
    }

    let request = json!({
        "insertDate": {
            "location": build_location(index, tab_id),
            "dateElementProperties": Value::Object(date_props),
        }
    });

    execute_single_batch_update(client, &parsed.document_id, request, "insert date chip").await?;

    Ok(format!(
        "Successfully inserted a date chip at index {index}{}.",
        tab_suffix(tab_id)
    ))
}

// ============================================================================
// listSmartChips + smartChipHelpers
// ============================================================================

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ListSmartChipsArgs {
    document_id: String,
    tab_id: Option<String>,
}

fn get_content_source<'a>(doc: &'a Value, tab_id: Option<&str>) -> &'a [Value] {
    if let Some(tid) = tab_id {
        return docs_batch::find_tab_by_id(doc, tid)
            .and_then(|t| t.get("documentTab"))
            .and_then(|dt| dt.get("body"))
            .and_then(|b| b.get("content"))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
    }
    if let Some(content) = doc
        .get("body")
        .and_then(|b| b.get("content"))
        .and_then(Value::as_array)
    {
        return content.as_slice();
    }
    doc.get("tabs")
        .and_then(Value::as_array)
        .and_then(|tabs| tabs.first())
        .and_then(|tab| tab.get("documentTab"))
        .and_then(|dt| dt.get("body"))
        .and_then(|b| b.get("content"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn merge_chip_properties(
    id_key: &str,
    id_value: Option<&Value>,
    nested_props: Option<&Value>,
) -> Value {
    let mut props = Map::new();
    props.insert(id_key.to_string(), id_value.cloned().unwrap_or(Value::Null));
    if let Some(obj) = nested_props.and_then(Value::as_object) {
        for (k, v) in obj {
            props.insert(k.clone(), v.clone());
        }
    }
    Value::Object(props)
}

fn build_chip_entry(chip_type: &str, pe: &Value, text: Option<&Value>, properties: Value) -> Value {
    json!({
        "type": chip_type,
        "startIndex": pe.get("startIndex").cloned().unwrap_or(Value::Null),
        "endIndex": pe.get("endIndex").cloned().unwrap_or(Value::Null),
        "text": text.cloned().unwrap_or(Value::Null),
        "properties": properties,
    })
}

fn visit_smart_chip_content(content: &[Value], out: &mut Vec<Value>) {
    for element in content {
        if let Some(elements) = element
            .get("paragraph")
            .and_then(|p| p.get("elements"))
            .and_then(Value::as_array)
        {
            for pe in elements {
                if let Some(date_el) = pe.get("dateElement").filter(|v| !v.is_null()) {
                    let props = date_el.get("dateElementProperties");
                    out.push(build_chip_entry(
                        "date",
                        pe,
                        props.and_then(|p| p.get("displayText")),
                        merge_chip_properties("dateId", date_el.get("dateId"), props),
                    ));
                }
                if let Some(rich_link) = pe.get("richLink").filter(|v| !v.is_null()) {
                    let props = rich_link.get("richLinkProperties");
                    out.push(build_chip_entry(
                        "richLink",
                        pe,
                        props.and_then(|p| p.get("title")),
                        merge_chip_properties("richLinkId", rich_link.get("richLinkId"), props),
                    ));
                }
                if let Some(person) = pe.get("person").filter(|v| !v.is_null()) {
                    let props = person.get("personProperties");
                    let text = props
                        .and_then(|p| p.get("name"))
                        .filter(|v| !v.is_null())
                        .or_else(|| props.and_then(|p| p.get("email")));
                    out.push(build_chip_entry(
                        "person",
                        pe,
                        text,
                        merge_chip_properties("personId", person.get("personId"), props),
                    ));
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
                            visit_smart_chip_content(cell_content, out);
                        }
                    }
                }
            }
        }
    }
}

fn extract_smart_chips(doc: &Value, tab_id: Option<&str>) -> Vec<Value> {
    let content = get_content_source(doc, tab_id);
    let mut chips = Vec::new();
    visit_smart_chip_content(content, &mut chips);
    chips
}

pub async fn list_smart_chips(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: ListSmartChipsArgs = parse_args("listSmartChips", args)?;
    util::validate_resource_id("documentId", &parsed.document_id)?;
    let tab_id = non_empty_opt(parsed.tab_id.as_deref());

    let fields = match tab_id {
        Some(_) => {
            docs_batch::build_tabs_field_mask(&format!("documentTab({SMART_CHIP_BODY_FIELDS})"))
        }
        None => SMART_CHIP_BODY_FIELDS.to_string(),
    };

    let mut query = Vec::with_capacity(2);
    if tab_id.is_some() {
        query.push(("includeTabsContent", "true".to_string()));
    }
    query.push(("fields", fields));

    let client = ctx.client().await?;
    let path = format!("documents/{}", util::seg(&parsed.document_id));
    let doc = client
        .get_json(Api::Docs, &path, &query)
        .await
        .map_err(|err| match err {
            Error::Api { status: 404, .. } => {
                Error::User(format!("Document not found (ID: {}).", parsed.document_id))
            }
            Error::Api { status: 403, .. } => Error::User(format!(
                "Permission denied for document (ID: {}).",
                parsed.document_id
            )),
            other => wrap_docs_error("list smart chips", other),
        })?;

    let chips = extract_smart_chips(&doc, tab_id);
    serde_json::to_string_pretty(&json!({ "smartChips": chips }))
        .map_err(|e| Error::User(format!("Failed to serialize smart chips: {e}")))
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, File};
    use tempfile::TempDir;
    use wiremock::matchers::{body_json, header, method, path, query_param};
    use wiremock::{Match, Mock, MockServer, Request, ResponseTemplate};

    struct BodyBytesContain(&'static [u8]);

    impl Match for BodyBytesContain {
        fn matches(&self, request: &Request) -> bool {
            !self.0.is_empty()
                && request
                    .body
                    .windows(self.0.len())
                    .any(|window| window == self.0)
        }
    }

    fn mock_ctx(server: &MockServer) -> Ctx {
        Ctx::with_token(Endpoints::mock(&server.uri()), "test-token")
    }

    #[tokio::test]
    async fn insert_image_url_with_size_and_tab_sends_expected_requests() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-img"))
            .and(header("authorization", "Bearer test-token"))
            .and(query_param("includeTabsContent", "true"))
            .and(query_param(
                "suggestionsViewMode",
                "PREVIEW_WITHOUT_SUGGESTIONS",
            ))
            .and(query_param("fields", docs_batch::TAB_BODY_END_INDEX_FIELDS))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "tabs": [
                    {
                        "tabProperties": { "tabId": "t.1" },
                        "documentTab": { "body": { "content": [{ "endIndex": 10 }] } }
                    }
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-img:batchUpdate"))
            .and(body_json(json!({
                "requests": [
                    {
                        "insertInlineImage": {
                            "location": { "index": 5, "tabId": "t.1" },
                            "uri": "https://example.com/photo.png",
                            "objectSize": {
                                "height": { "magnitude": 120.0, "unit": "PT" },
                                "width": { "magnitude": 240.0, "unit": "PT" }
                            }
                        }
                    }
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let out = insert_image_inner(
            &mock_ctx(&server),
            json!({
                "documentId": "doc-img",
                "imageUrl": "https://example.com/photo.png",
                "index": 5,
                "width": 240,
                "height": 120,
                "tabId": "t.1"
            }),
            None,
            None,
        )
        .await
        .expect("insert image url ok");

        assert_eq!(
            out,
            "Successfully inserted image at index 5 with size 240x120pt in tab t.1."
        );
    }

    #[tokio::test]
    async fn insert_image_local_file_uploads_shares_and_inserts() {
        let server = MockServer::start().await;
        let tmp = TempDir::new().expect("tempdir");
        let img_path = tmp.path().join("diagram.png");
        let png_bytes = b"\x89PNG\r\n\x1a\nfake-png";
        fs::write(&img_path, png_bytes).expect("write png");

        Mock::given(method("GET"))
            .and(path("/drive/v3/files/doc-local"))
            .and(query_param("fields", "parents"))
            .and(query_param("supportsAllDrives", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "parents": ["folder-9"]
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/upload/drive/v3/files"))
            .and(query_param("uploadType", "multipart"))
            .and(query_param("fields", "id,webViewLink,webContentLink"))
            .and(query_param("supportsAllDrives", "true"))
            .and(BodyBytesContain(b"Content-Type: image/png"))
            .and(BodyBytesContain(br#""name":"diagram.png""#))
            .and(BodyBytesContain(br#""parents":["folder-9"]"#))
            .and(BodyBytesContain(b"\x89PNG\r\n\x1a\nfake-png"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "img-file-1",
                "webViewLink": "https://drive.example.com/file/d/img-file-1/view"
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/drive/v3/files/img-file-1/permissions"))
            .and(query_param("supportsAllDrives", "true"))
            .and(body_json(json!({
                "role": "reader",
                "type": "anyone"
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "id": "perm-1" })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/drive/v3/files/img-file-1"))
            .and(query_param("fields", "webContentLink"))
            .and(query_param("supportsAllDrives", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "webContentLink": "https://drive.example.com/uc?id=img-file-1"
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-local:batchUpdate"))
            .and(body_json(json!({
                "requests": [
                    {
                        "insertInlineImage": {
                            "location": { "index": 1 },
                            "uri": "https://drive.example.com/uc?id=img-file-1"
                        }
                    }
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let out = insert_image_inner(
            &mock_ctx(&server),
            json!({
                "documentId": "doc-local",
                "localImagePath": img_path.to_string_lossy(),
                "index": 1
            }),
            Some(tmp.path()),
            None,
        )
        .await
        .expect("local image insert ok");

        assert_eq!(out, "Successfully inserted image at index 1.");
    }

    #[tokio::test]
    async fn insert_image_local_file_partial_write_reports_uploaded_drive_file() {
        let server = MockServer::start().await;
        let tmp = TempDir::new().expect("tempdir");
        let img_path = tmp.path().join("photo.jpg");
        fs::write(&img_path, b"jpeg-data").expect("write jpg");

        Mock::given(method("GET"))
            .and(path("/drive/v3/files/doc-part"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/upload/drive/v3/files"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "img-partial-1"
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/drive/v3/files/img-partial-1/permissions"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": { "message": "Sharing forbidden" }
            })))
            .mount(&server)
            .await;

        let err = insert_image_inner(
            &mock_ctx(&server),
            json!({
                "documentId": "doc-part",
                "localImagePath": img_path.to_string_lossy(),
                "index": 2
            }),
            Some(tmp.path()),
            None,
        )
        .await
        .expect_err("permission failure after upload");
        assert!(err.to_string().contains("img-partial-1"));
        assert!(err.to_string().contains("uploaded to Google Drive"));

        // Now succeed permissions + get link, but fail batchUpdate.
        let server2 = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/doc-part2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .mount(&server2)
            .await;
        Mock::given(method("POST"))
            .and(path("/upload/drive/v3/files"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "img-partial-2"
            })))
            .mount(&server2)
            .await;
        Mock::given(method("POST"))
            .and(path("/drive/v3/files/img-partial-2/permissions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .mount(&server2)
            .await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/img-partial-2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "webContentLink": "https://drive.example.com/uc?id=img-partial-2"
            })))
            .mount(&server2)
            .await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-part2:batchUpdate"))
            .respond_with(ResponseTemplate::new(500).set_body_json(json!({
                "error": { "message": "Backend error" }
            })))
            .mount(&server2)
            .await;

        let err2 = insert_image_inner(
            &mock_ctx(&server2),
            json!({
                "documentId": "doc-part2",
                "localImagePath": img_path.to_string_lossy(),
                "index": 2
            }),
            Some(tmp.path()),
            None,
        )
        .await
        .expect_err("batchUpdate failure after upload");
        assert!(err2.to_string().contains("img-partial-2"));
        assert!(err2.to_string().contains("publicly readable"));
    }

    #[tokio::test]
    async fn insert_image_apps_script_happy_path_and_partial_write() {
        let server = MockServer::start().await;
        let tmp = TempDir::new().expect("tempdir");
        let img_path = tmp.path().join("chart.webp");
        fs::write(&img_path, b"webp-bytes").expect("write webp");

        Mock::given(method("GET"))
            .and(path("/drive/v3/files/doc-as"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/upload/drive/v3/files"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "img-as-1"
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-as:batchUpdate"))
            .and(body_json(json!({
                "requests": [{
                    "insertText": {
                        "location": { "index": 3 },
                        "text": "[mcp-img-img-as-1]"
                    }
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/script/v1/scripts/deploy-1:run"))
            .and(body_json(json!({
                "function": "insertImageByFileId",
                "parameters": ["doc-as", "img-as-1"]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "response": { "result": { "success": true } }
            })))
            .mount(&server)
            .await;

        let out = insert_image_inner(
            &mock_ctx(&server),
            json!({
                "documentId": "doc-as",
                "localImagePath": img_path.to_string_lossy(),
                "index": 3
            }),
            Some(tmp.path()),
            Some("deploy-1"),
        )
        .await
        .expect("apps script insert ok");
        assert_eq!(
            out,
            "Successfully inserted local image at index 3 via Apps Script."
        );

        // Partial write when Apps Script execution reports failure after marker insertion
        let server2 = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/doc-as2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .mount(&server2)
            .await;
        Mock::given(method("POST"))
            .and(path("/upload/drive/v3/files"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "img-as-2"
            })))
            .mount(&server2)
            .await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-as2:batchUpdate"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .mount(&server2)
            .await;
        Mock::given(method("POST"))
            .and(path("/script/v1/scripts/deploy-1:run"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "response": { "result": { "success": false, "message": "Marker missing" } }
            })))
            .mount(&server2)
            .await;

        let err = insert_image_inner(
            &mock_ctx(&server2),
            json!({
                "documentId": "doc-as2",
                "localImagePath": img_path.to_string_lossy(),
                "index": 3
            }),
            Some(tmp.path()),
            Some("deploy-1"),
        )
        .await
        .expect_err("apps script failure");
        assert!(err.to_string().contains("img-as-2"));
        assert!(err.to_string().contains("[mcp-img-img-as-2]"));
        assert!(err.to_string().contains("Marker missing"));
    }

    #[tokio::test]
    async fn insert_image_validates_inputs_and_working_directory_containment() {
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
        let tmp = TempDir::new().expect("tempdir");
        let workdir = tmp.path().join("work");
        fs::create_dir_all(&workdir).expect("create workdir");
        let outside = tmp.path().join("secret.png");
        fs::write(&outside, b"png").expect("write outside");

        for payload in [
            json!({ "documentId": "doc-1", "index": 1 }),
            json!({ "documentId": "doc-1", "imageUrl": "https://example.com/a.png", "localImagePath": "a.png", "index": 1 }),
            json!({ "documentId": "doc-1", "imageUrl": "not-a-url", "index": 1 }),
            json!({ "documentId": "doc-1", "imageUrl": "ftp://example.com/a.png", "index": 1 }),
            json!({ "documentId": "doc-1", "imageUrl": "https://example.com/a.png", "index": 0 }),
            json!({ "documentId": "doc-1", "imageUrl": "https://example.com/a.png", "index": 1, "width": 0 }),
            json!({ "documentId": "doc-1", "imageUrl": "https://example.com/a.png", "index": 1, "extra": true }),
            json!({ "documentId": "..", "imageUrl": "https://example.com/a.png", "index": 1 }),
            json!({ "documentId": "doc-1", "localImagePath": "missing.png", "index": 1 }),
            json!({ "documentId": "doc-1", "localImagePath": outside.to_string_lossy(), "index": 1 }),
        ] {
            let err = insert_image_inner(&ctx, payload, Some(&workdir), None)
                .await
                .expect_err("invalid input must fail");
            assert!(matches!(err, Error::User(_)));
        }
    }

    #[tokio::test]
    async fn insert_image_rejects_non_images_hidden_segments_home_root_and_oversized_files() {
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
        let tmp = TempDir::new().expect("tempdir");
        let workdir = tmp.path().join("work");
        fs::create_dir_all(&workdir).expect("create workdir");

        fs::write(workdir.join(".env"), b"SECRET=1").unwrap();
        fs::write(workdir.join(".hidden.png"), b"png").unwrap();
        fs::create_dir_all(workdir.join(".ssh")).unwrap();
        fs::write(workdir.join(".ssh").join("id_rsa.png"), b"key").unwrap();
        fs::write(workdir.join("notes.txt"), b"hello").unwrap();
        fs::write(workdir.join("noext"), b"hello").unwrap();
        fs::write(workdir.join("desktop.ini"), b"[.ShellClassInfo]").unwrap();

        let big_path = workdir.join("big.png");
        let big_file = File::create(&big_path).unwrap();
        big_file
            .set_len((MAX_LOCAL_IMAGE_BYTES + 1) as u64)
            .unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(workdir.join(".env"), workdir.join("alias.png")).unwrap();
        }

        let mut bad_paths = vec![
            ".env",
            ".hidden.png",
            ".ssh/id_rsa.png",
            "notes.txt",
            "noext",
            "desktop.ini",
            "big.png",
        ];
        if cfg!(unix) {
            bad_paths.push("alias.png");
        }

        for bad in bad_paths {
            let err = insert_image_inner(
                &ctx,
                json!({ "documentId": "doc-1", "localImagePath": bad, "index": 1 }),
                Some(&workdir),
                None,
            )
            .await
            .expect_err("unsafe or non-image local path must fail");
            assert!(
                matches!(err, Error::User(_)),
                "expected Error::User for {bad}"
            );
        }

        // Reject $HOME (and ancestors of $HOME) as base_dir, as well as missing HOME when required.
        let home = tmp.path().join("home").join("user");
        let nested_work = home.join("images");
        fs::create_dir_all(&nested_work).unwrap();
        fs::write(nested_work.join("ok.png"), b"png").unwrap();
        fs::write(home.join("home_img.png"), b"png").unwrap();

        assert!(
            read_local_image_blocking_with_home("home_img.png", &home, Some(&home), true).is_err()
        );
        assert!(read_local_image_blocking_with_home(
            "home/user/home_img.png",
            tmp.path(),
            Some(&home),
            true
        )
        .is_err());
        assert!(read_local_image_blocking_with_home("ok.png", &nested_work, None, true).is_err());
        assert!(
            read_local_image_blocking_with_home("ok.png", &nested_work, Some(&home), true).is_ok()
        );
    }

    #[tokio::test]
    async fn insert_person_happy_path_validation_and_error_mapping() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-p1:batchUpdate"))
            .and(body_json(json!({
                "requests": [
                    {
                        "insertPerson": {
                            "location": { "index": 4 },
                            "personProperties": {
                                "email": "alice@example.com"
                            }
                        }
                    }
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let out = insert_person(
            &mock_ctx(&server),
            json!({
                "documentId": "doc-p1",
                "index": 4,
                "email": "alice@example.com"
            }),
        )
        .await
        .expect("insert person ok");
        assert_eq!(out, "Successfully inserted a person chip at index 4.");

        // With tabId and name
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-p2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "tabs": [{
                    "tabProperties": { "tabId": "t.2" },
                    "documentTab": { "body": { "content": [{ "endIndex": 8 }] } }
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-p2:batchUpdate"))
            .and(body_json(json!({
                "requests": [
                    {
                        "insertPerson": {
                            "location": { "index": 4, "tabId": "t.2" },
                            "personProperties": {
                                "email": "bob@example.com",
                                "name": "Bob"
                            }
                        }
                    }
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let out2 = insert_person(
            &mock_ctx(&server),
            json!({
                "documentId": "doc-p2",
                "index": 4,
                "email": "bob@example.com",
                "name": "Bob",
                "tabId": "t.2"
            }),
        )
        .await
        .expect("insert person tab ok");
        assert_eq!(
            out2,
            "Successfully inserted a person chip at index 4 in tab t.2."
        );

        // Error mapping: 404 on batchUpdate and missing tab
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-missing:batchUpdate"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "error": { "message": "Requested entity was not found." }
            })))
            .mount(&server)
            .await;

        let err_404 = insert_person(
            &mock_ctx(&server),
            json!({ "documentId": "doc-missing", "index": 1, "email": "alice@example.com" }),
        )
        .await
        .expect_err("404");
        assert_eq!(
            err_404.to_string(),
            "Document not found (ID: doc-missing). Check the ID."
        );

        let err_email = insert_person(
            &mock_ctx(&server),
            json!({ "documentId": "doc-p1", "index": 1, "email": "not-an-email" }),
        )
        .await
        .expect_err("invalid email");
        assert!(err_email.to_string().contains("Invalid email"));
    }

    #[tokio::test]
    async fn insert_rich_link_happy_path_validation_and_error_mapping() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-rl"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "tabs": [{
                    "tabProperties": { "tabId": "t.3" },
                    "documentTab": { "body": { "content": [{ "endIndex": 5 }] } }
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-rl:batchUpdate"))
            .and(body_json(json!({
                "requests": [
                    {
                        "insertRichLink": {
                            "location": { "index": 2, "tabId": "t.3" },
                            "richLinkProperties": {
                                "uri": "https://drive.example.com/file/d/f1/view",
                                "mimeType": "application/pdf",
                                "title": "Spec PDF"
                            }
                        }
                    }
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let out = insert_rich_link(
            &mock_ctx(&server),
            json!({
                "documentId": "doc-rl",
                "index": 2,
                "uri": "https://drive.example.com/file/d/f1/view",
                "mimeType": "application/pdf",
                "title": "Spec PDF",
                "tabId": "t.3"
            }),
        )
        .await
        .expect("insert rich link ok");
        assert_eq!(
            out,
            "Successfully inserted a rich link at index 2 in tab t.3."
        );

        // Minimal without optional fields
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-rl-min:batchUpdate"))
            .and(body_json(json!({
                "requests": [
                    {
                        "insertRichLink": {
                            "location": { "index": 1 },
                            "richLinkProperties": {
                                "uri": "https://docs.example.com/document/d/d1/edit"
                            }
                        }
                    }
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let out_min = insert_rich_link(
            &mock_ctx(&server),
            json!({
                "documentId": "doc-rl-min",
                "index": 1,
                "uri": "https://docs.example.com/document/d/d1/edit"
            }),
        )
        .await
        .expect("minimal rich link ok");
        assert_eq!(out_min, "Successfully inserted a rich link at index 1.");

        // Error mapping 403 and invalid URI
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-rl-403:batchUpdate"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": { "message": "Forbidden" }
            })))
            .mount(&server)
            .await;

        let err_403 = insert_rich_link(
            &mock_ctx(&server),
            json!({ "documentId": "doc-rl-403", "index": 1, "uri": "https://example.com/x" }),
        )
        .await
        .expect_err("403");
        assert!(err_403.to_string().contains("Permission denied"));

        let err_uri = insert_rich_link(
            &mock_ctx(&server),
            json!({ "documentId": "doc-rl", "index": 1, "uri": "not-a-uri" }),
        )
        .await
        .expect_err("invalid uri");
        assert!(err_uri.to_string().contains("Invalid uri URL format"));
    }

    #[tokio::test]
    async fn insert_date_chip_happy_path_timestamp_parsing_and_validation() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-dc"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "tabs": [{
                    "tabProperties": { "tabId": "t.4" },
                    "documentTab": { "body": { "content": [{ "endIndex": 12 }] } }
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/doc-dc:batchUpdate"))
            .and(body_json(json!({
                "requests": [
                    {
                        "insertDate": {
                            "location": { "index": 7, "tabId": "t.4" },
                            "dateElementProperties": {
                                "timestamp": "2026-05-07T06:30:00.000Z",
                                "timeZoneId": "Asia/Tokyo",
                                "locale": "ja",
                                "dateFormat": "DATE_FORMAT_ISO8601",
                                "timeFormat": "TIME_FORMAT_HOUR_MINUTE"
                            }
                        }
                    }
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let out = insert_date_chip(
            &mock_ctx(&server),
            json!({
                "documentId": "doc-dc",
                "index": 7,
                "date": "2026-05-07T15:30:00+09:00",
                "timeZoneId": "Asia/Tokyo",
                "locale": "ja",
                "dateFormat": "DATE_FORMAT_ISO8601",
                "timeFormat": "TIME_FORMAT_HOUR_MINUTE",
                "tabId": "t.4"
            }),
        )
        .await
        .expect("insert date chip ok");
        assert_eq!(
            out,
            "Successfully inserted a date chip at index 7 in tab t.4."
        );

        assert_eq!(
            to_google_timestamp("2026-05-07").unwrap(),
            "2026-05-07T00:00:00.000Z"
        );
        assert_eq!(
            to_google_timestamp("2026-05-07T15:30:00.25Z").unwrap(),
            "2026-05-07T15:30:00.250Z"
        );
        assert!(to_google_timestamp("2023-02-29").is_err());
        assert!(to_google_timestamp("not-a-date").is_err());

        let err_bad_date = insert_date_chip(
            &mock_ctx(&server),
            json!({ "documentId": "doc-dc", "index": 1, "date": "bad-date" }),
        )
        .await
        .expect_err("invalid date");
        assert!(err_bad_date.to_string().contains("Invalid date/time value"));

        let err_bad_enum = insert_date_chip(
            &mock_ctx(&server),
            json!({
                "documentId": "doc-dc",
                "index": 1,
                "date": "2026-05-07",
                "dateFormat": "NO_SUCH_FORMAT"
            }),
        )
        .await
        .expect_err("invalid enum");
        assert!(err_bad_enum.to_string().contains("Invalid arguments"));
    }

    #[tokio::test]
    async fn list_smart_chips_extracts_body_and_table_chips_and_tabs() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-chips"))
            .and(query_param("fields", SMART_CHIP_BODY_FIELDS))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "body": {
                    "content": [
                        {
                            "paragraph": {
                                "elements": [
                                    {
                                        "startIndex": 1,
                                        "endIndex": 2,
                                        "dateElement": {
                                            "dateId": "d1",
                                            "dateElementProperties": {
                                                "displayText": "May 7, 2026",
                                                "timestamp": "2026-05-07T00:00:00Z"
                                            }
                                        }
                                    },
                                    {
                                        "startIndex": 3,
                                        "endIndex": 4,
                                        "person": {
                                            "personId": "p1",
                                            "personProperties": {
                                                "email": "alice@example.com"
                                            }
                                        }
                                    }
                                ]
                            }
                        },
                        {
                            "table": {
                                "tableRows": [
                                    {
                                        "tableCells": [
                                            {
                                                "content": [
                                                    {
                                                        "paragraph": {
                                                            "elements": [
                                                                {
                                                                    "startIndex": 10,
                                                                    "endIndex": 11,
                                                                    "richLink": {
                                                                        "richLinkId": "r1",
                                                                        "richLinkProperties": {
                                                                            "title": "Design Doc",
                                                                            "uri": "https://docs.example.com/document/d/1"
                                                                        }
                                                                    }
                                                                }
                                                            ]
                                                        }
                                                    }
                                                ]
                                            }
                                        ]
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

        let out = list_smart_chips(&mock_ctx(&server), json!({ "documentId": "doc-chips" }))
            .await
            .expect("list smart chips ok");

        let parsed: Value = serde_json::from_str(&out).expect("valid json");
        let chips = parsed["smartChips"].as_array().expect("array");
        assert_eq!(chips.len(), 3);
        assert_eq!(chips[0]["type"], "date");
        assert_eq!(chips[0]["text"], "May 7, 2026");
        assert_eq!(chips[0]["properties"]["dateId"], "d1");
        assert_eq!(chips[1]["type"], "person");
        assert_eq!(chips[1]["text"], "alice@example.com");
        assert_eq!(chips[1]["properties"]["personId"], "p1");
        assert_eq!(chips[2]["type"], "richLink");
        assert_eq!(chips[2]["text"], "Design Doc");
        assert_eq!(chips[2]["properties"]["richLinkId"], "r1");

        let reqs = server.received_requests().await.expect("reqs");
        assert!(!reqs[0]
            .url
            .query_pairs()
            .any(|(k, _)| k == "includeTabsContent"));

        // Verify tabId mode sends includeTabsContent=true and searches childTabs
        let expected_tab_fields =
            docs_batch::build_tabs_field_mask(&format!("documentTab({SMART_CHIP_BODY_FIELDS})"));
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-chips-tab"))
            .and(query_param("includeTabsContent", "true"))
            .and(query_param("fields", expected_tab_fields))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "tabs": [
                    {
                        "tabProperties": { "tabId": "t.0" },
                        "childTabs": [
                            {
                                "tabProperties": { "tabId": "t.child" },
                                "documentTab": {
                                    "body": {
                                        "content": [{
                                            "paragraph": {
                                                "elements": [{
                                                    "startIndex": 2,
                                                    "endIndex": 3,
                                                    "person": {
                                                        "personId": "p2",
                                                        "personProperties": {
                                                            "name": "Bob",
                                                            "email": "bob@example.com"
                                                        }
                                                    }
                                                }]
                                            }
                                        }]
                                    }
                                }
                            }
                        ]
                    }
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let out_tab = list_smart_chips(
            &mock_ctx(&server),
            json!({ "documentId": "doc-chips-tab", "tabId": "t.child" }),
        )
        .await
        .expect("list smart chips tab ok");
        let parsed_tab: Value = serde_json::from_str(&out_tab).expect("valid json");
        assert_eq!(parsed_tab["smartChips"][0]["text"], "Bob");
        assert_eq!(parsed_tab["smartChips"][0]["properties"]["personId"], "p2");

        // Fallback to tabs[0] when tabId is omitted and body is absent, plus missing tabId returns empty
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-chips-fallback"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "tabs": [{
                    "tabProperties": { "tabId": "t.0" },
                    "documentTab": {
                        "body": {
                            "content": [{
                                "paragraph": {
                                    "elements": [{
                                        "startIndex": 1,
                                        "endIndex": 2,
                                        "dateElement": {
                                            "dateId": "d-tab0",
                                            "dateElementProperties": { "displayText": "Today" }
                                        }
                                    }]
                                }
                            }]
                        }
                    }
                }]
            })))
            .mount(&server)
            .await;

        let out_fb = list_smart_chips(
            &mock_ctx(&server),
            json!({ "documentId": "doc-chips-fallback" }),
        )
        .await
        .expect("tabs[0] fallback ok");
        let parsed_fb: Value = serde_json::from_str(&out_fb).expect("valid json");
        assert_eq!(parsed_fb["smartChips"][0]["properties"]["dateId"], "d-tab0");

        let out_missing_tab = list_smart_chips(
            &mock_ctx(&server),
            json!({ "documentId": "doc-chips-fallback", "tabId": "no-such-tab" }),
        )
        .await
        .expect("missing tab returns empty list");
        let parsed_missing: Value = serde_json::from_str(&out_missing_tab).expect("valid json");
        assert_eq!(parsed_missing["smartChips"], json!([]));

        // Error mapping: 404 and 403
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-404"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "error": { "message": "Not found" }
            })))
            .mount(&server)
            .await;
        let err_404 = list_smart_chips(&mock_ctx(&server), json!({ "documentId": "doc-404" }))
            .await
            .expect_err("404");
        assert_eq!(err_404.to_string(), "Document not found (ID: doc-404).");

        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc-403"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": { "message": "Forbidden" }
            })))
            .mount(&server)
            .await;
        let err_403 = list_smart_chips(&mock_ctx(&server), json!({ "documentId": "doc-403" }))
            .await
            .expect_err("403");
        assert_eq!(
            err_403.to_string(),
            "Permission denied for document (ID: doc-403)."
        );
    }

    #[tokio::test]
    async fn insert_date_chip_requires_zone_designator_for_date_times() {
        let server = MockServer::start().await;

        let date_only = to_google_timestamp("2026-05-07").expect("date only");
        assert_eq!(date_only, "2026-05-07T00:00:00.000Z");

        let with_z = to_google_timestamp("2026-05-07T15:30:00Z").expect("Z");
        assert_eq!(with_z, "2026-05-07T15:30:00.000Z");

        let offset_input = "2026-05-07T15:30:00-03:00";
        let with_offset = to_google_timestamp(offset_input).expect("offset");
        assert_eq!(with_offset, "2026-05-07T18:30:00.000Z");

        for raw in ["2026-05-07T15:30", "2026-05-07 15:30:00"] {
            let err = to_google_timestamp(raw).expect_err("missing designator");
            let msg = err.to_string();
            assert!(msg.starts_with("Date/time value "));
            assert!(msg.contains("requires an explicit time zone designator"));
        }

        // Rejection happens before any Google API call.
        let err = insert_date_chip(
            &mock_ctx(&server),
            json!({ "documentId": "doc-dc-tz", "index": 1, "date": "2026-05-07T15:30" }),
        )
        .await
        .expect_err("zone-less date-time rejected");
        assert!(err.to_string().contains("time zone designator"));
        let requests = server.received_requests().await.expect("requests");
        assert!(requests.is_empty());
    }

    #[tokio::test]
    async fn insert_date_chip_rejects_years_outside_0001_to_9999() {
        let server = MockServer::start().await;

        assert_eq!(
            to_google_timestamp("0001-01-01T00:00:00Z").expect("min year"),
            "0001-01-01T00:00:00.000Z"
        );
        assert_eq!(
            to_google_timestamp("9999-12-31T23:59:59.999Z").expect("max year"),
            "9999-12-31T23:59:59.999Z"
        );

        for out_of_range in [
            "0000-01-01T00:00:00+02:00",
            "0000-12-31T23:00:00-02:00",
            "0001-01-01T00:00:00+02:00",
            "9999-12-31T23:00:00-02:00",
        ] {
            let err = to_google_timestamp(out_of_range).expect_err("year out of range");
            assert!(err.to_string().contains("Invalid date/time value"));
        }

        let err = insert_date_chip(
            &mock_ctx(&server),
            json!({
                "documentId": "doc-dc-range",
                "index": 1,
                "date": "9999-12-31T23:00:00-02:00"
            }),
        )
        .await
        .expect_err("year 10000 UTC rejected before API call");
        assert!(err.to_string().contains("Invalid date/time value"));
        assert!(server
            .received_requests()
            .await
            .expect("requests")
            .is_empty());
    }
}
