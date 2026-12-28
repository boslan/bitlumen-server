// The 1 s tick, the lock watchdog and /health (plan §6 B5; contract §4–§5).
#include "life.hpp"

#include <libtorrent/torrent_status.hpp>

#include <cstdlib>
#include <thread>

namespace {
using steady = std::chrono::steady_clock;
std::int64_t steady_ms() {
  return std::chrono::duration_cast<std::chrono::milliseconds>(steady::now().time_since_epoch()).count();
}
}  // namespace

// ---------------------------------------------------------------- Tick

Tick::Tick(lt::session& ses) : ses(ses) {}
void Tick::add_hook(std::function<void()> f) { hooks.push_back(std::move(f)); }

void Tick::run() {
  auto next = steady::now();
  for (;;) {
    {
      std::unique_lock<std::mutex> l(mu);
      if (cv.wait_until(l, next, [&] { return stopping; })) return;
    }
    next += std::chrono::seconds(1);
    if (next < steady::now()) next = steady::now() + std::chrono::seconds(1);  // a slow tick does not burst
    // Async: the statuses come back as one state_update_alert (Registry::on_alert).
    // No status flags: the counters and peer numbers are always filled; pieces
    // and the torrent file would be a copy per torrent per second.
    ses.post_torrent_updates(lt::status_flags_t{});
    for (auto const& hook : hooks) {
      try {
        hook();
      } catch (std::exception const& e) {
        log_line(std::string("tick: hook failed: ") + e.what());
      }
    }
  }
}

void Tick::stop() {
  {
    std::lock_guard<std::mutex> l(mu);
    stopping = true;
  }
  cv.notify_all();
}

// ---------------------------------------------------------------- Watchdog

bool Watchdog::probe(lt::session& ses, std::shared_ptr<std::shared_future<void>>& pending, std::mutex& pending_mu,
                     std::chrono::milliseconds within) {
  std::shared_future<void> ask;
  {
    std::lock_guard<std::mutex> l(pending_mu);
    if (!pending || pending->wait_for(std::chrono::seconds(0)) == std::future_status::ready) {
      auto done = std::make_shared<std::promise<void>>();
      pending = std::make_shared<std::shared_future<void>>(done->get_future().share());
      // Detached: if the session is wedged the thread stays blocked, and the
      // next probe waits on this same ask instead of starting another.
      std::thread([&ses, done] {
        try {
          (void)ses.get_torrents();
        } catch (...) {
        }
        done->set_value();
      }).detach();
    }
    ask = *pending;
  }
  return ask.wait_for(within) == std::future_status::ready;
}

Watchdog::Watchdog(lt::session& ses, std::chrono::seconds every, std::chrono::seconds timeout, int failures)
    : ses(ses), every(every), timeout(timeout), failures(failures) {}

void Watchdog::default_on_wedged() {
  log_line("watchdog: the session is wedged; exiting so the container restarts");
  std::_Exit(1);
}

void Watchdog::run() {
  int missed = 0;
  for (;;) {
    {
      std::unique_lock<std::mutex> l(mu);
      if (cv.wait_for(l, every, [&] { return stopping; })) return;
    }
    bool const ok = probe(ses, pending, pending_mu, std::chrono::duration_cast<std::chrono::milliseconds>(timeout));
    last_ok = ok;
    missed = ok ? 0 : missed + 1;
    if (!ok) log_line("watchdog: the session did not answer in " + std::to_string(timeout.count()) + " s (" +
                      std::to_string(missed) + "/" + std::to_string(failures) + ")");
    if (missed >= failures) {
      if (on_wedged) {
        on_wedged();
        missed = 0;
        continue;
      }
      missed = 0;
    }
  }
}

void Watchdog::stop() {
  {
    std::lock_guard<std::mutex> l(mu);
    stopping = true;
  }
  cv.notify_all();
}

bool Watchdog::healthy() const { return last_ok.load(); }

// ---------------------------------------------------------------- Health

Health::Health(Registry& registry, Watchdog& watchdog) : registry(registry), watchdog(watchdog) {}

bool Health::ok() {
  if (steady_ms() - answered_ms.load() < 1000) return true;
  bool const answered = Watchdog::probe(registry.ses, pending, pending_mu, within);
  if (answered) answered_ms = steady_ms();
  return answered;
}

nlohmann::json Health::snapshot() {
  bool const is_ok = ok();
  int torrents = 0, readers = 0;
  std::int64_t down = 0, up = 0;
  {
    std::lock_guard<std::mutex> l(registry.mu);
    torrents = int(registry.held.size());
    for (auto const& [hash, e] : registry.held) {
      readers += e->readers.load();
      down += e->down_speed;
      up += e->up_speed;
    }
  }
  nlohmann::json j = {{"ok", is_ok},
                      {"torrents", torrents},
                      {"readers", readers},
                      {"down_bytes_per_sec", down},
                      {"up_bytes_per_sec", up}};
  if (extras) {
    auto const more = extras();  // outside Registry::mu: it may take other locks
    if (more.is_object()) j.update(more);
  }
  return j;
}
