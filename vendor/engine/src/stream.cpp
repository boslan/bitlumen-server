// A file open for one stream (package A, plan §3.4 / §6 A5), from the
// prototype's handle_stream and the Go engine's stream.go. Lock rule: the
// Reader takes MemStorage::mu only (inside MemStorage's methods, plus
// tails_started once in open); every handle call is async, made with no lock
// held, wrapped in try/catch — on the slow shutdown path, or once its torrent
// left the session, an async call on the handle throws, and inside
// cpp-httplib's content provider an exception would abort the process.
#include "stream.hpp"

#include <algorithm>
#include <atomic>
#include <exception>

namespace {

std::atomic<ReaderId> g_next_reader{0};

struct UrgencyDeadlines {
  int base_ms;
  int step_ms;
  int tail_ms;
};

// Viewer uses the measured 100 ms / 300 ms streaming schedule. Normal stays at
// least 1 s behind Viewer even across the 1 s wait_verified refresh loop.
// Background stays well behind both so prefetch, races, and seeding yield.
constexpr UrgencyDeadlines kViewerDeadlines{100, 100, 300};
constexpr UrgencyDeadlines kNormalDeadlines{2000, 200, 2400};
constexpr UrgencyDeadlines kBackgroundDeadlines{8000, 500, 9000};

UrgencyDeadlines deadlines_for(StreamUrgency u) {
  switch (u) {
    case StreamUrgency::Viewer:
      return kViewerDeadlines;
    case StreamUrgency::Background:
      return kBackgroundDeadlines;
    case StreamUrgency::Normal:
      return kNormalDeadlines;
  }
  return kNormalDeadlines;
}

bool in_ranges(int p, std::vector<std::pair<int, int>> const& ranges) {
  for (auto const& [lo, hi] : ranges)
    if (p >= lo && p <= hi) return true;
  return false;
}

// Runs `fn` with the handle unless the engine is stopping; an exception (an
// invalid handle) is logged at debug and swallowed.
template <class Fn>
void with_handle(char const* what, bool stopping, Fn&& fn) {
  if (stopping) return;
  try {
    fn();
  } catch (std::exception const& e) {
    log_debug(std::string("stream: ") + what + ": " + e.what());
  }
}

}  // namespace

StreamUrgency parse_urgency(std::string_view s) {
  std::string const v = lower(std::string(s));
  if (v == "viewer") return StreamUrgency::Viewer;
  if (v == "background") return StreamUrgency::Background;
  return StreamUrgency::Normal;
}

