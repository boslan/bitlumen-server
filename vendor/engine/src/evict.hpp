// Memory budgets (package A): per torrent over ENGINE_MEM_MB, then overall
// over ENGINE_MEM_TOTAL_MB (LRU across torrents by Piece::touched). For each
// victim: MemStorage::drop, then — outside every lock — h.unhave_piece(p), so
// a reader that seeks back raises the piece again and it is fetched again.
// Runs on the tick thread (plan §3.2): async handle calls only, one lock at a time.
#pragma once

#include "config.hpp"
#include "memstore.hpp"

#include <libtorrent/torrent_handle.hpp>

#include <atomic>
#include <memory>
#include <utility>
#include <vector>

struct Evictor {
  explicit Evictor(Config const& cfg, std::shared_ptr<std::atomic<bool> const> stopping = nullptr);
  void tick(std::vector<std::pair<lt::torrent_handle, std::shared_ptr<MemStorage>>> const& live);
  void trim(std::vector<std::pair<lt::torrent_handle, std::shared_ptr<MemStorage>>> const& live);
  std::atomic<long> evicted{0};  // pieces dropped since start (/health)
  std::atomic<std::int64_t> mem_per_torrent{0};
  std::atomic<std::int64_t> mem_total{0};
  std::atomic<std::int64_t> readahead{0};

  Config const& cfg;
  std::shared_ptr<std::atomic<bool> const> stopping;
};
