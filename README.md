<p align="center">
  <img src="assets/hero.svg" width="100%" alt="Animated example: an agent cursor edits a Google Doc in place. The paragraph date October becomes September, the table cell 40k becomes 42k, and the link draft-spec-v2 becomes final-spec. A side panel lists the documents.batchUpdate requests for each edit and ends with 200 OK, documentId unchanged, while the document URL stays the same.">
</p>

<p align="center">
  A Model Context Protocol server for Google Workspace, written in Rust.<br>
  One static binary, 131 tools, and edits that land in the document you already share.
</p>

<p align="center">
  <img src="https://img.shields.io/badge/license-MIT-1A1A1A?style=flat-square" alt="License: MIT">
  <img src="https://img.shields.io/badge/rust-stable-B5400F?style=flat-square" alt="Written in Rust, stable toolchain">
  <img src="https://img.shields.io/badge/MCP-stdio-1A1A1A?style=flat-square" alt="MCP transport: stdio">
  <img src="https://img.shields.io/badge/tools-131-1A1A1A?style=flat-square" alt="131 tools">
  <img src="https://img.shields.io/badge/platforms-Linux%20%7C%20macOS%20%7C%20Windows-6B6964?style=flat-square" alt="Platforms: Linux, macOS, Windows">
</p>

## What it is