std::shared_ptr<Reader> Reader::open(std::shared_ptr<Entry> const& entry, std::shared_ptr<MemStorage> const& st,
                                     int file_index_lt, bool ranged, Config const& cfg, std::int64_t first_offset,
                                     StreamUrgency urgency) {
  if (!entry || !st || st->is_removed()) return nullptr;
  // ti is set once, under Registry::mu, before wait_metadata (which the
  // caller passed) saw it; h is set at the add, before that. Neither moves
  // afterwards, so reading them here needs no Registry::mu.
  auto const ti = entry->ti;
  if (!ti) return nullptr;
  auto const& fs = ti->files();
  if (file_index_lt < 0 || file_index_lt >= fs.num_files()) return nullptr;
  lt::file_index_t const fi(file_index_lt);

  auto r = std::make_shared<Reader>();
  r->entry = entry;
  r->st = st;
  r->cfg = &cfg;
  r->id = ++g_next_reader;
  r->urgency = urgency;
  r->h = entry->h;
  r->file_offset = fs.file_offset(fi);
  r->file_length = fs.file_size(fi);
  r->file_path = fs.file_path(fi);
  int const plen = st->piece_len;
  r->first_piece = int(r->file_offset / plen);
  r->last_piece = int((r->file_offset + std::max<std::int64_t>(r->file_length, 1) - 1) / plen);
  r->last_piece = std::min(r->last_piece, st->num_pieces - 1);

  entry->readers++;
  entry->last_use = unix_now();
  st->reader_acquire();
  // Registered at its starting piece now, not at its first read: a reader
  // closing in between (ffmpeg's seek opens the new range before it drops
  // the old one) would otherwise drop this one's piece, and patch 7 cancels
  // a dropped piece's requests.
  if (first_offset >= 0 && first_offset < r->file_length)
    st->reader_at(r->id, int((r->file_offset + first_offset) / plen), urgency);

  // The head stays: a race reads it and closes, the packager reads it again.
  if (cfg.head_keep > 0 && r->file_length > 0) {
    std::int64_t const head = std::min(cfg.head_keep, r->file_length);
    st->keep(r->first_piece, int((r->file_offset + head - 1) / plen));
  }

  // The tail, once per file per torrent life (or upgraded when a higher-urgency
  // ranged reader opens), on a ranged open of a file of at least 8 tails:
  // ffmpeg reads a container's index at the end.
  if (ranged && cfg.tail > 0 && r->file_length >= 8 * cfg.tail) {
    bool start_tail = false;
    {
      std::lock_guard<std::mutex> l(st->mu);
      if (!st->removed) {
        auto [it, inserted] = st->tails_started.emplace(file_index_lt, urgency);
        if (inserted || static_cast<int>(urgency) < static_cast<int>(it->second)) {
          it->second = urgency;
          start_tail = true;
        }
      }
    }
    if (start_tail) {
      int const tp = int((r->file_offset + r->file_length - cfg.tail) / plen);
      st->keep(tp, r->last_piece);
      // Fetched by the first raise, after the head's deadlines (raise_window).
      r->tail_from = tp;
      r->tail_file = file_index_lt;
    }
  }
  return r;
}

std::int64_t Reader::length() const { return file_length; }
std::string Reader::path() const { return file_path; }

// Re-raised on every piece change (a window raised once goes stale behind a
// fast reader) and while a piece is waited on. The window grows with what
// was read, from ENGINE_DEADLINE_MB to ENGINE_READAHEAD_MB: a wide window at
// the start spreads the swarm over pieces nobody waits for yet, a narrow one
// caps a streaming reader (prototype measurements, research spec §3.3).
void Reader::raise_window(int from, std::int64_t read) {
  int const plen = st->piece_len;
  std::int64_t const st_window = st->window.load(std::memory_order_relaxed);
  std::int64_t const max_window = st_window > 0 ? st_window : cfg->readahead;
  std::int64_t const eff_dl_span = std::min<std::int64_t>(cfg->deadline_span, max_window);
  int const dl = std::max(1, int(eff_dl_span / plen));
  std::int64_t const window = std::min<std::int64_t>(max_window, std::max<std::int64_t>(eff_dl_span, read));
  int const ahead = std::max(dl, int(window / plen));
  int const to = std::min(last_piece, from + ahead);
  std::vector<int> behind =
      (raised_from >= 0 && from > raised_from) ? st->unwanted(raised_from, from - 1) : std::vector<int>{};
  if (raised_from >= 0 && raised_to > to) {
    int const cancel_from = std::max(raised_from, to + 1);
    auto const shrunk = st->unwanted(cancel_from, raised_to);
    behind.insert(behind.end(), shrunk.begin(), shrunk.end());
  }
  raised_from = from;
  raised_to = to;
  // The tail open() put off goes out here, on the first raise: after the
  // head's deadlines and before the readahead's priorities, due after the
  // reader's next two pieces — the Go engine's order (the reader's piece,
  // then the tail, then the readahead), which patch 6 keeps on every refill
  // of a peer's queue. Set at open, its requests went out before the
  // head's (the head's first request waited 0.3-0.8 s); after the readahead
  // calls, the network thread had already filled the queues with readahead;
  // without patch 6, set with the head it took seeds from the first piece
  // (first byte +1 s) and set after the first piece it came 1.3 s late (host
  // runs 2026-10-24, spec §2.4). A first read inside the tail has it in its
  // own window: a 300 ms deadline would push the reader's piece back.
  int const tail = tail_from >= 0 && from < tail_from ? tail_from : -1;
  int const tf = tail >= 0 ? tail_file : -1;
  tail_from = -1;
  int const dl_to = std::min(to, from + dl - 1);
  auto const mask = st->reader_raise(id, from, dl_to, urgency, tf);
  auto const tier = deadlines_for(urgency);
  with_handle("raise", st->is_stopping(), [&] {
    for (int p : behind) {
      h.reset_piece_deadline(lt::piece_index_t(p));
      h.piece_priority(lt::piece_index_t(p), lt::dont_download);
    }
    for (int p = from; p <= dl_to; ++p)
      if (!in_ranges(p, mask.higher)) h.set_piece_deadline(lt::piece_index_t(p), tier.base_ms + (p - from) * tier.step_ms);
    if (tail >= 0 && !mask.skip_tail)
      for (int p = tail; p <= last_piece; ++p)
        if (!in_ranges(p, mask.higher)) h.set_piece_deadline(lt::piece_index_t(p), tier.tail_ms);
    for (int p = from + dl; p <= to; ++p)
      if (!in_ranges(p, mask.higher)) h.piece_priority(lt::piece_index_t(p), lt::top_priority);
  });
}

