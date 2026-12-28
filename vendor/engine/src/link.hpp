// Links (package B): what POST /torrents add accepts (link.go) and what
// GET /stream names (httpapi.go hashOf).
#pragma once

#include "util.hpp"

#include <libtorrent/add_torrent_params.hpp>
#include <libtorrent/span.hpp>

#include <string>
#include <vector>

// The Go engine's ErrBadLink text: the engine never fetches a URL.
inline constexpr char const* kErrBadLink = "the link must be a magnet or a 40-character infohash";

// magnet | 40-hex (either case → magnet); anything else, http included → 400 ErrBadLink.
Result<lt::add_torrent_params> parse_link(std::string link);
// A stream's link: 40-hex or a magnet with urn:btih:+40 (no base32) → lowercase hash; else 400.
Result<std::string> hash_of(std::string link);
// The magnet a record keeps (Go magnetOf → anacrolix Magnet.String()):
// magnet:?xt=urn:btih:<hash>[&dn=…][&tr=…]… with url.Values encoding.
std::string magnet_of(std::string const& hash, std::string const& name, std::vector<std::string> const& trackers);
// Encodes a .torrent using the exact raw `info` dictionary slice plus own trackers.
std::string metainfo_bytes(lt::span<char const> info, std::vector<std::string> const& own);
