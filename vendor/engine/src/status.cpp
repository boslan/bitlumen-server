// Status JSON (plan §6 B2; contract §2): engine/status.go and engine.go status,
// from Entry fields only — no torrent_handle call (lock rule 2: the caller
// holds Registry::mu).
#include "status.hpp"

#include <algorithm>
#include <cstdint>
#include <limits>
#include <optional>
#include <utility>

namespace {

// numberPrefix: the leading ASCII digits through strconv.Atoi — no digits or
// an int64 overflow is an error (nullopt), leading zeros are fine.
std::optional<std::int64_t> number_prefix(std::string const& s) {
  std::size_t i = 0;
  while (i < s.size() && s[i] >= '0' && s[i] <= '9') ++i;
  if (i == 0) return std::nullopt;
  constexpr std::int64_t max = std::numeric_limits<std::int64_t>::max();
  std::int64_t n = 0;
  for (std::size_t k = 0; k < i; ++k) {
    int const d = s[k] - '0';
    if (n > (max - d) / 10) return std::nullopt;
    n = n * 10 + d;
  }
  return n;
}

void put_positive(nlohmann::json& j, char const* key, std::int64_t v) {
  if (v > 0) j[key] = v;
}

}  // namespace

bool less_path(std::string const& first, std::string const& second) {
  std::size_t const n = std::min(first.size(), second.size());
  std::size_t i = 0;
  while (i < n && first[i] == second[i]) ++i;
  std::string const rest1 = first.substr(i), rest2 = second.substr(i);
  auto const num1 = number_prefix(rest1), num2 = number_prefix(rest2);
  if (num1 && num2) return *num1 < *num2;
  if (num1) return true;
  if (num2) return false;
  return rest1 < rest2;  // byte order, as Go's string <
}

std::vector<lt::file_index_t> ordered_files(lt::file_storage const& fs) {
  std::vector<std::pair<lt::file_index_t, std::string>> files;
  for (lt::file_index_t const i : fs.file_range())
    // anacrolix (TorrServer, the Go engine) lists a v1 torrent's BEP 47 pad
    // files among its files (UpvertedFiles), so ids count them; a hybrid's
    // files come from its v2 tree, which has none.
    if (!fs.v2() || !fs.pad_file_at(i)) files.emplace_back(i, fs.file_path(i));
  // Go's insertionSortLessFunc, for every size. less_path is not a strict weak
  // order (E1/E2/E10 make a cycle), so std::sort would be undefined behaviour —
  // libstdc++'s unguarded insertion can read past the buffer. Go's sort.Slice
  // is exactly this insertion sort for n ≤ 12; above that it is pdqsort, which
  // is deliberately not ported: torrents with more than 12 files whose names
  // form such a cycle may order differently from TorrServer.
  for (std::size_t a = 1; a < files.size(); ++a)
    for (std::size_t j = a; j > 0 && less_path(files[j].second, files[j - 1].second); --j)
      std::swap(files[j], files[j - 1]);
  std::vector<lt::file_index_t> out;
  out.reserve(files.size());
  for (auto const& f : files) out.push_back(f.first);
  return out;
}

nlohmann::json status_json(Entry const& e, bool add_answer) {
  nlohmann::json j;
  j["title"] = e.title;
  j["timestamp"] = e.stamped;
  int const stat = e.ti ? 3 : (add_answer ? 0 : 1);
  j["stat"] = stat;
  j["stat_string"] = stat == 3 ? "Torrent working" : stat == 0 ? "Torrent added" : "Torrent getting info";
  if (e.ti && !e.ti->name().empty()) j["name"] = e.ti->name();
  if (!e.hash.empty()) j["hash"] = e.hash;
  if (e.ti) {
    // A hybrid's length is its v2 tree's: no pad files (as anacrolix).
    lt::file_storage const& fs = e.ti->files();
    std::int64_t size = fs.total_size();
    if (fs.v2())
      for (lt::file_index_t const i : fs.file_range())
        if (fs.pad_file_at(i)) size -= fs.file_size(i);
    put_positive(j, "torrent_size", size);
  }
  put_positive(j, "download_speed", e.down_speed);
  put_positive(j, "upload_speed", e.up_speed);

  lt::torrent_status const& s = e.snap;
  put_positive(j, "total_peers", s.list_peers);
  put_positive(j, "pending_peers", s.connect_candidates);
  put_positive(j, "active_peers", s.num_peers);
  put_positive(j, "connected_seeders", s.num_seeds);
  put_positive(j, "half_open_peers", std::int64_t(s.num_connections) - s.num_peers);
  put_positive(j, "bytes_written", s.total_upload);
  put_positive(j, "bytes_written_data", s.total_payload_upload);
  put_positive(j, "bytes_read", s.total_download);
  put_positive(j, "bytes_read_data", s.total_payload_download);
  put_positive(j, "bytes_read_useful_data",
               s.total_payload_download - s.total_redundant_bytes - s.total_failed_bytes);
  // chunks_* are not kept: libtorrent counts blocks per session, not per torrent.
  put_positive(j, "pieces_dirtied_good", e.dirtied_good);
  put_positive(j, "pieces_dirtied_bad", e.dirtied_bad);

  if (e.ti) {
    lt::file_storage const& fs = e.ti->files();
    nlohmann::json stats = nlohmann::json::array();
    int id = 0;
    for (lt::file_index_t const i : e.order.empty() ? ordered_files(fs) : e.order) {
      nlohmann::json f = nlohmann::json::object();
      ++id;  // FileStat omitempty: each field only when non-zero
      f["id"] = id;
      std::string const path = fs.file_path(i);
      if (!path.empty()) f["path"] = path;
      put_positive(f, "length", fs.file_size(i));
      stats.push_back(std::move(f));
    }
    if (!stats.empty()) j["file_stats"] = std::move(stats);
  }
  return j;
}
