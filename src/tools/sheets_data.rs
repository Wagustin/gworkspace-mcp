//! Tools ported in this module: addSheet, appendRows, clearRange, batchWrite, readSpreadsheet, writeSpreadsheet, renameSheet, deleteSheet, duplicateSheet, copySheetTo, deleteRows, insertRows, groupRows, ungroupAllRows, freezeRowsAndColumns, autoResizeColumns, autoResizeRows, setColumnWidths, setRowHeights.
//!
//! Differences from original-dist:
//! - All tool inputs enforce `deny_unknown_fields` (including `deleteRows`, `insertRows`, `freezeRowsAndColumns`, `autoResizeRows`, and `setRowHeights`, where original-dist used `z.object`).
//! - `validate_resource_id` rejects empty, `"."`, or `".."` IDs and path-interpolated `range` arguments before issuing HTTP requests.
//! - `auto_resize_columns` and `set_column_widths` validate column letter syntax (`A`, `B:D`) and reject inverted ranges (`D:B`) locally before calling the API.
//! - `group_rows` validates `startRowIndex >= 1` and `endRowIndex >= startRowIndex` locally before calling the API.
//! - `ungroup_all_rows` validates `totalRows >= 1`, caps the loop at 1000 levels, and only treats HTTP 400 from `deleteDimensionGroup` as "no groups remain"; other errors (403, 404, 5xx, network) fail and report how many levels were already cleared if any succeeded.

use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::auth::Ctx;
use crate::error::{Error, Result};
use crate::google::{Api, GoogleClient};
use crate::tools::sheets;
use crate::util;

const MAX_WRITE_ROWS: usize = 500;
const MAX_WRITE_COLS: usize = 500;
const MAX_BATCH_WRITE_RANGES: usize = 100;
const MAX_UNGROUP_LEVELS: usize = 1000;

fn default_one() -> i64 {
    1
}

fn default_total_rows() -> i64 {
    500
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

fn validate_cell_values(rows: &[Vec<Value>], field_name: &str) -> Result<()> {
    for row in rows {
        for cell in row {
            if !matches!(
                cell,
                Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_)
            ) {
                return Err(Error::User(format!(
                    "{field_name} cells must be string, number, boolean, or null."
                )));
            }
        }
    }
    Ok(())
}

