#!/bin/sh
set -e

# Kyomi Connect installer
# Usage: curl -fsSL https://connect.kyomi.ai/install.sh | sh

INSTALL_DIR="/usr/local/bin"
BINARY_NAME="kyomi-connect"
BASE_URL="https://connect.kyomi.ai/download"

# Parse arguments
TOKEN=""
while [ $# -gt 0 ]; do
    case "$1" in
        --token)
            TOKEN="$2"
            shift 2
            ;;
        --token=*)
            TOKEN="${1#--token=}"
            shift
            ;;
        *)
            shift
            ;;
    esac
done

# Clean up our own temp directory on exit, never an inherited TMPDIR.
TMP_DIR=""
cleanup() {
    if [ -n "$TMP_DIR" ] && [ -d "$TMP_DIR" ]; then
        rm -rf "$TMP_DIR"
    fi
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

# Detect OS
OS=$(uname -s | tr '[:upper:]' '[:lower:]')
case "$OS" in
    linux) OS="linux" ;;
    darwin) OS="macos" ;;
    *) echo "Error: Unsupported OS: $OS"; exit 1 ;;
esac

# Detect architecture
ARCH=$(uname -m)
case "$ARCH" in
    x86_64|amd64) ARCH="amd64" ;;
    aarch64|arm64) ARCH="arm64" ;;
    *) echo "Error: Unsupported architecture: $ARCH"; exit 1 ;;
esac

echo "  Kyomi Connect Installer"
echo "  OS: $OS, Arch: $ARCH"
echo ""

# Determine download tool
if command -v curl >/dev/null 2>&1; then
    fetch() { curl -fsSL "$1"; }
elif command -v wget >/dev/null 2>&1; then
    fetch() { wget -qO- "$1"; }
else
    echo "Error: curl or wget is required"
    exit 1
fi

# Download URL pattern
DOWNLOAD_URL="${BASE_URL}/${BINARY_NAME}-${OS}-${ARCH}"
CHECKSUM_URL="${DOWNLOAD_URL}.sha256"

echo "  Downloading ${BINARY_NAME}..."
TMP_DIR=$(mktemp -d)
fetch "$DOWNLOAD_URL" > "$TMP_DIR/$BINARY_NAME"

# A missing, empty or unverified checksum must stop the install (KYO-1076).
echo "  Downloading checksum..."
if ! fetch "$CHECKSUM_URL" > "$TMP_DIR/$BINARY_NAME.sha256" 2>/dev/null; then
    echo "Error: Could not download checksum file from $CHECKSUM_URL" >&2
    exit 1
fi
if [ ! -s "$TMP_DIR/$BINARY_NAME.sha256" ]; then
    echo "Error: Downloaded checksum file is empty" >&2
    exit 1
fi

echo "  Verifying checksum..."
EXPECTED=$(awk '{print $1}' "$TMP_DIR/$BINARY_NAME.sha256")
if [ -z "$EXPECTED" ]; then
    echo "Error: Downloaded checksum file contains no hash" >&2
    exit 1
fi
if command -v sha256sum >/dev/null 2>&1; then
    ACTUAL=$(sha256sum "$TMP_DIR/$BINARY_NAME" | awk '{print $1}')
elif command -v shasum >/dev/null 2>&1; then
    ACTUAL=$(shasum -a 256 "$TMP_DIR/$BINARY_NAME" | awk '{print $1}')
else
    echo "Error: Neither sha256sum nor shasum is installed; cannot verify the download" >&2
    exit 1
fi

if [ "$EXPECTED" != "$ACTUAL" ]; then
    echo "Error: Checksum verification failed"
    echo "  Expected: $EXPECTED"
    echo "  Actual:   $ACTUAL"
    exit 1
fi
echo "  Checksum verified"

# Install
chmod +x "$TMP_DIR/$BINARY_NAME"

if [ -w "$INSTALL_DIR" ]; then
    mv "$TMP_DIR/$BINARY_NAME" "$INSTALL_DIR/$BINARY_NAME"
else
    echo "  Installing to $INSTALL_DIR (requires sudo)..."
    sudo mv "$TMP_DIR/$BINARY_NAME" "$INSTALL_DIR/$BINARY_NAME"
fi

echo ""
echo "  Kyomi Connect installed to $INSTALL_DIR/$BINARY_NAME"

echo ""
echo "  Running setup..."
echo ""
rm -rf "$TMP_DIR"
TMP_DIR=""
if [ -n "$TOKEN" ]; then
    exec "$INSTALL_DIR/$BINARY_NAME" setup --token "$TOKEN" < /dev/tty
else
    exec "$INSTALL_DIR/$BINARY_NAME" setup < /dev/tty
fi
