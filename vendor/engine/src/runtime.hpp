#pragma once

#include "alerts.hpp"
#include "announce.hpp"
#include "config.hpp"
#include "evict.hpp"
#include "life.hpp"
#include "persist.hpp"
#include "registry.hpp"
#include "sources.hpp"
#include "trackers.hpp"
#include "util.hpp"

#include <libtorrent/session.hpp>

#include <atomic>
#include <functional>
#include <memory>
#include <string>
#include <thread>

// Formats comma-separated host tokens into libtorrent `listen_interfaces` (`host:port,...`).
std::string format_listen_interfaces(std::string const& peer_listen, int peer_port);

enum class TrimMode : int {
  HeapOnly = 0,
  EvictToLimit = 1,
  EvictPieces = 2,
  DropIdleAndEvict = 3,
};

struct RuntimeOptions {
  // Optional override for Watchdog::on_wedged (defaults to Watchdog::default_on_wedged).
  std::function<void()> on_wedged;
  bool restore_records = true;
};

// Owns the libtorrent session and background workers without any HTTP server,
// shared by both the standalone engine daemon and the in-process FFI.
struct EngineRuntime {
  EngineRuntime(EngineRuntime const&) = delete;
  EngineRuntime& operator=(EngineRuntime const&) = delete;
  ~EngineRuntime();

  static Result<std::unique_ptr<EngineRuntime>> start(std::shared_ptr<Config const> cfg, RuntimeOptions opts = {});

  // Marks the engine as stopping so blocked waits wake immediately.
  void begin_stop();
  // Joins background threads, persists DHT state, and aborts the libtorrent session.
  void stop();
  // Trims allocator heap and/or evicts pieces according to `mode`.
  void trim_memory(TrimMode mode);

  std::shared_ptr<Config const> cfg;
  std::shared_ptr<std::atomic<bool>> stopping = std::make_shared<std::atomic<bool>>(false);
  Persist persist;
  Trackers trackers;
  Sources sources;
  std::unique_ptr<lt::session> ses;
  std::unique_ptr<Registry> registry;
  std::unique_ptr<Announce> announce;
  std::unique_ptr<Evictor> evictor;
  std::unique_ptr<Watchdog> watchdog;
  std::unique_ptr<Health> health;
  std::atomic<long> perf_warnings{0};
  std::atomic<long> file_errors{0};
  std::unique_ptr<Alerts> alerts;
  std::unique_ptr<Tick> tick;
  std::thread alerts_thread;
  std::thread tick_thread;
  std::thread watchdog_thread;
  std::atomic<bool> stopped{false};

 private:
  explicit EngineRuntime(std::shared_ptr<Config const> cfg);
};
