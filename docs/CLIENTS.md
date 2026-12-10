# MCP Client Configuration

`gworkspace-mcp` runs as a local stdio MCP server when invoked with no arguments. Before configuring a client, complete [SETUP-GOOGLE.md](SETUP-GOOGLE.md) and run `gworkspace-mcp auth` so `token.json` exists in your configuration directory.

## Environment variables

Every client entry below passes the same environment variables to the server:

| Variable | Required | Purpose |
|---|---|---|
| `GOOGLE_CLIENT_ID` | Yes (unless using `credentials.json`) | Desktop OAuth client ID |
| `GOOGLE_CLIENT_SECRET` | Yes (unless using `credentials.json`) | Desktop OAuth client secret |
| `GOOGLE_MCP_PROFILE` | No | Selects a profile subdirectory under the config directory for multiple accounts |
| `GMAIL_ATTACHMENT_ROOTS` | Optional | Path-delimited list of absolute directories from which Gmail drafts may read attachments. Disabled when unset. |
| `GOOGLE_DOCS_MCP_DOWNLOAD_ROOTS` | Optional | Path-delimited list of directories where Drive files and Gmail attachments may be saved. |

Path list delimiter:
- Linux and macOS: `:` (colon), for example `/path/to/attachments:/path/to/other`
- Windows: `;` (semicolon), for example `C:\path\to\attachments;C:\path\to\other`

Security notes for path variables (enforced in `src/guards.rs` and `src/tools/gmail_attach.rs`):
- Entries in `GMAIL_ATTACHMENT_ROOTS` must be absolute paths and must not equal or contain your home directory.
- For `downloadMessageAttachment`, `GOOGLE_DOCS_MCP_DOWNLOAD_ROOTS` must be set explicitly to one or more absolute directories that do not equal or contain your home directory.
- For `downloadFile`, if `GOOGLE_DOCS_MCP_DOWNLOAD_ROOTS` is unset, the server falls back to its working directory, provided that directory does not contain your home directory.

## Binary path note

If `gworkspace-mcp` is on your shell `PATH` but a desktop GUI client cannot find it (common on macOS and Windows), replace `"gworkspace-mcp"` with the full path to the binary, such as `/home/<user>/.local/bin/gworkspace-mcp` on Linux, `/Users/<user>/.local/bin/gworkspace-mcp` on macOS, or `C:\\Users\\<user>\\AppData\\Local\\Programs\\gworkspace-mcp\\gworkspace-mcp.exe` on Windows.

---

## Claude Desktop

Config file location:
- macOS: `~/Library/Application Support/Claude/claude_desktop_config.json`
- Linux: `~/.config/Claude/claude_desktop_config.json`
- Windows: `%APPDATA%\Claude\claude_desktop_config.json`

### Linux / macOS

```json
{
  "mcpServers": {
    "google-workspace": {
      "command": "gworkspace-mcp",
      "env": {
        "GOOGLE_CLIENT_ID": "<client-id>.apps.googleusercontent.com",
        "GOOGLE_CLIENT_SECRET": "<client-secret>",
        "GMAIL_ATTACHMENT_ROOTS": "/path/to/attachments",
        "GOOGLE_DOCS_MCP_DOWNLOAD_ROOTS": "/path/to/downloads"
      }
    }
  }
}
```

### Windows

```json
{
  "mcpServers": {
    "google-workspace": {
      "command": "C:\\Users\\<user>\\AppData\\Local\\Programs\\gworkspace-mcp\\gworkspace-mcp.exe",
      "env": {
        "GOOGLE_CLIENT_ID": "<client-id>.apps.googleusercontent.com",
        "GOOGLE_CLIENT_SECRET": "<client-secret>",
        "GMAIL_ATTACHMENT_ROOTS": "C:\\Users\\<user>\\Documents\\mcp-attachments",
        "GOOGLE_DOCS_MCP_DOWNLOAD_ROOTS": "C:\\Users\\<user>\\Downloads\\mcp-downloads"
      }
    }
  }
}
```

Restart Claude Desktop after saving the file.

---

## Claude Code

Claude Code stores user-scoped servers in `~/.claude.json` (or `%USERPROFILE%\.claude.json` on Windows) and project-scoped servers in `.mcp.json`.

### Linux / macOS

```bash
claude mcp add google-workspace \
  --env GOOGLE_CLIENT_ID="<client-id>.apps.googleusercontent.com" \
  --env GOOGLE_CLIENT_SECRET="<client-secret>" \
  --env GMAIL_ATTACHMENT_ROOTS="/path/to/attachments" \
  --env GOOGLE_DOCS_MCP_DOWNLOAD_ROOTS="/path/to/downloads" \
  -- gworkspace-mcp
```

