// Records and the DHT state file (plan §6 B3): engine/persist.go to the byte.
// Persist::mu serialises writes and the prune's read-decide-delete of one
// record, so a prune never deletes a record a save has just replaced.
#include "persist.hpp"

#include <libtorrent/kademlia/dht_state.hpp>
#include <libtorrent/session.hpp>
#include <libtorrent/session_params.hpp>

#include <nlohmann/json.hpp>

#include <filesystem>
#include <fstream>
#include <limits>
#include <string_view>

namespace fs = std::filesystem;

namespace {

constexpr std::int64_t kKeepDropped = 7 * 24 * 3600;  // Go KeepDropped
constexpr std::uintmax_t kMaxPersistFileBytes = 32u << 20;

fs::path u8(std::string const& s) {
  return fs::path(std::u8string_view(reinterpret_cast<char8_t const*>(s.data()), s.size()));
}

std::string to_utf8(fs::path const& p) {
  auto const u = p.u8string();
  return std::string(reinterpret_cast<char const*>(u.data()), u.size());
}

// A read of one record: none (ENOENT), an I/O failure (kept by prune), a file
// that is not a record (deleted by prune), or the record.
enum class ReadKind { None, Io, Bad, Ok };
struct ReadResult {
  ReadKind kind = ReadKind::None;
  Record rec;
};

enum class FileKind { None, Io, Ok };
FileKind read_file(std::string const& path, std::string& out, std::uintmax_t cap = kMaxPersistFileBytes) {
  fs::path const p = u8(path);
  std::error_code ec;
  if (!fs::exists(p, ec)) return ec ? FileKind::Io : FileKind::None;
  if (fs::is_directory(p, ec) || ec) return FileKind::Io;
  auto const sz = fs::file_size(p, ec);
  if (ec || sz > cap) return FileKind::Io;
  std::ifstream f(p, std::ios::binary);
  if (!f) return FileKind::Io;
  out.clear();
  out.resize(static_cast<std::size_t>(sz));
  if (sz > 0) {
    f.read(out.data(), static_cast<std::streamsize>(sz));
    if (f.bad() || static_cast<std::uintmax_t>(f.gcount()) != sz) {
      out.clear();
      return FileKind::Io;
    }
  }
  return FileKind::Ok;
}

// Go's json.Unmarshal into Record: unknown keys ignored, keys matched without
// case (Go's fallback), later duplicates win, a wrong type is an error, null
// leaves the field as it is. Invalid UTF-8 is a parse error here where Go
// would coerce it — no writer (Go's Marshal, our dump with replace) makes it.
std::optional<Record> decode(std::string const& data) {
  nlohmann::ordered_json j;
  try {
    j = nlohmann::ordered_json::parse(data);
  } catch (...) {
    return std::nullopt;
  }
  if (j.is_null()) return Record{};
  if (!j.is_object()) return std::nullopt;
  Record rec;
  auto get_string = [](nlohmann::ordered_json const& v, std::string& to) {
    if (v.is_null()) return true;
    if (!v.is_string()) return false;
    to = v.get<std::string>();
    return true;
  };
  auto get_int = [](nlohmann::ordered_json const& v, std::int64_t& to) {
    if (v.is_null()) return true;
    if (v.is_number_unsigned()) {
      auto const u = v.get<std::uint64_t>();
      if (u > std::uint64_t(std::numeric_limits<std::int64_t>::max())) return false;
      to = std::int64_t(u);
      return true;
    }
    if (!v.is_number_integer()) return false;
    to = v.get<std::int64_t>();
    return true;
  };
  for (auto const& [key, v] : j.items()) {
    std::string const k = lower(key);
    bool ok = true;
    if (k == "hash") ok = get_string(v, rec.hash);
    else if (k == "title") ok = get_string(v, rec.title);
    else if (k == "added") ok = get_int(v, rec.added);
    else if (k == "magnet") ok = get_string(v, rec.magnet);
    else if (k == "dropped") ok = get_int(v, rec.dropped);
    else if (k == "torrent") {
      if (v.is_null()) rec.torrent.clear();
      else if (!v.is_string()) ok = false;
      else if (auto raw = base64_decode(v.get<std::string>())) rec.torrent = std::move(*raw);
      else ok = false;
    }
    if (!ok) return std::nullopt;
  }
  return rec;
}

// Go's json.Marshal of Record: field order, omitempty, HTML-safe escapes.
std::string encode(Record const& r) {
  nlohmann::ordered_json j;
  j["hash"] = r.hash;
  j["title"] = r.title;
  j["added"] = r.added;
  if (!r.magnet.empty()) j["magnet"] = r.magnet;
  if (!r.torrent.empty()) j["torrent"] = base64_encode(r.torrent);
  if (r.dropped != 0) j["dropped"] = r.dropped;
  std::string const raw = j.dump(-1, ' ', false, nlohmann::json::error_handler_t::replace);
  // Go escapes <, >, & and U+2028/U+2029 inside strings; outside strings JSON
  // has none of them, so a pass over the whole text is exact.
  std::string out;
  out.reserve(raw.size());
  for (std::size_t i = 0; i < raw.size(); ++i) {
    char const c = raw[i];
    if (c == '<') out += "\\u003c";
    else if (c == '>') out += "\\u003e";
    else if (c == '&') out += "\\u0026";
    else if (c == '\xE2' && i + 2 < raw.size() && raw[i + 1] == '\x80' && (raw[i + 2] == '\xA8' || raw[i + 2] == '\xA9')) {
      out += raw[i + 2] == '\xA8' ? "\\u2028" : "\\u2029";
      i += 2;
    } else {
      out += c;
    }
  }
  return out;
}

// path.tmp then rename; false on any failure (the tmp is removed).
bool write_atomic(std::string const& path, char const* data, std::size_t size) {
  std::string const tmp = path + ".tmp";
  fs::path const tmp_p = u8(tmp);
  fs::path const dst_p = u8(path);
  {
    std::ofstream f(tmp_p, std::ios::binary | std::ios::trunc);
    if (!f) return false;
    f.write(data, std::streamsize(size));
    f.close();
    if (!f) {
      std::error_code ec;
      fs::remove(tmp_p, ec);
      return false;
    }
  }
  std::error_code ec;
  fs::rename(tmp_p, dst_p, ec);
  if (ec) {
    fs::remove(tmp_p, ec);
    return false;
  }
  return true;
}

bool ends_with(std::string const& s, std::string const& suffix) {
  return s.size() >= suffix.size() && s.compare(s.size() - suffix.size(), suffix.size(), suffix) == 0;
}

std::string records_dir(std::string const& data_dir) { return data_dir + "/torrents"; }
std::string record_path(std::string const& data_dir, std::string const& hash) {
  return records_dir(data_dir) + "/" + hash + ".json";
}

// Go Records.read: the record, or which way it is not one.
ReadResult read_record(std::string const& data_dir, std::string const& hash) {
  std::string data;
  switch (read_file(record_path(data_dir, hash), data)) {
    case FileKind::None: return {ReadKind::None, {}};
    case FileKind::Io: return {ReadKind::Io, {}};
    case FileKind::Ok: break;
  }
  auto rec = decode(data);
  if (!rec || rec->hash != hash) return {ReadKind::Bad, {}};
  return {ReadKind::Ok, std::move(*rec)};
}

// Go Records.walk: prunes, returns the held records; *removed counts deletions.
std::vector<Record> walk(Persist& p, std::int64_t now, int* removed) {
  std::vector<Record> held;
  std::error_code ec;
  fs::directory_iterator it(u8(records_dir(p.data_dir)), ec);
  if (ec) return held;  // no records dir: nothing held
  for (; it != fs::directory_iterator(); it.increment(ec)) {
    if (ec) break;
    std::string const name = to_utf8(it->path().filename());
    std::lock_guard<std::mutex> l(p.mu);
    if (ends_with(name, ".json.tmp")) {
      // A save cut short by a crash; the record it replaced is intact.
      std::error_code rm;
      if (fs::remove(it->path(), rm)) ++*removed;
      continue;
    }
    if (!ends_with(name, ".json")) continue;
    std::string const hash = name.substr(0, name.size() - 5);
    ReadResult r = read_record(p.data_dir, hash);
    bool drop = false;
    switch (r.kind) {
      case ReadKind::Bad: drop = true; break;  // read, and not a record: safe to delete
      case ReadKind::Io:                       // not readable now: kept for a later look
      case ReadKind::None: break;
      case ReadKind::Ok:
        if (r.rec.dropped == 0) held.push_back(std::move(r.rec));
        else if (now - r.rec.dropped > kKeepDropped) drop = true;
        break;
    }
    if (drop) {
      std::error_code rm;
      if (fs::remove(u8(record_path(p.data_dir, hash)), rm)) ++*removed;
    }
  }
  return held;
}
}  // namespace

