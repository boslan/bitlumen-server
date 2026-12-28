// Memory budgets (package A, plan §6 A4), the Go engine's evict.go: each
// torrent over its own limit, then all of them over the total, least recently
// used first. A piece is dropped from the store first and libtorrent told
// after (h.unhave_piece, the patch): a reader that comes back to it raises it
// and it is fetched again. Tick thread; one lock at a time (inside
// MemStorage), handle calls outside every lock.
#include "evict.hpp"

#include <algorithm>
#include <exception>

namespace {

// Tells libtorrent the dropped pieces are gone. The torrent may have left the
// session since the tick copied its handle: async_call throws then.
void unhave(lt::torrent_handle const& h, std::vector<int> const& pieces, bool stopping) {
  if (pieces.empty() || stopping) return;
  try {
    for (int p : pieces) h.unhave_piece(lt::piece_index_t(p));
  } catch (std::exception const& e) {
    log_debug(std::string("evict: unhave on a torrent that left: ") + e.what());
  }
}

struct Cand {
  bool soft;
  long touched;
  std::size_t torrent;
  int piece;
  int size;
};

long drop_candidates(std::vector<std::pair<lt::torrent_handle, std::shared_ptr<MemStorage>>> const& live,
                     std::vector<Cand>& cands, std::int64_t need, bool allow_kept, bool stopping) {
  std::sort(cands.begin(), cands.end(), [](Cand const& a, Cand const& b) {
    if (a.soft != b.soft) return !a.soft;
    return a.touched < b.touched;
  });
  std::vector<std::vector<int>> chosen(live.size());
  for (auto const& c : cands) {
    if (need <= 0) break;
    chosen[c.torrent].push_back(c.piece);
    need -= c.size;
  }
  long count = 0;
  for (std::size_t i = 0; i < live.size(); ++i) {
    if (chosen[i].empty()) continue;
    std::vector<int> dropped;
    if (allow_kept) live[i].second->drop_kept(chosen[i], &dropped);
    else live[i].second->drop(chosen[i], &dropped);
    unhave(live[i].first, dropped, stopping);
    count += long(dropped.size());
  }
  return count;
}

}  // namespace

Evictor::Evictor(Config const& cfg, std::shared_ptr<std::atomic<bool> const> stopping_in)
    : mem_per_torrent(cfg.mem_per_torrent), mem_total(cfg.mem_total), readahead(cfg.readahead), cfg(cfg),
      stopping(std::move(stopping_in)) {}

void Evictor::tick(std::vector<std::pair<lt::torrent_handle, std::shared_ptr<MemStorage>>> const& live) {
  std::int64_t const per_torrent_limit = mem_per_torrent.load(std::memory_order_relaxed);
  std::int64_t const total_limit = mem_total.load(std::memory_order_relaxed);
  bool const stop_now = ::is_stopping(stopping);

  // Each torrent over its own budget.
  for (auto const& [h, st] : live) {
    if (!st) continue;
    std::int64_t const over = st->bytes() - per_torrent_limit;
    if (over <= 0) continue;
    std::vector<int> dropped;
    st->drop(st->victims(over), &dropped);
    unhave(h, dropped, stop_now);
    evicted += long(dropped.size());
  }

  // All of them over the total: one LRU across torrents (MemStorage::next_touch is global).
  // When peers are paused at the hard write cap, drop enough to fall strictly below
  // total_limit so async_write observers wake up.
  std::int64_t total_now = 0;
  for (auto const& [h, st] : live)
    if (st) total_now += st->bytes();
  std::int64_t over = total_now - total_limit;
  bool const waiters = MemDiskIO::has_waiters();
  if (over <= 0 && !waiters) return;
  if (waiters) over = std::max<std::int64_t>(over + 1, 1);

  std::vector<Cand> all;
  for (std::size_t i = 0; i < live.size(); ++i) {
    if (!live[i].second) continue;
    for (auto const& c : live[i].second->candidates()) all.push_back({c.soft, c.touched, i, c.piece, c.size});
  }
  evicted += drop_candidates(live, all, over, false, stop_now);

  // Tier-2 deadlock breaker: if write backpressure is still active after normal eviction,
  // drop verified kept (head/tail) pieces outside active reader windows.
  if (!MemDiskIO::has_waiters()) return;
  std::int64_t const hard_cap = MemDiskIO::hard_cap_bytes();
  std::int64_t const payload = MemDiskIO::payload_bytes();
  std::int64_t need = 1;
  if (hard_cap > 0 && payload >= hard_cap) need = std::max<std::int64_t>(need, payload - hard_cap + 1);
  total_now = 0;
  for (auto const& [h, st] : live)
    if (st) total_now += st->bytes();
  need = std::max<std::int64_t>(need, total_now - total_limit + 1);

  std::vector<Cand> emergency;
  for (std::size_t i = 0; i < live.size(); ++i) {
    if (!live[i].second) continue;
    for (auto const& c : live[i].second->kept_candidates()) emergency.push_back({false, c.touched, i, c.piece, c.size});
  }
  evicted += drop_candidates(live, emergency, need, true, stop_now);
}

void Evictor::trim(std::vector<std::pair<lt::torrent_handle, std::shared_ptr<MemStorage>>> const& live) {
  for (auto const& [h, st] : live) {
    if (!st) continue;
    st->clear_soft_kept_if_idle();
    auto const victims = st->all_evictable();
    if (victims.empty()) continue;
    std::vector<int> dropped;
    st->drop(victims, &dropped);
    unhave(h, dropped, ::is_stopping(stopping));
    evicted += long(dropped.size());
  }
}
