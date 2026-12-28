#!/usr/bin/env bash
# Builds Windows amd64 artifacts (bitlumen.exe, ffmpeg.exe/ffprobe.exe,
# BitLumen-Setup-amd64.exe, bitlumen-windows-amd64.zip) using Dockerfile.windows,
# verifies zero MinGW runtime DLL imports via objdump -p, and runs tests/windows_smoke.sh
# under wine64 inside the builder container.
#
# Usage:
#   scripts/package-windows.sh [--out <dir>]
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
DOCKERFILE="$SCRIPT_DIR/Dockerfile.windows"

OUT_DIR="${OUT_DIR:-/tmp/bitlumen-windows-dist}"
JOBS="${JOBS:-2}"

while [ "$#" -gt 0 ]; do
  case "$1" in
    --out)
      [ "$#" -ge 2 ] || { echo "Error: --out requires a directory" >&2; exit 1; }
      OUT_DIR="$2"
      shift 2
      ;;
    --out=*)
      OUT_DIR="${1#*=}"
      shift
      ;;
    *)
      echo "Error: unknown argument: $1" >&2
      exit 1
      ;;
  esac
done

mkdir -p "$OUT_DIR"
OUT_DIR="$(cd "$OUT_DIR" && pwd)"

BUILD_TAG="bitlumen-windows-pkg:$$"
EXTRACT_CID=""
CTX_DIR="$(mktemp -d)"

cleanup() {
  if [ -n "$EXTRACT_CID" ]; then
    docker rm -f "$EXTRACT_CID" >/dev/null 2>&1 || true
  fi
  rm -rf "$CTX_DIR"
  docker rmi -f "$BUILD_TAG" >/dev/null 2>&1 || true
}
trap cleanup EXIT

echo "==> Staging minimal Docker build context..."
mkdir -p "$CTX_DIR/vendor/engine" "$CTX_DIR/vendor/media" "$CTX_DIR/vendor/source-protocol"
cp -R "$REPO_ROOT/vendor/engine/scripts" "$CTX_DIR/vendor/engine/"
cp -R "$REPO_ROOT/vendor/engine/patches" "$CTX_DIR/vendor/engine/"
cp -R "$REPO_ROOT/vendor/engine/src" "$CTX_DIR/vendor/engine/"
tar -C "$REPO_ROOT/vendor/media" --exclude='target' -cf - . | tar -C "$CTX_DIR/vendor/media" -xf -
tar -C "$REPO_ROOT/vendor/source-protocol" --exclude='target' -cf - . | tar -C "$CTX_DIR/vendor/source-protocol" -xf -
cp "$REPO_ROOT/Cargo.toml" "$REPO_ROOT/Cargo.lock" "$REPO_ROOT/build.rs" "$CTX_DIR/"
cp -R "$REPO_ROOT/certs" "$CTX_DIR/"
cp -R "$REPO_ROOT/src" "$CTX_DIR/"
cp -R "$REPO_ROOT/scripts" "$CTX_DIR/"
cp -R "$REPO_ROOT/tests" "$CTX_DIR/"

echo "==> Building Windows cross-compile image (linux/amd64)..."
docker build --platform=linux/amd64 -f "$DOCKERFILE" --build-arg "JOBS=$JOBS" -t "$BUILD_TAG" "$CTX_DIR"

echo "==> Auditing PE DLL imports and running wine64 smoke gate..."
docker run --rm --platform=linux/amd64 "$BUILD_TAG" bash -ceu '
  for bin in /dist/windows/*.exe /dist/windows/*.dll; do
    [ -f "$bin" ] || continue
    base="$(basename "$bin")"
    dlls="$(x86_64-w64-mingw32-objdump -p "$bin" | sed -n "s/^[[:space:]]*DLL Name:[[:space:]]*//p" | tr "[:upper:]" "[:lower:]" | sort -u)"
    for forbidden in libstdc++-6.dll libgcc_s_seh-1.dll libwinpthread-1.dll; do
      if printf "%s\n" "$dlls" | grep -qx "$forbidden"; then
        echo "FAIL  $base depends on forbidden MinGW runtime DLL: $forbidden" >&2
        printf "%s\n" "$dlls" >&2
        exit 1
      fi
    done
    echo "PASS  PE imports clean on $base: $(printf "%s" "$dlls" | tr "\n" " ")"
  done

  cd /
  mv /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt.disabled 2>/dev/null || true
  bash /repo/tests/windows_smoke.sh /dist/windows
'

echo "==> Extracting Windows artifacts to $OUT_DIR..."
EXTRACT_CID="$(docker create --platform=linux/amd64 "$BUILD_TAG" true)"
rm -rf "$OUT_DIR/windows"
docker cp "$EXTRACT_CID:/dist/windows" "$OUT_DIR/windows"
docker cp "$EXTRACT_CID:/dist/BitLumen-Setup-amd64.exe" "$OUT_DIR/BitLumen-Setup-amd64.exe"
docker cp "$EXTRACT_CID:/dist/bitlumen-windows-amd64.zip" "$OUT_DIR/bitlumen-windows-amd64.zip"
docker rm -f "$EXTRACT_CID" >/dev/null 2>&1 || true
EXTRACT_CID=""

ls -lh "$OUT_DIR" "$OUT_DIR/windows"
echo "PASS  Windows artifacts ready in $OUT_DIR"
