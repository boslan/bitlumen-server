// Small shared helpers: Result<T>, ids, hex, case, time formats, env, base64,
// logging. Header-only; every module may include it. No engine locks here.
#pragma once

#include <libtorrent/client_data.hpp>
#include <libtorrent/sha1_hash.hpp>

#include <atomic>
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <ctime>
#include <functional>
#include <iostream>
#include <memory>
#include <mutex>
#include <optional>
#include <sstream>
#include <string>
#include <string_view>
#include <utility>
#include <vector>

// ---------------------------------------------------------------- Result

// The plan's convention (§5): {value, error, http}. An empty `error` is
// success; otherwise `http` is the status the handler answers with and
// `error` the `{"error":…}` message.
template <class T>
struct Result {
  T value{};
  std::string error;
  int http = 200;

  bool ok() const { return error.empty(); }
  static Result success(T v) { return Result{std::move(v), {}, 200}; }
  static Result fail(int http, std::string error) { return Result{T{}, std::move(error), http}; }
};

template <>
struct Result<void> {
  std::string error;
  int http = 200;

  bool ok() const { return error.empty(); }
  static Result success() { return Result{}; }
  static Result fail(int http, std::string error) { return Result{std::move(error), http}; }
};

// ---------------------------------------------------------------- shutdown

// Set once on SIGTERM/SIGINT before the HTTP server stops. Every wait a
// request can sit in (metadata, a verified piece) checks it in its
// `cancelled`, so shutdown is not held by a 90/120 s wait.
inline std::atomic<bool>& stop_flag() {
  static std::atomic<bool> flag{false};
  return flag;
}
inline bool engine_stopping() { return stop_flag().load(std::memory_order_relaxed); }
inline bool is_stopping(std::shared_ptr<std::atomic<bool> const> const& flag) {
  return engine_stopping() || (flag && flag->load(std::memory_order_relaxed));
}

// ---------------------------------------------------------------- ids

// One stream's reader of a torrent (MemStorage::reader_at / reader_gone).
using ReaderId = std::uint64_t;

// Per-reader piece deadline tier on GET /stream (?urgency=viewer|normal|background).
// Smaller value = higher urgency (earlier piece deadlines).
enum class StreamUrgency { Viewer = 0, Normal = 1, Background = 2 };

// Sources' hold id rides in add_torrent_params::userdata (client_data_t holds a
// typed pointer): the id is encoded as a pointer value of a tag type and never
// dereferenced. The plugin reads it back with hold_of — never through a
// torrent_handle call on the network thread.
struct HoldTag;
inline lt::client_data_t hold_userdata(std::uint64_t hold) {
  return lt::client_data_t(reinterpret_cast<HoldTag*>(static_cast<std::uintptr_t>(hold)));
}
inline std::uint64_t hold_of(lt::client_data_t const& data) {
  return static_cast<std::uint64_t>(reinterpret_cast<std::uintptr_t>(data.get<HoldTag>()));
}

// ---------------------------------------------------------------- strings

inline std::string lower(std::string s) {
  for (auto& c : s)
    if (c >= 'A' && c <= 'Z') c = char(c - 'A' + 'a');
  return s;
}

inline bool is_hex40(std::string_view s) {
  if (s.size() != 40) return false;
  for (char c : s)
    if (!((c >= '0' && c <= '9') || (c >= 'a' && c <= 'f') || (c >= 'A' && c <= 'F'))) return false;
  return true;
}

// Lowercase hex of an info-hash (v1, or the truncated v2 of get_best()).
inline std::string hex(lt::sha1_hash const& h) {
  static char const digits[] = "0123456789abcdef";
  std::string out;
  out.reserve(40);
  for (auto b : h) {
    auto const u = static_cast<unsigned char>(b);
    out += digits[u >> 4];
    out += digits[u & 15];
  }
  return out;
}

