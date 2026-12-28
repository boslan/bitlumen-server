#!/usr/bin/env bash
# Builds the portable glibc <= 2.31 BitLumen tarball (bitlumen-linux-<arch>.tar.xz)
# using Dockerfile.bullseye and runs strict portability + live boot gates in a
# clean debian:bullseye-slim runtime container (ca-certificates + zlib1g only).
#
# Usage:
#   scripts/package-tarball.sh [--out <dir>] [--platform <linux/amd64|linux/arm64>]
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
DOCKERFILE="$SCRIPT_DIR/Dockerfile.bullseye"

OUT_DIR="${OUT_DIR:-/tmp/bitlumen-dist}"
PLATFORM="${BITLUMEN_PLATFORM:-}"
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
    --platform)
      [ "$#" -ge 2 ] || { echo "Error: --platform requires a value" >&2; exit 1; }
      PLATFORM="$2"
      shift 2
      ;;
    --platform=*)
      PLATFORM="${1#*=}"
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

BUILD_TAG="bitlumen-bullseye-pkg:$$"
TOOLS_TAG="bitlumen-bullseye-tools:$$"
VOL_NAME="bitlumen-pkg-bin-$$"
RT_CID=""
EXTRACT_CID=""

cleanup() {
  if [ -n "$RT_CID" ]; then
    docker rm -f "$RT_CID" >/dev/null 2>&1 || true
  fi
  if [ -n "$EXTRACT_CID" ]; then
    docker rm -f "$EXTRACT_CID" >/dev/null 2>&1 || true
  fi
  docker volume rm -f "$VOL_NAME" >/dev/null 2>&1 || true
  docker rmi -f "$BUILD_TAG" "$TOOLS_TAG" >/dev/null 2>&1 || true
}
trap cleanup EXIT

if [ -z "$PLATFORM" ]; then
  case "$(uname -m)" in
    x86_64|amd64) PLATFORM="linux/amd64" ;;
    aarch64|arm64) PLATFORM="linux/arm64" ;;
  esac
fi

BUILD_ARGS=(-f "$DOCKERFILE" --build-arg "JOBS=$JOBS" -t "$BUILD_TAG")
TOOLS_BUILD_ARGS=(-f "$DOCKERFILE" --build-arg "JOBS=$JOBS" --target rust-build -t "$TOOLS_TAG")
RUN_PLATFORM_ARGS=()
if [ -n "$PLATFORM" ]; then
  BUILD_ARGS+=(--platform "$PLATFORM")
  TOOLS_BUILD_ARGS+=(--platform "$PLATFORM")
  RUN_PLATFORM_ARGS+=(--platform "$PLATFORM")
fi

echo "==> Building portable Bullseye release image..."
docker build "${BUILD_ARGS[@]}" "$REPO_ROOT"
docker build "${TOOLS_BUILD_ARGS[@]}" "$REPO_ROOT" >/dev/null

EXTRACT_CID="$(docker create "${RUN_PLATFORM_ARGS[@]}" "$BUILD_TAG" true)"
TAR_NAME="$(docker run --rm "${RUN_PLATFORM_ARGS[@]}" "$BUILD_TAG" sh -c 'ls /dist/bitlumen-linux-*.tar.xz | head -n 1 | xargs basename')"
if [ -z "$TAR_NAME" ]; then
  echo "FAIL  no tarball produced in /dist" >&2
  exit 1
fi
TAR_OUT="$OUT_DIR/$TAR_NAME"
docker cp "$EXTRACT_CID:/dist/$TAR_NAME" "$TAR_OUT"
docker rm -f "$EXTRACT_CID" >/dev/null 2>&1 || true
EXTRACT_CID=""

TAR_BYTES="$(wc -c < "$TAR_OUT" | tr -d ' ')"
MAX_TAR_BYTES=$((7 * 1024 * 1024 + 512 * 1024))
TAR_MB="$(awk -v b="$TAR_BYTES" 'BEGIN { printf "%.2f", b / 1048576 }')"

docker volume create "$VOL_NAME" >/dev/null