### Windows (PowerShell)

```powershell
claude mcp add google-workspace `
  --env GOOGLE_CLIENT_ID="<client-id>.apps.googleusercontent.com" `
  --env GOOGLE_CLIENT_SECRET="<client-secret>" `
  --env GMAIL_ATTACHMENT_ROOTS="C:\Users\<user>\Documents\mcp-attachments" `
  --env GOOGLE_DOCS_MCP_DOWNLOAD_ROOTS="C:\Users\<user>\Downloads\mcp-downloads" `
  -- C:\Users\<user>\AppData\Local\Programs\gworkspace-mcp\gworkspace-mcp.exe
```

If you installed with `-AddToPath`, you can use `-- gworkspace-mcp.exe` instead of the full path. Omit the `--env GMAIL_ATTACHMENT_ROOTS=...` or `--env GOOGLE_DOCS_MCP_DOWNLOAD_ROOTS=...` flags if you do not need local attachment reads or downloads.

---

## Cursor

Config file location:
- Linux / macOS (global): `~/.cursor/mcp.json` (or `.cursor/mcp.json` in a project)
- Windows (global): `%USERPROFILE%\.cursor\mcp.json` (or `.cursor\mcp.json` in a project)

### Linux / macOS

```json
{
  "mcpServers": {
    "google-workspace": {
      "command": "gworkspace-mcp",
      "env": {
        "GOOGLE_CLIENT_ID": "<client-id>.apps.googleusercontent.com",
        "GOOGLE_CLIENT_SECRET": "<client-secret>",
        "GMAIL_ATTACHMENT_ROOTS": "/path/to/attachments",
        "GOOGLE_DOCS_MCP_DOWNLOAD_ROOTS": "/path/to/downloads"
      }
    }
  }
}
```

### Windows

```json
{
  "mcpServers": {
    "google-workspace": {
      "command": "C:\\Users\\<user>\\AppData\\Local\\Programs\\gworkspace-mcp\\gworkspace-mcp.exe",
      "env": {
        "GOOGLE_CLIENT_ID": "<client-id>.apps.googleusercontent.com",
        "GOOGLE_CLIENT_SECRET": "<client-secret>",
        "GMAIL_ATTACHMENT_ROOTS": "C:\\Users\\<user>\\Documents\\mcp-attachments",
        "GOOGLE_DOCS_MCP_DOWNLOAD_ROOTS": "C:\\Users\\<user>\\Downloads\\mcp-downloads"
      }
    }
  }
}
```

---

## VS Code

Config file location:
- Workspace: `.vscode/mcp.json`
- Linux (user): `~/.config/Code/User/mcp.json`
- macOS (user): `~/Library/Application Support/Code/User/mcp.json`
- Windows (user): `%APPDATA%\Code\User\mcp.json`

VS Code uses `"servers"` as the top-level key and `"type": "stdio"`.

### Linux / macOS

```json
{
  "servers": {
    "google-workspace": {
      "type": "stdio",
      "command": "gworkspace-mcp",
      "env": {
        "GOOGLE_CLIENT_ID": "<client-id>.apps.googleusercontent.com",
        "GOOGLE_CLIENT_SECRET": "<client-secret>",
        "GMAIL_ATTACHMENT_ROOTS": "/path/to/attachments",
        "GOOGLE_DOCS_MCP_DOWNLOAD_ROOTS": "/path/to/downloads"
      }
    }
  }
}
```

### Windows

```json
{
  "servers": {
    "google-workspace": {
      "type": "stdio",
      "command": "C:\\Users\\<user>\\AppData\\Local\\Programs\\gworkspace-mcp\\gworkspace-mcp.exe",
      "env": {
        "GOOGLE_CLIENT_ID": "<client-id>.apps.googleusercontent.com",
        "GOOGLE_CLIENT_SECRET": "<client-secret>",
        "GMAIL_ATTACHMENT_ROOTS": "C:\\Users\\<user>\\Documents\\mcp-attachments",
        "GOOGLE_DOCS_MCP_DOWNLOAD_ROOTS": "C:\\Users\\<user>\\Downloads\\mcp-downloads"
      }
    }
  }
}
```

---

## Codex CLI

Config file location:
- Linux / macOS: `~/.codex/config.toml`
- Windows: `%USERPROFILE%\.codex\config.toml`

### Linux / macOS

```toml
[mcp_servers.google-workspace]
command = "gworkspace-mcp"

