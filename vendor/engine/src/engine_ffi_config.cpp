#include "engine_ffi_internal.hpp"

#include "memstore.hpp"
#include "registry.hpp"
#include "util.hpp"

#include <libtorrent/address.hpp>
#include <libtorrent/peer_info.hpp>
#include <libtorrent/settings_pack.hpp>
#include <libtorrent/socket.hpp>
#include <libtorrent/torrent_handle.hpp>
#include <libtorrent/torrent_info.hpp>

#include <algorithm>
#include <cstdint>
#include <exception>
#include <limits>
#include <mutex>
#include <optional>
#include <string>
#include <vector>

namespace {

std::mutex g_active_mu;
std::vector<EngineRuntime*> g_active_rts;

int clamp_rate_bps(std::int64_t kbit) {
  auto const bps = kbit * 1000 / 8;
  return int(std::min<std::int64_t>(bps, std::numeric_limits<int>::max()));
}

bool read_i64(nlohmann::json const& j, char const* key, std::int64_t min_v, std::int64_t max_v, std::int64_t& out) {
  if (!j.contains(key)) return true;
  if (!j[key].is_number_integer()) return false;
  auto const v = j[key].get<std::int64_t>();
  if (v < min_v || v > max_v) return false;
  out = v;
  return true;
}

}  // namespace

namespace ffi_detail {

void register_active_runtime(EngineRuntime* rt) {
  if (!rt) return;
  std::lock_guard<std::mutex> lock(g_active_mu);
  if (std::find(g_active_rts.begin(), g_active_rts.end(), rt) == g_active_rts.end()) {
    g_active_rts.push_back(rt);
  }
}

void unregister_active_runtime(EngineRuntime* rt) {
  if (!rt) return;
  std::lock_guard<std::mutex> lock(g_active_mu);
  std::erase(g_active_rts, rt);
}

bool apply_json_config(nlohmann::json const& j, Config& cfg, std::string& err) {
  if (!j.is_object()) {
    err = "config_json must be a JSON object";
    return false;
  }
  auto read_str = [&](char const* key, std::string& dst) -> bool {
    if (!j.contains(key)) return true;
    if (!j[key].is_string()) {
      err = std::string("config field ") + key + " must be a string";
      return false;
    }
    dst = j[key].get<std::string>();
    return true;
  };
  auto read_bool = [&](char const* key, bool& dst) -> bool {
    if (!j.contains(key)) return true;
    if (!j[key].is_boolean()) {
      err = std::string("config field ") + key + " must be a boolean";
      return false;
    }
    dst = j[key].get<bool>();
    return true;
  };
  auto read_int = [&](char const* key, int& dst, int min_v, int max_v) -> bool {
    std::int64_t v = dst;
    if (!read_i64(j, key, min_v, max_v, v)) {
      err = std::string("config field ") + key + " invalid or out of range";
      return false;
    }
    dst = static_cast<int>(v);
    return true;
  };
  auto read_mb = [&](char const* key, std::int64_t& dst, std::int64_t min_mb, std::int64_t max_mb) -> bool {
    std::int64_t v = 0;
    if (!j.contains(key)) return true;
    if (!read_i64(j, key, min_mb, max_mb, v)) {
      err = std::string("config field ") + key + " invalid or out of range";
      return false;
    }
    dst = v << 20;
    return true;
  };

  if (!read_str("data", cfg.data) || !read_str("trackers_file", cfg.trackers_file) ||
      !read_str("peer_listen", cfg.peer_listen)) {
    return false;
  }
  if (!read_int("peer_port", cfg.peer_port, 1, 65535) || !read_int("connections", cfg.connections, 1, 100000) ||
      !read_int("conns_per_torrent", cfg.conns_per_torrent, 1, 10000) ||
      !read_int("dials_per_sec", cfg.dials_per_sec, 1, 10000) ||
      !read_int("hash_threads", cfg.hash_threads, 1, 64) || !read_int("idle_min", cfg.idle_min, 0, 1000000) ||
      !read_int("upload_kbit", cfg.upload_kbit, 0, 100000000) ||
      !read_int("download_kbit", cfg.download_kbit, 0, 100000000) || !read_int("tick_ms", cfg.tick_ms, 10, 5000)) {
    return false;
  }
  if (!read_mb("mem_total_mb", cfg.mem_total, 1, 1048576) ||
      !read_mb("mem_per_torrent_mb", cfg.mem_per_torrent, 1, 1048576) ||
      !read_mb("readahead_mb", cfg.readahead, 1, 1048576) || !read_mb("deadline_mb", cfg.deadline_span, 1, 1024) ||
      !read_mb("head_keep_mb", cfg.head_keep, 0, 1048576) || !read_mb("tail_mb", cfg.tail, 0, 1048576)) {
    return false;
  }
  if (!read_bool("dht", cfg.dht) || !read_bool("utp", cfg.utp) || !read_bool("utp_fallback", cfg.utp_fallback) ||
      !read_bool("enable_upnp", cfg.enable_upnp) || !read_bool("enable_natpmp", cfg.enable_natpmp) ||
      !read_bool("soft_keep_head", cfg.soft_keep_head) || !read_bool("persist_records", cfg.persist_records) ||
      !read_bool("disable_idle_drop", cfg.disable_idle_drop)) {
    return false;
  }
  int recv_buf_kb = 0;
  int send_buf_kb = 0;
  if (!read_int("recv_buf_kb", recv_buf_kb, 16, 65536) || !read_int("send_buf_kb", send_buf_kb, 16, 65536)) {
    return false;
  }
  bool const has_recv_buf = j.contains("recv_buf_kb");
  bool const has_send_buf = j.contains("send_buf_kb");
  if (has_recv_buf) cfg.recv_socket_buffer_bytes = recv_buf_kb * 1024;
  if (has_send_buf) cfg.send_socket_buffer_bytes = send_buf_kb * 1024;

  bool const has_head = j.contains("head_keep_mb") || env_get("ENGINE_HEAD_KEEP_MB").has_value();
  bool const has_tail = j.contains("tail_mb") || env_get("ENGINE_TAIL_MB").has_value();
  bool const has_readahead = j.contains("readahead_mb") || env_get("ENGINE_READAHEAD_MB").has_value();
  bool const has_per_torrent = j.contains("mem_per_torrent_mb") || env_get("ENGINE_MEM_MB").has_value();
  cfg.apply_mem_scaling(has_head, has_tail, has_readahead, has_per_torrent, has_recv_buf, has_send_buf);
  return true;
}

}  // namespace ffi_detail

