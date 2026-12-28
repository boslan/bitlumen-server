// Config from ENGINE_* (plan §3.6). Names, defaults and meaning are the Go
// engine's (the former Go engine, tag pre-single-engine-lt); lt-only knobs are
// ENGINE_* too. A Go knob with no libtorrent equivalent is read and ignored
// with one log line at start.
#pragma once

#include "util.hpp"

#include <algorithm>
#include <cstdint>
#include <limits>
#include <string>
#include <vector>

struct Config {
  static constexpr std::int64_t MiB = std::int64_t(1) << 20;

  // ENGINE_LISTEN ":8091" (Go's host:port; an empty host is every interface)
  std::string listen_host = "0.0.0.0";
  int listen_port = 8091;
  std::string data = "/data";                          // ENGINE_DATA
  std::string peer_listen = "0.0.0.0";                 // libtorrent listen interface IP
  int peer_port = 6882;                                // ENGINE_PEER_PORT
  std::int64_t readahead = 64 * MiB;                   // ENGINE_READAHEAD_MB
  std::int64_t tail = 8 * MiB;                         // ENGINE_TAIL_MB
  std::int64_t head_keep = 32 * MiB;                   // ENGINE_HEAD_KEEP_MB
  std::int64_t mem_per_torrent = 256 * MiB;            // ENGINE_MEM_MB
  std::int64_t mem_total = 8192 * MiB;                 // ENGINE_MEM_TOTAL_MB
  int idle_min = 30;                                   // ENGINE_IDLE_MIN
  int upload_kbit = 5000;                              // ENGINE_UPLOAD_KBIT (payload, kbit/s)
  int download_kbit = 0;                               // 0 = unlimited in libtorrent download_rate_limit
  int conns_per_torrent = 100;                         // ENGINE_CONNS_PER_TORRENT
  int dials_per_sec = 50;                              // ENGINE_DIALS_PER_SEC
  std::string trackers_file = "/data/trackers.txt";    // ENGINE_TRACKERS_FILE
  bool responsive = false;                             // ENGINE_RESPONSIVE (1 → warning, treated as 0; plan §8)
  // lt-only
  std::int64_t deadline_span = 16 * MiB;               // ENGINE_DEADLINE_MB
  int tick_ms = 0;                                     // 0 = ENGINE_TICK_MS / default 500 ms
  int hash_threads = 2;                                // ENGINE_HASH_THREADS
  int http_threads = 128;                              // ENGINE_HTTP_THREADS
  int connections = 4000;                              // ENGINE_CONNECTIONS
  bool utp = false;                                    // ENGINE_UTP
  bool utp_fallback = true;                            // ENGINE_UTP_FALLBACK
  bool dht = true;                                     // ENGINE_DHT
  // Opt-in runtime capabilities used by FFI hosts; standalone bitlumen leaves them off.
  bool enable_upnp = false;
  bool enable_natpmp = false;
  bool soft_keep_head = false;
  bool persist_records = true;
  bool disable_idle_drop = false;
  int recv_socket_buffer_bytes = 0;
  int send_socket_buffer_bytes = 0;

  // Hard write-backpressure ceiling above mem_total so Evictor::tick can free
  // verified pieces before peers stall. Scales smoothly for small (32-256 MiB)
  // budgets while keeping mem_total / 8 headroom at multi-GiB server sizes.
  static std::int64_t hard_cap_for(std::int64_t mem_total) {
    if (mem_total <= 0) return mem_total;
    std::int64_t const burst = std::clamp<std::int64_t>(mem_total / 4, 8 * MiB, 64 * MiB);
    return mem_total + std::max<std::int64_t>(mem_total / 8, burst);
  }

  // 0 is «no upload» in the Go engine but «unlimited» in libtorrent's
  // upload_rate_limit: 1 byte/s is as close to none as the library allows.
  static int upload_bytes_per_sec_for(int kbit) {
    if (kbit <= 0) return 1;
    auto const bps = std::int64_t(kbit) * 1000 / 8;
    return int(std::min<std::int64_t>(bps, std::numeric_limits<int>::max()));
  }
  int upload_bytes_per_sec() const { return upload_bytes_per_sec_for(upload_kbit); }
  int download_bytes_per_sec() const {
    if (download_kbit <= 0) return 0;
    auto const bps = std::int64_t(download_kbit) * 1000 / 8;
    return int(std::min<std::int64_t>(bps, std::numeric_limits<int>::max()));
  }
  std::string records_dir() const { return data + "/torrents"; }
  std::string dht_file() const { return data + "/dht-state"; }

  // Scales head_keep, tail, readahead, and mem_per_torrent proportionally when
  // mem_total is small (< 1024 MiB) unless explicitly overridden, so
  // mem_total >= head_keep + tail + 2 * readahead holds down to 256 MiB.
  void apply_mem_scaling(bool has_head_keep = false, bool has_tail = false, bool has_readahead = false,
                         bool has_mem_per_torrent = false, bool has_recv_buf = false, bool has_send_buf = false);

  // Reads the environment. A fatal problem (ENGINE_STORAGE=disk, an
  // unparsable number, a bad ENGINE_LISTEN) is the error; `notes` gets the
  // one-line warnings to log at start (ignored Go knobs, ENGINE_RESPONSIVE=1).
  static Result<Config> from_env(std::vector<std::string>* notes = nullptr);
};
