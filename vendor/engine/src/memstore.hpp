// Payload in memory (package A). MemDiskIO is the session's disk_interface
// (after libtorrent's examples/custom_storage.cpp, mined from the prototype's
// main.cpp:76-358); MemStorage is one torrent's pieces.
//
// Thread rules (plan §3.2, §3.3):
// - MemDiskIO's disk_interface methods run on the libtorrent network thread:
//   they take MemDiskIO::mu / registry_mu / MemStorage::mu only to write, and
//   return. Never a torrent_handle/session call there, never a condition wait.
// - Hashing runs on the hash pool (ENGINE_HASH_THREADS) and posts the result
//   back to the network thread's io_context.
// - Readers (HTTP pool) wait on MemStorage::cv; eviction (tick) calls
//   victims/drop and then, outside every lock, h.unhave_piece(p).
// - No two engine locks at once; no synchronous handle call under any of them.
#pragma once

#include "util.hpp"

#include <libtorrent/alert.hpp>
#include <libtorrent/disk_interface.hpp>
#include <libtorrent/file_storage.hpp>
#include <libtorrent/io_context.hpp>
#include <libtorrent/info_hash.hpp>
#include <libtorrent/sha1_hash.hpp>

#include <boost/asio/thread_pool.hpp>

#include <atomic>
#include <chrono>
#include <condition_variable>
#include <cstdint>
#include <functional>
#include <map>
#include <memory>
#include <mutex>
#include <set>
#include <vector>

struct Piece {
  explicit Piece(int size);
  std::unique_ptr<char[]> data;
  int size;
  std::vector<bool> blocks;  // 16 KiB blocks written so far
  int have_blocks = 0;
  long touched = 0;          // LRU clock (global across torrents: MemStorage::next_touch)
  bool verified = false;     // libtorrent said the hash passed (piece_finished_alert)
  bool complete() const;
};

struct MemStorage {  // one torrent's payload
  MemStorage(lt::file_storage const& files, lt::sha1_hash const& info_hash,
             std::shared_ptr<std::atomic<bool> const> stopping = nullptr);
  ~MemStorage();

  mutable std::mutex mu;
  std::condition_variable cv;
  std::shared_ptr<std::atomic<bool> const> stopping;
  bool is_stopping() const { return ::is_stopping(stopping); }

  // network thread (disk_interface) and hash pool:
  // Eviction is the tick's (Evictor), never write()'s: an evicted piece must
  // be un-had (h.unhave_piece), a handle call the network thread cannot make,
  // so write() lets the torrent sit over its budget until the next tick (≤ 1 s
  // of download, as the Go engine's 1 s evict pass).
  // Returns true iff a new piece buffer was allocated (write backpressure only stalls on new bytes).
  bool write(int piece, int off, char const* buf, int len);
  std::shared_ptr<Piece> get(int piece);                     // touches LRU
  void clear(int piece);                                     // async_clear_piece (hash failed)
  void verify(int piece);                                    // piece_finished_alert → readers wake
  // readers (HTTP) and eviction (tick):
  void reader_at(ReaderId, int piece, StreamUrgency urgency = StreamUrgency::Normal);
  struct ReaderRaise {
    std::vector<std::pair<int, int>> higher;
    bool skip_tail = false;
  };
  // Updates this reader's deadline window [dl_from, dl_to] and returns any
  // active [dl_from, dl_to] intervals held by strictly higher-urgency readers,
  // plus whether a higher-urgency ranged reader already owns `tail_file`.
  ReaderRaise reader_raise(ReaderId, int dl_from, int dl_to, StreamUrgency urgency, int tail_file = -1);
  void reader_gone(ReaderId);
  void reader_acquire();
  void reader_release(ReaderId);
  void keep(int first, int last);                            // heads, tails
  // The piece once verified (touched), or null: removed, cancelled(),
  // engine_stopping() or give_up passed. Waits on cv in `step`s.
  std::shared_ptr<Piece> wait_verified(int piece, std::chrono::milliseconds step, std::function<bool()> const& cancelled,
                                       std::chrono::steady_clock::time_point give_up);
  std::vector<int> victims(std::int64_t need_bytes);         // verified, unkept, out of every window, LRU first (locked inside)
  // Frees them; returns bytes freed. A piece that became kept, entered a
  // reader's window or is not verified any more since victims() is skipped;
  // `dropped` (when given) gets the pieces actually freed — the ones to un-have.
  std::int64_t drop(std::vector<int> const& pieces, std::vector<int>* dropped = nullptr);
  // Tier-2 emergency eviction for verified kept pieces outside every active reader's window.
  std::int64_t drop_kept(std::vector<int> const& pieces, std::vector<int>* dropped = nullptr);
  std::int64_t bytes() const;
  int piece_size(int p) const;

