#!/usr/bin/env bash
# Builds BitLumen Android native libraries (arm64-v8a + armeabi-v7a) and APKs
# inside Docker using Dockerfile.android, verifying 16 KB ELF alignment, PIE
# libffmpeg.so / libffprobe.so, unversioned SONAMEs, and Gradle unit tests.
#
# Release APKs are signed with the project key, which the caller supplies:
#   BITLUMEN_ANDROID_KEYSTORE           path to the .jks / .keystore file
#   BITLUMEN_ANDROID_KEYSTORE_PASSWORD  store password
#   BITLUMEN_ANDROID_KEY_ALIAS          key alias
#   BITLUMEN_ANDROID_KEY_PASSWORD       key password
# They reach the Gradle step as BuildKit secrets, never as a layer or build arg.
#
# Usage:
#   scripts/build-android-libs.sh [--out <dir>]
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
DOCKERFILE="$SCRIPT_DIR/Dockerfile.android"

OUT_DIR="${OUT_DIR:-$REPO_ROOT/dist/android}"
JOBS="${JOBS:-4}"
TAG="bitlumen-android-builder:$$"
CID=""
STAGE_DIR=""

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

missing=()
for var in BITLUMEN_ANDROID_KEYSTORE BITLUMEN_ANDROID_KEYSTORE_PASSWORD BITLUMEN_ANDROID_KEY_ALIAS BITLUMEN_ANDROID_KEY_PASSWORD; do
  [ -n "${!var:-}" ] || missing+=("$var")
done
if [ "${#missing[@]}" -gt 0 ]; then
  echo "Error: release signing key missing: set ${missing[*]}. Release APKs are never signed with the debug key." >&2
  exit 1
fi
[ -f "$BITLUMEN_ANDROID_KEYSTORE" ] || { echo "Error: BITLUMEN_ANDROID_KEYSTORE=$BITLUMEN_ANDROID_KEYSTORE is not a file." >&2; exit 1; }

# Which key signs, as a build arg of the signing step: BuildKit secrets are not
# part of the cache key, so without it a new keystore with unchanged sources
# would reuse the cached APKs signed by the old one. Only a digest of the
# keystore file and alias enters the image metadata, never the key or passwords.
if command -v sha256sum >/dev/null 2>&1; then
  SIGNING_ID="$({ cat "$BITLUMEN_ANDROID_KEYSTORE"; printf '\n%s' "$BITLUMEN_ANDROID_KEY_ALIAS"; } | sha256sum | cut -d' ' -f1)"
else
  SIGNING_ID="$({ cat "$BITLUMEN_ANDROID_KEYSTORE"; printf '\n%s' "$BITLUMEN_ANDROID_KEY_ALIAS"; } | shasum -a 256 | cut -d' ' -f1)"
fi

cleanup() {
  if [ -n "$CID" ]; then
    docker rm -f "$CID" >/dev/null 2>&1 || true
  fi
  # The tag is per run ($$): left behind, each run keeps a 7 GB image. The layers stay in
  # the build cache, so the next run is still incremental.
  docker image rm "$TAG" >/dev/null 2>&1 || true
  if [ -n "$STAGE_DIR" ] && [ -d "$STAGE_DIR" ]; then
    rm -rf "$STAGE_DIR"
  fi
}
trap cleanup EXIT

mkdir -p "$OUT_DIR"
OUT_DIR="$(cd "$OUT_DIR" && pwd)"

STAGE_DIR="$(mktemp -d)"
mkdir -p "$STAGE_DIR/vendor/engine" "$STAGE_DIR/vendor/media" "$STAGE_DIR/vendor/source-protocol" "$STAGE_DIR/android"
cp -R "$REPO_ROOT/vendor/engine/src" "$STAGE_DIR/vendor/engine/"
cp -R "$REPO_ROOT/vendor/engine/scripts" "$STAGE_DIR/vendor/engine/"
cp -R "$REPO_ROOT/vendor/engine/patches" "$STAGE_DIR/vendor/engine/"
tar -C "$REPO_ROOT/vendor/media" --exclude='target' -cf - . | tar -C "$STAGE_DIR/vendor/media" -xf -
tar -C "$REPO_ROOT/vendor/source-protocol" --exclude='target' -cf - . | tar -C "$STAGE_DIR/vendor/source-protocol" -xf -
cp "$REPO_ROOT/Cargo.toml" \
   "$REPO_ROOT/Cargo.lock" \
   "$REPO_ROOT/build.rs" \
   "$STAGE_DIR/"
cp -R "$REPO_ROOT/certs" "$STAGE_DIR/"
cp -R "$REPO_ROOT/src" "$STAGE_DIR/"
tar -C "$REPO_ROOT/android" \
  --exclude='.gradle' --exclude='build' --exclude='app/build' --exclude='app/src/main/jniLibs' \
  -cf - . | tar -C "$STAGE_DIR/android" -xf -

echo "==> Building Android NDK libs & APKs via Dockerfile.android..."
DOCKER_BUILDKIT=1 docker build --platform=linux/amd64 \
  -f "$DOCKERFILE" \
  --secret "id=bitlumen_android_keystore,src=$BITLUMEN_ANDROID_KEYSTORE" \
  --secret id=bitlumen_android_keystore_password,env=BITLUMEN_ANDROID_KEYSTORE_PASSWORD \
  --secret id=bitlumen_android_key_alias,env=BITLUMEN_ANDROID_KEY_ALIAS \
  --secret id=bitlumen_android_key_password,env=BITLUMEN_ANDROID_KEY_PASSWORD \
  --build-arg "JOBS=$JOBS" \
  --build-arg "BITLUMEN_ANDROID_SIGNING_ID=$SIGNING_ID" \
  -t "$TAG" \
  "$STAGE_DIR"

CID="$(docker create --platform=linux/amd64 "$TAG" true)"
for APK in BitLumen-arm64-v8a.apk BitLumen-armeabi-v7a.apk BitLumen-universal.apk; do
  docker cp "$CID:/dist/android/$APK" "$OUT_DIR/$APK"
done

echo "==> Android APKs written to $OUT_DIR:"
ls -lh "$OUT_DIR"/BitLumen-*.apk
