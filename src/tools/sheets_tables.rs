//! Tools ported in this module: createTable, getTable, listTables, deleteTable, updateTableRange, appendTableRows.
//!
//! Differences from original JS:
//! - Input schemas use `serde(deny_unknown_fields)` on all tools (including `createTable`, which used `z.object` in JS).
//! - `appendTableRows` forwards `valueInputOption` (`RAW` or `USER_ENTERED`, default `USER_ENTERED`) to `values.append` instead of ignoring it and hardcoding `USER_ENTERED`, and reuses the already-resolved table instead of fetching spreadsheet metadata a second time.
//! - `updateTableRange` reuses `sheetId` from `resolve_table_identifier` instead of making a second redundant `spreadsheets.get` call before `batchUpdate`, and reports partial completion if `batchUpdate` succeeds but the follow-up metadata fetch fails.
//! - `deleteTable` with `deleteData: true` validates the clear range before deleting and reports partial completion if `deleteTable` succeeds but `values.clear` fails.
//! - `parse_a1_to_grid_range` rejects non-positive 1-based row numbers (`< 1`) and guards against integer overflow in column letters.
//! - `createTable` sends `TableColumnProperties.columnType` for every column type in the tool schema
//!   (`NUMBER` maps to `DOUBLE` and `CHECKBOX` to `BOOLEAN`), which `dataValidationRule` requires
//!   for `DROPDOWN` columns.
//! - `deleteTable` (`deleteData: true`) and `appendTableRows` single-quote the sheet name in the A1
//!   range sent to `values.clear` / `values.append`, so sheet names with spaces or apostrophes
//!   resolve correctly. The quoted range is echoed in `clearedRange` / `updatedRange`.

use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::auth::Ctx;
use crate::error::{Error, Result};
use crate::google::{Api, GoogleClient};
use crate::tools::sheets::parse_sheet_range as parse_range;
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

fn to_pretty_json<T: Serialize>(value: &T) -> Result<String> {
    serde_json::to_string_pretty(value)
        .map_err(|err| Error::User(format!("Failed to serialize response: {err}")))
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
    let sheets = metadata
        .get("sheets")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    if let Some(name) = sheet_name.filter(|s| !s.is_empty()) {
        for sheet in sheets {
            let props = sheet.get("properties");
            let title = props.and_then(|p| p.get("title")).and_then(Value::as_str);
            if title == Some(name) {
                if let Some(sheet_id) = props.and_then(|p| p.get("sheetId")).and_then(Value::as_i64)
                {
                    return Ok(sheet_id);
                }
            }
        }
        return Err(Error::User(format!(
            "Sheet \"{name}\" not found in spreadsheet."
        )));
    }

    sheets
        .first()
        .and_then(|s| s.get("properties"))
        .and_then(|p| p.get("sheetId"))
        .and_then(Value::as_i64)
        .ok_or_else(|| Error::User("Spreadsheet has no sheets.".to_string()))
}

fn col_letters_to_index(col: &str) -> Result<i64> {
    if col.is_empty() {
        return Err(Error::User("Column letters must not be empty.".to_string()));
    }
    let mut index: i64 = 0;
    for b in col.bytes() {
        let upper = b.to_ascii_uppercase();
        if !upper.is_ascii_uppercase() {
            return Err(Error::User(format!("Invalid column letters: {col}")));
        }
        index = index
            .checked_mul(26)
            .and_then(|v| v.checked_add(i64::from(upper - b'A' + 1)))
            .ok_or_else(|| Error::User(format!("Column reference out of range: {col}")))?;
    }
    Ok(index - 1)
}

fn row_col_to_a1(row: i64, col: i64) -> Result<String> {
    if row < 0 || col < 0 {
        return Err(Error::User(format!(
            "Row and column indices must be non-negative. Got row: {row}, col: {col}"
        )));
    }
    let mut col_bytes = Vec::new();
    let mut col_num = col + 1;
    while col_num > 0 {
        col_num -= 1;
        let rem = (col_num % 26) as u8;
        col_bytes.push(b'A' + rem);
        col_num /= 26;
    }
    col_bytes.reverse();
    let col_str = String::from_utf8(col_bytes)
        .map_err(|err| Error::User(format!("Invalid column encoding: {err}")))?;
    Ok(format!("{col_str}{}", row + 1))
}

fn parse_positive_row(raw: &str, a1_range: &str) -> Result<i64> {
    let row = raw.parse::<i64>().map_err(|_| {
        Error::User(format!(
            "Invalid range format: \"{a1_range}\". Expected \"A1:B2\", \"1:1\" (whole row), or \"A:A\" (whole column)."
        ))
    })?;
    if row < 1 {
        return Err(Error::User(format!(
            "Invalid range format: \"{a1_range}\". Row numbers must be at least 1."
        )));
    }
    Ok(row)
}

fn split_cell_ref(cell: &str) -> Option<(&str, &str)> {
    if !cell.is_ascii() {
        return None;
    }
    let digit_idx = cell.bytes().position(|b| b.is_ascii_digit())?;
    if digit_idx == 0 {
        return None;
    }
    let (cols, rows) = cell.split_at(digit_idx);
    if cols.bytes().all(|b| b.is_ascii_alphabetic())
        && !rows.is_empty()
        && rows.bytes().all(|b| b.is_ascii_digit())
    {
        Some((cols, rows))
    } else {
        None
    }
}

fn parse_a1_to_grid_range(a1_range: &str, sheet_id: i64) -> Result<Value> {
    let invalid_format = || {
        Error::User(format!(
            "Invalid range format: \"{a1_range}\". Expected \"A1:B2\", \"1:1\" (whole row), or \"A:A\" (whole column)."
        ))
    };

    let (left, right_opt) = match a1_range.split_once(':') {
        Some((l, r)) => {
            if r.contains(':') {
                return Err(invalid_format());
            }
            (l, Some(r))
        }
        None => (a1_range, None),
    };

    // Whole-row pattern: "1:3" or "1"
    let is_digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let right_is_digits = match right_opt {
        Some(r) => is_digits(r),
        None => true,
    };
    if is_digits(left) && right_is_digits {
        let start_row = parse_positive_row(left, a1_range)? - 1;
        let end_row = match right_opt {
            Some(r) => parse_positive_row(r, a1_range)?,
            None => start_row + 1,
        };
        return Ok(json!({
            "sheetId": sheet_id,
            "startRowIndex": start_row,
            "endRowIndex": end_row,
        }));
    }

    // Whole-column pattern: "A:C" or "A"
    let is_alpha = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphabetic());
    let right_is_alpha = match right_opt {
        Some(c) => is_alpha(c),
        None => true,
    };
    if is_alpha(left) && right_is_alpha {
        let start_col = col_letters_to_index(left)?;
        let end_col = match right_opt {
            Some(c) => col_letters_to_index(c)? + 1,
            None => start_col + 1,
        };
        return Ok(json!({
            "sheetId": sheet_id,
            "startColumnIndex": start_col,
            "endColumnIndex": end_col,
        }));
    }

    // Standard A1 pattern: "A1" or "A1:B2"
    let (start_col_str, start_row_str) = split_cell_ref(left).ok_or_else(invalid_format)?;
    let start_col = col_letters_to_index(start_col_str)?;
    let start_row = parse_positive_row(start_row_str, a1_range)? - 1;

    let (end_col, end_row) = match right_opt {
        Some(right) => {
            let (end_col_str, end_row_str) = split_cell_ref(right).ok_or_else(invalid_format)?;
            let ec = col_letters_to_index(end_col_str)? + 1;
            let er = parse_positive_row(end_row_str, a1_range)?;
            (ec, er)
        }
        None => (start_col + 1, start_row + 1),
    };

    Ok(json!({
        "sheetId": sheet_id,
        "startRowIndex": start_row,
        "endRowIndex": end_row,
        "startColumnIndex": start_col,
        "endColumnIndex": end_col,
    }))
}

fn quote_sheet_name(sheet_name: &str) -> String {
    format!("'{}'", sheet_name.replace('\'', "''"))
}