  // Evictable pieces as (touched, piece, size, soft), for the cross-torrent pass.
  struct Candidate {
    long touched;
    int piece;
    int size;
    bool soft = false;
  };
  std::vector<Candidate> candidates() const;
  std::vector<Candidate> kept_candidates() const;
  void clear_soft_kept_if_idle();
  std::vector<int> all_evictable() const;
  bool is_removed() const;
  // Pieces in [from, to] a leaving reader may lower back to priority 0: not
  // held whole, not kept, outside every live reader's window.
  std::vector<int> unwanted(int from, int to) const;
  bool has_verified(int piece) const;                        // tests, /debug

  // A copy of the torrent's file layout (piece_size2/blocks_in_piece2 for v2
  // hashes): the storage outlives the torrent while a Reader holds it.
  lt::file_storage const files;
  lt::sha1_hash const info_hash;  // the key in MemDiskIO's registry (v1 when the torrent has one)
  int const piece_len;
  std::int64_t const total;
  int const num_pieces;

  // State under mu. Package A may reshape these (not part of the interface).
  std::vector<std::shared_ptr<Piece>> pieces;
  std::int64_t bytes_ = 0;
  struct ReaderState {
    int piece = -1;
    int dl_from = -1;
    int dl_to = -1;
    StreamUrgency urgency = StreamUrgency::Normal;
  };
  bool removed = false;                           // remove_torrent: readers give up
  int active_readers = 0;                         // live Reader count on this storage
  std::map<ReaderId, ReaderState> readers;        // each live reader's piece and deadline window
  std::set<int> kept;                             // heads and tails of streamed files (hard pinned while active_readers > 0)
  std::set<int> soft_kept;                        // demoted head/tail pieces when soft_keep_head is enabled (tier-1 eviction)
  std::map<int, StreamUrgency> tails_started;     // lt file indices whose tail was raised and at what urgency
  std::atomic<std::int64_t> budget{0};  // ENGINE_MEM_MB (the Evictor's; kept here for /debug)
  std::atomic<std::int64_t> window{0};  // a reader's window in bytes (ENGINE_READAHEAD_MB) for victims()

  // Pad-file bytes per piece as (offset, length): libtorrent never writes
  // whole pad blocks (the picker marks them finished), so a new buffer starts
  // with them zeroed and counted (BEP 47, BitComet padding files).
  std::map<int, std::vector<std::pair<int, int>>> pads;

  static long next_touch();             // the global LRU clock (Evictor compares across torrents)
  // The piece's buffer for the hash: a piece made only of pad blocks is
  // never written, so it is made here (zeroed). Touches LRU.
  std::shared_ptr<Piece> get_for_hash(int piece);

 private:
  std::shared_ptr<Piece> make_piece_locked(int p);

 public:
  void add_bytes_locked(std::int64_t n);  // bytes_ and the global payload counter (MemDiskIO::remove_torrent)
  bool evictable_locked(int p, bool allow_kept = false) const;
  bool in_window_locked(int p) const;
  std::int64_t drop_impl(std::vector<int> const& pieces, std::vector<int>* dropped, bool allow_kept);
};

struct MemDiskIO final : lt::disk_interface, lt::buffer_allocator_interface {
  MemDiskIO(lt::io_context& ioc, int hash_threads, std::shared_ptr<std::atomic<bool> const> stopping = nullptr);
  ~MemDiskIO() override;

