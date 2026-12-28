// The default tracker list (package D; trackers.go): TorrServer's built-in
// twelve, or ENGINE_TRACKERS_FILE, or what bitlumen PUT on /announce.
// Trackers::mu guards the list; never held across a handle call.
#pragma once

#include "util.hpp"

#include <mutex>
#include <string>
#include <vector>

struct Trackers {
  // LoadTrackers: missing → builtin; "# pushed by bitlumen" → from=bitlumen, else file.
  // An unreadable file throws (the Go engine refuses to start too).
  explicit Trackers(std::string file);

  std::vector<std::string> urls();                       // the current defaults
  std::string from();                                    // "builtin" | "file" | "bitlumen"
  Result<void> set(std::vector<std::string>);            // PUT /announce: trim, dedupe, validate (400), save .tmp+rename (500)
  static bool announceable(std::string const&);          // http(s)/udp URL we can announce to
  static bool credential_free(std::string const&);       // sources.go:459
  std::vector<std::string> for_torrent(std::vector<std::string> const& own, bool known_private);  // own ∪ defaults; private → own

  static std::vector<std::string> builtin();             // TorrServer's twelve
  // cleanTrackers: trimmed, each once; empty when the list would be refused (set() says why).
  static std::vector<std::string> clean(std::vector<std::string> const&);
  static std::vector<std::string> minus(std::vector<std::string> const& a, std::vector<std::string> const& b);

  // State. Package D may reshape these (not part of the interface).
  std::mutex mu;
  std::string file;
  std::vector<std::string> list;
  std::string source = "builtin";
};
