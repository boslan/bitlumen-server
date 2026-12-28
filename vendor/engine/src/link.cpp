// Links (plan §6 B1): parse_link is link.go parseLink, hash_of is httpapi.go
// hashOf, magnet_of is link.go magnetOf (anacrolix Magnet.String()).
#include "link.hpp"

#include <libtorrent/magnet_uri.hpp>

namespace {

using LinkResult = Result<lt::add_torrent_params>;

// Go's strings.TrimSpace for the ASCII whitespace a link can carry.
std::string trim(std::string const& s) {
  auto const space = [](char c) { return c == ' ' || c == '\t' || c == '\n' || c == '\r' || c == '\v' || c == '\f'; };
  std::size_t b = 0, e = s.size();
  while (b < e && space(s[b])) ++b;
  while (e > b && space(s[e - 1])) --e;
  return s.substr(b, e - b);
}

bool has_magnet_scheme(std::string const& s) { return s.size() >= 7 && lower(s.substr(0, 7)) == "magnet:"; }

// Go's url.QueryEscape: unreserved kept, space → '+', the rest %XX (upper).
std::string query_escape(std::string const& s) {
  static char const digits[] = "0123456789ABCDEF";
  std::string out;
  out.reserve(s.size());
  for (char ch : s) {
    auto const c = static_cast<unsigned char>(ch);
    if ((c >= 'A' && c <= 'Z') || (c >= 'a' && c <= 'z') || (c >= '0' && c <= '9') || c == '-' || c == '_' ||
        c == '.' || c == '~') {
      out += ch;
    } else if (c == ' ') {
      out += '+';
    } else {
      out += '%';
      out += digits[c >> 4];
      out += digits[c & 15];
    }
  }
  return out;
}

LinkResult from_magnet(std::string const& magnet) {
  lt::error_code ec;
  lt::add_torrent_params atp = lt::parse_magnet_uri(magnet, ec);
  if (ec || !atp.info_hashes.has_v1()) return LinkResult::fail(400, kErrBadLink);
  return LinkResult::success(std::move(atp));
}

}  // namespace

LinkResult parse_link(std::string link) {
  link = trim(link);
  if (has_magnet_scheme(link)) {
    // libtorrent matches "magnet:?" case-sensitively; Go takes any case.
    return from_magnet("magnet:" + link.substr(7));
  }
  if (!is_hex40(link)) return LinkResult::fail(400, kErrBadLink);
  return from_magnet("magnet:?xt=urn:btih:" + lower(link));
}

Result<std::string> hash_of(std::string link) {
  link = trim(link);
  if (has_magnet_scheme(link)) {
    std::string const l = lower(link);
    auto const at = l.find("urn:btih:");
    if (at == std::string::npos) return Result<std::string>::fail(400, kErrBadLink);
    std::string const rest = l.substr(at + 9);
    if (rest.size() < 40) return Result<std::string>::fail(400, kErrBadLink);
    link = rest.substr(0, 40);
  }
  // Go checks only the length; a non-hex 40 is refused here too (the lookup
  // would find nothing anyway, and it must never name a file).
  if (!is_hex40(link)) return Result<std::string>::fail(400, kErrBadLink);
  return Result<std::string>::success(lower(link));
}

std::string magnet_of(std::string const& hash, std::string const& name, std::vector<std::string> const& trackers) {
  // url.Values.Encode: keys sorted ("dn" < "tr"), each key's values in order.
  std::string q;
  if (!name.empty()) q += "dn=" + query_escape(name);
  for (auto const& tr : trackers) {
    if (!q.empty()) q += '&';
    q += "tr=" + query_escape(tr);
  }
  std::string m = "magnet:?xt=urn:btih:" + hash;
  if (!q.empty()) m += "&" + q;
  return m;
}

std::string metainfo_bytes(lt::span<char const> info, std::vector<std::string> const& own) {
  auto str = [](std::string const& s) { return std::to_string(s.size()) + ":" + s; };
  std::string out = "d";
  if (!own.empty()) {
    out += str("announce") + str(own.front());
    out += str("announce-list") + "ll";
    for (auto const& u : own) out += str(u);
    out += "ee";
  }
  out += str("info");
  out.append(info.data(), std::size_t(info.size()));
  out += "e";
  return out;
}
