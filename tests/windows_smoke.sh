#!/usr/bin/env bash
# Wine64 live-boot smoke gate for Windows binaries (bitlumen.exe + ffprobe.exe + ffmpeg.exe).
# Intended to run inside the Windows builder container (or any host with wine64 + curl).
#
# Usage:
#   tests/windows_smoke.sh [DIST_WINDOWS_DIR]
set -euo pipefail

DIST_DIR="$(cd "${1:-./dist/windows}" && pwd)"
DATA_DIR_UNIX="/tmp/win-data"
PORT="${BITLUMEN_PORT:-18090}"
export PATH="/usr/lib/wine:${PATH}"
WINE64="${WINE64:-$(command -v wine64 || true)}"

if [ -z "$WINE64" ] || [ ! -x "$WINE64" ]; then
  echo "FAIL  wine64 binary not found" >&2
  exit 1
fi

if [ ! -f "$DIST_DIR/bitlumen.exe" ]; then
  echo "FAIL  missing $DIST_DIR/bitlumen.exe" >&2
  exit 1
fi
if [ ! -f "$DIST_DIR/ffprobe.exe" ]; then
  echo "FAIL  missing $DIST_DIR/ffprobe.exe" >&2
  exit 1
fi

rm -rf "$DATA_DIR_UNIX"
mkdir -p "$DATA_DIR_UNIX"

# Wine 8.0 (Debian Bookworm) lacks bcryptprimitives.dll (added in Wine 9.0),
# which Rust std >= 1.78 imports for ProcessPrng. Provide a local Wine-only shim
# in drive_c/windows/system32 when missing (never shipped in dist/).
WINE_SYS32="${WINEPREFIX:-$HOME/.wine}/drive_c/windows/system32"
if [ ! -f "$WINE_SYS32/bcryptprimitives.dll" ] && command -v x86_64-w64-mingw32-gcc-posix >/dev/null 2>&1; then
  WINEDEBUG=-all "$WINE64" wineboot --init >/dev/null 2>&1 || true
  mkdir -p "$WINE_SYS32"
  SHIM_C="/tmp/bcryptprimitives-$$.c"
  cat >"$SHIM_C" <<'EOF'
#include <windows.h>
#include <bcrypt.h>
BOOL WINAPI ProcessPrng(PBYTE pbData, SIZE_T cbData) {
    return BCryptGenRandom(NULL, pbData, (ULONG)cbData, BCRYPT_USE_SYSTEM_PREFERRED_RNG) == 0;
}
EOF
  x86_64-w64-mingw32-gcc-posix -shared -O2 "$SHIM_C" -o "$WINE_SYS32/bcryptprimitives.dll" -lbcrypt
  rm -f "$SHIM_C"
fi

echo "==> Checking bitlumen.exe --version, ffprobe.exe & ffmpeg.exe under wine64..."
WINEDEBUG=err+all "$WINE64" "$DIST_DIR/bitlumen.exe" --version
echo "PASS  wine64 bitlumen.exe --version exited 0"
WINEDEBUG=-all "$WINE64" "$DIST_DIR/ffprobe.exe" -version >/dev/null
echo "PASS  wine64 ffprobe.exe -version exited 0"
if [ -f "$DIST_DIR/ffmpeg.exe" ]; then
  WINEDEBUG=-all "$WINE64" "$DIST_DIR/ffmpeg.exe" -version >/dev/null
  echo "PASS  wine64 ffmpeg.exe -version exited 0"
fi

echo "==> Booting bitlumen.exe --headless under wine64 on :$PORT..."
SERVER_LOG="/tmp/win-smoke-$$.log"
SERVER_PID=""
cleanup() {
  if [ -n "$SERVER_PID" ] && kill -0 "$SERVER_PID" 2>/dev/null; then
    kill "$SERVER_PID" 2>/dev/null || true
    wait "$SERVER_PID" 2>/dev/null || true
  fi
  wineserver -k >/dev/null 2>&1 || true
  rm -f "$SERVER_LOG"
}
trap cleanup EXIT

launch_smoke_server() {
  (
    cd "${WINEPREFIX:-$HOME/.wine}/drive_c"
    WINEDEBUG=-all \
      HOST=127.0.0.1 \
      PORT="$PORT" \
      BITLUMEN_PORT="$PORT" \
      DATA_DIR="Z:\\tmp\\win-data" \
      BITLUMEN_DATA_DIR="Z:\\tmp\\win-data" \
      DIRECT_TLS_COORDINATOR_URL=off \
      exec "$WINE64" "$DIST_DIR/bitlumen.exe" --headless
  ) >"$SERVER_LOG" 2>&1 &
  SERVER_PID=$!
}

READY=0
ATTEMPT=1
launch_smoke_server
for _ in $(seq 1 60); do
  if ! kill -0 "$SERVER_PID" 2>/dev/null; then
    set +e
    wait "$SERVER_PID"
    rc=$?
    set -e
    if [ "$rc" -eq 133 ] && [ "$ATTEMPT" -lt 3 ] && grep -q "ThreadContextSignals.cpp" "$SERVER_LOG" 2>/dev/null; then
      echo "WARN  Rosetta rt_sigreturn trap (rc=133), retrying wine64 boot (attempt $((ATTEMPT + 1))/3)..." >&2
      ATTEMPT=$((ATTEMPT + 1))
      wineserver -k >/dev/null 2>&1 || true
      launch_smoke_server
      continue
    fi
    echo "FAIL  bitlumen.exe exited prematurely (rc=$rc):" >&2
    cat "$SERVER_LOG" >&2 || true
    if [ ! -s "$SERVER_LOG" ]; then
      echo "==> Retrying once with WINEDEBUG=err+all for diagnostics..." >&2
      WINEDEBUG=err+all HOST=127.0.0.1 PORT="$PORT" BITLUMEN_PORT="$PORT" DATA_DIR="Z:\\tmp\\win-data" BITLUMEN_DATA_DIR="Z:\\tmp\\win-data" DIRECT_TLS_COORDINATOR_URL=off "$WINE64" "$DIST_DIR/bitlumen.exe" --headless || true
    fi
    exit 1
  fi
  if curl -fsS "http://127.0.0.1:${PORT}/api/v1/health" >/dev/null 2>&1; then
    READY=1
    break
  fi
  sleep 1
done

if [ "$READY" -ne 1 ]; then
  echo "FAIL  bitlumen.exe did not respond on :$PORT within 60s" >&2
  cat "$SERVER_LOG" >&2 || true
  exit 1
fi

HEALTH_BODY="$(curl -fsS "http://127.0.0.1:${PORT}/api/v1/health")"
case "$HEALTH_BODY" in
  *'"version":"bitlumen '*'"contract":"1.2.0"'*|*'"contract":"1.2.0"'*'"version":"bitlumen '*)
    echo "PASS  GET /api/v1/health -> $HEALTH_BODY"
    ;;
  *)
    echo "FAIL  unexpected /api/v1/health response: $HEALTH_BODY" >&2
    exit 1
    ;;
esac

if [ ! -s "$DATA_DIR_UNIX/ca-bundle.pem" ]; then
  echo "FAIL  ca-bundle.pem was not created at $DATA_DIR_UNIX/ca-bundle.pem" >&2
  ls -la "$DATA_DIR_UNIX" >&2 || true
  echo "--- server log ---" >&2
  cat "$SERVER_LOG" >&2 || true
  exit 1
fi
echo "PASS  ca-bundle.pem created at $DATA_DIR_UNIX/ca-bundle.pem ($(wc -c < "$DATA_DIR_UNIX/ca-bundle.pem" | tr -d ' ') B)"
