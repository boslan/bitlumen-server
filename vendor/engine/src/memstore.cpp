// Payload in memory (package A, plan §6 A2): MemStorage holds one torrent's
// pieces, MemDiskIO is the session's disk_interface over them. Lock rules in
// memstore.hpp; the gist: the network thread only writes under MemStorage::mu
// / MemDiskIO::mu / registry_mu and returns, the hash pool reads a piece it
// holds by shared_ptr, and no two of these locks are ever held at once.
#include "memstore.hpp"

#include <libtorrent/alert_types.hpp>
#include <libtorrent/disk_observer.hpp>
#include <libtorrent/hasher.hpp>
#include <libtorrent/torrent.hpp>  // new_torrent's `torrent` is the lt::torrent: its info_hash() on the network thread

#include <boost/asio/executor_work_guard.hpp>
#include <boost/asio/post.hpp>

#include <algorithm>
#include <cstring>

namespace {
constexpr int kBlock = 16 * 1024;
std::atomic<std::int64_t> g_payload{0};  // every live storage's bytes (/health payload_bytes)
std::atomic<bool> g_soft_keep_head{false};

lt::storage_error read_error() {
  lt::storage_error err;
  err.operation = lt::operation_t::file_read;
  err.ec = boost::asio::error::eof;
  return err;
}
}  // namespace

// ---------------------------------------------------------------- Piece

Piece::Piece(int size)
    : data(new char[std::size_t(size)]), size(size), blocks(std::size_t((size + kBlock - 1) / kBlock), false) {}
bool Piece::complete() const { return have_blocks == int(blocks.size()); }

// ---------------------------------------------------------------- MemStorage

MemStorage::MemStorage(lt::file_storage const& f, lt::sha1_hash const& ih,
                       std::shared_ptr<std::atomic<bool> const> stopping_in)
    : stopping(std::move(stopping_in)), files(f), info_hash(ih), piece_len(std::max(1, f.piece_length())),
      total(f.total_size()), num_pieces(f.num_pieces()), pieces(std::size_t(f.num_pieces())) {
  for (auto i : f.file_range()) {
    if (!f.pad_file_at(i) || f.file_size(i) <= 0) continue;
    std::int64_t off = f.file_offset(i), end = off + f.file_size(i);
    while (off < end) {
      int const p = int(off / piece_len);
      std::int64_t const piece_end = std::min(end, std::int64_t(p + 1) * piece_len);
      pads[p].emplace_back(int(off - std::int64_t(p) * piece_len), int(piece_end - off));
      off = piece_end;
    }
  }
}

// A new buffer: pad ranges zeroed, blocks wholly inside them counted as had
// (libtorrent never requests or writes those).
std::shared_ptr<Piece> MemStorage::make_piece_locked(int p) {
  auto pc = std::make_shared<Piece>(piece_size(p));
  add_bytes_locked(pc->size);
  auto it = pads.find(p);
  if (it == pads.end()) return pc;
  for (auto const& [off, len] : it->second) std::memset(pc->data.get() + off, 0, std::size_t(len));
  for (std::size_t b = 0; b < pc->blocks.size(); ++b) {
    int const from = int(b) * kBlock, to = std::min(from + kBlock, pc->size);
    int covered = 0;
    for (auto const& [off, len] : it->second) covered += std::max(0, std::min(to, off + len) - std::max(from, off));
    if (covered == to - from) {
      pc->blocks[b] = true;
      ++pc->have_blocks;
    }
  }
  return pc;
}

std::shared_ptr<Piece> MemStorage::get_for_hash(int p) {
  std::lock_guard<std::mutex> l(mu);
  if (removed || p < 0 || p >= num_pieces) return nullptr;
  auto& pc = pieces[std::size_t(p)];
  if (!pc && pads.count(p)) pc = make_piece_locked(p);
  if (pc) pc->touched = next_touch();
  return pc;
}

MemStorage::~MemStorage() {
  g_payload -= bytes_;
  if (bytes_ > 0) MemDiskIO::notify_if_below_cap();
}

long MemStorage::next_touch() {
  static std::atomic<long> clock{0};
  return ++clock;
}

int MemStorage::piece_size(int p) const {
  if (p < 0 || p >= num_pieces) return 0;
  return p < num_pieces - 1 ? piece_len : int(total - std::int64_t(num_pieces - 1) * piece_len);
}