  // The storage of a torrent in the session by its info-hash — the same hash
  // as Entry::hash: v1 whenever the torrent has one (hybrids included; note
  // get_best() is v2 there), else v2 truncated. Null when not (or no longer) there.
  static std::shared_ptr<MemStorage> find(lt::sha1_hash const&);
  // Wakes every live storage condition variable (used on runtime begin_stop).
  static void notify_all_waiters();
  // Sum of every live storage's bytes (/health payload_bytes).
  static std::int64_t payload_bytes();
  // Budgets every new and live MemStorage uses (runtime.cpp / update_limits set them).
  static void set_limits(std::int64_t per_torrent, std::int64_t window, std::int64_t hard_cap = 0);
  // Controls whether kept head/tail pieces demote to tier-1 soft_kept instead of unpinning on reader close.
  static void set_soft_keep_head(bool enabled);
  // True when at least one disk_observer is paused on write backpressure.
  static bool has_waiters();
  // Current hard write-backpressure cap in bytes (0 = disabled).
  static std::int64_t hard_cap_bytes();
  // Wakes queued write-backpressure observers if payload dropped below hard_cap.
  static void notify_if_below_cap();
  // Alert thread: piece_finished_alert → verify. The handle's storage by
  // torrent_handle::info_hashes() (a weak_ptr lock and a copy in 2.0.15, no
  // round trip into the network thread).
  static void on_alert(lt::alert* a);
  // The registry key of a torrent: v1 when it has one, else the truncated v2.
  static lt::sha1_hash key_of(lt::info_hash_t const& ih);

  // lt::disk_interface
  lt::storage_holder new_torrent(lt::storage_params const& p, std::shared_ptr<void> const& torrent) override;
  void remove_torrent(lt::storage_index_t) override;
  void async_read(lt::storage_index_t, lt::peer_request const& r,
                  std::function<void(lt::disk_buffer_holder, lt::storage_error const&)> handler,
                  lt::disk_job_flags_t flags = {}) override;
  bool async_write(lt::storage_index_t, lt::peer_request const& r, char const* buf, std::shared_ptr<lt::disk_observer> o,
                   std::function<void(lt::storage_error const&)> handler, lt::disk_job_flags_t flags = {}) override;
  void async_hash(lt::storage_index_t, lt::piece_index_t piece, lt::span<lt::sha256_hash> block_hashes,
                  lt::disk_job_flags_t flags,
                  std::function<void(lt::piece_index_t, lt::sha1_hash const&, lt::storage_error const&)> handler) override;
  void async_hash2(lt::storage_index_t, lt::piece_index_t piece, int offset, lt::disk_job_flags_t flags,
                   std::function<void(lt::piece_index_t, lt::sha256_hash const&, lt::storage_error const&)> handler) override;
  void async_move_storage(lt::storage_index_t, std::string p, lt::move_flags_t flags,
                          std::function<void(lt::status_t, std::string const&, lt::storage_error const&)> handler) override;
  void async_release_files(lt::storage_index_t, std::function<void()> handler = std::function<void()>()) override;
  void async_check_files(lt::storage_index_t, lt::add_torrent_params const* resume_data,
                         lt::aux::vector<std::string, lt::file_index_t> links,
                         std::function<void(lt::status_t, lt::storage_error const&)> handler) override;
  void async_stop_torrent(lt::storage_index_t, std::function<void()> handler = std::function<void()>()) override;
  void async_rename_file(lt::storage_index_t, lt::file_index_t index, std::string name,
                         std::function<void(std::string const&, lt::file_index_t, lt::storage_error const&)> handler) override;
  void async_delete_files(lt::storage_index_t, lt::remove_flags_t options,
                          std::function<void(lt::storage_error const&)> handler) override;
  void async_set_file_priority(lt::storage_index_t, lt::aux::vector<lt::download_priority_t, lt::file_index_t> prio,
                               std::function<void(lt::storage_error const&,
                                                  lt::aux::vector<lt::download_priority_t, lt::file_index_t>)> handler) override;
  void async_clear_piece(lt::storage_index_t, lt::piece_index_t index,
                         std::function<void(lt::piece_index_t)> handler) override;
  void update_stats_counters(lt::counters& c) const override;
  std::vector<lt::open_file_state> get_status(lt::storage_index_t) const override;
  void abort(bool wait) override;
  void submit_jobs() override;
  void settings_updated() override;

  // lt::buffer_allocator_interface
  void free_disk_buffer(char* b) override;

  // State. Package A may reshape these (not part of the interface).
  struct ObserverQueue;
  lt::io_context& ioc;
  boost::asio::thread_pool pool;
  std::shared_ptr<ObserverQueue> obs_queue;
  std::shared_ptr<std::atomic<bool> const> stopping;
  std::shared_ptr<MemStorage> at(lt::storage_index_t i);

  std::mutex mu;  // slots
  std::vector<std::shared_ptr<MemStorage>> slots;
  std::vector<int> free_slots;
  static std::mutex registry_mu;  // hash → storage
  static std::map<lt::sha1_hash, std::weak_ptr<MemStorage>> registry;
};