`gworkspace-mcp` gives an AI agent working access to Google Docs, Sheets, Drive, Gmail, Calendar and Apps Script through the [Model Context Protocol](https://modelcontextprotocol.io/). Your MCP client starts the binary and talks to it over stdio; the binary calls Google's APIs directly with your own OAuth token.

It is a Rust rewrite of the npm package [`@a-bonus/google-docs-mcp`](https://www.npmjs.com/package/@a-bonus/google-docs-mcp) (version 2.1.2). The tool names and input schemas are the same, so an agent that already uses the original sees the same 131 tools.

## Why

**It edits the original.** Changes go through `documents.batchUpdate` and the Sheets equivalents, so a paragraph, a table cell or a link changes inside the existing file. The document ID, the URL, the sharing settings and the comment threads stay as they are, and anyone who has the file open sees the edit arrive. Nothing is exported, re-uploaded or re-linked.

**It gets positions right.** Google Docs counts text positions in UTF-16 code units. Index math in this server is done in UTF-16, so edits land in the right place in text that contains emoji, accents or non-Latin scripts.

**It stays small.** A single binary with no runtime to install. It starts in milliseconds and idles at a few megabytes of memory, which matters when an MCP client keeps one server process per session.

**It stays local.** There is no hosted service and no relay. The binary runs on your machine, talks to Google over HTTPS, and keeps `token.json` in your configuration directory.

<p align="center">
  <img src="assets/flow.svg" width="100%" alt="Diagram: on your machine, your agent (any MCP client) spawns the gworkspace-mcp binary and talks to it over stdio with JSON-RPC. The binary keeps token.json locally and calls the Google Docs, Sheets, Drive, Gmail, Calendar and Apps Script APIs over HTTPS with your OAuth credentials. No hosted service or relay sits in between.">
</p>

## Quickstart

You need an OAuth client of type **Desktop app** in your own Google Cloud project. [docs/SETUP-GOOGLE.md](docs/SETUP-GOOGLE.md) walks through it step by step, from creating the project to a first test call, and assumes no prior Google Cloud experience (about 15 minutes).

**1. Install the binary**

Linux and macOS:

```bash
curl -fsSL https://raw.githubusercontent.com/Wagustin/gworkspace-mcp/main/scripts/install.sh | sh
```

Windows (PowerShell):

```powershell
irm https://raw.githubusercontent.com/Wagustin/gworkspace-mcp/main/scripts/install.ps1 | iex
```

Prebuilt binaries for Linux (x86_64, aarch64), macOS (Intel, Apple Silicon) and Windows (x86_64) are attached to each release; the release page lists what each one contains. macOS binaries are not notarized by Apple. If your platform has no archive, the install script says so and prints the `cargo install --git` command to build from source. Manual downloads, checksums, Gatekeeper notes and building from source are in [docs/INSTALL.md](docs/INSTALL.md).

**2. Authorize your Google account**

```bash
export GOOGLE_CLIENT_ID="<client-id>.apps.googleusercontent.com"
export GOOGLE_CLIENT_SECRET="<client-secret>"
gworkspace-mcp auth
```

The command opens Google's consent page, receives the callback on `127.0.0.1`, and writes `token.json` to your configuration directory. For several accounts, run `gworkspace-mcp auth --profile work` and select the profile in the client with `GOOGLE_MCP_PROFILE=work`.

**3. Add it to your MCP client**

```json
{
  "mcpServers": {
    "google-workspace": {
      "command": "gworkspace-mcp",
      "env": {
        "GOOGLE_CLIENT_ID": "<client-id>.apps.googleusercontent.com",
        "GOOGLE_CLIENT_SECRET": "<client-secret>"
      }
    }
  }
}
```

The exact file and key names differ per client; [docs/CLIENTS.md](docs/CLIENTS.md) has ready-to-paste configurations. Then ask your agent for something read-only first, such as listing your Gmail labels or your recent documents.

## Measured footprint

<p align="center">
  <img src="assets/footprint.svg" width="100%" alt="Bar chart, original Node.js package versus this Rust binary, measured on the same machine with the same OAuth token on real read calls. Memory at idle: 231 to 259 MB versus 3.9 to 4.3 MB. Memory after calls: 208 to 280 MB versus 7.6 MB. Startup: 2.8 to 4.2 seconds versus 21 to 25 milliseconds. Install size: 385 MB of node_modules versus a 5.9 to 7.2 MB binary. Latency per call: about 300 ms versus about 285 ms, roughly equal.">
</p>

| Measurement | Node.js original | This binary |
|---|---:|---:|
| Memory at idle | 231–259 MB | 3.9–4.3 MB |
| Memory after tool calls | 208–280 MB | 7.6 MB |
| Startup | 2.8–4.2 s | 21–25 ms |
| Install size | 385 MB (`node_modules`) | 5.9–7.2 MB (one binary) |
| Latency per call | ~300 ms | ~285 ms |

Both servers were run on the same machine with the same OAuth token against real Google data; ranges cover repeated runs. Per-call latency is about the same because the time is spent in Google's API, so speed per call is not what this project improves. What changes is memory, startup and install size.

## What it can do

<p align="center">
  <img src="assets/tools.svg" width="100%" alt="Mosaic of 131 squares, one per tool, grouped by service: Docs 44, Sheets 46, Drive 19, Gmail 14, Calendar 5, Apps Script 3.">
</p>

| Service | Tools | Highlights |
|---|---:|---|
| Docs | 44 | Read as text, JSON or Markdown; insert, delete and replace by range or by search; character and paragraph styles; tables (insert, clone, edit rows); document tabs; comments and suggestions (list, accept, reject); smart chips for dates, people and rich links; Markdown into a range or the whole document |
| Sheets | 46 | Read, write, append and clear ranges, batch writes; cell formatting, borders, conditional formatting, dropdown validation, protected ranges, row groups; native tables; charts; sheet management; comments and cell notes |
| Drive | 19 | Search and list files and folders, create, copy, move, rename, trash, set sharing permissions, download, create documents from templates, native Markdown files |
| Gmail | 14 | List, read and triage messages, labels, trash, download attachments, send replies in thread, drafts with attachments (create, update, send, delete) |
| Calendar | 5 | List, create, update and delete events, and quick-add from a sentence |
| Apps Script | 3 | Create a project bound to a file, read and update its source |

The full list, with a one-line description of each tool, is in [docs/TOOLS.md](docs/TOOLS.md).

## Status and limits

This is a young project. What has been checked, and what has not:

- **Tool surface:** the `tools/list` output exposes all 131 tools with the same names and schemas as the original package, and matching descriptions except for the documented `insertDateChip` `date` description in [docs/DIFFERENCES.md](docs/DIFFERENCES.md). CI compares it against `golden/tools_list.json`.
- **Live reads:** 73 to 75 of 77 read cases against real Google data return the same result as the original. The remaining differences are intentional and listed in [docs/DIFFERENCES.md](docs/DIFFERENCES.md).
- **Tests:** 358 unit tests and 3 smoke tests, all against mocked Google endpoints.
- **Writes have not been tested against live Google APIs yet.** Every write tool is covered by unit tests that check the exact requests it builds, but none has been run end to end against a real account. Try writes on a copy before you point the server at documents that matter, and please report what you find.
- **Transport:** stdio only. There is no HTTP transport.
- **Authentication:** user OAuth only. Service accounts and API keys are not supported.

## Security

The server acts with the full scopes of the token you grant, so it can read, edit and delete what that Google account can, and send email as it. A few guards narrow what it does on your machine:

- Attachments are read only from directories listed in `GMAIL_ATTACHMENT_ROOTS`. When it is unset, attaching local files is refused.
- Downloads are written only below `GOOGLE_DOCS_MCP_DOWNLOAD_ROOTS` (by default the working directory, which is refused when it is your home directory or a parent of it), through a temporary file opened without following symlinks and renamed into place when complete.
- Email headers that contain line breaks are rejected, and resource IDs are checked before they are placed in API URLs.
- Failed requests are retried only for methods that are safe to repeat (GET, HEAD, PUT, DELETE), never for POST or PATCH, so a timeout does not create a duplicate email or a duplicate edit.

The threat model, the scopes and what each guard covers are in [docs/SECURITY-MODEL.md](docs/SECURITY-MODEL.md).

## Documentation

| Document | Contents |
|---|---|
| [docs/INSTALL.md](docs/INSTALL.md) | Install scripts, manual downloads, building from source |
| [docs/SETUP-GOOGLE.md](docs/SETUP-GOOGLE.md) | Step-by-step Google Cloud setup: project, APIs, consent screen, Desktop OAuth client, authorization, remote machines, troubleshooting |
| [docs/CLIENTS.md](docs/CLIENTS.md) | Configuration for MCP clients |
| [docs/TOOLS.md](docs/TOOLS.md) | All 131 tools by service |
| [docs/DIFFERENCES.md](docs/DIFFERENCES.md) | Intentional differences from the original package |
| [docs/SECURITY-MODEL.md](docs/SECURITY-MODEL.md) | Threat model and safeguards |
| [CONTRIBUTING.md](CONTRIBUTING.md) | Building, testing and sending changes |

## Credits and license

This project is a Rust port of [`@a-bonus/google-docs-mcp`](https://www.npmjs.com/package/@a-bonus/google-docs-mcp) 2.1.2. Its tool design, names, schemas and descriptions come from that package and its authors, and this project would not exist without their work. The upstream license is preserved in [LICENSE-UPSTREAM](LICENSE-UPSTREAM) and the attribution in [NOTICE](NOTICE).

This code is released under the [MIT License](LICENSE).

Google Workspace, Google Docs, Google Sheets, Google Drive, Gmail and Google Calendar are trademarks of Google LLC. This project is not affiliated with or endorsed by Google.
