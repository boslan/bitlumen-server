// The held torrents (package B): add / upload / add_back / rem, metadata
// waits, the status cache, lifetimes, records.
//
// ============================ LOCK RULES (plan §3.3) ============================
// Engine locks: Registry::mu (held map + entry fields + status cache),
// Registry::limits_mu_ (leaf: serialises async apply_settings + upload_kbit mirror),
// MemStorage::mu (one per torrent), MemDiskIO::mu + MemDiskIO::registry_mu,
// Sources::mu, Trackers::mu, Persist::mu.
//
// 1. No two engine locks are ever held at once. There is no lock order because
//    there is no nesting: a function that needs two copies out under the first,
//    releases it, then takes the second.
// 2. No synchronous torrent_handle / session call under any engine lock:
//    status(), torrent_file(), have_piece(), trackers(), get_peer_info(),
//    info_hashes(), get_torrents(), session_state() — each is a round trip into
//    the network thread, which itself takes MemStorage::mu to write. Async calls
//    (set_piece_deadline, piece_priority, reset_piece_deadline, unhave_piece,
//    force_reannounce, replace_trackers, post_*, remove_torrent) never block,
//    but are made outside locks by convention too.
// 3. Code on the libtorrent network thread (disk_interface, plugin hooks,
//    plugin::on_alert) only writes into our structures under MemStorage::mu /
//    MemDiskIO::mu / Sources::mu and returns: no handle/session call, no
//    condition wait, never Registry::mu.
// 4. The plugin reaches our objects by the hold id in add_torrent_params::
//    userdata (util.hpp hold_userdata / hold_of), never by info_hashes().
// 5. Status needs no round trip: the tick posts post_torrent_updates(), the
//    alert thread stores each state_update_alert status in Entry::snap under
//    Registry::mu; file_stats/name/size come from Entry::ti.
// The prototype deadlocked within its first hour on rule 2.
// ===============================================================================
#pragma once

#include "config.hpp"
#include "util.hpp"

#include <libtorrent/alert.hpp>
#include <libtorrent/session.hpp>
#include <libtorrent/torrent_handle.hpp>
#include <libtorrent/torrent_info.hpp>
#include <libtorrent/torrent_status.hpp>
#include <libtorrent/units.hpp>

#include <atomic>
#include <chrono>
#include <condition_variable>
#include <cstdint>
#include <functional>
#include <map>
#include <memory>
#include <mutex>
#include <set>
#include <string>
#include <utility>
#include <vector>

struct Persist;

// Moments other modules hook (Registry::on_phase): Added — a fresh add or a
// re-add of a held hash (own_trackers may have grown); Metadata — ti is set
// (known_private decided; for a torrent added with its .torrent, right after
// Added); Dropping — before remove_torrent on a lifetime drop or rem, and for
// an add the session refused (a bare Entry: invalid h, only hash, title,
// own_trackers, source_hold). Hooks run on the calling thread with no engine lock held.
enum class Phase { Added, Metadata, Dropping };

struct Entry {
  std::string hash, title;
  std::int64_t stamped = 0, added = 0;  // unix s: status timestamp / Last-Modified (never moves)
  std::vector<std::string> own_trackers;
  // Always true in this engine: every entry in the map was added by this
  // process — Restore included, as the Go engine (its `since` is set on every
  // add path), so a restored dead magnet is dropped 90 s after the restart.
  bool from_this_process = false;
  lt::torrent_handle h;
  std::shared_ptr<lt::torrent_info const> ti;  // under Registry::mu; ti set once
  lt::torrent_status snap;                     // last state_update_alert status
  std::int64_t down_speed = 0, up_speed = 0;
  int dirtied_good = 0, dirtied_bad = 0;
  // Atomics: Reader (stream.hpp) updates them without Registry::mu.
  // last_use: unix seconds (the Go engine's lastUse) — add, get, held get,
  // stream open, reader close; not list or GET /torrent/{hash}.
  std::atomic<std::int64_t> last_use{0};
  std::atomic<int> readers{0};
  bool known_private = false;
  std::uint64_t source_hold = 0;

  // Package B may add fields below (not part of the interface).
  std::int64_t since = 0;                     // unix s (Registry::now) of this process's add: the no-metadata window
  std::int64_t base_down = -1, base_up = -1;  // speed baseline (total_download/total_upload, wire bytes)
  std::chrono::steady_clock::time_point base_at{};
  bool removed = false;                       // left the map (rem or drop): wait_metadata gives up
  std::vector<lt::file_index_t> order;        // ordered_files(ti), computed once outside mu when ti is set
};

// The speed arithmetic of the Go engine's sample (stream.go:163-228): wire
// bytes over the elapsed time since the previous update; the first update only
// sets the baseline; a counter that went backwards resets it. Under Registry::mu.
void update_speed(Entry&, std::int64_t total_down, std::int64_t total_up, std::chrono::steady_clock::time_point at);

