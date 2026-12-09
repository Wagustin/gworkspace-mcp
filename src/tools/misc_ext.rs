//! Tools ported in this module: quickAddEvent, createAppsScriptProject, getAppsScriptContent, updateAppsScriptContent.
//!
//! Differences from `@a-bonus/google-docs-mcp` (v2.1.2):
//! - `validate_resource_id` rejects empty strings, `"."`, and `".."` for `calendarId` (in
//!   `quickAddEvent`) and `scriptId` (in `getAppsScriptContent`, `updateAppsScriptContent`, and step 2
//!   of `createAppsScriptProject`) before issuing HTTP requests.
//! - Apps Script API v1 base URL (`https://script.googleapis.com/v1`, or `<mock_base>/script/v1`
//!   when `Endpoints::mock` is active) is derived from `GoogleClient::endpoints()` locally in this
//!   module without adding an `Api::Script` variant to `src/google.rs`.
//! - In `quickAddEvent`, if the API response omits `summary`, the `message` string interpolates `""`
//!   rather than `"undefined"`, and absent response fields (`id`, `summary`, `start`, `end`,
//!   `htmlLink`) are omitted just as in `JSON.stringify`.
//! - `GET` and `PUT` Apps Script requests retry up to 3 attempts on 408/429/5xx or transient network
//!   errors, while `POST` requests (`quickAddEvent`, `projects.create`) never retry except for a
//!   single token refresh on HTTP 401.

use std::time::Duration;

use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::auth::Ctx;
use crate::error::{Error, Result};
use crate::google::{
    backoff_duration, extract_api_error_message, is_retryable_reqwest_error, is_retryable_status,
    Api, Endpoints, GoogleClient,
};
use crate::util;

const MAX_RETRY_ATTEMPTS: usize = 3;
const JSON_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const MANIFEST_FILE_NAME: &str = "appsscript";
const DEFAULT_MANIFEST_SOURCE: &str = "{\n  \"timeZone\": \"Etc/GMT\",\n  \"dependencies\": {},\n  \"exceptionLogging\": \"STACKDRIVER\",\n  \"runtimeVersion\": \"V8\"\n}";

fn default_primary() -> String {
    "primary".to_string()
}

