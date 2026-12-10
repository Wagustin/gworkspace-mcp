use linkify::{LinkFinder, LinkKind};
use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, LinkType, Options, Parser, Tag, TagEnd};
use serde_json::{json, Map, Value};

use crate::docs_batch::{
    build_update_paragraph_style_request, build_update_text_style_request, ParagraphStyleOptions,
    TextStyleOptions,
};
use crate::error::{Error, Result};
use crate::util::{normalize_line_endings, u16len};

const MAX_DOC_INDEX: u32 = i32::MAX as u32;
const CODE_FONT_FAMILY: &str = "Roboto Mono";

fn checked_index_add(base: u32, delta: u32) -> Result<u32> {
    base.checked_add(delta)
        .filter(|&sum| sum <= MAX_DOC_INDEX)
        .ok_or_else(|| Error::User("Document index exceeds i32::MAX.".to_string()))
}
const CODE_TEXT_HEX: &str = "#188038";
const CODE_BACKGROUND_HEX: &str = "#F1F3F4";

const CELL_CONTENT_OFFSET: u32 = 4;
const EMPTY_1X1_TABLE_SIZE: u32 = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListType {
    Bullet,
    Ordered,
}

#[derive(Debug, Clone)]
struct ListState {
    list_type: ListType,
    level: u32,
}

#[derive(Debug, Clone)]
struct PendingListItem {
    start_index: u32,
    end_index: Option<u32>,
    bullet_preset: &'static str,
    task_prefix_processed: bool,
}

#[derive(Debug, Clone)]
enum FormatEntry {
    Bold,
    Italic,
    Strikethrough,
    Code,
    Link(String),
}

#[derive(Debug, Clone, Copy)]
enum FormatKind {
    Bold,
    Italic,
    Strikethrough,
    Link,
}

#[derive(Debug, Default, Clone)]
struct MergedFormatting {
    bold: Option<bool>,
    italic: Option<bool>,
    strikethrough: Option<bool>,
    code: bool,
    link: Option<String>,
}

impl MergedFormatting {
    fn has_any(&self) -> bool {
        self.bold == Some(true)
            || self.italic == Some(true)
            || self.strikethrough == Some(true)
            || self.code
            || self.link.is_some()
    }
}

#[derive(Debug, Clone)]
struct TextRange {
    start_index: u32,
    end_index: u32,
    formatting: MergedFormatting,
}

#[derive(Debug, Clone)]
struct ParagraphRange {
    start_index: u32,
    end_index: u32,
    named_style_type: String,
}

#[derive(Debug, Clone)]
struct IndexRange {
    start_index: u32,
    end_index: u32,
}

#[derive(Debug, Clone)]
struct CodeBlockRange {
    table_start_index: u32,
    text_start_index: u32,
    text_end_index: u32,
}

#[derive(Debug, Clone)]
struct CodeBlockBuffer {
    language: Option<String>,
    content: String,
}

#[derive(Debug, Clone)]
struct TableCell {
    text: String,
    is_header: bool,
    text_ranges: Vec<TextRange>,
}

#[derive(Debug, Default)]
struct TableState {
    rows: Vec<Vec<TableCell>>,
    current_row: Vec<TableCell>,
    in_header: bool,
    current_cell: Option<TableCell>,
}

struct MergedListRange {
    start_index: u32,
    end_index: u32,
    bullet_preset: &'static str,
}

struct Context {
    current_index: u32,
    insert_requests: Vec<Value>,
    format_requests: Vec<Value>,
    text_ranges: Vec<TextRange>,
    formatting_stack: Vec<FormatEntry>,
    list_stack: Vec<ListState>,
    paragraph_ranges: Vec<ParagraphRange>,
    normal_paragraph_ranges: Vec<IndexRange>,
    list_spacing_ranges: Vec<IndexRange>,
    pending_list_items: Vec<PendingListItem>,
    open_list_item_stack: Vec<usize>,
    hr_ranges: Vec<IndexRange>,
    code_block_ranges: Vec<CodeBlockRange>,
    current_heading_level: Option<u8>,
    current_paragraph_start: Option<u32>,
    table_state: Option<TableState>,
    in_table_cell: bool,
    code_block: Option<CodeBlockBuffer>,
    pending_text: String,
    link_depth: usize,
    image_depth: usize,
    tab_id: Option<String>,
    title_consumed: bool,
    first_heading_as_title: bool,
}

impl Context {
    fn new(start_index: u32, tab_id: Option<&str>, first_heading_as_title: bool) -> Self {
        Self {
            current_index: start_index,
            insert_requests: Vec::new(),
            format_requests: Vec::new(),
            text_ranges: Vec::new(),
            formatting_stack: Vec::new(),
            list_stack: Vec::new(),
            paragraph_ranges: Vec::new(),
            normal_paragraph_ranges: Vec::new(),
            list_spacing_ranges: Vec::new(),
            pending_list_items: Vec::new(),
            open_list_item_stack: Vec::new(),
            hr_ranges: Vec::new(),
            code_block_ranges: Vec::new(),
            current_heading_level: None,
            current_paragraph_start: None,
            table_state: None,
            in_table_cell: false,
            code_block: None,
            pending_text: String::new(),
            link_depth: 0,
            image_depth: 0,
            tab_id: tab_id.filter(|s| !s.is_empty()).map(str::to_string),
            title_consumed: false,
            first_heading_as_title,
        }
    }
}

/// Converts a markdown string into Google Docs `batchUpdate` requests (insertions
/// followed by formatting), using UTF-16 code units for all document indices.
pub fn markdown_to_requests(
    markdown: &str,
    start_index: u32,
    tab_id: Option<&str>,
    first_heading_as_title: bool,
) -> Result<Vec<Value>> {
    if start_index > MAX_DOC_INDEX {
        return Err(Error::User(format!(
            "start_index {start_index} exceeds i32::MAX ({MAX_DOC_INDEX})."
        )));
    }
    if markdown.trim().is_empty() {
        return Ok(Vec::new());
    }

    let normalized_md = normalize_line_endings(markdown);

    let options = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH;
    let parser = Parser::new_ext(&normalized_md, options);
    let mut ctx = Context::new(start_index, tab_id, first_heading_as_title);

    for event in parser {
        match event {
            Event::Text(text) | Event::InlineHtml(text) | Event::Html(text) => {
                if let Some(cb) = ctx.code_block.as_mut() {
                    cb.content.push_str(&text);
                } else if ctx.image_depth == 0 {
                    ctx.pending_text.push_str(&text);
                }
            }
            Event::Code(code) => {
                flush_pending_text(&mut ctx)?;
                if ctx.image_depth == 0 {
                    if !ctx.in_table_cell {
                        if let Some(item_idx) = ctx.open_list_item_stack.last().copied() {
                            ctx.pending_list_items[item_idx].task_prefix_processed = true;
                        }
                    }
                    ctx.formatting_stack.push(FormatEntry::Code);
                    emit_text_segment(&code, &mut ctx)?;
                    pop_code_formatting(&mut ctx);
                }
            }
            Event::SoftBreak => {
                flush_pending_text(&mut ctx)?;
                if ctx.image_depth == 0 {
                    if ctx.in_table_cell {
                        push_cell_char(&mut ctx, ' ');
                    } else {
                        insert_text(" ", &mut ctx)?;
                    }
                }
            }
            Event::HardBreak => {
                flush_pending_text(&mut ctx)?;
                if ctx.image_depth == 0 {
                    if ctx.in_table_cell {
                        push_cell_char(&mut ctx, '\n');
                    } else {
                        insert_text("\n", &mut ctx)?;
                    }
                }
            }
            Event::Rule => {
                flush_pending_text(&mut ctx)?;
                handle_horizontal_rule(&mut ctx)?;
            }
            Event::Start(tag) => {
                flush_pending_text(&mut ctx)?;
                handle_start_tag(tag, &mut ctx)?;
            }
            Event::End(tag_end) => {
                flush_pending_text(&mut ctx)?;
                handle_end_tag(tag_end, &mut ctx)?;
            }
            Event::TaskListMarker(_)
            | Event::FootnoteReference(_)
            | Event::InlineMath(_)
            | Event::DisplayMath(_) => {
                flush_pending_text(&mut ctx)?;
            }
        }
    }

    flush_pending_text(&mut ctx)?;
    finalize_formatting(&mut ctx)?;

    let mut requests = ctx.insert_requests;
    requests.extend(ctx.format_requests);
    Ok(requests)
}

