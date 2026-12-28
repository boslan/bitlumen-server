#pragma once

#include "config.hpp"
#include "engine_ffi.h"
#include "runtime.hpp"
#include "stream.hpp"

#include <nlohmann/json.hpp>

#include <atomic>
#include <cstdlib>
#include <cstring>
#include <exception>
#include <memory>
#include <string>

struct bl_engine {
  std::shared_ptr<Config const> cfg;
  std::unique_ptr<EngineRuntime> rt;
};

struct bl_stream {
  // Reader holds a raw Config const*, so the stream owns a shared reference to keep it valid
  // even if bl_engine_stop runs before bl_engine_close_stream.
  std::shared_ptr<Config const> cfg;
  std::shared_ptr<std::atomic<bool> const> stopping;
  std::shared_ptr<Reader> reader;
};

namespace ffi_detail {

inline char* alloc_cstr(std::string const& s) {
  char* p = static_cast<char*>(std::malloc(s.size() + 1));
  if (!p) return nullptr;
  std::memcpy(p, s.data(), s.size());
  p[s.size()] = '\0';
  return p;
}

inline void set_cstr(char** out, std::string const& s) {
  if (!out) return;
  *out = alloc_cstr(s);
}

inline int32_t fail(int32_t code, char** out_err, std::string const& msg) {
  set_cstr(out_err, msg);
  return code;
}

inline bool ffi_cancelled(uint8_t const* cancel_flag) {
  return cancel_flag != nullptr && __atomic_load_n(cancel_flag, __ATOMIC_RELAXED) != 0;
}

template <typename Fn>
inline int32_t guard_ffi(char** out_err, Fn&& fn) {
  if (out_err) *out_err = nullptr;
  try {
    return fn();
  } catch (std::exception const& e) {
    return fail(BL_ERR_INTERNAL, out_err, e.what());
  } catch (...) {
    return fail(BL_ERR_INTERNAL, out_err, "unknown C++ exception");
  }
}

bool apply_json_config(nlohmann::json const& j, Config& cfg, std::string& err);
void register_active_runtime(EngineRuntime* rt);
void unregister_active_runtime(EngineRuntime* rt);

}  // namespace ffi_detail
