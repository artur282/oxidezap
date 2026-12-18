#!/usr/bin/env bash
# Launch OxideZap with a WebKitGTK build that exposes the APIs WhatsApp needs
# for voice and video calls. System WebKitGTK packages on Ubuntu 24.04 omit
# WebRTC; the downloaded WebKitGTK 2.48.1 build exposes RTCPeerConnection,
# SharedArrayBuffer (with JSC_useSharedArrayBuffer=true) and Atomics.
#
# This script does not install or replace system packages. It downloads three
# pinned Debian packages with SHA-256 verification into
# $XDG_DATA_HOME/oxidezap-webrtc and runs OxideZap in a bubblewrap sandbox that
# maps the WebKit libraries over the stock ones. If bwrap, curl, dpkg-deb,
# sha256sum, the download, or the checksum fails, it falls back to the raw
# binary so the app remains usable without calls.
set -euo pipefail

VERSION="2.48.1-0ubuntu0.24.04.2"
BASE_URL="https://ppa.launchpadcontent.net/escalion/ppa-webkit2gtk-experimental/ubuntu/pool/main/w/webkit2gtk"
NICE_URL="https://archive.ubuntu.com/ubuntu/pool/universe/libn/libnice/gstreamer1.0-nice_0.1.21-2build3_amd64.deb"
DEB_NAMES=(
  "libwebkit2gtk-4.1-0_${VERSION}_amd64.deb"
  "libjavascriptcoregtk-4.1-0_${VERSION}_amd64.deb"
  "gstreamer1.0-nice_0.1.21-2build3_amd64.deb"
)
DEB_URLS=(
  "${BASE_URL}/libwebkit2gtk-4.1-0_${VERSION}_amd64.deb"
  "${BASE_URL}/libjavascriptcoregtk-4.1-0_${VERSION}_amd64.deb"
  "${NICE_URL}"
)
DEB_HASHES=(
  "1ada941d4deaada64a046599dedae49317d0bb13181b94457ab8a9a8708c50c3"
  "43bf5171843f190707d85fa3825cb7195847aae31363298759a53db5dc2e52ed"
  "bb0db77e4e70372d3b0a9e1dd8c2bb7095ac765e5b3af3569fd7f73ec4f31065"
)

ORIG_ARGS=("$@")
SELF="$(readlink -f -- "$0" 2>/dev/null || printf '%s' "$0")"
SELF_DIR="$(cd -- "$(dirname -- "$SELF")" && pwd)"

if [[ -n "${OXIDEZAP_BIN:-}" ]]; then
  BIN="$OXIDEZAP_BIN"
elif [[ -x "$SELF_DIR/oxidezap-bin" ]]; then
  BIN="$SELF_DIR/oxidezap-bin"
elif [[ -x "$HOME/.local/bin/oxidezap-bin" ]]; then
  BIN="$HOME/.local/bin/oxidezap-bin"
elif [[ -x "$SELF_DIR/../target/release/oxidezap" ]]; then
  BIN="$SELF_DIR/../target/release/oxidezap"
elif [[ -x "$SELF_DIR/../target/debug/oxidezap" ]]; then
  BIN="$SELF_DIR/../target/debug/oxidezap"
elif [[ -x "$SELF_DIR/oxidezap" && "$SELF_DIR/oxidezap" != "$SELF" ]]; then
  BIN="$SELF_DIR/oxidezap"
else
  BIN="$SELF_DIR/oxidezap-bin"
fi
if [[ ! -x "$BIN" ]]; then
  echo "oxidezap-webrtc: executable not found at $BIN (set OXIDEZAP_BIN)" >&2
  exit 1
fi
BIN="$(readlink -f -- "$BIN")"

# Query-only invocations do not load WebKit; keep them fast and usable even
# when the sandbox runtime is not set up yet.
case "${1:-}" in
  -h|--help|-V|--version|--status|--list-accounts|--print-download-dirs)
    exec "$BIN" "${ORIG_ARGS[@]}"
    ;;
esac

fallback() {
  local reason="${1:-WebRTC runtime unavailable}"
  if [[ "${OXIDEZAP_WEBRTC_QUIET:-0}" != "1" ]]; then
    echo "oxidezap: $reason; using system WebKitGTK" >&2
  fi
  exec "$BIN" "${ORIG_ARGS[@]}"
}

