#!/bin/sh
set -eu

REPO="${REPO:-Wagustin/gworkspace-mcp}"
INSTALL_DIR="${INSTALL_DIR:-$HOME/.local/bin}"
VERSION="${VERSION:-}"
BIN_NAME="gworkspace-mcp"

fetch_headers() {
  if command -v curl >/dev/null 2>&1; then
    curl -sI "$1"
  elif command -v wget >/dev/null 2>&1; then
    wget -S --spider --max-redirect=0 "$1" 2>&1 || true
  else
    printf 'Error: curl or wget is required to download files.\n' >&2
    exit 1
  fi
}

fetch_file() {
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL "$1" -o "$2"
  elif command -v wget >/dev/null 2>&1; then
    wget -qO "$2" "$1"
  else
    printf 'Error: curl or wget is required to download files.\n' >&2
    exit 1
  fi
}

compute_sha256() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{print $1}'
  else
    printf 'Error: sha256sum or shasum is required to verify downloads.\n' >&2
    exit 1
  fi
}

if ! command -v tar >/dev/null 2>&1; then
  printf 'Error: tar is required to extract the release archive.\n' >&2
  exit 1
fi

if ! command -v sha256sum >/dev/null 2>&1 && ! command -v shasum >/dev/null 2>&1; then
  printf 'Error: sha256sum or shasum is required to verify downloads.\n' >&2
  exit 1
fi

os=$(uname -s)
arch=$(uname -m)

case "$os" in
  Linux)
    case "$arch" in
      x86_64|amd64) target="x86_64-unknown-linux-musl" ;;
      aarch64|arm64) target="aarch64-unknown-linux-musl" ;;
      *)
        printf 'Error: unsupported Linux architecture: %s\n' "$arch" >&2
        exit 1
        ;;
    esac
    ;;
  Darwin)
    case "$arch" in
      x86_64) target="x86_64-apple-darwin" ;;
      arm64|aarch64) target="aarch64-apple-darwin" ;;
      *)
        printf 'Error: unsupported macOS architecture: %s\n' "$arch" >&2
        exit 1
        ;;
    esac
    ;;
  *)
    printf 'Error: unsupported operating system: %s\n' "$os" >&2
    exit 1
    ;;
esac

if [ -n "$VERSION" ]; then
  version="${VERSION#v}"
  tag="v${version}"
else
  latest_url="https://github.com/${REPO}/releases/latest"
  if ! headers=$(fetch_headers "$latest_url"); then
    printf 'Error: could not query the latest release from %s\n' "$latest_url" >&2
    printf 'There may be no published release yet.\n' >&2
    printf 'Set VERSION=<x.y.z> or see https://github.com/%s/releases\n' "$REPO" >&2
    exit 1
  fi
  location=$(printf '%s\n' "$headers" | tr -d '\r' | sed -n 's/^[[:space:]]*[Ll][Oo][Cc][Aa][Tt][Ii][Oo][Nn]:[[:space:]]*\([^[:space:]]*\).*/\1/p' | head -n 1)
  case "$location" in
    */tag/*)
      tag="${location##*/tag/}"
      tag="${tag%%[?#]*}"
      ;;
    *)
      tag=""
      ;;
  esac
  version="${tag#v}"
  if [ -z "$version" ]; then
    printf 'Error: could not determine latest release tag from %s\n' "$latest_url" >&2
    printf 'There may be no published release yet.\n' >&2
    printf 'Set VERSION=<x.y.z> or see https://github.com/%s/releases\n' "$REPO" >&2
    exit 1
  fi
  tag="v${version}"
fi

tmp_dir=$(mktemp -d)
cleanup() {
  rm -rf "$tmp_dir"
}
trap cleanup EXIT HUP INT TERM

archive="${BIN_NAME}-${version}-${target}.tar.gz"
base_url="https://github.com/${REPO}/releases/download/${tag}"

release_page="https://github.com/${REPO}/releases/tag/${tag}"

printf 'Downloading %s (%s)...\n' "$archive" "$tag"
if ! fetch_file "${base_url}/${archive}" "${tmp_dir}/${archive}"; then
  printf '\nError: release %s has no prebuilt archive for this platform (%s), or it could not be downloaded.\n' "$tag" "$target" >&2
  printf '  Expected file: %s\n' "$archive" >&2
  printf '  Release page:  %s\n\n' "$release_page" >&2
  printf 'Alternatives:\n' >&2
  printf '  - Build and install from source (requires Rust from https://rustup.rs):\n' >&2
  printf '      cargo install --git https://github.com/%s --tag %s --locked gworkspace-mcp\n' "$REPO" "$tag" >&2
  printf '  - Install a different release that includes your platform:\n' >&2
  printf '      curl -fsSL https://raw.githubusercontent.com/%s/main/scripts/install.sh | VERSION=<x.y.z> sh\n' "$REPO" >&2
  exit 1
fi
if ! fetch_file "${base_url}/SHA256SUMS" "${tmp_dir}/SHA256SUMS"; then
  printf '\nError: release %s has no SHA256SUMS file; refusing to install an unverified binary.\n' "$tag" >&2
  printf '  Release page: %s\n' "$release_page" >&2
  exit 1
fi

expected=$(awk -v f="$archive" '
  {
    name = $2
    sub(/^\*/, "", name)
    if (name == f) { print $1; exit }
  }
' "${tmp_dir}/SHA256SUMS")

if [ -z "$expected" ]; then
  printf 'Error: %s not found in SHA256SUMS\n' "$archive" >&2
  exit 1
fi

actual=$(compute_sha256 "${tmp_dir}/${archive}")
if [ "$actual" != "$expected" ]; then
  printf 'Error: checksum mismatch for %s\n' "$archive" >&2
  printf '  expected: %s\n' "$expected" >&2
  printf '  actual:   %s\n' "$actual" >&2
  exit 1
fi

tar -xzf "${tmp_dir}/${archive}" -C "$tmp_dir"
if [ ! -f "${tmp_dir}/${BIN_NAME}" ]; then
  printf 'Error: binary %s not found in archive\n' "$BIN_NAME" >&2
  exit 1
fi

mkdir -p "$INSTALL_DIR"
staged_bin="${INSTALL_DIR}/${BIN_NAME}.tmp.$$"
cp "${tmp_dir}/${BIN_NAME}" "$staged_bin"
chmod +x "$staged_bin"
mv "$staged_bin" "${INSTALL_DIR}/${BIN_NAME}"

printf 'Installed %s to %s/%s\n' "$BIN_NAME" "$INSTALL_DIR" "$BIN_NAME"

case ":${PATH:-}:" in
  *":${INSTALL_DIR}:"*) ;;
  *)
    printf '\nWarning: %s is not on your PATH.\n' "$INSTALL_DIR"
    printf 'Add it to your shell profile, for example:\n'
    printf '  export PATH="%s:$PATH"\n' "$INSTALL_DIR"
    ;;
esac

printf '\nNext steps:\n'
printf '  1. Create a Desktop OAuth client in Google Cloud: https://github.com/%s/blob/main/docs/SETUP-GOOGLE.md\n' "$REPO"
printf '  2. Set GOOGLE_CLIENT_ID and GOOGLE_CLIENT_SECRET (or save credentials.json in your config dir).\n'
printf '  3. Authorize your account:\n'
printf '       %s auth\n' "$BIN_NAME"