void MemStorage::add_bytes_locked(std::int64_t n) {
  bytes_ += n;
  g_payload += n;
}

bool MemStorage::write(int p, int off, char const* buf, int len) {
  if (len <= 0) return false;
  std::lock_guard<std::mutex> l(mu);
  if (removed || p < 0 || p >= num_pieces) return false;
  int const size = piece_size(p);
  if (off < 0 || off + len > size) return false;
  auto& pc = pieces[std::size_t(p)];
  bool allocated_new = false;
  if (!pc) {
    pc = make_piece_locked(p);
    allocated_new = true;
  }
  std::memcpy(pc->data.get() + off, buf, std::size_t(len));
  pc->touched = next_touch();
  for (int b = off / kBlock; b <= (off + len - 1) / kBlock; ++b) {
    if (!pc->blocks[std::size_t(b)]) {
      pc->blocks[std::size_t(b)] = true;
      ++pc->have_blocks;
    }
  }
  // Readers wait for piece_finished_alert (verify), not for bytes: verified-only (plan §3.4).
  return allocated_new;
}

std::shared_ptr<Piece> MemStorage::get(int p) {
  std::lock_guard<std::mutex> l(mu);
  if (removed || p < 0 || p >= num_pieces) return nullptr;
  auto const& pc = pieces[std::size_t(p)];
  if (pc) pc->touched = next_touch();
  return pc;
}

void MemStorage::clear(int p) {
  std::int64_t freed = 0;
  {
    std::lock_guard<std::mutex> l(mu);
    if (removed || p < 0 || p >= num_pieces) return;
    soft_kept.erase(p);
    auto& pc = pieces[std::size_t(p)];
    if (pc) {
      freed = pc->size;
      add_bytes_locked(-freed);
      pc.reset();
    }
  }
  if (freed > 0) MemDiskIO::notify_if_below_cap();
}

void MemStorage::verify(int p) {
  {
    std::lock_guard<std::mutex> l(mu);
    if (removed || p < 0 || p >= num_pieces) return;
    if (auto const& pc = pieces[std::size_t(p)]) pc->verified = true;
  }
  cv.notify_all();
}

void MemStorage::reader_at(ReaderId id, int p, StreamUrgency urgency) {
  std::lock_guard<std::mutex> l(mu);
  auto& r = readers[id];
  r.piece = p;
  r.urgency = urgency;
}

MemStorage::ReaderRaise MemStorage::reader_raise(ReaderId id, int dl_from, int dl_to, StreamUrgency urgency,
                                                 int tail_file) {
  std::lock_guard<std::mutex> l(mu);
  auto& self = readers[id];
  self.dl_from = dl_from;
  self.dl_to = dl_to;
  self.urgency = urgency;
  ReaderRaise out;
  for (auto const& [other_id, r] : readers) {
    if (other_id == id || r.dl_from < 0 || r.dl_to < r.dl_from) continue;
    if (static_cast<int>(r.urgency) < static_cast<int>(urgency)) {
      out.higher.emplace_back(r.dl_from, r.dl_to);
    }
  }
  if (tail_file >= 0) {
    auto const it = tails_started.find(tail_file);
    if (it != tails_started.end() && static_cast<int>(it->second) < static_cast<int>(urgency)) {
      out.skip_tail = true;
    }
  }
  return out;
}

void MemStorage::reader_gone(ReaderId id) {
  std::lock_guard<std::mutex> l(mu);
  readers.erase(id);
}

void MemStorage::reader_acquire() {
  std::lock_guard<std::mutex> l(mu);
  ++active_readers;
}

void MemStorage::reader_release(ReaderId id) {
  std::lock_guard<std::mutex> l(mu);
  readers.erase(id);
  --active_readers;
  if (active_readers <= 0) {
    active_readers = 0;
    if (g_soft_keep_head.load(std::memory_order_relaxed)) {
      for (int p : kept) {
        if (p >= 0 && p < num_pieces) {
          soft_kept.insert(p);
          if (auto const& pc = pieces[std::size_t(p)]) pc->touched = next_touch();
        }
      }
    }
    kept.clear();
  }
}

void MemStorage::keep(int first, int last) {
  std::lock_guard<std::mutex> l(mu);
  for (int p = std::max(0, first); p <= last && p < num_pieces; ++p) {
    kept.insert(p);
    soft_kept.erase(p);
  }
}

