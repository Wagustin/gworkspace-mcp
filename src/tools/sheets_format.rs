//! Tools ported in this module: formatCells, readCellFormat, copyFormatting, setCellBorders, setDropdownValidation, protectRange, addConditionalFormatting, getConditionalFormatting, deleteConditionalFormatting, insertChart, deleteChart.
//!
//! Differences from original-dist:
//! - `hexToRgb`: rejects strings containing non-hex characters (e.g. `#12ZZZZ`) instead of
//!   allowing JavaScript `parseInt` prefix parsing.
//! - `parseA1ToGridRange`: requires 1-based row numbers (`>= 1`) so row `0` cannot underflow
//!   to `-1`.
//! - `formatCells` / `setCellBorders`: rejects an empty string `""` passed as a color with an
//!   invalid-color `Error::User` rather than silently ignoring it.
//! - `formatCells`: the `repeatCell.fields` mask lists only the subfields present in the request,
//!   so options that were not supplied keep their current value.
//! - `deleteConditionalFormatting`: repeated `ruleIndices` entries are collapsed into a single
//!   deletion request.
//! - `insertChart`: `pieChart.domain` / `pieChart.series` hold a `ChartData` value directly, bar
//!   chart series target `BOTTOM_AXIS`, when `sheetName` is omitted a sheet prefix in `dataRange`
//!   resolves the target `sheetId`, and every derived column index is computed with checked
//!   arithmetic bounded to columns A to ZZZ.
//! - Sheet-qualified A1 ranges (`parse_range`) split on the last `!` and unescape doubled single
//!   quotes (`''`), supporting sheet names containing `!` or apostrophes.

use reqwest::Method;
use serde::Deserialize;
use serde_json::{json, Map, Number, Value};

use crate::auth::Ctx;
use crate::error::{Error, Result};
use crate::google::{Api, GoogleClient};
use crate::tools::sheets::parse_sheet_range as parse_range;
use crate::util;

fn default_true() -> bool {
    true
}

fn default_anchor_column() -> i64 {
    6
}

fn default_width_pixels() -> i64 {
    600
}

