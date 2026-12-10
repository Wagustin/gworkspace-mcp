use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::auth::Ctx;
use crate::error::{Error, Result};
use crate::google::{Api, GoogleClient};
use crate::util;

fn default_list_max_results() -> i64 {
    20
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

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
enum SpreadsheetOrderBy {
    Name,
    #[default]
    ModifiedTime,
    CreatedTime,
}

impl SpreadsheetOrderBy {
    fn as_str(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::ModifiedTime => "modifiedTime",
            Self::CreatedTime => "createdTime",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ListSpreadsheetsArgs {
    #[serde(default = "default_list_max_results")]
    max_results: i64,
    query: Option<String>,
    #[serde(default)]
    order_by: SpreadsheetOrderBy,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SpreadsheetListItem {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    modified_time: Option<Value>,
    owner: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<Value>,
}

#[derive(Serialize)]
struct ListSpreadsheetsOut {
    spreadsheets: Vec<SpreadsheetListItem>,
}

pub async fn list_spreadsheets(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: ListSpreadsheetsArgs = parse_args(args)?;
    if !(1..=100).contains(&parsed.max_results) {
        return Err(Error::User(
            "maxResults must be an integer between 1 and 100.".to_string(),
        ));
    }

    let client = ctx.client().await?;
    let non_empty_query = parsed.query.as_deref().filter(|s| !s.is_empty());
    eprintln!(
        "Listing Google Sheets. Query: {}, Max: {}, Order: {}",
        non_empty_query.unwrap_or("none"),
        parsed.max_results,
        parsed.order_by.as_str()
    );

    let mut query_string =
        "mimeType='application/vnd.google-apps.spreadsheet' and trashed=false".to_string();
    if let Some(q) = non_empty_query {
        let escaped = util::escape_drive_query(q);
        query_string.push_str(&format!(
            " and (name contains '{escaped}' or fullText contains '{escaped}')"
        ));
    }

    let mut query = vec![
        ("q", query_string),
        ("pageSize", parsed.max_results.to_string()),
        (
            "fields",
            "files(id,name,modifiedTime,createdTime,size,webViewLink,owners(displayName,emailAddress))"
                .to_string(),
        ),
        ("supportsAllDrives", "true".to_string()),
        ("includeItemsFromAllDrives", "true".to_string()),
    ];
    // Drive rejects `orderBy` when `q` contains a `fullText` clause.
    if non_empty_query.is_none() {
        query.push(("orderBy", parsed.order_by.as_str().to_string()));
    }

    let data = client
        .get_json(Api::Drive, "files", &query)
        .await
        .map_err(|err| {
            let msg = api_error_message(&err);
            eprintln!("Error listing Google Sheets: {msg}");
            match err.code() {
                Some(403) => Error::User(
                    "Permission denied. Make sure you have granted Google Drive access to the application."
                        .to_string(),
                ),
                _ => Error::User(format!("Failed to list spreadsheets: {msg}")),
            }
        })?;

    let files = data
        .get("files")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let spreadsheets: Vec<SpreadsheetListItem> = files
        .iter()
        .map(|file| {
            let owner = file
                .get("owners")
                .and_then(Value::as_array)
                .and_then(|owners| owners.first())
                .and_then(|o| o.get("displayName"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|s| Value::String(s.to_string()))
                .unwrap_or(Value::Null);

            SpreadsheetListItem {
                id: file.get("id").cloned(),
                name: file.get("name").cloned(),
                modified_time: file.get("modifiedTime").cloned(),
                owner,
                url: file.get("webViewLink").cloned(),
            }
        })
        .collect();

    to_pretty_json(&ListSpreadsheetsOut { spreadsheets })
}

async fn get_spreadsheet_metadata(client: &GoogleClient, spreadsheet_id: &str) -> Result<Value> {
    util::validate_resource_id("spreadsheetId", spreadsheet_id)?;
    let path = format!("spreadsheets/{}", util::seg(spreadsheet_id));
    let query = [("includeGridData", "false".to_string())];
    client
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
        })
}

/// Splits an A1 range with an optional sheet prefix (`'Q1''s Data'!A1:B2`,
/// `'Sales!2026'!A1:B2`, `Sheet1!A1:B2`, or `A1:B2`) into `(sheet_name, a1_range)`.
pub fn parse_sheet_range(range: &str) -> (Option<String>, &str) {
    if let Some((raw_sheet, a1_range)) = range.rsplit_once('!') {
        let sheet_name = if let Some(inner) = raw_sheet
            .strip_prefix('\'')
            .and_then(|s| s.strip_suffix('\''))
        {
            inner.replace("''", "'")
        } else {
            raw_sheet.to_string()
        };
        let sheet_opt = if sheet_name.is_empty() {
            None
        } else {
            Some(sheet_name)
        };
        (sheet_opt, a1_range)
    } else {
        (None, range)
    }
}

pub async fn write_range(
    client: &GoogleClient,
    spreadsheet_id: &str,
    range: &str,
    values: &[Vec<Value>],
    value_input_option: &str,
) -> Result<Value> {
    util::validate_resource_id("spreadsheetId", spreadsheet_id)?;
    util::validate_resource_id("range", range)?;
    let path = format!(
        "spreadsheets/{}/values/{}",
        util::seg(spreadsheet_id),
        util::seg(range)
    );
    let query = [("valueInputOption", value_input_option.to_string())];
    let body = json!({ "values": values });

    client
        .send_json(Method::PUT, Api::Sheets, &path, &query, Some(&body))
        .await
        .map_err(|err| match err.code() {
            Some(404) => Error::User(format!(
                "Spreadsheet not found (ID: {spreadsheet_id}). Check the ID."
            )),
            Some(403) => Error::User(format!(
                "Permission denied for spreadsheet (ID: {spreadsheet_id}). Ensure you have write access."
            )),
            _ => Error::User(format!("Failed to write range: {}", api_error_message(&err))),
        })
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct GetSpreadsheetInfoArgs {
    spreadsheet_id: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SheetSummaryOut {
    title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    sheet_id: Option<Value>,
    rows: u64,
    columns: u64,
    hidden: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SpreadsheetInfoOut {
    title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<Value>,
    url: String,
    sheets: Vec<SheetSummaryOut>,
}

pub async fn get_spreadsheet_info(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: GetSpreadsheetInfoArgs = parse_args(args)?;
    util::validate_resource_id("spreadsheetId", &parsed.spreadsheet_id)?;
    let client = ctx.client().await?;
    eprintln!("Getting info for spreadsheet: {}", parsed.spreadsheet_id);

    let metadata = get_spreadsheet_metadata(client, &parsed.spreadsheet_id)
        .await
        .map_err(|err| {
            eprintln!(
                "Error getting spreadsheet info {}: {}",
                parsed.spreadsheet_id, err
            );
            err
        })?;

    let title = metadata
        .get("properties")
        .and_then(|p| p.get("title"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("Untitled")
        .to_string();

    let id_val = metadata.get("spreadsheetId").cloned();
    let id_for_url = id_val
        .as_ref()
        .and_then(Value::as_str)
        .unwrap_or(&parsed.spreadsheet_id);
    let url = format!("https://docs.google.com/spreadsheets/d/{id_for_url}");

    let sheet_list = metadata
        .get("sheets")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let sheets: Vec<SheetSummaryOut> = sheet_list
        .iter()
        .map(|sheet| {
            let props = sheet.get("properties");
            let grid = props.and_then(|p| p.get("gridProperties"));
            SheetSummaryOut {
                title: props
                    .and_then(|p| p.get("title"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Untitled")
                    .to_string(),
                sheet_id: props.and_then(|p| p.get("sheetId")).cloned(),
                rows: grid
                    .and_then(|g| g.get("rowCount"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                columns: grid
                    .and_then(|g| g.get("columnCount"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                hidden: props
                    .and_then(|p| p.get("hidden"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            }
        })
        .collect();

    to_pretty_json(&SpreadsheetInfoOut {
        title,
        id: id_val,
        url,
        sheets,
    })
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct CreateSpreadsheetArgs {
    title: String,
    parent_folder_id: Option<String>,
    initial_data: Option<Vec<Vec<Value>>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CreateSpreadsheetOut {
    id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    initial_data: Option<&'static str>,
}

pub async fn create_spreadsheet(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: CreateSpreadsheetArgs = parse_args(args)?;
    if parsed.title.is_empty() {
        return Err(Error::User(
            "title must be at least 1 character.".to_string(),
        ));
    }
    if let Some(ref rows) = parsed.initial_data {
        for row in rows {
            for cell in row {
                if !matches!(
                    cell,
                    Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_)
                ) {
                    return Err(Error::User(
                        "initialData cells must be string, number, boolean, or null.".to_string(),
                    ));
                }
            }
        }
    }

    let client = ctx.client().await?;
    eprintln!("Creating new spreadsheet \"{}\"", parsed.title);

    let mut metadata = json!({
        "name": parsed.title,
        "mimeType": "application/vnd.google-apps.spreadsheet",
    });
    if let Some(parent_id) = parsed.parent_folder_id.as_deref().filter(|s| !s.is_empty()) {
        metadata["parents"] = json!([parent_id]);
    }

    let query = [
        ("fields", "id,name,webViewLink".to_string()),
        ("supportsAllDrives", "true".to_string()),
    ];
    let drive_response = client
        .send_json(Method::POST, Api::Drive, "files", &query, Some(&metadata))
        .await
        .map_err(|err| {
            let msg = api_error_message(&err);
            eprintln!("Error creating spreadsheet: {msg}");
            match err.code() {
                Some(404) => {
                    Error::User("Parent folder not found. Check the folder ID.".to_string())
                }
                Some(403) => Error::User(
                    "Permission denied. Make sure you have write access to the destination folder."
                        .to_string(),
                ),
                _ => Error::User(format!("Failed to create spreadsheet: {msg}")),
            }
        })?;

    let spreadsheet_id = drive_response
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::User("Failed to create spreadsheet - no ID returned.".to_string()))?
        .to_string();

    let initial_data_status = match parsed.initial_data {
        Some(ref rows) if !rows.is_empty() => {
            match write_range(client, &spreadsheet_id, "A1", rows, "USER_ENTERED").await {
                Ok(_) => Some("added"),
                Err(err) => {
                    eprintln!("Spreadsheet created but failed to add initial data: {err}");
                    Some("failed")
                }
            }
        }
        _ => None,
    };

    to_pretty_json(&CreateSpreadsheetOut {
        id: spreadsheet_id,
        name: drive_response.get("name").cloned(),
        url: drive_response.get("webViewLink").cloned(),
        initial_data: initial_data_status,
    })
}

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

    #[tokio::test]
    async fn list_spreadsheets_without_query_includes_order_by() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .and(header("authorization", "Bearer test-token"))
            .and(query_param(
                "q",
                "mimeType='application/vnd.google-apps.spreadsheet' and trashed=false",
            ))
            .and(query_param("pageSize", "20"))
            .and(query_param("orderBy", "modifiedTime"))
            .and(query_param("supportsAllDrives", "true"))
            .and(query_param("includeItemsFromAllDrives", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "files": [
                    {
                        "id": "sheet_1",
                        "name": "Budget",
                        "modifiedTime": "2026-04-01T10:00:00Z",
                        "webViewLink": "https://docs.google.com/spreadsheets/d/sheet_1",
                        "owners": [{ "displayName": "Alice", "emailAddress": "alice@example.com" }]
                    },
                    {
                        "id": "sheet_2",
                        "name": "NoOwner",
                        "modifiedTime": "2026-04-02T10:00:00Z",
                        "webViewLink": "https://docs.google.com/spreadsheets/d/sheet_2"
                    }
                ]
            })))
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let res = list_spreadsheets(&ctx, json!({}))
            .await
            .expect("list_spreadsheets succeeds");
        let parsed: Value = serde_json::from_str(&res).expect("valid JSON");

        assert_eq!(parsed["spreadsheets"][0]["id"], "sheet_1");
        assert_eq!(parsed["spreadsheets"][0]["owner"], "Alice");
        assert_eq!(parsed["spreadsheets"][1]["owner"], Value::Null);
    }

    #[tokio::test]
    async fn list_spreadsheets_with_query_escapes_and_omits_order_by() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .and(query_param(
                "q",
                "mimeType='application/vnd.google-apps.spreadsheet' and trashed=false and (name contains 'Q1\\'s \\\\ budget' or fullText contains 'Q1\\'s \\\\ budget')",
            ))
            .and(query_param("pageSize", "5"))
            .and(query_param_is_missing("orderBy"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "files": [] })))
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let res = list_spreadsheets(
            &ctx,
            json!({
                "maxResults": 5,
                "query": "Q1's \\ budget",
                "orderBy": "name"
            }),
        )
        .await
        .expect("list_spreadsheets succeeds");
        let parsed: Value = serde_json::from_str(&res).expect("valid JSON");
        assert_eq!(parsed["spreadsheets"], json!([]));
    }

    #[tokio::test]
    async fn get_spreadsheet_info_maps_metadata_and_404() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/sheets/v4/spreadsheets/sp_123"))
            .and(query_param("includeGridData", "false"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "spreadsheetId": "sp_123",
                "properties": { "title": "Sales" },
                "sheets": [
                    {
                        "properties": {
                            "title": "Q1",
                            "sheetId": 0,
                            "gridProperties": { "rowCount": 1000, "columnCount": 26 },
                            "hidden": false
                        }
                    },
                    {
                        "properties": {
                            "sheetId": 42,
                            "hidden": true
                        }
                    }
                ]
            })))
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let res = get_spreadsheet_info(&ctx, json!({ "spreadsheetId": "sp_123" }))
            .await
            .expect("get_spreadsheet_info succeeds");
        let parsed: Value = serde_json::from_str(&res).expect("valid JSON");
        assert_eq!(parsed["title"], "Sales");
        assert_eq!(parsed["id"], "sp_123");
        assert_eq!(
            parsed["url"],
            "https://docs.google.com/spreadsheets/d/sp_123"
        );
        assert_eq!(parsed["sheets"][0]["rows"], 1000);
        assert_eq!(parsed["sheets"][0]["columns"], 26);
        assert_eq!(parsed["sheets"][1]["title"], "Untitled");
        assert_eq!(parsed["sheets"][1]["hidden"], true);

        Mock::given(method("GET"))
            .and(path("/sheets/v4/spreadsheets/missing"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "error": { "code": 404, "message": "Requested entity was not found." }
            })))
            .mount(&server)
            .await;

        let err = get_spreadsheet_info(&ctx, json!({ "spreadsheetId": "missing" }))
            .await
            .expect_err("404 maps to UserError");
        assert_eq!(
            err.to_string(),
            "Spreadsheet not found (ID: missing). Check the ID."
        );
    }

    #[tokio::test]
    async fn create_spreadsheet_with_initial_data_and_fallback() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/drive/v3/files"))
            .and(query_param("fields", "id,name,webViewLink"))
            .and(query_param("supportsAllDrives", "true"))
            .and(body_json(json!({
                "name": "Tracker",
                "mimeType": "application/vnd.google-apps.spreadsheet",
                "parents": ["folder_1"]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "sp_new",
                "name": "Tracker",
                "webViewLink": "https://docs.google.com/spreadsheets/d/sp_new"
            })))
            .mount(&server)
            .await;

        Mock::given(method("PUT"))
            .and(path("/sheets/v4/spreadsheets/sp_new/values/A1"))
            .and(query_param("valueInputOption", "USER_ENTERED"))
            .and(body_json(json!({
                "values": [["Name", "Count", "Active", "Notes"], ["Alpha", 3, true, null]]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "spreadsheetId": "sp_new",
                "updatedRows": 2
            })))
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let res = create_spreadsheet(
            &ctx,
            json!({
                "title": "Tracker",
                "parentFolderId": "folder_1",
                "initialData": [["Name", "Count", "Active", "Notes"], ["Alpha", 3, true, null]]
            }),
        )
        .await
        .expect("create_spreadsheet succeeds");
        let parsed: Value = serde_json::from_str(&res).expect("valid JSON");
        assert_eq!(parsed["id"], "sp_new");
        assert_eq!(parsed["name"], "Tracker");
        assert_eq!(
            parsed["url"],
            "https://docs.google.com/spreadsheets/d/sp_new"
        );
        assert_eq!(parsed["initialData"], "added");
    }

    #[tokio::test]
    async fn create_spreadsheet_handles_write_range_failure_gracefully() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/drive/v3/files"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "sp_partial",
                "name": "Partial",
                "webViewLink": "https://docs.google.com/spreadsheets/d/sp_partial"
            })))
            .mount(&server)
            .await;

        Mock::given(method("PUT"))
            .and(path("/sheets/v4/spreadsheets/sp_partial/values/A1"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": { "code": 403, "message": "Forbidden" }
            })))
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let res = create_spreadsheet(
            &ctx,
            json!({
                "title": "Partial",
                "initialData": [["x"]]
            }),
        )
        .await
        .expect("create_spreadsheet still succeeds if writeRange fails");
        let parsed: Value = serde_json::from_str(&res).expect("valid JSON");
        assert_eq!(parsed["id"], "sp_partial");
        assert_eq!(parsed["initialData"], "failed");
    }

    #[tokio::test]
    async fn create_spreadsheet_validation_and_errors() {
        let server = MockServer::start().await;
        let ctx = mock_ctx(&server);

        let err = create_spreadsheet(&ctx, json!({ "title": "" }))
            .await
            .expect_err("empty title fails");
        assert!(matches!(err, Error::User(_)));

        let err = create_spreadsheet(
            &ctx,
            json!({ "title": "Bad", "initialData": [[{ "nested": 1 }]] }),
        )
        .await
        .expect_err("object cell fails");
        assert!(matches!(err, Error::User(_)));

        let err = list_spreadsheets(&ctx, json!({ "maxResults": 101 }))
            .await
            .expect_err("maxResults 101 fails");
        assert!(matches!(err, Error::User(_)));

        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": { "code": 403, "message": "Forbidden" }
            })))
            .mount(&server)
            .await;

        let err = list_spreadsheets(&ctx, json!({}))
            .await
            .expect_err("403 maps to UserError");
        assert_eq!(
            err.to_string(),
            "Permission denied. Make sure you have granted Google Drive access to the application."
        );
    }

    #[tokio::test]
    async fn get_spreadsheet_info_rejects_empty_and_dot_segment_ids() {
        let server = MockServer::start().await;
        let ctx = mock_ctx(&server);
        for bad in ["", ".", ".."] {
            assert!(matches!(
                get_spreadsheet_info(&ctx, json!({ "spreadsheetId": bad }))
                    .await
                    .unwrap_err(),
                Error::User(_)
            ));
        }
    }

    #[test]
    fn parse_sheet_range_unescapes_quotes_and_preserves_bangs() {
        assert_eq!(
            parse_sheet_range("'Q1''s Data'!A1:B2"),
            (Some("Q1's Data".to_string()), "A1:B2")
        );
        assert_eq!(
            parse_sheet_range("'Sales!2026'!A1:B2"),
            (Some("Sales!2026".to_string()), "A1:B2")
        );
        assert_eq!(
            parse_sheet_range("Sheet1!1:1"),
            (Some("Sheet1".to_string()), "1:1")
        );
        assert_eq!(parse_sheet_range("B2:D5"), (None, "B2:D5"));
        assert_eq!(parse_sheet_range("!A1"), (None, "A1"));
        assert_eq!(parse_sheet_range("''!A1"), (None, "A1"));
    }
}
