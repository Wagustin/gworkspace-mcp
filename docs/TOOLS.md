# Tools

All 131 tools, grouped by service. Names and input schemas are identical to the original package; `golden/tools_list.json` is the authoritative list and CI fails if it drifts.


## Docs (44)

| Tool | What it does |
|---|---|
| `readDocument` | Reads the content of a Google Document |
| `listTabs` | Lists all tabs in a document with their IDs and hierarchy |
| `renameTab` | Renames a tab in a Google Docs document |
| `addTab` | Adds a new tab to a Google Docs document |
| `appendText` | Appends plain text to the end of a document |
| `insertText` | Inserts text at a specific character index within a document |
| `deleteRange` | Deletes content within a character range [startIndex, endIndex) from a document |
| `modifyText` | Combines text replacement/insertion and formatting in one atomic operation |
| `findAndReplace` | Replaces all occurrences of a text string throughout the document (or a specific tab) |
| `findElement` | Locates elements in a Google Document |
| `listSuggestions` | Lists pending suggestion threads in a Google Doc, with the suggestion IDs needed for manageSuggestions (accept/reject/delete) |
| `manageSuggestions` | Accepts, rejects or deletes pending suggestion threads in a Google Doc (created in Suggesting mode or via suggestMode=true writes) |
| `insertTable` | Inserts an empty table with the specified number of rows and columns at a character index in the document |
| `insertTableWithData` | Inserts a table pre-populated with data at a specific index in the document |
| `insertPageBreak` | Inserts a page break at a character index in the document |
| `insertSectionBreak` | Inserts a section break at a character index in the document |
| `updateSectionStyle` | Updates the style of a section identified by a character range |
| `insertImage` | Inserts an inline image into a Google Document |
| `insertDateChip` | Inserts a Google Docs date smart chip at a specific paragraph location |
| `insertPerson` | Inserts a Google Docs person smart chip at a specific paragraph location using an email address |
| `insertRichLink` | Inserts a Google Docs rich link smart chip at a specific paragraph location |
| `listSmartChips` | Lists smart chips in a Google Document, including date elements, person mentions, and rich links |
| `cloneTable` | Clones a source Google Docs table into a target document, preserving text, column widths, row styles, cell styles, and pinned header rows where supported |
| `listDocumentTables` | Lists tables in a Google Document with stable MCP table IDs, ranges, and dimensions |
| `getTableStructure` | Returns detailed structure for a table in a Google Document, including row/column counts and extracted cell text |
| `findSectionsByHeading` | Finds heading-based sections in a Google Document and reports heading ranges plus the first table that follows each heading |
| `replaceTableRowData` | Replaces the plain-text contents of a single row in an existing Google Docs table while preserving the table structure and formatting |
| `deleteTableRows` | Deletes one or more rows from an existing Google Docs table without replacing the whole document |
| `applyTextStyle` | Applies character-level formatting (bold, italic, color, font, etc.) to text identified by a character range or by searching for a text string |
| `batchApplyTextStyle` | Applies character-level formatting (bold, italic, color, font, etc.) to MANY ranges in a single tool call, instead of one applyTextStyle call per range |
| `applyParagraphStyle` | Applies paragraph-level formatting (alignment, spacing, heading styles) to paragraphs identified by a character range or by searching for text |
| `updateTableCellStyle` | Applies cell-level formatting to a Google Docs table range, including background color, alignment, padding, and borders |
| `updateTableBorders` | Applies table border styles to a Google Docs table range |
| `updateTableColumnWidth` | Sets fixed widths for one or more columns in an existing Google Docs table |
| `updateTableRowStyle` | Applies row-level styling to a Google Docs table, including minimum row height and optional pinned header rows |
| `listComments` | Lists all comments in a document with their IDs, authors, status, and quoted text |
| `getComment` | Gets a specific comment and its full reply thread |
| `addComment` | Adds a comment to the document at the specified text range |
| `replyToComment` | Adds a reply to an existing comment thread |
| `resolveComment` | Marks a comment as resolved |
| `deleteComment` | Permanently deletes a comment and all its replies from the document |
| `replaceDocumentWithMarkdown` | Replaces the entire document body with content parsed from markdown |
| `appendMarkdown` | Appends formatted content to the end of a document using markdown syntax |
| `replaceRangeWithMarkdown` | Replaces a specific character range in a document with formatted markdown content |