echo "==> Unpacking tarball and verifying ELF RUNPATH & GLIBC <= 2.31 symbols..."
# Use rust-build stage (which already has xz-utils + binutils on bullseye) to unpack
# the exact .tar.xz into the shared volume and audit readelf/objdump.
ELF_REPORT="$(
  docker run --rm "${RUN_PLATFORM_ARGS[@]}" \
    -v "$VOL_NAME:/unpack" \
    -v "$TAR_OUT:/tmp/$TAR_NAME:ro" \
    "$TOOLS_TAG" \
    bash -ceu '
      rm -rf /unpack/*
      tar -xJf "/tmp/'"$TAR_NAME"'" -C /unpack
      unpacked_bytes=0
      for f in /unpack/*; do
        if [ -f "$f" ] && [ ! -L "$f" ]; then
          sz=$(stat -c %s "$f")
          unpacked_bytes=$((unpacked_bytes + sz))
        fi
      done
      echo "UNPACKED_BYTES=$unpacked_bytes"

      for tool in /unpack/ffmpeg /unpack/ffprobe /unpack/libav*.so* /unpack/libswresample.so*; do
        [ -e "$tool" ] || continue
        [ -L "$tool" ] && continue
        if ! readelf -d "$tool" | grep -E "Library r(un)?path:" | grep -Fq "[\$ORIGIN]"; then
          echo "FAIL  missing \$ORIGIN RUNPATH on $(basename "$tool")" >&2
          readelf -d "$tool" >&2 || true
          exit 1
        fi
      done
      echo "PASS  readelf -d confirms \$ORIGIN RUNPATH on ffmpeg, ffprobe, and all libav*.so*"

      for bin in /unpack/*; do
        [ -f "$bin" ] || continue
        [ -L "$bin" ] && continue
        base="$(basename "$bin")"
        bad_syms="$(objdump -T "$bin" | grep -oE "GLIBC_[0-9]+\.[0-9]+" | sort -u | awk -F"[._]" "{ maj=\$2+0; min=\$3+0; if (maj > 2 || (maj == 2 && min > 31)) print \$0 }" || true)"
        if [ -n "$bad_syms" ]; then
          echo "FAIL  $base requires glibc > 2.31: $bad_syms" >&2
          exit 1
        fi
      done
      echo "PASS  objdump -T confirms max GLIBC_ version <= 2.31 on all binaries and .so*"
    '
)"
echo "$ELF_REPORT"

UNPACKED_BYTES="$(printf '%s\n' "$ELF_REPORT" | sed -n 's/^UNPACKED_BYTES=//p' | tail -n 1)"
UNPACKED_MB="$(awk -v b="${UNPACKED_BYTES:-0}" 'BEGIN { printf "%.2f", b / 1048576 }')"
echo "INFO  $TAR_NAME: tar.xz=${TAR_MB} MB (${TAR_BYTES} B), unpacked=${UNPACKED_MB} MB (${UNPACKED_BYTES} B)"

if [ "$TAR_BYTES" -le 0 ] || [ "$TAR_BYTES" -gt "$MAX_TAR_BYTES" ]; then
  echo "FAIL  tarball size ${TAR_MB} MB (${TAR_BYTES} B) exceeds 7.5 MB (${MAX_TAR_BYTES} B)" >&2
  exit 1
fi
echo "PASS  tarball size <= 7.5 MB (${TAR_MB} MB)"

echo "==> Verifying clean debian:bullseye-slim runtime (ca-certificates + zlib1g ONLY)..."
RT_CID="$(
  docker run -d "${RUN_PLATFORM_ARGS[@]}" \
    -p 127.0.0.1::18090 \
    -v "$VOL_NAME:/opt/bitlumen/bin:ro" \
    debian:bullseye-slim \
    bash -ceu '
      sed -i "s|deb.debian.org/debian-security|archive.debian.org/debian-security|g; s|deb.debian.org/debian|archive.debian.org/debian|g" /etc/apt/sources.list
      apt-get -o Acquire::Check-Valid-Until=false update -qq
      apt-get install -y --no-install-recommends ca-certificates zlib1g >/dev/null
      rm -rf /var/lib/apt/lists/*

      env -i /opt/bitlumen/bin/bitlumen --version
      env -i /opt/bitlumen/bin/ffmpeg -version >/dev/null
      env -i /opt/bitlumen/bin/ffprobe -version >/dev/null
      echo "PASS  env -i bitlumen, ffmpeg, and ffprobe --version/-version exit 0"

      for bin in /opt/bitlumen/bin/*; do
        [ -f "$bin" ] || continue
        [ -L "$bin" ] && continue
        base="$(basename "$bin")"
        ldd_out="$(env -i /usr/bin/ldd "$bin")"
        if printf "%s\n" "$ldd_out" | grep -q "not found"; then
          echo "FAIL  ldd not found on $base: $ldd_out" >&2
          exit 1
        fi
        while IFS= read -r line; do
          line="${line#"${line%%[![:space:]]*}"}"
          [ -n "$line" ] || continue
          case "$line" in
            linux-vdso.so.1*|*ld-linux*)
              continue
              ;;
            *" => /opt/bitlumen/bin/libav"*|*" => /opt/bitlumen/bin/libswresample"*)
              continue
              ;;
            *" => "*)
              lib="${line%% => *}"
              case "$lib" in
                libc.so.6|libm.so.6|libpthread.so.0|libdl.so.2|librt.so.1|libz.so.1)
                  ;;
                *)
                  echo "FAIL  disallowed dynamic dependency on $base: $line" >&2
                  exit 1
                  ;;
              esac
              ;;
            *)
              echo "FAIL  unexpected ldd entry on $base: $line" >&2
              exit 1
              ;;
          esac
        done <<< "$ldd_out"
      done
      echo "PASS  ldd allowlist clean on bitlumen, ffmpeg, ffprobe, and libav*.so*"

      mkdir -p /tmp/bl-data
      export HOST=0.0.0.0 PORT=18090 DATA_DIR=/tmp/bl-data DIRECT_TLS_COORDINATOR_URL=off
      exec /opt/bitlumen/bin/bitlumen
    '
)"

MAPPED_PORT=""
for _ in $(seq 1 180); do
  if ! docker inspect -f '{{.State.Running}}' "$RT_CID" 2>/dev/null | grep -q true; then
    echo "FAIL  clean runtime container exited unexpectedly:" >&2
    docker logs "$RT_CID" >&2 || true
    exit 1
  fi
  MAPPED_PORT="$(docker port "$RT_CID" 18090/tcp 2>/dev/null | head -n 1 | awk -F: '{print $NF}' || true)"
  if [ -n "$MAPPED_PORT" ]; then
    if curl -fsS "http://127.0.0.1:${MAPPED_PORT}/api/v1/health" >/dev/null 2>&1; then
      break
    fi
  fi
  sleep 1
done

if [ -z "$MAPPED_PORT" ]; then
  echo "FAIL  runtime container did not expose port 18090" >&2
  docker logs "$RT_CID" >&2 || true
  exit 1
fi

HEALTH_CODE="$(curl -s -o /tmp/bl-health-$$.txt -w '%{http_code}' "http://127.0.0.1:${MAPPED_PORT}/api/v1/health" || echo 000)"
HEALTH_BODY="$(cat /tmp/bl-health-$$.txt 2>/dev/null || true)"
rm -f "/tmp/bl-health-$$.txt"

if [ "$HEALTH_CODE" != "200" ] || ! printf '%s' "$HEALTH_BODY" | grep -Fq '"contract":"1.2.0"'; then
  echo "FAIL  live boot smoke test: /api/v1/health=$HEALTH_CODE ($HEALTH_BODY)" >&2
  docker logs "$RT_CID" >&2 || true
  exit 1
fi
echo "PASS  live boot in clean Bullseye runtime: GET /api/v1/health ($HEALTH_CODE: $HEALTH_BODY)"
echo "PASS  tarball written to $TAR_OUT"
