#!/usr/bin/env bash
# Builds a portable macOS BitLumen tarball (bitlumen-macos-<arch>.tar.xz) on a Darwin host
# with static libtorrent + OpenSSL and bundled minimal ffmpeg/ffprobe.
#
# Usage:
#   scripts/package-macos.sh [--out <dir>] [--arch <arm64|amd64>]
set -euo pipefail

[ "$(uname -s)" = "Darwin" ] || { echo "Error: package-macos.sh must run on macOS" >&2; exit 1; }

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

OUT_DIR="${OUT_DIR:-/tmp/bitlumen-dist}"
ARCH="${BITLUMEN_MACOS_ARCH:-}"
JOBS="${JOBS:-$(sysctl -n hw.ncpu 2>/dev/null || echo 4)}"
MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-12.0}"
export MACOSX_DEPLOYMENT_TARGET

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
    --arch)
      [ "$#" -ge 2 ] || { echo "Error: --arch requires arm64 or amd64" >&2; exit 1; }
      ARCH="$2"
      shift 2
      ;;
    --arch=*)
      ARCH="${1#*=}"
      shift
      ;;
    *)
      echo "Error: unknown argument: $1" >&2
      exit 1
      ;;
  esac
done

if [ -z "$ARCH" ]; then
  case "$(uname -m)" in
    arm64|aarch64) ARCH="arm64" ;;
    x86_64|amd64)  ARCH="amd64" ;;
    *) echo "Error: unsupported macOS arch: $(uname -m)" >&2; exit 1 ;;
  esac
fi

case "$ARCH" in
  arm64) RUST_TARGET="aarch64-apple-darwin" ;;
  amd64) RUST_TARGET="x86_64-apple-darwin" ;;
  *) echo "Error: --arch must be arm64 or amd64 (got $ARCH)" >&2; exit 1 ;;
esac

for tool in cargo rustc cmake nasm xz tar clang++; do
  command -v "$tool" >/dev/null 2>&1 || { echo "Error: missing required build tool: $tool" >&2; exit 1; }
done

BREW_PREFIX="$(brew --prefix 2>/dev/null || ([ -d /opt/homebrew ] && echo /opt/homebrew || echo /usr/local))"
OPENSSL_PREFIX="${BITLUMEN_OPENSSL_PREFIX:-$(brew --prefix openssl@3 2>/dev/null || echo "$BREW_PREFIX/opt/openssl@3")}"
BOOST_INCLUDE_DIR="${BITLUMEN_BOOST_INCLUDE_DIR:-$(brew --prefix boost 2>/dev/null || echo "$BREW_PREFIX/opt/boost")/include}"
NLOHMANN_INCLUDE_DIR="${BITLUMEN_NLOHMANN_INCLUDE_DIR:-$(brew --prefix nlohmann-json 2>/dev/null || echo "$BREW_PREFIX/opt/nlohmann-json")/include}"

[ -f "$OPENSSL_PREFIX/lib/libssl.a" ] || { echo "Error: static libssl.a not found under $OPENSSL_PREFIX/lib" >&2; exit 1; }
[ -d "$BOOST_INCLUDE_DIR/boost" ] || { echo "Error: boost headers not found under $BOOST_INCLUDE_DIR" >&2; exit 1; }
[ -d "$NLOHMANN_INCLUDE_DIR/nlohmann" ] || { echo "Error: nlohmann-json headers not found under $NLOHMANN_INCLUDE_DIR" >&2; exit 1; }

WORK_CACHE="${BITLUMEN_MACOS_CACHE:-$HOME/.cache/bitlumen-macos-$ARCH}"
LT_PREFIX="${BITLUMEN_LT_PREFIX:-$WORK_CACHE/lt}"
FFMPEG_PREFIX="${BITLUMEN_FFMPEG_PREFIX:-$WORK_CACHE/ffmpeg}"
mkdir -p "$OUT_DIR" "$LT_PREFIX" "$FFMPEG_PREFIX"
OUT_DIR="$(cd "$OUT_DIR" && pwd)"