std::shared_ptr<Piece> MemStorage::wait_verified(int p, std::chrono::milliseconds step,
                                                 std::function<bool()> const& cancelled,
                                                 std::chrono::steady_clock::time_point give_up) {
  if (p < 0 || p >= num_pieces) return nullptr;
  std::unique_lock<std::mutex> l(mu);
  for (;;) {
    if (removed) return nullptr;
    auto const& pc = pieces[std::size_t(p)];
    if (pc && pc->verified) {
      pc->touched = next_touch();
      return pc;
    }
    if (is_stopping()) return nullptr;
    if (cancelled) {
      // The caller's check (a socket write test) may block: never under mu,
      // which the network thread takes to write.
      l.unlock();
      bool const stop = cancelled();
      l.lock();
      if (stop) return nullptr;
      if (removed) return nullptr;
    }
    auto const now = std::chrono::steady_clock::now();
    if (now >= give_up) return nullptr;
    cv.wait_for(l, std::min<std::chrono::steady_clock::duration>(step, give_up - now));
  }
}

// A reader at piece r keeps the piece behind it (ffmpeg seeks back a little)
// and its readahead ahead, as the Go engine's keeper (evict.go).
bool MemStorage::in_window_locked(int p) const {
  std::int64_t const win = window.load(std::memory_order_relaxed);
  int const ahead = int((win + piece_len - 1) / piece_len) + 1;
  for (auto const& [id, r] : readers)
    if (r.piece >= 0 && p >= r.piece - 1 && p <= r.piece + ahead) return true;
  return false;
}

// Only verified pieces: a complete one still waiting for its hash would fail
// the hash read, and a partial one is still being written.
bool MemStorage::evictable_locked(int p, bool allow_kept) const {
  auto const& pc = pieces[std::size_t(p)];
  return pc && pc->verified && (allow_kept || !kept.count(p)) && !in_window_locked(p);
}

std::vector<MemStorage::Candidate> MemStorage::candidates() const {
  std::lock_guard<std::mutex> l(mu);
  std::vector<Candidate> out;
  if (removed) return out;
  for (int p = 0; p < num_pieces; ++p)
    if (evictable_locked(p))
      out.push_back({pieces[std::size_t(p)]->touched, p, pieces[std::size_t(p)]->size, soft_kept.count(p) > 0});
  return out;
}

std::vector<MemStorage::Candidate> MemStorage::kept_candidates() const {
  std::lock_guard<std::mutex> l(mu);
  std::vector<Candidate> out;
  if (removed) return out;
  for (int p : kept) {
    if (p < 0 || p >= num_pieces) continue;
    auto const& pc = pieces[std::size_t(p)];
    if (pc && pc->verified && !in_window_locked(p)) out.push_back({pc->touched, p, pc->size, false});
  }
  return out;
}

void MemStorage::clear_soft_kept_if_idle() {
  std::lock_guard<std::mutex> l(mu);
  if (active_readers == 0) soft_kept.clear();
}

std::vector<int> MemStorage::all_evictable() const {
  std::lock_guard<std::mutex> l(mu);
  std::vector<int> out;
  if (removed) return out;
  for (int p = 0; p < num_pieces; ++p)
    if (evictable_locked(p)) out.push_back(p);
  return out;
}

std::vector<int> MemStorage::victims(std::int64_t need) {
  auto cand = candidates();
  std::sort(cand.begin(), cand.end(), [](Candidate const& a, Candidate const& b) {
    if (a.soft != b.soft) return !a.soft;
    return a.touched < b.touched;
  });
  std::vector<int> out;
  for (auto const& c : cand) {
    if (need <= 0) break;
    out.push_back(c.piece);
    need -= c.size;
  }
  return out;
}

std::int64_t MemStorage::drop_impl(std::vector<int> const& list, std::vector<int>* dropped, bool allow_kept) {
  std::int64_t freed = 0;
  {
    std::lock_guard<std::mutex> l(mu);
    if (removed) return 0;
    for (int p : list) {
      if (p < 0 || p >= num_pieces || !evictable_locked(p, allow_kept)) continue;
      soft_kept.erase(p);
      if (allow_kept) kept.erase(p);
      auto& pc = pieces[std::size_t(p)];
      freed += pc->size;
      add_bytes_locked(-pc->size);
      pc.reset();  // a reader still copying out holds its own shared_ptr
      if (dropped) dropped->push_back(p);
    }
  }
  if (freed > 0) MemDiskIO::notify_if_below_cap();
  return freed;
}

