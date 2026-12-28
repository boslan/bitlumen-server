// The alert thread (plan §6 B6): wait_for_alert(500 ms), pop_alerts, every
// handler in registration order. A handler that throws is logged and the loop
// goes on: one bad alert must not stop verified pieces from waking readers.
#include "alerts.hpp"

#include "util.hpp"

#include <chrono>
#include <exception>

Alerts::Alerts(lt::session& ses) : ses(ses) {}
void Alerts::add_handler(std::function<void(lt::alert*)> h) { handlers.push_back(std::move(h)); }

void Alerts::run() {
  std::vector<lt::alert*> batch;
  while (!stopping.load()) {
    ses.wait_for_alert(std::chrono::milliseconds(500));
    // The pointers stay valid until the next pop_alerts on this thread.
    ses.pop_alerts(&batch);
    for (auto* a : batch) {
      for (auto const& h : handlers) {
        try {
          h(a);
        } catch (std::exception const& e) {
          log_line(std::string("alerts: handler failed on ") + a->what() + ": " + e.what());
        } catch (...) {
          log_line(std::string("alerts: handler failed on ") + a->what());
        }
      }
    }
  }
}

void Alerts::stop() { stopping = true; }
