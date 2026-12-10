# Differences from `@a-bonus/google-docs-mcp` (v2.1.2)

This document records the intentional behavioral and interface differences between `gworkspace-mcp` and `@a-bonus/google-docs-mcp` 2.1.2.

## Tool Surface & Descriptions

- **Full tool set (`131` tools):** All 131 Gmail, Calendar, Drive, Docs, Sheets, and Apps Script tools of the upstream package are registered in `src/tools/mod.rs`, and `golden/tools_list.json` serves the matching `tools/list` payload.
- **`tools/list` descriptions:** The descriptions in `golden/tools_list.json` are the upstream descriptions, including the cross-references in `listLabels`, `triageInbox`, `createDraft`, `createDocument`, and `appendMarkdown`.
- **`insertDateChip` `date` description:** The `date` property is published as an ISO 8601 date (`"2026-05-07"`, interpreted as UTC midnight) or an ISO 8601 date-time with an explicit time zone designator (`Z` or `±HH:MM`), e.g. `"2026-05-07T15:30:00+09:00"`.
- **`createDraft` response `message`:** The JSON response reads `Draft created with draftId="<id>". Review it in Gmail Drafts before sending.` instead of the upstream sentence that names `sendDraft` and `updateDraft`.
- **`downloadFile` `returnAs` parameter:** Accepted in the input schema for compatibility and ignored in stdio mode.

## Transport, Startup, and Authentication

- **Stdio transport only:** Only the JSON-RPC stdio MCP transport is implemented (no `httpStream` transport or `SERVICE_ACCOUNT_PATH` support). On Unix, shutdown handles `SIGTERM`, `SIGINT`, `SIGHUP`, stdin EOF, and parent-PID-1 orphan detection; on non-Unix platforms, shutdown handles Ctrl-C (`tokio::signal::ctrl_c`) and stdin EOF.
- **CLI interface:** Running `gworkspace-mcp` with no arguments starts the stdio MCP server. `--version` (`-V`) prints the crate version, `--help` (`-h`) prints CLI usage, and `gworkspace-mcp auth [--profile NAME] [--no-browser]` runs the interactive OAuth 2.0 loopback flow.
- **OAuth 2.0 loopback login (`auth`):**
  - Uses PKCE (`S256`) and a random `state` parameter with the same seven Google Workspace scopes as upstream, `access_type=offline`, and `prompt=consent`.
  - Listens on `127.0.0.1` on an ephemeral port (`127.0.0.1:0`) with a 5-minute timeout, prints the consent URL to stdout, and attempts best-effort browser launch (`xdg-open` on Linux, `open` on macOS, `cmd /c start` on Windows) unless `--no-browser` is passed.
  - Reads OAuth client credentials from `GOOGLE_CLIENT_ID` and `GOOGLE_CLIENT_SECRET` (rejecting partial configuration when only one of the two variables is set, even if `credentials.json` exists), or falls back to `credentials.json` in the config directory (or current working directory).
  - Writes `token.json` (`{"refresh_token": "..."}`) with mode `0600` on Unix (and `0700` on newly created config directories). If `token.json` already exists, prints a notice and keeps a `token.json.bak` copy before overwriting.
- **Cross-platform token directory:** On Linux and macOS, `token.json` is stored under `$XDG_CONFIG_HOME/google-docs-mcp` or `~/.config/google-docs-mcp` (plus optional profile subdirectory). On Windows, it is stored under `%APPDATA%\google-docs-mcp`.
- **Lazy authentication check:** Startup, `initialize`, and `tools/list` succeed without reading `token.json`. Missing or revoked OAuth credentials return an actionable user error instructing the user to run `gworkspace-mcp auth`.
- **Token expiry and HTTP 401 refresh:**
  - When `token.json` contains both `access_token` and `refresh_token` without `expiry_date`, or with an `expiry_date` outside the platform `SystemTime` range, the initial `access_token` is discarded so the first request refreshes via `refresh_token`.
  - HTTP `401` API responses invalidate the cached access token (when a `refresh_token` is available), refresh once, and retry the request once.