std::int64_t MemStorage::drop(std::vector<int> const& list, std::vector<int>* dropped) {
  return drop_impl(list, dropped, false);
}

std::int64_t MemStorage::drop_kept(std::vector<int> const& list, std::vector<int>* dropped) {
  return drop_impl(list, dropped, true);
}

std::int64_t MemStorage::bytes() const {
  std::lock_guard<std::mutex> l(mu);
  return bytes_;
}

bool MemStorage::is_removed() const {
  std::lock_guard<std::mutex> l(mu);
  return removed;
}

std::vector<int> MemStorage::unwanted(int from, int to) const {
  std::lock_guard<std::mutex> l(mu);
  std::vector<int> out;
  if (removed) return out;
  for (int p = std::max(0, from); p <= to && p < num_pieces; ++p) {
    auto const& pc = pieces[std::size_t(p)];
    if ((pc && pc->complete()) || kept.count(p) || in_window_locked(p)) continue;
    out.push_back(p);
  }
  return out;
}

bool MemStorage::has_verified(int p) const {
  std::lock_guard<std::mutex> l(mu);
  if (removed || p < 0 || p >= num_pieces) return false;
  auto const& pc = pieces[std::size_t(p)];
  return pc && pc->verified;
}

// ---------------------------------------------------------------- MemDiskIO

namespace {
std::int64_t g_window = 64 << 20;   // under MemDiskIO::registry_mu
std::int64_t g_budget = 256 << 20;  // under MemDiskIO::registry_mu
std::atomic<std::int64_t> g_hard_cap{0};
std::mutex g_observers_mu;
std::vector<std::shared_ptr<MemDiskIO::ObserverQueue>> g_observer_queues;
}  // namespace

struct MemDiskIO::ObserverQueue {
  explicit ObserverQueue(lt::io_context& io) : ioc(io) {}
  lt::io_context& ioc;
  std::mutex mu;
  std::vector<std::weak_ptr<lt::disk_observer>> list;
  bool dead = false;
};

std::mutex MemDiskIO::registry_mu;
std::map<lt::sha1_hash, std::weak_ptr<MemStorage>> MemDiskIO::registry;

MemDiskIO::MemDiskIO(lt::io_context& ioc, int hash_threads, std::shared_ptr<std::atomic<bool> const> stopping_in)
    : ioc(ioc), pool(std::size_t(std::max(1, hash_threads))),
      obs_queue(std::make_shared<ObserverQueue>(ioc)), stopping(std::move(stopping_in)) {
  std::lock_guard<std::mutex> l(g_observers_mu);
  g_observer_queues.push_back(obs_queue);
}

MemDiskIO::~MemDiskIO() {
  {
    std::lock_guard<std::mutex> l(g_observers_mu);
    std::erase(g_observer_queues, obs_queue);
  }
  if (obs_queue) {
    std::lock_guard<std::mutex> ql(obs_queue->mu);
    obs_queue->dead = true;
    obs_queue->list.clear();
  }
  pool.join();
}

lt::sha1_hash MemDiskIO::key_of(lt::info_hash_t const& ih) { return ih.has_v1() ? ih.v1 : ih.get_best(); }

std::shared_ptr<MemStorage> MemDiskIO::find(lt::sha1_hash const& ih) {
  std::lock_guard<std::mutex> l(registry_mu);
  auto it = registry.find(ih);
  return it == registry.end() ? nullptr : it->second.lock();
}

void MemDiskIO::notify_all_waiters() {
  std::vector<std::shared_ptr<MemStorage>> live;
  {
    std::lock_guard<std::mutex> l(registry_mu);
    for (auto const& [k, wp] : registry) {
      if (auto st = wp.lock()) live.push_back(std::move(st));
    }
  }
  for (auto const& st : live) st->cv.notify_all();
}

std::int64_t MemDiskIO::payload_bytes() { return g_payload.load(); }

std::int64_t MemDiskIO::hard_cap_bytes() { return g_hard_cap.load(); }

