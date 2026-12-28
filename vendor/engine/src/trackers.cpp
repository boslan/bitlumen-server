// The default tracker list (package D; trackers.go ported).
#include "trackers.hpp"

#include "sources.hpp"

#include <cctype>
#include <cstdio>
#include <filesystem>
#include <fstream>
#include <set>
#include <sstream>
#include <stdexcept>
#include <system_error>

namespace {

// The first line of a trackers file bitlumen pushed (set): how a restart tells
// bitlumen's list from one an operator wrote.
constexpr char const* kBitlumenHeader = "# pushed by bitlumen";

std::string trim(std::string const& s) {
  auto const ws = " \t\r\n\v\f";
  auto const b = s.find_first_not_of(ws);
  if (b == std::string::npos) return {};
  auto const e = s.find_last_not_of(ws);
  return s.substr(b, e - b + 1);
}

bool starts_with(std::string const& s, char const* p) { return s.rfind(p, 0) == 0; }

// Reject control characters, userinfo credentials, and link-local/cloud-metadata tracker hosts (loopback stays allowed for tests).
bool safe_tracker_url(std::string const& url) {
  if (!Trackers::announceable(url)) return false;
  for (unsigned char c : url)
    if (c <= 0x20 || c == 0x7f) return false;
  auto const scheme_end = url.find("://");
  auto const auth_start = scheme_end + 3;
  auto const auth_end = url.find_first_of("/?#", auth_start);
  std::string const auth = url.substr(auth_start, auth_end == std::string::npos ? std::string::npos : auth_end - auth_start);
  if (auth.empty() || auth.find('@') != std::string::npos) return false;
  std::string host;
  if (auth.front() == '[') {
    auto const close = auth.find(']');
    if (close == std::string::npos || close == 1) return false;
    host = auth.substr(1, close - 1);
  } else {
    auto const colon = auth.find(':');
    host = auth.substr(0, colon);
  }
  for (char& ch : host) ch = static_cast<char>(std::tolower(static_cast<unsigned char>(ch)));
  if (host.empty()) return false;
  if (starts_with(host, "169.254.") || starts_with(host, "fe80:") || starts_with(host, "::ffff:169.254.")) return false;
  return true;
}

std::vector<std::string> split(std::string const& s, char sep) {
  std::vector<std::string> out;
  std::size_t start = 0;
  for (;;) {
    auto const i = s.find(sep, start);
    out.push_back(s.substr(start, i == std::string::npos ? std::string::npos : i - start));
    if (i == std::string::npos) return out;
    start = i + 1;
  }
}

}  // namespace

// TorrServer's DefaultTrackers, WebTorrent's wss:// left out (trackers.go
// BuiltinTrackers: why these twelve and not more).
std::vector<std::string> Trackers::builtin() {
  return {
      // RuTracker's own tracker; it takes announces for magnets without a passkey.
      "http://bt4.t-ru.org/ann?magnet",
      "http://retracker.local/announce",
      "http://retracker.mgts.by:80/announce",
      "http://tracker.city9x.com:2710/announce",
      "http://tracker.electro-torrent.pl:80/announce",
      "http://tracker.internetwarriors.net:1337/announce",
      "http://tracker2.itzmx.com:6961/announce",
      "udp://opentor.org:2710",
      "udp://public.popcorn-tracker.org:6969/announce",
      "udp://tracker.opentrackr.org:1337/announce",
      "http://bt.svao-ix.ru/announce",
      "udp://explodie.org:6969/announce",
  };
}

// LoadTrackers: one announce URL a line, `#` comments and blank lines
// skipped, TorrServer's trackers.txt form. A missing file is the built-in
// list; a file that names none is none (an operator's way to add nothing, and
// bitlumen's). Any other read error refuses to start, as the Go engine does.
Trackers::Trackers(std::string path) : file(std::move(path)) {
  std::error_code ec;
  if (file.empty() || (!std::filesystem::exists(file, ec) && !ec)) {
    list = builtin();
    source = "builtin";
    return;
  }
  std::ifstream in(file);
  if (!in || std::filesystem::is_directory(file, ec)) throw std::runtime_error("trackers file " + file + ": cannot read");
  source = "file";
  std::string line;
  for (bool first = true; std::getline(in, line); first = false) {
    line = trim(line);
    if (first && starts_with(line, kBitlumenHeader)) source = "bitlumen";
    if (line.empty() || line[0] == '#' || !safe_tracker_url(line)) continue;
    list.push_back(line);
  }
  if (in.bad()) throw std::runtime_error("trackers file " + file + ": read error");
}

std::vector<std::string> Trackers::urls() {
  std::lock_guard<std::mutex> l(mu);
  return list;
}

std::string Trackers::from() {
  std::lock_guard<std::mutex> l(mu);
  return source;
}