Persist::Persist(std::string data_dir) : data_dir(std::move(data_dir)) {}

Result<void> Persist::save(Record const& rec) {
  std::string const data = encode(rec);
  std::lock_guard<std::mutex> l(mu);
  std::error_code ec;
  fs::create_directories(u8(records_dir(data_dir)), ec);
  if (ec) return Result<void>::fail(500, "records dir: " + ec.message());
  if (!write_atomic(record_path(data_dir, rec.hash), data.data(), data.size()))
    return Result<void>::fail(500, "saving the record of " + rec.hash + " failed");
  return Result<void>::success();
}

std::optional<Record> Persist::load(std::string const& hash) {
  ReadResult r = read_record(data_dir, hash);
  if (r.kind != ReadKind::Ok) return std::nullopt;
  return std::move(r.rec);
}

void Persist::del(std::string const& hash) {
  std::lock_guard<std::mutex> l(mu);
  std::error_code ec;
  fs::remove(u8(record_path(data_dir, hash)), ec);  // missing is fine
}

int Persist::prune(std::int64_t now_unix) {
  int removed = 0;
  walk(*this, now_unix, &removed);
  return removed;
}

std::vector<Record> Persist::held(std::int64_t now_unix) {
  int removed = 0;
  return walk(*this, now_unix, &removed);
}

bool Persist::save_dht(std::vector<char> const& bytes) {
  try {
    lt::session_params const sp =
        lt::read_session_params(lt::span<char const>(bytes.data(), std::ptrdiff_t(bytes.size())),
                                lt::session::save_dht_state);
    if (sp.dht_state.nodes.empty() && sp.dht_state.nodes6.empty()) return false;
  } catch (...) {
    return false;  // not a session state: the saved one stays
  }
  std::lock_guard<std::mutex> l(mu);
  std::error_code ec;
  fs::create_directories(u8(data_dir), ec);
  if (ec) return false;
  return write_atomic(data_dir + "/dht-state", bytes.data(), bytes.size());
}

std::vector<char> Persist::load_dht() {
  std::string data;
  if (read_file(data_dir + "/dht-state", data) != FileKind::Ok) return {};
  return std::vector<char>(data.begin(), data.end());
}
