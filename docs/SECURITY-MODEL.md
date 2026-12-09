# Security Model

This document describes the security boundaries and runtime guarantees implemented in `gworkspace-mcp`, based on the implementation in `src/guards.rs`, `src/google.rs`, `src/auth.rs`, and `src/server.rs`.

## Trust boundary and execution model

- **Single-process stdio server:** When run without arguments, `gworkspace-mcp` runs as a single local process on a single-threaded Tokio runtime (`src/main.rs`, `src/server.rs`), reading JSON-RPC 2.0 requests from stdin and writing responses to stdout. It opens no listening network sockets while serving MCP requests.
- **No remote MCP transport:** Only stdio transport is supported. An HTTP/SSE (`httpStream`) server transport is not implemented.
- **User-scoped authority:** The server executes under your OS user account and exercises the OAuth scopes stored in `token.json`. Any MCP client connected to the server process can invoke any of the 131 tools within those granted scopes.
- **Loopback listener only during `auth`:** A temporary HTTP listener on `127.0.0.1` (random port) is started only when you explicitly invoke `gworkspace-mcp auth` to receive the OAuth authorization code redirect.

## Network communication

- **Google APIs only:** In standard builds (without the compile-time `mock-endpoints` feature), `Endpoints::from_env()` in `src/google.rs` always returns `Endpoints::google()`:
  - `https://oauth2.googleapis.com/token`
  - `https://gmail.googleapis.com/gmail/v1`
  - `https://gmail.googleapis.com/upload/gmail/v1`
  - `https://www.googleapis.com/calendar/v3`
  - `https://www.googleapis.com/drive/v3`
  - `https://docs.googleapis.com/v1`
  - `https://sheets.googleapis.com/v4`
  - `https://script.googleapis.com/v1` (derived in `src/tools/misc_ext.rs`)
- **No other outbound calls:** The server makes no telemetry, update-check, or third-party network calls.
- **TLS and timeouts:** HTTP requests use `reqwest` configured with `rustls-tls` (`Cargo.toml`), a 30 s connect timeout, 60 s response read timeout, and 30 s TCP keepalive (`src/google.rs`). Request timeouts are 60 s for standard JSON API calls, 300 s for `multipart/related` uploads (`upload_related`), and 30 s for OAuth token endpoint requests (`src/auth.rs`).

## Credential and token handling

- **Tokens are never printed:** Neither `access_token` nor `refresh_token` values are written to stdout, stderr, or tool output.
- **`token.json` is read-only during server execution:** The MCP server reads `token.json` lazily on the first tool call that requires Google access (`Ctx::client()` in `src/auth.rs`) and never writes or rewrites `token.json`.
- **In-memory token refresh:** When an access token is expired (within a 60 s `EXPIRY_BUFFER_MS` buffer, or missing `expiry_date` when a `refresh_token` is present) or rejected with HTTP `401`, `Auth` exchanges the refresh token for a new access token and stores the updated `access_token`, `expires_at`, and any returned `refresh_token` solely in memory (`Mutex<TokenState>`).
- **File creation permissions:** `gworkspace-mcp auth` writes `token.json` with mode `0600` on Unix.

## Attachment and download root allow-lists

Local filesystem access by tools is restricted to explicit allow-lists in `src/guards.rs`:

### Gmail attachment uploads (`GMAIL_ATTACHMENT_ROOTS`)