if [[ "${OXIDEZAP_DISABLE_WEBRTC_RUNTIME:-0}" == "1" ]]; then
  exec "$BIN" "${ORIG_ARGS[@]}"
fi

for tool in bwrap curl dpkg-deb sha256sum; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    fallback "missing $tool"
  fi
done

DATA_BASE="${XDG_DATA_HOME:-$HOME/.local/share}"
CACHE_BASE="${XDG_CACHE_HOME:-$HOME/.cache}"
CONFIG_BASE="${XDG_CONFIG_HOME:-$HOME/.config}"
WEBRTC_HOME="$DATA_BASE/oxidezap-webrtc"
ROOT="$WEBRTC_HOME/root"
LIB="$ROOT/usr/lib/x86_64-linux-gnu"
DEB_DIR="$WEBRTC_HOME/debs"
APP_DATA="$DATA_BASE/oxidezap"

file_matches() {
  local file="$1" expected="$2" actual
  [[ -f "$file" ]] || return 1
  actual="$(sha256sum -- "$file" | awk '{print $1}')"
  [[ "$actual" == "$expected" ]]
}

required_files_ok() {
  [[ -e "$LIB/libwebkit2gtk-4.1.so.0" ]] &&
    [[ -e "$LIB/libjavascriptcoregtk-4.1.so.0" ]] &&
    [[ -x "$LIB/webkit2gtk-4.1/WebKitWebProcess" ]] &&
    [[ -e "$LIB/gstreamer-1.0/libgstnice.so" ]]
}

LOCKED=0
release_lock() {
  if [[ "$LOCKED" == "1" ]]; then
    flock -u 9 >/dev/null 2>&1 || true
    exec 9>&-
    LOCKED=0
  fi
}

if ! mkdir -p "$WEBRTC_HOME" "$CONFIG_BASE" "$CACHE_BASE" "$APP_DATA" 2>/dev/null; then
  fallback "could not create application directories"
fi

if ! required_files_ok; then
  if command -v flock >/dev/null 2>&1; then
    exec 9>"$WEBRTC_HOME/.provision.lock"
    flock 9 || true
    LOCKED=1
  fi
  if ! required_files_ok; then
    mkdir -p "$DEB_DIR" || fallback "could not create the WebRTC cache"
    for i in "${!DEB_NAMES[@]}"; do
      name="${DEB_NAMES[$i]}"
      hash="${DEB_HASHES[$i]}"
      url="${DEB_URLS[$i]}"
      dest="$DEB_DIR/$name"
      if ! file_matches "$dest" "$hash"; then
        tmp="$dest.part.$$"
        if ! curl -fsSL --retry 3 -o "$tmp" "$url"; then
          rm -f "$tmp"
          release_lock
          fallback "could not download $name"
        fi
        if ! file_matches "$tmp" "$hash"; then
          rm -f "$tmp"
          release_lock
          fallback "checksum mismatch for $name"
        fi
        mv -f "$tmp" "$dest"
      fi
    done
    tmp_root="$WEBRTC_HOME/root.tmp.$$"
    rm -rf "$tmp_root"
    if ! mkdir -p "$tmp_root"; then
      release_lock
      fallback "could not create a temporary WebRTC root"
    fi
    for i in "${!DEB_NAMES[@]}"; do
      if ! dpkg-deb -x "$DEB_DIR/${DEB_NAMES[$i]}" "$tmp_root"; then
        rm -rf "$tmp_root"
        release_lock
        fallback "could not extract ${DEB_NAMES[$i]}"
      fi
    done
    rm -rf "$ROOT"
    if ! mv "$tmp_root" "$ROOT"; then
      rm -rf "$tmp_root"
      release_lock
      fallback "could not install the WebRTC runtime"
    fi
  fi
  release_lock
fi

if ! required_files_ok; then
  fallback "the WebRTC runtime is incomplete"
fi