[mcp_servers.google-workspace.env]
GOOGLE_CLIENT_ID = "<client-id>.apps.googleusercontent.com"
GOOGLE_CLIENT_SECRET = "<client-secret>"
GMAIL_ATTACHMENT_ROOTS = "/path/to/attachments"
GOOGLE_DOCS_MCP_DOWNLOAD_ROOTS = "/path/to/downloads"
```

### Windows

```toml
[mcp_servers.google-workspace]
command = "C:\\Users\\<user>\\AppData\\Local\\Programs\\gworkspace-mcp\\gworkspace-mcp.exe"

[mcp_servers.google-workspace.env]
GOOGLE_CLIENT_ID = "<client-id>.apps.googleusercontent.com"
GOOGLE_CLIENT_SECRET = "<client-secret>"
GMAIL_ATTACHMENT_ROOTS = "C:\\Users\\<user>\\Documents\\mcp-attachments"
GOOGLE_DOCS_MCP_DOWNLOAD_ROOTS = "C:\\Users\\<user>\\Downloads\\mcp-downloads"
```

---

## Gemini CLI

Config file location:
- Linux / macOS (global): `~/.gemini/settings.json` (or `.gemini/settings.json` in a project)
- Windows (global): `%USERPROFILE%\.gemini\settings.json` (or `.gemini\settings.json` in a project)

### Linux / macOS

```json
{
  "mcpServers": {
    "google-workspace": {
      "command": "gworkspace-mcp",
      "env": {
        "GOOGLE_CLIENT_ID": "<client-id>.apps.googleusercontent.com",
        "GOOGLE_CLIENT_SECRET": "<client-secret>",
        "GMAIL_ATTACHMENT_ROOTS": "/path/to/attachments",
        "GOOGLE_DOCS_MCP_DOWNLOAD_ROOTS": "/path/to/downloads"
      }
    }
  }
}
```

### Windows

```json
{
  "mcpServers": {
    "google-workspace": {
      "command": "C:\\Users\\<user>\\AppData\\Local\\Programs\\gworkspace-mcp\\gworkspace-mcp.exe",
      "env": {
        "GOOGLE_CLIENT_ID": "<client-id>.apps.googleusercontent.com",
        "GOOGLE_CLIENT_SECRET": "<client-secret>",
        "GMAIL_ATTACHMENT_ROOTS": "C:\\Users\\<user>\\Documents\\mcp-attachments",
        "GOOGLE_DOCS_MCP_DOWNLOAD_ROOTS": "C:\\Users\\<user>\\Downloads\\mcp-downloads"
      }
    }
  }
}
```

---

## Generic stdio client

For any MCP client that launches a local stdio server with a command, argument list, and environment map:

### Linux / macOS

```json
{
  "command": "gworkspace-mcp",
  "args": [],
  "env": {
    "GOOGLE_CLIENT_ID": "<client-id>.apps.googleusercontent.com",
    "GOOGLE_CLIENT_SECRET": "<client-secret>",
    "GOOGLE_MCP_PROFILE": "",
    "GMAIL_ATTACHMENT_ROOTS": "/path/to/attachments",
    "GOOGLE_DOCS_MCP_DOWNLOAD_ROOTS": "/path/to/downloads"
  }
}
```

### Windows

```json
{
  "command": "C:\\Users\\<user>\\AppData\\Local\\Programs\\gworkspace-mcp\\gworkspace-mcp.exe",
  "args": [],
  "env": {
    "GOOGLE_CLIENT_ID": "<client-id>.apps.googleusercontent.com",
    "GOOGLE_CLIENT_SECRET": "<client-secret>",
    "GOOGLE_MCP_PROFILE": "",
    "GMAIL_ATTACHMENT_ROOTS": "C:\\Users\\<user>\\Documents\\mcp-attachments",
    "GOOGLE_DOCS_MCP_DOWNLOAD_ROOTS": "C:\\Users\\<user>\\Downloads\\mcp-downloads"
  }
}
```

Omit `GOOGLE_MCP_PROFILE` (or leave it empty) to use the default profile, and omit `GMAIL_ATTACHMENT_ROOTS` / `GOOGLE_DOCS_MCP_DOWNLOAD_ROOTS` if you do not want to allow local attachment or download paths.

### Manual JSON-RPC stdio check

The server speaks newline-delimited JSON-RPC 2.0 over stdin/stdout (supported MCP protocol versions: `2024-11-05`, `2025-03-26`, `2025-06-18`). You can verify handshake and tool registration by piping these lines to `gworkspace-mcp`:

```json
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"manual-check","version":"0.1.0"}}}
{"jsonrpc":"2.0","method":"notifications/initialized"}
{"jsonrpc":"2.0","id":2,"method":"ping"}
{"jsonrpc":"2.0","id":3,"method":"tools/list"}
```