- **Fail closed when unset:** `parse_attachment_roots()` refuses all local attachment reads when `GMAIL_ATTACHMENT_ROOTS` is unset or empty, or when `MCP_TRANSPORT` is `"httpStream"`.
- **Absolute paths only:** Entries are split by the OS path delimiter (`:` on Unix, `;` on Windows). Relative paths are rejected.
- **Home directory protection:** Each entry is canonicalized; if `$HOME` (or `%USERPROFILE%` on Windows) cannot be determined as an absolute path, or if any entry equals or contains the home directory (`is_inside(&real_home, &root)`), the configuration is rejected so SSH keys, shell configs, and cloud credentials cannot be exposed.
- **Per-message size cap:** Combined raw attachment size per Gmail message is capped at `ATTACHMENT_BYTE_LIMIT = 18_000_000` bytes (keeping base64 + CRLF encoding under Gmail's 25 MB limit) and checked before reading any file bytes.

### File and attachment downloads (`GOOGLE_DOCS_MCP_DOWNLOAD_ROOTS`)

- **Drive `downloadFile` (`parse_download_roots`):** Uses `GOOGLE_DOCS_MCP_DOWNLOAD_ROOTS` when set. When unset or empty, it defaults to the current working directory (`cwd`), but fails closed if the home directory cannot be determined or if `cwd` equals or contains the home directory.
- **Gmail `downloadMessageAttachment` (`src/tools/gmail_attach.rs`):** Fails closed when `GOOGLE_DOCS_MCP_DOWNLOAD_ROOTS` is unset or empty, requires every entry to be an absolute path, and rejects any entry equal to or containing the home directory.

## Path, symlink, and TOCTOU guards

`src/guards.rs` enforces the following filesystem checks before reading or writing local files:

### Download path validation and atomic staging (`validate_download_path`, `StagedDownload`)

- **Lexical and real-path confinement:** Caller-supplied `savePath` values are normalized lexically (`normalize_lexical`) against `cwd`, and the deepest existing ancestor on disk is canonicalized (`canonicalize_download_target`) with any non-existent tail re-attached. Broken or unreadable symlinks are rejected, and the resolved path must remain strictly inside a canonicalized allowed root (the root directory itself and existing directories are rejected).
- **Unsafe segment rejection (`unsafe_segment_below_root`):** Every path component below the deepest matching root is rejected if it:
  - Contains invisible Unicode characters (`\p{Cf}`, `\p{Zl}`, `\p{Zp}`).
  - Starts with `.` (hidden files/directories such as `.env` or `.git`).
  - Matches `desktop.ini` or `autorun.inf` (case-insensitive).
  - On Windows: contains `:` (NTFS alternate data streams), ends with `.` or space, matches a Windows 8.3 short name (`looks_like_short_name`), or names a DOS/Windows device (`con`, `prn`, `aux`, `nul`, `conin$`, `conout$`, `com0`–`com9`, `lpt0`–`lpt9`, including superscript digits).
- **Post-mkdir re-verification and `O_NOFOLLOW` staging:** `StagedDownload::prepare` creates missing parent directories, re-canonicalizes the parent directory to verify it still lies inside an allowed root, re-checks segments, and creates a unique temporary file `.gwmcp-<24 hex>.part` using `create_new(true)` (`O_CREAT | O_EXCL`) and `O_NOFOLLOW` on Unix.
- **Atomic commit and cleanup:** `commit()` atomically renames `.part` to the destination. `commit_exclusive()` (used when `overwrite: false`) publishes via `hard_link` so an existing file is never overwritten (failing with `AlreadyExists` if one appeared concurrently, or falling back to `create_new` + `O_NOFOLLOW` copy where hard links are unsupported). Dropping `StagedDownload` without committing removes only the `.part` file.

### Attachment read guards (`load_attachments`)

- **Absolute paths and symlink containment:** Every attachment path must be absolute, is canonicalized with `fs::canonicalize`, and must fall inside `GMAIL_ATTACHMENT_ROOTS`. Error messages for missing or out-of-root paths do not leak the resolved symlink target.
- **Pre-open stat and size check:** `fs::metadata` verifies the target is a regular file before opening (avoiding blocking on FIFOs or device nodes) and enforces `ATTACHMENT_BYTE_LIMIT` across all attachments before reading any file.
- **Open-handle verification:** Files are opened with `O_NOFOLLOW | O_NONBLOCK` on Unix; the open file descriptor's metadata is re-checked for `is_file()`, matching `ino()`/`dev()` on Unix, and an exact byte length matching the pre-open stat (`expected_len`).

## HTTP retry policy

Implemented in `src/google.rs` (with the same rule mirrored in `src/tools/misc_ext.rs` for Apps Script) and `src/auth.rs`:

- **Idempotent methods only:** `GET`, `HEAD`, `PUT`, and `DELETE` are retried up to `MAX_RETRY_ATTEMPTS = 3` attempts on HTTP `408`, `429`, `5xx`, or retryable `reqwest` connect/timeout/request errors, using exponential backoff (`100 ms * 2^attempt` plus random jitter up to half the base delay).
- **Never retry `POST` or `PATCH`:** Mutating `POST` and `PATCH` requests (including `upload_related`, `documents.batchUpdate`, `sendEmail`, and event creation/patching) are never retried on transient HTTP or transport errors so a timeout cannot cause duplicate emails or duplicate document edits.
- **Token refresh and single `401` retry:** OAuth refresh `POST` requests to `oauth2.googleapis.com/token` are idempotent and retry up to `MAX_REFRESH_ATTEMPTS = 3` times on `408`/`429`/`5xx` or retryable transport errors (`src/auth.rs`). On HTTP `401` from a Google API, any request (including `POST`, `PATCH`, and `upload_related`) invalidates the cached access token, refreshes once, and retries at most once (`!auth_refreshed`).

## Unsupported features

- **Service accounts are not supported:** `SERVICE_ACCOUNT_PATH`, `GOOGLE_IMPERSONATE_USER`, and JWT service-account keys are not supported. `src/auth.rs` accepts only OAuth 2.0 client credentials (`GOOGLE_CLIENT_ID` / `GOOGLE_CLIENT_SECRET` or a JSON file containing an `"installed"` or `"web"` section) and explicitly rejects service-account key files.
- **API keys are not supported.**
- **HTTP server transport (`httpStream`) is not supported.**
