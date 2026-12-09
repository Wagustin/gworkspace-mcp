# Google Cloud and OAuth setup

This guide walks through creating your own Google Cloud project, configuring OAuth 2.0 consent, creating a Desktop OAuth client, authorizing one or more Google accounts, and verifying the setup with a real API call. Expect about 15 minutes; no billing account or credit card is required. If your Google account is managed by a Google Workspace organization, an administrator may block third-party OAuth apps.

The Google Cloud console changes its labels often. Where this guide names a button or page, the current label may differ slightly; the links go straight to the right page.

## Overview

1. [Create a Google Cloud project](#step-1-create-a-google-cloud-project)
2. [Enable the APIs](#step-2-enable-the-apis)
3. [Configure the consent screen (Google Auth Platform)](#step-3-configure-the-consent-screen-google-auth-platform)
4. [Create the Desktop OAuth client](#step-4-create-the-desktop-oauth-client)
5. [Give the client to gworkspace-mcp](#step-5-give-the-client-to-gworkspace-mcp)
6. [Authorize your account](#step-6-authorize-your-account)
7. [Verify](#step-7-verify)
8. [Connect an MCP client](CLIENTS.md)

## Before you start

- A Google account (personal `@gmail.com` or Google Workspace).
- A working `gworkspace-mcp` binary (`gworkspace-mcp --version` prints the version; see [INSTALL.md](INSTALL.md)).
- A web browser on the same machine that runs `gworkspace-mcp auth`, or SSH access to forward a local port (see [Remote machines and SSH](#remote-machines-and-ssh)).
- If you do not want to grant an agent access to your primary mail and Drive, use a dedicated Google account.

## Step 1: Create a Google Cloud project

`gworkspace-mcp` never ships shared OAuth keys. Every user creates a project in Google Cloud so quotas and tokens belong to that project alone.

1. Open [Create a project](https://console.cloud.google.com/projectcreate) in the Google Cloud console and sign in. Accept the terms of service if prompted.
2. Enter a **Project name**, for example `gworkspace-mcp`.
3. Leave **Location** (organization) at the default (`No organization` on personal accounts).
4. Select **Create** (or similar) and wait for the creation notification.
5. Select the new project in the project selector at the top of the page.

Google Cloud assigns a globally unique **Project ID** alongside the display name and puts it in console URLs. You do not need to enter the project ID anywhere in `gworkspace-mcp`. None of the APIs used by this server require a billing account.

## Step 2: Enable the APIs

Each tool calls a Google API that must be enabled on the project that owns your OAuth client.

Confirm the new project is selected at the top of the page, then open the combined enablement flow to turn on all six APIs at once:

[Enable all six APIs in Google Cloud](https://console.cloud.google.com/flows/enableapi?apiid=docs.googleapis.com,sheets.googleapis.com,drive.googleapis.com,gmail.googleapis.com,calendar-json.googleapis.com,script.googleapis.com)

Review the selected project, select **Next** / **Enable** (or similar), and wait for activation. Alternatively, enable them individually from the API Library:

| API | Library link | Needed for |
|---|---|---|
| Google Docs API | [docs.googleapis.com](https://console.cloud.google.com/apis/library/docs.googleapis.com) | Docs tools |
| Google Sheets API | [sheets.googleapis.com](https://console.cloud.google.com/apis/library/sheets.googleapis.com) | Sheets tools |
| Google Drive API | [drive.googleapis.com](https://console.cloud.google.com/apis/library/drive.googleapis.com) | Drive tools, listing and searching Docs and Sheets, comments, exports, and downloads |
| Gmail API | [gmail.googleapis.com](https://console.cloud.google.com/apis/library/gmail.googleapis.com) | Gmail tools |
| Google Calendar API | [calendar-json.googleapis.com](https://console.cloud.google.com/apis/library/calendar-json.googleapis.com) | Calendar tools |
| Apps Script API | [script.googleapis.com](https://console.cloud.google.com/apis/library/script.googleapis.com) | Only the three Apps Script tools (`createAppsScriptProject`, `getAppsScriptContent`, `updateAppsScriptContent`) |

Enable all six even if you do not plan to use every service right away. Enabling an API costs nothing and avoids HTTP 403 `SERVICE_DISABLED` errors later.

If you have the `gcloud` CLI installed, this command enables the same six APIs:

```bash
gcloud services enable docs.googleapis.com sheets.googleapis.com drive.googleapis.com gmail.googleapis.com calendar-json.googleapis.com script.googleapis.com --project <project-id>
```

API enablement can take a few minutes to propagate.

### Apps Script: one more switch

Using the three Apps Script tools requires two separate switches:

1. Enable **Apps Script API** (`script.googleapis.com`) on your Google Cloud project above. Without this, calls fail with HTTP 403 `SERVICE_DISABLED`.
2. Open [script.google.com/home/usersettings](https://script.google.com/home/usersettings) while signed in with the Google account you plan to authorize, and turn **Google Apps Script API** on. Without this per-account toggle, calls fail with `The Apps Script API is turned off for this Google account`.

Skip this subsection if you do not plan to use the Apps Script tools.

## Step 3: Configure the consent screen (Google Auth Platform)

Open [Google Auth Platform Overview](https://console.cloud.google.com/auth/overview) and select **Get started** (or similar) if the project is not configured yet. In older console layouts this section appears under **APIs & Services > OAuth consent screen**.

### Branding

On the initial **App information** / **Branding** step:

1. Set **App name**, for example `gworkspace-mcp (personal)`.
2. Set **User support email** to your email address.
3. Set **Developer contact information** email to your email address.
4. Leave the app logo, homepage, privacy policy, and terms of service links empty. Uploading a logo triggers Google brand verification.

### Audience

1. Select **External**. (**Internal** is only available in Google Workspace organizations and limits access to accounts in that organization; if you are a Workspace admin and only your organization's accounts will use the server, **Internal** avoids both the 7-day token expiry and the unverified-app warning.)
2. Finish the initial wizard. New External apps start with publishing status **Testing**.
3. Open [Google Auth Platform Audience](https://console.cloud.google.com/auth/audience), select **Add users** (or similar) under **Test users**, and add the Google account you will sign in with. A Testing app allows up to 100 test users.

### Data Access

You do not need to add scopes in [Google Auth Platform Data Access](https://console.cloud.google.com/auth/scopes) for personal use. `gworkspace-mcp` requests the scopes it needs at authorization time. Configuring scopes on that page is only needed when preparing an app for Google verification.

### What the scopes allow

`gworkspace-mcp auth` requests these seven OAuth scopes:

| Scope | Google classification | Used for |
|---|---|---|
| `https://www.googleapis.com/auth/documents` | Sensitive | Reading and editing Google Docs |
| `https://www.googleapis.com/auth/drive` | Restricted | Listing, creating, renaming, sharing, downloading, and deleting Drive files |
| `https://www.googleapis.com/auth/spreadsheets` | Sensitive | Reading and editing Google Sheets |
| `https://www.googleapis.com/auth/gmail.modify` | Restricted | Reading, drafting, sending, labeling, and trashing Gmail messages and attachments |
| `https://www.googleapis.com/auth/calendar.events` | Sensitive | Listing, creating, updating, and deleting Calendar events |
| `https://www.googleapis.com/auth/script.projects` | Sensitive | Creating, reading, and updating Apps Script projects |
| `https://www.googleapis.com/auth/script.external_request` | See Data Access | Apps Script projects that call external services |

These scopes are broad. A token granted to this server can read and modify every document, spreadsheet, Drive file, and Gmail message in the account, and can send email on its behalf.

### Testing vs. In production

| Aspect | Testing | In production (unverified) |
|---|---|---|
| Who can authorize | Only accounts listed under **Test users** (others see `Access blocked: ... has not completed the Google verification process`) | Up to 100 users total for an unverified app using sensitive or restricted scopes |
| Refresh-token lifetime | Expires after 7 days (when scopes beyond basic profile are requested); requires running `gworkspace-mcp auth` every week | Does not expire after 7 days |
| Consent screen warning | Test users may continue without the full unverified warning, or see a test-mode prompt | Shows `Google hasn't verified this app`; select **Advanced** and **Go to <app name> (unsafe)** (or similar) |
| Google verification | Not required | Not required for personal use; full verification of restricted scopes (Gmail, Drive) requires a third-party security audit |

Recommended workflow: authorize and verify everything while in **Testing**, then open [Audience](https://console.cloud.google.com/auth/audience) and select **Publish app** (or similar) to switch to **In production** without submitting the app for verification. That stops the 7-day refresh-token expiry. You can switch back later with **Back to testing** if needed.

Even in **In production**, Google invalidates a refresh token when:

- You revoke the app's access in your Google Account settings.
- You change your Google Account password (applies when Gmail scopes are granted).
- The refresh token goes unused for 6 months.
- You authorize more than 100 refresh tokens for the same OAuth client and account (each `gworkspace-mcp auth` run issues a new refresh token and invalidates the oldest one past 100).
- You delete the OAuth client or delete/rotate the client secret it was issued with.

## Step 4: Create the Desktop OAuth client

1. Open [Google Auth Platform Clients](https://console.cloud.google.com/auth/clients) and select **Create client** (or **APIs & Services > Credentials > Create credentials > OAuth client ID** in older console layouts).
2. Set **Application type** to **Desktop app**. Do not choose **Web application** (it causes `Error 400: redirect_uri_mismatch`); Desktop clients accept loopback redirects to `127.0.0.1` on any port and have no redirect URI field.
3. Give the client a name, for example `gworkspace-mcp-desktop`, and select **Create** (or similar).
4. In the creation dialog, select **Download JSON** immediately. The console may display the client secret only at creation time; if you lose it later, add a new secret on the client's page (**Add secret** or similar). The downloaded file is named `client_secret_<...>.json` and contains an `installed` section.

Keep the downloaded JSON private and never commit it to git. Google does not treat Desktop OAuth client secrets as strictly confidential, but anyone with the file can identify your Google Cloud project and spend its quota. Service account keys and API keys do not work; the credentials loader rejects any JSON file without an `installed` or `web` section.

## Step 5: Give the client to gworkspace-mcp

The server needs your `client_id` and `client_secret` both during `gworkspace-mcp auth` and whenever it refreshes an expired access token. Choose one option.

### Option A: Environment variables

Copy `client_id` and `client_secret` from the downloaded JSON (or from the client page in Google Auth Platform). Environment variables take precedence over any `credentials.json` file. Set both variables or neither; setting only one is rejected as an error.

Linux and macOS (`bash` / `zsh`):

```bash
export GOOGLE_CLIENT_ID="<client-id>.apps.googleusercontent.com"
export GOOGLE_CLIENT_SECRET="<client-secret>"
```

Windows (PowerShell):

```powershell
$env:GOOGLE_CLIENT_ID = "<client-id>.apps.googleusercontent.com"
$env:GOOGLE_CLIENT_SECRET = "<client-secret>"
```

Your MCP client must also pass `GOOGLE_CLIENT_ID` and `GOOGLE_CLIENT_SECRET` in the server's `env` block when starting `gworkspace-mcp`; see [CLIENTS.md](CLIENTS.md).

### Option B: Save as credentials.json

Save the downloaded JSON unmodified as `credentials.json` in the configuration directory:

| Platform | Path |
|---|---|
| Linux | `~/.config/google-docs-mcp/credentials.json` (or `$XDG_CONFIG_HOME/google-docs-mcp/credentials.json`) |
| macOS | `~/.config/google-docs-mcp/credentials.json` (uses `~/.config`, not `~/Library`) |
| Windows | `%APPDATA%\google-docs-mcp\credentials.json` |

Linux and macOS:

```bash
mkdir -p ~/.config/google-docs-mcp
mv ~/Downloads/client_secret_*.json ~/.config/google-docs-mcp/credentials.json
chmod 600 ~/.config/google-docs-mcp/credentials.json
```

Windows (PowerShell):

```powershell
New-Item -ItemType Directory -Force "$env:APPDATA\google-docs-mcp" | Out-Null
Move-Item "$HOME\Downloads\client_secret_*.json" "$env:APPDATA\google-docs-mcp\credentials.json"
```

When environment variables are not set, `gworkspace-mcp` searches for `credentials.json` in this order:

1. `<config dir>/<profile>/credentials.json` (when using a profile)
2. `<config dir>/credentials.json`
3. `./credentials.json` in the current working directory

Do not rely on `./credentials.json` when running through an MCP client, because each client starts the server in a different working directory. The `google-docs-mcp` directory name is kept for compatibility with the upstream project (see [DIFFERENCES.md](DIFFERENCES.md)).

## Step 6: Authorize your account

Run:

```bash
gworkspace-mcp auth
```

The command:

1. Prints a Google authorization URL using PKCE (`S256`), `access_type=offline`, and `prompt=consent`.
2. Tries to open the URL in your default browser (unless `--no-browser` is passed).
3. Listens on `127.0.0.1` on a randomly chosen ephemeral port and waits up to 5 minutes for the OAuth callback.
4. Exchanges the authorization code for a refresh token.
5. Backs up any existing `token.json` to `token.json.bak` and writes `token.json` (with mode `0600` on Unix) containing the refresh token.

In your browser:

1. Choose the Google account you want to authorize (it must be listed under **Test users** while the app is in **Testing**).
2. If Google displays **Google hasn't verified this app**, select **Advanced** and **Go to <app name> (unsafe)** (or **Continue**, depending on the screen).
3. On the permissions screen, select **Select all** (or check every scope box). If you leave any checkbox unchecked, tools in that service will fail with permission denied.
4. Confirm to finish; the browser tab shows `Authorization successful!` and can be closed.

In the terminal, confirm the output ends with:

```text
Token saved to <path>
Authorization complete. Granted scopes: ...
```

Check that all seven scopes appear in `Granted scopes`.

Options and environment variables:

| Option or variable | Effect |
|---|---|
| `--profile NAME` | Stores `token.json` in the `NAME` subdirectory of the configuration directory |
| `--no-browser` | Prints the authorization URL without trying to open a browser |
| `GOOGLE_MCP_PROFILE` | Sets the profile used by `gworkspace-mcp` and `gworkspace-mcp auth` (when `--profile` is omitted) |

### Remote machines and SSH

The OAuth callback goes to `127.0.0.1` on the machine running `gworkspace-mcp auth`, so the browser completing consent must be able to reach that loopback port.

1. On the remote machine, run:

   ```bash
   gworkspace-mcp auth --no-browser
   ```

2. Copy the printed URL and read the port number from the `redirect_uri` query parameter (`redirect_uri=http%3A%2F%2F127.0.0.1%3A<PORT>`, where `%3A` is `:`): for example, `http%3A%2F%2F127.0.0.1%3A43215` means port `43215`.
3. On your local machine, in a second terminal, open an SSH tunnel before the 5-minute timeout expires:

   ```bash
   ssh -N -L <PORT>:127.0.0.1:<PORT> user@server
   ```

4. Open the copied URL in your local browser and approve consent. The browser redirects to `127.0.0.1:<PORT>`, the SSH tunnel forwards the request to the remote machine, and `gworkspace-mcp auth` saves `token.json` on the server.
5. Close the SSH tunnel with `Ctrl+C`.

Alternative without an SSH tunnel: run `gworkspace-mcp auth` on your local machine with the same OAuth client, then copy `token.json` (and `credentials.json`, or set `GOOGLE_CLIENT_ID` and `GOOGLE_CLIENT_SECRET`) into the remote server's configuration directory with mode `0600`. A token only works with the OAuth client ID that issued it.

### Multiple accounts

Each profile stores a separate `token.json` inside a named subdirectory, so one machine can hold several Google accounts:

```bash
gworkspace-mcp auth --profile work
gworkspace-mcp auth --profile personal
```

Tokens are saved at `<config dir>/work/token.json` and `<config dir>/personal/token.json`.

To select a profile when running the server, set `GOOGLE_MCP_PROFILE` in the MCP client's `env` block:

```json
"env": {
  "GOOGLE_CLIENT_ID": "<client-id>.apps.googleusercontent.com",
  "GOOGLE_CLIENT_SECRET": "<client-secret>",
  "GOOGLE_MCP_PROFILE": "work"
}
```

A profile name may contain only ASCII letters, digits, hyphens (`-`), and underscores (`_`). One server process serves one account; to use two accounts simultaneously, configure two MCP server entries with different names and different `GOOGLE_MCP_PROFILE` values.

## Step 7: Verify

`gworkspace-mcp --version` only checks that the binary runs. `initialize` and `tools/list` also succeed without any credentials, because `gworkspace-mcp` loads `token.json` lazily on the first tool call. To verify your Google Cloud and OAuth setup end to end, call a read-only tool.

On Linux and macOS, you can send a real read-only `listDocuments` call over stdio (the trailing `sleep` keeps stdin open long enough for the API response to arrive before EOF):

```bash
(
  printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"setup-check","version":"0"}}}'
  printf '%s\n' '{"jsonrpc":"2.0","method":"notifications/initialized"}'
  printf '%s\n' '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"listDocuments","arguments":{}}}'
  sleep 10
) | gworkspace-mcp
```

Expected result: the JSON-RPC response with `"id":2` contains a document list (which may be empty) and does not have `"isError":true`. To test Gmail instead, replace `listDocuments` with `listLabels`. To test a named profile, prepend `GOOGLE_MCP_PROFILE=work` before `gworkspace-mcp`.

On Windows (or as an alternative on any OS), add `gworkspace-mcp` to your MCP client using [CLIENTS.md](CLIENTS.md) and ask it to list your Google Docs (`listDocuments`) or Gmail labels (`listLabels`).

Before moving on, verify every item:

- [ ] Google Cloud project created
- [ ] All six APIs enabled on the project (plus the account toggle at `script.google.com/home/usersettings` if using Apps Script)
- [ ] Consent screen configured with your account in **Test users**, or published to **In production**
- [ ] **Desktop app** OAuth client created and JSON downloaded
- [ ] `GOOGLE_CLIENT_ID` and `GOOGLE_CLIENT_SECRET` set, or `credentials.json` saved in the configuration directory
- [ ] `gworkspace-mcp auth` completed and verified with a live `listDocuments` or `listLabels` call

## Re-authorizing and revoking

- **Expired or revoked token:** run `gworkspace-mcp auth` again (pass `--profile NAME` to replace a specific profile; the previous `token.json` is backed up to `token.json.bak`).
- **Revoke access from your Google Account:** remove the app at [myaccount.google.com/connections](https://myaccount.google.com/connections) (or [myaccount.google.com/permissions](https://myaccount.google.com/permissions)), then delete `token.json` from your configuration directory.
- **Revoke all tokens for a client:** deleting the OAuth client on [Google Auth Platform Clients](https://console.cloud.google.com/auth/clients) immediately invalidates every token issued for that client.

## Troubleshooting

| Message or symptom | Cause | Fix |
|---|---|---|
| `No saved OAuth token found at <path>` | Not authorized yet, or the server is using a different profile | Run `gworkspace-mcp auth` with the same `--profile` as `GOOGLE_MCP_PROFILE` |
| `GOOGLE_CLIENT_ID is set but GOOGLE_CLIENT_SECRET is not` (or the reverse) | Only one of the two environment variables is set | Set both variables, or unset both and use `credentials.json` |
| `No OAuth credentials found` | Neither the environment variables nor `credentials.json` are present | Follow [Step 5](#step-5-give-the-client-to-gworkspace-mcp) |
| `<file> is not valid JSON` | `credentials.json` was truncated or edited | Re-download the client JSON and save it unmodified |
| `<file> has no "installed" or "web" section` | File is a service account key or API key | Create a **Desktop app** OAuth client in [Step 4](#step-4-create-the-desktop-oauth-client) |
| `<file> is missing client_id and client_secret` | `credentials.json` was edited or incomplete | Re-download the client JSON and save it unmodified |
| `Error 400: redirect_uri_mismatch` | Client type is **Web application** instead of **Desktop app** | Create a **Desktop app** client in [Step 4](#step-4-create-the-desktop-oauth-client) |
| `Error 401: invalid_client` or "The OAuth client was not found" | Client ID or secret mistyped, client deleted, or env vars point to another project | Copy the values again; remember env vars override `credentials.json` |
| `Error 403: access_denied` or `Access blocked: <app> has not completed the Google verification process` | Signing-in account is not listed as a test user on a **Testing** app | Add the account in [Audience](https://console.cloud.google.com/auth/audience) or publish the app |
| `Google hasn't verified this app` | Expected for an unverified app in **In production** | Select **Advanced** > **Go to <app> (unsafe)** (or similar) |
| `This app is blocked` or organization admin block | Google Workspace administrator policy blocks third-party apps | Use a personal account, or ask your Workspace admin to allow your client ID |
| `Timed out waiting for OAuth authorization callback after 5 minutes.` | Consent was not completed within 5 minutes | Run `gworkspace-mcp auth` again |
| Browser shows a connection error after consenting | Browser cannot reach `127.0.0.1:<port>` on the machine running `auth` | Open the URL on that machine or forward the port via [SSH](#remote-machines-and-ssh) |
| `Google OAuth token refresh failed (invalid_grant...)` or "Your authorization may have expired or been revoked" | 7-day Testing expiry, revoked grant, password change, >100 refresh tokens, or rotated/deleted client secret | Run `gworkspace-mcp auth` again; publish the app to stop the 7-day expiry |
| HTTP 403 `SERVICE_DISABLED`, `accessNotConfigured`, or `<X> API has not been used in project <N> before or it is disabled` | The API for that tool is not enabled on your project | Enable it via [Step 2](#step-2-enable-the-apis) and wait a few minutes |
| HTTP 403 `insufficientPermissions`, `ACCESS_TOKEN_SCOPE_INSUFFICIENT`, or `Permission denied. Confirm the ... scope was granted` | One or more scope checkboxes were unchecked during consent, or the token predates a scope | Run `gworkspace-mcp auth` again and check all scopes |
| `The Apps Script API is turned off for this Google account` | Per-account Apps Script API switch is off | Turn it on at [script.google.com/home/usersettings](https://script.google.com/home/usersettings) |
| Apps Script HTTP 403 `SERVICE_DISABLED` even though the user-settings switch is on | Apps Script API (`script.googleapis.com`) is not enabled on the Google Cloud project | Enable `script.googleapis.com` in [Step 2](#step-2-enable-the-apis) |
| HTTP 429, `rateLimitExceeded`, or `userRateLimitExceeded` | Per-minute Google API quota exceeded | Wait and retry; inspect quotas in the Google Cloud console |
| macOS: MCP client fails to start the server after downloading with a browser | Gatekeeper `com.apple.quarantine` attribute blocks the unnotarized binary | Remove quarantine with `xattr -d com.apple.quarantine <path>` (see [INSTALL.md](INSTALL.md#macos-gatekeeper)) |
