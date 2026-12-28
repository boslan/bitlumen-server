// Records <data>/torrents/<hash>.json in the Go engine's format exactly
// (persist.go), so one /data volume serves either engine; and the DHT state
// file <data>/dht-state (libtorrent's own; the Go engine's is dht-nodes).
// Package B. Persist::mu guards file writes only.
#pragma once

#include "util.hpp"

#include <cstdint>
#include <mutex>
#include <optional>
#include <string>
#include <vector>

struct Record {
  std::string hash, title;
  std::int64_t added = 0;    // unix s
  std::string magnet;        // "" → omitted
  std::string torrent;       // raw .torrent bytes ("" → omitted); base64 in the file
  std::int64_t dropped = 0;  // unix s; 0 → omitted (held)
};

struct Persist {
  explicit Persist(std::string data_dir);  // records in <data>/torrents, DHT in <data>/dht-state

  Result<void> save(Record const&);                      // .tmp + rename
  std::optional<Record> load(std::string const& hash);   // nullopt: none or unusable
  void del(std::string const& hash);
  // dropped > 7 days, *.json.tmp, unparsable or hash-mismatched; unreadable (I/O) kept. Returns removed count.
  int prune(std::int64_t now_unix);
  // every record with dropped == 0 (Restore); prunes on the way, as Go's Held
  std::vector<Record> held(std::int64_t now_unix = unix_now());
  // write_session_params_buf(save_dht_state) bytes; an empty node table never overwrites a saved one
  bool save_dht(std::vector<char> const& bytes);
  std::vector<char> load_dht();                          // empty when none

  std::mutex mu;
  std::string data_dir;
};
