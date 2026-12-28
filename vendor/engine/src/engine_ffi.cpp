#include "engine_ffi_internal.hpp"

#include "link.hpp"
#include "memstore.hpp"
#include "status.hpp"
#include "util.hpp"

#include <libtorrent/torrent_info.hpp>

#include <algorithm>
#include <chrono>
#include <cstdlib>
#include <cstring>
#include <exception>
#include <memory>
#include <string>
#include <utility>
#include <vector>

namespace {

constexpr std::int64_t kDefaultWaitMs = 90000;
constexpr std::size_t kMaxTorrentUploadBytes = 16u << 20;

using ffi_detail::fail;
using ffi_detail::ffi_cancelled;
using ffi_detail::guard_ffi;
using ffi_detail::set_cstr;

nlohmann::json ffi_status_json(Entry const& e, bool add_answer) {
  nlohmann::json j = status_json(e, add_answer);
  int const readers = e.readers.load(std::memory_order_relaxed);
  if (readers > 0) j["active_readers"] = readers;
  return j;
}

}  // namespace

extern "C" {

int32_t bl_engine_start(const char* config_json, bl_engine_t** out_engine, char** out_err) {
  if (out_engine) *out_engine = nullptr;
  return guard_ffi(out_err, [&]() -> int32_t {
    if (!out_engine) return fail(BL_ERR_INVALID, out_err, "out_engine is null");
    auto loaded = Config::from_env();
    if (!loaded.ok()) return fail(BL_ERR_INVALID, out_err, loaded.error);
    Config cfg = loaded.value;
    RuntimeOptions opts;
    // FFI hosts run the engine inside the same process (e.g. bitlumen); Watchdog
    // must log rather than _Exit(1) the host process.
    opts.on_wedged = [] { log_line("watchdog: the session is wedged"); };
    if (config_json && config_json[0] != '\0') {
      auto const j = nlohmann::json::parse(config_json, nullptr, false);
      if (j.is_discarded()) return fail(BL_ERR_INVALID, out_err, "invalid config_json");
      std::string err;
      if (!ffi_detail::apply_json_config(j, cfg, err)) return fail(BL_ERR_INVALID, out_err, err);
      if (j.contains("restore_records")) {
        if (!j["restore_records"].is_boolean()) return fail(BL_ERR_INVALID, out_err, "restore_records must be boolean");
        opts.restore_records = j["restore_records"].get<bool>();
      }
    }
    auto shared_cfg = std::make_shared<Config const>(std::move(cfg));
    auto started = EngineRuntime::start(shared_cfg, std::move(opts));
    if (!started.ok()) return fail(BL_ERR_INTERNAL, out_err, started.error);
    auto engine = std::make_unique<bl_engine>();
    engine->cfg = std::move(shared_cfg);
    engine->rt = std::move(started.value);
    ffi_detail::register_active_runtime(engine->rt.get());
    *out_engine = engine.release();
    return BL_OK;
  });
}

void bl_engine_begin_stop(bl_engine_t* engine) {
  if (!engine || !engine->rt) return;
  try {
    engine->rt->begin_stop();
  } catch (std::exception const& e) {
    log_line(std::string("bl_engine_begin_stop threw: ") + e.what());
  } catch (...) {
    log_line("bl_engine_begin_stop threw unknown exception");
  }
}

void bl_engine_stop(bl_engine_t* engine) {
  if (!engine) return;
  try {
    if (engine->rt) {
      engine->rt->begin_stop();
      ffi_detail::unregister_active_runtime(engine->rt.get());
      engine->rt->stop();
    }
    delete engine;
  } catch (std::exception const& e) {
    log_line(std::string("bl_engine_stop threw: ") + e.what());
  } catch (...) {
    log_line("bl_engine_stop threw unknown exception");
  }
}

int32_t bl_engine_add(bl_engine_t* engine, const char* link, const char* title, char** out_json, char** out_err) {
  if (out_json) *out_json = nullptr;
  return guard_ffi(out_err, [&]() -> int32_t {
    if (!engine || !engine->rt || !link || !out_json) return fail(BL_ERR_INVALID, out_err, "invalid arguments");
    auto added = engine->rt->registry->add(link, title ? title : "");
    if (!added.ok() || !added.value) {
      return fail(added.http == 400 ? BL_ERR_INVALID : BL_ERR_INTERNAL, out_err, added.error);
    }
    engine->rt->registry->touch(added.value);
    std::string body;
    {
      std::lock_guard<std::mutex> l(engine->rt->registry->mu);
      body = ffi_status_json(*added.value, true).dump();
    }
    set_cstr(out_json, body);
    return BL_OK;
  });
}

int32_t bl_engine_upload(bl_engine_t* engine, const uint8_t* torrent_bytes, size_t len, const char* title,
                         char** out_json, char** out_err) {
  if (out_json) *out_json = nullptr;
  return guard_ffi(out_err, [&]() -> int32_t {
    if (!engine || !engine->rt || !torrent_bytes || len == 0 || len > kMaxTorrentUploadBytes || !out_json) {
      return fail(BL_ERR_INVALID, out_err, "invalid arguments");
    }
    std::string raw(reinterpret_cast<char const*>(torrent_bytes), len);
    auto added = engine->rt->registry->upload(raw, title ? title : "");
    if (!added.ok() || !added.value) {
      return fail(added.http == 400 ? BL_ERR_INVALID : BL_ERR_INTERNAL, out_err, added.error);
    }
    engine->rt->registry->touch(added.value);
    std::string body;
    {
      std::lock_guard<std::mutex> l(engine->rt->registry->mu);
      body = ffi_status_json(*added.value, true).dump();
    }
    set_cstr(out_json, body);
    return BL_OK;
  });
}

int32_t bl_engine_get(bl_engine_t* engine, const char* hash, int64_t wait_ms, const uint8_t* cancel_flag,
                      char** out_json, char** out_err) {
  if (out_json) *out_json = nullptr;
  return guard_ffi(out_err, [&]() -> int32_t {
    if (!engine || !engine->rt || !hash || !out_json) return fail(BL_ERR_INVALID, out_err, "invalid arguments");
    auto e = engine->rt->registry->find(lower(hash));
    if (!e) return fail(BL_ERR_NOT_FOUND, out_err, "torrent not held");
    if (wait_ms > 0) {
      auto const clamped = std::min<std::int64_t>(wait_ms, kDefaultWaitMs);
      auto const& stopping = engine->rt->stopping;
      engine->rt->registry->wait_metadata(e, std::chrono::milliseconds(clamped),
                                          [&stopping, cancel_flag] { return ::is_stopping(stopping) || ffi_cancelled(cancel_flag); });
    }
    engine->rt->registry->touch(e);
    std::string body;
    {
      std::lock_guard<std::mutex> l(engine->rt->registry->mu);
      body = ffi_status_json(*e, false).dump();
    }
    set_cstr(out_json, body);
    return BL_OK;
  });
}

int32_t bl_engine_list(bl_engine_t* engine, char** out_json, char** out_err) {
  if (out_json) *out_json = nullptr;
  return guard_ffi(out_err, [&]() -> int32_t {
    if (!engine || !engine->rt || !out_json) return fail(BL_ERR_INVALID, out_err, "invalid arguments");
    auto const all = engine->rt->registry->list();
    nlohmann::json out = nlohmann::json::array();
    {
      std::lock_guard<std::mutex> l(engine->rt->registry->mu);
      for (auto const& e : all) out.push_back(ffi_status_json(*e, false));
    }
    set_cstr(out_json, out.dump());
    return BL_OK;
  });
}

int32_t bl_engine_remove(bl_engine_t* engine, const char* hash, char** out_err) {
  return guard_ffi(out_err, [&]() -> int32_t {
    if (!engine || !engine->rt || !hash) return fail(BL_ERR_INVALID, out_err, "invalid arguments");
    engine->rt->registry->rem(lower(hash));
    return BL_OK;
  });
}

int32_t bl_engine_open_stream(bl_engine_t* engine, const char* link_or_hash, int64_t file_index, int64_t first_offset,
                              int is_range, int64_t wait_ms, const uint8_t* cancel_flag, bl_stream_t** out_stream,
                              int64_t* out_file_size, char** out_file_path, char** out_err) {
  if (out_stream) *out_stream = nullptr;
  if (out_file_size) *out_file_size = 0;
  if (out_file_path) *out_file_path = nullptr;
  return guard_ffi(out_err, [&]() -> int32_t {
    if (!engine || !engine->rt || !link_or_hash || !out_stream) {
      return fail(BL_ERR_INVALID, out_err, "invalid arguments");
    }
    auto const hash = hash_of(link_or_hash);
    if (!hash.ok()) return fail(BL_ERR_INVALID, out_err, hash.error);

    auto& registry = *engine->rt->registry;
    auto e = registry.find(hash.value);
    if (!e) {
      if (!engine->cfg->persist_records || engine->cfg->disable_idle_drop) {
        return fail(BL_ERR_NOT_FOUND, out_err, "torrent not held");
      }
      auto back = registry.add_back(hash.value);
      if (!back.ok() || !back.value) {
        return fail(back.http == 400 ? BL_ERR_INVALID : BL_ERR_INTERNAL, out_err, back.error);
      }
      e = back.value;
    }
    registry.touch(e);

    auto const wait = wait_ms < 0 ? kDefaultWaitMs : std::min<std::int64_t>(wait_ms, kDefaultWaitMs);
    auto const& stopping = engine->rt->stopping;
    if (wait > 0) {
      registry.wait_metadata(e, std::chrono::milliseconds(wait),
                             [&stopping, cancel_flag] { return ::is_stopping(stopping) || ffi_cancelled(cancel_flag); });
    }

    std::shared_ptr<lt::torrent_info const> ti;
    {
      std::lock_guard<std::mutex> l(registry.mu);
      ti = e->ti;
    }
    if (!ti) {
      if (ffi_cancelled(cancel_flag) || ::is_stopping(stopping)) {
        return fail(BL_ERR_CANCELLED, out_err, "metadata wait cancelled");
      }
      return fail(BL_ERR_TIMEOUT, out_err, "no metadata within wait window");
    }

    auto const& fs = ti->files();
    auto const order = ordered_files(fs);
    std::int64_t idx = file_index;
    if (order.size() == 1) idx = 1;
    if (idx < 1 || idx > std::int64_t(order.size())) {
      return fail(BL_ERR_NOT_FOUND, out_err, "no such file in the torrent");
    }
    lt::file_index_t const fi = order[std::size_t(idx - 1)];
    std::int64_t const size = fs.file_size(fi);
    std::string const path = fs.file_path(fi);

    auto const sha = sha1_from_hex(e->hash);
    auto storage = sha ? MemDiskIO::find(*sha) : nullptr;
    if (!storage) return fail(BL_ERR_INTERNAL, out_err, "torrent storage missing");

    std::int64_t start_offset = first_offset;
    if (start_offset < 0 && size > 0) start_offset = std::max<std::int64_t>(0, size + start_offset);
    if (start_offset < 0) start_offset = 0;

    auto reader = Reader::open(e, storage, static_cast<int>(fi), is_range != 0, *engine->cfg, start_offset);
    if (!reader) return fail(BL_ERR_INTERNAL, out_err, "cannot open file reader");

    auto stream = std::make_unique<bl_stream>();
    stream->cfg = engine->cfg;
    stream->stopping = stopping;
    stream->reader = std::move(reader);
    *out_stream = stream.release();
    if (out_file_size) *out_file_size = size;
    set_cstr(out_file_path, path);
    return BL_OK;
  });
}

int32_t bl_engine_read_stream(bl_stream_t* stream, int64_t offset, uint8_t* buf, size_t len, const uint8_t* cancel_flag,
                              size_t* out_read, char** out_err) {
  if (out_read) *out_read = 0;
  return guard_ffi(out_err, [&]() -> int32_t {
    if (!stream || !stream->reader || !out_read || offset < 0 || (len > 0 && !buf)) {
      return fail(BL_ERR_INVALID, out_err, "invalid arguments");
    }
    if (len == 0 || offset >= stream->reader->file_length) {
      *out_read = 0;
      return BL_OK;
    }
    std::size_t copied = 0;
    auto const& stopping = stream->stopping;
    bool const ok = stream->reader->read(
        offset, len,
        [&](char const* p, std::size_t n) {
          std::size_t const take = std::min(n, len - copied);
          if (take > 0) {
            std::memcpy(buf + copied, p, take);
            copied += take;
          }
          return take == n;
        },
        [&stopping, cancel_flag] { return ::is_stopping(stopping) || ffi_cancelled(cancel_flag); });
    if (!ok) {
      if (ffi_cancelled(cancel_flag) || ::is_stopping(stopping)) {
        return fail(BL_ERR_CANCELLED, out_err, "stream read cancelled");
      }
      return fail(BL_ERR_TIMEOUT, out_err, "stream read failed or timed out");
    }
    *out_read = copied;
    return BL_OK;
  });
}

void bl_engine_close_stream(bl_stream_t* stream) {
  if (!stream) return;
  try {
    delete stream;
  } catch (std::exception const& e) {
    log_line(std::string("bl_engine_close_stream threw: ") + e.what());
  } catch (...) {
    log_line("bl_engine_close_stream threw unknown exception");
  }
}

int32_t bl_engine_health(bl_engine_t* engine, char** out_json, char** out_err) {
  if (out_json) *out_json = nullptr;
  return guard_ffi(out_err, [&]() -> int32_t {
    if (!engine || !engine->rt || !out_json) return fail(BL_ERR_INVALID, out_err, "invalid arguments");
    set_cstr(out_json, engine->rt->health->snapshot().dump());
    return BL_OK;
  });
}

int32_t bl_engine_export_torrent(bl_engine_t* engine, const char* hash, uint8_t** out_bytes, size_t* out_len,
                                 char** out_err) {
  if (out_bytes) *out_bytes = nullptr;
  if (out_len) *out_len = 0;
  return guard_ffi(out_err, [&]() -> int32_t {
    if (!engine || !engine->rt || !hash || !out_bytes || !out_len)
      return fail(BL_ERR_INVALID, out_err, "invalid arguments");
    auto e = engine->rt->registry->find(lower(hash));
    if (!e) return fail(BL_ERR_NOT_FOUND, out_err, "torrent not held");
    std::shared_ptr<lt::torrent_info const> ti;
    std::vector<std::string> own;
    {
      std::lock_guard<std::mutex> l(engine->rt->registry->mu);
      ti = e->ti;
      own = e->own_trackers;
    }
    if (!ti || !ti->is_valid()) return BL_OK;
    auto const info = ti->info_section();
    if (info.empty()) return BL_OK;
    std::string const encoded = metainfo_bytes(info, own);
    if (encoded.empty()) return BL_OK;
    auto* buf = static_cast<uint8_t*>(std::malloc(encoded.size()));
    if (!buf) return fail(BL_ERR_INTERNAL, out_err, "out of memory");
    std::memcpy(buf, encoded.data(), encoded.size());
    *out_bytes = buf;
    *out_len = encoded.size();
    return BL_OK;
  });
}

void bl_bytes_free(uint8_t* bytes) { std::free(bytes); }

void bl_string_free(char* s) { std::free(s); }

}  // extern "C"
