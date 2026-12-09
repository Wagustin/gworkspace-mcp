use serde_json::Value;

const CODE_FONT_FAMILIES: &[&str] = &["Roboto Mono", "Courier New", "Consolas", "monospace"];

/// Converts a Google Docs API document JSON (or `{ body, lists }` / `{ documentTab }` subset)
/// into a Markdown string.
pub fn docs_to_markdown(doc: &Value) -> String {
    let body = doc
        .get("body")
        .or_else(|| doc.get("documentTab").and_then(|dt| dt.get("body")));
    let Some(content) = body
        .and_then(|b| b.get("content"))
        .and_then(Value::as_array)
    else {
        return String::new();
    };

    let lists = doc
        .get("lists")
        .or_else(|| doc.get("documentTab").and_then(|dt| dt.get("lists")));

    let mut markdown = String::new();
    for element in content {
        if let Some(paragraph) = element.get("paragraph").filter(|v| !v.is_null()) {
            markdown.push_str(&convert_paragraph(paragraph, lists));
        } else if let Some(table) = element.get("table").filter(|v| !v.is_null()) {
            markdown.push_str(&convert_table(table));
        } else if element.get("sectionBreak").is_some_and(|v| !v.is_null()) {
            markdown.push_str("\n---\n\n");
        }
    }

    markdown.trim().to_string()
}

fn convert_paragraph(paragraph: &Value, lists: Option<&Value>) -> String {
    let heading_level = get_heading_level(paragraph);
    let list_info = get_list_info(paragraph, lists);

    let elements = paragraph
        .get("elements")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let text = extract_formatted_text(elements);
    let trimmed = text.trim();

    if trimmed.is_empty() {
        return "\n".to_string();
    }

    if let Some(level) = heading_level {
        let hashes = "#".repeat(level.min(6));
        return format!("{hashes} {trimmed}\n\n");
    }

    if let Some(info) = list_info {
        let indent = "  ".repeat(info.nesting_level);
        let marker = if info.ordered { "1." } else { "-" };
        return format!("{indent}{marker} {trimmed}\n");
    }

    format!("{trimmed}\n\n")
}

fn get_heading_level(paragraph: &Value) -> Option<usize> {
    let style_type = paragraph
        .get("paragraphStyle")
        .and_then(|ps| ps.get("namedStyleType"))
        .and_then(Value::as_str)?;

    match style_type {
        "TITLE" => Some(1),
        "SUBTITLE" => Some(2),
        _ => {
            let rest = style_type.strip_prefix("HEADING_")?;
            if let [d @ b'1'..=b'9'] = rest.as_bytes() {
                Some((d - b'0') as usize)
            } else {
                None
            }
        }
    }
}

struct ListInfo {
    ordered: bool,
    nesting_level: usize,
}

fn get_list_info(paragraph: &Value, lists: Option<&Value>) -> Option<ListInfo> {
    let bullet = paragraph.get("bullet").filter(|v| !v.is_null())?;
    let nesting_level = bullet
        .get("nestingLevel")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let list_id = bullet.get("listId").and_then(Value::as_str).unwrap_or("");

    let ordered = (!list_id.is_empty())
        && lists
            .and_then(|l| l.get(list_id))
            .and_then(|entry| entry.get("listProperties"))
            .and_then(|props| props.get("nestingLevels"))
            .and_then(Value::as_array)
            .and_then(|levels| levels.get(nesting_level))
            .and_then(|level| level.get("glyphType"))
            .and_then(Value::as_str)
            .is_some_and(|gt| !gt.is_empty() && gt != "GLYPH_TYPE_UNSPECIFIED");

    Some(ListInfo {
        ordered,
        nesting_level,
    })
}

fn extract_formatted_text(elements: &[Value]) -> String {
    let mut result = String::new();
    for element in elements {
        if let Some(text_run) = element.get("textRun").filter(|v| !v.is_null()) {
            result.push_str(&convert_text_run(text_run));
        }
    }
    result
}

