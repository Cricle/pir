#!/bin/sh
# pir installer: downloads the prebuilt archive for this platform and installs
# `pir` (and `pir-phone-server`) into a directory on your PATH.
#
#   curl -fsSL https://raw.githubusercontent.com/Cricle/pir/HEAD/site/web/public/install.sh | sh
#
# Environment:
#   PIR_VERSION       release tag to install (default: the latest release)
#   PIR_INSTALL_DIR   install destination (default: ~/.local/bin, or
#                     /usr/local/bin when that is not writable and you can sudo)
#   PIR_REPO          owner/repo to download from (default: Cricle/pir)
#   PIR_DOWNLOAD_BASE release download root (default: GitHub releases)
#   PIR_NO_VERIFY     set to 1 to skip the sha256 check when no sum is published
set -eu

REPO="${PIR_REPO:-Cricle/pir}"
VERSION="${PIR_VERSION:-}"

say() { printf '%s\n' "$*"; }
err() { printf 'pir: %s\n' "$*" >&2; exit 1; }

need() {
  command -v "$1" >/dev/null 2>&1 || err "required tool not found: $1"
}

need uname
need tar
need curl

os_raw=$(uname -s)
arch_raw=$(uname -m)

case "$os_raw" in
  Linux) os=linux ;;
  Darwin) os=macos ;;
  MINGW*|MSYS*|CYGWIN*) os=windows ;;
  *) err "unsupported OS: $os_raw — use install.ps1 on Windows, or build from source" ;;
esac

case "$arch_raw" in
  x86_64|amd64) arch=x86_64 ;;
  arm64|aarch64) arch=arm64 ;;
  *) err "unsupported architecture: $arch_raw" ;;
esac

# The archive names are the ones the release workflow attaches:
#   linux:  pir-<tag>-linux-x86_64-musl.tar.gz
#   macOS:  pir-<tag>-macos-arm64.tar.gz / pir-<tag>-macos-x86_64.tar.gz
#   windows: pir-<tag>-windows-x86_64.zip
case "$os" in
  linux)
    [ "$arch" = "x86_64" ] || err "no prebuilt Linux archive for $arch_raw yet — build from source"
    asset_suffix="linux-x86_64-musl.tar.gz"
    ;;
  macos)
    asset_suffix="macos-${arch}.tar.gz"
    ;;
  windows)
    asset_suffix="windows-x86_64.zip"
    ;;
esac

if [ -z "$VERSION" ]; then
  say "Resolving the latest pir release…"
  api="https://api.github.com/repos/${REPO}/releases/latest"
  VERSION=$(curl -fsSL "$api" | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)
  [ -n "$VERSION" ] || err "could not determine the latest release; set PIR_VERSION=vX.Y.Z and retry"
fi

asset="pir-${VERSION}-${asset_suffix}"
# Mirrors: set PIR_DOWNLOAD_BASE to a host that mirrors the release assets (this
# site can do it with `--release-mirror`). Default is GitHub, so the script keeps
# working when copied out of this page.
base="${PIR_DOWNLOAD_BASE:-https://github.com/${REPO}/releases/download}"
url="${base}/${VERSION}/${asset}"

tmpdir=$(mktemp -d 2>/dev/null || mktemp -d -t pir)
trap 'rm -rf "$tmpdir"' EXIT INT TERM

say "Downloading ${asset}…"
curl -fL --retry 3 --progress-bar -o "$tmpdir/$asset" "$url" \
  || err "download failed: $url
Check that ${VERSION} publishes ${asset}: https://github.com/${REPO}/releases"

# Integrity check. Releases publish one SHA256SUMS.txt listing every archive;
# if it is unavailable the download is trusted over HTTPS only.
sums_url="${base}/${VERSION}/SHA256SUMS.txt"
if [ "${PIR_NO_VERIFY:-0}" != "1" ] && curl -fsSL -o "$tmpdir/SHA256SUMS.txt" "$sums_url" 2>/dev/null; then
  expected=$(awk -v name="$asset" '$2 == name { print $1 }' "$tmpdir/SHA256SUMS.txt" | head -n 1)
  if [ -n "$expected" ]; then
    if command -v sha256sum >/dev/null 2>&1; then
      actual=$(sha256sum "$tmpdir/$asset" | cut -d' ' -f1)
    elif command -v shasum >/dev/null 2>&1; then
      actual=$(shasum -a 256 "$tmpdir/$asset" | cut -d' ' -f1)
    else
      actual=""
    fi
    if [ -n "$actual" ]; then
      [ "$expected" = "$actual" ] || err "checksum mismatch for $asset"
      say "Checksum verified."
    fi
  fi
fi

case "$asset" in
  *.tar.gz) tar -xzf "$tmpdir/$asset" -C "$tmpdir" ;;
  *.zip)
    need unzip
    unzip -q "$tmpdir/$asset" -d "$tmpdir"
    ;;
esac

# The archives put the binaries at the top level; find them wherever the
# archive rooted them so a `<name>/pir` layout also works.
find_bin() {
  find "$tmpdir" -type f -perm -u+x -name "$1" 2>/dev/null | head -n 1
}
PIR_BIN=$(find_bin pir)
[ -n "$PIR_BIN" ] || err "the archive did not contain a \`pir\` executable"
PHONE_BIN=$(find_bin pir-phone-server || true)

# Pick an install directory. An explicit PIR_INSTALL_DIR always wins.
if [ -n "${PIR_INSTALL_DIR:-}" ]; then
  target_dir=$PIR_INSTALL_DIR
elif [ -w /usr/local/bin ] 2>/dev/null; then
  target_dir=/usr/local/bin
else
  target_dir="$HOME/.local/bin"
fi

mkdir -p "$target_dir"

install_one() {
  src=$1
  name=$(basename "$src")
  dest="$target_dir/$name"
  if [ -w "$target_dir" ]; then
    cp "$src" "$dest" && chmod 755 "$dest"
  elif command -v sudo >/dev/null 2>&1; then
    say "Installing $name to $target_dir (needs sudo)…"
    sudo install -m 755 "$src" "$dest"
  else
    err "$target_dir is not writable; set PIR_INSTALL_DIR to a writable directory"
  fi
  say "installed $dest"
}

install_one "$PIR_BIN"
[ -n "$PHONE_BIN" ] && install_one "$PHONE_BIN"

say ""
say "pir ${VERSION} installed to ${target_dir}"
case ":${PATH}:" in
  *":${target_dir}:"*) ;;
  *)
    say ""
    say "${target_dir} is not on your PATH. Add it:"
    say "  echo 'export PATH=\"${target_dir}:\$PATH\"' >> ~/.profile && . ~/.profile"
    ;;
esac
say ""
say "Next: pir auth    # pick a provider, then \`pir\` for the TUI"
