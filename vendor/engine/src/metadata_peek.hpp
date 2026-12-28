// Metadata peek (patch 8): read the first ut_metadata pieces of a torrent's
// info dictionary before deciding whether to fetch the rest. For a DHT
// collector that sees many unknown info-hashes and keeps only some: the info
// dict's keys are bencoded in sorted order (`files`, `length`, `name`,
// `piece length`, `pieces`), so the file list and names sit in the first
// 16 KiB pieces and the heavy piece hashes at the end.
//
// The streaming engine (main.cpp) never installs this plugin and never sets a
// peek: there it is inert, and patch 8 with peek 0 is stock libtorrent.
//
// How a collector uses it (a session with libtorrent's default extensions —
// ut_metadata does the fetching):
//   auto store = std::make_shared<MetadataPeekStore>();
//   ses.add_extension(make_metadata_peek_plugin(store, 1));
//   … add_torrent(bare hash) …
//   // later: store->get(ih) holds piece 0 and total_size → decide
//   //   keep:   h.set_metadata_peek(0)   — every peer's next tick asks the rest
//   //   reject: ses.remove_torrent(h)
// A record goes by itself: when the dict is whole (ut_metadata clears the
// hook — a kept torrent's metadata is in torrent_file() from then on), and
// when its torrent object ends. So a dict of at most the peeked pieces
// completes with no record left to read: watch metadata_received_alert too.
//
// The plugin acts only in new_torrent: it sets the torrent's peek and its
// metadata_peek_hook, which ut_metadata calls for each piece below the peek
// that it accepted (one it asked for, in range, of a consistent total size).
// No extended-message parsing of its own, so its place in the extensions list
// does not matter. new_torrent runs on the network thread inside add_torrent,
// before the torrent is in the session's table: no connection — and no
// metadata request — exists yet, so the peek is set race-free. A torrent added
// with metadata gets neither. (Without the plugin's default peek, add the
// torrent paused, call set_metadata_peek, then resume: both go to the network
// thread in order. set_metadata_peek throws on a handle whose torrent is gone.)
//
// The bytes are UNVERIFIED: they are what a peer sent, and only the whole
// dict is checked against the info-hash. A lying peer can make the collector
// reject a torrent it would have kept (a false reject), nothing worse — a kept
// torrent's metadata is still verified before it is used. A later accepted
// copy of a piece replaces an earlier one, as in ut_metadata's own buffer.
//
// While peeking, a piece is asked of one peer at a time: another asks when
// that one refuses (dont_have), sends a piece ut_metadata rejects, or
// disconnects — at once — or after 10 s without an answer. A hold costs
// ~16 KiB a piece however many peers are connected. A peer that never
// announced metadata_size stamps no request time, so it holds no other peer
// off (stock libtorrent's rule). A refusing peer waits 15 s before it asks
// again, one whose piece was rejected 20 s (stock: a minute, 20–70 s). The
// first accepted piece fixes the dict's size, and it must agree with the size
// a handshake claimed: a liar's piece of another size is rejected, not kept.
//
// Cost of a hold, per torrent: ut_metadata's buffer of the dict's total_size,
// zero-filled at the first accepted piece (while peeking, not at a peer's
// handshake claim). While peeking that size is at most 4 MiB (and
// settings_pack::max_metadata_size, default 30 MiB); real dicts are
// 50–500 KB. Its peers stay connected and idle: when the session's or the
// torrent's connection slots run short, libtorrent drops peers neither side
// has been interested in for inactivity_timeout (600 s), and a remote may give
// up sooner. Decide well inside those 600 s — in seconds, in practice — and
// release or remove.
//
// Keying: by the info_hash_t the torrent was added with (as libtorrent's
// torrent::info_hash() reads at add). A hybrid added by its v1 hash stays
// keyed by that v1-only info_hash_t when its metadata later adds v2. A
// torrent re-added under the same hash writes a record of its own, and the
// old object's end does not drop it.
//
// NETWORK-THREAD RULES (as lt_plugin.hpp): new_torrent and the hook run on
// libtorrent's network thread. The hook only copies into the store under its
// mutex (a leaf); it never calls back into the torrent or the session.
// add_torrent_params::extensions run before the session's plugins; nothing
// here depends on that, but an extension that consumed ut_metadata's
// extended message there would starve it.
#pragma once

#include <libtorrent/extensions.hpp>
#include <libtorrent/info_hash.hpp>
#include <libtorrent/span.hpp>

#include <cstdint>
#include <map>
#include <memory>
#include <mutex>
#include <optional>
#include <string>

// What was peeked of one torrent's info dict.
struct PeekRecord {
  int total_size = 0;                // the dict's size, as ut_metadata holds it
  std::int64_t data_bytes = 0;       // bytes of every accepted peeked piece, a repeat counted again
  std::map<int, std::string> pieces;  // piece index → its bytes (16 KiB, the last one shorter)
};

class MetadataPeekStore {
 public:
  // A copy of the torrent's record, if a piece arrived.
  std::optional<PeekRecord> get(lt::info_hash_t const& ih) const;
  // The record, removed from the store (optional: it also goes by itself).
  std::optional<PeekRecord> take(lt::info_hash_t const& ih);

  // Network thread (the hook). `owner` tells the torrent object that wrote an
  // entry, so an old torrent object's end does not drop a re-added one's.
  void note(lt::info_hash_t const& ih, std::uint64_t owner, int piece, int total_size, lt::span<char const> bytes);
  void drop(lt::info_hash_t const& ih, std::uint64_t owner);

 private:
  struct Entry {
    std::uint64_t owner = 0;
    PeekRecord rec;
  };
  mutable std::mutex mu;  // leaf
  std::map<lt::info_hash_t, Entry> entries;
};

// The session plugin: gives every torrent added without metadata the hook into
// `store` and a peek of `peek_pieces` (0: none; the collector then sets it per
// torrent). The shared_ptr keeps the store alive as long as a torrent is.
std::shared_ptr<lt::plugin> make_metadata_peek_plugin(std::shared_ptr<MetadataPeekStore> store, int peek_pieces);
