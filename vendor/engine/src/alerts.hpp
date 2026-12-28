// The alert thread (package B): wait_for_alert(500 ms), pop_alerts, every
// handler in registration order for each alert. Handlers may make synchronous
// handle calls with no lock held, and take engine locks one at a time.
// main.cpp registers Registry::on_alert, MemDiskIO::on_alert, Announce::on_alert
// and a counter of performance/file-error alerts.
#pragma once

#include <libtorrent/alert.hpp>
#include <libtorrent/session.hpp>

#include <atomic>
#include <functional>
#include <vector>

struct Alerts {
  explicit Alerts(lt::session& ses);
  void add_handler(std::function<void(lt::alert*)>);
  void run();   // blocks until stop()
  void stop();

  lt::session& ses;
  std::vector<std::function<void(lt::alert*)>> handlers;
  std::atomic<bool> stopping{false};
};
