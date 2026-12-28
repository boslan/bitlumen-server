// The 1 s tick, the lock watchdog and /health (package B; plan §3.2, contract §5).
#pragma once

#include "registry.hpp"

#include <libtorrent/session.hpp>

#include <nlohmann/json.hpp>

#include <atomic>
#include <chrono>
#include <condition_variable>
#include <functional>
#include <future>
#include <memory>
#include <mutex>
#include <vector>

// Every second: post_torrent_updates(), then each hook in order (lifetimes,
// eviction, announce re-ask, hourly record prune, DHT save every 10 min —
// main.cpp registers them). Async handle calls only; one lock at a time.
struct Tick {
  explicit Tick(lt::session& ses);
  void add_hook(std::function<void()>);
  void run();   // blocks until stop(); 1 s period
  void stop();

  lt::session& ses;
  std::vector<std::function<void()>> hooks;
  std::mutex mu;
  std::condition_variable cv;
  bool stopping = false;
};

// Every 20 s one synchronous session call (get_torrents()) in a helper thread
// with a 5 s wait; three timeouts in a row → log and _Exit(1), so
// `restart: unless-stopped` brings the engine back instead of hanging lanes.
struct Watchdog {
  explicit Watchdog(lt::session& ses, std::chrono::seconds every = std::chrono::seconds(20),
                    std::chrono::seconds timeout = std::chrono::seconds(5), int failures = 3);
  void run();   // blocks until stop()
  void stop();
  bool healthy() const;  // false while the last probe timed out

  lt::session& ses;
  std::chrono::seconds every, timeout;
  int failures;
  std::atomic<bool> last_ok{true};
  std::mutex mu;
  std::condition_variable cv;
  bool stopping = false;
  static void default_on_wedged();
  // Defaults to exiting the process so the container restarts; tests and FFI can override.
  std::function<void()> on_wedged = default_on_wedged;
  // One probe of the session: a get_torrents() in a detached helper thread;
  // while one is still pending, a new probe waits on it rather than spawning
  // another. True when it answered within `within`.
  static bool probe(lt::session& ses, std::shared_ptr<std::shared_future<void>>& pending, std::mutex& pending_mu,
                    std::chrono::milliseconds within);
  std::shared_ptr<std::shared_future<void>> pending;
  std::mutex pending_mu;
};

// GET /health: {"ok","torrents","readers","down_bytes_per_sec","up_bytes_per_sec"}
// summed from the status cache, plus lt extras (payload_bytes, evicted,
// perf_warnings, …) from `extras` (main.cpp sets it). 503 when !ok().
struct Health {
  Health(Registry& registry, Watchdog& watchdog);
  nlohmann::json snapshot();
  bool ok();

  Registry& registry;
  Watchdog& watchdog;
  std::function<nlohmann::json()> extras;  // merged into snapshot()
  std::chrono::milliseconds within{2000};  // the Go engine's 2 s
  std::shared_ptr<std::shared_future<void>> pending;  // the ask in flight (one at a time)
  std::mutex pending_mu;
  // ok() right after an answered probe reuses it (snapshot() then ok() is one ask).
  std::atomic<std::int64_t> answered_ms{0};
};
