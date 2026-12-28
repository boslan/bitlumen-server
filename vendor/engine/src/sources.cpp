// Per-source statistics (package D; sources.go ported 1:1 — see sources.hpp
// for the three places libtorrent forces a difference).
#include "sources.hpp"

#include "trackers.hpp"

#include <algorithm>

namespace {

bool pseudo(std::string const& src) { return src == kSourceDHT || src == kSourcePEX || src == kSourceIncoming; }

}  // namespace

Sources::Sources(NowFn now) : now(std::move(now)) { boot = this->now(); }

Sources::AddrSeen& Sources::Held::addr(std::string const& a) { return addrs[a]; }

void Sources::Held::named(std::string const& a, std::string const& source) {
  auto& seen = addr(a);
  seen.from.insert(source);
  if (seen.first.empty()) seen.first = source;
}

// hold starts noting a torrent; own is what it carries. The notes are the
// torrent's, not its infohash's: one removed and added straight back is a new
// hold, and the old one's drop folds the old notes only.
std::uint64_t Sources::hold(std::string const& hash, std::vector<std::string> const& own) {
  auto h = std::make_shared<Held>();
  h->hash = hash;
  h->own = own;
  h->added = now();
  std::lock_guard<std::mutex> l(mu);
  auto const id = next_hold++;
  held.emplace(id, std::move(h));
  return id;
}

void Sources::offered(std::uint64_t hold, std::string const& source, std::string const& addr) {
  std::lock_guard<std::mutex> l(mu);
  auto it = held.find(hold);
  if (it == held.end() || it->second->dropping) return;
  it->second->named(addr, source);
}

void Sources::connected(std::uint64_t hold, std::string const& addr) {
  auto const t = now();
  std::lock_guard<std::mutex> l(mu);
  auto it = held.find(hold);
  if (it == held.end() || it->second->dropping) return;
  auto& a = it->second->addr(addr);
  if (a.connected_at == SysClock::time_point::min()) a.connected_at = t;
}

// Taken while a dropped torrent waits for its connections to close: their
// bytes are what Go's synchronous Remove would have counted.
void Sources::closed(std::uint64_t hold, std::string const& addr, std::int64_t bytes) {
  std::lock_guard<std::mutex> l(mu);
  auto it = held.find(hold);
  if (it == held.end()) return;
  auto& h = *it->second;
  auto& a = h.addr(addr);
  a.connected = true;
  a.bytes += bytes;
  h.live.erase(addr);  // counted as closed now, not again as open
}

// from_tracker notes an announce's outcome and the peers it named.
void Sources::from_tracker(std::uint64_t hold, std::string const& url, std::vector<std::string> const& peers, bool ok,
                           std::string const& error) {
  auto const t = now();
  std::lock_guard<std::mutex> l(mu);
  auto it = held.find(hold);
  if (it == held.end() || it->second->dropping) return;
  auto& h = *it->second;
  auto& u = h.urls[url];
  if (!ok) {
    ++u.failed;
    u.last_error = error;
    u.last_error_at = t;
    return;
  }
  ++u.ok;
  u.last_ok = t;
  for (auto const& p : peers) h.named(p, url);
}

void Sources::set_own(std::uint64_t hold, std::vector<std::string> const& own) {
  std::lock_guard<std::mutex> l(mu);
  auto it = held.find(hold);
  if (it == held.end() || it->second->dropping) return;
  it->second->own = own;
}

// drop folds a torrent's notes into the counters, unless it is private (or
// its privacy never became known: a magnet dropped without metadata counts
// only on the trackers bitlumen listed and the pseudo-sources). listed is the
// default list now, taken before: no engine lock is asked for under mu.
void Sources::drop(std::uint64_t hold, bool is_public, std::set<std::string> const& listed) {
  std::lock_guard<std::mutex> l(mu);
  auto it = held.find(hold);
  if (it == held.end() || it->second->dropping) return;
  auto& h = *it->second;
  h.dropping = true;
  h.pub = is_public;
  h.listed = listed;
  if (!h.attached || h.removed) fold_locked(hold);
}

void Sources::attach(std::uint64_t hold) {
  std::lock_guard<std::mutex> l(mu);
  if (auto it = held.find(hold); it != held.end()) it->second->attached = true;
}

void Sources::removed(std::uint64_t hold) {
  std::lock_guard<std::mutex> l(mu);
  auto it = held.find(hold);
  if (it == held.end()) return;
  it->second->removed = true;
  it->second->live.clear();
  if (it->second->dropping) fold_locked(hold);
}

void Sources::live_bytes(std::uint64_t hold, std::map<std::string, std::int64_t> bytes) {
  std::lock_guard<std::mutex> l(mu);
  auto it = held.find(hold);
  if (it == held.end() || it->second->removed) return;
  it->second->live = std::move(bytes);
}

std::size_t Sources::holds() {
  std::lock_guard<std::mutex> l(mu);
  return held.size();
}

void Sources::fold_locked(std::uint64_t hold) {
  auto it = held.find(hold);
  if (it == held.end()) return;
  auto const h = it->second;
  held.erase(it);
  h->fold_into(totals, h->pub, h->listed, {});
}