// A reader that leaves takes its window with it, as the Go engine's does:
// pieces it raised that are not in yet, not kept and in no other reader's
// window go back to priority 0.
void Reader::lower_window() {
  if (raised_from < 0 || raised_to < raised_from) return;
  auto const drop = st->unwanted(raised_from, raised_to);
  with_handle("lower", st->is_stopping(), [&] {
    for (int p : drop) {
      h.reset_piece_deadline(lt::piece_index_t(p));
      h.piece_priority(lt::piece_index_t(p), lt::dont_download);
    }
  });
}

bool Reader::read(std::int64_t offset, std::size_t len, std::function<bool(char const*, std::size_t)> const& sink,
                  std::function<bool()> const& cancelled) {
  if (offset < 0 || offset >= file_length || len == 0) return false;
  std::int64_t const abs = file_offset + offset;
  int const plen = st->piece_len;
  int const p = int(abs / plen);
  if (p != piece) {
    st->reader_at(id, p, urgency);
    if (start < 0) {
      start = abs;
      log_trace("reader start piece " + std::to_string(p));
    }
    piece = p;
    raise_window(p, abs - start);
  }

  using clock = std::chrono::steady_clock;
  auto const give_up = clock::now() + std::chrono::seconds(120);
  std::shared_ptr<Piece> pc;
  for (;;) {
    // Waits in slices of a second: between them the window is raised again.
    // A piece evicted under the reader and un-had after its raise sits at
    // priority 0 (the patch filters it); the raise wants it back.
    auto const slice = std::min(give_up, clock::now() + std::chrono::seconds(1));
    pc = st->wait_verified(p, std::chrono::milliseconds(250), cancelled, slice);
    if (pc) {
      if (abs == start) log_trace("reader first bytes piece " + std::to_string(p));
      break;
    }
    if (st->is_removed() || st->is_stopping() || (cancelled && cancelled()) || clock::now() >= give_up) return false;
    raise_window(p, abs - start);
  }

  std::int64_t const in_piece = abs - std::int64_t(p) * plen;
  std::int64_t const n = std::min<std::int64_t>(
      {std::int64_t(len), std::int64_t(pc->size) - in_piece, file_offset + file_length - abs, std::int64_t(1) << 20});
  if (n <= 0) return false;
  return sink(pc->data.get() + in_piece, std::size_t(n));
}

Reader::~Reader() {
  if (!st) return;
  // A reader that left before its first read hands the tail on: the next
  // ranged open of the file fetches it.
  if (tail_from >= 0) {
    std::lock_guard<std::mutex> l(st->mu);
    auto const it = st->tails_started.find(tail_file);
    if (it != st->tails_started.end() && it->second == urgency) st->tails_started.erase(it);
  }
  st->reader_release(id);
  lower_window();
  if (entry) {
    entry->readers--;
    entry->last_use = unix_now();
  }
}