fn default_height_pixels() -> i64 {
    400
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

fn to_pretty_json<T: serde::Serialize>(value: &T) -> Result<String> {
    serde_json::to_string_pretty(value)
        .map_err(|err| Error::User(format!("Failed to serialize response: {err}")))
}

fn map_write_error(err: Error, spreadsheet_id: &str, action: &str, map_status: bool) -> Error {
    if map_status {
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
                if let Some(id) = props.and_then(|p| p.get("sheetId")).and_then(Value::as_i64) {
                    return Ok(id);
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

async fn batch_update(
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

/// Google Sheets grids hold at most 18,278 columns, i.e. A through ZZZ.
const MAX_SHEET_COLUMN_INDEX: i64 = 18_277;

fn col_letters_to_index(col: &str) -> Result<i64> {
    if col.is_empty() || !col.bytes().all(|b| b.is_ascii_alphabetic()) {
        return Err(Error::User(format!("Invalid column reference: \"{col}\".")));
    }
    let mut index: i64 = 0;
    for b in col.bytes() {
        let digit = i64::from(b.to_ascii_uppercase() - b'A' + 1);
        index = index
            .checked_mul(26)
            .and_then(|v| v.checked_add(digit))
            .ok_or_else(|| Error::User(format!("Column reference out of range: \"{col}\".")))?;
    }
    let zero_based = index - 1;
    if zero_based > MAX_SHEET_COLUMN_INDEX {
        return Err(Error::User(format!(
            "Column reference out of range: \"{col}\". Google Sheets supports columns A to ZZZ."
        )));
    }
    Ok(zero_based)
}

fn checked_index(base: i64, offset: i64, what: &str) -> Result<i64> {
    base.checked_add(offset)
        .ok_or_else(|| Error::User(format!("{what} index is out of range.")))
}

/// Adds `offset` to a 0-based inclusive column index, rejecting anything past ZZZ.
fn checked_column(base: i64, offset: i64, what: &str) -> Result<i64> {
    base.checked_add(offset)
        .filter(|&col| (0..=MAX_SHEET_COLUMN_INDEX).contains(&col))
        .ok_or_else(|| {
            Error::User(format!(
                "{what} resolves to a column outside the supported range (A to ZZZ)."
            ))
        })
}

/// Same as [`checked_column`] for the exclusive end of a column range, which may be one past ZZZ.
fn checked_column_end(base: i64, offset: i64, what: &str) -> Result<i64> {
    base.checked_add(offset)
        .filter(|&col| (0..=MAX_SHEET_COLUMN_INDEX + 1).contains(&col))
        .ok_or_else(|| {
            Error::User(format!(
                "{what} resolves to a column outside the supported range (A to ZZZ)."
            ))
        })
}

fn col_index_to_letters(index: i64) -> String {
    if index < 0 {
        return String::new();
    }
    let mut rev = Vec::new();
    let mut i = index;
    loop {
        let rem = (i % 26) as u8;
        rev.push((b'A' + rem) as char);
        i = (i / 26) - 1;
        if i < 0 {
            break;
        }
    }
    rev.into_iter().rev().collect()
}

fn row_col_to_a1(row: i64, col: i64) -> Result<String> {
    if row < 0 || col < 0 {
        return Err(Error::User(format!(
            "Row and column indices must be non-negative. Got row: {row}, col: {col}"
        )));
    }
    Ok(format!("{}{}", col_index_to_letters(col), row + 1))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GridRange {
    sheet_id: i64,
    start_row_index: Option<i64>,
    end_row_index: Option<i64>,
    start_column_index: Option<i64>,
    end_column_index: Option<i64>,
}

impl GridRange {
    fn to_json(self) -> Value {
        let mut map = Map::new();
        map.insert("sheetId".to_string(), json!(self.sheet_id));
        if let Some(v) = self.start_row_index {
            map.insert("startRowIndex".to_string(), json!(v));
        }
        if let Some(v) = self.end_row_index {
            map.insert("endRowIndex".to_string(), json!(v));
        }
        if let Some(v) = self.start_column_index {
            map.insert("startColumnIndex".to_string(), json!(v));
        }
        if let Some(v) = self.end_column_index {
            map.insert("endColumnIndex".to_string(), json!(v));
        }
        Value::Object(map)
    }
}

fn parse_cell_ref(token: &str) -> Result<Option<(i64, i64)>> {
    if !token.is_ascii() {
        return Ok(None);
    }
    let col_str: String = token
        .chars()
        .take_while(char::is_ascii_alphabetic)
        .collect();
    let row_str: String = token
        .chars()
        .skip_while(char::is_ascii_alphabetic)
        .collect();
    if col_str.is_empty() || row_str.is_empty() || !row_str.chars().all(|c| c.is_ascii_digit()) {
        return Ok(None);
    }
    let col = col_letters_to_index(&col_str)?;
    let row_1: i64 = row_str
        .parse()
        .map_err(|_| Error::User(format!("Invalid row number in range: \"{token}\".")))?;
    if row_1 < 1 {
        return Err(Error::User(format!(
            "Row numbers in A1 notation must be >= 1: \"{token}\"."
        )));
    }
    Ok(Some((col, row_1 - 1)))
}

fn parse_row_number(token: &str, full_range: &str) -> Result<i64> {
    let val: i64 = token
        .parse()
        .map_err(|_| Error::User(format!("Invalid row number in range: \"{full_range}\".")))?;
    if val < 1 {
        return Err(Error::User(format!(
            "Row numbers in A1 notation must be >= 1: \"{full_range}\"."
        )));
    }
    Ok(val)
}

fn parse_a1_to_grid_range(a1_range: &str, sheet_id: i64) -> Result<GridRange> {
    let invalid = || {
        Error::User(format!(
            "Invalid range format: \"{a1_range}\". Expected \"A1:B2\", \"1:1\" (whole row), or \"A:A\" (whole column)."
        ))
    };

    if a1_range.is_empty() {
        return Err(invalid());
    }

    let (left, right_opt) = match a1_range.split_once(':') {
        Some((l, r)) => {
            if l.is_empty() || r.is_empty() || r.contains(':') {
                return Err(invalid());
            }
            (l, Some(r))
        }
        None => (a1_range, None),
    };

    // Whole-row pattern: "1:3" or "1"
    let left_digits = left.bytes().all(|b| b.is_ascii_digit());
    let right_digits = right_opt.is_none_or(|r| r.bytes().all(|b| b.is_ascii_digit()));
    if left_digits && right_digits {
        let start_1 = parse_row_number(left, a1_range)?;
        let start_row = start_1 - 1;
        let end_row = match right_opt {
            Some(r) => parse_row_number(r, a1_range)?,
            None => start_row + 1,
        };
        return Ok(GridRange {
            sheet_id,
            start_row_index: Some(start_row),
            end_row_index: Some(end_row),
            start_column_index: None,
            end_column_index: None,
        });
    }

    // Whole-column pattern: "A:C" or "A"
    let left_alpha = left.bytes().all(|b| b.is_ascii_alphabetic());
    let right_alpha = right_opt.is_none_or(|r| r.bytes().all(|b| b.is_ascii_alphabetic()));
    if left_alpha && right_alpha {
        let start_col = col_letters_to_index(left)?;
        let end_col = match right_opt {
            Some(r) => col_letters_to_index(r)? + 1,
            None => start_col + 1,
        };
        return Ok(GridRange {
            sheet_id,
            start_row_index: None,
            end_row_index: None,
            start_column_index: Some(start_col),
            end_column_index: Some(end_col),
        });
    }

    // Standard A1 pattern: "A1" or "A1:B2"
    let Some((start_col, start_row)) = parse_cell_ref(left)? else {
        return Err(invalid());
    };
    let (end_col, end_row) = match right_opt {
        Some(r) => {
            let Some((ec, er)) = parse_cell_ref(r)? else {
                return Err(invalid());
            };
            (ec + 1, er + 1)
        }
        None => (start_col + 1, start_row + 1),
    };

    Ok(GridRange {
        sheet_id,
        start_row_index: Some(start_row),
        end_row_index: Some(end_row),
        start_column_index: Some(start_col),
        end_column_index: Some(end_col),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Rgb {
    red: u8,
    green: u8,
    blue: u8,
}

fn channel_json(byte: u8) -> Value {
    if byte == 0 {
        json!(0)
    } else if byte == 255 {
        json!(1)
    } else {
        json!(f64::from(byte) / 255.0)
    }
}

impl Rgb {
    fn to_json(self, include_alpha: bool) -> Value {
        let mut map = Map::new();
        map.insert("red".to_string(), channel_json(self.red));
        map.insert("green".to_string(), channel_json(self.green));
        map.insert("blue".to_string(), channel_json(self.blue));
        if include_alpha {
            map.insert("alpha".to_string(), json!(1));
        }
        Value::Object(map)
    }
}

fn hex_to_rgb(hex: &str) -> Option<Rgb> {
    let clean = hex.strip_prefix('#').unwrap_or(hex);
    if !clean.is_ascii() || !clean.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut digits = [0u8; 6];
    match clean.len() {
        3 => {
            for (i, b) in clean.bytes().enumerate() {
                digits[i * 2] = b;
                digits[i * 2 + 1] = b;
            }
        }
        6 => {
            digits.copy_from_slice(clean.as_bytes());
        }
        _ => return None,
    }
    let hex_str = std::str::from_utf8(&digits).ok()?;
    let val = u32::from_str_radix(hex_str, 16).ok()?;
    Some(Rgb {
        red: ((val >> 16) & 0xff) as u8,
        green: ((val >> 8) & 0xff) as u8,
        blue: (val & 0xff) as u8,
    })
}

fn rgba_to_hex(color: &Value) -> String {
    let to_byte = |key: &str| -> u8 {
        let ch = color.get(key).and_then(Value::as_f64).unwrap_or(0.0);
        (ch * 255.0).round().clamp(0.0, 255.0) as u8
    };
    let r = to_byte("red");
    let g = to_byte("green");
    let b = to_byte("blue");
    format!("#{r:02X}{g:02X}{b:02X}")
}

fn validate_font_size(font_size: Option<&Number>) -> Result<Option<Number>> {
    match font_size {
        Some(n) => {
            let v = n
                .as_f64()
                .ok_or_else(|| Error::User("fontSize must be at least 1.".to_string()))?;
            if !v.is_finite() || v < 1.0 {
                return Err(Error::User("fontSize must be at least 1.".to_string()));
            }
            Ok(Some(n.clone()))
        }
        None => Ok(None),
    }
}

fn parse_color_arg(color: Option<&str>, label: &str) -> Result<Option<Rgb>> {
    match color {
        Some(hex) => hex_to_rgb(hex)
            .map(Some)
            .ok_or_else(|| Error::User(format!("Invalid {label}: \"{hex}\"."))),
        None => Ok(None),
    }
}

// --- 1. formatCells ---

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum HorizontalAlignment {
    Left,
    Center,
    Right,
}

impl HorizontalAlignment {
    fn as_str(self) -> &'static str {
        match self {
            Self::Left => "LEFT",
            Self::Center => "CENTER",
            Self::Right => "RIGHT",
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum VerticalAlignment {
    Top,
    Middle,
    Bottom,
}

impl VerticalAlignment {
    fn as_str(self) -> &'static str {
        match self {
            Self::Top => "TOP",
            Self::Middle => "MIDDLE",
            Self::Bottom => "BOTTOM",
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum WrapStrategy {
    OverflowCell,
    Clip,
    Wrap,
}

impl WrapStrategy {
    fn as_str(self) -> &'static str {
        match self {
            Self::OverflowCell => "OVERFLOW_CELL",
            Self::Clip => "CLIP",
            Self::Wrap => "WRAP",
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum NumberFormatType {
    Text,
    Number,
    Percent,
    Currency,
    Date,
    Time,
    DateTime,
    Scientific,
}

impl NumberFormatType {
    fn as_str(self) -> &'static str {
        match self {
            Self::Text => "TEXT",
            Self::Number => "NUMBER",
            Self::Percent => "PERCENT",
            Self::Currency => "CURRENCY",
            Self::Date => "DATE",
            Self::Time => "TIME",
            Self::DateTime => "DATE_TIME",
            Self::Scientific => "SCIENTIFIC",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NumberFormatArg {
    #[serde(rename = "type")]
    format_type: NumberFormatType,
    pattern: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct FormatCellsArgs {
    spreadsheet_id: String,
    range: String,
    bold: Option<bool>,
    italic: Option<bool>,
    font_size: Option<Number>,
    foreground_color: Option<String>,
    background_color: Option<String>,
    horizontal_alignment: Option<HorizontalAlignment>,
    vertical_alignment: Option<VerticalAlignment>,
    wrap_strategy: Option<WrapStrategy>,
    number_format: Option<NumberFormatArg>,
}

pub async fn format_cells(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: FormatCellsArgs = parse_args(args)?;
    util::validate_resource_id("spreadsheetId", &parsed.spreadsheet_id)?;

    let has_any = parsed.bold.is_some()
        || parsed.italic.is_some()
        || parsed.font_size.is_some()
        || parsed.foreground_color.is_some()
        || parsed.background_color.is_some()
        || parsed.horizontal_alignment.is_some()
        || parsed.vertical_alignment.is_some()
        || parsed.wrap_strategy.is_some()
        || parsed.number_format.is_some();
    if !has_any {
        return Err(Error::User(
            "At least one formatting option must be provided.".to_string(),
        ));
    }

    let font_size = validate_font_size(parsed.font_size.as_ref())?;
    let bg_rgb = parse_color_arg(parsed.background_color.as_deref(), "background color")?;
    let fg_rgb = parse_color_arg(parsed.foreground_color.as_deref(), "foreground color")?;

    let client = ctx.client().await?;
    eprintln!(
        "Formatting cells in range \"{}\" of spreadsheet {}",
        parsed.range, parsed.spreadsheet_id
    );

    let (sheet_name, a1_range) = parse_range(&parsed.range);
    let sheet_id = resolve_sheet_id(client, &parsed.spreadsheet_id, sheet_name.as_deref()).await?;
    let grid_range = parse_a1_to_grid_range(a1_range, sheet_id)?;

    let mut user_entered_format = Map::new();
    // Only the subfields that were actually supplied are listed in the `fields` mask, so the
    // request leaves every other aspect of the existing format untouched.
    let mut field_paths: Vec<&'static str> = Vec::new();
    if let Some(rgb) = bg_rgb {
        user_entered_format.insert("backgroundColor".to_string(), rgb.to_json(true));
        field_paths.push("userEnteredFormat.backgroundColor");
    }

    let has_text_format =
        fg_rgb.is_some() || font_size.is_some() || parsed.bold.is_some() || parsed.italic.is_some();
    if has_text_format {
        let mut text_format = Map::new();
        if let Some(rgb) = fg_rgb {
            text_format.insert("foregroundColor".to_string(), rgb.to_json(true));
            field_paths.push("userEnteredFormat.textFormat.foregroundColor");
        }
        if let Some(size) = font_size {
            text_format.insert("fontSize".to_string(), Value::Number(size));
            field_paths.push("userEnteredFormat.textFormat.fontSize");
        }
        if let Some(bold) = parsed.bold {
            text_format.insert("bold".to_string(), json!(bold));
            field_paths.push("userEnteredFormat.textFormat.bold");
        }
        if let Some(italic) = parsed.italic {
            text_format.insert("italic".to_string(), json!(italic));
            field_paths.push("userEnteredFormat.textFormat.italic");
        }
        user_entered_format.insert("textFormat".to_string(), Value::Object(text_format));
    }

    if let Some(h_align) = parsed.horizontal_alignment {
        user_entered_format.insert("horizontalAlignment".to_string(), json!(h_align.as_str()));
        field_paths.push("userEnteredFormat.horizontalAlignment");
    }
    if let Some(v_align) = parsed.vertical_alignment {
        user_entered_format.insert("verticalAlignment".to_string(), json!(v_align.as_str()));
        field_paths.push("userEnteredFormat.verticalAlignment");
    }
    if let Some(wrap) = parsed.wrap_strategy {
        user_entered_format.insert("wrapStrategy".to_string(), json!(wrap.as_str()));
        field_paths.push("userEnteredFormat.wrapStrategy");
    }
    if let Some(ref nf) = parsed.number_format {
        user_entered_format.insert(
            "numberFormat".to_string(),
            json!({
                "type": nf.format_type.as_str(),
                "pattern": nf.pattern.as_deref().unwrap_or(""),
            }),
        );
        field_paths.push("userEnteredFormat.numberFormat");
    }

    let fields = field_paths.join(",");

    let request = json!({
        "repeatCell": {
            "range": grid_range.to_json(),
            "cell": {
                "userEnteredFormat": Value::Object(user_entered_format),
            },
            "fields": fields,
        }
    });

    batch_update(client, &parsed.spreadsheet_id, vec![request])
        .await
        .map_err(|err| map_write_error(err, &parsed.spreadsheet_id, "format cells", true))?;

    Ok(format!(
        "Successfully applied formatting to range \"{}\".",
        parsed.range
    ))
}

// --- 2. readCellFormat ---

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ReadCellFormatArgs {
    spreadsheet_id: String,
    range: String,
}

fn extract_color_hex(obj: &Value, style_field: &str, legacy_field: &str) -> Option<String> {
    if let Some(rgb) = obj
        .get(style_field)
        .and_then(|s| s.get("rgbColor"))
        .filter(|v| v.is_object())
    {
        return Some(rgba_to_hex(rgb));
    }
    obj.get(legacy_field)
        .filter(|v| v.is_object())
        .map(rgba_to_hex)
}

fn simplify_format(fmt: &Value) -> Option<Value> {
    if !fmt.is_object() {
        return None;
    }

    let mut result = Map::new();

    if let Some(tf_val) = fmt.get("textFormat").filter(|v| v.is_object()) {
        let mut tf = Map::new();
        for flag in ["bold", "italic", "strikethrough", "underline"] {
            if tf_val.get(flag).and_then(Value::as_bool) == Some(true) {
                tf.insert(flag.to_string(), json!(true));
            }
        }
        if let Some(size) = tf_val.get("fontSize").filter(|v| !v.is_null()) {
            tf.insert("fontSize".to_string(), size.clone());
        }
        if let Some(family) = tf_val
            .get("fontFamily")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            tf.insert("fontFamily".to_string(), json!(family));
        }
        if let Some(fg) = extract_color_hex(tf_val, "foregroundColorStyle", "foregroundColor") {
            tf.insert("foregroundColor".to_string(), json!(fg));
        }
        if !tf.is_empty() {
            result.insert("textFormat".to_string(), Value::Object(tf));
        }
    }

    if let Some(bg) = extract_color_hex(fmt, "backgroundColorStyle", "backgroundColor") {
        result.insert("backgroundColor".to_string(), json!(bg));
    }

    for align in ["horizontalAlignment", "verticalAlignment"] {
        if let Some(val) = fmt
            .get(align)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            result.insert(align.to_string(), json!(val));
        }
    }

    if let Some(nf_val) = fmt.get("numberFormat").filter(|v| v.is_object()) {
        let mut nf = Map::new();
        if let Some(t) = nf_val.get("type").filter(|v| !v.is_null()) {
            nf.insert("type".to_string(), t.clone());
        }
        if let Some(p) = nf_val.get("pattern").filter(|v| !v.is_null()) {
            nf.insert("pattern".to_string(), p.clone());
        }
        result.insert("numberFormat".to_string(), Value::Object(nf));
    }

    if let Some(borders_val) = fmt.get("borders").filter(|v| v.is_object()) {
        let mut borders = Map::new();
        for side in ["top", "bottom", "left", "right"] {
            if let Some(b_val) = borders_val.get(side).filter(|v| v.is_object()) {
                let mut b_out = Map::new();
                if let Some(style) = b_val.get("style").filter(|v| !v.is_null()) {
                    b_out.insert("style".to_string(), style.clone());
                }
                if let Some(color) = extract_color_hex(b_val, "colorStyle", "color") {
                    b_out.insert("color".to_string(), json!(color));
                }
                borders.insert(side.to_string(), Value::Object(b_out));
            }
        }
        if !borders.is_empty() {
            result.insert("borders".to_string(), Value::Object(borders));
        }
    }

    if let Some(wrap) = fmt
        .get("wrapStrategy")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        result.insert("wrapStrategy".to_string(), json!(wrap));
    }

    if result.is_empty() {
        None
    } else {
        Some(Value::Object(result))
    }
}

pub async fn read_cell_format(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: ReadCellFormatArgs = parse_args(args)?;
    util::validate_resource_id("spreadsheetId", &parsed.spreadsheet_id)?;

    let client = ctx.client().await?;
    eprintln!(
        "Reading cell format for range \"{}\" in spreadsheet {}",
        parsed.range, parsed.spreadsheet_id
    );

    let path = format!("spreadsheets/{}", util::seg(&parsed.spreadsheet_id));
    let query = [
        ("ranges", parsed.range.clone()),
        ("includeGridData", "true".to_string()),
        (
            "fields",
            "sheets.data.rowData.values.userEnteredFormat,sheets.data.startRow,sheets.data.startColumn"
                .to_string(),
        ),
    ];

    let data = client
        .get_json(Api::Sheets, &path, &query)
        .await
        .map_err(|err| map_write_error(err, &parsed.spreadsheet_id, "read cell format", false))?;

    let sheet_data = data
        .get("sheets")
        .and_then(Value::as_array)
        .and_then(|s| s.first())
        .and_then(|s| s.get("data"))
        .and_then(Value::as_array)
        .and_then(|d| d.first());

    let Some(row_data) = sheet_data
        .and_then(|sd| sd.get("rowData"))
        .and_then(Value::as_array)
    else {
        return to_pretty_json(&json!({
            "range": parsed.range,
            "cells": [],
        }));
    };

    let start_row = sheet_data
        .and_then(|sd| sd.get("startRow"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let start_col = sheet_data
        .and_then(|sd| sd.get("startColumn"))
        .and_then(Value::as_i64)
        .unwrap_or(0);

    let mut cells = Vec::new();
    for (row_idx, row) in row_data.iter().enumerate() {
        let Some(values) = row.get("values").and_then(Value::as_array) else {
            continue;
        };
        for (col_idx, cell_data) in values.iter().enumerate() {
            if let Some(fmt) = cell_data.get("userEnteredFormat").and_then(simplify_format) {
                let cell_ref =
                    row_col_to_a1(start_row + row_idx as i64, start_col + col_idx as i64)?;
                cells.push(json!({
                    "cell": cell_ref,
                    "format": fmt,
                }));
            }
        }
    }

    to_pretty_json(&json!({
        "range": parsed.range,
        "cells": cells,
    }))
}

// --- 3. copyFormatting ---

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct CopyFormattingArgs {
    spreadsheet_id: String,
    source_sheet_name: String,
    source_range: String,
    destination_sheet_name: String,
    destination_range: String,
}

pub async fn copy_formatting(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: CopyFormattingArgs = parse_args(args)?;
    util::validate_resource_id("spreadsheetId", &parsed.spreadsheet_id)?;
    if parsed.source_sheet_name.is_empty() {
        return Err(Error::User(
            "sourceSheetName must be at least 1 character.".to_string(),
        ));
    }
    if parsed.destination_sheet_name.is_empty() {
        return Err(Error::User(
            "destinationSheetName must be at least 1 character.".to_string(),
        ));
    }

    let client = ctx.client().await?;
    eprintln!(
        "Copying formatting from {}!{} to {}!{} in spreadsheet {}",
        parsed.source_sheet_name,
        parsed.source_range,
        parsed.destination_sheet_name,
        parsed.destination_range,
        parsed.spreadsheet_id
    );

    let source_sheet_id = resolve_sheet_id(
        client,
        &parsed.spreadsheet_id,
        Some(&parsed.source_sheet_name),
    )
    .await?;
    let dest_sheet_id = resolve_sheet_id(
        client,
        &parsed.spreadsheet_id,
        Some(&parsed.destination_sheet_name),
    )
    .await?;

    let source_grid = parse_a1_to_grid_range(&parsed.source_range, source_sheet_id)?;
    let dest_grid = parse_a1_to_grid_range(&parsed.destination_range, dest_sheet_id)?;

    let request = json!({
        "copyPaste": {
            "source": source_grid.to_json(),
            "destination": dest_grid.to_json(),
            "pasteType": "PASTE_FORMAT",
        }
    });

    batch_update(client, &parsed.spreadsheet_id, vec![request])
        .await
        .map_err(|err| map_write_error(err, &parsed.spreadsheet_id, "copy formatting", false))?;

    Ok(format!(
        "Successfully copied formatting from {}!{} to {}!{}.",
        parsed.source_sheet_name,
        parsed.source_range,
        parsed.destination_sheet_name,
        parsed.destination_range
    ))
}

// --- 4. setCellBorders ---

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum BorderStyle {
    Solid,
    SolidMedium,
    SolidThick,
    Dotted,
    Dashed,
    Double,
    None,
}

impl BorderStyle {
    fn as_str(self) -> &'static str {
        match self {
            Self::Solid => "SOLID",
            Self::SolidMedium => "SOLID_MEDIUM",
            Self::SolidThick => "SOLID_THICK",
            Self::Dotted => "DOTTED",
            Self::Dashed => "DASHED",
            Self::Double => "DOUBLE",
            Self::None => "NONE",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BorderArg {
    style: BorderStyle,
    color: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct SetCellBordersArgs {
    spreadsheet_id: String,
    range: String,
    top: Option<BorderArg>,
    bottom: Option<BorderArg>,
    left: Option<BorderArg>,
    right: Option<BorderArg>,
    inner_horizontal: Option<BorderArg>,
    inner_vertical: Option<BorderArg>,
}

fn build_border_json(border: &BorderArg) -> Result<Value> {
    let mut map = Map::new();
    map.insert("style".to_string(), json!(border.style.as_str()));
    if let Some(rgb) = parse_color_arg(border.color.as_deref(), "border color")? {
        map.insert(
            "colorStyle".to_string(),
            json!({ "rgbColor": rgb.to_json(false) }),
        );
    }
    Ok(Value::Object(map))
}

pub async fn set_cell_borders(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: SetCellBordersArgs = parse_args(args)?;
    util::validate_resource_id("spreadsheetId", &parsed.spreadsheet_id)?;

    let sides: [(&str, Option<&BorderArg>); 6] = [
        ("top", parsed.top.as_ref()),
        ("bottom", parsed.bottom.as_ref()),
        ("left", parsed.left.as_ref()),
        ("right", parsed.right.as_ref()),
        ("innerHorizontal", parsed.inner_horizontal.as_ref()),
        ("innerVertical", parsed.inner_vertical.as_ref()),
    ];
    if sides.iter().all(|(_, b)| b.is_none()) {
        return Err(Error::User(
            "At least one border side must be specified.".to_string(),
        ));
    }

    let mut built_sides = Vec::new();
    for (name, border_opt) in sides {
        if let Some(b) = border_opt {
            built_sides.push((name, build_border_json(b)?));
        }
    }

    let client = ctx.client().await?;
    eprintln!(
        "Setting borders on range \"{}\" in spreadsheet {}",
        parsed.range, parsed.spreadsheet_id
    );

    let (sheet_name, a1_range) = parse_range(&parsed.range);
    let sheet_id = resolve_sheet_id(client, &parsed.spreadsheet_id, sheet_name.as_deref()).await?;
    let grid_range = parse_a1_to_grid_range(a1_range, sheet_id)?;

    let mut update_borders = Map::new();
    update_borders.insert("range".to_string(), grid_range.to_json());
    for (name, val) in built_sides {
        update_borders.insert(name.to_string(), val);
    }

    let request = json!({ "updateBorders": Value::Object(update_borders) });
    batch_update(client, &parsed.spreadsheet_id, vec![request])
        .await
        .map_err(|err| map_write_error(err, &parsed.spreadsheet_id, "set borders", false))?;

    Ok(format!(
        "Successfully set borders on range \"{}\".",
        parsed.range
    ))
}

// --- 5. setDropdownValidation ---

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct SetDropdownValidationArgs {
    spreadsheet_id: String,
    range: String,
    values: Option<Vec<String>>,
    #[serde(default = "default_true")]
    strict: bool,
    input_message: Option<String>,
}

pub async fn set_dropdown_validation(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: SetDropdownValidationArgs = parse_args(args)?;
    util::validate_resource_id("spreadsheetId", &parsed.spreadsheet_id)?;

    let values = parsed.values.as_deref().unwrap_or(&[]);
    let is_clearing = values.is_empty();

    let client = ctx.client().await?;
    if is_clearing {
        eprintln!(
            "Clearing dropdown validation on \"{}\" in spreadsheet {}",
            parsed.range, parsed.spreadsheet_id
        );
    } else {
        eprintln!(
            "Setting dropdown validation on \"{}\" with {} options in spreadsheet {}",
            parsed.range,
            values.len(),
            parsed.spreadsheet_id
        );
    }

    let (sheet_name, a1_range) = parse_range(&parsed.range);
    let sheet_id = resolve_sheet_id(client, &parsed.spreadsheet_id, sheet_name.as_deref()).await?;
    let grid_range = parse_a1_to_grid_range(a1_range, sheet_id)?;

    let mut set_data_validation = Map::new();
    set_data_validation.insert("range".to_string(), grid_range.to_json());
    if !is_clearing {
        let condition_values: Vec<Value> = values
            .iter()
            .map(|v| json!({ "userEnteredValue": v }))
            .collect();
        let input_message_val = parsed
            .input_message
            .as_deref()
            .filter(|s| !s.is_empty())
            .map_or(Value::Null, |s| json!(s));
        set_data_validation.insert(
            "rule".to_string(),
            json!({
                "condition": {
                    "type": "ONE_OF_LIST",
                    "values": condition_values,
                },
                "showCustomUi": true,
                "strict": parsed.strict,
                "inputMessage": input_message_val,
            }),
        );
    }

    let request = json!({ "setDataValidation": Value::Object(set_data_validation) });
    batch_update(client, &parsed.spreadsheet_id, vec![request])
        .await
        .map_err(|err| {
            map_write_error(err, &parsed.spreadsheet_id, "set dropdown validation", true)
        })?;

    if is_clearing {
        Ok(format!(
            "Successfully removed dropdown validation from range \"{}\".",
            parsed.range
        ))
    } else {
        Ok(format!(
            "Successfully added dropdown validation to range \"{}\" with {} options: {}.",
            parsed.range,
            values.len(),
            values.join(", ")
        ))
    }
}

// --- 6. protectRange ---

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ProtectRangeArgs {
    spreadsheet_id: String,
    sheet_name: Option<String>,
    range: Option<String>,
    description: Option<String>,
    warning_only: Option<bool>,
}

pub async fn protect_range(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: ProtectRangeArgs = parse_args(args)?;
    util::validate_resource_id("spreadsheetId", &parsed.spreadsheet_id)?;

    let client = ctx.client().await?;
    eprintln!("Protecting range in spreadsheet {}", parsed.spreadsheet_id);

    let sheet_id = resolve_sheet_id(
        client,
        &parsed.spreadsheet_id,
        parsed.sheet_name.as_deref().filter(|s| !s.is_empty()),
    )
    .await?;

    let range_opt = parsed.range.as_deref().filter(|s| !s.is_empty());
    let range_val = match range_opt {
        Some(r) => parse_a1_to_grid_range(r, sheet_id)?.to_json(),
        None => json!({ "sheetId": sheet_id }),
    };

    let warning_only = parsed.warning_only.unwrap_or(false);
    let request = json!({
        "addProtectedRange": {
            "protectedRange": {
                "description": parsed.description.as_deref().unwrap_or(""),
                "warningOnly": warning_only,
                "range": range_val,
            }
        }
    });

    let response = batch_update(client, &parsed.spreadsheet_id, vec![request])
        .await
        .map_err(|err| map_write_error(err, &parsed.spreadsheet_id, "protect range", false))?;

    let id_str = response
        .pointer("/replies/0/addProtectedRange/protectedRange/protectedRangeId")
        .and_then(|v| {
            v.as_i64()
                .map(|n| n.to_string())
                .or_else(|| v.as_str().map(str::to_string))
        })
        .unwrap_or_else(|| "undefined".to_string());

    let target = match range_opt {
        Some(r) => format!("range \"{r}\""),
        None => "entire sheet".to_string(),
    };
    let mode = if warning_only {
        "warning-only"
    } else {
        "fully locked"
    };

    Ok(format!(
        "Successfully protected {target} (Protection ID: {id_str}, mode: {mode})."
    ))
}

// --- 7. addConditionalFormatting ---

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum ConditionType {
    NumberGreater,
    NumberGreaterThanEq,
    NumberLess,
    NumberLessThanEq,
    NumberEq,
    NumberNotEq,
    CustomFormula,
    NumberBetween,
    NumberNotBetween,
    Blank,
    NotBlank,
}

impl ConditionType {
    fn as_str(self) -> &'static str {
        match self {
            Self::NumberGreater => "NUMBER_GREATER",
            Self::NumberGreaterThanEq => "NUMBER_GREATER_THAN_EQ",
            Self::NumberLess => "NUMBER_LESS",
            Self::NumberLessThanEq => "NUMBER_LESS_THAN_EQ",
            Self::NumberEq => "NUMBER_EQ",
            Self::NumberNotEq => "NUMBER_NOT_EQ",
            Self::CustomFormula => "CUSTOM_FORMULA",
            Self::NumberBetween => "NUMBER_BETWEEN",
            Self::NumberNotBetween => "NUMBER_NOT_BETWEEN",
            Self::Blank => "BLANK",
            Self::NotBlank => "NOT_BLANK",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct AddConditionalFormattingArgs {
    spreadsheet_id: String,
    sheet_name: Option<String>,
    ranges: Vec<String>,
    condition_type: ConditionType,
    condition_values: Option<Vec<String>>,
    background_color: Option<String>,
    bold: Option<bool>,
    italic: Option<bool>,
    strikethrough: Option<bool>,
    underline: Option<bool>,
    foreground_color: Option<String>,
    font_size: Option<Number>,
}

pub async fn add_conditional_formatting(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: AddConditionalFormattingArgs = parse_args(args)?;
    util::validate_resource_id("spreadsheetId", &parsed.spreadsheet_id)?;

    if parsed.ranges.is_empty() {
        return Err(Error::User(
            "ranges must contain at least 1 range.".to_string(),
        ));
    }

    let has_format = parsed.background_color.is_some()
        || parsed.bold.is_some()
        || parsed.italic.is_some()
        || parsed.strikethrough.is_some()
        || parsed.underline.is_some()
        || parsed.foreground_color.is_some()
        || parsed.font_size.is_some();
    if !has_format {
        return Err(Error::User(
            "At least one formatting option must be provided.".to_string(),
        ));
    }

    let values = parsed.condition_values.as_deref().unwrap_or(&[]);
    let cond_str = parsed.condition_type.as_str();
    match parsed.condition_type {
        ConditionType::Blank | ConditionType::NotBlank => {
            if !values.is_empty() {
                return Err(Error::User(format!(
                    "{cond_str} does not accept condition values."
                )));
            }
        }
        ConditionType::NumberBetween | ConditionType::NumberNotBetween => {
            if values.len() != 2 {
                return Err(Error::User(format!(
                    "{cond_str} requires exactly two condition values."
                )));
            }
        }
        _ => {
            if values.len() != 1 {
                return Err(Error::User(format!(
                    "{cond_str} requires exactly one condition value."
                )));
            }
        }
    }

    let font_size = validate_font_size(parsed.font_size.as_ref())?;
    let bg_rgb = parse_color_arg(parsed.background_color.as_deref(), "background color")?;
    let fg_rgb = parse_color_arg(parsed.foreground_color.as_deref(), "foreground color")?;

    let client = ctx.client().await?;
    eprintln!(
        "Adding conditional format rule to spreadsheet {}",
        parsed.spreadsheet_id
    );

    let sheet_id = resolve_sheet_id(
        client,
        &parsed.spreadsheet_id,
        parsed.sheet_name.as_deref().filter(|s| !s.is_empty()),
    )
    .await?;

    let mut grid_ranges = Vec::with_capacity(parsed.ranges.len());
    for r in &parsed.ranges {
        grid_ranges.push(parse_a1_to_grid_range(r, sheet_id)?.to_json());
    }

    let condition_values: Vec<Value> = values
        .iter()
        .map(|v| json!({ "userEnteredValue": v }))
        .collect();

    let mut format = Map::new();
    if let Some(rgb) = bg_rgb {
        format.insert("backgroundColor".to_string(), rgb.to_json(false));
    }
    let has_text_format = parsed.bold.is_some()
        || parsed.italic.is_some()
        || parsed.strikethrough.is_some()
        || parsed.underline.is_some()
        || font_size.is_some()
        || fg_rgb.is_some();
    if has_text_format {
        let mut text_format = Map::new();
        if let Some(bold) = parsed.bold {
            text_format.insert("bold".to_string(), json!(bold));
        }
        if let Some(italic) = parsed.italic {
            text_format.insert("italic".to_string(), json!(italic));
        }
        if let Some(strikethrough) = parsed.strikethrough {
            text_format.insert("strikethrough".to_string(), json!(strikethrough));
        }
        if let Some(underline) = parsed.underline {
            text_format.insert("underline".to_string(), json!(underline));
        }
        if let Some(size) = font_size {
            text_format.insert("fontSize".to_string(), Value::Number(size));
        }
        if let Some(rgb) = fg_rgb {
            text_format.insert("foregroundColor".to_string(), rgb.to_json(false));
        }
        format.insert("textFormat".to_string(), Value::Object(text_format));
    }

    let request = json!({
        "addConditionalFormatRule": {
            "rule": {
                "ranges": grid_ranges,
                "booleanRule": {
                    "condition": {
                        "type": cond_str,
                        "values": condition_values,
                    },
                    "format": Value::Object(format),
                },
            },
            "index": 0,
        }
    });

    batch_update(client, &parsed.spreadsheet_id, vec![request])
        .await
        .map_err(|err| {
            map_write_error(
                err,
                &parsed.spreadsheet_id,
                "add conditional format rule",
                true,
            )
        })?;

    Ok(format!(
        "Successfully added conditional formatting rule to {}.",
        parsed.ranges.join(", ")
    ))
}

// --- 8. getConditionalFormatting ---

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct GetConditionalFormattingArgs {
    spreadsheet_id: String,
    sheet_name: Option<String>,
}

pub async fn get_conditional_formatting(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: GetConditionalFormattingArgs = parse_args(args)?;
    util::validate_resource_id("spreadsheetId", &parsed.spreadsheet_id)?;

    let client = ctx.client().await?;
    eprintln!(
        "Getting conditional formatting rules for spreadsheet {}",
        parsed.spreadsheet_id
    );

    let sheet_id = resolve_sheet_id(
        client,
        &parsed.spreadsheet_id,
        parsed.sheet_name.as_deref().filter(|s| !s.is_empty()),
    )
    .await?;

    let path = format!("spreadsheets/{}", util::seg(&parsed.spreadsheet_id));
    let query = [(
        "fields",
        "sheets(properties(sheetId,title),conditionalFormats)".to_string(),
    )];

    let data = client
        .get_json(Api::Sheets, &path, &query)
        .await
        .map_err(|err| {
            map_write_error(
                err,
                &parsed.spreadsheet_id,
                "get conditional formatting",
                false,
            )
        })?;

    let sheet = data
        .get("sheets")
        .and_then(Value::as_array)
        .and_then(|sheets| {
            sheets.iter().find(|s| {
                s.pointer("/properties/sheetId").and_then(Value::as_i64) == Some(sheet_id)
            })
        });

    let sheet_title = sheet
        .and_then(|s| s.pointer("/properties/title"))
        .and_then(Value::as_str)
        .map_or(Value::Null, |t| json!(t));

    let rules = sheet
        .and_then(|s| s.get("conditionalFormats"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let rule_summaries: Vec<Value> = rules
        .iter()
        .enumerate()
        .map(|(idx, rule)| {
            let condition = rule.pointer("/booleanRule/condition");
            let gradient = rule.get("gradientRule").filter(|v| !v.is_null());
            let fmt = rule.pointer("/booleanRule/format");

            let ranges: Vec<String> = rule
                .get("ranges")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[])
                .iter()
                .map(|r| {
                    let start_col = r
                        .get("startColumnIndex")
                        .and_then(Value::as_i64)
                        .map(col_index_to_letters)
                        .unwrap_or_default();
                    let end_col = r
                        .get("endColumnIndex")
                        .and_then(Value::as_i64)
                        .map(|i| col_index_to_letters(i - 1))
                        .unwrap_or_default();
                    let start_row = r
                        .get("startRowIndex")
                        .and_then(Value::as_i64)
                        .map(|i| (i + 1).to_string())
                        .unwrap_or_default();
                    let end_row = r
                        .get("endRowIndex")
                        .and_then(Value::as_i64)
                        .map(|i| i.to_string())
                        .unwrap_or_default();
                    format!("{start_col}{start_row}:{end_col}{end_row}")
                })
                .collect();

            let kind = if gradient.is_some() {
                "GRADIENT"
            } else {
                "BOOLEAN"
            };
            let condition_type = condition
                .and_then(|c| c.get("type"))
                .and_then(Value::as_str)
                .map(|s| json!(s))
                .unwrap_or_else(|| {
                    if gradient.is_some() {
                        json!("GRADIENT")
                    } else {
                        Value::Null
                    }
                });

            let condition_values: Vec<String> = condition
                .and_then(|c| c.get("values"))
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[])
                .iter()
                .filter_map(|v| v.get("userEnteredValue").and_then(Value::as_str))
                .map(str::to_string)
                .collect();

            let background_color = fmt
                .and_then(|f| f.get("backgroundColor"))
                .filter(|v| v.is_object())
                .map_or(Value::Null, |bg| json!(rgba_to_hex(bg)));
            let text_color = fmt
                .and_then(|f| f.pointer("/textFormat/foregroundColor"))
                .filter(|v| v.is_object())
                .map_or(Value::Null, |fg| json!(rgba_to_hex(fg)));
            let bold = fmt
                .and_then(|f| f.pointer("/textFormat/bold"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let italic = fmt
                .and_then(|f| f.pointer("/textFormat/italic"))
                .and_then(Value::as_bool)
                .unwrap_or(false);

            json!({
                "index": idx,
                "kind": kind,
                "ranges": ranges,
                "conditionType": condition_type,
                "conditionValues": condition_values,
                "backgroundColor": background_color,
                "textColor": text_color,
                "bold": bold,
                "italic": italic,
            })
        })
        .collect();

    to_pretty_json(&json!({
        "spreadsheetId": parsed.spreadsheet_id,
        "sheetName": sheet_title,
        "count": rule_summaries.len(),
        "rules": rule_summaries,
    }))
}

// --- 9. deleteConditionalFormatting ---

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct DeleteConditionalFormattingArgs {
    spreadsheet_id: String,
    sheet_name: Option<String>,
    rule_indices: Vec<i64>,
}

pub async fn delete_conditional_formatting(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: DeleteConditionalFormattingArgs = parse_args(args)?;
    util::validate_resource_id("spreadsheetId", &parsed.spreadsheet_id)?;

    if parsed.rule_indices.is_empty() {
        return Err(Error::User(
            "ruleIndices must contain at least 1 index.".to_string(),
        ));
    }
    if parsed.rule_indices.iter().any(|&idx| idx < 0) {
        return Err(Error::User(
            "ruleIndices must be non-negative integers.".to_string(),
        ));
    }

    let client = ctx.client().await?;
    eprintln!(
        "Deleting conditional formatting rules from spreadsheet {}",
        parsed.spreadsheet_id
    );

    let sheet_id = resolve_sheet_id(
        client,
        &parsed.spreadsheet_id,
        parsed.sheet_name.as_deref().filter(|s| !s.is_empty()),
    )
    .await?;

    let mut sorted_indices = parsed.rule_indices.clone();
    sorted_indices.sort_by(|a, b| b.cmp(a));
    // Repeated indices would delete rules that were never requested, since every deletion
    // shifts the indices of the rules that follow it.
    sorted_indices.dedup();

    let requests: Vec<Value> = sorted_indices
        .iter()
        .map(|&index| {
            json!({
                "deleteConditionalFormatRule": {
                    "sheetId": sheet_id,
                    "index": index,
                }
            })
        })
        .collect();

    batch_update(client, &parsed.spreadsheet_id, requests)
        .await
        .map_err(|err| {
            map_write_error(
                err,
                &parsed.spreadsheet_id,
                "delete conditional formatting",
                false,
            )
        })?;

    let orig_list: Vec<String> = sorted_indices.iter().rev().map(i64::to_string).collect();
    Ok(format!(
        "Successfully deleted {} conditional formatting rule(s) at indices: {}.",
        sorted_indices.len(),
        orig_list.join(", ")
    ))
}

// --- 10. insertChart ---

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum ChartType {
    Bar,
    Column,
    Line,
    Area,
    Scatter,
    Pie,
    Donut,
    Treemap,
}

impl ChartType {
    fn as_str(self) -> &'static str {
        match self {
            Self::Bar => "BAR",
            Self::Column => "COLUMN",
            Self::Line => "LINE",
            Self::Area => "AREA",
            Self::Scatter => "SCATTER",
            Self::Pie => "PIE",
            Self::Donut => "DONUT",
            Self::Treemap => "TREEMAP",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum StackedType {
    #[default]
    NotStacked,
    Stacked,
    PercentStacked,
}

impl StackedType {
    fn as_str(self) -> &'static str {
        match self {
            Self::NotStacked => "NOT_STACKED",
            Self::Stacked => "STACKED",
            Self::PercentStacked => "PERCENT_STACKED",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct InsertChartArgs {
    spreadsheet_id: String,
    sheet_name: Option<String>,
    chart_type: ChartType,
    #[serde(default)]
    stacked_type: StackedType,
    title: Option<String>,
    data_range: String,
    #[serde(default = "default_true")]
    header_row: bool,
    label_column_index: Option<i64>,
    parent_column_index: Option<i64>,
    value_column_index: Option<i64>,
    #[serde(default)]
    anchor_row: i64,
    #[serde(default = "default_anchor_column")]
    anchor_column: i64,
    #[serde(default, rename = "offsetXPixels")]
    offset_x_pixels: i64,
    #[serde(default, rename = "offsetYPixels")]
    offset_y_pixels: i64,
    #[serde(default = "default_width_pixels")]
    width_pixels: i64,
    #[serde(default = "default_height_pixels")]
    height_pixels: i64,
}

fn make_source_range(
    sheet_id: i64,
    row_start: i64,
    row_end: i64,
    col_start: i64,
    col_end: i64,
) -> Value {
    json!({
        "sources": [{
            "sheetId": sheet_id,
            "startRowIndex": row_start,
            "endRowIndex": row_end,
            "startColumnIndex": col_start,
            "endColumnIndex": col_end,
        }]
    })
}

pub async fn insert_chart(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: InsertChartArgs = parse_args(args)?;
    util::validate_resource_id("spreadsheetId", &parsed.spreadsheet_id)?;

    if parsed.label_column_index.is_some_and(|v| v < 1) {
        return Err(Error::User(
            "labelColumnIndex must be at least 1.".to_string(),
        ));
    }
    if parsed.parent_column_index.is_some_and(|v| v < 1) {
        return Err(Error::User(
            "parentColumnIndex must be at least 1.".to_string(),
        ));
    }
    if parsed.value_column_index.is_some_and(|v| v < 1) {
        return Err(Error::User(
            "valueColumnIndex must be at least 1.".to_string(),
        ));
    }
    if parsed.anchor_row < 0 || parsed.anchor_column < 0 {
        return Err(Error::User(
            "anchorRow and anchorColumn must be non-negative integers.".to_string(),
        ));
    }

    let client = ctx.client().await?;
    eprintln!(
        "Inserting {} chart into spreadsheet {}",
        parsed.chart_type.as_str(),
        parsed.spreadsheet_id
    );

    let (sheet_from_range, a1_range) = parse_range(&parsed.data_range);
    let target_sheet = parsed
        .sheet_name
        .as_deref()
        .filter(|s| !s.is_empty())
        .or(sheet_from_range.as_deref());
    let sheet_id = resolve_sheet_id(client, &parsed.spreadsheet_id, target_sheet).await?;
    let grid_range = parse_a1_to_grid_range(a1_range, sheet_id)?;

    let start_row = grid_range.start_row_index.unwrap_or(0);
    let end_row = match grid_range.end_row_index {
        Some(v) => v,
        None => checked_index(start_row, 1, "dataRange row")?,
    };
    let start_col = grid_range.start_column_index.unwrap_or(0);
    let end_col = match grid_range.end_column_index {
        Some(v) => v,
        None => checked_column_end(start_col, 1, "dataRange column")?,
    };

    let data_start_row = if parsed.header_row {
        checked_index(start_row, 1, "dataRange row")?
    } else {
        start_row
    };
    let label_col = checked_column(
        start_col,
        parsed.label_column_index.map_or(0, |v| v - 1),
        "labelColumnIndex",
    )?;
    let label_col_end = checked_column_end(label_col, 1, "labelColumnIndex")?;
    let value_col = checked_column(
        start_col,
        parsed.value_column_index.map_or(1, |v| v - 1),
        "valueColumnIndex",
    )?;
    let value_col_end = checked_column_end(value_col, 1, "valueColumnIndex")?;
    let parent_col = checked_column(
        start_col,
        parsed.parent_column_index.map_or(0, |v| v - 1),
        "parentColumnIndex",
    )?;
    let parent_col_end = checked_column_end(parent_col, 1, "parentColumnIndex")?;

    let mut chart_spec = Map::new();
    match parsed.chart_type {
        ChartType::Pie | ChartType::Donut => {
            let pie_hole = if parsed.chart_type == ChartType::Donut {
                json!(0.5)
            } else {
                json!(0)
            };
            chart_spec.insert(
                "pieChart".to_string(),
                json!({
                    "legendPosition": "LABELED_LEGEND",
                    "pieHole": pie_hole,
                    "domain": {
                        "sourceRange": make_source_range(sheet_id, data_start_row, end_row, label_col, label_col_end),
                    },
                    "series": {
                        "sourceRange": make_source_range(sheet_id, data_start_row, end_row, value_col, value_col_end),
                    },
                }),
            );
        }
        ChartType::Treemap => {
            chart_spec.insert(
                "treemapChart".to_string(),
                json!({
                    "labels": {
                        "sourceRange": make_source_range(sheet_id, data_start_row, end_row, label_col, label_col_end),
                    },
                    "parentLabels": {
                        "sourceRange": make_source_range(sheet_id, data_start_row, end_row, parent_col, parent_col_end),
                    },
                    "sizeData": {
                        "sourceRange": make_source_range(sheet_id, data_start_row, end_row, value_col, value_col_end),
                    },
                    "colorData": {
                        "sourceRange": make_source_range(sheet_id, data_start_row, end_row, value_col, value_col_end),
                    },
                }),
            );
        }
        _ => {
            let series_count = (end_col - start_col - 1).max(0);
            let target_axis = if parsed.chart_type == ChartType::Bar {
                "BOTTOM_AXIS"
            } else {
                "LEFT_AXIS"
            };
            let mut series: Vec<Value> = Vec::new();
            for offset in 0..series_count {
                let col_start = checked_column(start_col, 1 + offset, "dataRange series column")?;
                let col_end = checked_column_end(start_col, 2 + offset, "dataRange series column")?;
                series.push(json!({
                    "series": {
                        "sourceRange": make_source_range(
                            sheet_id,
                            start_row,
                            end_row,
                            col_start,
                            col_end,
                        ),
                    },
                    "targetAxis": target_axis,
                }));
            }
            let domain_col_end = checked_column_end(start_col, 1, "dataRange domain column")?;

            chart_spec.insert(
                "basicChart".to_string(),
                json!({
                    "chartType": parsed.chart_type.as_str(),
                    "stackedType": parsed.stacked_type.as_str(),
                    "legendPosition": "BOTTOM_LEGEND",
                    "axis": [
                        { "position": "BOTTOM_AXIS", "title": "" },
                        { "position": "LEFT_AXIS", "title": "" },
                    ],
                    "domains": [{
                        "domain": {
                            "sourceRange": make_source_range(sheet_id, start_row, end_row, start_col, domain_col_end),
                        },
                        "reversed": false,
                    }],
                    "series": series,
                    "headerCount": if parsed.header_row { 1 } else { 0 },
                }),
            );
        }
    }

    if let Some(title) = parsed.title.as_deref().filter(|s| !s.is_empty()) {
        chart_spec.insert("title".to_string(), json!(title));
    }

    let request = json!({
        "addChart": {
            "chart": {
                "spec": Value::Object(chart_spec),
                "position": {
                    "overlayPosition": {
                        "anchorCell": {
                            "sheetId": sheet_id,
                            "rowIndex": parsed.anchor_row,
                            "columnIndex": parsed.anchor_column,
                        },
                        "offsetXPixels": parsed.offset_x_pixels,
                        "offsetYPixels": parsed.offset_y_pixels,
                        "widthPixels": parsed.width_pixels,
                        "heightPixels": parsed.height_pixels,
                    }
                }
            }
        }
    });

    let response = batch_update(client, &parsed.spreadsheet_id, vec![request])
        .await
        .map_err(|err| map_write_error(err, &parsed.spreadsheet_id, "insert chart", false))?;

    let chart_id = response
        .pointer("/replies/0/addChart/chart/chartId")
        .and_then(Value::as_i64)
        .filter(|&id| id != 0);

    match chart_id {
        Some(id) => Ok(format!("Chart created successfully (Chart ID: {id}).")),
        None => Ok("Chart created successfully.".to_string()),
    }
}

// --- 11. deleteChart ---

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct DeleteChartArgs {
    spreadsheet_id: String,
    chart_id: i64,
}

pub async fn delete_chart(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: DeleteChartArgs = parse_args(args)?;
    util::validate_resource_id("spreadsheetId", &parsed.spreadsheet_id)?;

    let client = ctx.client().await?;
    eprintln!(
        "Deleting chart {} from spreadsheet {}",
        parsed.chart_id, parsed.spreadsheet_id
    );

    let request = json!({
        "deleteEmbeddedObject": {
            "objectId": parsed.chart_id,
        }
    });

    batch_update(client, &parsed.spreadsheet_id, vec![request])
        .await
        .map_err(|err| map_write_error(err, &parsed.spreadsheet_id, "delete chart", false))?;

    Ok(format!("Chart {} deleted successfully.", parsed.chart_id))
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
            .and(query_param("includeGridData", "false"))
            .and(header("authorization", "Bearer test-token"))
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

    #[test]
    fn helpers_parse_ranges_and_colors() {
        assert_eq!(
            parse_range("'My Sheet'!A1:B2"),
            (Some("My Sheet".to_string()), "A1:B2")
        );
        assert_eq!(
            parse_range("'Q1''s Data'!A1:B2"),
            (Some("Q1's Data".to_string()), "A1:B2")
        );
        assert_eq!(
            parse_range("'Sales!2026'!A1:B2"),
            (Some("Sales!2026".to_string()), "A1:B2")
        );
        assert_eq!(
            parse_range("Sheet1!1:1"),
            (Some("Sheet1".to_string()), "1:1")
        );
        assert_eq!(parse_range("B2:D5"), (None, "B2:D5"));
        assert_eq!(parse_range("!A1"), (None, "A1"));

        let row_grid = parse_a1_to_grid_range("1:3", 0).expect("row range");
        assert_eq!(
            row_grid.to_json(),
            json!({ "sheetId": 0, "startRowIndex": 0, "endRowIndex": 3 })
        );

        let col_grid = parse_a1_to_grid_range("A:C", 42).expect("col range");
        assert_eq!(
            col_grid.to_json(),
            json!({ "sheetId": 42, "startColumnIndex": 0, "endColumnIndex": 3 })
        );

        let cell_grid = parse_a1_to_grid_range("B2:AA10", 0).expect("cell range");
        assert_eq!(
            cell_grid.to_json(),
            json!({
                "sheetId": 0,
                "startRowIndex": 1,
                "endRowIndex": 10,
                "startColumnIndex": 1,
                "endColumnIndex": 27
            })
        );

        let short_rgb = hex_to_rgb("#F0A").expect("3-digit hex");
        assert_eq!(
            short_rgb.to_json(false),
            json!({ "red": 1, "green": 0, "blue": 170.0 / 255.0 })
        );
        assert!(hex_to_rgb("#12ZZZZ").is_none());
        assert!(hex_to_rgb("").is_none());
        assert!(parse_a1_to_grid_range("A0:B1", 0).is_err());
        assert!(parse_a1_to_grid_range("bad!", 0).is_err());
    }

    #[tokio::test]
    async fn format_cells_happy_path_and_validation() {
        let server = MockServer::start().await;
        mount_metadata(&server, "sp_fmt").await;

        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_fmt:batchUpdate"))
            .and(header("authorization", "Bearer test-token"))
            .and(body_json(json!({
                "requests": [{
                    "repeatCell": {
                        "range": {
                            "sheetId": 42,
                            "startRowIndex": 0,
                            "endRowIndex": 1
                        },
                        "cell": {
                            "userEnteredFormat": {
                                "backgroundColor": { "red": 1, "green": 0, "blue": 0, "alpha": 1 },
                                "textFormat": {
                                    "foregroundColor": { "red": 1, "green": 1, "blue": 1, "alpha": 1 },
                                    "fontSize": 12,
                                    "bold": true,
                                    "italic": false
                                },
                                "horizontalAlignment": "CENTER",
                                "verticalAlignment": "MIDDLE",
                                "wrapStrategy": "WRAP",
                                "numberFormat": {
                                    "type": "NUMBER",
                                    "pattern": "#,##0"
                                }
                            }
                        },
                        "fields": "userEnteredFormat.backgroundColor,userEnteredFormat.textFormat.foregroundColor,userEnteredFormat.textFormat.fontSize,userEnteredFormat.textFormat.bold,userEnteredFormat.textFormat.italic,userEnteredFormat.horizontalAlignment,userEnteredFormat.verticalAlignment,userEnteredFormat.wrapStrategy,userEnteredFormat.numberFormat"
                    }
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let res = format_cells(
            &ctx,
            json!({
                "spreadsheetId": "sp_fmt",
                "range": "Summary!1:1",
                "bold": true,
                "italic": false,
                "fontSize": 12,
                "foregroundColor": "#FFFFFF",
                "backgroundColor": "#FF0000",
                "horizontalAlignment": "CENTER",
                "verticalAlignment": "MIDDLE",
                "wrapStrategy": "WRAP",
                "numberFormat": { "type": "NUMBER", "pattern": "#,##0" }
            }),
        )
        .await
        .expect("format_cells succeeds");
        assert_eq!(
            res,
            "Successfully applied formatting to range \"Summary!1:1\"."
        );

        let err_empty = format_cells(&ctx, json!({ "spreadsheetId": "sp_fmt", "range": "A1" }))
            .await
            .expect_err("no format options fails");
        assert!(matches!(err_empty, Error::User(_)));

        let err_color = format_cells(
            &ctx,
            json!({ "spreadsheetId": "sp_fmt", "range": "A1", "backgroundColor": "nope" }),
        )
        .await
        .expect_err("bad color fails");
        assert!(err_color.to_string().contains("Invalid background color"));

        let err_font = format_cells(
            &ctx,
            json!({ "spreadsheetId": "sp_fmt", "range": "A1", "fontSize": 0 }),
        )
        .await
        .expect_err("fontSize < 1 fails");
        assert!(matches!(err_font, Error::User(_)));
    }

    #[tokio::test]
    async fn format_cells_fields_mask_only_lists_supplied_options() {
        let server = MockServer::start().await;
        mount_metadata(&server, "sp_mask").await;

        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_mask:batchUpdate"))
            .and(body_json(json!({
                "requests": [{
                    "repeatCell": {
                        "range": {
                            "sheetId": 0,
                            "startRowIndex": 0,
                            "endRowIndex": 1,
                            "startColumnIndex": 0,
                            "endColumnIndex": 1
                        },
                        "cell": {
                            "userEnteredFormat": { "textFormat": { "bold": true } }
                        },
                        "fields": "userEnteredFormat.textFormat.bold"
                    }
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        format_cells(
            &ctx,
            json!({ "spreadsheetId": "sp_mask", "range": "A1", "bold": true }),
        )
        .await
        .expect("format_cells succeeds");
    }

    #[tokio::test]
    async fn format_cells_error_mapping_and_no_post_retry() {
        let server = MockServer::start().await;
        mount_metadata(&server, "sp_err").await;

        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_err:batchUpdate"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": { "code": 403, "message": "Forbidden" }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let err = format_cells(
            &ctx,
            json!({ "spreadsheetId": "sp_err", "range": "A1", "bold": true }),
        )
        .await
        .expect_err("403 maps to UserError");
        assert_eq!(
            err.to_string(),
            "Permission denied for spreadsheet (ID: sp_err). Ensure you have write access."
        );

        // Verify POST 503 is never retried
        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_503:batchUpdate"))
            .respond_with(ResponseTemplate::new(503).set_body_json(json!({
                "error": { "code": 503, "message": "Backend unavailable" }
            })))
            .expect(1)
            .mount(&server)
            .await;
        mount_metadata(&server, "sp_503").await;
        let err503 = format_cells(
            &ctx,
            json!({ "spreadsheetId": "sp_503", "range": "A1", "bold": true }),
        )
        .await
        .expect_err("POST 503 must not retry");
        assert_eq!(
            err503.to_string(),
            "Failed to format cells: Backend unavailable"
        );
    }

    #[tokio::test]
    async fn read_cell_format_parses_styles_and_handles_empty() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/sheets/v4/spreadsheets/sp_read"))
            .and(query_param("ranges", "Sheet1!B2:C2"))
            .and(query_param("includeGridData", "true"))
            .and(query_param(
                "fields",
                "sheets.data.rowData.values.userEnteredFormat,sheets.data.startRow,sheets.data.startColumn",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "sheets": [{
                    "data": [{
                        "startRow": 1,
                        "startColumn": 1,
                        "rowData": [{
                            "values": [
                                {
                                    "userEnteredFormat": {
                                        "textFormat": {
                                            "bold": true,
                                            "fontSize": 11,
                                            "foregroundColorStyle": { "rgbColor": { "red": 1 } }
                                        },
                                        "backgroundColor": { "green": 1 },
                                        "horizontalAlignment": "LEFT",
                                        "numberFormat": { "type": "CURRENCY", "pattern": "$#,##0.00" },
                                        "borders": {
                                            "top": { "style": "SOLID", "colorStyle": { "rgbColor": {} } }
                                        },
                                        "wrapStrategy": "WRAP"
                                    }
                                },
                                {}
                            ]
                        }]
                    }]
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let out = read_cell_format(
            &ctx,
            json!({ "spreadsheetId": "sp_read", "range": "Sheet1!B2:C2" }),
        )
        .await
        .expect("read_cell_format succeeds");
        let parsed: Value = serde_json::from_str(&out).expect("valid json");
        assert_eq!(parsed["range"], "Sheet1!B2:C2");
        assert_eq!(parsed["cells"].as_array().map(Vec::len), Some(1));
        assert_eq!(parsed["cells"][0]["cell"], "B2");
        assert_eq!(parsed["cells"][0]["format"]["textFormat"]["bold"], true);
        assert_eq!(
            parsed["cells"][0]["format"]["textFormat"]["foregroundColor"],
            "#FF0000"
        );
        assert_eq!(parsed["cells"][0]["format"]["backgroundColor"], "#00FF00");
        assert_eq!(
            parsed["cells"][0]["format"]["borders"]["top"]["color"],
            "#000000"
        );

        Mock::given(method("GET"))
            .and(path("/sheets/v4/spreadsheets/sp_empty"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "sheets": [] })))
            .expect(1)
            .mount(&server)
            .await;
        let empty = read_cell_format(
            &ctx,
            json!({ "spreadsheetId": "sp_empty", "range": "A1:B2" }),
        )
        .await
        .expect("empty gridData succeeds");
        assert_eq!(
            serde_json::from_str::<Value>(&empty).expect("valid json"),
            json!({ "range": "A1:B2", "cells": [] })
        );
    }

    #[tokio::test]
    async fn copy_formatting_sends_copy_paste_request() {
        let server = MockServer::start().await;
        mount_metadata(&server, "sp_cp").await;

        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_cp:batchUpdate"))
            .and(body_json(json!({
                "requests": [{
                    "copyPaste": {
                        "source": {
                            "sheetId": 0,
                            "startRowIndex": 0,
                            "endRowIndex": 5,
                            "startColumnIndex": 0,
                            "endColumnIndex": 2
                        },
                        "destination": {
                            "sheetId": 42,
                            "startRowIndex": 1,
                            "endRowIndex": 6,
                            "startColumnIndex": 2,
                            "endColumnIndex": 4
                        },
                        "pasteType": "PASTE_FORMAT"
                    }
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let res = copy_formatting(
            &ctx,
            json!({
                "spreadsheetId": "sp_cp",
                "sourceSheetName": "Sheet1",
                "sourceRange": "A1:B5",
                "destinationSheetName": "Summary",
                "destinationRange": "C2:D6"
            }),
        )
        .await
        .expect("copy_formatting succeeds");
        assert_eq!(
            res,
            "Successfully copied formatting from Sheet1!A1:B5 to Summary!C2:D6."
        );

        let err = copy_formatting(
            &ctx,
            json!({
                "spreadsheetId": "sp_cp",
                "sourceSheetName": "",
                "sourceRange": "A1:B5",
                "destinationSheetName": "Summary",
                "destinationRange": "C2:D6"
            }),
        )
        .await
        .expect_err("empty sourceSheetName fails");
        assert!(matches!(err, Error::User(_)));
    }

    #[tokio::test]
    async fn set_cell_borders_happy_path_and_validation() {
        let server = MockServer::start().await;
        mount_metadata(&server, "sp_brd").await;

        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_brd:batchUpdate"))
            .and(body_json(json!({
                "requests": [{
                    "updateBorders": {
                        "range": {
                            "sheetId": 0,
                            "startRowIndex": 0,
                            "endRowIndex": 2,
                            "startColumnIndex": 0,
                            "endColumnIndex": 2
                        },
                        "top": {
                            "style": "SOLID_THICK",
                            "colorStyle": { "rgbColor": { "red": 0, "green": 0, "blue": 0 } }
                        },
                        "innerHorizontal": { "style": "NONE" }
                    }
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let res = set_cell_borders(
            &ctx,
            json!({
                "spreadsheetId": "sp_brd",
                "range": "A1:B2",
                "top": { "style": "SOLID_THICK", "color": "#000000" },
                "innerHorizontal": { "style": "NONE" }
            }),
        )
        .await
        .expect("set_cell_borders succeeds");
        assert_eq!(res, "Successfully set borders on range \"A1:B2\".");

        let err = set_cell_borders(&ctx, json!({ "spreadsheetId": "sp_brd", "range": "A1:B2" }))
            .await
            .expect_err("no border sides fails");
        assert_eq!(
            err.to_string(),
            "At least one border side must be specified."
        );
    }

    #[tokio::test]
    async fn set_dropdown_validation_add_and_clear() {
        let server = MockServer::start().await;
        mount_metadata(&server, "sp_dd").await;

        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_dd:batchUpdate"))
            .and(body_json(json!({
                "requests": [{
                    "setDataValidation": {
                        "range": {
                            "sheetId": 42,
                            "startRowIndex": 1,
                            "endRowIndex": 10,
                            "startColumnIndex": 1,
                            "endColumnIndex": 2
                        },
                        "rule": {
                            "condition": {
                                "type": "ONE_OF_LIST",
                                "values": [
                                    { "userEnteredValue": "Open" },
                                    { "userEnteredValue": "Done" }
                                ]
                            },
                            "showCustomUi": true,
                            "strict": false,
                            "inputMessage": "Pick a status"
                        }
                    }
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .up_to_n_times(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let added = set_dropdown_validation(
            &ctx,
            json!({
                "spreadsheetId": "sp_dd",
                "range": "Summary!B2:B10",
                "values": ["Open", "Done"],
                "strict": false,
                "inputMessage": "Pick a status"
            }),
        )
        .await
        .expect("add dropdown succeeds");
        assert_eq!(
            added,
            "Successfully added dropdown validation to range \"Summary!B2:B10\" with 2 options: Open, Done."
        );

        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_dd:batchUpdate"))
            .and(body_json(json!({
                "requests": [{
                    "setDataValidation": {
                        "range": {
                            "sheetId": 42,
                            "startRowIndex": 1,
                            "endRowIndex": 10,
                            "startColumnIndex": 1,
                            "endColumnIndex": 2
                        }
                    }
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let cleared = set_dropdown_validation(
            &ctx,
            json!({
                "spreadsheetId": "sp_dd",
                "range": "Summary!B2:B10"
            }),
        )
        .await
        .expect("clear dropdown succeeds");
        assert_eq!(
            cleared,
            "Successfully removed dropdown validation from range \"Summary!B2:B10\"."
        );
    }

    #[tokio::test]
    async fn protect_range_for_range_and_entire_sheet() {
        let server = MockServer::start().await;
        mount_metadata(&server, "sp_prot").await;

        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_prot:batchUpdate"))
            .and(body_json(json!({
                "requests": [{
                    "addProtectedRange": {
                        "protectedRange": {
                            "description": "Header lock",
                            "warningOnly": true,
                            "range": {
                                "sheetId": 0,
                                "startRowIndex": 0,
                                "endRowIndex": 1
                            }
                        }
                    }
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "replies": [{ "addProtectedRange": { "protectedRange": { "protectedRangeId": 777 } } }]
            })))
            .up_to_n_times(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let res = protect_range(
            &ctx,
            json!({
                "spreadsheetId": "sp_prot",
                "range": "1:1",
                "description": "Header lock",
                "warningOnly": true
            }),
        )
        .await
        .expect("protect_range succeeds");
        assert_eq!(
            res,
            "Successfully protected range \"1:1\" (Protection ID: 777, mode: warning-only)."
        );

        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_prot:batchUpdate"))
            .and(body_json(json!({
                "requests": [{
                    "addProtectedRange": {
                        "protectedRange": {
                            "description": "",
                            "warningOnly": false,
                            "range": { "sheetId": 42 }
                        }
                    }
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "replies": [{ "addProtectedRange": { "protectedRange": { "protectedRangeId": 888 } } }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let sheet_res = protect_range(
            &ctx,
            json!({
                "spreadsheetId": "sp_prot",
                "sheetName": "Summary"
            }),
        )
        .await
        .expect("protect entire sheet succeeds");
        assert_eq!(
            sheet_res,
            "Successfully protected entire sheet (Protection ID: 888, mode: fully locked)."
        );
    }

    #[tokio::test]
    async fn conditional_formatting_add_get_delete_and_validation() {
        let server = MockServer::start().await;
        mount_metadata(&server, "sp_cf").await;

        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_cf:batchUpdate"))
            .and(body_json(json!({
                "requests": [{
                    "addConditionalFormatRule": {
                        "rule": {
                            "ranges": [{
                                "sheetId": 42,
                                "startRowIndex": 1,
                                "endRowIndex": 10,
                                "startColumnIndex": 0,
                                "endColumnIndex": 1
                            }],
                            "booleanRule": {
                                "condition": {
                                    "type": "NUMBER_BETWEEN",
                                    "values": [
                                        { "userEnteredValue": "10" },
                                        { "userEnteredValue": "20" }
                                    ]
                                },
                                "format": {
                                    "backgroundColor": { "red": 1, "green": 1, "blue": 0 },
                                    "textFormat": {
                                        "bold": true,
                                        "strikethrough": true,
                                        "fontSize": 10,
                                        "foregroundColor": { "red": 0, "green": 0, "blue": 0 }
                                    }
                                }
                            }
                        },
                        "index": 0
                    }
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .up_to_n_times(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let added = add_conditional_formatting(
            &ctx,
            json!({
                "spreadsheetId": "sp_cf",
                "sheetName": "Summary",
                "ranges": ["A2:A10"],
                "conditionType": "NUMBER_BETWEEN",
                "conditionValues": ["10", "20"],
                "backgroundColor": "#FFFF00",
                "bold": true,
                "strikethrough": true,
                "fontSize": 10,
                "foregroundColor": "#000000"
            }),
        )
        .await
        .expect("add_conditional_formatting succeeds");
        assert_eq!(
            added,
            "Successfully added conditional formatting rule to A2:A10."
        );

        // Validation errors for condition values
        let err_blank = add_conditional_formatting(
            &ctx,
            json!({
                "spreadsheetId": "sp_cf",
                "ranges": ["A1:A5"],
                "conditionType": "BLANK",
                "conditionValues": ["x"],
                "bold": true
            }),
        )
        .await
        .expect_err("BLANK with value fails");
        assert_eq!(
            err_blank.to_string(),
            "BLANK does not accept condition values."
        );

        let err_two = add_conditional_formatting(
            &ctx,
            json!({
                "spreadsheetId": "sp_cf",
                "ranges": ["A1:A5"],
                "conditionType": "NUMBER_BETWEEN",
                "conditionValues": ["10"],
                "bold": true
            }),
        )
        .await
        .expect_err("NUMBER_BETWEEN with 1 value fails");
        assert_eq!(
            err_two.to_string(),
            "NUMBER_BETWEEN requires exactly two condition values."
        );

        let err_one = add_conditional_formatting(
            &ctx,
            json!({
                "spreadsheetId": "sp_cf",
                "ranges": ["A1:A5"],
                "conditionType": "CUSTOM_FORMULA",
                "bold": true
            }),
        )
        .await
        .expect_err("CUSTOM_FORMULA with 0 values fails");
        assert_eq!(
            err_one.to_string(),
            "CUSTOM_FORMULA requires exactly one condition value."
        );

        // getConditionalFormatting
        Mock::given(method("GET"))
            .and(path("/sheets/v4/spreadsheets/sp_cf"))
            .and(query_param(
                "fields",
                "sheets(properties(sheetId,title),conditionalFormats)",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "sheets": [{
                    "properties": { "sheetId": 42, "title": "Summary" },
                    "conditionalFormats": [
                        {
                            "ranges": [{
                                "sheetId": 42,
                                "startRowIndex": 1,
                                "endRowIndex": 10,
                                "startColumnIndex": 0,
                                "endColumnIndex": 1
                            }],
                            "booleanRule": {
                                "condition": {
                                    "type": "NUMBER_GREATER",
                                    "values": [{ "userEnteredValue": "100" }]
                                },
                                "format": {
                                    "backgroundColor": { "red": 1 },
                                    "textFormat": { "bold": true }
                                }
                            }
                        },
                        {
                            "ranges": [{ "sheetId": 42, "startRowIndex": 0, "endRowIndex": 5 }],
                            "gradientRule": { "minpoint": { "type": "MIN" } }
                        }
                    ]
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let got = get_conditional_formatting(
            &ctx,
            json!({ "spreadsheetId": "sp_cf", "sheetName": "Summary" }),
        )
        .await
        .expect("get_conditional_formatting succeeds");
        let got_val: Value = serde_json::from_str(&got).expect("valid json");
        assert_eq!(got_val["sheetName"], "Summary");
        assert_eq!(got_val["count"], 2);
        assert_eq!(got_val["rules"][0]["ranges"][0], "A2:A10");
        assert_eq!(got_val["rules"][0]["backgroundColor"], "#FF0000");
        assert_eq!(got_val["rules"][0]["textColor"], Value::Null);
        assert_eq!(got_val["rules"][1]["kind"], "GRADIENT");
        assert_eq!(got_val["rules"][1]["ranges"][0], "1:5");

        // deleteConditionalFormatting sorts descending
        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_cf:batchUpdate"))
            .and(body_json(json!({
                "requests": [
                    { "deleteConditionalFormatRule": { "sheetId": 42, "index": 3 } },
                    { "deleteConditionalFormatRule": { "sheetId": 42, "index": 1 } }
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let deleted = delete_conditional_formatting(
            &ctx,
            json!({
                "spreadsheetId": "sp_cf",
                "sheetName": "Summary",
                "ruleIndices": [1, 3]
            }),
        )
        .await
        .expect("delete_conditional_formatting succeeds");
        assert_eq!(
            deleted,
            "Successfully deleted 2 conditional formatting rule(s) at indices: 1, 3."
        );

        let err_neg = delete_conditional_formatting(
            &ctx,
            json!({ "spreadsheetId": "sp_cf", "ruleIndices": [-1] }),
        )
        .await
        .expect_err("negative index fails");
        assert!(matches!(err_neg, Error::User(_)));
    }

    #[tokio::test]
    async fn insert_and_delete_chart() {
        let server = MockServer::start().await;
        mount_metadata(&server, "sp_ch").await;

        // Basic COLUMN chart
        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_ch:batchUpdate"))
            .and(body_json(json!({
                "requests": [{
                    "addChart": {
                        "chart": {
                            "spec": {
                                "basicChart": {
                                    "chartType": "COLUMN",
                                    "stackedType": "STACKED",
                                    "legendPosition": "BOTTOM_LEGEND",
                                    "axis": [
                                        { "position": "BOTTOM_AXIS", "title": "" },
                                        { "position": "LEFT_AXIS", "title": "" }
                                    ],
                                    "domains": [{
                                        "domain": {
                                            "sourceRange": {
                                                "sources": [{
                                                    "sheetId": 0,
                                                    "startRowIndex": 0,
                                                    "endRowIndex": 5,
                                                    "startColumnIndex": 0,
                                                    "endColumnIndex": 1
                                                }]
                                            }
                                        },
                                        "reversed": false
                                    }],
                                    "series": [{
                                        "series": {
                                            "sourceRange": {
                                                "sources": [{
                                                    "sheetId": 0,
                                                    "startRowIndex": 0,
                                                    "endRowIndex": 5,
                                                    "startColumnIndex": 1,
                                                    "endColumnIndex": 2
                                                }]
                                            }
                                        },
                                        "targetAxis": "LEFT_AXIS"
                                    }],
                                    "headerCount": 1
                                },
                                "title": "Revenue"
                            },
                            "position": {
                                "overlayPosition": {
                                    "anchorCell": { "sheetId": 0, "rowIndex": 0, "columnIndex": 6 },
                                    "offsetXPixels": 0,
                                    "offsetYPixels": 0,
                                    "widthPixels": 600,
                                    "heightPixels": 400
                                }
                            }
                        }
                    }
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "replies": [{ "addChart": { "chart": { "chartId": 9001 } } }]
            })))
            .up_to_n_times(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let res = insert_chart(
            &ctx,
            json!({
                "spreadsheetId": "sp_ch",
                "chartType": "COLUMN",
                "stackedType": "STACKED",
                "title": "Revenue",
                "dataRange": "A1:B5"
            }),
        )
        .await
        .expect("insert_chart COLUMN succeeds");
        assert_eq!(res, "Chart created successfully (Chart ID: 9001).");

        // DONUT chart
        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_ch:batchUpdate"))
            .and(body_json(json!({
                "requests": [{
                    "addChart": {
                        "chart": {
                            "spec": {
                                "pieChart": {
                                    "legendPosition": "LABELED_LEGEND",
                                    "pieHole": 0.5,
                                    "domain": {
                                        "sourceRange": {
                                            "sources": [{
                                                "sheetId": 42,
                                                "startRowIndex": 1,
                                                "endRowIndex": 4,
                                                "startColumnIndex": 0,
                                                "endColumnIndex": 1
                                            }]
                                        }
                                    },
                                    "series": {
                                        "sourceRange": {
                                            "sources": [{
                                                "sheetId": 42,
                                                "startRowIndex": 1,
                                                "endRowIndex": 4,
                                                "startColumnIndex": 2,
                                                "endColumnIndex": 3
                                            }]
                                        }
                                    }
                                }
                            },
                            "position": {
                                "overlayPosition": {
                                    "anchorCell": { "sheetId": 42, "rowIndex": 2, "columnIndex": 4 },
                                    "offsetXPixels": 10,
                                    "offsetYPixels": 20,
                                    "widthPixels": 500,
                                    "heightPixels": 300
                                }
                            }
                        }
                    }
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .up_to_n_times(1)
            .mount(&server)
            .await;

        let donut = insert_chart(
            &ctx,
            json!({
                "spreadsheetId": "sp_ch",
                "sheetName": "Summary",
                "chartType": "DONUT",
                "dataRange": "A1:C4",
                "labelColumnIndex": 1,
                "valueColumnIndex": 3,
                "anchorRow": 2,
                "anchorColumn": 4,
                "offsetXPixels": 10,
                "offsetYPixels": 20,
                "widthPixels": 500,
                "heightPixels": 300
            }),
        )
        .await
        .expect("insert_chart DONUT succeeds");
        assert_eq!(donut, "Chart created successfully.");

        // TREEMAP chart
        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_ch:batchUpdate"))
            .and(body_json(json!({
                "requests": [{
                    "addChart": {
                        "chart": {
                            "spec": {
                                "treemapChart": {
                                    "labels": {
                                        "sourceRange": {
                                            "sources": [{
                                                "sheetId": 0,
                                                "startRowIndex": 0,
                                                "endRowIndex": 3,
                                                "startColumnIndex": 0,
                                                "endColumnIndex": 1
                                            }]
                                        }
                                    },
                                    "parentLabels": {
                                        "sourceRange": {
                                            "sources": [{
                                                "sheetId": 0,
                                                "startRowIndex": 0,
                                                "endRowIndex": 3,
                                                "startColumnIndex": 1,
                                                "endColumnIndex": 2
                                            }]
                                        }
                                    },
                                    "sizeData": {
                                        "sourceRange": {
                                            "sources": [{
                                                "sheetId": 0,
                                                "startRowIndex": 0,
                                                "endRowIndex": 3,
                                                "startColumnIndex": 2,
                                                "endColumnIndex": 3
                                            }]
                                        }
                                    },
                                    "colorData": {
                                        "sourceRange": {
                                            "sources": [{
                                                "sheetId": 0,
                                                "startRowIndex": 0,
                                                "endRowIndex": 3,
                                                "startColumnIndex": 2,
                                                "endColumnIndex": 3
                                            }]
                                        }
                                    }
                                }
                            },
                            "position": {
                                "overlayPosition": {
                                    "anchorCell": { "sheetId": 0, "rowIndex": 0, "columnIndex": 6 },
                                    "offsetXPixels": 0,
                                    "offsetYPixels": 0,
                                    "widthPixels": 600,
                                    "heightPixels": 400
                                }
                            }
                        }
                    }
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "replies": [{ "addChart": { "chart": { "chartId": 9002 } } }]
            })))
            .up_to_n_times(1)
            .mount(&server)
            .await;

        let treemap = insert_chart(
            &ctx,
            json!({
                "spreadsheetId": "sp_ch",
                "chartType": "TREEMAP",
                "dataRange": "A1:C3",
                "headerRow": false,
                "labelColumnIndex": 1,
                "parentColumnIndex": 2,
                "valueColumnIndex": 3
            }),
        )
        .await
        .expect("insert_chart TREEMAP succeeds");
        assert_eq!(treemap, "Chart created successfully (Chart ID: 9002).");

        // deleteChart
        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_ch:batchUpdate"))
            .and(body_json(json!({
                "requests": [{
                    "deleteEmbeddedObject": { "objectId": 9001 }
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let del = delete_chart(&ctx, json!({ "spreadsheetId": "sp_ch", "chartId": 9001 }))
            .await
            .expect("delete_chart succeeds");
        assert_eq!(del, "Chart 9001 deleted successfully.");

        // Path traversal / empty resource ID rejection
        for bad in ["", ".", ".."] {
            assert!(matches!(
                delete_chart(&ctx, json!({ "spreadsheetId": bad, "chartId": 1 }))
                    .await
                    .unwrap_err(),
                Error::User(_)
            ));
        }
    }

    #[tokio::test]
    async fn insert_chart_pie_uses_chart_data_and_bar_targets_bottom_axis() {
        let server = MockServer::start().await;
        mount_metadata(&server, "sp_ch2").await;

        // PIE: domain/series are ChartData values, not { data: ChartData }.
        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_ch2:batchUpdate"))
            .and(body_json(json!({
                "requests": [{
                    "addChart": {
                        "chart": {
                            "spec": {
                                "pieChart": {
                                    "legendPosition": "LABELED_LEGEND",
                                    "pieHole": 0,
                                    "domain": {
                                        "sourceRange": {
                                            "sources": [{
                                                "sheetId": 0,
                                                "startRowIndex": 1,
                                                "endRowIndex": 3,
                                                "startColumnIndex": 0,
                                                "endColumnIndex": 1
                                            }]
                                        }
                                    },
                                    "series": {
                                        "sourceRange": {
                                            "sources": [{
                                                "sheetId": 0,
                                                "startRowIndex": 1,
                                                "endRowIndex": 3,
                                                "startColumnIndex": 1,
                                                "endColumnIndex": 2
                                            }]
                                        }
                                    }
                                }
                            },
                            "position": {
                                "overlayPosition": {
                                    "anchorCell": { "sheetId": 0, "rowIndex": 0, "columnIndex": 6 },
                                    "offsetXPixels": 0,
                                    "offsetYPixels": 0,
                                    "widthPixels": 600,
                                    "heightPixels": 400
                                }
                            }
                        }
                    }
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .up_to_n_times(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        insert_chart(
            &ctx,
            json!({
                "spreadsheetId": "sp_ch2",
                "chartType": "PIE",
                "dataRange": "A1:B3",
                "valueColumnIndex": 2
            }),
        )
        .await
        .expect("insert_chart PIE succeeds");

        // BAR: horizontal bars measure values along the bottom axis.
        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_ch2:batchUpdate"))
            .and(body_json(json!({
                "requests": [{
                    "addChart": {
                        "chart": {
                            "spec": {
                                "basicChart": {
                                    "chartType": "BAR",
                                    "stackedType": "NOT_STACKED",
                                    "legendPosition": "BOTTOM_LEGEND",
                                    "axis": [
                                        { "position": "BOTTOM_AXIS", "title": "" },
                                        { "position": "LEFT_AXIS", "title": "" }
                                    ],
                                    "domains": [{
                                        "domain": {
                                            "sourceRange": {
                                                "sources": [{
                                                    "sheetId": 0,
                                                    "startRowIndex": 0,
                                                    "endRowIndex": 5,
                                                    "startColumnIndex": 0,
                                                    "endColumnIndex": 1
                                                }]
                                            }
                                        },
                                        "reversed": false
                                    }],
                                    "series": [{
                                        "series": {
                                            "sourceRange": {
                                                "sources": [{
                                                    "sheetId": 0,
                                                    "startRowIndex": 0,
                                                    "endRowIndex": 5,
                                                    "startColumnIndex": 1,
                                                    "endColumnIndex": 2
                                                }]
                                            }
                                        },
                                        "targetAxis": "BOTTOM_AXIS"
                                    }],
                                    "headerCount": 1
                                }
                            },
                            "position": {
                                "overlayPosition": {
                                    "anchorCell": { "sheetId": 0, "rowIndex": 0, "columnIndex": 6 },
                                    "offsetXPixels": 0,
                                    "offsetYPixels": 0,
                                    "widthPixels": 600,
                                    "heightPixels": 400
                                }
                            }
                        }
                    }
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .up_to_n_times(1)
            .mount(&server)
            .await;

        insert_chart(
            &ctx,
            json!({
                "spreadsheetId": "sp_ch2",
                "chartType": "BAR",
                "dataRange": "A1:B5"
            }),
        )
        .await
        .expect("insert_chart BAR succeeds");
    }

    #[tokio::test]
    async fn insert_chart_rejects_out_of_range_columns() {
        let server = MockServer::start().await;
        mount_metadata(&server, "sp_ch3").await;
        let ctx = mock_ctx(&server);

        let err_col = insert_chart(
            &ctx,
            json!({
                "spreadsheetId": "sp_ch3",
                "chartType": "COLUMN",
                "dataRange": "A1:ZZZZZZ10"
            }),
        )
        .await
        .expect_err("column beyond ZZZ fails");
        assert!(matches!(err_col, Error::User(_)));
        assert!(err_col.to_string().contains("A to ZZZ"));

        let err_label = insert_chart(
            &ctx,
            json!({
                "spreadsheetId": "sp_ch3",
                "chartType": "PIE",
                "dataRange": "B1:C10",
                "labelColumnIndex": i64::MAX
            }),
        )
        .await
        .expect_err("labelColumnIndex overflow fails");
        assert!(matches!(err_label, Error::User(_)));
        assert!(err_label.to_string().contains("labelColumnIndex"));

        let err_value = insert_chart(
            &ctx,
            json!({
                "spreadsheetId": "sp_ch3",
                "chartType": "PIE",
                "dataRange": "B1:C10",
                "valueColumnIndex": i64::MAX
            }),
        )
        .await
        .expect_err("valueColumnIndex overflow fails");
        assert!(matches!(err_value, Error::User(_)));
        assert!(err_value.to_string().contains("valueColumnIndex"));
    }

    #[tokio::test]
    async fn delete_conditional_formatting_collapses_duplicate_indices() {
        let server = MockServer::start().await;
        mount_metadata(&server, "sp_dup").await;

        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_dup:batchUpdate"))
            .and(body_json(json!({
                "requests": [
                    { "deleteConditionalFormatRule": { "sheetId": 42, "index": 1 } }
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let out = delete_conditional_formatting(
            &ctx,
            json!({
                "spreadsheetId": "sp_dup",
                "sheetName": "Summary",
                "ruleIndices": [1, 1]
            }),
        )
        .await
        .expect("delete_conditional_formatting succeeds");
        assert_eq!(
            out,
            "Successfully deleted 1 conditional formatting rule(s) at indices: 1."
        );
    }

    #[tokio::test]
    async fn format_cells_and_insert_chart_handle_escaped_sheet_names_and_data_range_prefix() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/sheets/v4/spreadsheets/sp_special"))
            .and(query_param("includeGridData", "false"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "spreadsheetId": "sp_special",
                "sheets": [
                    { "properties": { "sheetId": 0, "title": "First" } },
                    { "properties": { "sheetId": 11, "title": "Q1's Data" } },
                    { "properties": { "sheetId": 22, "title": "Sales!2026" } }
                ]
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_special:batchUpdate"))
            .and(body_json(json!({
                "requests": [{
                    "repeatCell": {
                        "range": {
                            "sheetId": 11,
                            "startRowIndex": 0,
                            "endRowIndex": 2,
                            "startColumnIndex": 0,
                            "endColumnIndex": 2
                        },
                        "cell": { "userEnteredFormat": { "textFormat": { "bold": true } } },
                        "fields": "userEnteredFormat.textFormat.bold"
                    }
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        format_cells(
            &ctx,
            json!({
                "spreadsheetId": "sp_special",
                "range": "'Q1''s Data'!A1:B2",
                "bold": true
            }),
        )
        .await
        .expect("escaped quotes in format_cells");

        Mock::given(method("POST"))
            .and(path("/sheets/v4/spreadsheets/sp_special:batchUpdate"))
            .and(body_json(json!({
                "requests": [{
                    "addChart": {
                        "chart": {
                            "spec": {
                                "basicChart": {
                                    "chartType": "COLUMN",
                                    "stackedType": "NOT_STACKED",
                                    "legendPosition": "BOTTOM_LEGEND",
                                    "axis": [
                                        { "position": "BOTTOM_AXIS", "title": "" },
                                        { "position": "LEFT_AXIS", "title": "" }
                                    ],
                                    "domains": [{
                                        "domain": {
                                            "sourceRange": {
                                                "sources": [{
                                                    "sheetId": 22,
                                                    "startRowIndex": 0,
                                                    "endRowIndex": 10,
                                                    "startColumnIndex": 0,
                                                    "endColumnIndex": 1
                                                }]
                                            }
                                        },
                                        "reversed": false
                                    }],
                                    "series": [{
                                        "series": {
                                            "sourceRange": {
                                                "sources": [{
                                                    "sheetId": 22,
                                                    "startRowIndex": 0,
                                                    "endRowIndex": 10,
                                                    "startColumnIndex": 1,
                                                    "endColumnIndex": 2
                                                }]
                                            }
                                        },
                                        "targetAxis": "LEFT_AXIS"
                                    }],
                                    "headerCount": 1
                                }
                            },
                            "position": {
                                "overlayPosition": {
                                    "anchorCell": { "sheetId": 22, "rowIndex": 0, "columnIndex": 6 },
                                    "offsetXPixels": 0,
                                    "offsetYPixels": 0,
                                    "widthPixels": 600,
                                    "heightPixels": 400
                                }
                            }
                        }
                    }
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        insert_chart(
            &ctx,
            json!({
                "spreadsheetId": "sp_special",
                "chartType": "COLUMN",
                "dataRange": "'Sales!2026'!A1:B10"
            }),
        )
        .await
        .expect("insert_chart resolves sheetId from dataRange prefix");
    }
}
