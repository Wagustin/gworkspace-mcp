# Google Cloud and OAuth setup

This guide creates the OAuth 2.0 credentials that `gworkspace-mcp` needs, authorizes one or more Google accounts, and verifies the result. It takes about ten minutes and requires no administrator rights for a personal Google account. If your account is managed by an organization, an administrator may block third-party OAuth apps.

The server never asks Google for credentials on its own: you create your own OAuth client, and the token is stored on your machine.

## Before you start

- A Google account.
- The `gworkspace-mcp` binary on your `PATH`. Check with `gworkspace-mcp --version`.
- A web browser on the same machine that runs the `auth` command (see [Step 6](#step-6-authorize)).

## Step 1: Create a Google Cloud project

1. Open the [Google Cloud console](https://console.cloud.google.com/) and sign in.
2. Open the project picker at the top of the page and select **New Project**.
3. Give the project a name, for example `gworkspace-mcp`, and select **Create**.
4. Wait for the project to be created and make sure it is the selected project.

## Step 2: Enable the APIs

Each tool can only call an API that is enabled in the project that owns the OAuth client.

1. Open **APIs & Services > Library**.
2. Search for and enable each of these APIs:
   - Gmail API
   - Google Calendar API
   - Google Drive API
   - Google Docs API
   - Google Sheets API

The three Apps Script tools (`createAppsScriptProject`, `getAppsScriptContent`, `updateAppsScriptContent`) use the Apps Script API. That API is not enabled in the Cloud console; it is a per-account setting at [script.google.com/home/usersettings](https://script.google.com/home/usersettings). Enable it only if you plan to use those tools.

## Step 3: Configure the OAuth consent screen

1. Open **APIs & Services > OAuth consent screen**.
2. Set **User type** to **External**. Internal is only available for Google Workspace organizations and limits the app to your own organization.
3. Fill in the required fields: app name, user support email, and developer contact email. A privacy policy URL and terms of service URL are not required for personal use.
4. On **Audience** (or **Test users**, depending on the console layout), add the Google account you will sign in with as a test user.
5. Leave the publishing status at **Testing** for now.

### Scopes

The authorization request asks for these scopes:

| Scope | Used for |
|---|---|
| `https://www.googleapis.com/auth/documents` | Reading and editing Google Docs |
| `https://www.googleapis.com/auth/drive` | Listing, creating, renaming, sharing, downloading, and deleting Drive files |
| `https://www.googleapis.com/auth/spreadsheets` | Reading and editing Google Sheets |
| `https://www.googleapis.com/auth/gmail.modify` | Reading, drafting, sending, labeling, and trashing Gmail messages and attachments |
| `https://www.googleapis.com/auth/calendar.events` | Listing, creating, updating, and deleting Calendar events |
| `https://www.googleapis.com/auth/script.projects` | The Apps Script tools |
| `https://www.googleapis.com/auth/script.external_request` | Apps Script projects that call external services |

These scopes are broad. A token granted to this server can read and modify every document, spreadsheet, Drive file, and Gmail message in the account, and can send email on its behalf. Use a dedicated Google account if that is not what you want.

### Testing mode expires refresh tokens after 7 days

While the publishing status is **Testing**, Google issues refresh tokens that expire after seven days. When that happens, tool calls fail with a message saying the authorization may have expired or been revoked, and you have to run `gworkspace-mcp auth` again.

To avoid re-authorizing every week, set the publishing status to **In production** on the OAuth consent screen. Google may require verification for apps that request sensitive or restricted scopes and are used by people outside your organization, and an unverified app in production shows a warning during consent. Publishing is a one-click change in the console; the exact review requirements are Google's and can change.

## Step 4: Create the Desktop OAuth client

1. Open **APIs & Services > Credentials**.
2. Select **Create credentials > OAuth client ID**.
3. Set **Application type** to **Desktop app**. The `auth` command redirects to a loopback address on a random port, which Desktop clients allow.
4. Give the client a name and select **Create**.
5. Select **Download JSON** and keep the file. It contains a `client_id` and a `client_secret` inside an `installed` section.

Service account keys and API keys do not work. The credentials loader rejects a file that has no `installed` or `web` section.

## Step 5: Provide the credentials

The server needs the client ID and secret to refresh access tokens. There are two ways to provide them; pick one.

### Option A: environment variables (recommended)

```bash
export GOOGLE_CLIENT_ID="<client-id>.apps.googleusercontent.com"
export GOOGLE_CLIENT_SECRET="<client-secret>"
```

MCP clients pass these in the server's `env` block; see [CLIENTS.md](CLIENTS.md).

### Option B: credentials.json in the config directory

Save the JSON file you downloaded, unmodified, as `credentials.json` in the configuration directory:

| Platform | Configuration directory |
|---|---|
| Linux, macOS | `$XDG_CONFIG_HOME/google-docs-mcp`, or `~/.config/google-docs-mcp` when `XDG_CONFIG_HOME` is not set |
| Windows | `%APPDATA%\google-docs-mcp` |

With a profile, the file goes into the profile subdirectory instead (see [Multiple accounts](#multiple-accounts)).

Set both variables or neither. A half-configured environment is reported as an error rather than silently ignored.

## Step 6: Authorize

Run:

```bash
gworkspace-mcp auth
```

The command:

1. Prints the Google consent URL and tries to open it in your browser.
2. Listens on `127.0.0.1` on a randomly chosen port for the OAuth callback. The port is part of the redirect URI in the printed URL.
3. Exchanges the authorization code for tokens.
4. Writes `token.json` into the configuration directory (or the profile subdirectory) with mode `0600` on Unix, and prints the path.

Sign in with the account you added as a test user, review the scopes, and select **Continue** or **Allow**. The browser tab reports success and can be closed.

Options:

| Option | Effect |
|---|---|
| `--profile NAME` | Stores the token in the `NAME` subdirectory of the configuration directory |
| `--no-browser` | Prints the consent URL without trying to launch a browser |

Because the callback is delivered to `127.0.0.1` on the machine that runs the command, the browser that completes consent must be able to reach that loopback address. For a remote machine, forward the port shown in the consent URL, or run the command locally.

## Step 7: Verify

`gworkspace-mcp --version` confirms the binary runs. It does not confirm the authorization, because the server only reads `token.json` when a tool first needs Google: `initialize` and `tools/list` succeed without any credentials.

To verify end to end, configure an MCP client (see [CLIENTS.md](CLIENTS.md)) and ask it to run a read-only tool such as `listLabels`, `listDocuments`, or `listSpreadsheets`. The tool should return data from your account. If it returns an error instead, the message names the problem and the file involved; see [Troubleshooting](#troubleshooting).

You can also drive the server by hand over stdio; the [generic example in CLIENTS.md](CLIENTS.md#generic-stdio-client) shows the JSON-RPC lines.

## Multiple accounts

Each profile is a separate token file, so one machine can hold several Google accounts.

```bash
gworkspace-mcp auth --profile work
gworkspace-mcp auth --profile personal
```

Tokens land in `<config dir>/work/token.json` and `<config dir>/personal/token.json`.

The server picks the profile from the `GOOGLE_MCP_PROFILE` environment variable, so add it to the `env` block of the MCP client entry:

```json
"env": {
  "GOOGLE_CLIENT_ID": "<client-id>.apps.googleusercontent.com",
  "GOOGLE_CLIENT_SECRET": "<client-secret>",
  "GOOGLE_MCP_PROFILE": "work"
}
```

A profile name may contain only letters, digits, hyphens, and underscores; anything else is rejected. One server process serves one account. To use two accounts at once, add two server entries with different names and different `GOOGLE_MCP_PROFILE` values.

## Re-authorizing and revoking

- **Expired or revoked token:** run `gworkspace-mcp auth` again (add `--profile NAME` to replace a specific profile).
- **Full revocation:** remove the app at [myaccount.google.com/permissions](https://myaccount.google.com/permissions), then delete `token.json` from the configuration directory.

## Troubleshooting

| Message or symptom | Cause | Fix |
|---|---|---|
| `No saved OAuth token found at <path>` | Not authorized yet, or the server is using a different profile | Run `gworkspace-mcp auth`, with the same `--profile` as `GOOGLE_MCP_PROFILE` |
| `GOOGLE_CLIENT_ID is set but GOOGLE_CLIENT_SECRET is not` (or the reverse) | Only one of the two variables is set | Set both, or unset both and use `credentials.json` |
| `No OAuth credentials found` | Neither the variables nor `credentials.json` are present | Set the variables or save the downloaded JSON as `credentials.json` in the configuration directory |
| `<file> has no "installed" or "web" section` | The file is a service account key or an API key | Create an OAuth client ID of type Desktop app and download its JSON |
| `<file> is missing client_id and client_secret` | The file was edited or truncated | Download the OAuth client JSON again and save it unmodified |
| Token refresh failed with `invalid_grant`, or "your authorization may have expired or been revoked" | The 7-day Testing-mode expiry, or the grant was revoked | Run `gworkspace-mcp auth` again; publish the app to stop the weekly expiry |
| HTTP 403 with `accessNotConfigured` or "API not enabled" | The API for that tool is not enabled in the project | Enable it in **APIs & Services > Library**, then retry |
| HTTP 403 "Permission denied. Confirm the ... scope was granted" | The grant is missing a scope, for example after the scope list changed | Run `gworkspace-mcp auth` again and accept every scope |
| `redirect_uri_mismatch` | The client is not a Desktop app, or the redirect URI was changed | Create a Desktop app client and do not edit the redirect URI |
| The browser shows a connection error after consent | The browser cannot reach `127.0.0.1` on the machine running `auth` | Complete consent in a browser on that machine, or forward the port |
| `The Apps Script API is turned off for this Google account` | Apps Script API is disabled for the account | Enable it at [script.google.com/home/usersettings](https://script.google.com/home/usersettings) |
| `Access blocked: ... has not completed the Google verification process` | The signing-in account is not a test user of a Testing app | Add the account under test users, or publish the app |