void MemDiskIO::set_limits(std::int64_t per_torrent, std::int64_t window, std::int64_t hard_cap) {
  std::vector<std::shared_ptr<MemStorage>> live;
  {
    std::lock_guard<std::mutex> l(registry_mu);
    g_budget = per_torrent;
    g_window = window;
    for (auto const& [k, wp] : registry) {
      if (auto st = wp.lock()) live.push_back(std::move(st));
    }
  }
  for (auto const& st : live) {
    st->budget.store(per_torrent, std::memory_order_relaxed);
    st->window.store(window, std::memory_order_relaxed);
  }
  g_hard_cap.store(hard_cap);
  notify_if_below_cap();
}

void MemDiskIO::set_soft_keep_head(bool enabled) {
  g_soft_keep_head.store(enabled, std::memory_order_relaxed);
}

bool MemDiskIO::has_waiters() {
  std::vector<std::shared_ptr<ObserverQueue>> queues;
  {
    std::lock_guard<std::mutex> l(g_observers_mu);
    queues = g_observer_queues;
  }
  for (auto const& q : queues) {
    if (!q) continue;
    std::lock_guard<std::mutex> ql(q->mu);
    if (q->dead) continue;
    for (auto const& w : q->list) {
      if (!w.expired()) return true;
    }
  }
  return false;
}

void MemDiskIO::notify_if_below_cap() {
  std::int64_t const cap = g_hard_cap.load();
  if (cap > 0 && g_payload.load() >= cap) return;
  std::vector<std::shared_ptr<ObserverQueue>> queues;
  {
    std::lock_guard<std::mutex> l(g_observers_mu);
    queues = g_observer_queues;
  }
  for (auto const& q : queues) {
    if (!q) continue;
    std::vector<std::weak_ptr<lt::disk_observer>> pending;
    {
      std::lock_guard<std::mutex> ql(q->mu);
      if (q->dead || q->list.empty()) continue;
      pending.swap(q->list);
    }
    boost::asio::post(q->ioc, [q, pending = std::move(pending)]() mutable {
      {
        std::lock_guard<std::mutex> ql(q->mu);
        if (q->dead) return;
      }
      for (auto& w : pending) {
        if (auto obs = w.lock()) obs->on_disk();
      }
    });
  }
}

void MemDiskIO::on_alert(lt::alert* a) {
  if (auto* f = lt::alert_cast<lt::piece_finished_alert>(a)) {
    if (auto st = find(key_of(f->handle.info_hashes()))) st->verify(static_cast<int>(f->piece_index));
  }
}

std::shared_ptr<MemStorage> MemDiskIO::at(lt::storage_index_t i) {
  std::lock_guard<std::mutex> l(mu);
  auto const n = std::size_t(int(static_cast<std::uint32_t>(i)));
  return n < slots.size() ? slots[n] : nullptr;
}

lt::storage_holder MemDiskIO::new_torrent(lt::storage_params const& p, std::shared_ptr<void> const& torrent) {
  // storage_params::info_hash is get_best() — v2 on a hybrid — while the
  // registry is keyed like Entry::hash (v1 when there is one). We are on the
  // network thread: the torrent's own info_hash() is safe to read here.
  lt::sha1_hash key = p.info_hash;
  if (torrent) key = key_of(static_cast<lt::torrent const*>(torrent.get())->info_hash());
  auto st = std::make_shared<MemStorage>(p.files, key, stopping);
  {
    std::lock_guard<std::mutex> l(registry_mu);
    st->budget = g_budget;
    st->window = g_window;
  }
  int idx;
  {
    std::lock_guard<std::mutex> l(mu);
    if (free_slots.empty()) {
      idx = int(slots.size());
      slots.push_back(st);
    } else {
      idx = free_slots.back();
      free_slots.pop_back();
      slots[std::size_t(idx)] = st;
    }
  }
  {
    std::lock_guard<std::mutex> l(registry_mu);
    registry[key] = st;
  }
  return lt::storage_holder(lt::storage_index_t(idx), *this);
}

void MemDiskIO::remove_torrent(lt::storage_index_t i) {
  std::shared_ptr<MemStorage> st;
  {
    std::lock_guard<std::mutex> l(mu);
    auto const n = std::size_t(int(static_cast<std::uint32_t>(i)));
    if (n >= slots.size() || !slots[n]) return;
    st = std::move(slots[n]);
    free_slots.push_back(int(static_cast<std::uint32_t>(i)));
  }
  {
    std::lock_guard<std::mutex> l(registry_mu);
    auto it = registry.find(st->info_hash);
    // A re-add of the same hash may already have its own storage here.
    if (it != registry.end() && (it->second.expired() || it->second.lock() == st)) registry.erase(it);
  }
  {
    std::lock_guard<std::mutex> l(st->mu);
    st->removed = true;
    st->pieces.clear();
    st->add_bytes_locked(-st->bytes_);
  }
  notify_if_below_cap();
  st->cv.notify_all();
}