// Why a torrent is to be dropped now, or "" to keep it (life.go dropReason):
// without metadata 90 s after this process's add; with it, no reader and
// `idle_s` since the last use. Unix seconds throughout.
constexpr std::int64_t kNoInfoDropS = 90;
std::string drop_reason(bool has_info, std::int64_t since, int readers, std::int64_t last_use, std::int64_t now,
                        std::int64_t idle_s);

struct Registry {
  Registry(lt::session& ses, Persist& persist, Config const& cfg, NowFn now = system_now(),
           std::shared_ptr<std::atomic<bool> const> stopping = nullptr);

  bool is_stopping() const { return ::is_stopping(stopping); }

  std::mutex mu;
  std::condition_variable cv;  // metadata in, removed
  // Every method below takes mu only around map/field access and never holds it across a session call.

  // Every add (add, upload, add_back, restore) builds add_torrent_params with:
  // flags −auto_managed −paused +default_dont_download (nothing downloads
  // unasked), max_connections = ENGINE_CONNS_PER_TORRENT, a save_path (unused
  // by MemDiskIO), userdata = hold_userdata(make_hold(hash, own)).
  Result<std::shared_ptr<Entry>> add(std::string const& link, std::string const& title);  // magnet | 40-hex; held → merge trackers, stamp now
  Result<std::shared_ptr<Entry>> upload(std::string const& torrent_bytes, std::string const& title);
  std::shared_ptr<Entry> find(std::string const& hash);
  std::vector<std::shared_ptr<Entry>> list();  // timestamp desc, title desc
  bool wait_metadata(std::shared_ptr<Entry> const&, std::chrono::milliseconds, std::function<bool()> const& cancelled);
  void rem(std::string const& hash);                                // always fine; waits ≤ 5 s for torrent_removed
  Result<std::shared_ptr<Entry>> add_back(std::string const& hash);  // from the record or bare magnet, stamped now
  void touch(std::shared_ptr<Entry> const&);                         // lastUse

  // start: every record with dropped == 0, from .torrent if kept else magnet, keeping `added`
  void restore();
  // alert thread: add_torrent, metadata_received (one torrent_file() call, no
  // lock), state_update, piece_finished / hash_failed, torrent_removed
  void on_alert(lt::alert* a);
  // tick: no metadata 90 s after this process's add, idle ENGINE_IDLE_MIN with no reader → drop
  void lifetimes();
  // Immediately drops all idle torrents (readers == 0), bypassing idle_min.
  void drop_idle_now();
  // Drops up to max_count oldest idle torrents (readers == 0) on write backpressure.
  std::size_t drop_oldest_idle(std::size_t max_count = 1);
  // record dropped=now, Phase::Dropping hooks, remove_torrent (async)
  void drop(std::shared_ptr<Entry> const&, std::string const& reason);
  // Sum of live readers (/health).
  int readers();
  // (hash, handle) of every held torrent, copied under mu (main.cpp's eviction hook).
  std::vector<std::pair<std::string, lt::torrent_handle>> handles();

  // Set by main.cpp before the first add (foundation wires them):
  // the Sources hold id for userdata (D implements Sources::hold).
  std::function<std::uint64_t(std::string const& hash, std::vector<std::string> const& own)> make_hold;
  // The full tracker list of a new add (own ∪ defaults, own first; private → own;
  // D's Trackers::for_torrent). Goes into add_torrent_params::trackers, so the
  // torrent starts with every tracker: a later replace_trackers would reset each
  // endpoint's start_sent and send `started` again.
  std::function<std::vector<std::string>(std::vector<std::string> const& own, bool known_private)> trackers_for;
  // Announce (D) and Sources (D) subscribe; called with no engine lock held.
  std::vector<std::function<void(Entry&, Phase)>> on_phase;

  // Updates session upload_rate_limit and atomic upload_kbit under a leaf mutex; returns previous kbit.
  int set_upload_kbit(int kbit);

  // State. Package B may reshape these (not part of the interface).
  lt::session& ses;
  Persist& persist;
  Config const& cfg;
  std::atomic<int> conns_per_torrent{0};
  std::atomic<int> idle_min{0};
  std::atomic<int> upload_kbit{0};
  NowFn now;
  std::shared_ptr<std::atomic<bool> const> stopping;
  std::map<std::string, std::shared_ptr<Entry>> held;  // lowercase v1 hex → entry
  // Hashes whose remove_torrent has not yet come back as torrent_removed_alert
  // (→ when it was asked), and hashes an add is putting into the session now.
  // An add of the same hash waits on cv for both (the Go engine's addMu and
  // closingWait), so no lock is ever held across add_torrent.
  std::map<std::string, std::chrono::steady_clock::time_point> removing;
  std::set<std::string> adding;

 private:
  struct AddSpec;
  std::mutex limits_mu_;  // leaf mutex: never nested with Registry::mu or other engine locks
  Result<std::shared_ptr<Entry>> add_spec(AddSpec spec);
  bool wait_clear(std::unique_lock<std::mutex>&, std::string const& hash, std::chrono::milliseconds);
  void run_hooks(Entry&, Phase);
  void forget(std::shared_ptr<Entry> const&, bool keep_record);
};
