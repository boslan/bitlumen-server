// Tracker sets and the re-ask cadence (package D; plan §1.1, §6 D4).
#include "announce.hpp"

#include <libtorrent/alert_types.hpp>
#include <libtorrent/announce_entry.hpp>

#include <exception>
#include <set>
#include <utility>

namespace {

std::vector<lt::announce_entry> entries(std::vector<std::string> const& own, std::vector<std::string> const& defaults) {
  std::vector<lt::announce_entry> out;
  std::set<std::string> seen;
  for (auto const& u : own)
    if (Trackers::announceable(u) && seen.insert(u).second) {
      lt::announce_entry ae(u);
      ae.tier = 0;
      out.push_back(std::move(ae));
    }
  for (auto const& u : defaults)
    if (seen.insert(u).second) {
      lt::announce_entry ae(u);
      ae.tier = 1;
      out.push_back(std::move(ae));
    }
  return out;
}

// An async handle call on a torrent that left the session throws
// invalid_torrent_handle: the torrent is gone, nothing to do.
template <class F>
void on_handle(lt::torrent_handle const& h, F&& f) {
  if (!h.is_valid()) return;
  try {
    f();
  } catch (std::exception const& e) {
    log_debug(std::string("announce: ") + e.what());
  }
}

}  // namespace

Announce::Announce(Trackers& trackers, Registry& registry) : trackers(trackers), registry(registry) {
  applied = trackers.urls();
}

void Announce::add_missing(lt::torrent_handle const& h, std::vector<std::string> const& own,
                           std::vector<std::string> const& defaults) {
  // torrent::add_tracker is a no-op for a URL it has (find_tracker): no reset.
  on_handle(h, [&] {
    for (auto const& ae : entries(own, defaults)) h.add_tracker(ae);
  });
}

void Announce::replace(lt::torrent_handle const& h, std::vector<std::string> const& own,
                       std::vector<std::string> const& defaults) {
  on_handle(h, [&] { h.replace_trackers(entries(own, defaults)); });
}

void Announce::apply_put(std::vector<Target> const& targets, std::vector<std::string> const& old_defaults,
                         std::vector<std::string> const& now_defaults) {
  auto const gained = Trackers::minus(now_defaults, old_defaults);
  auto const lost = Trackers::minus(old_defaults, now_defaults);
  for (auto const& t : targets) {
    if (t.known_private) continue;
    // A URL the torrent's own link names stays (Go: remove(minus(lost, own))).
    if (Trackers::minus(lost, t.own).empty()) {
      if (!gained.empty()) add_missing(t.h, {}, gained);
    } else {
      replace(t.h, t.own, now_defaults);
    }
  }
}

std::vector<Announce::Target> Announce::targets() {
  std::vector<Target> out;
  for (auto const& e : registry.list()) {
    Target t;
    {
      std::lock_guard<std::mutex> l(registry.mu);
      t.h = e->h;
      t.own = e->own_trackers;
      t.known_private = e->known_private || (e->ti && e->ti->priv());
      t.list_peers = e->snap.list_peers;
    }
    out.push_back(std::move(t));
  }
  return out;
}

void Announce::on_phase(Entry& e, Phase p) {
  lt::torrent_handle h;
  std::vector<std::string> own;
  bool known_private = false;
  {
    std::lock_guard<std::mutex> l(registry.mu);
    h = e.h;
    own = e.own_trackers;
    known_private = e.known_private || (e.ti && e.ti->priv());
  }
  switch (p) {
    case Phase::Added:
      // A fresh add carries the full set already; a re-add of a held hash may
      // bring new own URLs (merged from its magnet). Private: own only.
      add_missing(h, own, known_private ? std::vector<std::string>{} : trackers.urls());
      break;
    case Phase::Metadata:
      // BEP 27: a magnet that turns out private drops the defaults. No
      // Stopped goes to them (replace_trackers sends none; README).
      if (known_private) replace(h, own, {});
      break;
    case Phase::Dropping: {
      std::lock_guard<std::mutex> l(mu);
      last_reask.erase(h);
      asked.erase(h);
      break;
    }
  }
}

void Announce::on_put() {
  std::vector<std::string> old, now = trackers.urls();
  {
    std::lock_guard<std::mutex> l(mu);
    old = std::exchange(applied, now);
  }
  apply_put(targets(), old, now);
}

void Announce::tick() { reask(targets(), std::chrono::steady_clock::now()); }

void Announce::reask(std::vector<Target> const& targets, std::chrono::steady_clock::time_point now) {
  std::vector<lt::torrent_handle> ask;
  {
    std::lock_guard<std::mutex> l(mu);
    std::map<lt::torrent_handle, std::chrono::steady_clock::time_point> seen;
    for (auto const& t : targets) {
      if (!t.h.is_valid()) continue;
      auto it = last_reask.find(t.h);
      auto const last = it == last_reask.end() ? now : it->second;
      if (t.list_peers <= short_of_peers && it != last_reask.end() && now - last >= reask_interval) {
        seen[t.h] = now;
        asked[t.h] = true;
        ask.push_back(t.h);
      } else {
        seen[t.h] = last;
      }
    }
    for (auto it = asked.begin(); it != asked.end();) it = seen.count(it->first) ? std::next(it) : asked.erase(it);
    last_reask = std::move(seen);  // forgets torrents no longer held
  }
  for (auto const& h : ask) on_handle(h, [&] { h.post_trackers(); });
}

void Announce::on_tracker_list(lt::torrent_handle const& h, std::vector<lt::announce_entry> const& list) {
  {
    std::lock_guard<std::mutex> l(mu);
    if (!asked.erase(h)) return;
  }
  for (std::size_t idx = 0; idx < list.size(); ++idx) {
    bool working = false, failing = false;
    for (auto const& ep : list[idx].endpoints)
      for (auto const& ih : ep.info_hashes) {
        if (ih.fails > 0) failing = true;
        if (ih.start_sent && ih.fails == 0 && !ih.updating) working = true;
      }
    // Never a failing tracker early: it keeps libtorrent's backoff.
    if (!working || failing) continue;
    on_handle(h, [&] { h.force_reannounce(0, int(idx), lt::torrent_handle::ignore_min_interval); });
  }
}

void Announce::on_alert(lt::alert* a) {
  if (auto const l = lt::alert_cast<lt::tracker_list_alert>(a)) on_tracker_list(l->handle, l->trackers);
}
