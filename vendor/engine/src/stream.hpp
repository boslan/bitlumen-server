// A file open for one stream (package A implements; package C calls it from
// GET /stream). Plan §3.4: open keeps the head (ENGINE_HEAD_KEEP_MB) and, on
// the first Range request of a file ≥ 8 × ENGINE_TAIL_MB, raises its tail
// once per torrent life with deadlines after the head's; read re-registers the
// reader's piece and raises the window (deadlines for ENGINE_DEADLINE_MB, top
// priority up to ENGINE_READAHEAD_MB, growing with what was read), waits for
// the piece to be verified (120 s give-up), copies out ≤ 1 MiB. The destructor
// unregisters and lowers the window.
//
// Lock rule: Reader takes MemStorage::mu only; handle calls (set_piece_deadline,
// piece_priority, reset_piece_deadline) are async and made outside it. It never
// takes Registry::mu: Entry::readers and Entry::last_use are atomics for it.
#pragma once

#include "config.hpp"
#include "memstore.hpp"
#include "registry.hpp"

#include <libtorrent/torrent_handle.hpp>
#include <libtorrent/units.hpp>

#include <cstddef>
#include <cstdint>
#include <functional>
#include <memory>
#include <string>
#include <string_view>

// Parses GET /stream `urgency` query parameter; omitted or unrecognized maps to Normal.
StreamUrgency parse_urgency(std::string_view s);

struct Reader {  // one file open for one stream; counts as a reader of its torrent until destroyed
  // file_index_lt: libtorrent's file index (not the 1-based status id). Null
  // when the torrent has no metadata or its storage is gone.
  static std::shared_ptr<Reader> open(std::shared_ptr<Entry> const&, std::shared_ptr<MemStorage> const&,
                                      int file_index_lt, bool ranged /* tail trigger */, Config const&,
                                      std::int64_t first_offset = -1 /* when known */,
                                      StreamUrgency urgency = StreamUrgency::Normal);
  std::int64_t length() const;
  std::string path() const;  // library path (multi-file: with the torrent name)
  // Copies up to `len` verified bytes at `offset` into `sink`; false = cancelled, removed or gave up (120 s).
  bool read(std::int64_t offset, std::size_t len, std::function<bool(char const*, std::size_t)> const& sink,
            std::function<bool()> const& cancelled);
  ~Reader();  // unregisters, lowers the window

  // State. Package A may reshape these (not part of the interface).
  Reader() = default;
  Reader(Reader const&) = delete;
  Reader& operator=(Reader const&) = delete;
  std::shared_ptr<Entry> entry;
  std::shared_ptr<MemStorage> st;
  Config const* cfg = nullptr;
  ReaderId id = 0;
  std::int64_t file_offset = 0, file_length = 0;
  std::string file_path;
  int first_piece = 0, last_piece = 0;
  int piece = -1;             // the piece the reader is at (-1 before the first read)
  std::int64_t start = -1;    // the first offset read (window growth)
  lt::torrent_handle h;       // copied from the entry at open
  int raised_from = -1;       // the first piece a raise started at (lower_window's start)
  int raised_to = -1;         // the last piece a raise reached (lower_window's end)
  int tail_from = -1;         // a tail the first raise fetches, after the head (-1: none or done)
  int tail_file = -1;         // its lt file index (tails_started), handed back if never fetched
  StreamUrgency urgency = StreamUrgency::Normal;

  // Deadlines for ENGINE_DEADLINE_MB from `from`, top priority for the rest
  // of a window growing with `read` up to ENGINE_READAHEAD_MB. Async handle
  // calls, no lock held; a handle that left is ignored.
  void raise_window(int from, std::int64_t read);
  void lower_window();
};