- **HTTP request timeouts:** Standard JSON API requests use a 60 s total request timeout, while `multipart/related` uploads (`upload_related`) use a 300 s total request timeout (with 30 s connect and 60 s response read timeouts).

## Input, Path, and Header Validation

- **Resource ID path segment validation:** Tool parameters interpolated into Google API URL paths (`documentId`, `fileId`, `eventId`, `calendarId`, `spreadsheetId`, `messageId`, `replyToMessageId`, `range`) as well as `folderId` in `listFolderContents` reject empty strings, `"."`, and `".."` before making HTTP requests.
- **Email header CR/LF validation and RFC 5322 unfolding:**
  - `sendEmail` and `createDraft` reject `to`, `cc`, `bcc`, and `subject` values containing CR (`\r`) or LF (`\n`) characters.
  - `get_reply_context` unfolds RFC 5322 folded whitespace (`\r?\n[ \t]+` replaced with a single space) in `Message-Id` (`In-Reply-To`) and `References`, while non-folded CR/LF sequences remain rejected before MIME construction.
- **`downloadFile` path validation and atomic staging:**
  - Caller-supplied `savePath` is validated against `GOOGLE_DOCS_MCP_DOWNLOAD_ROOTS` (defaulting to `cwd`, while rejecting `cwd` at or above `$HOME`) and checked for unsafe path segments (`unsafe_segment_below_root`) before making Drive API calls or creating directories.
  - Downloads stream to a `.gwmcp-<rand>.part` file opened with `O_CREAT | O_EXCL | O_NOFOLLOW` and rename atomically on completion; on failure only the `.part` file is removed.
- **`insertImage` local file validation:**
  - Caller-supplied `localImagePath` values are restricted to `.jpg`, `.jpeg`, `.png`, `.gif`, `.bmp`, `.webp`, and `.svg`, confined to the working directory (refusing working directories that contain `$HOME` or when `$HOME` cannot be determined), checked against hidden and unsafe path-segment rules via `guards.rs`, verified as regular files (`O_NOFOLLOW` on Unix), and capped at 50 MiB (`52,428,800` bytes) before any Drive upload, sharing, or Docs API call runs.

## Google Docs & Markdown Behavior

- **`insertDateChip` `date` parsing:** The value is parsed as ISO 8601 within UTC years `0001..=9999`. A date-only value (`YYYY-MM-DD`) resolves to UTC midnight; a value that includes a time component must carry an explicit `Z` or `±HH:MM` designator, and a date-time without one or outside `0001..=9999` UTC is rejected with a user error.

- **`listTabs` (`includeContent: true`):** `TAB_LIST_WITH_CONTENT_FIELDS` requests `documentTab(body(content(paragraph(elements(textRun(content))),table(tableRows(tableCells(content(paragraph(elements(textRun(content))))))))))` on root tabs and across all three `childTabs` levels so `characterCount` reflects paragraph and table text across nested tabs.
- **`modifyText`:** Omits `insertText` when `text` is an empty string (`""`), requires non-empty `text` when targeting an `insertionIndex`, normalizes `\r\n` and `\r` line endings to `\n` before calculating UTF-16 ranges, and validates `linkUrl` via URL parsing (`http`/`https` scheme with host).
- **`insertTableWithData`:** Normalizes `\r\n` and `\r` line endings in cell values to `\n` before computing UTF-16 cell offsets and header bold ranges.
- **`replaceRangeWithMarkdown`:** Rejects markdown that produces zero `batchUpdate` requests (such as whitespace-only or image-only markdown), enforces the `500,000` UTF-16 code-unit limit, and validates `startIndex`/`endIndex` and expanded markdown indices against `i32::MAX` before sending `deleteContentRange`.
- **`updateTableBorders`:** Maps schema `dashStyle` values `"DASHED"` and `"DOTTED"` to Google Docs API v1 `DashStyle` values `"DASH"` and `"DOT"`, and validates `rowEnd` and `columnEnd` against the fetched table's row and column counts before sending `batchUpdate`.