fn default_true() -> bool {
    true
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

fn script_base_url(endpoints: &Endpoints) -> String {
    if endpoints.docs == "https://docs.googleapis.com/v1" {
        "https://script.googleapis.com/v1".to_string()
    } else if let Some(prefix) = endpoints.docs.strip_suffix("/docs/v1") {
        format!("{prefix}/script/v1")
    } else {
        "https://script.googleapis.com/v1".to_string()
    }
}

async fn send_script_json(
    client: &GoogleClient,
    method: Method,
    path: &str,
    query: &[(&str, String)],
    body: Option<&Value>,
) -> Result<Value> {
    let base = script_base_url(client.endpoints());
    let path = path.trim_start_matches('/');
    let url = format!("{base}/{path}");

    let mut token = client
        .auth()
        .access_token_at(&client.endpoints().oauth_token)
        .await?;

    let is_retryable = matches!(
        method,
        Method::GET | Method::HEAD | Method::PUT | Method::DELETE
    );
    let max_attempts = if is_retryable { MAX_RETRY_ATTEMPTS } else { 1 };

    let mut attempt = 0usize;
    let mut auth_refreshed = false;
    loop {
        let mut req = client
            .http()
            .request(method.clone(), &url)
            .bearer_auth(&token)
            .timeout(JSON_REQUEST_TIMEOUT);
        if !query.is_empty() {
            req = req.query(query);
        }
        if let Some(json_body) = body {
            req = req.json(json_body);
        }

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
                if is_retryable_status(status) && attempt + 1 < max_attempts {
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
                if is_retryable_reqwest_error(&err) && attempt + 1 < max_attempts {
                    tokio::time::sleep(backoff_duration(attempt)).await;
                    attempt += 1;
                    continue;
                }
                return Err(Error::Io(std::io::Error::other(err)));
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
enum SendUpdates {
    All,
    ExternalOnly,
    #[default]
    None,
}

impl SendUpdates {
    fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::ExternalOnly => "externalOnly",
            Self::None => "none",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct QuickAddEventArgs {
    #[serde(default = "default_primary")]
    calendar_id: String,
    text: String,
    #[serde(default)]
    send_updates: SendUpdates,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct QuickAddEventOut {
    success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    start: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    end: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    html_link: Option<Value>,
    message: String,
}

/// Creates a calendar event from a natural-language string using Google Calendar's quick-add parser.
pub async fn quick_add_event(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: QuickAddEventArgs = parse_args(args)?;
    util::validate_resource_id("calendarId", &parsed.calendar_id)?;

    let client = ctx.client().await?;
    eprintln!(
        "Quick-adding event on {}: \"{}\"",
        parsed.calendar_id, parsed.text
    );

    let query = [
        ("text", parsed.text.clone()),
        ("sendUpdates", parsed.send_updates.as_str().to_string()),
    ];
    let path = format!(
        "calendars/{}/events/quickAdd",
        util::seg(&parsed.calendar_id)
    );
    let event = client
        .send_json(Method::POST, Api::Calendar, &path, &query, None)
        .await
        .map_err(|err| {
            let msg = api_error_message(&err);
            eprintln!("Error quick-adding event: {msg}");
            if matches!(err, Error::Auth(_)) {
                return err;
            }
            match err.code() {
                Some(404) => {
                    Error::User(format!("Calendar not found (ID: {}).", parsed.calendar_id))
                }
                Some(403) => Error::User(
                    "Permission denied. Confirm the calendar.events scope was granted.".to_string(),
                ),
                Some(400) => Error::User(format!(
                    "Calendar could not parse \"{}\" as an event. Try a clearer time format.",
                    parsed.text
                )),
                _ => Error::User(format!("Failed to quick-add event: {msg}")),
            }
        })?;

    let summary_str = event.get("summary").and_then(Value::as_str).unwrap_or("");
    let out = QuickAddEventOut {
        success: true,
        id: event.get("id").cloned(),
        summary: event.get("summary").cloned(),
        start: event.get("start").cloned(),
        end: event.get("end").cloned(),
        html_link: event.get("htmlLink").cloned(),
        message: format!("Event \"{summary_str}\" created from \"{}\".", parsed.text),
    };
    to_pretty_json(&out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
enum AppsScriptFileType {
    #[serde(rename = "SERVER_JS")]
    ServerJs,
    #[serde(rename = "HTML")]
    Html,
    #[serde(rename = "JSON")]
    Json,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AppsScriptFileInput {
    name: String,
    #[serde(rename = "type")]
    file_type: Option<AppsScriptFileType>,
    source: String,
}

fn validate_file_inputs(files: &[AppsScriptFileInput]) -> Result<()> {
    for file in files {
        if file.name.is_empty() {
            return Err(Error::User(
                "Each file must have a non-empty name.".to_string(),
            ));
        }
    }
    Ok(())
}

fn strip_extension(name: &str) -> &str {
    if let Some((stem, ext)) = name.rsplit_once('.') {
        if ext.eq_ignore_ascii_case("gs")
            || ext.eq_ignore_ascii_case("js")
            || ext.eq_ignore_ascii_case("html")
            || ext.eq_ignore_ascii_case("json")
        {
            return stem;
        }
    }
    name
}

fn infer_file_type(name: &str) -> AppsScriptFileType {
    if strip_extension(name).eq_ignore_ascii_case(MANIFEST_FILE_NAME) {
        return AppsScriptFileType::Json;
    }
    if name
        .rsplit_once('.')
        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("html"))
    {
        return AppsScriptFileType::Html;
    }
    AppsScriptFileType::ServerJs
}

fn to_api_files(files: &[AppsScriptFileInput]) -> Vec<Value> {
    files
        .iter()
        .map(|file| {
            let api_name = strip_extension(&file.name);
            let api_type = file
                .file_type
                .unwrap_or_else(|| infer_file_type(&file.name));
            json!({
                "name": api_name,
                "type": api_type,
                "source": file.source,
            })
        })
        .collect()
}

fn merge_files(existing: &[Value], incoming: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for file in existing.iter().chain(incoming.iter()) {
        let Some(name) = file
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if let Some(slot) = out
            .iter_mut()
            .find(|item| item.get("name").and_then(Value::as_str) == Some(name))
        {
            *slot = file.clone();
        } else {
            out.push(file.clone());
        }
    }
    out
}

fn ensure_manifest(files: Vec<Value>, existing: &[Value]) -> Vec<Value> {
    if files
        .iter()
        .any(|file| file.get("name").and_then(Value::as_str) == Some(MANIFEST_FILE_NAME))
    {
        return files;
    }
    let manifest = existing
        .iter()
        .find(|file| file.get("name").and_then(Value::as_str) == Some(MANIFEST_FILE_NAME))
        .cloned()
        .unwrap_or_else(|| {
            json!({
                "name": MANIFEST_FILE_NAME,
                "type": "JSON",
                "source": DEFAULT_MANIFEST_SOURCE,
            })
        });
    let mut out = Vec::with_capacity(files.len() + 1);
    out.push(manifest);
    out.extend(files);
    out
}

fn script_url(script_id: &str) -> String {
    format!("https://script.google.com/d/{script_id}/edit")
}

fn to_apps_script_user_error(err: Error, action: &str) -> Error {
    if matches!(err, Error::Auth(_)) {
        return err;
    }
    let message = api_error_message(&err);
    let lower = message.to_ascii_lowercase();
    match err.code() {
        Some(403) if lower.contains("apps script api") => Error::User(
            "The Apps Script API is turned off for this Google account. Enable it at https://script.google.com/home/usersettings and try again."
                .to_string(),
        ),
        Some(403) => Error::User(format!(
            "Permission denied while {action}. The account needs edit access to the project, and the OAuth token needs the script.projects scope - re-authorize if the token predates that scope."
        )),
        Some(404) => Error::User(format!(
            "Not found while {action}. Check the script ID - it is the long ID in the /projects/<scriptId>/ part of the Apps Script editor URL, not the spreadsheet ID."
        )),
        Some(400) if lower.contains("parent") => Error::User(
            "Invalid parentId. It must be the file ID of an existing Doc, Sheet, Slides or Form that the account can edit."
                .to_string(),
        ),
        _ => Error::User(format!("Failed while {action}: {message}")),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct CreateAppsScriptProjectArgs {
    title: String,
    parent_id: Option<String>,
    files: Option<Vec<AppsScriptFileInput>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CreateAppsScriptProjectBody<'a> {
    title: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_id: Option<&'a str>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CreateAppsScriptProjectOut {
    script_id: String,
    url: String,
    bound: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    files_written: Option<usize>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CreateAppsScriptProjectPartialOut {
    script_id: String,
    url: String,
    files_written: usize,
    warning: String,
}

/// Creates a standalone or container-bound Apps Script project, optionally writing initial files.
pub async fn create_apps_script_project(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: CreateAppsScriptProjectArgs = parse_args(args)?;
    if parsed.title.is_empty() {
        return Err(Error::User("title must not be empty.".to_string()));
    }
    if let Some(ref files) = parsed.files {
        validate_file_inputs(files)?;
    }

    let parent_id = parsed.parent_id.as_deref().filter(|s| !s.is_empty());
    let client = ctx.client().await?;
    eprintln!(
        "Creating Apps Script project \"{}\"{}",
        parsed.title,
        match parent_id {
            Some(id) => format!(" bound to {id}"),
            None => " (standalone)".to_string(),
        }
    );

    let create_body = serde_json::to_value(CreateAppsScriptProjectBody {
        title: &parsed.title,
        parent_id,
    })
    .map_err(|err| Error::User(format!("Failed to encode project body: {err}")))?;

    let created = send_script_json(client, Method::POST, "projects", &[], Some(&create_body))
        .await
        .map_err(|err| {
            eprintln!(
                "Error creating Apps Script project: {}",
                api_error_message(&err)
            );
            to_apps_script_user_error(err, "creating the Apps Script project")
        })?;

    let script_id = created
        .get("scriptId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            Error::User("Project was created but the API returned no scriptId.".to_string())
        })?
        .to_string();

    let mut files_written: Option<usize> = None;
    if let Some(files) = parsed.files.as_deref().filter(|f| !f.is_empty()) {
        let write_result: Result<usize> = async {
            util::validate_resource_id("scriptId", &script_id)?;
            let content_path = format!("projects/{}/content", util::seg(&script_id));
            let current = send_script_json(client, Method::GET, &content_path, &[], None).await?;
            let existing = current
                .get("files")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let payload = ensure_manifest(to_api_files(files), existing);
            let count = payload.len();
            let update_body = json!({ "files": payload });
            send_script_json(client, Method::PUT, &content_path, &[], Some(&update_body)).await?;
            Ok(count)
        }
        .await;

        match write_result {
            Ok(count) => files_written = Some(count),
            Err(err) => {
                let msg = api_error_message(&err);
                eprintln!("Project created but writing files failed: {msg}");
                let partial = CreateAppsScriptProjectPartialOut {
                    url: script_url(&script_id),
                    script_id,
                    files_written: 0,
                    warning: format!(
                        "Project created, but writing the initial files failed: {msg}. Retry with updateAppsScriptContent."
                    ),
                };
                return to_pretty_json(&partial);
            }
        }
    }

    let out = CreateAppsScriptProjectOut {
        url: script_url(&script_id),
        script_id,
        bound: parent_id.is_some(),
        files_written,
    };
    to_pretty_json(&out)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct GetAppsScriptContentArgs {
    script_id: String,
    version_number: Option<i64>,
    #[serde(default = "default_true")]
    include_source: bool,
}

#[derive(Serialize)]
struct GetContentFileOut {
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<Value>,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    file_type: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lines: Option<usize>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GetAppsScriptContentOut {
    script_id: String,
    url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    version_number: Option<i64>,
    file_count: usize,
    files: Vec<GetContentFileOut>,
}

fn count_lines(source: Option<&str>) -> usize {
    match source {
        None | Some("") => 0,
        Some(s) => s.split('\n').count(),
    }
}

/// Reads the files (or file list with line counts) of an Apps Script project.
pub async fn get_apps_script_content(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: GetAppsScriptContentArgs = parse_args(args)?;
    util::validate_resource_id("scriptId", &parsed.script_id)?;
    if let Some(version) = parsed.version_number {
        if version <= 0 {
            return Err(Error::User(
                "versionNumber must be a positive integer.".to_string(),
            ));
        }
    }

    let client = ctx.client().await?;
    eprintln!("Reading Apps Script project {}", parsed.script_id);

    let mut query = Vec::new();
    if let Some(version) = parsed.version_number {
        query.push(("versionNumber", version.to_string()));
    }
    let path = format!("projects/{}/content", util::seg(&parsed.script_id));
    let response = send_script_json(client, Method::GET, &path, &query, None)
        .await
        .map_err(|err| {
            eprintln!(
                "Error reading Apps Script project: {}",
                api_error_message(&err)
            );
            to_apps_script_user_error(err, "reading the Apps Script project")
        })?;

    let raw_files = response
        .get("files")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let files: Vec<GetContentFileOut> = raw_files
        .iter()
        .map(|file| {
            let source_val = file.get("source");
            if parsed.include_source {
                GetContentFileOut {
                    name: file.get("name").cloned(),
                    file_type: file.get("type").cloned(),
                    source: source_val.cloned(),
                    lines: None,
                }
            } else {
                let source_str = source_val.and_then(Value::as_str);
                GetContentFileOut {
                    name: file.get("name").cloned(),
                    file_type: file.get("type").cloned(),
                    source: None,
                    lines: Some(count_lines(source_str)),
                }
            }
        })
        .collect();

    let out = GetAppsScriptContentOut {
        url: script_url(&parsed.script_id),
        script_id: parsed.script_id,
        version_number: parsed.version_number,
        file_count: files.len(),
        files,
    };
    to_pretty_json(&out)
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum UpdateMode {
    #[default]
    Merge,
    Replace,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct UpdateAppsScriptContentArgs {
    script_id: String,
    files: Vec<AppsScriptFileInput>,
    #[serde(default)]
    mode: UpdateMode,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UpdateAppsScriptContentOut {
    script_id: String,
    url: String,
    mode: UpdateMode,
    files_in_project: usize,
    updated: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    removed: Option<Vec<String>>,
}

/// Writes files into an existing Apps Script project in `merge` or `replace` mode while preserving the manifest.
pub async fn update_apps_script_content(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: UpdateAppsScriptContentArgs = parse_args(args)?;
    util::validate_resource_id("scriptId", &parsed.script_id)?;
    if parsed.files.is_empty() {
        return Err(Error::User(
            "files must contain at least one file.".to_string(),
        ));
    }
    validate_file_inputs(&parsed.files)?;

    let client = ctx.client().await?;
    let mode_label = match parsed.mode {
        UpdateMode::Merge => "merge",
        UpdateMode::Replace => "replace",
    };
    eprintln!(
        "Updating Apps Script project {} ({}, {} file(s))",
        parsed.script_id,
        mode_label,
        parsed.files.len()
    );

    let path = format!("projects/{}/content", util::seg(&parsed.script_id));
    let current = send_script_json(client, Method::GET, &path, &[], None)
        .await
        .map_err(|err| {
            eprintln!(
                "Error updating Apps Script project: {}",
                api_error_message(&err)
            );
            to_apps_script_user_error(err, "updating the Apps Script project")
        })?;

    let existing = current
        .get("files")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let incoming = to_api_files(&parsed.files);
    let combined = match parsed.mode {
        UpdateMode::Merge => merge_files(existing, &incoming),
        UpdateMode::Replace => incoming.clone(),
    };
    let payload = ensure_manifest(combined, existing);
    let payload_len = payload.len();
    let removed_vec: Vec<String> = if parsed.mode == UpdateMode::Replace {
        existing
            .iter()
            .filter_map(|file| file.get("name").and_then(Value::as_str))
            .filter(|name| {
                !name.is_empty()
                    && !payload
                        .iter()
                        .any(|pf| pf.get("name").and_then(Value::as_str) == Some(*name))
            })
            .map(String::from)
            .collect()
    } else {
        Vec::new()
    };

    let update_body = json!({ "files": payload });
    let response = send_script_json(client, Method::PUT, &path, &[], Some(&update_body))
        .await
        .map_err(|err| {
            eprintln!(
                "Error updating Apps Script project: {}",
                api_error_message(&err)
            );
            to_apps_script_user_error(err, "updating the Apps Script project")
        })?;

    let files_in_project = response
        .get("files")
        .and_then(Value::as_array)
        .map_or(payload_len, Vec::len);

    let updated: Vec<String> = incoming
        .iter()
        .filter_map(|file| file.get("name").and_then(Value::as_str).map(String::from))
        .collect();

    let out = UpdateAppsScriptContentOut {
        url: script_url(&parsed.script_id),
        script_id: parsed.script_id,
        mode: parsed.mode,
        files_in_project,
        updated,
        removed: (!removed_vec.is_empty()).then_some(removed_vec),
    };
    to_pretty_json(&out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::google::Endpoints;
    use serde_json::json;
    use wiremock::matchers::{body_json, body_string_contains, header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn mock_ctx(server: &MockServer) -> Ctx {
        Ctx::with_token(Endpoints::mock(&server.uri()), "test-token")
    }

    #[test]
    fn shared_helpers_strip_infer_merge_and_manifest() {
        assert_eq!(strip_extension("Code.gs"), "Code");
        assert_eq!(strip_extension("helper.JS"), "helper");
        assert_eq!(strip_extension("sidebar.html"), "sidebar");
        assert_eq!(strip_extension("appsscript.json"), "appsscript");
        assert_eq!(strip_extension("código.gs"), "código");
        assert_eq!(strip_extension("readme.txt"), "readme.txt");

        assert_eq!(infer_file_type("appsscript"), AppsScriptFileType::Json);
        assert_eq!(infer_file_type("appsscript.json"), AppsScriptFileType::Json);
        assert_eq!(infer_file_type("sidebar.HTML"), AppsScriptFileType::Html);
        assert_eq!(infer_file_type("Code.gs"), AppsScriptFileType::ServerJs);

        let base = script_base_url(&Endpoints::google());
        assert_eq!(base, "https://script.googleapis.com/v1");
        let mock_base = script_base_url(&Endpoints::mock("http://127.0.0.1:9000"));
        assert_eq!(mock_base, "http://127.0.0.1:9000/script/v1");

        let existing = vec![
            json!({ "name": "appsscript", "type": "JSON", "source": "{\"runtimeVersion\":\"V8\"}" }),
            json!({ "name": "Code", "type": "SERVER_JS", "source": "old" }),
            json!({ "name": "Extra", "type": "SERVER_JS", "source": "keep" }),
        ];
        let incoming = vec![
            json!({ "name": "Code", "type": "SERVER_JS", "source": "new" }),
            json!({ "name": "NewFile", "type": "HTML", "source": "<p>hi</p>" }),
        ];
        let merged = merge_files(&existing, &incoming);
        assert_eq!(merged.len(), 4);
        assert_eq!(merged[1]["name"], "Code");
        assert_eq!(merged[1]["source"], "new");
        assert_eq!(merged[2]["name"], "Extra");
        assert_eq!(merged[3]["name"], "NewFile");

        let with_default_manifest = ensure_manifest(incoming, &[]);
        assert_eq!(with_default_manifest.len(), 3);
        assert_eq!(with_default_manifest[0]["name"], "appsscript");
        assert_eq!(with_default_manifest[0]["type"], "JSON");
        assert_eq!(with_default_manifest[0]["source"], DEFAULT_MANIFEST_SOURCE);

        let api_files = to_api_files(&[AppsScriptFileInput {
            name: "config.gs".to_string(),
            file_type: Some(AppsScriptFileType::Json),
            source: "{}".to_string(),
        }]);
        assert_eq!(api_files[0]["name"], "config");
        assert_eq!(api_files[0]["type"], "JSON");
    }

    #[tokio::test]
    async fn quick_add_event_happy_path_and_custom_calendar() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/calendar/v3/calendars/primary/events/quickAdd"))
            .and(header("authorization", "Bearer test-token"))
            .and(query_param("text", "Lunch with Sam tomorrow at 12pm"))
            .and(query_param("sendUpdates", "none"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "evt_qa_1",
                "summary": "Lunch with Sam",
                "start": { "dateTime": "2026-04-11T12:00:00Z" },
                "end": { "dateTime": "2026-04-11T13:00:00Z" },
                "htmlLink": "https://calendar.example.com/event/evt_qa_1"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let res = quick_add_event(&ctx, json!({ "text": "Lunch with Sam tomorrow at 12pm" }))
            .await
            .expect("quick_add_event succeeds");
        let parsed: Value = serde_json::from_str(&res).expect("valid JSON");
        assert_eq!(parsed["success"], true);
        assert_eq!(parsed["id"], "evt_qa_1");
        assert_eq!(parsed["summary"], "Lunch with Sam");
        assert_eq!(
            parsed["htmlLink"],
            "https://calendar.example.com/event/evt_qa_1"
        );
        assert_eq!(
            parsed["message"],
            "Event \"Lunch with Sam\" created from \"Lunch with Sam tomorrow at 12pm\"."
        );

        let keys: Vec<&String> = parsed.as_object().expect("object").keys().collect();
        assert_eq!(
            keys,
            vec!["success", "id", "summary", "start", "end", "htmlLink", "message"]
        );

        Mock::given(method("POST"))
            .and(path(
                "/calendar/v3/calendars/team%2B1%40example.com/events/quickAdd",
            ))
            .and(query_param("text", "Standup 9am"))
            .and(query_param("sendUpdates", "all"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "evt_qa_2"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let res2 = quick_add_event(
            &ctx,
            json!({
                "calendarId": "team+1@example.com",
                "text": "Standup 9am",
                "sendUpdates": "all"
            }),
        )
        .await
        .expect("custom calendar succeeds");
        let parsed2: Value = serde_json::from_str(&res2).expect("valid JSON");
        assert_eq!(parsed2["id"], "evt_qa_2");
        assert!(parsed2.get("summary").is_none());
        assert_eq!(
            parsed2["message"],
            "Event \"\" created from \"Standup 9am\"."
        );
    }

    #[tokio::test]
    async fn quick_add_event_validation_errors_and_no_post_retry() {
        let server = MockServer::start().await;
        let ctx = mock_ctx(&server);

        assert!(matches!(
            quick_add_event(&ctx, json!({})).await.unwrap_err(),
            Error::User(_)
        ));
        assert!(matches!(
            quick_add_event(&ctx, json!({ "text": "Meet", "extra": 1 }))
                .await
                .unwrap_err(),
            Error::User(_)
        ));
        assert!(matches!(
            quick_add_event(&ctx, json!({ "text": "Meet", "sendUpdates": "bogus" }))
                .await
                .unwrap_err(),
            Error::User(_)
        ));
        for bad in ["", ".", ".."] {
            assert!(matches!(
                quick_add_event(&ctx, json!({ "calendarId": bad, "text": "Meet" }))
                    .await
                    .unwrap_err(),
                Error::User(_)
            ));
        }

        Mock::given(method("POST"))
            .and(path("/calendar/v3/calendars/missing/events/quickAdd"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "error": { "code": 404, "message": "Not Found" }
            })))
            .expect(1)
            .mount(&server)
            .await;
        let err_404 = quick_add_event(&ctx, json!({ "calendarId": "missing", "text": "Meet" }))
            .await
            .unwrap_err();
        assert_eq!(err_404.to_string(), "Calendar not found (ID: missing).");

        Mock::given(method("POST"))
            .and(path("/calendar/v3/calendars/forbidden/events/quickAdd"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": { "code": 403, "message": "Forbidden" }
            })))
            .expect(1)
            .mount(&server)
            .await;
        let err_403 = quick_add_event(&ctx, json!({ "calendarId": "forbidden", "text": "Meet" }))
            .await
            .unwrap_err();
        assert_eq!(
            err_403.to_string(),
            "Permission denied. Confirm the calendar.events scope was granted."
        );

        Mock::given(method("POST"))
            .and(path("/calendar/v3/calendars/badparse/events/quickAdd"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "error": { "code": 400, "message": "Bad Request" }
            })))
            .expect(1)
            .mount(&server)
            .await;
        let err_400 = quick_add_event(&ctx, json!({ "calendarId": "badparse", "text": "???" }))
            .await
            .unwrap_err();
        assert_eq!(
            err_400.to_string(),
            "Calendar could not parse \"???\" as an event. Try a clearer time format."
        );

        Mock::given(method("POST"))
            .and(path("/calendar/v3/calendars/flaky/events/quickAdd"))
            .respond_with(ResponseTemplate::new(503).set_body_json(json!({
                "error": { "code": 503, "message": "Service Unavailable" }
            })))
            .expect(1)
            .mount(&server)
            .await;
        let err_503 = quick_add_event(&ctx, json!({ "calendarId": "flaky", "text": "Meet" }))
            .await
            .unwrap_err();
        assert_eq!(
            err_503.to_string(),
            "Failed to quick-add event: Service Unavailable"
        );
    }

    #[tokio::test]
    async fn create_apps_script_project_standalone_and_bound_with_files() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/script/v1/projects"))
            .and(header("authorization", "Bearer test-token"))
            .and(body_json(json!({ "title": "Standalone Tool" })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "scriptId": "script-standalone-1",
                "title": "Standalone Tool"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let res = create_apps_script_project(&ctx, json!({ "title": "Standalone Tool" }))
            .await
            .expect("standalone create succeeds");
        let parsed: Value = serde_json::from_str(&res).expect("valid JSON");
        assert_eq!(parsed["scriptId"], "script-standalone-1");
        assert_eq!(
            parsed["url"],
            "https://script.google.com/d/script-standalone-1/edit"
        );
        assert_eq!(parsed["bound"], false);
        assert!(parsed.get("filesWritten").is_none());

        Mock::given(method("POST"))
            .and(path("/script/v1/projects"))
            .and(body_json(json!({
                "title": "Bound Automation",
                "parentId": "sheet-parent-1"
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "scriptId": "script-bound-1"
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/script/v1/projects/script-bound-1/content"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "scriptId": "script-bound-1",
                "files": [
                    { "name": "appsscript", "type": "JSON", "source": "{\"runtimeVersion\":\"V8\"}" },
                    { "name": "Code", "type": "SERVER_JS", "source": "function myFunction() {}" }
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("PUT"))
            .and(path("/script/v1/projects/script-bound-1/content"))
            .and(body_json(json!({
                "files": [
                    { "name": "appsscript", "type": "JSON", "source": "{\"runtimeVersion\":\"V8\"}" },
                    { "name": "Code", "type": "SERVER_JS", "source": "function onOpen() {}" },
                    { "name": "Sidebar", "type": "HTML", "source": "<h1>Hi</h1>" }
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "scriptId": "script-bound-1",
                "files": []
            })))
            .expect(1)
            .mount(&server)
            .await;

        let res_bound = create_apps_script_project(
            &ctx,
            json!({
                "title": "Bound Automation",
                "parentId": "sheet-parent-1",
                "files": [
                    { "name": "Code.gs", "source": "function onOpen() {}" },
                    { "name": "Sidebar.html", "source": "<h1>Hi</h1>" }
                ]
            }),
        )
        .await
        .expect("bound create with files succeeds");
        let parsed_bound: Value = serde_json::from_str(&res_bound).expect("valid JSON");
        assert_eq!(parsed_bound["scriptId"], "script-bound-1");
        assert_eq!(parsed_bound["bound"], true);
        assert_eq!(parsed_bound["filesWritten"], 3);
    }

    #[tokio::test]
    async fn create_apps_script_project_partial_failure_validation_and_error_mapping() {
        let server = MockServer::start().await;
        let ctx = mock_ctx(&server);

        assert!(matches!(
            create_apps_script_project(&ctx, json!({ "title": "" }))
                .await
                .unwrap_err(),
            Error::User(_)
        ));
        assert!(matches!(
            create_apps_script_project(&ctx, json!({ "title": "Ok", "unknown": true }))
                .await
                .unwrap_err(),
            Error::User(_)
        ));
        assert!(matches!(
            create_apps_script_project(
                &ctx,
                json!({ "title": "Ok", "files": [{ "name": "", "source": "x" }] })
            )
            .await
            .unwrap_err(),
            Error::User(_)
        ));

        Mock::given(method("POST"))
            .and(path("/script/v1/projects"))
            .and(body_string_contains("Partial Project"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "scriptId": "script-partial-1"
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/script/v1/projects/script-partial-1/content"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "files": [] })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/script/v1/projects/script-partial-1/content"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": { "code": 403, "message": "Insufficient permissions" }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let partial = create_apps_script_project(
            &ctx,
            json!({
                "title": "Partial Project",
                "files": [{ "name": "Code", "source": "function run() {}" }]
            }),
        )
        .await
        .expect("partial write returns structured warning JSON");
        let parsed_partial: Value = serde_json::from_str(&partial).expect("valid JSON");
        assert_eq!(parsed_partial["scriptId"], "script-partial-1");
        assert_eq!(parsed_partial["filesWritten"], 0);
        assert!(parsed_partial["warning"]
            .as_str()
            .unwrap()
            .contains("updateAppsScriptContent"));

        Mock::given(method("POST"))
            .and(path("/script/v1/projects"))
            .and(body_string_contains("Api Disabled"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": { "code": 403, "message": "User has not enabled the Apps Script API." }
            })))
            .expect(1)
            .mount(&server)
            .await;
        let err_disabled = create_apps_script_project(&ctx, json!({ "title": "Api Disabled" }))
            .await
            .unwrap_err();
        assert!(err_disabled
            .to_string()
            .contains("https://script.google.com/home/usersettings"));

        Mock::given(method("POST"))
            .and(path("/script/v1/projects"))
            .and(body_string_contains("Bad Parent"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "error": { "code": 400, "message": "Invalid parent resource" }
            })))
            .expect(1)
            .mount(&server)
            .await;
        let err_parent = create_apps_script_project(
            &ctx,
            json!({ "title": "Bad Parent", "parentId": "bad-id" }),
        )
        .await
        .unwrap_err();
        assert!(err_parent.to_string().starts_with("Invalid parentId."));

        Mock::given(method("POST"))
            .and(path("/script/v1/projects"))
            .and(body_string_contains("No Id"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "title": "No Id" })))
            .expect(1)
            .mount(&server)
            .await;
        let err_no_id = create_apps_script_project(&ctx, json!({ "title": "No Id" }))
            .await
            .unwrap_err();
        assert_eq!(
            err_no_id.to_string(),
            "Project was created but the API returned no scriptId."
        );
    }

    #[tokio::test]
    async fn get_apps_script_content_with_and_without_source_and_retries() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/script/v1/projects/script-get-1/content"))
            .and(query_param("versionNumber", "3"))
            .respond_with(ResponseTemplate::new(503).set_body_string("unavailable"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/script/v1/projects/script-get-1/content"))
            .and(query_param("versionNumber", "3"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "scriptId": "script-get-1",
                "files": [
                    { "name": "Code", "type": "SERVER_JS", "source": "line1\nline2\nline3" },
                    { "name": "Empty", "type": "HTML", "source": "" }
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let res = get_apps_script_content(
            &ctx,
            json!({ "scriptId": "script-get-1", "versionNumber": 3 }),
        )
        .await
        .expect("get_apps_script_content succeeds after retry");
        let parsed: Value = serde_json::from_str(&res).expect("valid JSON");
        assert_eq!(parsed["scriptId"], "script-get-1");
        assert_eq!(parsed["versionNumber"], 3);
        assert_eq!(parsed["fileCount"], 2);
        assert_eq!(parsed["files"][0]["source"], "line1\nline2\nline3");
        assert!(parsed["files"][0].get("lines").is_none());

        Mock::given(method("GET"))
            .and(path("/script/v1/projects/script-get-2/content"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "scriptId": "script-get-2",
                "files": [
                    { "name": "Code", "type": "SERVER_JS", "source": "a\nb\n" },
                    { "name": "Empty", "type": "HTML", "source": "" }
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let res_no_src = get_apps_script_content(
            &ctx,
            json!({ "scriptId": "script-get-2", "includeSource": false }),
        )
        .await
        .expect("get_apps_script_content without source succeeds");
        let parsed_no_src: Value = serde_json::from_str(&res_no_src).expect("valid JSON");
        assert!(parsed_no_src.get("versionNumber").is_none());
        assert_eq!(parsed_no_src["files"][0]["lines"], 3);
        assert_eq!(parsed_no_src["files"][1]["lines"], 0);
        assert!(parsed_no_src["files"][0].get("source").is_none());

        for bad in ["", ".", ".."] {
            assert!(matches!(
                get_apps_script_content(&ctx, json!({ "scriptId": bad }))
                    .await
                    .unwrap_err(),
                Error::User(_)
            ));
        }
        assert!(matches!(
            get_apps_script_content(&ctx, json!({ "scriptId": "ok", "versionNumber": 0 }))
                .await
                .unwrap_err(),
            Error::User(_)
        ));

        Mock::given(method("GET"))
            .and(path("/script/v1/projects/missing-script/content"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "error": { "code": 404, "message": "Requested entity was not found." }
            })))
            .expect(1)
            .mount(&server)
            .await;
        let err_404 = get_apps_script_content(&ctx, json!({ "scriptId": "missing-script" }))
            .await
            .unwrap_err();
        assert!(err_404
            .to_string()
            .starts_with("Not found while reading the Apps Script project."));
    }

    #[tokio::test]
    async fn update_apps_script_content_merge_replace_and_validation() {
        let server = MockServer::start().await;
        let ctx = mock_ctx(&server);

        Mock::given(method("GET"))
            .and(path("/script/v1/projects/script-upd-1/content"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "scriptId": "script-upd-1",
                "files": [
                    { "name": "appsscript", "type": "JSON", "source": "{\"runtimeVersion\":\"V8\"}" },
                    { "name": "Code", "type": "SERVER_JS", "source": "old" },
                    { "name": "Helper", "type": "SERVER_JS", "source": "helper" }
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("PUT"))
            .and(path("/script/v1/projects/script-upd-1/content"))
            .and(body_json(json!({
                "files": [
                    { "name": "appsscript", "type": "JSON", "source": "{\"runtimeVersion\":\"V8\"}" },
                    { "name": "Code", "type": "SERVER_JS", "source": "new" },
                    { "name": "Helper", "type": "SERVER_JS", "source": "helper" },
                    { "name": "View", "type": "HTML", "source": "<div>ok</div>" }
                ]
            })))
            .respond_with(ResponseTemplate::new(408))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/script/v1/projects/script-upd-1/content"))
            .and(body_json(json!({
                "files": [
                    { "name": "appsscript", "type": "JSON", "source": "{\"runtimeVersion\":\"V8\"}" },
                    { "name": "Code", "type": "SERVER_JS", "source": "new" },
                    { "name": "Helper", "type": "SERVER_JS", "source": "helper" },
                    { "name": "View", "type": "HTML", "source": "<div>ok</div>" }
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "scriptId": "script-upd-1",
                "files": [
                    { "name": "appsscript" },
                    { "name": "Code" },
                    { "name": "Helper" },
                    { "name": "View" }
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let res_merge = update_apps_script_content(
            &ctx,
            json!({
                "scriptId": "script-upd-1",
                "files": [
                    { "name": "Code.gs", "source": "new" },
                    { "name": "View.html", "source": "<div>ok</div>" }
                ]
            }),
        )
        .await
        .expect("merge update succeeds with PUT retry");
        let parsed_merge: Value = serde_json::from_str(&res_merge).expect("valid JSON");
        assert_eq!(parsed_merge["mode"], "merge");
        assert_eq!(parsed_merge["filesInProject"], 4);
        assert_eq!(parsed_merge["updated"], json!(["Code", "View"]));
        assert!(parsed_merge.get("removed").is_none());

        Mock::given(method("GET"))
            .and(path("/script/v1/projects/script-upd-2/content"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "scriptId": "script-upd-2",
                "files": [
                    { "name": "appsscript", "type": "JSON", "source": "{\"runtimeVersion\":\"V8\"}" },
                    { "name": "OldA", "type": "SERVER_JS", "source": "a" },
                    { "name": "OldB", "type": "SERVER_JS", "source": "b" }
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/script/v1/projects/script-upd-2/content"))
            .and(body_json(json!({
                "files": [
                    { "name": "appsscript", "type": "JSON", "source": "{\"runtimeVersion\":\"V8\"}" },
                    { "name": "Fresh", "type": "SERVER_JS", "source": "fresh" }
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "scriptId": "script-upd-2",
                "files": [
                    { "name": "appsscript" },
                    { "name": "Fresh" }
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let res_replace = update_apps_script_content(
            &ctx,
            json!({
                "scriptId": "script-upd-2",
                "mode": "replace",
                "files": [{ "name": "Fresh", "source": "fresh" }]
            }),
        )
        .await
        .expect("replace update succeeds");
        let parsed_replace: Value = serde_json::from_str(&res_replace).expect("valid JSON");
        assert_eq!(parsed_replace["mode"], "replace");
        assert_eq!(parsed_replace["filesInProject"], 2);
        assert_eq!(parsed_replace["updated"], json!(["Fresh"]));
        assert_eq!(parsed_replace["removed"], json!(["OldA", "OldB"]));

        assert!(matches!(
            update_apps_script_content(&ctx, json!({ "scriptId": "ok", "files": [] }))
                .await
                .unwrap_err(),
            Error::User(_)
        ));
        assert!(matches!(
            update_apps_script_content(
                &ctx,
                json!({
                    "scriptId": "..",
                    "files": [{ "name": "Code", "source": "x" }]
                })
            )
            .await
            .unwrap_err(),
            Error::User(_)
        ));
    }

    #[tokio::test]
    async fn quick_add_event_propagates_auth_errors_without_rewrapping() {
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
        Mock::given(method("POST"))
            .and(path("/calendar/v3/calendars/primary/events/quickAdd"))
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
        let client = GoogleClient::new(auth, endpoints.clone());
        let ctx = Ctx::new(endpoints);
        let _ = ctx.client.set(client);

        let err = quick_add_event(&ctx, json!({ "text": "Lunch tomorrow at 12pm" }))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Auth(_)));
        assert!(err.to_string().contains("token refresh failed"));
    }

    #[tokio::test]
    async fn apps_script_tools_propagate_auth_errors_without_rewrapping() {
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
            .and(path("/script/v1/projects/script-auth/content"))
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
        let client = GoogleClient::new(auth, endpoints.clone());
        let ctx = Ctx::new(endpoints);
        let _ = ctx.client.set(client);

        let err = get_apps_script_content(&ctx, json!({ "scriptId": "script-auth" }))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Auth(_)));
        assert!(err.to_string().contains("token refresh failed"));
    }
}
