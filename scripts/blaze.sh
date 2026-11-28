#!/usr/bin/env bash
# Blaze dev build wrapper for OxideZap.
#
# Blaze is an incremental Rust toolchain: it answers check/build/run/test
# without cargo or rustc. It only speeds up Rust compilation; it does not
# build the WebKitGTK C++ tree. Plain `cargo build` never goes through blaze.
#
# Keep cargo/CI as the final word: blaze uses its own pinned nightly and is
# still young. If this script exits because blaze is unavailable or its
# toolchain shelf is missing, rerun the same command with cargo.
set -euo pipefail

if ! command -v blaze >/dev/null 2>&1; then
  echo "blaze is not on PATH. Install it with:" >&2
  echo "  curl -fsSL https://ix.dev/blaze | sh" >&2
  echo "Use 'cargo $*' instead." >&2
  exit 127
fi

# OxideZap's GTK/WebKit -sys crates only need pkg-config metadata on hosts
# without the development packages. Reuse the local stub directory if present.
if [[ -d /tmp/opencode/pkgconfig ]]; then
  export PKG_CONFIG_PATH="/tmp/opencode/pkgconfig/:${PKG_CONFIG_PATH:-}"
fi
export RUST_FONTCONFIG_DLOPEN=1

exec blaze "$@"