## Sheets (46)

| Tool | What it does |
|---|---|
| `readSpreadsheet` | Reads data from a range in a spreadsheet |
| `writeSpreadsheet` | Writes data to a range in a spreadsheet, overwriting existing values |
| `batchWrite` | Writes data to multiple ranges in a single API call |
| `appendRows` | Appends rows to the end of a sheet |
| `clearRange` | Clears all cell values in a range without deleting the cells themselves |
| `getSpreadsheetInfo` | Gets metadata about a spreadsheet including its title, URL, and a list of all sheets with their dimensions |
| `addSheet` | Adds a new sheet (tab) to an existing spreadsheet |
| `createSpreadsheet` | Creates a new spreadsheet |
| `listSpreadsheets` | Lists spreadsheets in your Drive, optionally filtered by name or content |
| `deleteSheet` | Deletes a sheet (tab) from a spreadsheet |
| `renameSheet` | Renames a sheet (tab) in a spreadsheet |
| `duplicateSheet` | Duplicates a sheet (tab) within a spreadsheet, copying all values, formulas, formatting, validations, and conditional formatting |
| `copySheetTo` | Copies a sheet (tab) from one spreadsheet to another spreadsheet |
| `insertRows` | Inserts empty rows into a sheet, shifting existing rows down (like "Insert rows above" in the Sheets UI) |
| `deleteRows` | Deletes a range of rows from a sheet, shifting the rows below up (like "Delete rows" in the Sheets UI) |
| `formatCells` | Applies formatting to a range of cells in a spreadsheet |
| `readCellFormat` | Reads the formatting/style of cells in a given range |
| `copyFormatting` | Copies formatting (not values) from a source range to a destination range within the same spreadsheet |
| `freezeRowsAndColumns` | Pins rows and/or columns so they stay visible when scrolling |
| `setColumnWidths` | Sets the width (in pixels) of one or more columns in a spreadsheet |
| `autoResizeColumns` | Auto-resizes columns in a spreadsheet to fit their content |
| `autoResizeRows` | Auto-resizes rows in a spreadsheet to fit their content |
| `setRowHeights` | Sets a fixed pixel height for a range of rows in a spreadsheet |
| `setCellBorders` | Sets borders on a range of cells |
| `protectRange` | Locks (protects) a range or an entire sheet to prevent accidental edits |
| `getConditionalFormatting` | Lists all conditional formatting rules for a sheet as JSON |
| `deleteConditionalFormatting` | Deletes one or more conditional formatting rules from a sheet by their index |
| `setDropdownValidation` | Adds or removes a dropdown list on a range of cells |
| `addConditionalFormatting` | Adds a conditional formatting rule to one or more ranges in a spreadsheet |
| `groupRows` | Creates collapsible row groups in a Google Sheet using the Sheets API addDimensionGroup request |
| `ungroupAllRows` | Removes all row groupings from a sheet by deleting the entire row dimension group |
| `createSheetsComment` | Creates a new comment in a Google Spreadsheet |
| `createSheetsCellNote` | Creates or replaces a native Google Sheets cell note on a cell or range |
| `listSheetsComments` | Lists all comments in a Google Spreadsheet |
| `getSheetsComment` | Gets a specific comment and its full reply thread from a Google Spreadsheet |
| `replyToSheetsComment` | Adds a reply to an existing comment thread in a Google Spreadsheet |
| `resolveSheetsComment` | Marks a comment as resolved in a Google Spreadsheet |
| `deleteSheetsComment` | Permanently deletes a comment and all its replies from a Google Spreadsheet |
| `createTable` | Creates a new named table with specific column types |
| `listTables` | Lists all tables in a spreadsheet or specific sheet |
| `getTable` | Gets detailed information about a specific table including its columns, range, and properties |
| `deleteTable` | Deletes a table from a spreadsheet |
| `updateTableRange` | Modifies a table's dimensions (add/remove rows and columns) by updating its range |
| `appendTableRows` | Appends rows to the end of a table using table-aware insertion |
| `insertChart` | Inserts a chart into a Google Sheet |
| `deleteChart` | Deletes a chart from a Google Spreadsheet by chart ID |