WEBKIT_LIB="$(readlink -f -- "$LIB/libwebkit2gtk-4.1.so.0" 2>/dev/null || true)"
JSC_LIB="$(readlink -f -- "$LIB/libjavascriptcoregtk-4.1.so.0" 2>/dev/null || true)"
HOST_WEBKIT="$(readlink -f -- /usr/lib/x86_64-linux-gnu/libwebkit2gtk-4.1.so.0 2>/dev/null || true)"
HOST_JSC="$(readlink -f -- /usr/lib/x86_64-linux-gnu/libjavascriptcoregtk-4.1.so.0 2>/dev/null || true)"
if [[ -z "$WEBKIT_LIB" || -z "$JSC_LIB" || -z "$HOST_WEBKIT" || -z "$HOST_JSC" ]] ||
   [[ ! -e "$WEBKIT_LIB" || ! -e "$JSC_LIB" || ! -e "$HOST_WEBKIT" || ! -e "$HOST_JSC" ]]; then
  fallback "the WebKitGTK library paths are unavailable"
fi

SESSION_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
if [[ ! -d "$SESSION_DIR" ]]; then
  SESSION_DIR="/run/user/$(id -u)"
fi
if [[ ! -d "$SESSION_DIR" ]]; then
  fallback "the user runtime directory is unavailable"
fi
if [[ ! -d /tmp/.X11-unix ]]; then
  fallback "the X11 socket directory is unavailable"
fi

BIN_DIR="$(dirname -- "$BIN")"

# The binary resolves the platform default and the active download folder with
# the same settings logic the app uses. Both must stay writable inside the
# sandbox or WebKit downloads fail with EROFS.
DOWNLOAD_DIRS=()
while IFS= read -r download_dir; do
  DOWNLOAD_DIRS+=("$download_dir")
done < <("$BIN" --print-download-dirs 2>/dev/null || true)

BW_ARGS=(
  --ro-bind / /
  --dev-bind /dev /dev
  --proc /proc
  --tmpfs /tmp
  --ro-bind /tmp/.X11-unix /tmp/.X11-unix
  --bind "$WEBKIT_LIB" "$HOST_WEBKIT"
  --bind "$JSC_LIB" "$HOST_JSC"
  --bind "$LIB/webkit2gtk-4.1" /usr/lib/x86_64-linux-gnu/webkit2gtk-4.1
  --bind "$CONFIG_BASE" "$CONFIG_BASE"
  --bind "$CACHE_BASE" "$CACHE_BASE"
  --bind "$APP_DATA" "$APP_DATA"
  --bind "$WEBRTC_HOME" "$WEBRTC_HOME"
  --bind "$SESSION_DIR" "$SESSION_DIR"
  --unshare-all
  --share-net
  --setenv DISPLAY "${DISPLAY:-:0}"
  --setenv GST_PLUGIN_PATH "$LIB/gstreamer-1.0"
  --setenv GST_REGISTRY "$WEBRTC_HOME/gst-registry.bin"
  --setenv JSC_useSharedArrayBuffer true
  --setenv OXIDEZAP_WEBRTC_ACTIVE 1
  --setenv OXIDEZAP_LAUNCHER "$SELF"
)
if [[ -w "$BIN_DIR" ]]; then
  # Keep the install directory writable so auto-updates can atomically replace
  # oxidezap-bin while running inside the sandbox.
  BW_ARGS+=(--bind "$BIN_DIR" "$BIN_DIR")
fi

declare -A BOUND_DOWNLOAD_DIRS=()
add_download_dir() {
  local dir="$1" resolved
  [[ -n "$dir" && "$dir" == /* ]] || return 0
  if ! mkdir -p -- "$dir" 2>/dev/null; then
    return 0
  fi
  resolved="$(readlink -f -- "$dir" 2>/dev/null || true)"
  if [[ -z "$resolved" || "$resolved" == "/" || ! -d "$resolved" ]]; then
    return 0
  fi
  if [[ -n "${BOUND_DOWNLOAD_DIRS[$resolved]:-}" ]]; then
    return 0
  fi
  BOUND_DOWNLOAD_DIRS[$resolved]=1
  BW_ARGS+=(--bind "$resolved" "$resolved")
}
for download_dir in "${DOWNLOAD_DIRS[@]}"; do
  add_download_dir "$download_dir"
done

exec bwrap "${BW_ARGS[@]}" "$BIN" "${ORIG_ARGS[@]}"