// 40 hex digits (either case) → sha1_hash; nullopt otherwise.
inline std::optional<lt::sha1_hash> sha1_from_hex(std::string_view s) {
  if (!is_hex40(s)) return std::nullopt;
  auto nib = [](char c) -> int {
    if (c >= '0' && c <= '9') return c - '0';
    if (c >= 'a' && c <= 'f') return c - 'a' + 10;
    return c - 'A' + 10;
  };
  lt::sha1_hash h;
  for (int i = 0; i < 20; ++i) h[i] = char((nib(s[std::size_t(2 * i)]) << 4) | nib(s[std::size_t(2 * i + 1)]));
  return h;
}

// ---------------------------------------------------------------- time

using SysClock = std::chrono::system_clock;
// An injected clock (lifetimes, Sources): tests pass their own.
using NowFn = std::function<SysClock::time_point()>;
inline NowFn system_now() { return [] { return SysClock::now(); }; }

inline std::int64_t unix_seconds(SysClock::time_point t) {
  return std::chrono::duration_cast<std::chrono::seconds>(t.time_since_epoch()).count();
}
inline std::int64_t unix_now() { return unix_seconds(SysClock::now()); }

inline std::tm utc_tm(std::int64_t unix_s) {
  std::time_t const t = static_cast<std::time_t>(unix_s);
  std::tm tm{};
  gmtime_r(&t, &tm);
  return tm;
}

// Go's time.RFC3339 in UTC: 2006-01-02T15:04:05Z
inline std::string rfc3339(std::int64_t unix_s) {
  std::tm const tm = utc_tm(unix_s);
  char buf[32];
  std::strftime(buf, sizeof buf, "%Y-%m-%dT%H:%M:%SZ", &tm);
  return buf;
}

// Go's time.RFC3339Nano in UTC: the fraction with trailing zeros removed, none
// when it is zero (2006-01-02T15:04:05.999999999Z).
inline std::string rfc3339nano(SysClock::time_point t) {
  auto const ns = std::chrono::duration_cast<std::chrono::nanoseconds>(t.time_since_epoch()).count();
  std::int64_t s = ns / 1000000000;
  std::int64_t frac = ns % 1000000000;
  if (frac < 0) { frac += 1000000000; --s; }
  std::tm const tm = utc_tm(s);
  char buf[48];
  std::strftime(buf, sizeof buf, "%Y-%m-%dT%H:%M:%S", &tm);
  std::string out = buf;
  if (frac) {
    char f[16];
    std::snprintf(f, sizeof f, ".%09lld", static_cast<long long>(frac));
    std::string fs = f;
    while (fs.back() == '0') fs.pop_back();
    out += fs;
  }
  return out + "Z";
}

// RFC 7231 IMF-fixdate (Last-Modified): Mon, 02 Jan 2006 15:04:05 GMT
inline std::string http_date(std::int64_t unix_s) {
  std::tm const tm = utc_tm(unix_s);
  static char const* const days[] = {"Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"};
  static char const* const months[] = {"Jan", "Feb", "Mar", "Apr", "May", "Jun",
                                       "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"};
  char buf[40];
  std::snprintf(buf, sizeof buf, "%s, %02d %s %04d %02d:%02d:%02d GMT", days[tm.tm_wday], tm.tm_mday,
                months[tm.tm_mon], tm.tm_year + 1900, tm.tm_hour, tm.tm_min, tm.tm_sec);
  return buf;
}

// ---------------------------------------------------------------- env

inline std::optional<std::string> env_get(char const* name) {
  char const* v = std::getenv(name);
  if (!v || !*v) return std::nullopt;
  return std::string(v);
}
inline std::string env_str(char const* name, std::string def) { return env_get(name).value_or(std::move(def)); }
// Unset/empty → def; unparsable → def and *bad = true (Config reports it).
inline std::int64_t env_int(char const* name, std::int64_t def, bool* bad = nullptr) {
  auto v = env_get(name);
  if (!v) return def;
  char* end = nullptr;
  long long const n = std::strtoll(v->c_str(), &end, 10);
  if (end == v->c_str() || *end != '\0') {
    if (bad) *bad = true;
    return def;
  }
  return n;
}