fn format_table_range_a1(table: &Value, sheet_name: Option<&str>) -> Result<String> {
    let Some(range) = table.get("range").filter(|v| v.is_object()) else {
        return Ok("Unknown".to_string());
    };
    let start_row = range
        .get("startRowIndex")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let start_col = range
        .get("startColumnIndex")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let end_row = range
        .get("endRowIndex")
        .and_then(Value::as_i64)
        .filter(|&v| v != 0)
        .unwrap_or(1)
        - 1;
    let end_col = range
        .get("endColumnIndex")
        .and_then(Value::as_i64)
        .filter(|&v| v != 0)
        .unwrap_or(1)
        - 1;

    let start_a1 = row_col_to_a1(start_row, start_col)?;
    let end_a1 = row_col_to_a1(end_row, end_col)?;
    Ok(match sheet_name {
        Some(sheet) => format!("{sheet}!{start_a1}:{end_a1}"),
        None => format!("{start_a1}:{end_a1}"),
    })
}

struct ResolvedTable {
    table: Value,
    sheet_id: i64,
    sheet_name: String,
}

async fn resolve_table_identifier(
    client: &GoogleClient,
    spreadsheet_id: &str,
    table_identifier: &str,
) -> Result<ResolvedTable> {
    let metadata = get_spreadsheet_metadata(client, spreadsheet_id).await?;
    let sheets = metadata
        .get("sheets")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let target_lower = table_identifier.to_lowercase();
    for sheet in sheets {
        let props = sheet.get("properties");
        let Some(sheet_id) = props.and_then(|p| p.get("sheetId")).and_then(Value::as_i64) else {
            continue;
        };
        let sheet_name = props
            .and_then(|p| p.get("title"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("Unknown")
            .to_string();

        let tables = sheet
            .get("tables")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        for table in tables {
            if !table.is_object() {
                continue;
            }
            let id_match = table
                .get("tableId")
                .and_then(Value::as_str)
                .is_some_and(|id| id == table_identifier);
            let name_match = table
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| name.to_lowercase() == target_lower);
            if id_match || name_match {
                return Ok(ResolvedTable {
                    table: table.clone(),
                    sheet_id,
                    sheet_name,
                });
            }
        }
    }

    Err(Error::User(format!(
        "Table \"{table_identifier}\" not found in spreadsheet. Use listTables to see available tables."
    )))
}

async fn list_all_tables(
    client: &GoogleClient,
    spreadsheet_id: &str,
    sheet_name_filter: Option<&str>,
) -> Result<Vec<ResolvedTable>> {
    let metadata = get_spreadsheet_metadata(client, spreadsheet_id).await?;
    let sheets = metadata
        .get("sheets")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let filter = sheet_name_filter.filter(|s| !s.is_empty());
    let mut result = Vec::new();
    for sheet in sheets {
        let props = sheet.get("properties");
        let Some(sheet_id) = props.and_then(|p| p.get("sheetId")).and_then(Value::as_i64) else {
            continue;
        };
        if let Some(expected_name) = filter {
            let title = props.and_then(|p| p.get("title")).and_then(Value::as_str);
            if title != Some(expected_name) {
                continue;
            }
        }
        let sheet_name = props
            .and_then(|p| p.get("title"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("Unknown")
            .to_string();

        let tables = sheet
            .get("tables")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        for table in tables {
            if table.is_object() {
                result.push(ResolvedTable {
                    table: table.clone(),
                    sheet_id,
                    sheet_name: sheet_name.clone(),
                });
            }
        }
    }

    Ok(result)
}

async fn clear_range(client: &GoogleClient, spreadsheet_id: &str, range: &str) -> Result<Value> {
    util::validate_resource_id("spreadsheetId", spreadsheet_id)?;
    util::validate_resource_id("range", range)?;
    let path = format!(
        "spreadsheets/{}/values/{}:clear",
        util::seg(spreadsheet_id),
        util::seg(range)
    );
    let body = json!({});
    client
        .send_json(Method::POST, Api::Sheets, &path, &[], Some(&body))
        .await
        .map_err(|err| match err.code() {
            Some(404) => Error::User(format!(
                "Spreadsheet not found (ID: {spreadsheet_id}). Check the ID."
            )),
            Some(403) => Error::User(format!(
                "Permission denied for spreadsheet (ID: {spreadsheet_id}). Ensure you have write access."
            )),
            _ => Error::User(format!("Failed to clear range: {}", api_error_message(&err))),
        })
}

fn table_column_count(table: &Value) -> usize {
    table
        .get("columnProperties")
        .and_then(Value::as_array)
        .map_or(0, Vec::len)
}

// ============================================================================
// createTable
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
enum ColumnType {
    Text,
    Number,
    Date,
    Dropdown,
    Checkbox,
    Percent,
    Currency,
}

impl ColumnType {
    /// `TableColumnProperties.columnType` value for this column type.
    fn api_name(self) -> &'static str {
        match self {
            Self::Text => "TEXT",
            Self::Number => "DOUBLE",
            Self::Date => "DATE",
            Self::Dropdown => "DROPDOWN",
            Self::Checkbox => "BOOLEAN",
            Self::Percent => "PERCENT",
            Self::Currency => "CURRENCY",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct CreateTableColumn {
    column_name: String,
    #[serde(default)]
    column_type: Option<ColumnType>,
    #[serde(default)]
    dropdown_values: Option<Vec<String>>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct CreateTableArgs {
    spreadsheet_id: String,
    name: String,
    range: String,
    #[serde(default)]
    columns: Option<Vec<CreateTableColumn>>,
    #[serde(default = "default_true")]
    has_header_row: bool,
    #[serde(default)]
    has_footer_row: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CreateTableOut<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    table_id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<Value>,
    range: &'a str,
    column_count: usize,
    message: String,
}

pub async fn create_table(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: CreateTableArgs = parse_args(args)?;
    // Accepted for schema parity with the original tool (not sent to addTable API).
    let _ = (parsed.has_header_row, parsed.has_footer_row);

    if parsed.name.is_empty() {
        return Err(Error::User(
            "name must be at least 1 character.".to_string(),
        ));
    }
    if parsed.range.trim().is_empty() {
        return Err(Error::User("range must not be empty.".to_string()));
    }
    if let Some(cols) = parsed.columns.as_deref() {
        for col in cols {
            if col.column_name.is_empty() {
                return Err(Error::User(
                    "columnName must be at least 1 character.".to_string(),
                ));
            }
            if col.column_type == Some(ColumnType::Dropdown)
                && !col.dropdown_values.as_ref().is_some_and(|v| !v.is_empty())
            {
                return Err(Error::User(
                    "DROPDOWN column type requires dropdownValues to be specified with at least one option."
                        .to_string(),
                ));
            }
        }
    }
    util::validate_resource_id("spreadsheetId", &parsed.spreadsheet_id)?;

    let client = ctx.client().await?;
    eprintln!(
        "Creating table \"{}\" in spreadsheet: {}",
        parsed.name, parsed.spreadsheet_id
    );

    let (sheet_name, a1_range) = parse_range(&parsed.range);
    let sheet_id = resolve_sheet_id(client, &parsed.spreadsheet_id, sheet_name.as_deref()).await?;
    let grid_range = parse_a1_to_grid_range(a1_range, sheet_id)?;

    let column_properties = parsed
        .columns
        .as_deref()
        .filter(|cols| !cols.is_empty())
        .map(|cols| {
            cols.iter()
                .enumerate()
                .map(|(index, col)| {
                    let mut prop = json!({
                        "columnIndex": index,
                        "columnName": col.column_name,
                    });
                    if let Some(column_type) = col.column_type {
                        prop["columnType"] = json!(column_type.api_name());
                    }
                    if let (Some(ColumnType::Dropdown), Some(vals)) = (
                        col.column_type,
                        col.dropdown_values.as_deref().filter(|v| !v.is_empty()),
                    ) {
                        let values_json: Vec<Value> = vals
                            .iter()
                            .map(|v| json!({ "userEnteredValue": v }))
                            .collect();
                        prop["dataValidationRule"] = json!({
                            "condition": {
                                "type": "ONE_OF_LIST",
                                "values": values_json,
                            }
                        });
                    }
                    prop
                })
                .collect::<Vec<Value>>()
        });

    let mut table_obj = json!({
        "name": parsed.name,
        "range": grid_range,
    });
    if let Some(cols) = column_properties {
        table_obj["columnProperties"] = Value::Array(cols);
    }

    let path = format!(
        "spreadsheets/{}:batchUpdate",
        util::seg(&parsed.spreadsheet_id)
    );
    let body = json!({
        "requests": [
            {
                "addTable": {
                    "table": table_obj,
                }
            }
        ]
    });

    let response = client
        .send_json(Method::POST, Api::Sheets, &path, &[], Some(&body))
        .await
        .map_err(|err| {
            let msg = api_error_message(&err);
            eprintln!("Error creating table: {msg}");
            match err.code() {
                Some(400) => Error::User(format!("Invalid table definition: {msg}")),
                Some(403) => Error::User(
                    "Permission denied. Ensure you have write access to this spreadsheet."
                        .to_string(),
                ),
                _ => Error::User(format!("Failed to create table: {msg}")),
            }
        })?;

    let table = response
        .get("replies")
        .and_then(Value::as_array)
        .and_then(|replies| replies.first())
        .and_then(|reply| reply.get("addTable"))
        .and_then(|add_table| add_table.get("table"))
        .filter(|t| t.is_object())
        .ok_or_else(|| {
            Error::User("Failed to create table - no table returned in response.".to_string())
        })?;

    to_pretty_json(&CreateTableOut {
        table_id: table.get("tableId").cloned(),
        name: table.get("name").cloned(),
        range: &parsed.range,
        column_count: table_column_count(table),
        message: format!("Table \"{}\" created successfully.", parsed.name),
    })
}

// ============================================================================
// getTable
// ============================================================================

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct GetTableArgs {
    spreadsheet_id: String,
    table_identifier: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TableColumnOut {
    #[serde(skip_serializing_if = "Option::is_none")]
    index: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<Value>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GetTableOut {
    #[serde(skip_serializing_if = "Option::is_none")]
    table_id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<Value>,
    sheet_name: String,
    sheet_id: i64,
    range: String,
    columns: Vec<TableColumnOut>,
    column_count: usize,
}

pub async fn get_table(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: GetTableArgs = parse_args(args)?;
    util::validate_resource_id("spreadsheetId", &parsed.spreadsheet_id)?;

    let client = ctx.client().await?;
    eprintln!("Getting table details for: {}", parsed.table_identifier);

    let resolved =
        resolve_table_identifier(client, &parsed.spreadsheet_id, &parsed.table_identifier)
            .await
            .map_err(|err| {
                eprintln!("Error getting table details: {err}");
                err
            })?;

    let columns: Vec<TableColumnOut> = resolved
        .table
        .get("columnProperties")
        .and_then(Value::as_array)
        .map(|cols| {
            cols.iter()
                .map(|col| TableColumnOut {
                    index: col.get("columnIndex").cloned(),
                    name: col.get("columnName").cloned(),
                })
                .collect()
        })
        .unwrap_or_default();

    let range = format_table_range_a1(&resolved.table, Some(&resolved.sheet_name))?;

    to_pretty_json(&GetTableOut {
        table_id: resolved.table.get("tableId").cloned(),
        name: resolved.table.get("name").cloned(),
        sheet_name: resolved.sheet_name,
        sheet_id: resolved.sheet_id,
        range,
        columns,
        column_count: table_column_count(&resolved.table),
    })
}

// ============================================================================
// listTables
// ============================================================================

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ListTablesArgs {
    spreadsheet_id: String,
    #[serde(default)]
    sheet_name: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ListTableItemOut {
    #[serde(skip_serializing_if = "Option::is_none")]
    table_id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<Value>,
    sheet_name: String,
    column_count: usize,
    range: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ListTablesEmptyOut<'a> {
    spreadsheet_id: &'a str,
    sheet_filter: &'a str,
    tables: Vec<ListTableItemOut>,
    message: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ListTablesOut<'a> {
    spreadsheet_id: &'a str,
    sheet_filter: &'a str,
    count: usize,
    tables: Vec<ListTableItemOut>,
}

pub async fn list_tables(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: ListTablesArgs = parse_args(args)?;
    util::validate_resource_id("spreadsheetId", &parsed.spreadsheet_id)?;

    let client = ctx.client().await?;
    eprintln!("Listing tables for spreadsheet: {}", parsed.spreadsheet_id);

    let tables = list_all_tables(client, &parsed.spreadsheet_id, parsed.sheet_name.as_deref())
        .await
        .map_err(|err| {
            eprintln!("Error listing tables: {err}");
            err
        })?;

    let sheet_filter = parsed
        .sheet_name
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("All sheets");

    if tables.is_empty() {
        return to_pretty_json(&ListTablesEmptyOut {
            spreadsheet_id: &parsed.spreadsheet_id,
            sheet_filter,
            tables: Vec::new(),
            message: "No tables found. Use createTable to create a table.",
        });
    }

    let mut table_list = Vec::with_capacity(tables.len());
    for item in tables {
        let range = format_table_range_a1(&item.table, Some(&item.sheet_name))?;
        table_list.push(ListTableItemOut {
            table_id: item.table.get("tableId").cloned(),
            name: item.table.get("name").cloned(),
            sheet_name: item.sheet_name,
            column_count: table_column_count(&item.table),
            range,
        });
    }

    to_pretty_json(&ListTablesOut {
        spreadsheet_id: &parsed.spreadsheet_id,
        sheet_filter,
        count: table_list.len(),
        tables: table_list,
    })
}

// ============================================================================
// deleteTable
// ============================================================================

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct DeleteTableArgs {
    spreadsheet_id: String,
    table_identifier: String,
    #[serde(default)]
    delete_data: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DeleteTableOut {
    #[serde(skip_serializing_if = "Option::is_none")]
    table_id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<Value>,
    deleted: bool,
    data_cleared: bool,
    cleared_range: Option<String>,
    message: String,
}

pub async fn delete_table(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: DeleteTableArgs = parse_args(args)?;
    util::validate_resource_id("spreadsheetId", &parsed.spreadsheet_id)?;

    let client = ctx.client().await?;
    eprintln!(
        "Deleting table \"{}\" from spreadsheet: {}",
        parsed.table_identifier, parsed.spreadsheet_id
    );

    let resolved =
        resolve_table_identifier(client, &parsed.spreadsheet_id, &parsed.table_identifier)
            .await
            .map_err(|err| {
                eprintln!("Error deleting table: {err}");
                err
            })?;

    let table_id = resolved
        .table
        .get("tableId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let table_name = resolved
        .table
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("");

    let target_clear_range =
        if parsed.delete_data && resolved.table.get("range").is_some_and(Value::is_object) {
            let a1 = format_table_range_a1(&resolved.table, None)?;
            let range = format!("{}!{a1}", quote_sheet_name(&resolved.sheet_name));
            util::validate_resource_id("range", &range)?;
            Some(range)
        } else {
            None
        };

    let path = format!(
        "spreadsheets/{}:batchUpdate",
        util::seg(&parsed.spreadsheet_id)
    );
    let body = json!({
        "requests": [
            {
                "deleteTable": {
                    "tableId": table_id,
                }
            }
        ]
    });

    client
        .send_json(Method::POST, Api::Sheets, &path, &[], Some(&body))
        .await
        .map_err(|err| {
            let msg = api_error_message(&err);
            eprintln!("Error deleting table: {msg}");
            match err.code() {
                Some(404) => Error::User(format!("Table not found (ID: {table_id}).")),
                Some(403) => Error::User(
                    "Permission denied. Ensure you have write access to this spreadsheet."
                        .to_string(),
                ),
                _ => Error::User(format!("Failed to delete table: {msg}")),
            }
        })?;

    if let Some(ref range) = target_clear_range {
        clear_range(client, &parsed.spreadsheet_id, range)
            .await
            .map_err(|err| {
                let msg = api_error_message(&err);
                eprintln!("Table deleted but clearing range failed: {msg}");
                Error::User(format!(
                    "Table \"{table_name}\" (ID: {table_id}) was deleted, but clearing cell data in range \"{range}\" failed: {msg}"
                ))
            })?;
    }

    let message = if parsed.delete_data {
        format!("Table \"{table_name}\" deleted and data cleared.")
    } else {
        format!("Table \"{table_name}\" deleted. Data preserved in range.")
    };

    to_pretty_json(&DeleteTableOut {
        table_id: resolved.table.get("tableId").cloned(),
        name: resolved.table.get("name").cloned(),
        deleted: true,
        data_cleared: parsed.delete_data,
        cleared_range: target_clear_range,
        message,
    })
}

// ============================================================================
// updateTableRange
// ============================================================================

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct UpdateTableRangeArgs {
    spreadsheet_id: String,
    table_identifier: String,
    range: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UpdateTableRangeOut<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    table_id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<Value>,
    old_range: String,
    new_range: &'a str,
    column_count: usize,
    message: String,
}

pub async fn update_table_range(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: UpdateTableRangeArgs = parse_args(args)?;
    util::validate_resource_id("spreadsheetId", &parsed.spreadsheet_id)?;
    if parsed.range.trim().is_empty() {
        return Err(Error::User("range must not be empty.".to_string()));
    }

    let client = ctx.client().await?;
    eprintln!(
        "Updating table range for \"{}\": {}",
        parsed.table_identifier, parsed.range
    );

    let resolved =
        resolve_table_identifier(client, &parsed.spreadsheet_id, &parsed.table_identifier)
            .await
            .map_err(|err| {
                eprintln!("Error updating table range: {err}");
                err
            })?;

    let (_, a1_range) = parse_range(&parsed.range);
    let new_grid_range = parse_a1_to_grid_range(a1_range, resolved.sheet_id)?;
    let old_range = format_table_range_a1(&resolved.table, None)?;

    let table_id = resolved
        .table
        .get("tableId")
        .and_then(Value::as_str)
        .unwrap_or("");

    let path = format!(
        "spreadsheets/{}:batchUpdate",
        util::seg(&parsed.spreadsheet_id)
    );
    let body = json!({
        "requests": [
            {
                "updateTable": {
                    "table": {
                        "tableId": table_id,
                        "range": new_grid_range,
                    },
                    "fields": "range",
                }
            }
        ]
    });

    client
        .send_json(Method::POST, Api::Sheets, &path, &[], Some(&body))
        .await
        .map_err(|err| {
            let msg = api_error_message(&err);
            eprintln!("Error updating table range: {msg}");
            match err.code() {
                Some(404) => Error::User(format!("Table not found (ID: {table_id}).")),
                Some(400) => Error::User(format!("Invalid range: {msg}")),
                Some(403) => Error::User(
                    "Permission denied. Ensure you have write access to this spreadsheet."
                        .to_string(),
                ),
                _ => Error::User(format!("Failed to update table range: {msg}")),
            }
        })?;

    // The Google Sheets API may not return the table object in the batchUpdate response
    // even though the update succeeded. Fetch the updated table metadata.
    let lookup_id = if table_id.is_empty() {
        parsed.table_identifier.as_str()
    } else {
        table_id
    };
    let updated = resolve_table_identifier(client, &parsed.spreadsheet_id, lookup_id)
        .await
        .map_err(|err| {
            let msg = api_error_message(&err);
            eprintln!("Table range updated, but failed to fetch updated table: {msg}");
            Error::User(format!(
                "Table (ID: {table_id}) range was updated to \"{}\", but fetching the updated table details failed: {msg}",
                parsed.range
            ))
        })?;

    let updated_name = updated
        .table
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("");

    to_pretty_json(&UpdateTableRangeOut {
        table_id: updated.table.get("tableId").cloned(),
        name: updated.table.get("name").cloned(),
        old_range,
        new_range: &parsed.range,
        column_count: table_column_count(&updated.table),
        message: format!("Table \"{updated_name}\" range updated successfully."),
    })
}

// ============================================================================
// appendTableRows
// ============================================================================

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum ValueInputOption {
    Raw,
    #[default]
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

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct AppendTableRowsArgs {
    spreadsheet_id: String,
    table_identifier: String,
    values: Vec<Vec<Value>>,
    #[serde(default)]
    value_input_option: ValueInputOption,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AppendTableRowsOut {
    #[serde(skip_serializing_if = "Option::is_none")]
    table_id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<Value>,
    rows_appended: usize,
    updated_range: String,
    message: String,
}

pub async fn append_table_rows(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: AppendTableRowsArgs = parse_args(args)?;
    util::validate_resource_id("spreadsheetId", &parsed.spreadsheet_id)?;

    if parsed.values.is_empty() {
        return Err(Error::User(
            "values must contain at least one row.".to_string(),
        ));
    }
    for row in &parsed.values {
        for cell in row {
            if !matches!(
                cell,
                Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_)
            ) {
                return Err(Error::User(
                    "values cells must be string, number, boolean, or null.".to_string(),
                ));
            }
        }
    }

    let client = ctx.client().await?;
    eprintln!(
        "Appending {} rows to table \"{}\"",
        parsed.values.len(),
        parsed.table_identifier
    );

    let resolved =
        resolve_table_identifier(client, &parsed.spreadsheet_id, &parsed.table_identifier)
            .await
            .map_err(|err| {
                eprintln!("Error appending table rows: {err}");
                err
            })?;

    let range_obj = resolved
        .table
        .get("range")
        .filter(|v| v.is_object())
        .ok_or_else(|| Error::User("Table does not have a range defined.".to_string()))?;

    let start_row_index = range_obj
        .get("endRowIndex")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let start_col_index = range_obj
        .get("startColumnIndex")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let end_col_index = range_obj
        .get("endColumnIndex")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    let rows_len = i64::try_from(parsed.values.len())
        .map_err(|_| Error::User("Too many rows to append.".to_string()))?;
    let end_row_index = start_row_index
        .checked_add(rows_len - 1)
        .ok_or_else(|| Error::User("Target append row index out of range.".to_string()))?;

    let start_a1 = row_col_to_a1(start_row_index, start_col_index)?;
    let end_a1 = row_col_to_a1(end_row_index, end_col_index - 1)?;
    let append_range = format!(
        "{}!{start_a1}:{end_a1}",
        quote_sheet_name(&resolved.sheet_name)
    );
    util::validate_resource_id("range", &append_range)?;

    let table_id = resolved
        .table
        .get("tableId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let table_name = resolved
        .table
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("");

    let path = format!(
        "spreadsheets/{}/values/{}:append",
        util::seg(&parsed.spreadsheet_id),
        util::seg(&append_range)
    );
    let query = [
        (
            "valueInputOption",
            parsed.value_input_option.as_str().to_string(),
        ),
        ("insertDataOption", "INSERT_ROWS".to_string()),
    ];
    let body = json!({
        "values": parsed.values,
    });

    let response = client
        .send_json(Method::POST, Api::Sheets, &path, &query, Some(&body))
        .await
        .map_err(|err| {
            let msg = api_error_message(&err);
            eprintln!("Error appending table rows: {msg}");
            match err.code() {
                Some(404) => {
                    Error::User(format!("Table or spreadsheet not found (ID: {table_id})."))
                }
                Some(400) => Error::User(format!("Invalid data: {msg}")),
                Some(403) => Error::User(
                    "Permission denied. Ensure you have write access to this spreadsheet."
                        .to_string(),
                ),
                _ => Error::User(format!("Failed to append table rows: {msg}")),
            }
        })?;

    let updated_range = response
        .get("updates")
        .and_then(|u| u.get("updatedRange"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(&append_range)
        .to_string();
    let rows_appended = parsed.values.len();

    to_pretty_json(&AppendTableRowsOut {
        table_id: resolved.table.get("tableId").cloned(),
        name: resolved.table.get("name").cloned(),
        rows_appended,
        updated_range,
        message: format!("Successfully appended {rows_appended} row(s) to table \"{table_name}\"."),
    })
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

    fn sample_metadata_json() -> Value {
        json!({
            "spreadsheetId": "sp_123",
            "sheets": [
                {
                    "properties": {
                        "sheetId": 0,
                        "title": "Tasks"
                    },
                    "tables": [
                        {
                            "tableId": "tbl_1",
                            "name": "ProjectTasks",
                            "range": {
                                "sheetId": 0,
                                "startRowIndex": 0,
                                "endRowIndex": 5,
                                "startColumnIndex": 0,
                                "endColumnIndex": 3
                            },
                            "columnProperties": [
                                { "columnIndex": 0, "columnName": "Title" },
                                { "columnIndex": 1, "columnName": "Status" },
                                { "columnIndex": 2, "columnName": "Owner" }
                            ]
                        }
                    ]
                },
                {
                    "properties": {
                        "sheetId": 42,
                        "title": "Archive"
                    },
                    "tables": [
                        {
                            "tableId": "tbl_2",
                            "name": "OldItems",
                            "range": {
                                "sheetId": 42,
                                "startRowIndex": 1,
                                "endRowIndex": 4,
                                "startColumnIndex": 1,
                                "endColumnIndex": 3
                            },
                            "columnProperties": [
                                { "columnIndex": 0, "columnName": "Item" },
                                { "columnIndex": 1, "columnName": "Year" }
                            ]
                        }
                    ]
                }
            ]
        })
    }

    #[tokio::test]
    async fn create_table_with_columns_and_dropdown_succeeds() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/sheets/v4/spreadsheets/sp_123"))
            .and(query_param("includeGridData", "false"))
            .and(header("authorization", "Bearer test-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "spreadsheetId": "sp_123",
                "sheets": [
                    { "properties": { "sheetId": 0, "title": "Sheet1" } },
                    { "properties": { "sheetId": 77, "title": "My Sheet" } }
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_123:batchUpdate"))
            .and(header("authorization", "Bearer test-token"))
            .and(body_json(json!({
                "requests": [
                    {
                        "addTable": {
                            "table": {
                                "name": "SprintBoard",
                                "range": {
                                    "sheetId": 77,
                                    "startRowIndex": 0,
                                    "endRowIndex": 10,
                                    "startColumnIndex": 0,
                                    "endColumnIndex": 2
                                },
                                "columnProperties": [
                                    {
                                        "columnIndex": 0,
                                        "columnName": "Task",
                                        "columnType": "TEXT"
                                    },
                                    {
                                        "columnIndex": 1,
                                        "columnName": "Status",
                                        "columnType": "DROPDOWN",
                                        "dataValidationRule": {
                                            "condition": {
                                                "type": "ONE_OF_LIST",
                                                "values": [
                                                    { "userEnteredValue": "Todo" },
                                                    { "userEnteredValue": "Done" }
                                                ]
                                            }
                                        }
                                    }
                                ]
                            }
                        }
                    }
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "replies": [
                    {
                        "addTable": {
                            "table": {
                                "tableId": "tbl_new",
                                "name": "SprintBoard",
                                "columnProperties": [
                                    { "columnIndex": 0, "columnName": "Task" },
                                    { "columnIndex": 1, "columnName": "Status" }
                                ]
                            }
                        }
                    }
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let res = create_table(
            &ctx,
            json!({
                "spreadsheetId": "sp_123",
                "name": "SprintBoard",
                "range": "'My Sheet'!A1:B10",
                "columns": [
                    { "columnName": "Task", "columnType": "TEXT" },
                    { "columnName": "Status", "columnType": "DROPDOWN", "dropdownValues": ["Todo", "Done"] }
                ],
                "hasHeaderRow": true,
                "hasFooterRow": false
            }),
        )
        .await
        .expect("create_table succeeds");

        let parsed: Value = serde_json::from_str(&res).expect("valid JSON");
        assert_eq!(parsed["tableId"], "tbl_new");
        assert_eq!(parsed["name"], "SprintBoard");
        assert_eq!(parsed["range"], "'My Sheet'!A1:B10");
        assert_eq!(parsed["columnCount"], 2);
        assert_eq!(
            parsed["message"],
            "Table \"SprintBoard\" created successfully."
        );

        let keys: Vec<&String> = parsed.as_object().expect("JSON object").keys().collect();
        assert_eq!(keys, ["tableId", "name", "range", "columnCount", "message"]);
    }

    #[tokio::test]
    async fn create_table_sends_column_type_for_every_column_type() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/sheets/v4/spreadsheets/sp_types"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "spreadsheetId": "sp_types",
                "sheets": [{ "properties": { "sheetId": 0, "title": "Sheet1" } }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_types:batchUpdate"))
            .and(body_json(json!({
                "requests": [{
                    "addTable": {
                        "table": {
                            "name": "Typed",
                            "range": {
                                "sheetId": 0,
                                "startRowIndex": 0,
                                "endRowIndex": 3,
                                "startColumnIndex": 0,
                                "endColumnIndex": 7
                            },
                            "columnProperties": [
                                { "columnIndex": 0, "columnName": "A", "columnType": "TEXT" },
                                { "columnIndex": 1, "columnName": "B", "columnType": "DOUBLE" },
                                { "columnIndex": 2, "columnName": "C", "columnType": "DATE" },
                                {
                                    "columnIndex": 3,
                                    "columnName": "D",
                                    "columnType": "DROPDOWN",
                                    "dataValidationRule": {
                                        "condition": {
                                            "type": "ONE_OF_LIST",
                                            "values": [{ "userEnteredValue": "x" }]
                                        }
                                    }
                                },
                                { "columnIndex": 4, "columnName": "E", "columnType": "BOOLEAN" },
                                { "columnIndex": 5, "columnName": "F", "columnType": "PERCENT" },
                                { "columnIndex": 6, "columnName": "G", "columnType": "CURRENCY" }
                            ]
                        }
                    }
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "replies": [{ "addTable": { "table": { "tableId": "tbl_types", "name": "Typed" } } }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        create_table(
            &ctx,
            json!({
                "spreadsheetId": "sp_types",
                "name": "Typed",
                "range": "A1:G3",
                "columns": [
                    { "columnName": "A", "columnType": "TEXT" },
                    { "columnName": "B", "columnType": "NUMBER" },
                    { "columnName": "C", "columnType": "DATE" },
                    { "columnName": "D", "columnType": "DROPDOWN", "dropdownValues": ["x"] },
                    { "columnName": "E", "columnType": "CHECKBOX" },
                    { "columnName": "F", "columnType": "PERCENT" },
                    { "columnName": "G", "columnType": "CURRENCY" }
                ]
            }),
        )
        .await
        .expect("create_table with every column type succeeds");
    }

    #[tokio::test]
    async fn create_table_without_columns_omits_column_properties_and_maps_errors() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/sheets/v4/spreadsheets/sp_auto"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "spreadsheetId": "sp_auto",
                "sheets": [{ "properties": { "sheetId": 0, "title": "Sheet1" } }]
            })))
            .expect(2)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_auto:batchUpdate"))
            .and(body_json(json!({
                "requests": [
                    {
                        "addTable": {
                            "table": {
                                "name": "AutoTable",
                                "range": {
                                    "sheetId": 0,
                                    "startRowIndex": 1,
                                    "endRowIndex": 5,
                                    "startColumnIndex": 0,
                                    "endColumnIndex": 3
                                }
                            }
                        }
                    }
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "replies": [{ "addTable": { "table": { "tableId": "tbl_auto", "name": "AutoTable" } } }]
            })))
            .up_to_n_times(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let res = create_table(
            &ctx,
            json!({
                "spreadsheetId": "sp_auto",
                "name": "AutoTable",
                "range": "A2:C5"
            }),
        )
        .await
        .expect("create_table without columns succeeds");
        let parsed: Value = serde_json::from_str(&res).expect("valid JSON");
        assert_eq!(parsed["columnCount"], 0);

        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_auto:batchUpdate"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "error": { "code": 400, "message": "Duplicate table name" }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let err = create_table(
            &ctx,
            json!({
                "spreadsheetId": "sp_auto",
                "name": "AutoTable",
                "range": "A2:C5"
            }),
        )
        .await
        .expect_err("400 maps to UserError");
        assert_eq!(
            err.to_string(),
            "Invalid table definition: Duplicate table name"
        );
    }

    #[tokio::test]
    async fn create_table_validates_inputs() {
        let server = MockServer::start().await;
        let ctx = mock_ctx(&server);

        let err = create_table(
            &ctx,
            json!({ "spreadsheetId": "sp_1", "name": "", "range": "A1:B2" }),
        )
        .await
        .expect_err("empty name fails");
        assert!(matches!(err, Error::User(_)));

        let err = create_table(
            &ctx,
            json!({
                "spreadsheetId": "sp_1",
                "name": "T",
                "range": "A1:B2",
                "columns": [{ "columnName": "Status", "columnType": "DROPDOWN" }]
            }),
        )
        .await
        .expect_err("DROPDOWN without dropdownValues fails");
        assert!(err.to_string().contains("DROPDOWN"));

        let err = create_table(
            &ctx,
            json!({
                "spreadsheetId": "sp_1",
                "name": "T",
                "range": "A1:B2",
                "columns": [{ "columnName": "Status", "columnType": "DROPDOWN", "dropdownValues": [] }]
            }),
        )
        .await
        .expect_err("DROPDOWN with empty dropdownValues fails");
        assert!(err.to_string().contains("DROPDOWN"));

        let err = create_table(
            &ctx,
            json!({ "spreadsheetId": "sp_1", "name": "T", "range": "A1:B2", "extra": 1 }),
        )
        .await
        .expect_err("unknown field fails");
        assert!(err.to_string().contains("Invalid arguments"));
    }

    #[tokio::test]
    async fn get_table_resolves_by_name_case_insensitively_and_by_id() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/sheets/v4/spreadsheets/sp_123"))
            .and(query_param("includeGridData", "false"))
            .respond_with(ResponseTemplate::new(200).set_body_json(sample_metadata_json()))
            .expect(2)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let by_name = get_table(
            &ctx,
            json!({ "spreadsheetId": "sp_123", "tableIdentifier": "projecttasks" }),
        )
        .await
        .expect("get_table by case-insensitive name succeeds");
        let parsed: Value = serde_json::from_str(&by_name).expect("valid JSON");
        assert_eq!(parsed["tableId"], "tbl_1");
        assert_eq!(parsed["name"], "ProjectTasks");
        assert_eq!(parsed["sheetName"], "Tasks");
        assert_eq!(parsed["sheetId"], 0);
        assert_eq!(parsed["range"], "Tasks!A1:C5");
        assert_eq!(parsed["columnCount"], 3);
        assert_eq!(parsed["columns"][0], json!({ "index": 0, "name": "Title" }));

        let keys: Vec<&String> = parsed.as_object().expect("object").keys().collect();
        assert_eq!(
            keys,
            [
                "tableId",
                "name",
                "sheetName",
                "sheetId",
                "range",
                "columns",
                "columnCount"
            ]
        );

        let by_id = get_table(
            &ctx,
            json!({ "spreadsheetId": "sp_123", "tableIdentifier": "tbl_2" }),
        )
        .await
        .expect("get_table by id succeeds");
        let parsed2: Value = serde_json::from_str(&by_id).expect("valid JSON");
        assert_eq!(parsed2["range"], "Archive!B2:C4");
        assert_eq!(parsed2["sheetId"], 42);
    }

    #[tokio::test]
    async fn get_table_handles_not_found_and_api_errors() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/sheets/v4/spreadsheets/sp_123"))
            .respond_with(ResponseTemplate::new(200).set_body_json(sample_metadata_json()))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let err = get_table(
            &ctx,
            json!({ "spreadsheetId": "sp_123", "tableIdentifier": "Missing" }),
        )
        .await
        .expect_err("missing table fails");
        assert_eq!(
            err.to_string(),
            "Table \"Missing\" not found in spreadsheet. Use listTables to see available tables."
        );

        Mock::given(method("GET"))
            .and(path("/sheets/v4/spreadsheets/sp_404"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "error": { "code": 404, "message": "Not Found" }
            })))
            .expect(1)
            .mount(&server)
            .await;
        let err_404 = get_table(
            &ctx,
            json!({ "spreadsheetId": "sp_404", "tableIdentifier": "tbl_1" }),
        )
        .await
        .expect_err("404 maps to UserError");
        assert_eq!(
            err_404.to_string(),
            "Spreadsheet not found (ID: sp_404). Check the ID."
        );
    }

    #[tokio::test]
    async fn list_tables_all_filtered_and_empty() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/sheets/v4/spreadsheets/sp_123"))
            .and(query_param("includeGridData", "false"))
            .respond_with(ResponseTemplate::new(200).set_body_json(sample_metadata_json()))
            .expect(3)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let all = list_tables(&ctx, json!({ "spreadsheetId": "sp_123" }))
            .await
            .expect("list_tables all succeeds");
        let parsed_all: Value = serde_json::from_str(&all).expect("valid JSON");
        assert_eq!(parsed_all["sheetFilter"], "All sheets");
        assert_eq!(parsed_all["count"], 2);
        assert_eq!(parsed_all["tables"][0]["range"], "Tasks!A1:C5");
        assert_eq!(parsed_all["tables"][1]["range"], "Archive!B2:C4");
        let keys: Vec<&String> = parsed_all.as_object().expect("object").keys().collect();
        assert_eq!(keys, ["spreadsheetId", "sheetFilter", "count", "tables"]);

        let filtered = list_tables(
            &ctx,
            json!({ "spreadsheetId": "sp_123", "sheetName": "Archive" }),
        )
        .await
        .expect("list_tables filtered succeeds");
        let parsed_filt: Value = serde_json::from_str(&filtered).expect("valid JSON");
        assert_eq!(parsed_filt["sheetFilter"], "Archive");
        assert_eq!(parsed_filt["count"], 1);
        assert_eq!(parsed_filt["tables"][0]["tableId"], "tbl_2");

        let empty = list_tables(
            &ctx,
            json!({ "spreadsheetId": "sp_123", "sheetName": "NoSuchSheet" }),
        )
        .await
        .expect("list_tables empty succeeds");
        let parsed_empty: Value = serde_json::from_str(&empty).expect("valid JSON");
        assert_eq!(parsed_empty["tables"], json!([]));
        assert_eq!(
            parsed_empty["message"],
            "No tables found. Use createTable to create a table."
        );
        assert!(parsed_empty.get("count").is_none());
    }

    #[tokio::test]
    async fn delete_table_preserve_and_clear_data_and_partial_failure() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/sheets/v4/spreadsheets/sp_123"))
            .respond_with(ResponseTemplate::new(200).set_body_json(sample_metadata_json()))
            .expect(2)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_123:batchUpdate"))
            .and(body_json(json!({
                "requests": [{ "deleteTable": { "tableId": "tbl_1" } }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(2)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let preserved = delete_table(
            &ctx,
            json!({ "spreadsheetId": "sp_123", "tableIdentifier": "ProjectTasks" }),
        )
        .await
        .expect("delete_table preserving data succeeds");
        let parsed_pres: Value = serde_json::from_str(&preserved).expect("valid JSON");
        assert_eq!(parsed_pres["deleted"], true);
        assert_eq!(parsed_pres["dataCleared"], false);
        assert_eq!(parsed_pres["clearedRange"], Value::Null);
        assert_eq!(
            parsed_pres["message"],
            "Table \"ProjectTasks\" deleted. Data preserved in range."
        );
        let keys: Vec<&String> = parsed_pres.as_object().expect("object").keys().collect();
        assert_eq!(
            keys,
            [
                "tableId",
                "name",
                "deleted",
                "dataCleared",
                "clearedRange",
                "message"
            ]
        );

        Mock::given(method("POST"))
            .and(path(
                "/sheets/v4/spreadsheets/sp_123/values/%27Tasks%27%21A1%3AC5:clear",
            ))
            .and(body_json(json!({})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "spreadsheetId": "sp_123",
                "clearedRange": "Tasks!A1:C5"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let cleared = delete_table(
            &ctx,
            json!({
                "spreadsheetId": "sp_123",
                "tableIdentifier": "tbl_1",
                "deleteData": true
            }),
        )
        .await
        .expect("delete_table clearing data succeeds");
        let parsed_clr: Value = serde_json::from_str(&cleared).expect("valid JSON");
        assert_eq!(parsed_clr["dataCleared"], true);
        assert_eq!(parsed_clr["clearedRange"], "'Tasks'!A1:C5");
        assert_eq!(
            parsed_clr["message"],
            "Table \"ProjectTasks\" deleted and data cleared."
        );

        // Partial write: deleteTable succeeds, values.clear returns 403
        let server2 = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/sheets/v4/spreadsheets/sp_123"))
            .respond_with(ResponseTemplate::new(200).set_body_json(sample_metadata_json()))
            .expect(1)
            .mount(&server2)
            .await;
        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_123:batchUpdate"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server2)
            .await;
        Mock::given(method("POST"))
            .and(path(
                "/sheets/v4/spreadsheets/sp_123/values/%27Tasks%27%21A1%3AC5:clear",
            ))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": { "code": 403, "message": "Forbidden" }
            })))
            .expect(1)
            .mount(&server2)
            .await;

        let ctx2 = mock_ctx(&server2);
        let partial_err = delete_table(
            &ctx2,
            json!({
                "spreadsheetId": "sp_123",
                "tableIdentifier": "tbl_1",
                "deleteData": true
            }),
        )
        .await
        .expect_err("partial failure must be reported");
        let msg = partial_err.to_string();
        assert!(msg.contains("was deleted"));
        assert!(msg.contains("'Tasks'!A1:C5"));
    }

    #[tokio::test]
    async fn update_table_range_succeeds_and_reports_partial_failure() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/sheets/v4/spreadsheets/sp_123"))
            .respond_with(ResponseTemplate::new(200).set_body_json(sample_metadata_json()))
            .up_to_n_times(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_123:batchUpdate"))
            .and(body_json(json!({
                "requests": [
                    {
                        "updateTable": {
                            "table": {
                                "tableId": "tbl_1",
                                "range": {
                                    "sheetId": 0,
                                    "startRowIndex": 0,
                                    "endRowIndex": 15,
                                    "startColumnIndex": 0,
                                    "endColumnIndex": 4
                                }
                            },
                            "fields": "range"
                        }
                    }
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "replies": [{}] })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/sheets/v4/spreadsheets/sp_123"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "spreadsheetId": "sp_123",
                "sheets": [{
                    "properties": { "sheetId": 0, "title": "Tasks" },
                    "tables": [{
                        "tableId": "tbl_1",
                        "name": "ProjectTasks",
                        "range": {
                            "sheetId": 0,
                            "startRowIndex": 0,
                            "endRowIndex": 15,
                            "startColumnIndex": 0,
                            "endColumnIndex": 4
                        },
                        "columnProperties": [
                            { "columnIndex": 0, "columnName": "Title" },
                            { "columnIndex": 1, "columnName": "Status" },
                            { "columnIndex": 2, "columnName": "Owner" },
                            { "columnIndex": 3, "columnName": "Priority" }
                        ]
                    }]
                }]
            })))
            .up_to_n_times(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let res = update_table_range(
            &ctx,
            json!({
                "spreadsheetId": "sp_123",
                "tableIdentifier": "ProjectTasks",
                "range": "Tasks!A1:D15"
            }),
        )
        .await
        .expect("update_table_range succeeds");
        let parsed: Value = serde_json::from_str(&res).expect("valid JSON");
        assert_eq!(parsed["tableId"], "tbl_1");
        assert_eq!(parsed["oldRange"], "A1:C5");
        assert_eq!(parsed["newRange"], "Tasks!A1:D15");
        assert_eq!(parsed["columnCount"], 4);
        assert_eq!(
            parsed["message"],
            "Table \"ProjectTasks\" range updated successfully."
        );
        let keys: Vec<&String> = parsed.as_object().expect("object").keys().collect();
        assert_eq!(
            keys,
            [
                "tableId",
                "name",
                "oldRange",
                "newRange",
                "columnCount",
                "message"
            ]
        );

        // Partial write: initial GET succeeds, batchUpdate succeeds, follow-up GET fails with 403
        let server2 = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/sheets/v4/spreadsheets/sp_123"))
            .respond_with(ResponseTemplate::new(200).set_body_json(sample_metadata_json()))
            .up_to_n_times(1)
            .mount(&server2)
            .await;
        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_123:batchUpdate"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "replies": [{}] })))
            .expect(1)
            .mount(&server2)
            .await;
        Mock::given(method("GET"))
            .and(path("/sheets/v4/spreadsheets/sp_123"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": { "code": 403, "message": "Forbidden" }
            })))
            .expect(1)
            .mount(&server2)
            .await;

        let ctx2 = mock_ctx(&server2);
        let partial_err = update_table_range(
            &ctx2,
            json!({
                "spreadsheetId": "sp_123",
                "tableIdentifier": "ProjectTasks",
                "range": "Tasks!A1:D15"
            }),
        )
        .await
        .expect_err("partial failure reported");
        assert!(partial_err.to_string().contains("range was updated"));
    }

    #[tokio::test]
    async fn append_table_rows_sends_expected_range_and_value_input_option() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/sheets/v4/spreadsheets/sp_123"))
            .respond_with(ResponseTemplate::new(200).set_body_json(sample_metadata_json()))
            .expect(2)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path(
                "/sheets/v4/spreadsheets/sp_123/values/%27Tasks%27%21A6%3AC7:append",
            ))
            .and(query_param("valueInputOption", "USER_ENTERED"))
            .and(query_param("insertDataOption", "INSERT_ROWS"))
            .and(body_json(json!({
                "values": [
                    ["Write tests", "Todo", "alice@example.com"],
                    ["Ship", "Done", null]
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "updates": {
                    "updatedRange": "Tasks!A6:C7"
                }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let res = append_table_rows(
            &ctx,
            json!({
                "spreadsheetId": "sp_123",
                "tableIdentifier": "ProjectTasks",
                "values": [
                    ["Write tests", "Todo", "alice@example.com"],
                    ["Ship", "Done", null]
                ]
            }),
        )
        .await
        .expect("append_table_rows default USER_ENTERED succeeds");
        let parsed: Value = serde_json::from_str(&res).expect("valid JSON");
        assert_eq!(parsed["tableId"], "tbl_1");
        assert_eq!(parsed["name"], "ProjectTasks");
        assert_eq!(parsed["rowsAppended"], 2);
        assert_eq!(parsed["updatedRange"], "Tasks!A6:C7");
        assert_eq!(
            parsed["message"],
            "Successfully appended 2 row(s) to table \"ProjectTasks\"."
        );
        let keys: Vec<&String> = parsed.as_object().expect("object").keys().collect();
        assert_eq!(
            keys,
            ["tableId", "name", "rowsAppended", "updatedRange", "message"]
        );

        Mock::given(method("POST"))
            .and(path(
                "/sheets/v4/spreadsheets/sp_123/values/%27Tasks%27%21A6%3AC6:append",
            ))
            .and(query_param("valueInputOption", "RAW"))
            .and(query_param("insertDataOption", "INSERT_ROWS"))
            .and(body_json(json!({
                "values": [["=1+1", true, 42]]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let raw_res = append_table_rows(
            &ctx,
            json!({
                "spreadsheetId": "sp_123",
                "tableIdentifier": "tbl_1",
                "values": [["=1+1", true, 42]],
                "valueInputOption": "RAW"
            }),
        )
        .await
        .expect("append_table_rows RAW succeeds");
        let parsed_raw: Value = serde_json::from_str(&raw_res).expect("valid JSON");
        assert_eq!(parsed_raw["updatedRange"], "'Tasks'!A6:C6");
    }

    #[tokio::test]
    async fn append_table_rows_validation_and_error_mapping() {
        let server = MockServer::start().await;
        let ctx = mock_ctx(&server);

        let err_empty = append_table_rows(
            &ctx,
            json!({
                "spreadsheetId": "sp_123",
                "tableIdentifier": "tbl_1",
                "values": []
            }),
        )
        .await
        .expect_err("empty values rejected");
        assert!(matches!(err_empty, Error::User(_)));

        let err_cell = append_table_rows(
            &ctx,
            json!({
                "spreadsheetId": "sp_123",
                "tableIdentifier": "tbl_1",
                "values": [[{ "bad": 1 }]]
            }),
        )
        .await
        .expect_err("object cell rejected");
        assert!(matches!(err_cell, Error::User(_)));

        Mock::given(method("GET"))
            .and(path("/sheets/v4/spreadsheets/sp_123"))
            .respond_with(ResponseTemplate::new(200).set_body_json(sample_metadata_json()))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path(
                "/sheets/v4/spreadsheets/sp_123/values/%27Tasks%27%21A6%3AC6:append",
            ))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "error": { "code": 400, "message": "Invalid values" }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let err_400 = append_table_rows(
            &ctx,
            json!({
                "spreadsheetId": "sp_123",
                "tableIdentifier": "tbl_1",
                "values": [["x"]]
            }),
        )
        .await
        .expect_err("400 maps to UserError");
        assert_eq!(err_400.to_string(), "Invalid data: Invalid values");
    }

    #[tokio::test]
    async fn table_ranges_quote_sheet_names() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/sheets/v4/spreadsheets/sp_q"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "spreadsheetId": "sp_q",
                "sheets": [{
                    "properties": { "sheetId": 7, "title": "Q1's Report" },
                    "tables": [{
                        "tableId": "tbl_q",
                        "name": "Quarterly",
                        "range": {
                            "sheetId": 7,
                            "startRowIndex": 0,
                            "endRowIndex": 5,
                            "startColumnIndex": 0,
                            "endColumnIndex": 3
                        }
                    }]
                }]
            })))
            .expect(2)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_q:batchUpdate"))
            .and(body_json(json!({
                "requests": [{ "deleteTable": { "tableId": "tbl_q" } }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path(
                "/sheets/v4/spreadsheets/sp_q/values/%27Q1%27%27s%20Report%27%21A1%3AC5:clear",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let deleted = delete_table(
            &ctx,
            json!({
                "spreadsheetId": "sp_q",
                "tableIdentifier": "Quarterly",
                "deleteData": true
            }),
        )
        .await
        .expect("delete_table succeeds");
        let parsed_del: Value = serde_json::from_str(&deleted).expect("valid JSON");
        assert_eq!(parsed_del["clearedRange"], "'Q1''s Report'!A1:C5");

        Mock::given(method("POST"))
            .and(path(
                "/sheets/v4/spreadsheets/sp_q/values/%27Q1%27%27s%20Report%27%21A6%3AC6:append",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let appended = append_table_rows(
            &ctx,
            json!({
                "spreadsheetId": "sp_q",
                "tableIdentifier": "Quarterly",
                "values": [["a", "b", "c"]]
            }),
        )
        .await
        .expect("append_table_rows succeeds");
        let parsed_app: Value = serde_json::from_str(&appended).expect("valid JSON");
        assert_eq!(parsed_app["updatedRange"], "'Q1''s Report'!A6:C6");
    }

    #[tokio::test]
    async fn all_table_tools_reject_empty_and_dot_segment_spreadsheet_ids() {
        let server = MockServer::start().await;
        let ctx = mock_ctx(&server);

        for bad in ["", ".", ".."] {
            assert!(matches!(
                create_table(
                    &ctx,
                    json!({ "spreadsheetId": bad, "name": "T", "range": "A1:B2" })
                )
                .await
                .unwrap_err(),
                Error::User(_)
            ));
            assert!(matches!(
                get_table(
                    &ctx,
                    json!({ "spreadsheetId": bad, "tableIdentifier": "T" })
                )
                .await
                .unwrap_err(),
                Error::User(_)
            ));
            assert!(matches!(
                list_tables(&ctx, json!({ "spreadsheetId": bad }))
                    .await
                    .unwrap_err(),
                Error::User(_)
            ));
            assert!(matches!(
                delete_table(
                    &ctx,
                    json!({ "spreadsheetId": bad, "tableIdentifier": "T" })
                )
                .await
                .unwrap_err(),
                Error::User(_)
            ));
            assert!(matches!(
                update_table_range(
                    &ctx,
                    json!({ "spreadsheetId": bad, "tableIdentifier": "T", "range": "A1:B2" })
                )
                .await
                .unwrap_err(),
                Error::User(_)
            ));
            assert!(matches!(
                append_table_rows(
                    &ctx,
                    json!({ "spreadsheetId": bad, "tableIdentifier": "T", "values": [["x"]] })
                )
                .await
                .unwrap_err(),
                Error::User(_)
            ));
        }
    }

    #[test]
    fn a1_helpers_handle_standard_row_col_and_errors() {
        assert_eq!(row_col_to_a1(0, 0).unwrap(), "A1");
        assert_eq!(row_col_to_a1(9, 26).unwrap(), "AA10");
        assert!(row_col_to_a1(-1, 0).is_err());

        assert_eq!(
            parse_a1_to_grid_range("1:3", 5).unwrap(),
            json!({ "sheetId": 5, "startRowIndex": 0, "endRowIndex": 3 })
        );
        assert_eq!(
            parse_a1_to_grid_range("B:D", 5).unwrap(),
            json!({ "sheetId": 5, "startColumnIndex": 1, "endColumnIndex": 4 })
        );
        assert_eq!(
            parse_a1_to_grid_range("A1", 5).unwrap(),
            json!({
                "sheetId": 5,
                "startRowIndex": 0,
                "endRowIndex": 1,
                "startColumnIndex": 0,
                "endColumnIndex": 1
            })
        );
        assert!(parse_a1_to_grid_range("A0:B2", 5).is_err());
        assert!(parse_a1_to_grid_range("bad-range", 5).is_err());
    }

    #[tokio::test]
    async fn create_and_update_table_handle_escaped_quotes_and_bang_in_sheet_name() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/sheets/v4/spreadsheets/sp_special"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "spreadsheetId": "sp_special",
                "sheets": [
                    {
                        "properties": { "sheetId": 11, "title": "Q1's Data" },
                        "tables": [{
                            "tableId": "tbl_q",
                            "name": "Q1Table",
                            "range": {
                                "sheetId": 11,
                                "startRowIndex": 0,
                                "endRowIndex": 2,
                                "startColumnIndex": 0,
                                "endColumnIndex": 2
                            }
                        }]
                    },
                    {
                        "properties": { "sheetId": 22, "title": "Sales!2026" }
                    }
                ]
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_special:batchUpdate"))
            .and(body_json(json!({
                "requests": [{
                    "addTable": {
                        "table": {
                            "name": "Q1Table",
                            "range": {
                                "sheetId": 11,
                                "startRowIndex": 0,
                                "endRowIndex": 2,
                                "startColumnIndex": 0,
                                "endColumnIndex": 2
                            }
                        }
                    }
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "replies": [{ "addTable": { "table": { "tableId": "tbl_q", "name": "Q1Table" } } }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        create_table(
            &ctx,
            json!({
                "spreadsheetId": "sp_special",
                "name": "Q1Table",
                "range": "'Q1''s Data'!A1:B2"
            }),
        )
        .await
        .expect("create_table unescapes ''");

        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_special:batchUpdate"))
            .and(body_json(json!({
                "requests": [{
                    "updateTable": {
                        "table": {
                            "tableId": "tbl_q",
                            "range": {
                                "sheetId": 11,
                                "startRowIndex": 0,
                                "endRowIndex": 5,
                                "startColumnIndex": 0,
                                "endColumnIndex": 3
                            }
                        },
                        "fields": "range"
                    }
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "replies": [{}] })))
            .expect(1)
            .mount(&server)
            .await;

        update_table_range(
            &ctx,
            json!({
                "spreadsheetId": "sp_special",
                "tableIdentifier": "Q1Table",
                "range": "'Sales!2026'!A1:C5"
            }),
        )
        .await
        .expect("update_table_range splits on last !");
    }
}
