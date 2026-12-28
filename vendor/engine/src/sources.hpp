// Per-source peer statistics for GET /announce/stats (package D; sources.go
// ported 1:1). Which source named which peer: bitlumen keeps the trackers that
// bring peers no other source does. Every address offered to a held torrent is
// noted with every source that offered it, and when the torrent goes the
// addresses are folded into counters per source. A private torrent is never
// counted: its trackers carry passkeys and its peers are no guide to public ones.
//
// Fed from the network thread by the plugin (lt_plugin.hpp) — Sources::mu
// only, write and return — and folded at drop / snapshot. snapshot copies the
// holds out under mu, then asks is_public/live outside it.
//
// Differences from sources.go, each forced by libtorrent:
// - A hold is an id (the torrent's userdata), not the info-hash: a torrent
//   removed and added back is a new hold, as in Go, without a map by hash.
// - The fold of a dropped torrent waits for the library to have closed its
//   connections. Go's Remove closes them synchronously before drop; here
//   drop (Phase::Dropping) comes before remove_torrent, and the closed
//   connections' bytes reach Sources from the network thread afterwards. A
//   hold the plugin attached to folds at `removed` (torrent_removed_alert,
//   which libtorrent posts after disconnecting every peer) or drop, whichever
//   is second; a hold no plugin attached to (the pure tests) folds at drop.
// - Open connections' bytes come from the plugin's 1 s tick (`live_bytes`),
//   keyed by the address a source would have named (an incoming peer by its
//   listen port), so the HTTP side needs no get_peer_info round trip. The
//   snapshot's `live` callback is added on top (tests use it).
#pragma once

#include "util.hpp"

#include <nlohmann/json.hpp>

#include <cstdint>
#include <functional>
#include <map>
#include <memory>
#include <mutex>
#include <set>
#include <string>
#include <vector>

// The pseudo-sources announce URLs are judged against.
inline constexpr char const* kSourceDHT = "dht";
inline constexpr char const* kSourcePEX = "pex";
inline constexpr char const* kSourceIncoming = "incoming";

// At most this many URLs are counted; past it, only URLs on the default list
// are taken up (also the PUT /announce bound).
inline constexpr std::size_t kMaxSourceURLs = 1000;

struct Sources {
  explicit Sources(NowFn now = system_now());

  // hash, the torrent's own tracker URLs → a hold id (userdata of the add)
  std::uint64_t hold(std::string const& hash, std::vector<std::string> const& own);
  // source: "dht" | "pex" | "incoming" | a tracker URL; addr "ip:port"
  void offered(std::uint64_t hold, std::string const& source, std::string const& addr);
  void connected(std::uint64_t hold, std::string const& addr);
  void closed(std::uint64_t hold, std::string const& addr, std::int64_t bytes);  // payload bytes of the closed connection
  void from_tracker(std::uint64_t hold, std::string const& url, std::vector<std::string> const& peers, bool ok,
                    std::string const& error);
  void set_own(std::uint64_t hold, std::vector<std::string> const& own);  // SetTrackers on a held torrent
  void drop(std::uint64_t hold, bool is_public, std::set<std::string> const& listed);
  nlohmann::json snapshot(std::function<bool(std::string const& hash)> is_public, std::set<std::string> listed,
                          std::function<std::map<std::string, std::int64_t>(std::string const& hash)> live);

  // Plugin side (network thread; additions over plan §5):
  void attach(std::uint64_t hold);   // the torrent is in the session: its drop waits for `removed`
  void removed(std::uint64_t hold);  // torrent_removed_alert: every connection is closed
  // open connections' payload bytes by named address (replaces the last report)
  void live_bytes(std::uint64_t hold, std::map<std::string, std::int64_t> bytes);

  // How many holds are not yet folded (tests, /debug).
  std::size_t holds();

  // State. Package D may reshape these (not part of the interface).
  struct Stats {
    std::string url;
    std::int64_t ok = 0, failed = 0;
    std::string last_error, last_ok;
    std::int64_t torrents = 0, peers = 0, only = 0, only_connected = 0, only_bytes = 0, carried = 0;
    std::int64_t first_connected = 0, first_of_torrent = 0, first_ms_sum = 0;
    // When last_ok and last_error were last set: the later one stands. min() = never.
    SysClock::time_point last_ok_at = SysClock::time_point::min(), last_error_at = SysClock::time_point::min();
  };
  struct AddrSeen {
    std::set<std::string> from;
    std::string first;  // the source that named it before any other; "" for none yet
    SysClock::time_point connected_at = SysClock::time_point::min();  // first completed handshake
    bool connected = false;   // a connection to it has closed
    std::int64_t bytes = 0;   // payload bytes from connections now closed
  };
  struct UrlSeen {
    std::int64_t ok = 0, failed = 0;
    std::string last_error;
    SysClock::time_point last_ok = SysClock::time_point::min(), last_error_at = SysClock::time_point::min();
  };
  struct Held {
    std::string hash;
    std::map<std::string, AddrSeen> addrs;
    std::map<std::string, UrlSeen> urls;
    std::vector<std::string> own;
    SysClock::time_point added;
    std::map<std::string, std::int64_t> live;  // plugin tick
    bool attached = false, removed = false, dropping = false;
    bool pub = false;                           // the verdict given at drop
    std::set<std::string> listed;
    AddrSeen& addr(std::string const& a);
    void named(std::string const& a, std::string const& source);
    void fold_into(std::map<std::string, Stats>& totals, bool is_public, std::set<std::string> const& listed,
                   std::map<std::string, std::int64_t> const& live) const;
  };

  std::mutex mu;
  NowFn now;
  SysClock::time_point boot;
  std::uint64_t next_hold = 1;
  std::map<std::uint64_t, std::shared_ptr<Held>> held;
  std::map<std::string, Stats> totals;

  static nlohmann::json to_json(Stats const&);
  void fold_locked(std::uint64_t hold);  // drop + removed both in: into totals, forget the hold
};