if [ -z "${SDKROOT:-}" ]; then
  if ! printf 'int main(void){return 0;}\n' | cc -x c - -o "$WORK_CACHE/.sdkcheck" >/dev/null 2>&1; then
    for candidate in \
      /Library/Developer/CommandLineTools/SDKs/MacOSX.sdk \
      /Library/Developer/CommandLineTools/SDKs/MacOSX15.sdk; do
      if [ -d "$candidate" ] && SDKROOT="$candidate" sh -c 'printf "int main(void){return 0;}\n" | cc -x c - -o "$1"' _ "$WORK_CACHE/.sdkcheck" >/dev/null 2>&1; then
        export SDKROOT="$candidate"
        break
      fi
    done
  fi
  rm -f "$WORK_CACHE/.sdkcheck"
fi

if ! printf '#include <atomic>\nint main(void){std::atomic<int> x{0};return x;}\n' | c++ -x c++ -std=c++17 - -o "$WORK_CACHE/.cxxcheck" >/dev/null 2>&1; then
  ACTIVE_SDK="${SDKROOT:-$(xcrun --show-sdk-path 2>/dev/null || true)}"
  if [ -n "$ACTIVE_SDK" ] && [ -f "$ACTIVE_SDK/usr/include/c++/v1/atomic" ]; then
    export CXXFLAGS="-nostdinc++ -isystem ${ACTIVE_SDK}/usr/include/c++/v1 ${CXXFLAGS:-}"
  fi
fi
rm -f "$WORK_CACHE/.cxxcheck"

echo "==> Building static libtorrent ($ARCH)..."
OPENSSL_ROOT_DIR="$OPENSSL_PREFIX" \
BOOST_ROOT="$(dirname "$BOOST_INCLUDE_DIR")" \
CMAKE_PREFIX_PATH="$OPENSSL_PREFIX:$BREW_PREFIX" \
JOBS="$JOBS" \
  sh "$REPO_ROOT/vendor/engine/scripts/libtorrent.sh" "$WORK_CACHE/lt-src" "$LT_PREFIX"

echo "==> Building minimal ffmpeg/ffprobe ($ARCH)..."
JOBS="$JOBS" \
  sh "$REPO_ROOT/vendor/media/scripts/ffmpeg-minimal.sh" "$WORK_CACHE/ffmpeg-src" "$FFMPEG_PREFIX"

echo "==> Building bitlumen ($RUST_TARGET)..."
export BITLUMEN_LT_PREFIX="$LT_PREFIX"
export BITLUMEN_STATIC_DEPS=1
export BITLUMEN_OPENSSL_LIB_DIR="$OPENSSL_PREFIX/lib"
export BITLUMEN_BOOST_INCLUDE_DIR="$BOOST_INCLUDE_DIR"
export BITLUMEN_NLOHMANN_INCLUDE_DIR="$NLOHMANN_INCLUDE_DIR"
export OPENSSL_DIR="$OPENSSL_PREFIX"
export OPENSSL_STATIC=1

cargo build --release --target "$RUST_TARGET" \
  --manifest-path "$REPO_ROOT/Cargo.toml"

BIN_SRC="$REPO_ROOT/target/$RUST_TARGET/release/bitlumen"
[ -x "$BIN_SRC" ] || { echo "Error: built binary missing at $BIN_SRC" >&2; exit 1; }

STAGE="$WORK_CACHE/stage"
rm -rf "$STAGE"
mkdir -p "$STAGE"
cp "$BIN_SRC" "$STAGE/bitlumen"
cp "$FFMPEG_PREFIX/bin/ffmpeg" "$FFMPEG_PREFIX/bin/ffprobe" "$STAGE/"
for dylib in "$FFMPEG_PREFIX/bin"/*.dylib; do
  [ -e "$dylib" ] && cp -P "$dylib" "$STAGE/"
done
strip -x "$STAGE/bitlumen" "$STAGE/ffmpeg" "$STAGE/ffprobe" 2>/dev/null || true

TAR_NAME="bitlumen-macos-${ARCH}.tar.xz"
TAR_OUT="$OUT_DIR/$TAR_NAME"
tar -cJf "$TAR_OUT" -C "$STAGE" .
chmod 0644 "$TAR_OUT"

SUM="$(shasum -a 256 "$TAR_OUT" | awk '{print $1}')"
echo "PASS  packaged $TAR_OUT"
echo "      sha256: $SUM  $TAR_NAME"