fn convert_text_run(text_run: &Value) -> String {
    let text = text_run
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(style) = text_run.get("textStyle").filter(|v| v.is_object()) else {
        return text.to_string();
    };

    if is_code_styled(style) {
        let trimmed = text.strip_suffix('\n').unwrap_or(text);
        if !trimmed.is_empty() {
            let nl = if text.ends_with('\n') { "\n" } else { "" };
            return format!("`{trimmed}`{nl}");
        }
        return text.to_string();
    }

    let (content, trailing_nl) = match text.strip_suffix('\n') {
        Some(c) => (c, "\n"),
        None => (text, ""),
    };
    if content.is_empty() {
        return text.to_string();
    }

    let mut formatted = content.to_string();
    let bold = style.get("bold").and_then(Value::as_bool).unwrap_or(false);
    let italic = style
        .get("italic")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if bold && italic {
        formatted = format!("***{formatted}***");
    } else if bold {
        formatted = format!("**{formatted}**");
    } else if italic {
        formatted = format!("*{formatted}*");
    }

    if style
        .get("strikethrough")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        formatted = format!("~~{formatted}~~");
    }

    let underline = style
        .get("underline")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_link = style.get("link").is_some_and(|v| !v.is_null());
    if underline && !has_link {
        formatted = format!("<u>{formatted}</u>");
    }

    if let Some(url) = style
        .get("link")
        .and_then(|l| l.get("url"))
        .and_then(Value::as_str)
        .filter(|u| !u.is_empty())
    {
        formatted = format!("[{formatted}]({url})");
    }

    formatted.push_str(trailing_nl);
    formatted
}

fn is_code_styled(style: &Value) -> bool {
    style
        .get("weightedFontFamily")
        .and_then(|wff| wff.get("fontFamily"))
        .and_then(Value::as_str)
        .is_some_and(|ff| CODE_FONT_FAMILIES.contains(&ff))
}

fn convert_table(table: &Value) -> String {
    let Some(rows) = table.get("tableRows").and_then(Value::as_array) else {
        return String::new();
    };
    if rows.is_empty() {
        return String::new();
    }

    if is_code_block_table(rows) {
        return convert_code_block_table(rows);
    }

    let mut markdown = String::from("\n");
    let mut is_first_row = true;
    for row in rows {
        let Some(cells) = row.get("tableCells").and_then(Value::as_array) else {
            continue;
        };
        let mut row_text = String::from("|");
        for cell in cells {
            let cell_text = extract_cell_text(cell);
            row_text.push(' ');
            row_text.push_str(&cell_text);
            row_text.push_str(" |");
        }
        markdown.push_str(&row_text);
        markdown.push('\n');

        if is_first_row {
            let mut separator = String::from("|");
            for _ in 0..cells.len() {
                separator.push_str(" --- |");
            }
            markdown.push_str(&separator);
            markdown.push('\n');
            is_first_row = false;
        }
    }

    markdown.push('\n');
    markdown
}

fn is_code_block_table(rows: &[Value]) -> bool {
    if rows.len() != 1 {
        return false;
    }
    let Some(cells) = rows[0].get("tableCells").and_then(Value::as_array) else {
        return false;
    };
    if cells.len() != 1 {
        return false;
    }
    let cell = &cells[0];

    if let Some(bg) = cell
        .get("tableCellStyle")
        .and_then(|s| s.get("backgroundColor"))
        .and_then(|c| c.get("color"))
        .and_then(|c| c.get("rgbColor"))
    {
        let r = bg.get("red").and_then(Value::as_f64).unwrap_or(0.0);
        let g = bg.get("green").and_then(Value::as_f64).unwrap_or(0.0);
        let b = bg.get("blue").and_then(Value::as_f64).unwrap_or(0.0);
        if r > 0.85 && g > 0.85 && b > 0.85 && r < 1.0 && g < 1.0 && b < 1.0 {
            return true;
        }
    }

    if let Some(content) = cell.get("content").and_then(Value::as_array) {
        for element in content {
            if let Some(pe_list) = element
                .get("paragraph")
                .and_then(|p| p.get("elements"))
                .and_then(Value::as_array)
            {
                for pe in pe_list {
                    if let Some(style) = pe.get("textRun").and_then(|tr| tr.get("textStyle")) {
                        if is_code_styled(style) {
                            return true;
                        }
                    }
                }
            }
        }
    }

    false
}

