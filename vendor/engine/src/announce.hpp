// The tracker set of each held torrent and the re-ask cadence (package D;
// plan §1.1). Native libtorrent announcing. A new add already carries own ∪
// defaults (Registry::trackers_for → add_torrent_params::trackers). Afterwards
// only add_tracker for URLs a torrent lacks (Phase::Added of a held re-add, PUT
// /announce gains) — replace_trackers resets every endpoint's start_sent, so it is
// kept for what must drop trackers: a private verdict on Metadata (→ own only)
// and PUT removals. Plus a re-ask every minute while a torrent is short of
// peers (tick → post_trackers; tracker_list_alert → force_reannounce of the
// working entries only).
// Handle calls here are async and made outside every lock.
//
// Differs from announce.go (README table): no Stopped to trackers dropped by a
// PUT or a private verdict (replace_trackers sends none), and a torrent that
// loses a tracker by PUT announces `started` again to the ones it keeps
// (replace_trackers resets them); numwant is always 200; the failure backoff is
// libtorrent's (tracker_backoff), not 60 s doubling to 15 min.
#pragma once

#include "registry.hpp"
#include "trackers.hpp"

#include <libtorrent/alert.hpp>
#include <libtorrent/torrent_handle.hpp>

#include <chrono>
#include <map>
#include <mutex>
#include <string>
#include <vector>

struct Announce {
  Announce(Trackers&, Registry&);
  void on_phase(Entry&, Phase);   // Registry::on_phase hook
  void on_put();                  // after Trackers::set
  void tick();                    // Tick hook (1 s)
  void on_alert(lt::alert*);      // alert thread: tracker_list_alert

  // The pieces the hooks above are made of (tests drive them on a bare session).
  struct Target {
    lt::torrent_handle h;
    std::vector<std::string> own;
    bool known_private = false;
    int list_peers = 0;
  };
  // Adds the torrent's own URLs (tier 0) and the defaults (tier 1) it lacks; no reset.
  static void add_missing(lt::torrent_handle const&, std::vector<std::string> const& own,
                          std::vector<std::string> const& defaults);
  // Replaces the set: own (tier 0) then the defaults (tier 1). Resets start_sent.
  static void replace(lt::torrent_handle const&, std::vector<std::string> const& own,
                      std::vector<std::string> const& defaults);
  // PUT: every non-private target gains `now ∖ old`; one that loses a URL its own
  // link does not name gets the whole set replaced.
  static void apply_put(std::vector<Target> const&, std::vector<std::string> const& old_defaults,
                        std::vector<std::string> const& now_defaults);
  // Re-ask: targets with list_peers ≤ short_of_peers whose last re-ask is
  // reask_interval old get post_trackers(); the first sight only starts the clock.
  void reask(std::vector<Target> const&, std::chrono::steady_clock::time_point now);
  // tracker_list_alert of a torrent we asked: force_reannounce the working entries.
  void on_tracker_list(lt::torrent_handle const&, std::vector<lt::announce_entry> const&);

  std::chrono::steady_clock::duration reask_interval = std::chrono::seconds(60);  // contract §3: every minute
  int short_of_peers = 50;                                                       // contract §3: TotalPeers ≤ 50

  // State. Package D may reshape these (not part of the interface).
  Trackers& trackers;
  Registry& registry;
  std::mutex mu;  // the maps below and `applied`
  std::map<lt::torrent_handle, std::chrono::steady_clock::time_point> last_reask;
  std::map<lt::torrent_handle, bool> asked;  // post_trackers in flight
  std::vector<std::string> applied;          // the defaults held torrents carry
  std::vector<Target> targets();             // copied out of the registry under Registry::mu
};
