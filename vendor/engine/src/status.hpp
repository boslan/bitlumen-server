// Status JSON in TorrServer's shape (package B; contract §2), the file order of
// TorrServer's sortByPath. Pure; call status_json with Registry::mu held (Entry
// fields are guarded by it; Entry is not copyable — it carries atomics).
#pragma once

#include "registry.hpp"

#include <libtorrent/file_storage.hpp>
#include <libtorrent/units.hpp>

#include <nlohmann/json.hpp>

#include <string>
#include <vector>

// add_answer: the POST /torrents add reply (stat 0 without metadata).
nlohmann::json status_json(Entry const&, bool add_answer);
// TorrServer's comparator (engine/status.go lessPath), to the letter: non-strict.
bool less_path(std::string const&, std::string const&);
// Files in TorrServer's order (sort, unstable as Go's sort.Slice); status id = position + 1.
std::vector<lt::file_index_t> ordered_files(lt::file_storage const&);