- **`readDocument` with `tabId`:** Requests and preserves `lists` alongside `body` for the selected document tab so ordered and unordered list markers are retained in Markdown output.
- **`replaceDocumentWithMarkdown`:**
  - Rejects whitespace-only markdown (or markdown that yields zero `batchUpdate` requests) before deleting document content.
  - Includes `paragraph(elements(startIndex))` in the Docs API `fields` mask when `preserveTitle: true`, and inserts a trailing newline at `last_end_index - 1` when the target body contains only the title paragraph.
  - When `suggestMode: true`, aggregates `commentUpdateState` and `suggestionResponses` across both the `deleteContentRange` batch and the subsequent insert/format batches.
  - When a live delete succeeded and a subsequent insert/format batch fails, the returned error explicitly states that previous document content was already deleted.
- **Markdown conversion (`pulldown-cmark` + `linkify`):**
  - Normalizes `\r\n` and `\r` line endings to `\n` prior to parsing.
  - Omits `updateParagraphStyle` requests for empty (`endIndex <= startIndex`) paragraph or heading ranges.
  - Autolinking is performed via `linkify` rather than `markdown-it`, which can differ on edge-case fuzzy URLs.
- **`createDocument` with `initialContent`:** Converts Markdown `initialContent` to Docs requests before creating the Drive file.

## Google Sheets Behavior

- **Sheet-qualified A1 ranges:** `formatCells`, `setCellBorders`, `setDropdownValidation`, `createTable`, `updateTableRange`, `createSheetsCellNote`, `listSheetsComments`, and `insertChart` split sheet prefixes on the last `!` and unescape doubled single quotes (`''` to `'`), supporting sheet names that contain `!` or apostrophes.

- **`createTable` column types:** Every column type accepted by the tool schema is sent as `TableColumnProperties.columnType`: `NUMBER` maps to `DOUBLE`, `CHECKBOX` maps to `BOOLEAN`, and `TEXT`, `DATE`, `DROPDOWN`, `PERCENT`, and `CURRENCY` use their own names.
- **`deleteTable` (`deleteData: true`) and `appendTableRows` A1 ranges:** The sheet name is single-quoted in the range sent to `values.clear` and `values.append`, with embedded apostrophes doubled, and the quoted range is echoed in `clearedRange` and `updatedRange`.
- **`formatCells` `fields` mask:** The `repeatCell` request lists only the `userEnteredFormat` subfields supplied in the call (for example `userEnteredFormat.textFormat.bold`), so aspects of the existing cell format that were not passed in are left unchanged.
- **`insertChart`:**
  - `pieChart.domain` and `pieChart.series` hold a `ChartData` value (`sourceRange`) directly.
  - Series of a `BAR` chart use `targetAxis: "BOTTOM_AXIS"`; `COLUMN`, `LINE`, `AREA`, and `SCATTER` use `"LEFT_AXIS"`.
  - Row and column indices are computed with checked arithmetic and column indices are restricted to the Google Sheets grid range `A` through `ZZZ`; out-of-range column letters and overflowing index arguments return a user error instead of producing a `batchUpdate` request.
  - When `sheetName` is omitted (or empty) and `dataRange` includes a sheet prefix, `sheetId` is resolved from that prefix instead of defaulting to the first sheet.
- **`deleteConditionalFormatting`:** Repeated entries in `ruleIndices` are collapsed into a single `deleteConditionalFormatRule` request per index, and the response message lists each distinct index once.

## Google Drive Behavior

- **`getFolderInfo`:** The Drive `files.get` request includes `mimeType` in its `fields` mask, and the folder-type check runs after the API call, so a real folder ID returns its metadata while a non-folder ID returns `The specified ID does not belong to a folder.`
- **Authentication error propagation:** In `src/tools/drive.rs`, `src/tools/drive_ext.rs`, `src/tools/calendar.rs`, `src/tools/misc_ext.rs`, and `src/tools/docs_comments.rs`, an authentication failure that persists after the single token refresh attempt on HTTP `401` is returned unchanged (except after a live write has already succeeded, such as `resolveComment` verification following `PATCH`), matching the handling used by the Docs, Gmail draft, and Gmail attachment tools.
