# Contributing

Contributions to `gworkspace-mcp` are welcome. Before participating, please review the [Code of Conduct](CODE_OF_CONDUCT.md). For security vulnerabilities, see [SECURITY.md](SECURITY.md) instead of opening a public issue or pull request.

## Prerequisites

- Stable Rust toolchain (`rustup` with `rustfmt` and `clippy` components)
- Edition 2021 (`Cargo.toml`)
- On Linux, `musl-tools` if you want to build the `x86_64-unknown-linux-musl` static target locally (matching CI)

## Building

Debug build:

```bash
cargo build
```

Release build:

```bash
cargo build --release
```

The binary is built at `target/release/gworkspace-mcp` (`target\release\gworkspace-mcp.exe` on Windows).

Note that `src/lib.rs` sets `#![forbid(unsafe_code)]`, so `unsafe` blocks are not permitted anywhere in the crate.

## Running checks and tests

Run the same checks that CI runs before opening a pull request:

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

If formatting fails, run `cargo fmt` to format your changes.

## How the test suite works

Tests are designed to run completely offline without touching real Google accounts or reading local user credentials:

- **Mocked Google APIs (`wiremock`):** Unit tests in `src/` start local `wiremock::MockServer` instances and point `Endpoints::mock(&server.uri())` (with `Auth::static_token` or `Auth::from_refresh_credentials`) at them. Tests never send requests to real `googleapis.com` or `oauth2.googleapis.com` endpoints.
- **Temporary directories (`tempfile`):** Filesystem, guard, and token-loading tests use `tempfile::TempDir` and `NamedTempFile` rather than user config directories.
- **Stdio smoke tests (`tests/smoke.rs`):** Spawns the compiled `gworkspace-mcp` binary with a temporary `HOME` and with `GOOGLE_CLIENT_ID`, `GOOGLE_CLIENT_SECRET`, `GOOGLE_MCP_PROFILE`, `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, and `GOOGLE_APPLICATION_CREDENTIALS` removed from the child environment to verify JSON-RPC `initialize`, `ping`, `tools/list`, error responses, and `SIGTERM` shutdown.

## Golden tools list check

`golden/tools_list.json` is embedded into the binary (`src/server.rs`) and returned verbatim for `tools/list`, while `src/tools/mod.rs` registers all 131 tools in `NAMES` and dispatches them in `dispatch`.

The test `tools_list_matches_all_131_registered_tools` in `src/server.rs` (and the check in `tests/smoke.rs`) verifies that:

- `golden/tools_list.json` contains exactly **131** tools.
- Every name in `golden/tools_list.json` matches `tools::NAMES` with no missing or extra entries and no duplicates.
- Every tool has a non-empty `description` and an `inputSchema` object.

Because this crate aims for drop-in tool-surface compatibility with `@a-bonus/google-docs-mcp` (2.1.2), keep `golden/tools_list.json` at 131 tools matching `src/tools/mod.rs`. Do not add, remove, or rename tools or alter schemas without explicit discussion in an issue first.

## Pull request guidelines

1. **Fork and branch:** Create a topic branch from `main` for your change.
2. **Keep changes focused:** Limit each pull request to one bug fix, feature, or documentation improvement.
3. **Add tests:** Include `wiremock`-based unit tests (or guard/parser unit tests) covering any new behavior or regression fix. Do not add tests that require live Google credentials or network access.
4. **Verify locally:** Ensure `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, and `cargo test` all pass.
5. **Document differences:** If a change intentionally alters behavior relative to `@a-bonus/google-docs-mcp` 2.1.2, document it in [docs/DIFFERENCES.md](docs/DIFFERENCES.md).
6. **Keep secrets and personal data out:** Never commit `token.json`, `credentials.json`, `.env`, API keys, or personal paths/identifiers.
7. **Licensing and attribution:** All contributions are licensed under the [MIT License](LICENSE). Preserve [NOTICE](NOTICE) and [LICENSE-UPSTREAM](LICENSE-UPSTREAM).
