#include "config.hpp"

#include <algorithm>
#include <string>

void Config::apply_mem_scaling(bool has_head_keep, bool has_tail, bool has_readahead, bool has_mem_per_torrent,
                               bool has_recv_buf, bool has_send_buf) {
  if (mem_total > 0 && mem_total < 1024 * MiB) {
    if (mem_total < 512 * MiB) {
      if (!has_head_keep) head_keep = 8 * MiB;
      if (!has_tail) tail = 4 * MiB;
      if (!has_readahead) readahead = 32 * MiB;
    } else {
      std::int64_t const mb = std::max<std::int64_t>(1, mem_total / MiB);
      if (!has_head_keep) head_keep = std::max<std::int64_t>(8 * MiB, (32 * mb / 1024) * MiB);
      if (!has_tail) tail = std::max<std::int64_t>(4 * MiB, (8 * mb / 1024) * MiB);
      if (!has_readahead) readahead = std::max<std::int64_t>(32 * MiB, (64 * mb / 1024) * MiB);
    }
    if (!has_mem_per_torrent) {
      mem_per_torrent = std::min(mem_per_torrent, std::max<std::int64_t>(mem_total / 2, MiB));
      if (mem_per_torrent > mem_total) mem_per_torrent = mem_total;
    }
    // For sub-256 MiB budgets, shrink non-overridden windows so the invariant still holds.
    if (head_keep + tail + 2 * readahead > mem_total) {
      if (!has_head_keep && head_keep > mem_total / 8) head_keep = std::max<std::int64_t>(0, mem_total / 8);
      if (!has_tail && tail > mem_total / 16) tail = std::max<std::int64_t>(0, mem_total / 16);
      if (!has_readahead && head_keep + tail + 2 * readahead > mem_total) {
        std::int64_t const avail = std::max<std::int64_t>(0, mem_total - head_keep - tail);
        readahead = avail / 2;
      }
    }
  }
  if (!has_recv_buf)
    recv_socket_buffer_bytes = mem_total < (256 * MiB) ? 512 * 1024 : 4 * 1024 * 1024;
  if (!has_send_buf)
    send_socket_buffer_bytes = mem_total < (256 * MiB) ? 256 * 1024 : 1 * 1024 * 1024;
  if (deadline_span > readahead) deadline_span = readahead;
}

Result<Config> Config::from_env(std::vector<std::string>* notes) {
  Config c;
  std::vector<std::string> bad;
  auto num = [&](char const* name, std::int64_t def) {
    bool b = false;
    std::int64_t const v = env_int(name, def, &b);
    if (b || v < 0) bad.push_back(name);
    return b || v < 0 ? def : v;
  };
  auto note = [&](std::string line) {
    if (notes) notes->push_back(std::move(line));
  };

  std::string const listen = env_str("ENGINE_LISTEN", ":8091");
  auto const colon = listen.rfind(':');
  if (colon == std::string::npos) return Result<Config>::fail(1, "ENGINE_LISTEN " + listen + ": want host:port");
  c.listen_host = colon == 0 ? "0.0.0.0" : listen.substr(0, colon);
  if (c.listen_host.size() > 2 && c.listen_host.front() == '[' && c.listen_host.back() == ']')
    c.listen_host = c.listen_host.substr(1, c.listen_host.size() - 2);
  {
    std::string const port = listen.substr(colon + 1);
    char* end = nullptr;
    long const p = std::strtol(port.c_str(), &end, 10);
    if (port.empty() || *end != '\0' || p <= 0 || p > 65535)
      return Result<Config>::fail(1, "ENGINE_LISTEN " + listen + ": bad port");
    c.listen_port = int(p);
  }

  c.data = env_str("ENGINE_DATA", c.data);
  c.peer_port = int(num("ENGINE_PEER_PORT", c.peer_port));
  c.readahead = num("ENGINE_READAHEAD_MB", 64) * MiB;
  c.tail = num("ENGINE_TAIL_MB", 8) * MiB;
  c.head_keep = num("ENGINE_HEAD_KEEP_MB", 32) * MiB;
  c.mem_per_torrent = num("ENGINE_MEM_MB", 256) * MiB;
  c.mem_total = num("ENGINE_MEM_TOTAL_MB", 8192) * MiB;
  c.idle_min = int(num("ENGINE_IDLE_MIN", c.idle_min));
  c.upload_kbit = int(num("ENGINE_UPLOAD_KBIT", c.upload_kbit));
  c.conns_per_torrent = int(num("ENGINE_CONNS_PER_TORRENT", c.conns_per_torrent));
  c.dials_per_sec = int(num("ENGINE_DIALS_PER_SEC", c.dials_per_sec));
  c.trackers_file = env_str("ENGINE_TRACKERS_FILE", c.trackers_file);
  c.deadline_span = num("ENGINE_DEADLINE_MB", 16) * MiB;
  c.hash_threads = int(num("ENGINE_HASH_THREADS", c.hash_threads));
  c.http_threads = int(num("ENGINE_HTTP_THREADS", c.http_threads));
  c.connections = int(num("ENGINE_CONNECTIONS", c.connections));
  c.utp = num("ENGINE_UTP", 0) != 0;
  c.utp_fallback = num("ENGINE_UTP_FALLBACK", 1) != 0;
  c.dht = num("ENGINE_DHT", 1) != 0;
  c.soft_keep_head = num("ENGINE_SOFT_KEEP_HEAD", 1) != 0;

  if (num("ENGINE_RESPONSIVE", 0) != 0)
    note("ENGINE_RESPONSIVE=1 is not supported by engine; streams get verified pieces only (as 0)");
  c.responsive = false;

  std::string const storage = env_str("ENGINE_STORAGE", "memory");
  if (storage != "memory")
    return Result<Config>::fail(1, "ENGINE_STORAGE=" + storage + ": engine keeps payload in memory only (set memory or unset it)");

  for (char const* ignored : {"ENGINE_SCRATCH", "ENGINE_HALF_OPEN_TOTAL", "ENGINE_MAX_UNVERIFIED_MB"})
    if (env_get(ignored)) note(std::string(ignored) + " is read and ignored: libtorrent has no equivalent");

  if (c.hash_threads < 1) c.hash_threads = 1;
  if (c.http_threads < 1) c.http_threads = 1;
  c.apply_mem_scaling(env_get("ENGINE_HEAD_KEEP_MB").has_value(), env_get("ENGINE_TAIL_MB").has_value(),
                      env_get("ENGINE_READAHEAD_MB").has_value(), env_get("ENGINE_MEM_MB").has_value());

  if (!bad.empty()) {
    std::string msg = "not a non-negative number:";
    for (auto const& b : bad) msg += " " + b;
    return Result<Config>::fail(1, msg);
  }
  return Result<Config>::success(std::move(c));
}