void MemDiskIO::async_read(lt::storage_index_t si, lt::peer_request const& r,
                           std::function<void(lt::disk_buffer_holder, lt::storage_error const&)> handler,
                           lt::disk_job_flags_t) {
  // Uploads copy the block out: a piece evicted while it is being sent must
  // not take the buffer with it. Upload is capped, the copy is cheap. An
  // evicted piece answers an error: libtorrent sends dont_have + reject
  // (peer_connection::on_disk_read_complete) and keeps the peer.
  auto st = at(si);
  auto pc = st ? st->get(static_cast<int>(r.piece)) : nullptr;
  lt::storage_error err;
  char* buf = nullptr;
  int len = 0;
  if (!pc || !pc->complete() || r.start < 0 || r.length <= 0 || r.start + r.length > pc->size) {
    err = read_error();
  } else {
    len = r.length;
    buf = new char[std::size_t(len)];
    std::memcpy(buf, pc->data.get() + r.start, std::size_t(len));
  }
  boost::asio::post(ioc, [=, this, handler = std::move(handler)] {
    handler(lt::disk_buffer_holder(*this, buf, len), err);
  });
}

bool MemDiskIO::async_write(lt::storage_index_t si, lt::peer_request const& r, char const* buf,
                            std::shared_ptr<lt::disk_observer> o, std::function<void(lt::storage_error const&)> handler,
                            lt::disk_job_flags_t) {
  bool allocated_new = false;
  if (auto st = at(si)) allocated_new = st->write(static_cast<int>(r.piece), r.start, buf, r.length);
  boost::asio::post(ioc, [handler = std::move(handler)] { handler(lt::storage_error()); });
  if (!allocated_new) return false;
  std::int64_t const cap = g_hard_cap.load();
  if (cap <= 0 || g_payload.load() < cap) return false;
  if (o && obs_queue) {
    {
      std::lock_guard<std::mutex> ql(obs_queue->mu);
      if (!obs_queue->dead) {
        bool const already = std::any_of(obs_queue->list.begin(), obs_queue->list.end(),
                                         [&](std::weak_ptr<lt::disk_observer> const& w) { return w.lock().get() == o.get(); });
        if (!already) obs_queue->list.push_back(o);
      }
    }
    // Payload may have dropped below cap while queuing the observer; wake immediately to prevent a missed signal.
    if (g_payload.load() < cap) {
      notify_if_below_cap();
      return false;
    }
  }
  return true;
}

void MemDiskIO::async_hash(lt::storage_index_t si, lt::piece_index_t const piece,
                           lt::span<lt::sha256_hash> block_hashes, lt::disk_job_flags_t,
                           std::function<void(lt::piece_index_t, lt::sha1_hash const&, lt::storage_error const&)> handler) {
  auto st = at(si);
  // v2 block layout from the storage's own copy of the files, read here on
  // the network thread; the pool job touches only the piece buffer.
  int const size2 = st && !block_hashes.empty() ? st->files.piece_size2(piece) : 0;
  int const blocks2 = st && !block_hashes.empty() ? st->files.blocks_in_piece2(piece) : 0;
  auto pc = st ? st->get_for_hash(static_cast<int>(piece)) : nullptr;
  // The work guard keeps the session's io_context running until the result
  // is posted, as libtorrent's own disk io does: a hash finished after the
  // session's abort otherwise left its handler (and a torrent) in a queue
  // the network thread had stopped running, freed in ~session — «corrupted
  // double-linked list» on the host (2026-10-24).
  boost::asio::post(pool, [=, this, work = boost::asio::make_work_guard(ioc), handler = std::move(handler)]() mutable {
    lt::storage_error err;
    lt::sha1_hash h;
    if (!pc || !pc->complete()) {
      err = read_error();
    } else {
      std::int64_t off = 0;
      for (int k = 0; k < blocks2 && k < int(block_hashes.size()); ++k) {
        auto const len = std::min<std::int64_t>(lt::default_block_size, size2 - off);
        block_hashes[k] = lt::hasher256(pc->data.get() + off, int(len)).final();
        off += len;
      }
      h = lt::hasher(pc->data.get(), pc->size).final();
    }
    boost::asio::post(ioc, [=, handler = std::move(handler)] { handler(piece, h, err); });
    work.reset();
  });
}