// announceable is a tracker URL libtorrent's tracker client speaks; a
// WebTorrent wss:// one is not (no WebRTC here).
bool Trackers::announceable(std::string const& url) {
  return starts_with(url, "http://") || starts_with(url, "https://") || starts_with(url, "udp://");
}

// cleanTrackers: a pushed list as it is kept — announceable URLs, each once.
// Throws nothing; set() turns a refusal into 400. Returned empty with
// `*bad` set when the list is refused.
static std::vector<std::string> clean_checked(std::vector<std::string> const& urls, std::string* bad) {
  if (urls.size() > kMaxSourceURLs) {
    *bad = "bad trackers: " + std::to_string(urls.size()) + " trackers, at most " + std::to_string(kMaxSourceURLs);
    return {};
  }
  std::set<std::string> seen;
  std::vector<std::string> out;
  for (auto const& raw : urls) {
    auto const url = trim(raw);
    if (!safe_tracker_url(url)) {
      *bad = "bad trackers: not an announce URL: " + nlohmann::json(url).dump();
      return {};
    }
    if (seen.insert(url).second) out.push_back(url);
  }
  return out;
}

std::vector<std::string> Trackers::clean(std::vector<std::string> const& urls) {
  std::string bad;
  return clean_checked(urls, &bad);
}

// PUT /announce: cleaned, saved where the constructor finds it after a
// restart (a temporary file renamed over the old one), then live.
Result<void> Trackers::set(std::vector<std::string> urls) {
  std::string bad;
  auto const cleaned = clean_checked(urls, &bad);
  if (!bad.empty()) return Result<void>::fail(400, bad);
  // One PUT at a time: the file and the list in memory stay the same list.
  // File I/O under mu is fine — nothing holding mu calls into the session.
  std::lock_guard<std::mutex> l(mu);
  if (!file.empty()) {
    std::ostringstream body;
    body << kBitlumenHeader << ' ' << rfc3339(unix_now()) << '\n';
    for (auto const& u : cleaned) body << u << '\n';
    std::string const tmp = file + ".tmp";
    {
      std::ofstream out(tmp, std::ios::binary | std::ios::trunc);
      out << body.str();
      out.flush();
      if (!out) return Result<void>::fail(500, "trackers file " + tmp + ": cannot write");
    }
    std::error_code ec;
    std::filesystem::rename(tmp, file, ec);
    if (ec) return Result<void>::fail(500, "trackers file " + file + ": " + ec.message());
  }
  list = cleaned;
  source = "bitlumen";
  return Result<void>::success();
}

// credentialFree (sources.go:459): a URL that names no account — no userinfo,
// no query value (RuTracker's own "ann?magnet" has a bare key) and no path
// segment long enough to be a passkey. A public torrent's file may still carry
// the uploader's passkey; such a URL is never reported.
bool Trackers::credential_free(std::string const& raw) {
  std::string rest = raw;
  if (auto const hash = rest.find('#'); hash != std::string::npos) rest.resize(hash);
  std::string query;
  if (auto const q = rest.find('?'); q != std::string::npos) {
    query = rest.substr(q + 1);
    rest.resize(q);
  }
  std::string path = rest;
  if (auto const s = rest.find("://"); s != std::string::npos) {
    auto const auth_start = s + 3;
    auto const slash = rest.find('/', auth_start);
    std::string const authority = rest.substr(auth_start, slash == std::string::npos ? std::string::npos : slash - auth_start);
    if (authority.find('@') != std::string::npos) return false;
    path = slash == std::string::npos ? std::string() : rest.substr(slash);
  }
  if (!query.empty()) {
    for (auto const& pair : split(query, '&')) {
      auto const eq = pair.find('=');
      if (eq != std::string::npos && eq + 1 < pair.size()) return false;
    }
  }
  for (auto const& seg : split(path, '/'))
    if (seg.size() >= 16 && seg != "announce") return false;
  return true;
}

// withDefaultTrackers: the torrent's own trackers first, then the defaults,
// each once — unless it is private (BEP 27): a private torrent announces to
// its own trackers only. A magnet's privacy is unknown until its metadata, so
// a magnet gets the defaults, as with TorrServer.
std::vector<std::string> Trackers::for_torrent(std::vector<std::string> const& own, bool known_private) {
  std::vector<std::string> out;
  std::set<std::string> seen;
  // A magnet's wss:// (WebTorrent) URL is no tracker libtorrent speaks.
  for (auto const& u : own)
    if (safe_tracker_url(u) && seen.insert(u).second) out.push_back(u);
  if (known_private) return out;
  for (auto const& u : urls())
    if (seen.insert(u).second) out.push_back(u);
  return out;
}

// minus is a without b, in a's order.
std::vector<std::string> Trackers::minus(std::vector<std::string> const& a, std::vector<std::string> const& b) {
  std::set<std::string> const drop(b.begin(), b.end());
  std::vector<std::string> out;
  for (auto const& u : a)
    if (!drop.count(u)) out.push_back(u);
  return out;
}