fn convert_code_block_table(rows: &[Value]) -> String {
    let cell = &rows[0]["tableCells"][0];
    let mut code_text = String::new();
    if let Some(content) = cell.get("content").and_then(Value::as_array) {
        for element in content {
            if let Some(pe_list) = element
                .get("paragraph")
                .and_then(|p| p.get("elements"))
                .and_then(Value::as_array)
            {
                for pe in pe_list {
                    if let Some(s) = pe
                        .get("textRun")
                        .and_then(|tr| tr.get("content"))
                        .and_then(Value::as_str)
                    {
                        code_text.push_str(s);
                    }
                }
            }
        }
    }
    if let Some(stripped) = code_text.strip_suffix('\n') {
        code_text = stripped.to_string();
    }
    format!("\n```\n{code_text}\n```\n\n")
}

fn extract_cell_text(cell: &Value) -> String {
    let mut text = String::new();
    let Some(content) = cell.get("content").and_then(Value::as_array) else {
        return text;
    };
    for element in content {
        if let Some(pe_list) = element
            .get("paragraph")
            .and_then(|p| p.get("elements"))
            .and_then(Value::as_array)
        {
            for pe in pe_list {
                if let Some(s) = pe
                    .get("textRun")
                    .and_then(|tr| tr.get("content"))
                    .and_then(Value::as_str)
                {
                    let cleaned = s.replace('\n', " ");
                    text.push_str(cleaned.trim());
                }
            }
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::docs_to_markdown;
    use serde_json::json;

    #[test]
    fn empty_or_missing_body() {
        assert_eq!(docs_to_markdown(&json!({})), "");
        assert_eq!(docs_to_markdown(&json!({"body": {}})), "");
        assert_eq!(docs_to_markdown(&json!({"body": {"content": []}})), "");
    }

    #[test]
    fn headings_and_inline_styles() {
        let doc = json!({
            "body": {
                "content": [
                    {
                        "paragraph": {
                            "paragraphStyle": { "namedStyleType": "TITLE" },
                            "elements": [{ "textRun": { "content": "Doc Title\n" } }]
                        }
                    },
                    {
                        "paragraph": {
                            "paragraphStyle": { "namedStyleType": "SUBTITLE" },
                            "elements": [{ "textRun": { "content": "Sub Title\n" } }]
                        }
                    },
                    {
                        "paragraph": {
                            "paragraphStyle": { "namedStyleType": "HEADING_3" },
                            "elements": [{ "textRun": { "content": "Section 3\n" } }]
                        }
                    },
                    {
                        "paragraph": {
                            "elements": [
                                { "textRun": { "content": "Hello ", "textStyle": {} } },
                                { "textRun": { "content": "bold", "textStyle": { "bold": true } } },
                                { "textRun": { "content": " ", "textStyle": {} } },
                                { "textRun": { "content": "italic", "textStyle": { "italic": true } } },
                                { "textRun": { "content": " ", "textStyle": {} } },
                                { "textRun": { "content": "both", "textStyle": { "bold": true, "italic": true } } },
                                { "textRun": { "content": " ", "textStyle": {} } },
                                { "textRun": { "content": "strike", "textStyle": { "strikethrough": true } } },
                                { "textRun": { "content": " ", "textStyle": {} } },
                                { "textRun": { "content": "under", "textStyle": { "underline": true } } },
                                { "textRun": { "content": " ", "textStyle": {} } },
                                {
                                    "textRun": {
                                        "content": "link",
                                        "textStyle": {
                                            "underline": true,
                                            "link": { "url": "https://example.com" }
                                        }
                                    }
                                },
                                { "textRun": { "content": " ", "textStyle": {} } },
                                {
                                    "textRun": {
                                        "content": "code()\n",
                                        "textStyle": {
                                            "weightedFontFamily": { "fontFamily": "Roboto Mono" }
                                        }
                                    }
                                }
                            ]
                        }
                    }
                ]
            }
        });

        let md = docs_to_markdown(&doc);
        assert_eq!(
            md,
            "# Doc Title\n\n## Sub Title\n\n### Section 3\n\nHello **bold** *italic* ***both*** ~~strike~~ <u>under</u> [link](https://example.com) `code()`"
        );
    }

    #[test]
    fn ordered_and_unordered_nested_lists_and_tab_lists() {
        let doc = json!({
            "lists": {
                "list-ord": {
                    "listProperties": {
                        "nestingLevels": [
                            { "glyphType": "DECIMAL" },
                            { "glyphType": "ALPHA" }
                        ]
                    }
                },
                "list-bul": {
                    "listProperties": {
                        "nestingLevels": [
                            { "glyphSymbol": "•" },
                            { "glyphType": "GLYPH_TYPE_UNSPECIFIED", "glyphSymbol": "◦" }
                        ]
                    }
                }
            },
            "body": {
                "content": [
                    {
                        "paragraph": {
                            "bullet": { "listId": "list-ord", "nestingLevel": 0 },
                            "elements": [{ "textRun": { "content": "First\n" } }]
                        }
                    },
                    {
                        "paragraph": {
                            "bullet": { "listId": "list-ord", "nestingLevel": 1 },
                            "elements": [{ "textRun": { "content": "Nested ordered\n" } }]
                        }
                    },
                    {
                        "paragraph": {
                            "bullet": { "listId": "list-bul", "nestingLevel": 0 },
                            "elements": [{ "textRun": { "content": "Bullet\n" } }]
                        }
                    },
                    {
                        "paragraph": {
                            "bullet": { "listId": "list-bul", "nestingLevel": 1 },
                            "elements": [{ "textRun": { "content": "Nested bullet\n" } }]
                        }
                    }
                ]
            }
        });

        let md = docs_to_markdown(&doc);
        assert_eq!(
            md,
            "1. First\n  1. Nested ordered\n- Bullet\n  - Nested bullet"
        );

        // Also supports documentTab wrapper directly
        let wrapped = json!({ "documentTab": doc });
        assert_eq!(docs_to_markdown(&wrapped), md);
    }

    #[test]
    fn tables_code_blocks_and_section_breaks() {
        let doc = json!({
            "body": {
                "content": [
                    {
                        "table": {
                            "tableRows": [
                                {
                                    "tableCells": [
                                        { "content": [{ "paragraph": { "elements": [{ "textRun": { "content": "A\n" } }] } }] },
                                        { "content": [{ "paragraph": { "elements": [{ "textRun": { "content": "B\n" } }] } }] }
                                    ]
                                },
                                {
                                    "tableCells": [
                                        { "content": [{ "paragraph": { "elements": [{ "textRun": { "content": "1\n" } }] } }] },
                                        { "content": [{ "paragraph": { "elements": [{ "textRun": { "content": "2\n" } }] } }] }
                                    ]
                                }
                            ]
                        }
                    },
                    { "sectionBreak": {} },
                    {
                        "table": {
                            "tableRows": [
                                {
                                    "tableCells": [
                                        {
                                            "tableCellStyle": {
                                                "backgroundColor": {
                                                    "color": {
                                                        "rgbColor": { "red": 0.95, "green": 0.95, "blue": 0.95 }
                                                    }
                                                }
                                            },
                                            "content": [
                                                { "paragraph": { "elements": [{ "textRun": { "content": "let x = 1;\n" } }] } }
                                            ]
                                        }
                                    ]
                                }
                            ]
                        }
                    }
                ]
            }
        });

        let md = docs_to_markdown(&doc);
        assert_eq!(
            md,
            "| A | B |\n| --- | --- |\n| 1 | 2 |\n\n\n---\n\n\n```\nlet x = 1;\n```"
        );
    }

    #[test]
    fn accents_emojis_cjk_preserved() {
        let doc = json!({
            "body": {
                "content": [
                    {
                        "paragraph": {
                            "paragraphStyle": { "namedStyleType": "HEADING_1" },
                            "elements": [{ "textRun": { "content": "Café 🚀 日本語\n" } }]
                        }
                    },
                    {
                        "paragraph": {
                            "elements": [
                                { "textRun": { "content": "áéíóú ", "textStyle": { "bold": true } } },
                                { "textRun": { "content": "🎉中文\n" } }
                            ]
                        }
                    }
                ]
            }
        });

        let md = docs_to_markdown(&doc);
        assert_eq!(md, "# Café 🚀 日本語\n\n**áéíóú **🎉中文");
    }
}