// ---------------------------------------------------------------- base64 (std, padded)

inline std::string base64_encode(std::string_view in) {
  static char const tbl[] = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
  std::string out;
  out.reserve((in.size() + 2) / 3 * 4);
  std::size_t i = 0;
  for (; i + 2 < in.size(); i += 3) {
    unsigned const v = (unsigned(static_cast<unsigned char>(in[i])) << 16) |
                       (unsigned(static_cast<unsigned char>(in[i + 1])) << 8) | static_cast<unsigned char>(in[i + 2]);
    out += tbl[(v >> 18) & 63];
    out += tbl[(v >> 12) & 63];
    out += tbl[(v >> 6) & 63];
    out += tbl[v & 63];
  }
  if (i < in.size()) {
    unsigned v = unsigned(static_cast<unsigned char>(in[i])) << 16;
    if (i + 1 < in.size()) v |= unsigned(static_cast<unsigned char>(in[i + 1])) << 8;
    out += tbl[(v >> 18) & 63];
    out += tbl[(v >> 12) & 63];
    out += i + 1 < in.size() ? tbl[(v >> 6) & 63] : '=';
    out += '=';
  }
  return out;
}

// Std alphabet, padding optional; nullopt on any other character.
inline std::optional<std::string> base64_decode(std::string_view in) {
  auto val = [](char c) -> int {
    if (c >= 'A' && c <= 'Z') return c - 'A';
    if (c >= 'a' && c <= 'z') return c - 'a' + 26;
    if (c >= '0' && c <= '9') return c - '0' + 52;
    if (c == '+') return 62;
    if (c == '/') return 63;
    return -1;
  };
  while (!in.empty() && in.back() == '=') in.remove_suffix(1);
  std::string out;
  out.reserve(in.size() * 3 / 4);
  unsigned acc = 0;
  int bits = 0;
  for (char c : in) {
    int const v = val(c);
    if (v < 0) return std::nullopt;
    acc = (acc << 6) | unsigned(v);
    bits += 6;
    if (bits >= 8) {
      bits -= 8;
      out += char((acc >> bits) & 0xff);
    }
  }
  if (bits >= 6) return std::nullopt;  // a lone trailing sextet is not base64
  return out;
}

// ---------------------------------------------------------------- logging

// Plain lines to stderr, one write per line (logs are not structured, as the
// Go engine's). Debug lines only with ENGINE_DEBUG=1. log_mutex is a leaf: it
// may be taken under an engine lock because nothing is called while holding it.
inline std::mutex& log_mutex() {
  static std::mutex mu;
  return mu;
}
inline void log_line(std::string const& line) {
  std::lock_guard<std::mutex> l(log_mutex());
  std::cerr << line << '\n';
}
inline bool debug_enabled() {
  static bool const on = env_int("ENGINE_DEBUG", 0) != 0;
  return on;
}
inline void log_debug(std::string const& line) {
  if (debug_enabled()) log_line(line);
}
// ENGINE_TRACE=1: a timeline for one start at a time — peer messages, blocks,
// pieces and the reader, stamped in ms on libtorrent's alert clock
// (high_resolution_clock) — for finding where a first byte waits. Heavy: a
// line per block.
inline bool trace_enabled() {
  static bool const on = env_int("ENGINE_TRACE", 0) != 0;
  return on;
}
inline std::int64_t trace_ms(std::chrono::high_resolution_clock::time_point t) {
  return std::chrono::duration_cast<std::chrono::milliseconds>(t.time_since_epoch()).count();
}
inline void log_trace(std::string const& line) {
  if (trace_enabled()) log_line("trace " + std::to_string(trace_ms(std::chrono::high_resolution_clock::now())) + " " + line);
}