// fold_into adds a torrent's notes to totals. live adds the payload bytes of
// connections still open, by address.
void Sources::Held::fold_into(std::map<std::string, Stats>& totals, bool is_public,
                              std::set<std::string> const& listed,
                              std::map<std::string, std::int64_t> const& live) const {
  auto is_listed = [&](std::string const& src) { return listed.count(src) > 0; };
  // "" is no source: an address connected before anything named it.
  auto counted = [&](std::string const& src) {
    return !src.empty() && (pseudo(src) || is_listed(src) || (is_public && Trackers::credential_free(src)));
  };
  auto get = [&](std::string const& src, bool bounded) -> Stats* {
    auto it = totals.find(src);
    if (it == totals.end()) {
      if (bounded && totals.size() >= kMaxSourceURLs) return nullptr;
      it = totals.emplace(src, Stats{}).first;
      it->second.url = src;
    }
    return &it->second;
  };
  for (auto const& [url, u] : urls) {
    if (!counted(url)) continue;
    // Past the bound only bitlumen's own list is taken up.
    Stats* st = get(url, !is_listed(url));
    if (!st) continue;
    ++st->torrents;
    st->ok += u.ok;
    st->failed += u.failed;
    if (u.last_ok > st->last_ok_at) {
      st->last_ok_at = u.last_ok;
      st->last_ok = rfc3339(unix_seconds(u.last_ok));
    }
    if (u.last_error_at > st->last_error_at) st->last_error_at = u.last_error_at;
    if (u.last_error_at == st->last_error_at && u.last_error_at != SysClock::time_point::min())
      st->last_error = u.last_error;
    // Empty after a success, as the contract says.
    if (!(st->last_ok_at < st->last_error_at)) st->last_error.clear();
  }
  AddrSeen const* first_conn = nullptr;
  for (auto const& [addr, a] : addrs) {
    if (a.connected_at != SysClock::time_point::min()) {
      if (!first_conn || a.connected_at < first_conn->connected_at) first_conn = &a;
      if (counted(a.first))
        if (Stats* st = get(a.first, !is_listed(a.first) && !pseudo(a.first))) ++st->first_connected;
    }
    bool connected = a.connected;
    std::int64_t bytes = a.bytes;
    if (auto l = live.find(addr); l != live.end()) {
      connected = true;
      bytes += l->second;
    }
    for (auto const& src : a.from) {
      if (!counted(src)) continue;
      Stats* st = get(src, !is_listed(src) && !pseudo(src));
      if (!st) continue;
      ++st->peers;
      // Raw count: a peer an uncounted (private) URL also named is no one's only.
      if (a.from.size() == 1) {
        ++st->only;
        if (connected) ++st->only_connected;
        st->only_bytes += bytes;
      }
    }
  }
  if (first_conn && counted(first_conn->first)) {
    if (Stats* st = get(first_conn->first, !is_listed(first_conn->first) && !pseudo(first_conn->first))) {
      ++st->first_of_torrent;
      auto const ms = std::chrono::duration_cast<std::chrono::milliseconds>(first_conn->connected_at - added).count();
      st->first_ms_sum += std::max<std::int64_t>(ms, 0);
    }
  }
  if (is_public) {
    for (auto const& url : own)
      if (Trackers::credential_free(url))
        if (Stats* st = get(url, true)) ++st->carried;
  }
}

nlohmann::json Sources::to_json(Stats const& st) {
  nlohmann::json j = {{"url", st.url},
                      {"ok", st.ok},
                      {"failed", st.failed},
                      {"last_error", st.last_error},
                      {"torrents", st.torrents},
                      {"peers", st.peers},
                      {"only", st.only},
                      {"only_connected", st.only_connected},
                      {"only_bytes", st.only_bytes},
                      {"carried", st.carried},
                      {"first_connected", st.first_connected},
                      {"first_of_torrent", st.first_of_torrent},
                      {"first_ms_sum", st.first_ms_sum}};
  if (!st.last_ok.empty()) j["last_ok"] = st.last_ok;
  return j;
}

// snapshot is the counters with every live torrent folded in as if dropped
// now. is_public says whether a held torrent has metadata and is not private;
// live gives its open connections' bytes by address. A dropped torrent still
// waiting for its connections to close folds with the verdict of its drop.
nlohmann::json Sources::snapshot(std::function<bool(std::string const&)> is_public, std::set<std::string> listed,
                                 std::function<std::map<std::string, std::int64_t>(std::string const&)> live) {
  std::map<std::string, Stats> out;
  std::vector<std::shared_ptr<Held>> holds;
  {
    std::lock_guard<std::mutex> l(mu);
    out = totals;
    holds.reserve(held.size());
    for (auto const& [id, h] : held) holds.push_back(h);
  }
  for (auto const& h : holds) {
    bool dropping = false;
    std::string hash;
    {
      std::lock_guard<std::mutex> l(mu);
      dropping = h->dropping;
      hash = h->hash;
    }
    // Engine calls outside the lock: the plugin takes mu on the network thread.
    bool pub = false;
    std::map<std::string, std::int64_t> conns;
    if (!dropping) {
      pub = is_public ? is_public(hash) : false;
      if (live) conns = live(hash);
    }
    std::lock_guard<std::mutex> l(mu);
    // A hold folded into totals after `out` was copied is folded here once;
    // one dropped since the first look folds with its drop's verdict too.
    if (dropping || h->dropping) {
      h->fold_into(out, h->pub, h->listed, h->live);
      continue;
    }
    for (auto const& [addr, b] : h->live) conns[addr] += b;
    h->fold_into(out, pub, listed, conns);
  }
  for (char const* src : {kSourceDHT, kSourcePEX, kSourceIncoming})
    if (!out.count(src)) out[src].url = src;
  // std::map: sorted by url (bytes), as Go's sort.Slice by URL.
  auto sources = nlohmann::json::array();
  for (auto const& [url, st] : out) sources.push_back(to_json(st));
  return {{"boot", rfc3339nano(boot)}, {"sources", std::move(sources)}};
}