fn heading_level_num(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

fn handle_start_tag(tag: Tag<'_>, ctx: &mut Context) -> Result<()> {
    match tag {
        Tag::Heading { level, .. } => {
            ctx.current_heading_level = Some(heading_level_num(level));
            ctx.current_paragraph_start = Some(ctx.current_index);
        }
        Tag::Paragraph | Tag::HtmlBlock => {
            if !ctx.in_table_cell && ctx.list_stack.is_empty() {
                ctx.current_paragraph_start = Some(ctx.current_index);
            }
        }
        Tag::CodeBlock(kind) => {
            let language = match kind {
                CodeBlockKind::Fenced(info) => {
                    let trimmed = info.trim();
                    if trimmed.is_empty() {
                        None
                    } else {
                        Some(trimmed.to_string())
                    }
                }
                CodeBlockKind::Indented => None,
            };
            ctx.code_block = Some(CodeBlockBuffer {
                language,
                content: String::new(),
            });
        }
        Tag::List(start) => {
            if let Some(parent_idx) = ctx.open_list_item_stack.last().copied() {
                if !last_insert_ends_with_newline(ctx) {
                    let item = &mut ctx.pending_list_items[parent_idx];
                    if item.end_index.is_none() && ctx.current_index > item.start_index {
                        item.end_index = Some(ctx.current_index);
                    }
                    insert_text("\n", ctx)?;
                }
            }
            let list_type = if start.is_some() {
                ListType::Ordered
            } else {
                ListType::Bullet
            };
            let level = u32::try_from(ctx.list_stack.len()).unwrap_or(u32::MAX);
            ctx.list_stack.push(ListState { list_type, level });
        }
        Tag::Item => {
            handle_list_item_open(ctx)?;
        }
        Tag::Table(_) => {
            ctx.table_state = Some(TableState::default());
        }
        Tag::TableHead => {
            if let Some(ts) = ctx.table_state.as_mut() {
                ts.in_header = true;
                ts.current_row.clear();
            }
        }
        Tag::TableRow => {
            if let Some(ts) = ctx.table_state.as_mut() {
                ts.current_row.clear();
            }
        }
        Tag::TableCell => {
            if let Some(ts) = ctx.table_state.as_mut() {
                let is_header = ts.in_header;
                ts.current_cell = Some(TableCell {
                    text: String::new(),
                    is_header,
                    text_ranges: Vec::new(),
                });
                ctx.in_table_cell = true;
            }
        }
        Tag::Emphasis => {
            ctx.formatting_stack.push(FormatEntry::Italic);
        }
        Tag::Strong => {
            ctx.formatting_stack.push(FormatEntry::Bold);
        }
        Tag::Strikethrough => {
            ctx.formatting_stack.push(FormatEntry::Strikethrough);
        }
        Tag::Link {
            link_type,
            dest_url,
            ..
        } => {
            ctx.link_depth += 1;
            if !dest_url.is_empty() {
                let url = if link_type == LinkType::Email
                    && !dest_url.to_ascii_lowercase().starts_with("mailto:")
                {
                    format!("mailto:{dest_url}")
                } else {
                    dest_url.into_string()
                };
                ctx.formatting_stack.push(FormatEntry::Link(url));
            }
        }
        Tag::Image { .. } => {
            ctx.image_depth += 1;
        }
        Tag::BlockQuote(_)
        | Tag::FootnoteDefinition(_)
        | Tag::DefinitionList
        | Tag::DefinitionListTitle
        | Tag::DefinitionListDefinition
        | Tag::MetadataBlock(_) => {}
    }
    Ok(())
}

fn handle_end_tag(tag_end: TagEnd, ctx: &mut Context) -> Result<()> {
    match tag_end {
        TagEnd::Heading(_) => {
            handle_heading_close(ctx)?;
        }
        TagEnd::Paragraph | TagEnd::HtmlBlock => {
            if !ctx.in_table_cell {
                handle_paragraph_close(ctx)?;
            }
        }
        TagEnd::CodeBlock => {
            if let Some(cb) = ctx.code_block.take() {
                handle_code_block(&cb.content, cb.language.as_deref(), ctx)?;
            }
        }
        TagEnd::List(_) => {
            handle_list_close(ctx);
        }
        TagEnd::Item => {
            handle_list_item_close(ctx)?;
        }
        TagEnd::Table => {
            if let Some(ts) = ctx.table_state.take() {
                handle_table_close(&ts, ctx)?;
            }
            ctx.in_table_cell = false;
        }
        TagEnd::TableHead => {
            if let Some(ts) = ctx.table_state.as_mut() {
                ts.in_header = false;
                if !ts.current_row.is_empty() {
                    let row = std::mem::take(&mut ts.current_row);
                    ts.rows.push(row);
                }
            }
        }
        TagEnd::TableRow => {
            if let Some(ts) = ctx.table_state.as_mut() {
                if !ts.current_row.is_empty() {
                    let row = std::mem::take(&mut ts.current_row);
                    ts.rows.push(row);
                }
            }
        }
        TagEnd::TableCell => {
            if let Some(ts) = ctx.table_state.as_mut() {
                if let Some(cell) = ts.current_cell.take() {
                    ts.current_row.push(cell);
                }
            }
            ctx.in_table_cell = false;
        }
        TagEnd::Emphasis => {
            pop_formatting(ctx, FormatKind::Italic);
        }
        TagEnd::Strong => {
            pop_formatting(ctx, FormatKind::Bold);
        }
        TagEnd::Strikethrough => {
            pop_formatting(ctx, FormatKind::Strikethrough);
        }
        TagEnd::Link => {
            ctx.link_depth = ctx.link_depth.saturating_sub(1);
            pop_formatting(ctx, FormatKind::Link);
        }
        TagEnd::Image => {
            ctx.image_depth = ctx.image_depth.saturating_sub(1);
        }
        TagEnd::BlockQuote(_)
        | TagEnd::FootnoteDefinition
        | TagEnd::DefinitionList
        | TagEnd::DefinitionListTitle
        | TagEnd::DefinitionListDefinition
        | TagEnd::MetadataBlock(_) => {}
    }
    Ok(())
}

fn handle_heading_close(ctx: &mut Context) -> Result<()> {
    if let (Some(level), Some(start)) = (
        ctx.current_heading_level.take(),
        ctx.current_paragraph_start.take(),
    ) {
        if ctx.current_index > start {
            let use_title = ctx.first_heading_as_title && !ctx.title_consumed && level == 1;
            if use_title {
                ctx.title_consumed = true;
            }
            let named_style_type = if use_title {
                "TITLE".to_string()
            } else {
                format!("HEADING_{level}")
            };
            ctx.paragraph_ranges.push(ParagraphRange {
                start_index: start,
                end_index: ctx.current_index,
                named_style_type,
            });
        }
        insert_text("\n", ctx)?;
    }
    Ok(())
}

fn handle_horizontal_rule(ctx: &mut Context) -> Result<()> {
    if !last_insert_ends_with_newline(ctx) {
        insert_text("\n", ctx)?;
    }
    let start = ctx.current_index;
    insert_text("\n", ctx)?;
    ctx.hr_ranges.push(IndexRange {
        start_index: start,
        end_index: ctx.current_index,
    });
    Ok(())
}

fn handle_paragraph_close(ctx: &mut Context) -> Result<()> {
    let paragraph_start = ctx.current_paragraph_start.take();
    if paragraph_start.is_some_and(|start| ctx.current_index <= start) {
        return Ok(());
    }
    if !last_insert_ends_with_newline(ctx) {
        insert_text("\n", ctx)?;
    }
    if let Some(item_idx) = ctx.open_list_item_stack.last().copied() {
        let ends_nl = last_insert_ends_with_newline(ctx);
        let item = &mut ctx.pending_list_items[item_idx];
        let paragraph_end_index = if ends_nl {
            ctx.current_index.saturating_sub(1)
        } else {
            ctx.current_index
        };
        if paragraph_end_index > item.start_index {
            item.end_index = Some(paragraph_end_index);
        }
    }
    if let Some(start) = paragraph_start {
        if ctx.list_stack.is_empty() && ctx.current_index > start {
            ctx.normal_paragraph_ranges.push(IndexRange {
                start_index: start,
                end_index: ctx.current_index,
            });
        }
    }
    Ok(())
}

fn handle_list_item_open(ctx: &mut Context) -> Result<()> {
    let Some(current_list) = ctx.list_stack.last().cloned() else {
        return Err(Error::User(
            "List item found outside of list context".to_string(),
        ));
    };
    let item_start = ctx.current_index;
    if current_list.level > 0 {
        let tabs = "\t".repeat(current_list.level as usize);
        insert_text(&tabs, ctx)?;
    }
    let bullet_preset = match current_list.list_type {
        ListType::Ordered => "NUMBERED_DECIMAL_ALPHA_ROMAN",
        ListType::Bullet => "BULLET_DISC_CIRCLE_SQUARE",
    };
    let list_item = PendingListItem {
        start_index: item_start,
        end_index: None,
        bullet_preset,
        task_prefix_processed: false,
    };
    ctx.pending_list_items.push(list_item);
    ctx.open_list_item_stack
        .push(ctx.pending_list_items.len() - 1);
    Ok(())
}

fn handle_list_item_close(ctx: &mut Context) -> Result<()> {
    let Some(open_index) = ctx.open_list_item_stack.pop() else {
        return Ok(());
    };
    let ends_nl = last_insert_ends_with_newline(ctx);
    let current_index = ctx.current_index;
    let item = &mut ctx.pending_list_items[open_index];
    if item.end_index.is_none() {
        let computed_end = if ends_nl {
            current_index.saturating_sub(1)
        } else {
            current_index
        };
        if computed_end > item.start_index {
            item.end_index = Some(computed_end);
        }
    }
    if !ends_nl {
        insert_text("\n", ctx)?;
    }
    Ok(())
}

fn handle_list_close(ctx: &mut Context) {
    ctx.list_stack.pop();
    if ctx.list_stack.is_empty() {
        for item in ctx.pending_list_items.iter().rev() {
            if let Some(end_index) = item.end_index {
                if end_index > item.start_index {
                    ctx.list_spacing_ranges.push(IndexRange {
                        start_index: item.start_index,
                        end_index,
                    });
                    break;
                }
            }
        }
    }
}

fn strip_task_prefix(text: &str) -> Option<&str> {
    let rest = text
        .strip_prefix("[ ]")
        .or_else(|| text.strip_prefix("[x]"))
        .or_else(|| text.strip_prefix("[X]"))?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    Some(rest.trim_start())
}

fn flush_pending_text(ctx: &mut Context) -> Result<()> {
    if ctx.pending_text.is_empty() {
        return Ok(());
    }
    let raw = std::mem::take(&mut ctx.pending_text);
    let mut text = raw.as_str();

    if !ctx.in_table_cell {
        if let Some(item_idx) = ctx.open_list_item_stack.last().copied() {
            let item = &mut ctx.pending_list_items[item_idx];
            if !item.task_prefix_processed {
                item.task_prefix_processed = true;
                if let Some(rest) = strip_task_prefix(text) {
                    item.bullet_preset = "BULLET_CHECKBOX";
                    text = rest;
                    if text.is_empty() {
                        return Ok(());
                    }
                }
            }
        }
    }

    if ctx.link_depth > 0 {
        emit_text_segment(text, ctx)?;
        return Ok(());
    }

    let mut finder = LinkFinder::new();
    finder.url_must_have_scheme(false);
    let mut last_end = 0usize;
    let mut found_any = false;

    for link in finder.links(text) {
        found_any = true;
        if link.start() > last_end {
            emit_text_segment(&text[last_end..link.start()], ctx)?;
        }
        let matched = link.as_str();
        let href = match link.kind() {
            LinkKind::Url => {
                if matched.contains("://") {
                    matched.to_string()
                } else {
                    format!("http://{matched}")
                }
            }
            LinkKind::Email => format!("mailto:{matched}"),
            _ => matched.to_string(),
        };
        ctx.formatting_stack.push(FormatEntry::Link(href));
        emit_text_segment(matched, ctx)?;
        pop_formatting(ctx, FormatKind::Link);
        last_end = link.end();
    }

    if !found_any {
        emit_text_segment(text, ctx)?;
    } else {
        let tail = &text[last_end..];
        if !tail.is_empty() {
            emit_text_segment(tail, ctx)?;
        }
    }
    Ok(())
}

fn emit_text_segment(text: &str, ctx: &mut Context) -> Result<()> {
    if text.is_empty() {
        return Ok(());
    }

    if ctx.in_table_cell {
        if let Some(ts) = ctx.table_state.as_mut() {
            if let Some(cell) = ts.current_cell.as_mut() {
                let start_index = u16len(&cell.text);
                cell.text.push_str(text);
                let end_index = u16len(&cell.text);
                let formatting = merge_formatting_stack(&ctx.formatting_stack);
                if formatting.has_any() {
                    cell.text_ranges.push(TextRange {
                        start_index,
                        end_index,
                        formatting,
                    });
                }
            }
        }
        return Ok(());
    }

    let start_index = ctx.current_index;
    let end_index = checked_index_add(start_index, u16len(text))?;
    insert_text(text, ctx)?;
    let formatting = merge_formatting_stack(&ctx.formatting_stack);
    if formatting.has_any() {
        ctx.text_ranges.push(TextRange {
            start_index,
            end_index,
            formatting,
        });
    }
    Ok(())
}

fn handle_code_block(raw_content: &str, _language: Option<&str>, ctx: &mut Context) -> Result<()> {
    let normalized = raw_content.strip_suffix('\n').unwrap_or(raw_content);
    if !ctx.insert_requests.is_empty() && !last_insert_ends_with_newline(ctx) {
        insert_text("\n", ctx)?;
    }

    let table_start_index = ctx.current_index;
    let table_location = location_value(table_start_index, ctx.tab_id.as_deref());
    ctx.insert_requests.push(json!({
        "insertTable": {
            "location": table_location,
            "rows": 1,
            "columns": 1,
        }
    }));

    let cell_content_index = checked_index_add(table_start_index, CELL_CONTENT_OFFSET)?;
    let text_length = u16len(normalized);
    let text_end_index = checked_index_add(cell_content_index, text_length)?;
    let next_index = checked_index_add(
        checked_index_add(table_start_index, EMPTY_1X1_TABLE_SIZE)?,
        text_length,
    )?;
    if text_length > 0 {
        let cell_location = location_value(cell_content_index, ctx.tab_id.as_deref());
        ctx.insert_requests.push(json!({
            "insertText": {
                "location": cell_location,
                "text": normalized,
            }
        }));
    }

    ctx.code_block_ranges.push(CodeBlockRange {
        table_start_index,
        text_start_index: cell_content_index,
        text_end_index,
    });

    ctx.current_index = next_index;
    insert_text("\n", ctx)?;
    Ok(())
}

fn handle_table_close(table_state: &TableState, ctx: &mut Context) -> Result<()> {
    let rows = &table_state.rows;
    if rows.is_empty() {
        return Ok(());
    }
    let num_rows = u32::try_from(rows.len())
        .map_err(|_| Error::User("Table row count exceeds u32 range.".to_string()))?;
    let num_cols_usize = rows.iter().map(Vec::len).max().unwrap_or(0);
    if num_cols_usize == 0 {
        return Ok(());
    }
    let num_cols = u32::try_from(num_cols_usize)
        .map_err(|_| Error::User("Table column count exceeds u32 range.".to_string()))?;
    let row_stride = num_cols
        .checked_mul(2)
        .and_then(|v| v.checked_add(1))
        .ok_or_else(|| Error::User("Document index exceeds i32::MAX.".to_string()))?;

    if !last_insert_ends_with_newline(ctx) {
        insert_text("\n", ctx)?;
    }

    let table_start_index = ctx.current_index;
    let table_location = location_value(table_start_index, ctx.tab_id.as_deref());
    ctx.insert_requests.push(json!({
        "insertTable": {
            "location": table_location,
            "rows": num_rows,
            "columns": num_cols,
        }
    }));

    let tab_id = ctx.tab_id.as_deref();
    let mut cumulative_text_length = 0u32;

    for (r_idx, row) in rows.iter().enumerate() {
        let r = u32::try_from(r_idx)
            .map_err(|_| Error::User("Table row index exceeds u32 range.".to_string()))?;
        let row_offset = r
            .checked_mul(row_stride)
            .and_then(|v| v.checked_add(4))
            .ok_or_else(|| Error::User("Document index exceeds i32::MAX.".to_string()))?;
        for c_idx in 0..num_cols_usize {
            let Some(cell) = row.get(c_idx) else {
                continue;
            };
            if cell.text.is_empty() {
                continue;
            }
            let c = u32::try_from(c_idx)
                .map_err(|_| Error::User("Table column index exceeds u32 range.".to_string()))?;
            let cell_offset = c
                .checked_mul(2)
                .and_then(|v| row_offset.checked_add(v))
                .ok_or_else(|| Error::User("Document index exceeds i32::MAX.".to_string()))?;
            let base_cell_index = checked_index_add(table_start_index, cell_offset)?;
            let adjusted_index = checked_index_add(base_cell_index, cumulative_text_length)?;
            let cell_location = location_value(adjusted_index, tab_id);

            ctx.insert_requests.push(json!({
                "insertText": {
                    "location": cell_location,
                    "text": cell.text,
                }
            }));

            for range in &cell.text_ranges {
                let abs_start = checked_index_add(adjusted_index, range.start_index)?;
                let abs_end = checked_index_add(adjusted_index, range.end_index)?;
                push_text_style_requests(
                    abs_start,
                    abs_end,
                    &range.formatting,
                    tab_id,
                    &mut ctx.format_requests,
                )?;
            }

            let cell_u16_len = u16len(&cell.text);
            if cell.is_header && cell_u16_len > 0 {
                let header_end = checked_index_add(adjusted_index, cell_u16_len)?;
                if let Some(header_req) = build_update_text_style_request(
                    adjusted_index,
                    header_end,
                    &TextStyleOptions {
                        bold: Some(true),
                        ..Default::default()
                    },
                    tab_id,
                )? {
                    ctx.format_requests.push(header_req.request);
                }
            }

            cumulative_text_length = checked_index_add(cumulative_text_length, cell_u16_len)?;
        }
    }

    let empty_table_size = num_rows
        .checked_mul(row_stride)
        .and_then(|v| v.checked_add(3))
        .ok_or_else(|| Error::User("Document index exceeds i32::MAX.".to_string()))?;
    let table_end = checked_index_add(table_start_index, empty_table_size)?;
    ctx.current_index = checked_index_add(table_end, cumulative_text_length)?;
    insert_text("\n", ctx)?;
    Ok(())
}

fn location_value(index: u32, tab_id: Option<&str>) -> Value {
    let mut loc = Map::new();
    loc.insert("index".to_string(), json!(index));
    if let Some(id) = tab_id {
        loc.insert("tabId".to_string(), json!(id));
    }
    Value::Object(loc)
}

fn range_value(start_index: u32, end_index: u32, tab_id: Option<&str>) -> Value {
    let mut range = Map::new();
    range.insert("startIndex".to_string(), json!(start_index));
    range.insert("endIndex".to_string(), json!(end_index));
    if let Some(id) = tab_id {
        range.insert("tabId".to_string(), json!(id));
    }
    Value::Object(range)
}

fn insert_text(text: &str, ctx: &mut Context) -> Result<()> {
    let next_index = checked_index_add(ctx.current_index, u16len(text))?;
    let location = location_value(ctx.current_index, ctx.tab_id.as_deref());
    ctx.insert_requests.push(json!({
        "insertText": {
            "location": location,
            "text": text,
        }
    }));
    ctx.current_index = next_index;
    Ok(())
}

fn merge_formatting_stack(stack: &[FormatEntry]) -> MergedFormatting {
    let mut merged = MergedFormatting::default();
    for entry in stack {
        match entry {
            FormatEntry::Bold => merged.bold = Some(true),
            FormatEntry::Italic => merged.italic = Some(true),
            FormatEntry::Strikethrough => merged.strikethrough = Some(true),
            FormatEntry::Code => merged.code = true,
            FormatEntry::Link(url) => merged.link = Some(url.clone()),
        }
    }
    merged
}

fn pop_formatting(ctx: &mut Context, kind: FormatKind) {
    let pos = ctx.formatting_stack.iter().rposition(|entry| match kind {
        FormatKind::Bold => matches!(entry, FormatEntry::Bold),
        FormatKind::Italic => matches!(entry, FormatEntry::Italic),
        FormatKind::Strikethrough => matches!(entry, FormatEntry::Strikethrough),
        FormatKind::Link => matches!(entry, FormatEntry::Link(_)),
    });
    if let Some(idx) = pos {
        ctx.formatting_stack.remove(idx);
    }
}

fn push_cell_char(ctx: &mut Context, ch: char) {
    if let Some(ts) = ctx.table_state.as_mut() {
        if let Some(cell) = ts.current_cell.as_mut() {
            cell.text.push(ch);
        }
    }
}

fn pop_code_formatting(ctx: &mut Context) {
    let pos = ctx
        .formatting_stack
        .iter()
        .rposition(|entry| matches!(entry, FormatEntry::Code));
    if let Some(idx) = pos {
        ctx.formatting_stack.remove(idx);
    }
}

fn push_text_style_requests(
    start_index: u32,
    end_index: u32,
    formatting: &MergedFormatting,
    tab_id: Option<&str>,
    out: &mut Vec<Value>,
) -> Result<()> {
    if formatting.bold == Some(true)
        || formatting.italic == Some(true)
        || formatting.strikethrough == Some(true)
        || formatting.code
    {
        let opts = TextStyleOptions {
            bold: formatting.bold,
            italic: formatting.italic,
            strikethrough: formatting.strikethrough,
            font_family: formatting.code.then_some(CODE_FONT_FAMILY),
            foreground_color: formatting.code.then_some(CODE_TEXT_HEX),
            background_color: formatting.code.then_some(CODE_BACKGROUND_HEX),
            ..Default::default()
        };
        if let Some(req) = build_update_text_style_request(start_index, end_index, &opts, tab_id)? {
            out.push(req.request);
        }
    }

    if let Some(ref url) = formatting.link {
        let opts = TextStyleOptions {
            link_url: Some(url),
            ..Default::default()
        };
        if let Some(req) = build_update_text_style_request(start_index, end_index, &opts, tab_id)? {
            out.push(req.request);
        }
    }

    Ok(())
}

fn finalize_formatting(ctx: &mut Context) -> Result<()> {
    let tab_id = ctx.tab_id.as_deref();

    for range in &ctx.text_ranges {
        push_text_style_requests(
            range.start_index,
            range.end_index,
            &range.formatting,
            tab_id,
            &mut ctx.format_requests,
        )?;
    }

    for para in &ctx.paragraph_ranges {
        if para.end_index <= para.start_index {
            continue;
        }
        let opts = ParagraphStyleOptions {
            named_style_type: Some(&para.named_style_type),
            ..Default::default()
        };
        if let Some(req) =
            build_update_paragraph_style_request(para.start_index, para.end_index, &opts, tab_id)
        {
            ctx.format_requests.push(req.request);
        }
    }

    for normal in &ctx.normal_paragraph_ranges {
        if normal.end_index <= normal.start_index {
            continue;
        }
        let range = range_value(normal.start_index, normal.end_index, tab_id);
        ctx.format_requests.push(json!({
            "updateParagraphStyle": {
                "range": range,
                "paragraphStyle": {
                    "spaceBelow": { "magnitude": 8, "unit": "PT" },
                },
                "fields": "spaceBelow",
            }
        }));
    }

    for list_range in &ctx.list_spacing_ranges {
        if list_range.end_index <= list_range.start_index {
            continue;
        }
        let range = range_value(list_range.start_index, list_range.end_index, tab_id);
        ctx.format_requests.push(json!({
            "updateParagraphStyle": {
                "range": range,
                "paragraphStyle": {
                    "spaceBelow": { "magnitude": 8, "unit": "PT" },
                },
                "fields": "spaceBelow",
            }
        }));
    }

    let border_style = json!({
        "color": { "color": { "rgbColor": { "red": 0.855, "green": 0.863, "blue": 0.878 } } },
        "width": { "magnitude": 0.5, "unit": "PT" },
        "dashStyle": "SOLID",
    });

    for cb in &ctx.code_block_ranges {
        if cb.text_end_index > cb.text_start_index {
            let opts = TextStyleOptions {
                font_family: Some(CODE_FONT_FAMILY),
                ..Default::default()
            };
            if let Some(req) = build_update_text_style_request(
                cb.text_start_index,
                cb.text_end_index,
                &opts,
                tab_id,
            )? {
                ctx.format_requests.push(req.request);
            }
        }

        let table_start_loc = checked_index_add(cb.table_start_index, 1)?;
        let table_start_location = location_value(table_start_loc, tab_id);
        ctx.format_requests.push(json!({
            "updateTableCellStyle": {
                "tableRange": {
                    "tableCellLocation": {
                        "tableStartLocation": table_start_location,
                        "rowIndex": 0,
                        "columnIndex": 0,
                    },
                    "rowSpan": 1,
                    "columnSpan": 1,
                },
                "tableCellStyle": {
                    "backgroundColor": { "color": { "rgbColor": { "red": 0.937, "green": 0.945, "blue": 0.953 } } },
                    "paddingTop": { "magnitude": 8, "unit": "PT" },
                    "paddingBottom": { "magnitude": 8, "unit": "PT" },
                    "paddingLeft": { "magnitude": 12, "unit": "PT" },
                    "paddingRight": { "magnitude": 12, "unit": "PT" },
                    "borderTop": border_style,
                    "borderBottom": border_style,
                    "borderLeft": border_style,
                    "borderRight": border_style,
                },
                "fields": "backgroundColor,paddingTop,paddingBottom,paddingLeft,paddingRight,borderTop,borderBottom,borderLeft,borderRight",
            }
        }));
    }

    for hr in &ctx.hr_ranges {
        let range = range_value(hr.start_index, hr.end_index, tab_id);
        ctx.format_requests.push(json!({
            "updateParagraphStyle": {
                "range": range,
                "paragraphStyle": {
                    "borderBottom": {
                        "color": {
                            "color": { "rgbColor": { "red": 0.75, "green": 0.75, "blue": 0.75 } },
                        },
                        "width": { "magnitude": 1, "unit": "PT" },
                        "padding": { "magnitude": 6, "unit": "PT" },
                        "dashStyle": "SOLID",
                    },
                },
                "fields": "borderBottom",
            }
        }));
    }

    let mut valid_items: Vec<&PendingListItem> = ctx
        .pending_list_items
        .iter()
        .filter(|item| item.end_index.is_some_and(|e| e > item.start_index))
        .collect();
    valid_items.sort_by_key(|item| item.start_index);

    let mut merged: Vec<MergedListRange> = Vec::new();
    for item in valid_items {
        let item_end = item.end_index.unwrap_or(item.start_index);
        if let Some(last) = merged.last_mut() {
            if last.bullet_preset == item.bullet_preset
                && item.start_index <= last.end_index.saturating_add(1)
            {
                last.end_index = last.end_index.max(item_end);
                continue;
            }
        }
        merged.push(MergedListRange {
            start_index: item.start_index,
            end_index: item_end,
            bullet_preset: item.bullet_preset,
        });
    }

    // Apply bottom-to-top to avoid index shifts from tab consumption.
    merged.sort_by_key(|m| std::cmp::Reverse(m.start_index));
    for m in merged {
        let range = range_value(m.start_index, m.end_index, tab_id);
        ctx.format_requests.push(json!({
            "createParagraphBullets": {
                "range": range,
                "bulletPreset": m.bullet_preset,
            }
        }));
    }

    Ok(())
}

fn last_insert_ends_with_newline(ctx: &Context) -> bool {
    ctx.insert_requests
        .last()
        .and_then(|req| req.get("insertText"))
        .and_then(|it| it.get("text"))
        .and_then(Value::as_str)
        .is_some_and(|t| t.ends_with('\n'))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn sample_01_empty_and_whitespace_return_empty() {
        assert_eq!(
            markdown_to_requests("", 1, None, true).expect("ok"),
            Vec::<Value>::new()
        );
        assert_eq!(
            markdown_to_requests("   \n\t  ", 1, None, false).expect("ok"),
            Vec::<Value>::new()
        );
    }

    #[test]
    fn sample_02_headings_and_first_heading_as_title() {
        let reqs = markdown_to_requests("# Doc Title\n\n## Subtitle\n\n# Second H1", 1, None, true)
            .expect("ok");
        assert_eq!(
            reqs,
            vec![
                json!({ "insertText": { "location": { "index": 1 }, "text": "Doc Title" } }),
                json!({ "insertText": { "location": { "index": 10 }, "text": "\n" } }),
                json!({ "insertText": { "location": { "index": 11 }, "text": "Subtitle" } }),
                json!({ "insertText": { "location": { "index": 19 }, "text": "\n" } }),
                json!({ "insertText": { "location": { "index": 20 }, "text": "Second H1" } }),
                json!({ "insertText": { "location": { "index": 29 }, "text": "\n" } }),
                json!({
                    "updateParagraphStyle": {
                        "range": { "startIndex": 1, "endIndex": 10 },
                        "paragraphStyle": { "namedStyleType": "TITLE" },
                        "fields": "namedStyleType"
                    }
                }),
                json!({
                    "updateParagraphStyle": {
                        "range": { "startIndex": 11, "endIndex": 19 },
                        "paragraphStyle": { "namedStyleType": "HEADING_2" },
                        "fields": "namedStyleType"
                    }
                }),
                json!({
                    "updateParagraphStyle": {
                        "range": { "startIndex": 20, "endIndex": 29 },
                        "paragraphStyle": { "namedStyleType": "HEADING_1" },
                        "fields": "namedStyleType"
                    }
                }),
            ]
        );
    }

    #[test]
    fn sample_03_first_heading_as_title_false_keeps_heading_1() {
        let reqs = markdown_to_requests("# Heading One", 5, Some("t.1"), false).expect("ok");
        assert_eq!(
            reqs,
            vec![
                json!({
                    "insertText": {
                        "location": { "index": 5, "tabId": "t.1" },
                        "text": "Heading One"
                    }
                }),
                json!({
                    "insertText": {
                        "location": { "index": 16, "tabId": "t.1" },
                        "text": "\n"
                    }
                }),
                json!({
                    "updateParagraphStyle": {
                        "range": { "startIndex": 5, "endIndex": 16, "tabId": "t.1" },
                        "paragraphStyle": { "namedStyleType": "HEADING_1" },
                        "fields": "namedStyleType"
                    }
                }),
            ]
        );
    }

    #[test]
    fn sample_04_inline_styles_and_nested_formatting() {
        let md = "**bold** *italic* ~~strike~~ ***both*** `code`";
        let reqs = markdown_to_requests(md, 1, None, false).expect("ok");
        assert_eq!(
            reqs,
            vec![
                json!({ "insertText": { "location": { "index": 1 }, "text": "bold" } }),
                json!({ "insertText": { "location": { "index": 5 }, "text": " " } }),
                json!({ "insertText": { "location": { "index": 6 }, "text": "italic" } }),
                json!({ "insertText": { "location": { "index": 12 }, "text": " " } }),
                json!({ "insertText": { "location": { "index": 13 }, "text": "strike" } }),
                json!({ "insertText": { "location": { "index": 19 }, "text": " " } }),
                json!({ "insertText": { "location": { "index": 20 }, "text": "both" } }),
                json!({ "insertText": { "location": { "index": 24 }, "text": " " } }),
                json!({ "insertText": { "location": { "index": 25 }, "text": "code" } }),
                json!({ "insertText": { "location": { "index": 29 }, "text": "\n" } }),
                json!({
                    "updateTextStyle": {
                        "range": { "startIndex": 1, "endIndex": 5 },
                        "textStyle": { "bold": true },
                        "fields": "bold"
                    }
                }),
                json!({
                    "updateTextStyle": {
                        "range": { "startIndex": 6, "endIndex": 12 },
                        "textStyle": { "italic": true },
                        "fields": "italic"
                    }
                }),
                json!({
                    "updateTextStyle": {
                        "range": { "startIndex": 13, "endIndex": 19 },
                        "textStyle": { "strikethrough": true },
                        "fields": "strikethrough"
                    }
                }),
                json!({
                    "updateTextStyle": {
                        "range": { "startIndex": 20, "endIndex": 24 },
                        "textStyle": { "bold": true, "italic": true },
                        "fields": "bold,italic"
                    }
                }),
                json!({
                    "updateTextStyle": {
                        "range": { "startIndex": 25, "endIndex": 29 },
                        "textStyle": {
                            "weightedFontFamily": { "fontFamily": "Roboto Mono" },
                            "foregroundColor": {
                                "color": {
                                    "rgbColor": {
                                        "red": 24.0 / 255.0,
                                        "green": 128.0 / 255.0,
                                        "blue": 56.0 / 255.0
                                    }
                                }
                            },
                            "backgroundColor": {
                                "color": {
                                    "rgbColor": {
                                        "red": 241.0 / 255.0,
                                        "green": 243.0 / 255.0,
                                        "blue": 244.0 / 255.0
                                    }
                                }
                            }
                        },
                        "fields": "weightedFontFamily,foregroundColor,backgroundColor"
                    }
                }),
                json!({
                    "updateParagraphStyle": {
                        "range": { "startIndex": 1, "endIndex": 30 },
                        "paragraphStyle": { "spaceBelow": { "magnitude": 8, "unit": "PT" } },
                        "fields": "spaceBelow"
                    }
                }),
            ]
        );
    }

    #[test]
    fn sample_05_explicit_links_and_linkify_autolinks() {
        let md = "See [docs](https://example.com/docs) or visit example.org/path or mail alice@example.com; not `bob@example.com`.";
        let reqs = markdown_to_requests(md, 1, None, false).expect("ok");
        assert_eq!(
            reqs,
            vec![
                json!({ "insertText": { "location": { "index": 1 }, "text": "See " } }),
                json!({ "insertText": { "location": { "index": 5 }, "text": "docs" } }),
                json!({ "insertText": { "location": { "index": 9 }, "text": " or visit " } }),
                json!({ "insertText": { "location": { "index": 19 }, "text": "example.org/path" } }),
                json!({ "insertText": { "location": { "index": 35 }, "text": " or mail " } }),
                json!({ "insertText": { "location": { "index": 44 }, "text": "alice@example.com" } }),
                json!({ "insertText": { "location": { "index": 61 }, "text": "; not " } }),
                json!({ "insertText": { "location": { "index": 67 }, "text": "bob@example.com" } }),
                json!({ "insertText": { "location": { "index": 82 }, "text": "." } }),
                json!({ "insertText": { "location": { "index": 83 }, "text": "\n" } }),
                json!({
                    "updateTextStyle": {
                        "range": { "startIndex": 5, "endIndex": 9 },
                        "textStyle": { "link": { "url": "https://example.com/docs" } },
                        "fields": "link"
                    }
                }),
                json!({
                    "updateTextStyle": {
                        "range": { "startIndex": 19, "endIndex": 35 },
                        "textStyle": { "link": { "url": "http://example.org/path" } },
                        "fields": "link"
                    }
                }),
                json!({
                    "updateTextStyle": {
                        "range": { "startIndex": 44, "endIndex": 61 },
                        "textStyle": { "link": { "url": "mailto:alice@example.com" } },
                        "fields": "link"
                    }
                }),
                json!({
                    "updateTextStyle": {
                        "range": { "startIndex": 67, "endIndex": 82 },
                        "textStyle": {
                            "weightedFontFamily": { "fontFamily": "Roboto Mono" },
                            "foregroundColor": {
                                "color": {
                                    "rgbColor": {
                                        "red": 24.0 / 255.0,
                                        "green": 128.0 / 255.0,
                                        "blue": 56.0 / 255.0
                                    }
                                }
                            },
                            "backgroundColor": {
                                "color": {
                                    "rgbColor": {
                                        "red": 241.0 / 255.0,
                                        "green": 243.0 / 255.0,
                                        "blue": 244.0 / 255.0
                                    }
                                }
                            }
                        },
                        "fields": "weightedFontFamily,foregroundColor,backgroundColor"
                    }
                }),
                json!({
                    "updateParagraphStyle": {
                        "range": { "startIndex": 1, "endIndex": 84 },
                        "paragraphStyle": { "spaceBelow": { "magnitude": 8, "unit": "PT" } },
                        "fields": "spaceBelow"
                    }
                }),
            ]
        );
    }

    #[test]
    fn sample_06_link_text_does_not_double_linkify() {
        let md = "[alice@example.com](https://example.com)";
        let reqs = markdown_to_requests(md, 1, None, false).expect("ok");
        let link_styles: Vec<&Value> = reqs
            .iter()
            .filter(|r| r.pointer("/updateTextStyle/textStyle/link").is_some())
            .collect();
        assert_eq!(link_styles.len(), 1);
        assert_eq!(
            link_styles[0]["updateTextStyle"]["textStyle"]["link"]["url"],
            "https://example.com"
        );
    }

    #[test]
    fn sample_07_bullet_and_ordered_lists_with_nesting() {
        let md = "- Item 1\n  - Nested\n\n1. First\n2. Second";
        let reqs = markdown_to_requests(md, 1, None, false).expect("ok");
        assert_eq!(
            reqs,
            vec![
                json!({ "insertText": { "location": { "index": 1 }, "text": "Item 1" } }),
                json!({ "insertText": { "location": { "index": 7 }, "text": "\n" } }),
                json!({ "insertText": { "location": { "index": 8 }, "text": "\t" } }),
                json!({ "insertText": { "location": { "index": 9 }, "text": "Nested" } }),
                json!({ "insertText": { "location": { "index": 15 }, "text": "\n" } }),
                json!({ "insertText": { "location": { "index": 16 }, "text": "First" } }),
                json!({ "insertText": { "location": { "index": 21 }, "text": "\n" } }),
                json!({ "insertText": { "location": { "index": 22 }, "text": "Second" } }),
                json!({ "insertText": { "location": { "index": 28 }, "text": "\n" } }),
                json!({
                    "updateParagraphStyle": {
                        "range": { "startIndex": 8, "endIndex": 15 },
                        "paragraphStyle": { "spaceBelow": { "magnitude": 8, "unit": "PT" } },
                        "fields": "spaceBelow"
                    }
                }),
                json!({
                    "updateParagraphStyle": {
                        "range": { "startIndex": 22, "endIndex": 28 },
                        "paragraphStyle": { "spaceBelow": { "magnitude": 8, "unit": "PT" } },
                        "fields": "spaceBelow"
                    }
                }),
                json!({
                    "createParagraphBullets": {
                        "range": { "startIndex": 16, "endIndex": 28 },
                        "bulletPreset": "NUMBERED_DECIMAL_ALPHA_ROMAN"
                    }
                }),
                json!({
                    "createParagraphBullets": {
                        "range": { "startIndex": 1, "endIndex": 15 },
                        "bulletPreset": "BULLET_DISC_CIRCLE_SQUARE"
                    }
                }),
            ]
        );
    }

    #[test]
    fn sample_08_task_checkboxes_manual_detection() {
        let md = "- [ ] Todo\n- [x] Done\n- [X] Also done";
        let reqs = markdown_to_requests(md, 1, None, false).expect("ok");
        assert_eq!(
            reqs,
            vec![
                json!({ "insertText": { "location": { "index": 1 }, "text": "Todo" } }),
                json!({ "insertText": { "location": { "index": 5 }, "text": "\n" } }),
                json!({ "insertText": { "location": { "index": 6 }, "text": "Done" } }),
                json!({ "insertText": { "location": { "index": 10 }, "text": "\n" } }),
                json!({ "insertText": { "location": { "index": 11 }, "text": "Also done" } }),
                json!({ "insertText": { "location": { "index": 20 }, "text": "\n" } }),
                json!({
                    "updateParagraphStyle": {
                        "range": { "startIndex": 11, "endIndex": 20 },
                        "paragraphStyle": { "spaceBelow": { "magnitude": 8, "unit": "PT" } },
                        "fields": "spaceBelow"
                    }
                }),
                json!({
                    "createParagraphBullets": {
                        "range": { "startIndex": 1, "endIndex": 20 },
                        "bulletPreset": "BULLET_CHECKBOX"
                    }
                }),
            ]
        );
    }

    #[test]
    fn sample_09_separate_lists_do_not_merge_across_paragraph() {
        let md = "- A\n\nBreak\n\n- B";
        let reqs = markdown_to_requests(md, 1, None, false).expect("ok");
        let bullets: Vec<&Value> = reqs
            .iter()
            .filter(|r| r.get("createParagraphBullets").is_some())
            .collect();
        assert_eq!(
            bullets,
            vec![
                &json!({
                    "createParagraphBullets": {
                        "range": { "startIndex": 9, "endIndex": 10 },
                        "bulletPreset": "BULLET_DISC_CIRCLE_SQUARE"
                    }
                }),
                &json!({
                    "createParagraphBullets": {
                        "range": { "startIndex": 1, "endIndex": 2 },
                        "bulletPreset": "BULLET_DISC_CIRCLE_SQUARE"
                    }
                }),
            ]
        );
    }

    #[test]
    fn sample_10_code_block_creates_styled_1x1_table() {
        let md = "```rust\nlet x = 1;\n```\n\nAfter";
        let reqs = markdown_to_requests(md, 1, None, false).expect("ok");
        assert_eq!(
            reqs,
            vec![
                json!({
                    "insertTable": {
                        "location": { "index": 1 },
                        "rows": 1,
                        "columns": 1
                    }
                }),
                json!({
                    "insertText": {
                        "location": { "index": 5 },
                        "text": "let x = 1;"
                    }
                }),
                json!({
                    "insertText": {
                        "location": { "index": 17 },
                        "text": "\n"
                    }
                }),
                json!({
                    "insertText": {
                        "location": { "index": 18 },
                        "text": "After"
                    }
                }),
                json!({
                    "insertText": {
                        "location": { "index": 23 },
                        "text": "\n"
                    }
                }),
                json!({
                    "updateParagraphStyle": {
                        "range": { "startIndex": 18, "endIndex": 24 },
                        "paragraphStyle": { "spaceBelow": { "magnitude": 8, "unit": "PT" } },
                        "fields": "spaceBelow"
                    }
                }),
                json!({
                    "updateTextStyle": {
                        "range": { "startIndex": 5, "endIndex": 15 },
                        "textStyle": { "weightedFontFamily": { "fontFamily": "Roboto Mono" } },
                        "fields": "weightedFontFamily"
                    }
                }),
                json!({
                    "updateTableCellStyle": {
                        "tableRange": {
                            "tableCellLocation": {
                                "tableStartLocation": { "index": 2 },
                                "rowIndex": 0,
                                "columnIndex": 0
                            },
                            "rowSpan": 1,
                            "columnSpan": 1
                        },
                        "tableCellStyle": {
                            "backgroundColor": { "color": { "rgbColor": { "red": 0.937, "green": 0.945, "blue": 0.953 } } },
                            "paddingTop": { "magnitude": 8, "unit": "PT" },
                            "paddingBottom": { "magnitude": 8, "unit": "PT" },
                            "paddingLeft": { "magnitude": 12, "unit": "PT" },
                            "paddingRight": { "magnitude": 12, "unit": "PT" },
                            "borderTop": {
                                "color": { "color": { "rgbColor": { "red": 0.855, "green": 0.863, "blue": 0.878 } } },
                                "width": { "magnitude": 0.5, "unit": "PT" },
                                "dashStyle": "SOLID"
                            },
                            "borderBottom": {
                                "color": { "color": { "rgbColor": { "red": 0.855, "green": 0.863, "blue": 0.878 } } },
                                "width": { "magnitude": 0.5, "unit": "PT" },
                                "dashStyle": "SOLID"
                            },
                            "borderLeft": {
                                "color": { "color": { "rgbColor": { "red": 0.855, "green": 0.863, "blue": 0.878 } } },
                                "width": { "magnitude": 0.5, "unit": "PT" },
                                "dashStyle": "SOLID"
                            },
                            "borderRight": {
                                "color": { "color": { "rgbColor": { "red": 0.855, "green": 0.863, "blue": 0.878 } } },
                                "width": { "magnitude": 0.5, "unit": "PT" },
                                "dashStyle": "SOLID"
                            }
                        },
                        "fields": "backgroundColor,paddingTop,paddingBottom,paddingLeft,paddingRight,borderTop,borderBottom,borderLeft,borderRight"
                    }
                }),
            ]
        );
    }

    #[test]
    fn sample_11_table_with_header_and_inline_styles() {
        let md = "| Name | Info |\n| --- | --- |\n| *Alice* | [site](https://example.com) |";
        let reqs = markdown_to_requests(md, 1, None, false).expect("ok");
        assert_eq!(
            reqs,
            vec![
                json!({ "insertText": { "location": { "index": 1 }, "text": "\n" } }),
                json!({
                    "insertTable": {
                        "location": { "index": 2 },
                        "rows": 2,
                        "columns": 2
                    }
                }),
                // base(0,0) = 2 + 4 = 6
                json!({ "insertText": { "location": { "index": 6 }, "text": "Name" } }),
                // base(0,1) = 2 + 4 + 2 = 8, + 4 ("Name") = 12
                json!({ "insertText": { "location": { "index": 12 }, "text": "Info" } }),
                // base(1,0) = 2 + 4 + 1*(1+4) + 0 = 11, + 8 = 19
                json!({ "insertText": { "location": { "index": 19 }, "text": "Alice" } }),
                // base(1,1) = 2 + 4 + 5 + 2 = 13, + 13 = 26
                json!({ "insertText": { "location": { "index": 26 }, "text": "site" } }),
                // end of table = 2 + (3 + 2*5) + 17 = 32
                json!({ "insertText": { "location": { "index": 32 }, "text": "\n" } }),
                json!({
                    "updateTextStyle": {
                        "range": { "startIndex": 6, "endIndex": 10 },
                        "textStyle": { "bold": true },
                        "fields": "bold"
                    }
                }),
                json!({
                    "updateTextStyle": {
                        "range": { "startIndex": 12, "endIndex": 16 },
                        "textStyle": { "bold": true },
                        "fields": "bold"
                    }
                }),
                json!({
                    "updateTextStyle": {
                        "range": { "startIndex": 19, "endIndex": 24 },
                        "textStyle": { "italic": true },
                        "fields": "italic"
                    }
                }),
                json!({
                    "updateTextStyle": {
                        "range": { "startIndex": 26, "endIndex": 30 },
                        "textStyle": { "link": { "url": "https://example.com" } },
                        "fields": "link"
                    }
                }),
            ]
        );
    }

    #[test]
    fn sample_12_horizontal_rule() {
        let md = "Top\n\n---\n\nBottom";
        let reqs = markdown_to_requests(md, 1, None, false).expect("ok");
        assert_eq!(
            reqs,
            vec![
                json!({ "insertText": { "location": { "index": 1 }, "text": "Top" } }),
                json!({ "insertText": { "location": { "index": 4 }, "text": "\n" } }),
                json!({ "insertText": { "location": { "index": 5 }, "text": "\n" } }),
                json!({ "insertText": { "location": { "index": 6 }, "text": "Bottom" } }),
                json!({ "insertText": { "location": { "index": 12 }, "text": "\n" } }),
                json!({
                    "updateParagraphStyle": {
                        "range": { "startIndex": 1, "endIndex": 5 },
                        "paragraphStyle": { "spaceBelow": { "magnitude": 8, "unit": "PT" } },
                        "fields": "spaceBelow"
                    }
                }),
                json!({
                    "updateParagraphStyle": {
                        "range": { "startIndex": 6, "endIndex": 13 },
                        "paragraphStyle": { "spaceBelow": { "magnitude": 8, "unit": "PT" } },
                        "fields": "spaceBelow"
                    }
                }),
                json!({
                    "updateParagraphStyle": {
                        "range": { "startIndex": 5, "endIndex": 6 },
                        "paragraphStyle": {
                            "borderBottom": {
                                "color": { "color": { "rgbColor": { "red": 0.75, "green": 0.75, "blue": 0.75 } } },
                                "width": { "magnitude": 1, "unit": "PT" },
                                "padding": { "magnitude": 6, "unit": "PT" },
                                "dashStyle": "SOLID"
                            }
                        },
                        "fields": "borderBottom"
                    }
                }),
            ]
        );
    }

    #[test]
    fn sample_13_html_treated_as_literal_text() {
        let md = "Hello <span>world</span>!\n\n<div>block</div>";
        let reqs = markdown_to_requests(md, 1, None, false).expect("ok");
        assert_eq!(
            reqs,
            vec![
                json!({ "insertText": { "location": { "index": 1 }, "text": "Hello <span>world</span>!" } }),
                json!({ "insertText": { "location": { "index": 26 }, "text": "\n" } }),
                json!({ "insertText": { "location": { "index": 27 }, "text": "<div>block</div>" } }),
                json!({ "insertText": { "location": { "index": 43 }, "text": "\n" } }),
                json!({
                    "updateParagraphStyle": {
                        "range": { "startIndex": 1, "endIndex": 27 },
                        "paragraphStyle": { "spaceBelow": { "magnitude": 8, "unit": "PT" } },
                        "fields": "spaceBelow"
                    }
                }),
                json!({
                    "updateParagraphStyle": {
                        "range": { "startIndex": 27, "endIndex": 44 },
                        "paragraphStyle": { "spaceBelow": { "magnitude": 8, "unit": "PT" } },
                        "fields": "spaceBelow"
                    }
                }),
            ]
        );
    }

    #[test]
    fn sample_14_blockquote_and_breaks() {
        let md = "> Quoted  \nline\nnext";
        let reqs = markdown_to_requests(md, 1, None, false).expect("ok");
        assert_eq!(
            reqs,
            vec![
                json!({ "insertText": { "location": { "index": 1 }, "text": "Quoted" } }),
                json!({ "insertText": { "location": { "index": 7 }, "text": "\n" } }),
                json!({ "insertText": { "location": { "index": 8 }, "text": "line" } }),
                json!({ "insertText": { "location": { "index": 12 }, "text": " " } }),
                json!({ "insertText": { "location": { "index": 13 }, "text": "next" } }),
                json!({ "insertText": { "location": { "index": 17 }, "text": "\n" } }),
                json!({
                    "updateParagraphStyle": {
                        "range": { "startIndex": 1, "endIndex": 18 },
                        "paragraphStyle": { "spaceBelow": { "magnitude": 8, "unit": "PT" } },
                        "fields": "spaceBelow"
                    }
                }),
            ]
        );
    }

    #[test]
    fn sample_15_utf16_accents_emojis_and_cjk() {
        // "Café" = 4 UTF-16 units; "🚀" = 2 UTF-16 units (surrogate pair); "日本語" = 3 UTF-16 units.
        let md = "# Café 🚀\n\n**日本語** 🎉 [link](https://example.com)";
        let reqs = markdown_to_requests(md, 1, None, true).expect("ok");
        assert_eq!(
            reqs,
            vec![
                json!({ "insertText": { "location": { "index": 1 }, "text": "Café 🚀" } }),
                // 1 + 4 ("Café") + 1 (" ") + 2 ("🚀") = 8
                json!({ "insertText": { "location": { "index": 8 }, "text": "\n" } }),
                json!({ "insertText": { "location": { "index": 9 }, "text": "日本語" } }),
                // 9 + 3 = 12
                json!({ "insertText": { "location": { "index": 12 }, "text": " 🎉 " } }),
                // 12 + 1 + 2 + 1 = 16
                json!({ "insertText": { "location": { "index": 16 }, "text": "link" } }),
                json!({ "insertText": { "location": { "index": 20 }, "text": "\n" } }),
                json!({
                    "updateTextStyle": {
                        "range": { "startIndex": 9, "endIndex": 12 },
                        "textStyle": { "bold": true },
                        "fields": "bold"
                    }
                }),
                json!({
                    "updateTextStyle": {
                        "range": { "startIndex": 16, "endIndex": 20 },
                        "textStyle": { "link": { "url": "https://example.com" } },
                        "fields": "link"
                    }
                }),
                json!({
                    "updateParagraphStyle": {
                        "range": { "startIndex": 1, "endIndex": 8 },
                        "paragraphStyle": { "namedStyleType": "TITLE" },
                        "fields": "namedStyleType"
                    }
                }),
                json!({
                    "updateParagraphStyle": {
                        "range": { "startIndex": 9, "endIndex": 21 },
                        "paragraphStyle": { "spaceBelow": { "magnitude": 8, "unit": "PT" } },
                        "fields": "spaceBelow"
                    }
                }),
            ]
        );
    }

    #[test]
    fn sample_16_utf16_code_block_and_table_cells() {
        let md = "```\n🚀日本語\n```\n\n| 🚀 | Café |\n| --- | --- |\n| **é** | a |";
        let reqs = markdown_to_requests(md, 1, None, false).expect("ok");

        // Code block at 1: cell content at 5, length = 2 + 3 = 5, ends at 10, table ends at 1+6+5=12, newline at 12..13.
        assert_eq!(
            reqs[0],
            json!({ "insertTable": { "location": { "index": 1 }, "rows": 1, "columns": 1 } })
        );
        assert_eq!(
            reqs[1],
            json!({ "insertText": { "location": { "index": 5 }, "text": "🚀日本語" } })
        );
        assert_eq!(
            reqs[2],
            json!({ "insertText": { "location": { "index": 12 }, "text": "\n" } })
        );

        // Table at 13: cell(0,0) = 17 ("🚀", u16len 2), cell(0,1) = 19 + 2 = 21 ("Café", u16len 4),
        // cell(1,0) = 13+4+5+0 + 6 = 28 ("é", u16len 1), cell(1,1) = 13+4+5+2 + 7 = 31 ("a", u16len 1)
        assert_eq!(
            reqs[3],
            json!({ "insertTable": { "location": { "index": 13 }, "rows": 2, "columns": 2 } })
        );
        assert_eq!(
            reqs[4],
            json!({ "insertText": { "location": { "index": 17 }, "text": "🚀" } })
        );
        assert_eq!(
            reqs[5],
            json!({ "insertText": { "location": { "index": 21 }, "text": "Café" } })
        );
        assert_eq!(
            reqs[6],
            json!({ "insertText": { "location": { "index": 28 }, "text": "é" } })
        );
        assert_eq!(
            reqs[7],
            json!({ "insertText": { "location": { "index": 31 }, "text": "a" } })
        );
        // emptyTableSize(2,2) = 3 + 2*(1+4) = 13; cumulative = 2+4+1+1 = 8; 13+13+8 = 34
        assert_eq!(
            reqs[8],
            json!({ "insertText": { "location": { "index": 34 }, "text": "\n" } })
        );

        assert!(reqs.iter().any(|r| {
            r == &json!({
                "updateTextStyle": {
                    "range": { "startIndex": 5, "endIndex": 10 },
                    "textStyle": { "weightedFontFamily": { "fontFamily": "Roboto Mono" } },
                    "fields": "weightedFontFamily"
                }
            })
        }));
    }

    #[test]
    fn crlf_and_cr_in_code_blocks_are_normalized_for_utf16_indices() {
        let md = "```txt\r\na\r\nb\r\n```\r\n\r\n**fin**";
        let reqs = markdown_to_requests(md, 1, None, true).expect("ok");

        // Table at 1, code text at 5: "a\nb" has length 3 (no \r), table ends at 1 + 6 + 3 = 10,
        // trailing "\n" at 10..11, so "fin" starts at 11 (not 13).
        assert_eq!(
            reqs[1],
            json!({ "insertText": { "location": { "index": 5 }, "text": "a\nb" } })
        );
        assert_eq!(
            reqs[3],
            json!({ "insertText": { "location": { "index": 11 }, "text": "fin" } })
        );
        assert!(reqs.iter().any(|r| {
            r == &json!({
                "updateTextStyle": {
                    "range": { "startIndex": 11, "endIndex": 14 },
                    "textStyle": { "bold": true },
                    "fields": "bold"
                }
            })
        }));
    }

    #[test]
    fn empty_image_paragraphs_and_empty_headings_do_not_emit_empty_ranges() {
        for md in [
            "Intro\n\n![logo](https://example.com/a.png)",
            "# \n\nCuerpo",
            "# ![img](https://example.com/a.png)\n\nBody",
            "[](https://example.com)\n\nNext",
        ] {
            let reqs = markdown_to_requests(md, 1, None, true).expect("ok");
            for req in &reqs {
                for key in [
                    "updateParagraphStyle",
                    "updateTextStyle",
                    "createParagraphBullets",
                ] {
                    if let Some(range) = req.get(key).and_then(|v| v.get("range")) {
                        let start = range["startIndex"].as_u64().unwrap();
                        let end = range["endIndex"].as_u64().unwrap();
                        assert!(
                            end > start,
                            "empty range {start}..{end} in {key} for markdown {md:?}: {req}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn standalone_noop_paragraphs_return_empty_requests() {
        for md in [
            "![x](https://a.com/i.png)",
            "[](https://example.com)",
            "> ![x](https://a.com/i.png)",
        ] {
            let reqs = markdown_to_requests(md, 5, None, false).expect("ok");
            assert!(
                reqs.is_empty(),
                "expected empty requests for {md:?}, got {reqs:?}"
            );
        }
    }

    #[test]
    fn rejects_index_overflow_beyond_i32_max() {
        let err_start = markdown_to_requests("Hello", u32::MAX - 5, None, false)
            .expect_err("start_index > i32::MAX must fail");
        assert!(matches!(err_start, Error::User(_)));

        let err_expand = markdown_to_requests("Hello world", i32::MAX as u32 - 2, None, false)
            .expect_err("index expansion past i32::MAX must fail without panic");
        assert!(matches!(err_expand, Error::User(_)));
    }

    #[test]
    fn email_autolinks_add_mailto_scheme_without_doubling() {
        let reqs = markdown_to_requests(
            "Contacto: <alice@example.com> y <mailto:bob@example.com>",
            1,
            None,
            false,
        )
        .expect("ok");

        let link_urls: Vec<&str> = reqs
            .iter()
            .filter_map(|r| r.pointer("/updateTextStyle/textStyle/link/url"))
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(
            link_urls,
            vec!["mailto:alice@example.com", "mailto:bob@example.com"]
        );

        let table_reqs = markdown_to_requests(
            "| Email |\n| --- |\n| <carol@example.com> |",
            1,
            None,
            false,
        )
        .expect("ok");
        let table_links: Vec<&str> = table_reqs
            .iter()
            .filter_map(|r| r.pointer("/updateTextStyle/textStyle/link/url"))
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(table_links, vec!["mailto:carol@example.com"]);
    }
}
