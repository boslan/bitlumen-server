#!/bin/sh
# Builds the pinned libtorrent-rasterbar, with bitlumen's patches, as a static
# library installed into $PREFIX (/opt/lt). Runs in the Dockerfile's lt-base
# stage; also usable on a Linux host with the build dependencies installed.
#
#   scripts/libtorrent.sh [SRC_DIR] [PREFIX]
#
# Pinned to the v2.0.15 tag's commit (plan §1.2: 2.0, not 2.1 — the
# disk_interface shape). A bump is a deliberate edit of PIN (and TRY_SIGNAL,
# the deps/try_signal submodule commit of that tag), followed by scripts/test.sh.
set -eu
PIN=1eb18faeae156d8dbbab42935c082f8b81f50989        # v2.0.15
TRY_SIGNAL=105cce59972f925a33aa6b1c3109e4cd3caf583d # deps/try_signal at v2.0.15
HERE=$(cd "$(dirname "$0")/.." && pwd)
SRC=${1:-${LT_BUILD_DIR:-"$HERE/_libtorrent"}}
PREFIX=${2:-/opt/lt}
GENERATOR=${LT_GENERATOR:-"Unix Makefiles"}
sha1_stdin() {
  if command -v sha1sum >/dev/null 2>&1; then
    sha1sum | cut -c1-40
  else
    shasum -a 1 | cut -c1-40
  fi
}
STAMP="$PIN $(cat "$HERE"/patches/*.patch | sha1_stdin)"

if [ -f "$PREFIX/.bitlumen-pin" ] && [ "$(cat "$PREFIX/.bitlumen-pin")" = "$STAMP" ]; then
  echo "libtorrent: $PREFIX is current ($STAMP)"
  exit 0
fi

rm -rf "$SRC"
git init -q "$SRC"
git -C "$SRC" fetch -q --depth 1 https://github.com/arvidn/libtorrent "$PIN"
git -C "$SRC" -c advice.detachedHead=false checkout -q FETCH_HEAD
git init -q "$SRC/deps/try_signal"
git -C "$SRC/deps/try_signal" fetch -q --depth 1 https://github.com/arvidn/try_signal "$TRY_SIGNAL"
git -C "$SRC/deps/try_signal" -c advice.detachedHead=false checkout -q FETCH_HEAD

# By number: plain glob puts 10 before 2; awk extracts leading numeric index portably (no GNU sort -V).
awk_list() {
  for p in "$HERE"/patches/*.patch; do
    base="${p##*/}"
    num="${base%%-*}"
    printf '%s\t%s\n' "$num" "$p"
  done | sort -n -k1,1 | cut -f2-
}
awk_list | while read -r patch; do
  git -C "$SRC" apply "$patch"
done
# Each patch proves it landed.
grep -q 'bitlumen: unhave_piece' "$SRC/src/torrent.cpp"
grep -q 'bitlumen: unhave_piece' "$SRC/src/torrent_handle.cpp"
grep -q 'bitlumen: unhave_piece' "$SRC/include/libtorrent/torrent_handle.hpp"
grep -q 'bitlumen: no upload_only handshake' "$SRC/src/bt_peer_connection.cpp"
grep -q 'bitlumen: encrypted first' "$SRC/src/torrent_peer.cpp"
grep -q 'bitlumen: TCP first' "$SRC/src/peer_connection.cpp"
grep -q 'bitlumen: TCP first' "$SRC/src/torrent.cpp"
grep -q 'bitlumen: boost kept' "$SRC/src/torrent.cpp"
grep -q 'bitlumen: deadline order' "$SRC/src/request_blocks.cpp"
grep -q 'bitlumen: cancel dropped' "$SRC/src/torrent.cpp"
grep -q 'bitlumen: metadata peek' "$SRC/include/libtorrent/torrent.hpp"
grep -q 'bitlumen: metadata peek' "$SRC/include/libtorrent/torrent_handle.hpp"
grep -q 'bitlumen: metadata peek' "$SRC/src/torrent_handle.cpp"
grep -q 'bitlumen: metadata peek' "$SRC/src/ut_metadata.cpp"
grep -q 'bitlumen: inconsistent hashes' "$SRC/src/torrent.cpp"
grep -q 'bitlumen: evicted hashes' "$SRC/src/torrent.cpp"
grep -q 'bitlumen: evicted hashes' "$SRC/include/libtorrent/torrent.hpp"

cmake -S "$SRC" -B "$SRC/build" -G "$GENERATOR" \
  -DCMAKE_BUILD_TYPE=Release \
  -DCMAKE_CXX_STANDARD=17 \
  -DBUILD_SHARED_LIBS=OFF \
  -Ddeprecated-functions=OFF \
  -Dpython-bindings=OFF \
  -DCMAKE_INSTALL_PREFIX="$PREFIX" \
  ${LT_CMAKE_ARGS:-}
# Four jobs: at nproc an 8-core Docker Desktop VM with 7.6 GiB ran out of memory.
make -C "$SRC/build" -j"${JOBS:-4}"
make -C "$SRC/build" install
echo "$STAMP" > "$PREFIX/.bitlumen-pin"
echo "libtorrent: installed $STAMP into $PREFIX"
