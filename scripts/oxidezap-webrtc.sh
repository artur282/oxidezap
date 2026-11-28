#!/usr/bin/env bash
# Launch OxideZap with a WebKitGTK build that exposes the APIs WhatsApp needs
# for voice and video calls. System WebKitGTK packages on Ubuntu 24.04 omit
# WebRTC, and JavaScriptCore hides SharedArrayBuffer by default.
#
# This script does not install or replace system packages. It downloads the
# WebRTC-enabled WebKitGTK libraries into $XDG_DATA_HOME and runs OxideZap in a
# bubblewrap sandbox that maps them over the stock libraries. Callers should
# close any running OxideZap instance first: the single-instance socket would
# otherwise hand the session to a process using the system WebKitGTK.
set -euo pipefail

VERSION="2.48.1-0ubuntu0.24.04.2"
BASE_URL="https://ppa.launchpadcontent.net/escalion/ppa-webkit2gtk-experimental/ubuntu/pool/main/w/webkit2gtk"
PACKAGES=(
  "libwebkit2gtk-4.1-0_${VERSION}_amd64.deb"
  "libjavascriptcoregtk-4.1-0_${VERSION}_amd64.deb"
)
# WebKit's GStreamer WebRTC backend needs nicesrc/nicesink, shipped separately
# from libnice itself. Without this plugin createOffer() fails with
# "libnice elements are not available".
NICE_PACKAGE="gstreamer1.0-nice_0.1.21-2build3_amd64.deb"
NICE_URL="https://archive.ubuntu.com/ubuntu/pool/universe/libn/libnice/$NICE_PACKAGE"
DATA_HOME="${XDG_DATA_HOME:-$HOME/.local/share}/oxidezap-webrtc"
ROOT="$DATA_HOME/root"
LIB="$ROOT/usr/lib/x86_64-linux-gnu"
BIN="${OXIDEZAP_BIN:-$HOME/.local/bin/oxidezap-webrtc-bin}"

resolve() {
  local link="$1"
  if [[ ! -e "$link" ]]; then
    echo "missing $link" >&2
    exit 1
  fi
  readlink -f "$link"
}

if [[ ! -e "$LIB/libwebkit2gtk-4.1.so.0" ]]; then
  mkdir -p "$DATA_HOME/debs" "$ROOT"
  for package in "${PACKAGES[@]}"; do
    curl -fsSL --retry 3 -o "$DATA_HOME/debs/$package" "$BASE_URL/$package"
  done
  curl -fsSL --retry 3 -o "$DATA_HOME/debs/$NICE_PACKAGE" "$NICE_URL"
  for package in "$DATA_HOME"/debs/*.deb; do
    dpkg-deb -x "$package" "$ROOT"
  done
fi

for tool in bwrap curl dpkg-deb; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    echo "oxidezap-webrtc: '$tool' is required" >&2
    exit 1
  fi
done
if [[ ! -x "$BIN" ]]; then
  echo "oxidezap-webrtc: executable not found at $BIN (set OXIDEZAP_BIN)" >&2
  exit 1
fi

WEBKIT_LIB="$(resolve "$LIB/libwebkit2gtk-4.1.so.0")"
JSC_LIB="$(resolve "$LIB/libjavascriptcoregtk-4.1.so.0")"
HOST_WEBKIT="$(resolve /usr/lib/x86_64-linux-gnu/libwebkit2gtk-4.1.so.0)"
HOST_JSC="$(resolve /usr/lib/x86_64-linux-gnu/libjavascriptcoregtk-4.1.so.0)"
USER_ID="$(id -u)"
SESSION_DIR="/run/user/$USER_ID"
DISPLAY_VALUE="${DISPLAY:-:0}"

exec bwrap \
  --ro-bind / / \
  --dev /dev \
  --proc /proc \
  --bind "$WEBKIT_LIB" "$HOST_WEBKIT" \
  --bind "$JSC_LIB" "$HOST_JSC" \
  --bind "$LIB/webkit2gtk-4.1" /usr/lib/x86_64-linux-gnu/webkit2gtk-4.1 \
  --bind "$HOME/.config/oxidezap" "$HOME/.config/oxidezap" \
  --bind "$HOME/.cache/oxidezap" "$HOME/.cache/oxidezap" \
  --bind "${XDG_DATA_HOME:-$HOME/.local/share}/oxidezap" \
        "${XDG_DATA_HOME:-$HOME/.local/share}/oxidezap" \
  --bind "$SESSION_DIR" "$SESSION_DIR" \
  --bind "$DATA_HOME" "$DATA_HOME" \
  --ro-bind /tmp/.X11-unix /tmp/.X11-unix \
  --unshare-all --share-net \
  --setenv DISPLAY "$DISPLAY_VALUE" \
  --setenv XDG_RUNTIME_DIR "$SESSION_DIR" \
  --setenv GST_PLUGIN_PATH "$LIB/gstreamer-1.0" \
  --setenv GST_REGISTRY "$DATA_HOME/gst-registry.bin" \
  "$BIN" "$@"