extern "C" {

int32_t bl_engine_set_torrent_max_connections(bl_engine_t* engine, const char* hash, int32_t max_conns, char** out_err) {
  return ffi_detail::guard_ffi(out_err, [&]() -> int32_t {
    if (!engine || !engine->rt || !hash) return ffi_detail::fail(BL_ERR_INVALID, out_err, "invalid arguments");
    auto e = engine->rt->registry->find(lower(hash));
    if (!e) return ffi_detail::fail(BL_ERR_NOT_FOUND, out_err, "torrent not held");
    lt::torrent_handle h;
    {
      std::lock_guard<std::mutex> l(engine->rt->registry->mu);
      h = e->h;
    }
    if (h.is_valid()) {
      int const clamped = std::clamp(int(max_conns), 1, 10000);
      try {
        h.set_max_connections(clamped);
      } catch (std::exception const&) {
      }
    }
    return BL_OK;
  });
}

int32_t bl_engine_update_limits(bl_engine_t* engine, const char* config_json, char** out_err) {
  return ffi_detail::guard_ffi(out_err, [&]() -> int32_t {
    if (!engine || !engine->rt || !config_json) return ffi_detail::fail(BL_ERR_INVALID, out_err, "invalid arguments");
    auto const j = nlohmann::json::parse(config_json, nullptr, false);
    if (!j.is_object()) return ffi_detail::fail(BL_ERR_INVALID, out_err, "config_json must be a JSON object");

    auto& rt = *engine->rt;
    std::int64_t mem_total = rt.evictor->mem_total.load(std::memory_order_relaxed);
    std::int64_t mem_per_torrent = rt.evictor->mem_per_torrent.load(std::memory_order_relaxed);
    std::int64_t readahead = rt.evictor->readahead.load(std::memory_order_relaxed);
    bool mem_changed = false;

    std::int64_t v = 0;
    if (j.contains("mem_total_mb")) {
      if (!read_i64(j, "mem_total_mb", 32, 1048576, v)) return ffi_detail::fail(BL_ERR_INVALID, out_err, "invalid mem_total_mb");
      mem_total = v << 20;
      mem_changed = true;
    }
    if (j.contains("mem_per_torrent_mb")) {
      if (!read_i64(j, "mem_per_torrent_mb", 16, 1048576, v))
        return ffi_detail::fail(BL_ERR_INVALID, out_err, "invalid mem_per_torrent_mb");
      mem_per_torrent = v << 20;
      mem_changed = true;
    }
    if (j.contains("readahead_mb")) {
      if (!read_i64(j, "readahead_mb", 4, 1048576, v)) return ffi_detail::fail(BL_ERR_INVALID, out_err, "invalid readahead_mb");
      readahead = v << 20;
      mem_changed = true;
    }

    lt::settings_pack pack;
    bool ses_changed = false;
    std::optional<int> new_upload_kbit;
    if (j.contains("connections")) {
      if (!read_i64(j, "connections", 1, 100000, v)) return ffi_detail::fail(BL_ERR_INVALID, out_err, "invalid connections");
      pack.set_int(lt::settings_pack::connections_limit, static_cast<int>(v));
      ses_changed = true;
    }
    if (j.contains("upload_kbit")) {
      if (!read_i64(j, "upload_kbit", 0, 100000000, v)) return ffi_detail::fail(BL_ERR_INVALID, out_err, "invalid upload_kbit");
      new_upload_kbit = static_cast<int>(v);
    }
    if (j.contains("download_kbit")) {
      if (!read_i64(j, "download_kbit", 0, 100000000, v))
        return ffi_detail::fail(BL_ERR_INVALID, out_err, "invalid download_kbit");
      pack.set_int(lt::settings_pack::download_rate_limit, v <= 0 ? 0 : clamp_rate_bps(v));
      ses_changed = true;
    }
    if (j.contains("idle_min")) {
      if (!read_i64(j, "idle_min", 1, 1000000, v)) return ffi_detail::fail(BL_ERR_INVALID, out_err, "invalid idle_min");
      rt.registry->idle_min.store(static_cast<int>(v), std::memory_order_relaxed);
    }

    int new_conns_per = -1;
    if (j.contains("conns_per_torrent")) {
      if (!read_i64(j, "conns_per_torrent", 1, 10000, v))
        return ffi_detail::fail(BL_ERR_INVALID, out_err, "invalid conns_per_torrent");
      new_conns_per = static_cast<int>(v);
    }

    if (mem_changed) {
      mem_total = std::max<std::int64_t>(32 * Config::MiB, mem_total);
      mem_per_torrent = std::clamp<std::int64_t>(mem_per_torrent, 16 * Config::MiB, mem_total);
      std::int64_t const max_ra = std::max<std::int64_t>(4 * Config::MiB, mem_per_torrent / 2);
      readahead = std::clamp<std::int64_t>(readahead, 4 * Config::MiB, max_ra);
      rt.evictor->mem_total.store(mem_total, std::memory_order_relaxed);
      rt.evictor->mem_per_torrent.store(mem_per_torrent, std::memory_order_relaxed);
      rt.evictor->readahead.store(readahead, std::memory_order_relaxed);
      std::int64_t const hard_cap = Config::hard_cap_for(mem_total);
      MemDiskIO::set_limits(mem_per_torrent, readahead, hard_cap);
    }
    if (ses_changed) rt.ses->apply_settings(pack);
    if (new_upload_kbit.has_value()) rt.registry->set_upload_kbit(*new_upload_kbit);
    if (new_conns_per > 0) {
      rt.registry->conns_per_torrent.store(new_conns_per, std::memory_order_relaxed);
      for (auto const& [h_hex, h] : rt.registry->handles()) {
        if (!h.is_valid()) continue;
        try {
          h.set_max_connections(new_conns_per);
        } catch (std::exception const&) {
        }
      }
    }
    return BL_OK;
  });
}

int bl_engine_trim_memory(int aggressive) {
  try {
    std::lock_guard<std::mutex> lock(g_active_mu);
    if (g_active_rts.empty()) return -1;
    TrimMode const mode = aggressive != 0 ? TrimMode::DropIdleAndEvict : TrimMode::EvictPieces;
    for (auto* rt : g_active_rts) {
      if (rt) rt->trim_memory(mode);
    }
    return 0;
  } catch (...) {
    return -1;
  }
}

int32_t bl_engine_trim_instance(bl_engine_t* engine, int32_t mode, char** out_err) {
  return ffi_detail::guard_ffi(out_err, [&]() -> int32_t {
    if (!engine || !engine->rt) return ffi_detail::fail(BL_ERR_INVALID, out_err, "invalid arguments");
    if (mode < 0 || mode > 3) return ffi_detail::fail(BL_ERR_INVALID, out_err, "invalid trim mode");
    engine->rt->trim_memory(static_cast<TrimMode>(mode));
    return BL_OK;
  });
}

int64_t bl_engine_payload_bytes(void) { return MemDiskIO::payload_bytes(); }

int32_t bl_engine_export_peers(bl_engine_t* engine, const char* hash, char** out_json, char** out_err) {
  if (out_json) *out_json = nullptr;
  return ffi_detail::guard_ffi(out_err, [&]() -> int32_t {
    if (!engine || !engine->rt || !hash || !out_json) return ffi_detail::fail(BL_ERR_INVALID, out_err, "invalid arguments");
    auto e = engine->rt->registry->find(lower(hash));
    if (!e) return ffi_detail::fail(BL_ERR_NOT_FOUND, out_err, "torrent not held");
    lt::torrent_handle h;
    bool priv = false;
    {
      std::lock_guard<std::mutex> l(engine->rt->registry->mu);
      h = e->h;
      priv = e->known_private || (e->ti && e->ti->priv());
    }
    if (priv || !h.is_valid()) {
      ffi_detail::set_cstr(out_json, "[]");
      return BL_OK;
    }
    std::vector<lt::peer_info> peers;
    try {
      h.get_peer_info(peers);
    } catch (std::exception const&) {
      ffi_detail::set_cstr(out_json, "[]");
      return BL_OK;
    }
    struct RankedPeer {
      bool seed;
      int failcount;
      std::int64_t rate;
      std::string ip;
      int port;
    };
    std::vector<RankedPeer> ranked;
    ranked.reserve(peers.size());
    for (auto const& pi : peers) {
      if ((pi.flags & lt::peer_info::connecting) || (pi.flags & lt::peer_info::handshake)) continue;
      if (pi.ip.port() == 0) continue;
      ranked.push_back({bool(pi.flags & lt::peer_info::seed), pi.failcount,
                        std::int64_t(pi.down_speed) + std::int64_t(pi.up_speed), pi.ip.address().to_string(),
                        int(pi.ip.port())});
    }
    std::sort(ranked.begin(), ranked.end(), [](RankedPeer const& a, RankedPeer const& b) {
      if (a.seed != b.seed) return a.seed;
      if (a.failcount != b.failcount) return a.failcount < b.failcount;
      return a.rate > b.rate;
    });
    nlohmann::json arr = nlohmann::json::array();
    std::vector<std::pair<std::string, int>> seen;
    for (auto const& p : ranked) {
      auto key = std::make_pair(p.ip, p.port);
      if (std::find(seen.begin(), seen.end(), key) != seen.end()) continue;
      seen.push_back(std::move(key));
      arr.push_back({{"ip", p.ip}, {"port", p.port}});
      if (arr.size() >= 30) break;
    }
    ffi_detail::set_cstr(out_json, arr.dump());
    return BL_OK;
  });
}

int32_t bl_engine_connect_peers(bl_engine_t* engine, const char* hash, const char* peers_json, char** out_err) {
  return ffi_detail::guard_ffi(out_err, [&]() -> int32_t {
    if (!engine || !engine->rt || !hash || !peers_json) return ffi_detail::fail(BL_ERR_INVALID, out_err, "invalid arguments");
    auto const j = nlohmann::json::parse(peers_json, nullptr, false);
    if (!j.is_array()) return ffi_detail::fail(BL_ERR_INVALID, out_err, "peers_json must be a JSON array");
    auto e = engine->rt->registry->find(lower(hash));
    if (!e) return ffi_detail::fail(BL_ERR_NOT_FOUND, out_err, "torrent not held");
    lt::torrent_handle h;
    bool priv = false;
    {
      std::lock_guard<std::mutex> l(engine->rt->registry->mu);
      h = e->h;
      priv = e->known_private || (e->ti && e->ti->priv());
    }
    if (priv || !h.is_valid()) return BL_OK;
    std::size_t count = 0;
    for (auto const& item : j) {
      if (count >= 30) break;
      if (!item.is_object()) continue;
      auto const ip_it = item.find("ip");
      auto const port_it = item.find("port");
      if (ip_it == item.end() || port_it == item.end() || !ip_it->is_string() || !port_it->is_number_integer()) continue;
      auto const port = port_it->get<std::int64_t>();
      if (port <= 0 || port > 65535) continue;
      lt::error_code ec;
      auto const addr = lt::make_address(ip_it->get<std::string>(), ec);
      if (ec) continue;
      try {
        h.connect_peer(lt::tcp::endpoint(addr, static_cast<unsigned short>(port)));
        ++count;
      } catch (std::exception const&) {
      }
    }
    return BL_OK;
  });
}

}  // extern "C"