fn map_write_error(err: Error, spreadsheet_id: &str, action: &str, map_404_403: bool) -> Error {
    if map_404_403 {
        match err.code() {
            Some(404) => {
                return Error::User(format!(
                    "Spreadsheet not found (ID: {spreadsheet_id}). Check the ID."
                ));
            }
            Some(403) => {
                return Error::User(format!(
                    "Permission denied for spreadsheet (ID: {spreadsheet_id}). Ensure you have write access."
                ));
            }
            _ => {}
        }
    }
    Error::User(format!("Failed to {action}: {}", api_error_message(&err)))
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

async fn resolve_sheet_id(
    client: &GoogleClient,
    spreadsheet_id: &str,
    sheet_name: Option<&str>,
) -> Result<i64> {
    let metadata = get_spreadsheet_metadata(client, spreadsheet_id).await?;
    let sheet_list = metadata
        .get("sheets")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    if let Some(name) = sheet_name.filter(|s| !s.is_empty()) {
        for sheet in sheet_list {
            let props = sheet.get("properties");
            if props.and_then(|p| p.get("title")).and_then(Value::as_str) == Some(name) {
                if let Some(id) = props.and_then(|p| p.get("sheetId")).and_then(Value::as_i64) {
                    return Ok(id);
                }
            }
        }
        return Err(Error::User(format!(
            "Sheet \"{name}\" not found in spreadsheet."
        )));
    }

    sheet_list
        .first()
        .and_then(|s| s.get("properties"))
        .and_then(|p| p.get("sheetId"))
        .and_then(Value::as_i64)
        .ok_or_else(|| Error::User("Spreadsheet has no sheets.".to_string()))
}

async fn send_batch_update(
    client: &GoogleClient,
    spreadsheet_id: &str,
    requests: Vec<Value>,
) -> Result<Value> {
    util::validate_resource_id("spreadsheetId", spreadsheet_id)?;
    let path = format!("spreadsheets/{}:batchUpdate", util::seg(spreadsheet_id));
    let body = json!({ "requests": requests });
    client
        .send_json(Method::POST, Api::Sheets, &path, &[], Some(&body))
        .await
}

fn col_letters_to_index(col: &str) -> Result<i64> {
    let trimmed = col.trim();
    if trimmed.is_empty()
        || util::u16len(trimmed) > 6
        || !trimmed.bytes().all(|b| b.is_ascii_alphabetic())
    {
        return Err(Error::User(format!(
            "Invalid column reference: \"{col}\". Expected column letters like \"A\" or \"B:D\"."
        )));
    }
    let mut index: i64 = 0;
    for b in trimmed.bytes() {
        let upper = b.to_ascii_uppercase();
        index = index * 26 + i64::from(upper - b'A' + 1);
    }
    Ok(index - 1)
}

fn parse_column_range(spec: &str) -> Result<(i64, i64)> {
    if let Some((start_col, end_col)) = spec.split_once(':') {
        let start = col_letters_to_index(start_col)?;
        let end = col_letters_to_index(end_col)? + 1;
        if start >= end {
            return Err(Error::User(format!(
                "Invalid column range: \"{spec}\". Start column must be before or equal to end column."
            )));
        }
        Ok((start, end))
    } else {
        let idx = col_letters_to_index(spec)?;
        Ok((idx, idx + 1))
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
enum ValueInputOption {
    #[serde(rename = "RAW")]
    Raw,
    #[default]
    #[serde(rename = "USER_ENTERED")]
    UserEntered,
}

impl ValueInputOption {
    fn as_str(self) -> &'static str {
        match self {
            Self::Raw => "RAW",
            Self::UserEntered => "USER_ENTERED",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
enum ValueRenderOption {
    #[default]
    #[serde(rename = "FORMATTED_VALUE")]
    FormattedValue,
    #[serde(rename = "UNFORMATTED_VALUE")]
    UnformattedValue,
    #[serde(rename = "FORMULA")]
    Formula,
}

impl ValueRenderOption {
    fn as_str(self) -> &'static str {
        match self {
            Self::FormattedValue => "FORMATTED_VALUE",
            Self::UnformattedValue => "UNFORMATTED_VALUE",
            Self::Formula => "FORMULA",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct AddSheetArgs {
    spreadsheet_id: String,
    sheet_title: String,
}

pub async fn add_sheet(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: AddSheetArgs = parse_args(args)?;
    util::validate_resource_id("spreadsheetId", &parsed.spreadsheet_id)?;
    if util::u16len(&parsed.sheet_title) < 1 {
        return Err(Error::User(
            "sheetTitle must be at least 1 character.".to_string(),
        ));
    }

    let client = ctx.client().await?;
    eprintln!(
        "Adding sheet \"{}\" to spreadsheet {}",
        parsed.sheet_title, parsed.spreadsheet_id
    );

    let request = json!({
        "addSheet": {
            "properties": {
                "title": parsed.sheet_title,
            }
        }
    });
    let response = send_batch_update(client, &parsed.spreadsheet_id, vec![request])
        .await
        .map_err(|err| {
            let mapped = map_write_error(err, &parsed.spreadsheet_id, "add sheet", true);
            eprintln!(
                "Error adding sheet to spreadsheet {}: {}",
                parsed.spreadsheet_id, mapped
            );
            mapped
        })?;

    let added_sheet = response
        .get("replies")
        .and_then(Value::as_array)
        .and_then(|r| r.first())
        .and_then(|r| r.get("addSheet"))
        .and_then(|a| a.get("properties"))
        .and_then(Value::as_object)
        .ok_or_else(|| {
            Error::User("Failed to add sheet - no sheet properties returned.".to_string())
        })?;

    let title = added_sheet
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or(&parsed.sheet_title);
    let sheet_id = added_sheet
        .get("sheetId")
        .and_then(Value::as_i64)
        .ok_or_else(|| {
            Error::User("Failed to add sheet - no sheet properties returned.".to_string())
        })?;

    Ok(format!(
        "Successfully added sheet \"{title}\" (Sheet ID: {sheet_id}) to spreadsheet."
    ))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct AppendRowsArgs {
    spreadsheet_id: String,
    range: String,
    values: Vec<Vec<Value>>,
    #[serde(default)]
    value_input_option: ValueInputOption,
}

pub async fn append_rows(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: AppendRowsArgs = parse_args(args)?;
    util::validate_resource_id("spreadsheetId", &parsed.spreadsheet_id)?;
    util::validate_resource_id("range", &parsed.range)?;
    validate_cell_values(&parsed.values, "values")?;

    let client = ctx.client().await?;
    eprintln!(
        "Appending rows to spreadsheet {}, starting at: {}",
        parsed.spreadsheet_id, parsed.range
    );

    let path = format!(
        "spreadsheets/{}/values/{}:append",
        util::seg(&parsed.spreadsheet_id),
        util::seg(&parsed.range)
    );
    let query = [
        (
            "valueInputOption",
            parsed.value_input_option.as_str().to_string(),
        ),
        ("insertDataOption", "INSERT_ROWS".to_string()),
    ];
    let body = json!({ "values": parsed.values });

    let response = client
        .send_json(Method::POST, Api::Sheets, &path, &query, Some(&body))
        .await
        .map_err(|err| {
            let mapped = map_write_error(err, &parsed.spreadsheet_id, "append values", true);
            eprintln!(
                "Error appending to spreadsheet {}: {}",
                parsed.spreadsheet_id, mapped
            );
            mapped
        })?;

    let updates = response.get("updates");
    let updated_cells = updates
        .and_then(|u| u.get("updatedCells"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let updated_rows = updates
        .and_then(|u| u.get("updatedRows"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let updated_range = updates
        .and_then(|u| u.get("updatedRange"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(&parsed.range);

    Ok(format!(
        "Successfully appended {updated_rows} row(s) ({updated_cells} cells) to spreadsheet. Updated range: {updated_range}"
    ))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ClearRangeArgs {
    spreadsheet_id: String,
    range: String,
}

pub async fn clear_range(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: ClearRangeArgs = parse_args(args)?;
    util::validate_resource_id("spreadsheetId", &parsed.spreadsheet_id)?;
    util::validate_resource_id("range", &parsed.range)?;

    let client = ctx.client().await?;
    eprintln!(
        "Clearing range {} in spreadsheet {}",
        parsed.range, parsed.spreadsheet_id
    );

    let path = format!(
        "spreadsheets/{}/values/{}:clear",
        util::seg(&parsed.spreadsheet_id),
        util::seg(&parsed.range)
    );
    let empty_body = json!({});
    let response = client
        .send_json(Method::POST, Api::Sheets, &path, &[], Some(&empty_body))
        .await
        .map_err(|err| {
            let mapped = map_write_error(err, &parsed.spreadsheet_id, "clear range", true);
            eprintln!(
                "Error clearing range in spreadsheet {}: {}",
                parsed.spreadsheet_id, mapped
            );
            mapped
        })?;

    let cleared_range = response
        .get("clearedRange")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(&parsed.range);

    Ok(format!("Successfully cleared range {cleared_range}."))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BatchWriteEntry {
    range: String,
    values: Vec<Vec<Value>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct BatchWriteArgs {
    spreadsheet_id: String,
    data: Vec<BatchWriteEntry>,
    #[serde(default)]
    value_input_option: ValueInputOption,
}

pub async fn batch_write(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: BatchWriteArgs = parse_args(args)?;
    util::validate_resource_id("spreadsheetId", &parsed.spreadsheet_id)?;
    if parsed.data.is_empty() || parsed.data.len() > MAX_BATCH_WRITE_RANGES {
        return Err(Error::User(format!(
            "data must contain between 1 and {MAX_BATCH_WRITE_RANGES} entries."
        )));
    }
    for entry in &parsed.data {
        validate_cell_values(&entry.values, "values")?;
    }

    let client = ctx.client().await?;
    let range_names: Vec<&str> = parsed.data.iter().map(|d| d.range.as_str()).collect();
    eprintln!(
        "Batch writing to {} range(s) in spreadsheet {}: {}",
        parsed.data.len(),
        parsed.spreadsheet_id,
        range_names.join(", ")
    );

    let path = format!(
        "spreadsheets/{}/values:batchUpdate",
        util::seg(&parsed.spreadsheet_id)
    );
    let data_items: Vec<Value> = parsed
        .data
        .iter()
        .map(|d| {
            json!({
                "range": d.range,
                "values": d.values,
            })
        })
        .collect();
    let body = json!({
        "valueInputOption": parsed.value_input_option.as_str(),
        "data": data_items,
    });

    let response = client
        .send_json(Method::POST, Api::Sheets, &path, &[], Some(&body))
        .await
        .map_err(|err| {
            let mapped = map_write_error(
                err,
                &parsed.spreadsheet_id,
                "batch write to spreadsheet",
                true,
            );
            eprintln!(
                "Error batch writing to spreadsheet {}: {}",
                parsed.spreadsheet_id, mapped
            );
            mapped
        })?;

    let total_cells = response
        .get("totalUpdatedCells")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let total_rows = response
        .get("totalUpdatedRows")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let total_columns = response
        .get("totalUpdatedColumns")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let total_sheets = response
        .get("totalUpdatedSheets")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    Ok(format!(
        "Successfully batch-wrote {total_cells} cells ({total_rows} rows, {total_columns} columns) across {total_sheets} sheet(s) in {} range(s).",
        parsed.data.len()
    ))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ReadSpreadsheetArgs {
    spreadsheet_id: String,
    range: String,
    #[serde(default)]
    value_render_option: ValueRenderOption,
}

#[derive(Serialize)]
struct ReadSpreadsheetOut<'a> {
    range: &'a str,
    values: &'a [Value],
}

pub async fn read_spreadsheet(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: ReadSpreadsheetArgs = parse_args(args)?;
    util::validate_resource_id("spreadsheetId", &parsed.spreadsheet_id)?;
    util::validate_resource_id("range", &parsed.range)?;

    let client = ctx.client().await?;
    eprintln!(
        "Reading spreadsheet {}, range: {}",
        parsed.spreadsheet_id, parsed.range
    );

    let path = format!(
        "spreadsheets/{}/values/{}",
        util::seg(&parsed.spreadsheet_id),
        util::seg(&parsed.range)
    );
    let query = [(
        "valueRenderOption",
        parsed.value_render_option.as_str().to_string(),
    )];

    let response = client
        .get_json(Api::Sheets, &path, &query)
        .await
        .map_err(|err| {
            let mapped = match err.code() {
                Some(404) => Error::User(format!(
                    "Spreadsheet not found (ID: {}). Check the ID.",
                    parsed.spreadsheet_id
                )),
                Some(403) => Error::User(format!(
                    "Permission denied for spreadsheet (ID: {}). Ensure you have read access.",
                    parsed.spreadsheet_id
                )),
                _ => Error::User(format!("Failed to read range: {}", api_error_message(&err))),
            };
            eprintln!(
                "Error reading spreadsheet {}: {}",
                parsed.spreadsheet_id, mapped
            );
            mapped
        })?;

    let values = response
        .get("values")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    to_pretty_json(&ReadSpreadsheetOut {
        range: &parsed.range,
        values,
    })
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct WriteSpreadsheetArgs {
    spreadsheet_id: String,
    range: String,
    values: Vec<Vec<Value>>,
    #[serde(default)]
    value_input_option: ValueInputOption,
}

pub async fn write_spreadsheet(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: WriteSpreadsheetArgs = parse_args(args)?;
    util::validate_resource_id("spreadsheetId", &parsed.spreadsheet_id)?;
    util::validate_resource_id("range", &parsed.range)?;
    if parsed.values.len() > MAX_WRITE_ROWS {
        return Err(Error::User(format!(
            "values must contain at most {MAX_WRITE_ROWS} rows."
        )));
    }
    for row in &parsed.values {
        if row.len() > MAX_WRITE_COLS {
            return Err(Error::User(format!(
                "Each row in values must contain at most {MAX_WRITE_COLS} cells."
            )));
        }
    }
    validate_cell_values(&parsed.values, "values")?;

    let client = ctx.client().await?;
    eprintln!(
        "Writing to spreadsheet {}, range: {}",
        parsed.spreadsheet_id, parsed.range
    );

    let response = sheets::write_range(
        client,
        &parsed.spreadsheet_id,
        &parsed.range,
        &parsed.values,
        parsed.value_input_option.as_str(),
    )
    .await
    .map_err(|err| {
        eprintln!(
            "Error writing to spreadsheet {}: {}",
            parsed.spreadsheet_id, err
        );
        err
    })?;

    let updated_cells = response
        .get("updatedCells")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let updated_rows = response
        .get("updatedRows")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let updated_columns = response
        .get("updatedColumns")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    Ok(format!(
        "Successfully wrote {updated_cells} cells ({updated_rows} rows, {updated_columns} columns) to range {}.",
        parsed.range
    ))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RenameSheetArgs {
    spreadsheet_id: String,
    sheet_id: i64,
    new_name: String,
}

pub async fn rename_sheet(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: RenameSheetArgs = parse_args(args)?;
    util::validate_resource_id("spreadsheetId", &parsed.spreadsheet_id)?;
    if util::u16len(&parsed.new_name) < 1 {
        return Err(Error::User(
            "newName must be at least 1 character.".to_string(),
        ));
    }

    let client = ctx.client().await?;
    eprintln!(
        "Renaming sheet ID {} to \"{}\" in spreadsheet {}",
        parsed.sheet_id, parsed.new_name, parsed.spreadsheet_id
    );

    let request = json!({
        "updateSheetProperties": {
            "properties": {
                "sheetId": parsed.sheet_id,
                "title": parsed.new_name,
            },
            "fields": "title",
        }
    });
    send_batch_update(client, &parsed.spreadsheet_id, vec![request])
        .await
        .map_err(|err| {
            let mapped = map_write_error(err, &parsed.spreadsheet_id, "rename sheet", false);
            eprintln!(
                "Error renaming sheet in spreadsheet {}: {}",
                parsed.spreadsheet_id, mapped
            );
            mapped
        })?;

    Ok(format!(
        "Successfully renamed sheet (ID: {}) to \"{}\".",
        parsed.sheet_id, parsed.new_name
    ))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct DeleteSheetArgs {
    spreadsheet_id: String,
    sheet_id: i64,
}

pub async fn delete_sheet(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: DeleteSheetArgs = parse_args(args)?;
    util::validate_resource_id("spreadsheetId", &parsed.spreadsheet_id)?;

    let client = ctx.client().await?;
    eprintln!(
        "Deleting sheet ID {} from spreadsheet {}",
        parsed.sheet_id, parsed.spreadsheet_id
    );

    let request = json!({
        "deleteSheet": {
            "sheetId": parsed.sheet_id,
        }
    });
    send_batch_update(client, &parsed.spreadsheet_id, vec![request])
        .await
        .map_err(|err| {
            let mapped = map_write_error(err, &parsed.spreadsheet_id, "delete sheet", false);
            eprintln!(
                "Error deleting sheet in spreadsheet {}: {}",
                parsed.spreadsheet_id, mapped
            );
            mapped
        })?;

    Ok(format!(
        "Successfully deleted sheet (ID: {}) from spreadsheet.",
        parsed.sheet_id
    ))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct DuplicateSheetArgs {
    spreadsheet_id: String,
    sheet_id: i64,
    new_sheet_name: Option<String>,
}

pub async fn duplicate_sheet(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: DuplicateSheetArgs = parse_args(args)?;
    util::validate_resource_id("spreadsheetId", &parsed.spreadsheet_id)?;
    if let Some(ref name) = parsed.new_sheet_name {
        if util::u16len(name) < 1 {
            return Err(Error::User(
                "newSheetName must be at least 1 character.".to_string(),
            ));
        }
    }

    let client = ctx.client().await?;
    eprintln!(
        "Duplicating sheet ID {} in spreadsheet {}",
        parsed.sheet_id, parsed.spreadsheet_id
    );

    let mut dup = Map::new();
    dup.insert("sourceSheetId".to_string(), json!(parsed.sheet_id));
    if let Some(ref name) = parsed.new_sheet_name {
        dup.insert("newSheetName".to_string(), json!(name));
    }
    let request = json!({ "duplicateSheet": Value::Object(dup) });

    let response = send_batch_update(client, &parsed.spreadsheet_id, vec![request])
        .await
        .map_err(|err| {
            let mapped = map_write_error(err, &parsed.spreadsheet_id, "duplicate sheet", false);
            eprintln!(
                "Error duplicating sheet in spreadsheet {}: {}",
                parsed.spreadsheet_id, mapped
            );
            mapped
        })?;

    let duplicated_sheet = response
        .get("replies")
        .and_then(Value::as_array)
        .and_then(|r| r.first())
        .and_then(|r| r.get("duplicateSheet"))
        .and_then(|d| d.get("properties"))
        .and_then(Value::as_object)
        .ok_or_else(|| {
            Error::User("Failed to duplicate sheet - no sheet properties returned.".to_string())
        })?;

    let title = duplicated_sheet
        .get("title")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            Error::User("Failed to duplicate sheet - no sheet properties returned.".to_string())
        })?;
    let sheet_id = duplicated_sheet
        .get("sheetId")
        .and_then(Value::as_i64)
        .ok_or_else(|| {
            Error::User("Failed to duplicate sheet - no sheet properties returned.".to_string())
        })?;

    Ok(format!(
        "Successfully duplicated sheet as \"{title}\" (Sheet ID: {sheet_id})."
    ))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct CopySheetToArgs {
    source_spreadsheet_id: String,
    sheet_id: i64,
    destination_spreadsheet_id: String,
}

pub async fn copy_sheet_to(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: CopySheetToArgs = parse_args(args)?;
    util::validate_resource_id("sourceSpreadsheetId", &parsed.source_spreadsheet_id)?;

    let client = ctx.client().await?;
    eprintln!(
        "Copying sheet {} from {} to {}",
        parsed.sheet_id, parsed.source_spreadsheet_id, parsed.destination_spreadsheet_id
    );

    let path = format!(
        "spreadsheets/{}/sheets/{}:copyTo",
        util::seg(&parsed.source_spreadsheet_id),
        parsed.sheet_id
    );
    let body = json!({
        "destinationSpreadsheetId": parsed.destination_spreadsheet_id,
    });

    let response = client
        .send_json(Method::POST, Api::Sheets, &path, &[], Some(&body))
        .await
        .map_err(|err| {
            let mapped = map_write_error(err, &parsed.source_spreadsheet_id, "copy sheet", false);
            eprintln!("Error copying sheet: {mapped}");
            mapped
        })?;

    let title = response
        .get("title")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            Error::User("Failed to copy sheet: missing sheet title in response.".to_string())
        })?;
    let sheet_id = response
        .get("sheetId")
        .and_then(Value::as_i64)
        .ok_or_else(|| {
            Error::User("Failed to copy sheet: missing sheet ID in response.".to_string())
        })?;

    Ok(format!(
        "Successfully copied sheet to destination as \"{title}\" (Sheet ID: {sheet_id})."
    ))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct DeleteRowsArgs {
    spreadsheet_id: String,
    sheet_name: Option<String>,
    start_row: i64,
    end_row: i64,
}

pub async fn delete_rows(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: DeleteRowsArgs = parse_args(args)?;
    util::validate_resource_id("spreadsheetId", &parsed.spreadsheet_id)?;
    if parsed.start_row < 1 || parsed.end_row < 1 {
        return Err(Error::User(
            "startRow and endRow must be integers >= 1.".to_string(),
        ));
    }
    if parsed.end_row < parsed.start_row {
        return Err(Error::User(
            "endRow must be greater than or equal to startRow.".to_string(),
        ));
    }
    let count = parsed
        .end_row
        .checked_sub(parsed.start_row)
        .and_then(|d| d.checked_add(1))
        .ok_or_else(|| Error::User("Row count overflows 64-bit integer.".to_string()))?;

    let client = ctx.client().await?;
    eprintln!(
        "Deleting rows {}–{} in spreadsheet {}",
        parsed.start_row, parsed.end_row, parsed.spreadsheet_id
    );

    let sheet_id =
        resolve_sheet_id(client, &parsed.spreadsheet_id, parsed.sheet_name.as_deref()).await?;

    let request = json!({
        "deleteDimension": {
            "range": {
                "sheetId": sheet_id,
                "dimension": "ROWS",
                "startIndex": parsed.start_row - 1,
                "endIndex": parsed.end_row,
            }
        }
    });
    send_batch_update(client, &parsed.spreadsheet_id, vec![request])
        .await
        .map_err(|err| {
            let mapped = map_write_error(err, &parsed.spreadsheet_id, "delete rows", false);
            eprintln!("Error deleting rows: {mapped}");
            mapped
        })?;

    Ok(format!(
        "Successfully deleted {count} row(s) ({}–{}). Rows below moved up by {count}.",
        parsed.start_row, parsed.end_row
    ))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct InsertRowsArgs {
    spreadsheet_id: String,
    sheet_name: Option<String>,
    start_row: i64,
    #[serde(default = "default_one")]
    count: i64,
    inherit_from_before: Option<bool>,
}

pub async fn insert_rows(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: InsertRowsArgs = parse_args(args)?;
    util::validate_resource_id("spreadsheetId", &parsed.spreadsheet_id)?;
    if parsed.start_row < 1 {
        return Err(Error::User("startRow must be an integer >= 1.".to_string()));
    }
    if parsed.count < 1 {
        return Err(Error::User("count must be an integer >= 1.".to_string()));
    }
    if parsed.start_row == 1 && parsed.inherit_from_before == Some(true) {
        return Err(Error::User(
            "inheritFromBefore cannot be true when startRow is 1 (there is no row above)."
                .to_string(),
        ));
    }

    let start_index = parsed.start_row - 1;
    let end_index = start_index
        .checked_add(parsed.count)
        .ok_or_else(|| Error::User("Row range overflows 64-bit integer.".to_string()))?;

    let client = ctx.client().await?;
    eprintln!(
        "Inserting {} row(s) at row {} in spreadsheet {}",
        parsed.count, parsed.start_row, parsed.spreadsheet_id
    );

    let sheet_id =
        resolve_sheet_id(client, &parsed.spreadsheet_id, parsed.sheet_name.as_deref()).await?;

    let inherit_from_before = parsed.inherit_from_before.unwrap_or(parsed.start_row > 1);
    let request = json!({
        "insertDimension": {
            "range": {
                "sheetId": sheet_id,
                "dimension": "ROWS",
                "startIndex": start_index,
                "endIndex": end_index,
            },
            "inheritFromBefore": inherit_from_before,
        }
    });
    send_batch_update(client, &parsed.spreadsheet_id, vec![request])
        .await
        .map_err(|err| {
            let mapped = map_write_error(err, &parsed.spreadsheet_id, "insert rows", false);
            eprintln!("Error inserting rows: {mapped}");
            mapped
        })?;

    Ok(format!(
        "Successfully inserted {} row(s) as rows {}–{end_index}. Rows previously at {} and below moved down by {}.",
        parsed.count, parsed.start_row, parsed.start_row, parsed.count
    ))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RowGroupInput {
    start_row_index: i64,
    end_row_index: i64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct GroupRowsArgs {
    spreadsheet_id: String,
    sheet_name: Option<String>,
    groups: Vec<RowGroupInput>,
}

pub async fn group_rows(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: GroupRowsArgs = parse_args(args)?;
    util::validate_resource_id("spreadsheetId", &parsed.spreadsheet_id)?;
    if parsed.groups.is_empty() {
        return Err(Error::User(
            "groups must contain at least 1 entry.".to_string(),
        ));
    }
    for group in &parsed.groups {
        if group.start_row_index < 1 || group.end_row_index < 1 {
            return Err(Error::User(
                "startRowIndex and endRowIndex must be integers >= 1.".to_string(),
            ));
        }
        if group.end_row_index < group.start_row_index {
            return Err(Error::User(
                "endRowIndex must be greater than or equal to startRowIndex.".to_string(),
            ));
        }
    }

    let client = ctx.client().await?;
    eprintln!("Grouping rows in spreadsheet {}", parsed.spreadsheet_id);

    let sheet_id =
        resolve_sheet_id(client, &parsed.spreadsheet_id, parsed.sheet_name.as_deref()).await?;

    let requests: Vec<Value> = parsed
        .groups
        .iter()
        .map(|g| {
            json!({
                "addDimensionGroup": {
                    "range": {
                        "sheetId": sheet_id,
                        "dimension": "ROWS",
                        "startIndex": g.start_row_index - 1,
                        "endIndex": g.end_row_index,
                    }
                }
            })
        })
        .collect();

    send_batch_update(client, &parsed.spreadsheet_id, requests)
        .await
        .map_err(|err| {
            let mapped = map_write_error(err, &parsed.spreadsheet_id, "group rows", false);
            eprintln!("Error grouping rows: {mapped}");
            mapped
        })?;

    Ok(format!(
        "Successfully created {} row group(s).",
        parsed.groups.len()
    ))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct UngroupAllRowsArgs {
    spreadsheet_id: String,
    sheet_name: Option<String>,
    #[serde(default = "default_total_rows")]
    total_rows: i64,
}

pub async fn ungroup_all_rows(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: UngroupAllRowsArgs = parse_args(args)?;
    util::validate_resource_id("spreadsheetId", &parsed.spreadsheet_id)?;
    if parsed.total_rows < 1 {
        return Err(Error::User(
            "totalRows must be an integer >= 1.".to_string(),
        ));
    }

    let client = ctx.client().await?;
    eprintln!(
        "Removing all row groups from spreadsheet {}",
        parsed.spreadsheet_id
    );

    let sheet_id =
        resolve_sheet_id(client, &parsed.spreadsheet_id, parsed.sheet_name.as_deref()).await?;

    let request = json!({
        "deleteDimensionGroup": {
            "range": {
                "sheetId": sheet_id,
                "dimension": "ROWS",
                "startIndex": 0,
                "endIndex": parsed.total_rows,
            }
        }
    });

    // deleteDimensionGroup removes one level at a time; repeat until API returns 400 (none left).
    let mut removed: usize = 0;
    loop {
        if removed >= MAX_UNGROUP_LEVELS {
            return Err(Error::User(format!(
                "Partially removed row groups ({removed} level(s) cleared): exceeded maximum iteration limit of {MAX_UNGROUP_LEVELS}."
            )));
        }
        match send_batch_update(client, &parsed.spreadsheet_id, vec![request.clone()]).await {
            Ok(_) => removed += 1,
            Err(err) if err.code() == Some(400) => break,
            Err(err) => {
                let msg = api_error_message(&err);
                eprintln!("Error removing row groups: {msg}");
                if removed > 0 {
                    return Err(Error::User(format!(
                        "Partially removed row groups ({removed} level(s) cleared before error): {msg}"
                    )));
                }
                return Err(Error::User(format!("Failed to remove row groups: {msg}")));
            }
        }
    }

    Ok(format!(
        "Successfully removed all row groups ({removed} level(s) cleared)."
    ))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct FreezeRowsAndColumnsArgs {
    spreadsheet_id: String,
    sheet_name: Option<String>,
    frozen_rows: Option<i64>,
    frozen_columns: Option<i64>,
}

pub async fn freeze_rows_and_columns(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: FreezeRowsAndColumnsArgs = parse_args(args)?;
    util::validate_resource_id("spreadsheetId", &parsed.spreadsheet_id)?;
    if parsed.frozen_rows.is_none() && parsed.frozen_columns.is_none() {
        return Err(Error::User(
            "At least one of frozenRows or frozenColumns must be provided.".to_string(),
        ));
    }
    if parsed.frozen_rows.is_some_and(|r| r < 0) || parsed.frozen_columns.is_some_and(|c| c < 0) {
        return Err(Error::User(
            "frozenRows and frozenColumns must be integers >= 0.".to_string(),
        ));
    }

    let client = ctx.client().await?;
    eprintln!(
        "Freezing rows={:?}, cols={:?} in spreadsheet {}",
        parsed.frozen_rows, parsed.frozen_columns, parsed.spreadsheet_id
    );

    let sheet_id =
        resolve_sheet_id(client, &parsed.spreadsheet_id, parsed.sheet_name.as_deref()).await?;

    let mut grid_properties = Map::new();
    let mut field_parts: Vec<&'static str> = Vec::new();
    if let Some(rows) = parsed.frozen_rows {
        grid_properties.insert("frozenRowCount".to_string(), json!(rows));
        field_parts.push("gridProperties.frozenRowCount");
    }
    if let Some(cols) = parsed.frozen_columns {
        grid_properties.insert("frozenColumnCount".to_string(), json!(cols));
        field_parts.push("gridProperties.frozenColumnCount");
    }

    let request = json!({
        "updateSheetProperties": {
            "properties": {
                "sheetId": sheet_id,
                "gridProperties": Value::Object(grid_properties),
            },
            "fields": field_parts.join(","),
        }
    });

    send_batch_update(client, &parsed.spreadsheet_id, vec![request])
        .await
        .map_err(|err| {
            let mapped = map_write_error(err, &parsed.spreadsheet_id, "freeze rows/columns", true);
            eprintln!("Error freezing rows/columns: {mapped}");
            mapped
        })?;

    let mut parts: Vec<String> = Vec::new();
    if let Some(rows) = parsed.frozen_rows {
        parts.push(if rows == 0 {
            "unfroze rows".to_string()
        } else {
            format!("froze top {rows} row(s)")
        });
    }
    if let Some(cols) = parsed.frozen_columns {
        parts.push(if cols == 0 {
            "unfroze columns".to_string()
        } else {
            format!("froze left {cols} column(s)")
        });
    }

    Ok(format!("Successfully {}.", parts.join(" and ")))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct AutoResizeColumnsArgs {
    spreadsheet_id: String,
    sheet_name: Option<String>,
    columns: Option<String>,
}

pub async fn auto_resize_columns(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: AutoResizeColumnsArgs = parse_args(args)?;
    util::validate_resource_id("spreadsheetId", &parsed.spreadsheet_id)?;
    let columns_opt = parsed.columns.as_deref().filter(|s| !s.is_empty());
    let col_bounds = match columns_opt {
        Some(spec) => Some(parse_column_range(spec)?),
        None => None,
    };

    let client = ctx.client().await?;
    eprintln!(
        "Auto-resizing columns in spreadsheet {}",
        parsed.spreadsheet_id
    );

    let sheet_id =
        resolve_sheet_id(client, &parsed.spreadsheet_id, parsed.sheet_name.as_deref()).await?;

    let mut dimensions = Map::new();
    dimensions.insert("sheetId".to_string(), json!(sheet_id));
    dimensions.insert("dimension".to_string(), json!("COLUMNS"));
    if let Some((start_index, end_index)) = col_bounds {
        dimensions.insert("startIndex".to_string(), json!(start_index));
        dimensions.insert("endIndex".to_string(), json!(end_index));
    }

    let request = json!({
        "autoResizeDimensions": {
            "dimensions": Value::Object(dimensions),
        }
    });

    send_batch_update(client, &parsed.spreadsheet_id, vec![request])
        .await
        .map_err(|err| {
            let mapped = map_write_error(err, &parsed.spreadsheet_id, "auto-resize columns", false);
            eprintln!("Error auto-resizing columns: {mapped}");
            mapped
        })?;

    let range_desc = match columns_opt {
        Some(cols) => format!("columns {cols}"),
        None => "all columns".to_string(),
    };
    Ok(format!(
        "Successfully auto-resized {range_desc} to fit content."
    ))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct AutoResizeRowsArgs {
    spreadsheet_id: String,
    sheet_name: Option<String>,
    start_row: Option<i64>,
    end_row: Option<i64>,
}

pub async fn auto_resize_rows(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: AutoResizeRowsArgs = parse_args(args)?;
    util::validate_resource_id("spreadsheetId", &parsed.spreadsheet_id)?;
    if parsed.start_row.is_some_and(|r| r < 1) || parsed.end_row.is_some_and(|r| r < 1) {
        return Err(Error::User(
            "startRow and endRow must be integers >= 1.".to_string(),
        ));
    }
    if let (Some(start), Some(end)) = (parsed.start_row, parsed.end_row) {
        if end < start {
            return Err(Error::User(
                "endRow must be greater than or equal to startRow.".to_string(),
            ));
        }
    }

    let client = ctx.client().await?;
    eprintln!(
        "Auto-resizing rows in spreadsheet {}",
        parsed.spreadsheet_id
    );

    let sheet_id =
        resolve_sheet_id(client, &parsed.spreadsheet_id, parsed.sheet_name.as_deref()).await?;

    let mut dimensions = Map::new();
    dimensions.insert("sheetId".to_string(), json!(sheet_id));
    dimensions.insert("dimension".to_string(), json!("ROWS"));
    if let Some(start) = parsed.start_row {
        dimensions.insert("startIndex".to_string(), json!(start - 1));
    }
    if let Some(end) = parsed.end_row {
        dimensions.insert("endIndex".to_string(), json!(end));
    }

    let request = json!({
        "autoResizeDimensions": {
            "dimensions": Value::Object(dimensions),
        }
    });

    send_batch_update(client, &parsed.spreadsheet_id, vec![request])
        .await
        .map_err(|err| {
            let mapped = map_write_error(err, &parsed.spreadsheet_id, "auto-resize rows", false);
            eprintln!("Error auto-resizing rows: {mapped}");
            mapped
        })?;

    let range_desc = match parsed.start_row {
        Some(start) => {
            let end_label = parsed
                .end_row
                .map_or_else(|| "end".to_string(), |e| e.to_string());
            format!("rows {start}–{end_label}")
        }
        None => "all rows".to_string(),
    };
    Ok(format!(
        "Successfully auto-resized {range_desc} to fit content."
    ))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ColumnWidthSpec {
    column: String,
    width: i64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct SetColumnWidthsArgs {
    spreadsheet_id: String,
    sheet_name: Option<String>,
    column_widths: Vec<ColumnWidthSpec>,
}

pub async fn set_column_widths(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: SetColumnWidthsArgs = parse_args(args)?;
    util::validate_resource_id("spreadsheetId", &parsed.spreadsheet_id)?;
    if parsed.column_widths.is_empty() {
        return Err(Error::User(
            "columnWidths must contain at least 1 entry.".to_string(),
        ));
    }
    let mut parsed_specs: Vec<(i64, i64, i64)> = Vec::with_capacity(parsed.column_widths.len());
    for spec in &parsed.column_widths {
        if spec.width < 0 {
            return Err(Error::User("width must be an integer >= 0.".to_string()));
        }
        let (start_index, end_index) = parse_column_range(&spec.column)?;
        parsed_specs.push((start_index, end_index, spec.width));
    }

    let client = ctx.client().await?;
    eprintln!(
        "Setting column widths in spreadsheet {}",
        parsed.spreadsheet_id
    );

    let sheet_id =
        resolve_sheet_id(client, &parsed.spreadsheet_id, parsed.sheet_name.as_deref()).await?;

    let requests: Vec<Value> = parsed_specs
        .into_iter()
        .map(|(start_index, end_index, width)| {
            json!({
                "updateDimensionProperties": {
                    "range": {
                        "sheetId": sheet_id,
                        "dimension": "COLUMNS",
                        "startIndex": start_index,
                        "endIndex": end_index,
                    },
                    "properties": {
                        "pixelSize": width,
                    },
                    "fields": "pixelSize",
                }
            })
        })
        .collect();

    send_batch_update(client, &parsed.spreadsheet_id, requests)
        .await
        .map_err(|err| {
            let mapped = map_write_error(err, &parsed.spreadsheet_id, "set column widths", true);
            eprintln!("Error setting column widths: {mapped}");
            mapped
        })?;

    let summary: Vec<String> = parsed
        .column_widths
        .iter()
        .map(|cw| format!("{}={}px", cw.column, cw.width))
        .collect();
    Ok(format!(
        "Successfully set column widths: {}.",
        summary.join(", ")
    ))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct SetRowHeightsArgs {
    spreadsheet_id: String,
    sheet_name: Option<String>,
    start_row: i64,
    end_row: i64,
    pixel_size: i64,
}

pub async fn set_row_heights(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: SetRowHeightsArgs = parse_args(args)?;
    util::validate_resource_id("spreadsheetId", &parsed.spreadsheet_id)?;
    if parsed.start_row < 1 || parsed.end_row < 1 {
        return Err(Error::User(
            "startRow and endRow must be integers >= 1.".to_string(),
        ));
    }
    if parsed.end_row < parsed.start_row {
        return Err(Error::User(
            "endRow must be greater than or equal to startRow.".to_string(),
        ));
    }
    if parsed.pixel_size < 2 {
        return Err(Error::User(
            "pixelSize must be an integer >= 2.".to_string(),
        ));
    }

    let client = ctx.client().await?;
    eprintln!(
        "Setting row heights in spreadsheet {}",
        parsed.spreadsheet_id
    );

    let sheet_id =
        resolve_sheet_id(client, &parsed.spreadsheet_id, parsed.sheet_name.as_deref()).await?;

    let request = json!({
        "updateDimensionProperties": {
            "range": {
                "sheetId": sheet_id,
                "dimension": "ROWS",
                "startIndex": parsed.start_row - 1,
                "endIndex": parsed.end_row,
            },
            "properties": {
                "pixelSize": parsed.pixel_size,
            },
            "fields": "pixelSize",
        }
    });

    send_batch_update(client, &parsed.spreadsheet_id, vec![request])
        .await
        .map_err(|err| {
            let mapped = map_write_error(err, &parsed.spreadsheet_id, "set row heights", false);
            eprintln!("Error setting row heights: {mapped}");
            mapped
        })?;

    Ok(format!(
        "Successfully set rows {}–{} to {}px height.",
        parsed.start_row, parsed.end_row, parsed.pixel_size
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::google::Endpoints;
    use wiremock::matchers::{body_json, header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn mock_ctx(server: &MockServer) -> Ctx {
        Ctx::with_token(Endpoints::mock(&server.uri()), "test-token")
    }

    async fn mount_metadata(server: &MockServer, spreadsheet_id: &str) {
        Mock::given(method("GET"))
            .and(path(format!("/sheets/v4/spreadsheets/{spreadsheet_id}")))
            .and(header("authorization", "Bearer test-token"))
            .and(query_param("includeGridData", "false"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "spreadsheetId": spreadsheet_id,
                "sheets": [
                    { "properties": { "sheetId": 0, "title": "Sheet1" } },
                    { "properties": { "sheetId": 42, "title": "Summary" } }
                ]
            })))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn add_sheet_happy_validation_and_errors() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_1:batchUpdate"))
            .and(header("authorization", "Bearer test-token"))
            .and(body_json(json!({
                "requests": [{
                    "addSheet": { "properties": { "title": "Q2" } }
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "replies": [{ "addSheet": { "properties": { "title": "Q2", "sheetId": 77 } } }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let res = add_sheet(&ctx, json!({ "spreadsheetId": "sp_1", "sheetTitle": "Q2" }))
            .await
            .expect("add_sheet succeeds");
        assert_eq!(
            res,
            "Successfully added sheet \"Q2\" (Sheet ID: 77) to spreadsheet."
        );

        assert!(matches!(
            add_sheet(&ctx, json!({ "spreadsheetId": "sp_1", "sheetTitle": "" }))
                .await
                .unwrap_err(),
            Error::User(_)
        ));
        assert!(matches!(
            add_sheet(&ctx, json!({ "spreadsheetId": "..", "sheetTitle": "Q2" }))
                .await
                .unwrap_err(),
            Error::User(_)
        ));

        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_404:batchUpdate"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "error": { "code": 404, "message": "Not found" }
            })))
            .expect(1)
            .mount(&server)
            .await;
        let err = add_sheet(
            &ctx,
            json!({ "spreadsheetId": "sp_404", "sheetTitle": "Q2" }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Spreadsheet not found (ID: sp_404). Check the ID."
        );
    }

    #[tokio::test]
    async fn append_rows_happy_validation_and_errors() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(
                "/sheets/v4/spreadsheets/sp_1/values/Sheet1%21A1:append",
            ))
            .and(query_param("valueInputOption", "RAW"))
            .and(query_param("insertDataOption", "INSERT_ROWS"))
            .and(body_json(json!({
                "values": [["Alpha", 10, true, null]]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "updates": {
                    "updatedCells": 4,
                    "updatedRows": 1,
                    "updatedRange": "Sheet1!A5:D5"
                }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let res = append_rows(
            &ctx,
            json!({
                "spreadsheetId": "sp_1",
                "range": "Sheet1!A1",
                "values": [["Alpha", 10, true, null]],
                "valueInputOption": "RAW"
            }),
        )
        .await
        .expect("append_rows succeeds");
        assert_eq!(
            res,
            "Successfully appended 1 row(s) (4 cells) to spreadsheet. Updated range: Sheet1!A5:D5"
        );

        assert!(matches!(
            append_rows(
                &ctx,
                json!({
                    "spreadsheetId": "sp_1",
                    "range": ".",
                    "values": [["x"]]
                })
            )
            .await
            .unwrap_err(),
            Error::User(_)
        ));
        assert!(matches!(
            append_rows(
                &ctx,
                json!({
                    "spreadsheetId": "sp_1",
                    "range": "A1",
                    "values": [[{ "bad": 1 }]]
                })
            )
            .await
            .unwrap_err(),
            Error::User(_)
        ));

        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_403/values/A1:append"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": { "code": 403, "message": "Forbidden" }
            })))
            .expect(1)
            .mount(&server)
            .await;
        let err = append_rows(
            &ctx,
            json!({
                "spreadsheetId": "sp_403",
                "range": "A1",
                "values": [["x"]]
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Permission denied for spreadsheet (ID: sp_403). Ensure you have write access."
        );
    }

    #[tokio::test]
    async fn clear_range_happy_validation_and_errors() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(
                "/sheets/v4/spreadsheets/sp_1/values/Sheet1%21A1%3AB10:clear",
            ))
            .and(body_json(json!({})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "clearedRange": "Sheet1!A1:B10"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let res = clear_range(
            &ctx,
            json!({ "spreadsheetId": "sp_1", "range": "Sheet1!A1:B10" }),
        )
        .await
        .expect("clear_range succeeds");
        assert_eq!(res, "Successfully cleared range Sheet1!A1:B10.");

        assert!(matches!(
            clear_range(&ctx, json!({ "spreadsheetId": "", "range": "A1" }))
                .await
                .unwrap_err(),
            Error::User(_)
        ));

        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_404/values/A1:clear"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "error": { "code": 404, "message": "Missing" }
            })))
            .expect(1)
            .mount(&server)
            .await;
        let err = clear_range(&ctx, json!({ "spreadsheetId": "sp_404", "range": "A1" }))
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Spreadsheet not found (ID: sp_404). Check the ID."
        );
    }

    #[tokio::test]
    async fn batch_write_happy_validation_and_errors() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_1/values:batchUpdate"))
            .and(body_json(json!({
                "valueInputOption": "USER_ENTERED",
                "data": [
                    { "range": "Sheet1!A1:B1", "values": [["A", "B"]] },
                    { "range": "Summary!A1", "values": [[42]] }
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "totalUpdatedCells": 3,
                "totalUpdatedRows": 2,
                "totalUpdatedColumns": 2,
                "totalUpdatedSheets": 2
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let res = batch_write(
            &ctx,
            json!({
                "spreadsheetId": "sp_1",
                "data": [
                    { "range": "Sheet1!A1:B1", "values": [["A", "B"]] },
                    { "range": "Summary!A1", "values": [[42]] }
                ]
            }),
        )
        .await
        .expect("batch_write succeeds");
        assert_eq!(
            res,
            "Successfully batch-wrote 3 cells (2 rows, 2 columns) across 2 sheet(s) in 2 range(s)."
        );

        assert!(matches!(
            batch_write(&ctx, json!({ "spreadsheetId": "sp_1", "data": [] }))
                .await
                .unwrap_err(),
            Error::User(_)
        ));
        assert!(matches!(
            batch_write(
                &ctx,
                json!({
                    "spreadsheetId": "sp_1",
                    "data": [{ "range": "A1", "values": [[["nested"]]] }]
                })
            )
            .await
            .unwrap_err(),
            Error::User(_)
        ));

        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_403/values:batchUpdate"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": { "code": 403, "message": "Forbidden" }
            })))
            .expect(1)
            .mount(&server)
            .await;
        let err = batch_write(
            &ctx,
            json!({
                "spreadsheetId": "sp_403",
                "data": [{ "range": "A1", "values": [["x"]] }]
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Permission denied for spreadsheet (ID: sp_403). Ensure you have write access."
        );
    }

    #[tokio::test]
    async fn read_spreadsheet_happy_validation_and_errors() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/sheets/v4/spreadsheets/sp_1/values/Sheet1%21A1%3AB2"))
            .and(query_param("valueRenderOption", "FORMULA"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "range": "Sheet1!A1:B2",
                "values": [["=SUM(C1:C2)", 10]]
            })))
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let res = read_spreadsheet(
            &ctx,
            json!({
                "spreadsheetId": "sp_1",
                "range": "Sheet1!A1:B2",
                "valueRenderOption": "FORMULA"
            }),
        )
        .await
        .expect("read_spreadsheet succeeds");
        let parsed: Value = serde_json::from_str(&res).expect("valid JSON");
        assert_eq!(parsed["range"], "Sheet1!A1:B2");
        assert_eq!(parsed["values"], json!([["=SUM(C1:C2)", 10]]));
        let keys: Vec<&str> = parsed
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, vec!["range", "values"]);

        assert!(matches!(
            read_spreadsheet(
                &ctx,
                json!({ "spreadsheetId": "sp_1", "range": "A1", "valueRenderOption": "INVALID" })
            )
            .await
            .unwrap_err(),
            Error::User(_)
        ));

        Mock::given(method("GET"))
            .and(path("/sheets/v4/spreadsheets/sp_404/values/A1"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "error": { "code": 404, "message": "Missing" }
            })))
            .mount(&server)
            .await;
        let err = read_spreadsheet(&ctx, json!({ "spreadsheetId": "sp_404", "range": "A1" }))
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Spreadsheet not found (ID: sp_404). Check the ID."
        );
    }

    #[tokio::test]
    async fn write_spreadsheet_happy_validation_and_errors() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/sheets/v4/spreadsheets/sp_1/values/Sheet1%21A1%3AB2"))
            .and(query_param("valueInputOption", "USER_ENTERED"))
            .and(body_json(json!({
                "values": [["Name", "Score"], ["Example", 99]]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "updatedCells": 4,
                "updatedRows": 2,
                "updatedColumns": 2
            })))
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let res = write_spreadsheet(
            &ctx,
            json!({
                "spreadsheetId": "sp_1",
                "range": "Sheet1!A1:B2",
                "values": [["Name", "Score"], ["Example", 99]]
            }),
        )
        .await
        .expect("write_spreadsheet succeeds");
        assert_eq!(
            res,
            "Successfully wrote 4 cells (2 rows, 2 columns) to range Sheet1!A1:B2."
        );

        let too_many_rows: Vec<Vec<Value>> = vec![vec![json!("x")]; 501];
        assert!(matches!(
            write_spreadsheet(
                &ctx,
                json!({ "spreadsheetId": "sp_1", "range": "A1", "values": too_many_rows })
            )
            .await
            .unwrap_err(),
            Error::User(_)
        ));
        let too_many_cols: Vec<Value> = vec![json!(1); 501];
        assert!(matches!(
            write_spreadsheet(
                &ctx,
                json!({ "spreadsheetId": "sp_1", "range": "A1", "values": [too_many_cols] })
            )
            .await
            .unwrap_err(),
            Error::User(_)
        ));

        Mock::given(method("PUT"))
            .and(path("/sheets/v4/spreadsheets/sp_403/values/A1"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": { "code": 403, "message": "Forbidden" }
            })))
            .mount(&server)
            .await;
        let err = write_spreadsheet(
            &ctx,
            json!({ "spreadsheetId": "sp_403", "range": "A1", "values": [["x"]] }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Permission denied for spreadsheet (ID: sp_403). Ensure you have write access."
        );
    }

    #[tokio::test]
    async fn rename_delete_duplicate_and_copy_sheet() {
        let server = MockServer::start().await;
        let ctx = mock_ctx(&server);

        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_1:batchUpdate"))
            .and(body_json(json!({
                "requests": [{
                    "updateSheetProperties": {
                        "properties": { "sheetId": 0, "title": "Renamed" },
                        "fields": "title"
                    }
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;
        let res = rename_sheet(
            &ctx,
            json!({ "spreadsheetId": "sp_1", "sheetId": 0, "newName": "Renamed" }),
        )
        .await
        .expect("rename_sheet succeeds");
        assert_eq!(res, "Successfully renamed sheet (ID: 0) to \"Renamed\".");
        assert!(matches!(
            rename_sheet(
                &ctx,
                json!({ "spreadsheetId": "sp_1", "sheetId": 0, "newName": "" })
            )
            .await
            .unwrap_err(),
            Error::User(_)
        ));

        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_del:batchUpdate"))
            .and(body_json(json!({
                "requests": [{ "deleteSheet": { "sheetId": 42 } }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;
        let res = delete_sheet(&ctx, json!({ "spreadsheetId": "sp_del", "sheetId": 42 }))
            .await
            .expect("delete_sheet succeeds");
        assert_eq!(res, "Successfully deleted sheet (ID: 42) from spreadsheet.");

        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_dup:batchUpdate"))
            .and(body_json(json!({
                "requests": [{ "duplicateSheet": { "sourceSheetId": 0 } }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "replies": [{ "duplicateSheet": { "properties": { "title": "Copy of Sheet1", "sheetId": 99 } } }]
            })))
            .expect(1)
            .mount(&server)
            .await;
        let res = duplicate_sheet(&ctx, json!({ "spreadsheetId": "sp_dup", "sheetId": 0 }))
            .await
            .expect("duplicate_sheet without name succeeds");
        assert_eq!(
            res,
            "Successfully duplicated sheet as \"Copy of Sheet1\" (Sheet ID: 99)."
        );

        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_dup2:batchUpdate"))
            .and(body_json(json!({
                "requests": [{ "duplicateSheet": { "sourceSheetId": 0, "newSheetName": "Backup" } }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "replies": [{ "duplicateSheet": { "properties": { "title": "Backup", "sheetId": 100 } } }]
            })))
            .expect(1)
            .mount(&server)
            .await;
        let res = duplicate_sheet(
            &ctx,
            json!({ "spreadsheetId": "sp_dup2", "sheetId": 0, "newSheetName": "Backup" }),
        )
        .await
        .expect("duplicate_sheet with name succeeds");
        assert_eq!(
            res,
            "Successfully duplicated sheet as \"Backup\" (Sheet ID: 100)."
        );
        assert!(matches!(
            duplicate_sheet(
                &ctx,
                json!({ "spreadsheetId": "sp_dup2", "sheetId": 0, "newSheetName": "" })
            )
            .await
            .unwrap_err(),
            Error::User(_)
        ));

        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_src/sheets/42:copyTo"))
            .and(body_json(json!({ "destinationSpreadsheetId": "sp_dst" })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "title": "Copy of Summary",
                "sheetId": 555
            })))
            .expect(1)
            .mount(&server)
            .await;
        let res = copy_sheet_to(
            &ctx,
            json!({
                "sourceSpreadsheetId": "sp_src",
                "sheetId": 42,
                "destinationSpreadsheetId": "sp_dst"
            }),
        )
        .await
        .expect("copy_sheet_to succeeds");
        assert_eq!(
            res,
            "Successfully copied sheet to destination as \"Copy of Summary\" (Sheet ID: 555)."
        );
        assert!(matches!(
            copy_sheet_to(
                &ctx,
                json!({
                    "sourceSpreadsheetId": ".",
                    "sheetId": 42,
                    "destinationSpreadsheetId": "sp_dst"
                })
            )
            .await
            .unwrap_err(),
            Error::User(_)
        ));
    }

    #[tokio::test]
    async fn delete_and_insert_rows_happy_validation_and_errors() {
        let server = MockServer::start().await;
        mount_metadata(&server, "sp_1").await;
        let ctx = mock_ctx(&server);

        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_1:batchUpdate"))
            .and(body_json(json!({
                "requests": [{
                    "deleteDimension": {
                        "range": {
                            "sheetId": 42,
                            "dimension": "ROWS",
                            "startIndex": 1,
                            "endIndex": 4
                        }
                    }
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;
        let res = delete_rows(
            &ctx,
            json!({
                "spreadsheetId": "sp_1",
                "sheetName": "Summary",
                "startRow": 2,
                "endRow": 4
            }),
        )
        .await
        .expect("delete_rows succeeds");
        assert_eq!(
            res,
            "Successfully deleted 3 row(s) (2–4). Rows below moved up by 3."
        );

        assert!(matches!(
            delete_rows(
                &ctx,
                json!({ "spreadsheetId": "sp_1", "startRow": 5, "endRow": 3 })
            )
            .await
            .unwrap_err(),
            Error::User(_)
        ));
        let err = delete_rows(
            &ctx,
            json!({
                "spreadsheetId": "sp_1",
                "sheetName": "MissingTab",
                "startRow": 1,
                "endRow": 1
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Sheet \"MissingTab\" not found in spreadsheet."
        );

        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_ins:batchUpdate"))
            .and(body_json(json!({
                "requests": [{
                    "insertDimension": {
                        "range": {
                            "sheetId": 0,
                            "dimension": "ROWS",
                            "startIndex": 0,
                            "endIndex": 2
                        },
                        "inheritFromBefore": false
                    }
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;
        mount_metadata(&server, "sp_ins").await;
        let res = insert_rows(
            &ctx,
            json!({
                "spreadsheetId": "sp_ins",
                "startRow": 1,
                "count": 2
            }),
        )
        .await
        .expect("insert_rows at row 1 defaults inheritFromBefore=false");
        assert_eq!(
            res,
            "Successfully inserted 2 row(s) as rows 1–2. Rows previously at 1 and below moved down by 2."
        );

        assert!(matches!(
            insert_rows(
                &ctx,
                json!({
                    "spreadsheetId": "sp_ins",
                    "startRow": 1,
                    "count": 1,
                    "inheritFromBefore": true
                })
            )
            .await
            .unwrap_err(),
            Error::User(_)
        ));
    }

    #[tokio::test]
    async fn group_and_ungroup_rows_including_partial_write_error() {
        let server = MockServer::start().await;
        mount_metadata(&server, "sp_grp").await;
        let ctx = mock_ctx(&server);

        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_grp:batchUpdate"))
            .and(body_json(json!({
                "requests": [
                    {
                        "addDimensionGroup": {
                            "range": { "sheetId": 0, "dimension": "ROWS", "startIndex": 1, "endIndex": 5 }
                        }
                    },
                    {
                        "addDimensionGroup": {
                            "range": { "sheetId": 0, "dimension": "ROWS", "startIndex": 6, "endIndex": 10 }
                        }
                    }
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;
        let res = group_rows(
            &ctx,
            json!({
                "spreadsheetId": "sp_grp",
                "groups": [
                    { "startRowIndex": 2, "endRowIndex": 5 },
                    { "startRowIndex": 7, "endRowIndex": 10 }
                ]
            }),
        )
        .await
        .expect("group_rows succeeds");
        assert_eq!(res, "Successfully created 2 row group(s).");

        assert!(matches!(
            group_rows(&ctx, json!({ "spreadsheetId": "sp_grp", "groups": [] }))
                .await
                .unwrap_err(),
            Error::User(_)
        ));

        mount_metadata(&server, "sp_ung").await;
        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_ung:batchUpdate"))
            .and(body_json(json!({
                "requests": [{
                    "deleteDimensionGroup": {
                        "range": { "sheetId": 0, "dimension": "ROWS", "startIndex": 0, "endIndex": 200 }
                    }
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .up_to_n_times(2)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_ung:batchUpdate"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "error": { "code": 400, "message": "No dimension group exists" }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let res = ungroup_all_rows(&ctx, json!({ "spreadsheetId": "sp_ung", "totalRows": 200 }))
            .await
            .expect("ungroup_all_rows clears 2 levels and stops on 400");
        assert_eq!(
            res,
            "Successfully removed all row groups (2 level(s) cleared)."
        );

        // Partial-write failure midway: 1 level succeeds, 2nd call fails with 500
        mount_metadata(&server, "sp_partial").await;
        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_partial:batchUpdate"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_partial:batchUpdate"))
            .respond_with(ResponseTemplate::new(500).set_body_json(json!({
                "error": { "code": 500, "message": "Backend failure" }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let err = ungroup_all_rows(&ctx, json!({ "spreadsheetId": "sp_partial" }))
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Partially removed row groups (1 level(s) cleared before error): Backend failure"
        );
    }

    #[tokio::test]
    async fn freeze_auto_resize_and_dimension_sizes() {
        let server = MockServer::start().await;
        mount_metadata(&server, "sp_dim").await;
        let ctx = mock_ctx(&server);

        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_dim:batchUpdate"))
            .and(body_json(json!({
                "requests": [{
                    "updateSheetProperties": {
                        "properties": {
                            "sheetId": 0,
                            "gridProperties": { "frozenRowCount": 1, "frozenColumnCount": 0 }
                        },
                        "fields": "gridProperties.frozenRowCount,gridProperties.frozenColumnCount"
                    }
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;
        let res = freeze_rows_and_columns(
            &ctx,
            json!({ "spreadsheetId": "sp_dim", "frozenRows": 1, "frozenColumns": 0 }),
        )
        .await
        .expect("freeze_rows_and_columns succeeds");
        assert_eq!(res, "Successfully froze top 1 row(s) and unfroze columns.");
        assert!(matches!(
            freeze_rows_and_columns(&ctx, json!({ "spreadsheetId": "sp_dim" }))
                .await
                .unwrap_err(),
            Error::User(_)
        ));

        mount_metadata(&server, "sp_ac").await;
        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_ac:batchUpdate"))
            .and(body_json(json!({
                "requests": [{
                    "autoResizeDimensions": {
                        "dimensions": {
                            "sheetId": 0,
                            "dimension": "COLUMNS",
                            "startIndex": 0,
                            "endIndex": 27
                        }
                    }
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;
        let res = auto_resize_columns(&ctx, json!({ "spreadsheetId": "sp_ac", "columns": "A:AA" }))
            .await
            .expect("auto_resize_columns succeeds");
        assert_eq!(
            res,
            "Successfully auto-resized columns A:AA to fit content."
        );
        assert!(matches!(
            auto_resize_columns(&ctx, json!({ "spreadsheetId": "sp_ac", "columns": "D:B" }))
                .await
                .unwrap_err(),
            Error::User(_)
        ));

        mount_metadata(&server, "sp_ar").await;
        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_ar:batchUpdate"))
            .and(body_json(json!({
                "requests": [{
                    "autoResizeDimensions": {
                        "dimensions": {
                            "sheetId": 42,
                            "dimension": "ROWS",
                            "startIndex": 1,
                            "endIndex": 10
                        }
                    }
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;
        let res = auto_resize_rows(
            &ctx,
            json!({
                "spreadsheetId": "sp_ar",
                "sheetName": "Summary",
                "startRow": 2,
                "endRow": 10
            }),
        )
        .await
        .expect("auto_resize_rows succeeds");
        assert_eq!(res, "Successfully auto-resized rows 2–10 to fit content.");
        assert!(matches!(
            auto_resize_rows(
                &ctx,
                json!({ "spreadsheetId": "sp_ar", "startRow": 5, "endRow": 2 })
            )
            .await
            .unwrap_err(),
            Error::User(_)
        ));

        mount_metadata(&server, "sp_cw").await;
        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_cw:batchUpdate"))
            .and(body_json(json!({
                "requests": [
                    {
                        "updateDimensionProperties": {
                            "range": { "sheetId": 0, "dimension": "COLUMNS", "startIndex": 0, "endIndex": 1 },
                            "properties": { "pixelSize": 120 },
                            "fields": "pixelSize"
                        }
                    },
                    {
                        "updateDimensionProperties": {
                            "range": { "sheetId": 0, "dimension": "COLUMNS", "startIndex": 1, "endIndex": 4 },
                            "properties": { "pixelSize": 0 },
                            "fields": "pixelSize"
                        }
                    }
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;
        let res = set_column_widths(
            &ctx,
            json!({
                "spreadsheetId": "sp_cw",
                "columnWidths": [
                    { "column": "A", "width": 120 },
                    { "column": "B:D", "width": 0 }
                ]
            }),
        )
        .await
        .expect("set_column_widths succeeds");
        assert_eq!(res, "Successfully set column widths: A=120px, B:D=0px.");
        assert!(matches!(
            set_column_widths(
                &ctx,
                json!({ "spreadsheetId": "sp_cw", "columnWidths": [{ "column": "A", "width": -1 }] })
            )
            .await
            .unwrap_err(),
            Error::User(_)
        ));

        mount_metadata(&server, "sp_rh").await;
        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_rh:batchUpdate"))
            .and(body_json(json!({
                "requests": [{
                    "updateDimensionProperties": {
                        "range": { "sheetId": 0, "dimension": "ROWS", "startIndex": 0, "endIndex": 5 },
                        "properties": { "pixelSize": 40 },
                        "fields": "pixelSize"
                    }
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;
        let res = set_row_heights(
            &ctx,
            json!({
                "spreadsheetId": "sp_rh",
                "startRow": 1,
                "endRow": 5,
                "pixelSize": 40
            }),
        )
        .await
        .expect("set_row_heights succeeds");
        assert_eq!(res, "Successfully set rows 1–5 to 40px height.");
        assert!(matches!(
            set_row_heights(
                &ctx,
                json!({ "spreadsheetId": "sp_rh", "startRow": 1, "endRow": 5, "pixelSize": 1 })
            )
            .await
            .unwrap_err(),
            Error::User(_)
        ));
    }
}
