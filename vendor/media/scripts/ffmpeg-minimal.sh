#!/bin/sh
# Builds pinned upstream FFmpeg (audio transcode + probe video decoders + subtitle convert + container demux/remux)
# as small shared binaries + libraries into $PREFIX/bin.
# Zero custom FFmpeg patches; intended for a glibc <= 2.31 build container.
#
#   scripts/ffmpeg-minimal.sh [SRC_DIR] [PREFIX]
set -eu

VERSION=7.1.1
SHA256=733984395e0dbbe5c046abda2dc49a5544e7e0e1e2366bba849222ae9e3a03b1
URL="https://ffmpeg.org/releases/ffmpeg-${VERSION}.tar.xz"

HERE=$(cd "$(dirname "$0")/.." && pwd)
SRC=${1:-"$HERE/_ffmpeg"}
PREFIX=${2:-/opt/media}
ARCH=$(uname -m)

case "$ARCH" in
  x86_64|amd64|aarch64|arm64) ;;
  *)
    echo "ffmpeg-minimal: unsupported architecture: $ARCH" >&2
    exit 1
    ;;
esac

STAMP="${VERSION} ${SHA256} ${ARCH} r3"
if [ -f "$PREFIX/.platform-ffmpeg-pin" ] \
  && [ "$(cat "$PREFIX/.platform-ffmpeg-pin")" = "$STAMP" ] \
  && [ -x "$PREFIX/bin/ffmpeg" ] \
  && [ -x "$PREFIX/bin/ffprobe" ]; then
  echo "ffmpeg-minimal: $PREFIX is current ($STAMP)"
  exit 0
fi

TARBALL="${SRC}.tar.xz"
rm -rf "$SRC" "$TARBALL"
mkdir -p "$(dirname "$SRC")" "$PREFIX/bin"

curl -fsSL "$URL" -o "$TARBALL"
if command -v sha256sum >/dev/null 2>&1; then
  printf '%s  %s\n' "$SHA256" "$TARBALL" | sha256sum -c -
else
  printf '%s  %s\n' "$SHA256" "$TARBALL" | shasum -a 256 -c -
fi

mkdir -p "$SRC"
tar -xf "$TARBALL" -C "$SRC" --strip-components=1
rm -f "$TARBALL"

cd "$SRC"
./configure \
  --prefix="$PREFIX" \
  --bindir="$PREFIX/bin" \
  --libdir="$PREFIX/bin" \
  --shlibdir="$PREFIX/bin" \
  --disable-everything \
  --disable-autodetect \
  --disable-doc \
  --disable-debug \
  --enable-small \
  --enable-network \
  --enable-zlib \
  --enable-shared \
  --disable-static \
  --enable-swresample \
  --enable-avfilter \
  --disable-avdevice \
  --disable-swscale \
  --disable-postproc \
  --enable-protocol=file,pipe,http,tcp \
  --enable-demuxer=matroska,mov,mpegts,mpegps,avi,asf,flv,wav,flac,mp3,ogg,aac,ac3,eac3,dts,truehd,mlp,srt,ass,webvtt \
  --enable-muxer=hls,mp4,segment,adts,matroska,webvtt,srt \
  --enable-parser=h264,hevc,av1,vp9,mpegvideo,ac3,dca,mlp,aac,aac_latm,opus,flac,mpegaudio \
  --enable-bsf=h264_mp4toannexb,hevc_mp4toannexb,vp9_superframe_split,aac_adtstoasc,av1_frame_merge,av1_metadata,dts2pts,extract_extradata \
  --enable-decoder=h264,hevc,vp9,av1,ac3,eac3,dca,truehd,mlp,flac,opus,vorbis,mp2,mp3,mp3float,aac,aac_latm,alac,pcm_s16le,pcm_s16be,pcm_s24le,pcm_s24be,pcm_s32le,pcm_s32be,pcm_f32le,pcm_f64le,pcm_u8,pcm_mulaw,pcm_alaw,pcm_bluray,pcm_dvd,srt,subrip,ass,ssa,movtext,webvtt,text \
  --enable-encoder=aac,srt,webvtt \
  --enable-filter=abuffer,abuffersink,anull,aresample,aformat

if [ "$(uname -s)" = "Darwin" ]; then
  make -j"${JOBS:-4}"
  make install
  rm -rf "$PREFIX/bin/pkgconfig" "$PREFIX/include" "$PREFIX/share"
  strip -x "$PREFIX/bin/ffmpeg" "$PREFIX/bin/ffprobe"
  for lib in "$PREFIX/bin"/*.dylib; do
    if [ -f "$lib" ] && [ ! -L "$lib" ]; then
      strip -x "$lib" 2>/dev/null || true
    fi
  done
  for bin in "$PREFIX/bin/ffmpeg" "$PREFIX/bin/ffprobe" "$PREFIX/bin"/*.dylib; do
    [ -f "$bin" ] && [ ! -L "$bin" ] || continue
    case "$bin" in
      *.dylib) install_name_tool -id "@loader_path/$(basename "$bin")" "$bin" ;;
      *)       install_name_tool -add_rpath "@loader_path" "$bin" 2>/dev/null || true ;;
    esac
    otool -L "$bin" | awk 'NR>1 {print $1}' | grep "^$PREFIX/bin/" | while read -r dep; do
      install_name_tool -change "$dep" "@loader_path/$(basename "$dep")" "$bin"
    done
  done
else
  # LD_RUN_PATH='$ORIGIN' avoids FFmpeg configure eval and Make $(eval) double-$ expansion,
  # guaranteeing DT_RUNPATH=$ORIGIN on both tools and every shared library.
  LD_RUN_PATH='$ORIGIN' make -j"${JOBS:-4}"
  make install

  rm -rf "$PREFIX/bin/pkgconfig" "$PREFIX/include" "$PREFIX/share"
  strip --strip-unneeded "$PREFIX/bin/ffmpeg" "$PREFIX/bin/ffprobe"
  for lib in "$PREFIX/bin"/*.so*; do
    if [ -f "$lib" ] && [ ! -L "$lib" ]; then
      strip --strip-unneeded "$lib"
    fi
  done

  for bin in "$PREFIX/bin/ffmpeg" "$PREFIX/bin/ffprobe" "$PREFIX/bin"/*.so*; do
    if [ -f "$bin" ] && [ ! -L "$bin" ]; then
      if ! readelf -d "$bin" | grep -Eq 'Library r(un)?path: \[\$ORIGIN\]'; then
        echo "ffmpeg-minimal: missing DT_RUNPATH=\$ORIGIN on $bin" >&2
        readelf -d "$bin" >&2 || true
        exit 1
      fi
    fi
  done
fi

printf '%s\n' "$STAMP" > "$PREFIX/.platform-ffmpeg-pin"
echo "ffmpeg-minimal: installed $STAMP into $PREFIX/bin"