void MemDiskIO::async_hash2(lt::storage_index_t si, lt::piece_index_t const piece, int const offset,
                            lt::disk_job_flags_t,
                            std::function<void(lt::piece_index_t, lt::sha256_hash const&, lt::storage_error const&)> handler) {
  auto st = at(si);
  int const size2 = st ? st->files.piece_size2(piece) : 0;
  auto pc = st ? st->get_for_hash(static_cast<int>(piece)) : nullptr;
  // The work guard: as in async_hash.
  boost::asio::post(pool, [=, this, work = boost::asio::make_work_guard(ioc), handler = std::move(handler)]() mutable {
    lt::storage_error err;
    lt::sha256_hash h;
    int const len = std::min(lt::default_block_size, size2 - offset);
    if (!pc || len <= 0 || offset < 0 || offset + len > pc->size) {
      err = read_error();
    } else {
      h = lt::hasher256(pc->data.get() + offset, len).final();
    }
    boost::asio::post(ioc, [=, handler = std::move(handler)] { handler(piece, h, err); });
    work.reset();
  });
}

void MemDiskIO::async_move_storage(lt::storage_index_t, std::string p, lt::move_flags_t,
                                   std::function<void(lt::status_t, std::string const&, lt::storage_error const&)> handler) {
  boost::asio::post(ioc, [p = std::move(p), handler = std::move(handler)] {
    handler(lt::status_t::fatal_disk_error, p,
            lt::storage_error(lt::error_code(boost::system::errc::operation_not_supported, lt::system_category())));
  });
}
void MemDiskIO::async_release_files(lt::storage_index_t, std::function<void()> handler) {
  if (handler) boost::asio::post(ioc, std::move(handler));
}
void MemDiskIO::async_check_files(lt::storage_index_t, lt::add_torrent_params const*,
                                  lt::aux::vector<std::string, lt::file_index_t>,
                                  std::function<void(lt::status_t, lt::storage_error const&)> handler) {
  boost::asio::post(ioc, [handler = std::move(handler)] { handler(lt::status_t::no_error, lt::storage_error()); });
}
void MemDiskIO::async_stop_torrent(lt::storage_index_t, std::function<void()> handler) {
  if (handler) boost::asio::post(ioc, std::move(handler));
}
void MemDiskIO::async_rename_file(lt::storage_index_t, lt::file_index_t index, std::string name,
                                  std::function<void(std::string const&, lt::file_index_t, lt::storage_error const&)> handler) {
  boost::asio::post(ioc, [=, handler = std::move(handler)] { handler(name, index, lt::storage_error()); });
}
void MemDiskIO::async_delete_files(lt::storage_index_t, lt::remove_flags_t,
                                   std::function<void(lt::storage_error const&)> handler) {
  boost::asio::post(ioc, [handler = std::move(handler)] { handler(lt::storage_error()); });
}
void MemDiskIO::async_set_file_priority(
    lt::storage_index_t, lt::aux::vector<lt::download_priority_t, lt::file_index_t> prio,
    std::function<void(lt::storage_error const&, lt::aux::vector<lt::download_priority_t, lt::file_index_t>)> handler) {
  // Priorities cost nothing in memory: accept them.
  boost::asio::post(ioc, [prio = std::move(prio), handler = std::move(handler)] { handler(lt::storage_error(), prio); });
}
void MemDiskIO::async_clear_piece(lt::storage_index_t si, lt::piece_index_t index,
                                  std::function<void(lt::piece_index_t)> handler) {
  // A failed hash: the bytes go, libtorrent fetches the piece again.
  if (auto st = at(si)) st->clear(static_cast<int>(index));
  boost::asio::post(ioc, [=, handler = std::move(handler)] { handler(index); });
}
void MemDiskIO::update_stats_counters(lt::counters&) const {}
std::vector<lt::open_file_state> MemDiskIO::get_status(lt::storage_index_t) const { return {}; }
void MemDiskIO::abort(bool) {}
void MemDiskIO::submit_jobs() {}
void MemDiskIO::settings_updated() {}
void MemDiskIO::free_disk_buffer(char* b) { delete[] b; }