## Drive (19)

| Tool | What it does |
|---|---|
| `listDocuments` | Lists Google Documents in your Drive, optionally filtered by name or content |
| `searchDocuments` | Searches for documents by name, content, or both |
| `listDriveFiles` | Lists files across Google Drive with optional filtering by type, folder, and ownership |
| `searchDriveFiles` | Searches across all file types in Google Drive by name or content |
| `getDocumentInfo` | Gets metadata about a document including its name, owner, sharing status, and modification history |
| `createFolder` | Creates a new folder in Google Drive |
| `listFolderContents` | Lists files and subfolders within a Drive folder |
| `getFolderInfo` | Gets metadata about a Drive folder including its name, owner, sharing status, and parent folder |
| `moveFile` | Moves a file or folder to a different Drive folder |
| `copyFile` | Creates a copy of a file or document in Google Drive |
| `renameFile` | Renames a file or folder in Google Drive |
| `deleteFile` | Moves a file or folder to the trash, or permanently deletes it |
| `createDocument` | Creates a new empty Google Document |
| `createMarkdownFile` | Creates a native Markdown (.md) file in Google Drive |
| `readMarkdownFile` | Reads the raw markdown source of a native .md file in Drive (mimeType text/markdown) |
| `updateMarkdownFile` | Replaces (or appends to) the raw markdown source of a native .md file in Drive |
| `createDocumentFromTemplate` | Creates a new document by copying an existing template and optionally replacing placeholder text |
| `downloadFile` | Downloads any file from Google Drive to a local path |
| `setFilePermission` | Sets a sharing permission on a Drive file or folder |

## Gmail (14)

| Tool | What it does |
|---|---|
| `listMessages` | Lists Gmail messages for the authenticated user |
| `getMessage` | Fetches a single Gmail message by ID with headers, decoded plain-text body, HTML body, and a list of attachments (metadata only) |
| `downloadMessageAttachment` | Downloads one attachment of a Gmail message to a local file |
| `sendEmail` | Sends a plain-text email from the authenticated Gmail account |
| `trashMessage` | Moves a Gmail message to Trash |
| `modifyMessageLabels` | Adds and/or removes labels on a Gmail message |
| `listLabels` | Lists all Gmail labels for the authenticated user, including system labels (INBOX, SENT, STARRED, UNREAD, etc.) and custom user-created labels |
| `createDraft` | Creates a Gmail draft (does NOT send) |
| `listDrafts` | Lists Gmail drafts for the authenticated user |
| `getDraft` | Fetches a single Gmail draft by ID with full headers, body, and a list of attachments (metadata only) |
| `updateDraft` | Replaces the contents of an existing Gmail draft |
| `sendDraft` | Sends an existing Gmail draft |
| `deleteDraft` | Permanently deletes a Gmail draft |
| `triageInbox` | Composite tool: fetches the user's most recent unread Gmail messages with full content and heuristic categorization in a single call |

## Calendar (5)

| Tool | What it does |
|---|---|
| `listEvents` | Lists or searches Google Calendar events |
| `createEvent` | Creates a new event on a Google Calendar |
| `updateEvent` | Updates an existing Google Calendar event with PATCH semantics — only the fields you provide are changed; everything else stays the same |
| `deleteEvent` | Deletes an event from a Google Calendar |
| `quickAddEvent` | Creates a calendar event from a natural-language string using Google Calendar's quick-add parser |

## Apps Script (3)

| Tool | What it does |
|---|---|
| `createAppsScriptProject` | Creates an Apps Script project, optionally bound to a Doc, Sheet, Slides or Form so its triggers and custom menus run inside that file |
| `getAppsScriptContent` | Reads the files of an Apps Script project |
| `updateAppsScriptContent` | Writes files into an existing Apps Script project |
