#!/usr/bin/env sh
set -eu

REPO="${EDGECONNECT_REPO:-MShandilya707/EdgeConnect}"
VERSION="${EDGECONNECT_VERSION:-latest}"
BIN_DIR="/usr/local/bin"

ARCH="$(uname -m)"
case "$ARCH" in
  x86_64|amd64) TARGET="x86_64-unknown-linux-gnu" ;;
  aarch64|arm64) TARGET="aarch64-unknown-linux-gnu" ;;
  *)
    echo "Unsupported architecture: $ARCH" >&2
    exit 1
    ;;
esac

if [ "$(id -u)" -eq 0 ]; then
  SUDO=""
else
  SUDO="sudo"
fi

echo "==> Installing Linux runtime dependencies (GStreamer, xdotool, Xvfb)..."
if command -v apt-get >/dev/null 2>&1; then
  $SUDO apt-get update -qq
  $SUDO apt-get install -y -qq \
    gstreamer1.0-tools \
    gstreamer1.0-plugins-base \
    gstreamer1.0-plugins-good \
    gstreamer1.0-plugins-ugly \
    xdotool \
    xvfb \
    curl
else
  echo "Warning: apt-get not found. Ensure gstreamer1.0, xdotool, and xvfb are installed."
fi

if [ "$VERSION" = "latest" ]; then
  DOWNLOAD_URL="https://github.com/${REPO}/releases/latest/download/edgeconnect-agent-${TARGET}"
else
  DOWNLOAD_URL="https://github.com/${REPO}/releases/download/${VERSION}/edgeconnect-agent-${TARGET}"
fi

TMP_BIN="$(mktemp)"
echo "==> Downloading edgeconnect-agent (${TARGET})..."
if ! curl -fsSL "$DOWNLOAD_URL" -o "$TMP_BIN"; then
  rm -f "$TMP_BIN"
  echo "Failed to download release binary from: $DOWNLOAD_URL" >&2
  echo "If you haven't published GitHub Releases yet, build from source with:" >&2
  echo "  cargo build --release -p edgeconnect-agent" >&2
  exit 1
fi

chmod +x "$TMP_BIN"
$SUDO mv "$TMP_BIN" "${BIN_DIR}/edgeconnect-agent"

echo "==> Installed ${BIN_DIR}/edgeconnect-agent"
echo ""
echo "Run it with:"
echo "  edgeconnect-agent --relay-url wss://YOUR_RELAY/ws/device --device-token YOUR_TOKEN --virtual-display"
