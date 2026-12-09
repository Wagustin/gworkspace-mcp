# Installation

`gworkspace-mcp` ships as a single static binary with no runtime dependencies. Prebuilt releases cover:

| Platform | Architecture | Release archive |
|---|---|---|
| Linux | x86_64 | `gworkspace-mcp-<version>-x86_64-unknown-linux-musl.tar.gz` |
| Linux | aarch64 | `gworkspace-mcp-<version>-aarch64-unknown-linux-musl.tar.gz` |
| macOS | x86_64 | `gworkspace-mcp-<version>-x86_64-apple-darwin.tar.gz` |
| macOS | Apple Silicon (arm64) | `gworkspace-mcp-<version>-aarch64-apple-darwin.tar.gz` |
| Windows | x86_64 | `gworkspace-mcp-<version>-x86_64-pc-windows-msvc.zip` |

## Install scripts

Both scripts download the release archive and `SHA256SUMS`, verify the SHA-256 checksum before installing, and place the binary in a user-owned directory without elevating privileges.

### Linux and macOS

```bash
curl -fsSL https://raw.githubusercontent.com/Wagustin/gworkspace-mcp/main/scripts/install.sh | sh
```

The script installs `gworkspace-mcp` to `~/.local/bin` (override with `INSTALL_DIR`). To install a specific release, set `VERSION`:

```bash
curl -fsSL https://raw.githubusercontent.com/Wagustin/gworkspace-mcp/main/scripts/install.sh | VERSION=0.1.0 sh
```

You can also override the GitHub repository with `REPO=Wagustin/gworkspace-mcp`.

### Windows (PowerShell)

```powershell
irm https://raw.githubusercontent.com/Wagustin/gworkspace-mcp/main/scripts/install.ps1 | iex
```

The script installs `gworkspace-mcp.exe` to `%LOCALAPPDATA%\Programs\gworkspace-mcp`. It does not modify your user `PATH` unless you download the script and pass `-AddToPath`:

```powershell
irm https://raw.githubusercontent.com/Wagustin/gworkspace-mcp/main/scripts/install.ps1 -OutFile install.ps1
.\install.ps1 -AddToPath
```

Optional parameters: `-Version <tag>`, `-InstallDir <path>`, `-Repo Wagustin/<repo>` (also configurable via `$env:VERSION`, `$env:INSTALL_DIR`, and `$env:REPO`).

## Manual download and checksum verification

Download the archive for your platform and `SHA256SUMS` from the [GitHub Releases](https://github.com/Wagustin/gworkspace-mcp/releases) page.

### Linux

```bash
sha256sum -c --ignore-missing SHA256SUMS
tar -xzf gworkspace-mcp-<version>-<target>.tar.gz
install -m 755 gworkspace-mcp ~/.local/bin/gworkspace-mcp
```

### macOS

```bash
grep "gworkspace-mcp-<version>-<target>.tar.gz" SHA256SUMS | shasum -a 256 -c -
tar -xzf gworkspace-mcp-<version>-<target>.tar.gz
mkdir -p ~/.local/bin
install -m 755 gworkspace-mcp ~/.local/bin/gworkspace-mcp
```

### Windows (PowerShell)

Compute the archive hash and compare it to the matching line in `SHA256SUMS`:

```powershell
(Get-FileHash .\gworkspace-mcp-<version>-x86_64-pc-windows-msvc.zip -Algorithm SHA256).Hash.ToLowerInvariant()
Get-Content .\SHA256SUMS
```

After the hashes match, extract `gworkspace-mcp.exe` into `%LOCALAPPDATA%\Programs\gworkspace-mcp` (or another directory on your `PATH`).

### Verify the binary

```bash
gworkspace-mcp --version
```

## Build from source

Requires the Rust stable toolchain (`cargo` and `rustc`):

```bash
git clone https://github.com/Wagustin/gworkspace-mcp.git
cd gworkspace-mcp
cargo build --release
```

The compiled binary is at `target/release/gworkspace-mcp` (`target\release\gworkspace-mcp.exe` on Windows). Copy it into a directory on your `PATH`, or install it with Cargo:

```bash
cargo install --path . --locked
```

On Linux, to build a statically linked musl binary, install `musl-tools`, add the musl target with `rustup target add x86_64-unknown-linux-musl`, and run `cargo build --release --locked --target x86_64-unknown-linux-musl`.

## Configuration directory

Tokens (`token.json`) and optional OAuth client files (`credentials.json`) are stored outside the binary directory:

| Platform | Configuration directory |
|---|---|
| Linux, macOS | `$XDG_CONFIG_HOME/google-docs-mcp`, or `~/.config/google-docs-mcp` when `XDG_CONFIG_HOME` is not set |
| Windows | `%APPDATA%\google-docs-mcp` |

Named profiles (`gworkspace-mcp auth --profile <name>`) store their files in a `<name>` subdirectory inside the configuration directory.

## Uninstall

1. Remove the binary:
   - Linux and macOS: `rm -f ~/.local/bin/gworkspace-mcp` (or from whichever directory you installed it to)
   - Windows: delete `%LOCALAPPDATA%\Programs\gworkspace-mcp\gworkspace-mcp.exe` (and remove the directory from your user `PATH` if you added it)
2. Optionally delete your stored tokens and credentials in the configuration directory above (`~/.config/google-docs-mcp` on Linux and macOS; `%APPDATA%\google-docs-mcp` on Windows), and revoke the app's access in your Google Account permissions if you no longer use it.

## Next steps

Follow [SETUP-GOOGLE.md](SETUP-GOOGLE.md) to create a Desktop OAuth client and authorize your account with `gworkspace-mcp auth`, then add the server to your MCP client using [CLIENTS.md](CLIENTS.md).
