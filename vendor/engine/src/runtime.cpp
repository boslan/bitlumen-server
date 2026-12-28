#include "runtime.hpp"

#include "lt_plugin.hpp"
#include "memstore.hpp"

#include <libtorrent/alert_types.hpp>
#include <libtorrent/session_params.hpp>
#include <libtorrent/settings_pack.hpp>
#include <libtorrent/version.hpp>

#include <nlohmann/json.hpp>

#if defined(__ANDROID__)
#include <android/api-level.h>
#include <dlfcn.h>
#elif defined(__GLIBC__)
#include <malloc.h>
#elif defined(__APPLE__)
#include <malloc/malloc.h>
#elif defined(_WIN32)
#include <malloc.h>
#endif

#include <cstdint>
#include <filesystem>
#include <set>
#include <string>
#include <utility>
#include <variant>
#include <vector>

std::string format_listen_interfaces(std::string const& peer_listen, int peer_port) {
  std::string out;
  std::string const suffix = ":" + std::to_string(peer_port);
  std::size_t start = 0;
  while (start <= peer_listen.size()) {
    std::size_t const comma = peer_listen.find(',', start);
    std::string tok = comma == std::string::npos ? peer_listen.substr(start) : peer_listen.substr(start, comma - start);
    auto const first = tok.find_first_not_of(" \t\r\n");
    if (first != std::string::npos) {
      auto const last = tok.find_last_not_of(" \t\r\n");
      tok = tok.substr(first, last - first + 1);
      auto const bracket = tok.rfind(']');
      bool const has_port = bracket != std::string::npos ? tok.find(':', bracket) != std::string::npos
                                                         : tok.find(':') != std::string::npos;
      if (!out.empty()) out += ',';
      out += has_port ? tok : (tok + suffix);
    }
    if (comma == std::string::npos) break;
    start = comma + 1;
  }
  return out.empty() ? ("0.0.0.0" + suffix) : out;
}

namespace {

// ------------------------------------------------------------ settings table
//
// Every setting that is not libtorrent's default, with the reason that set it.
// Do not change a row without measuring its effect on real swarms.

using Value = std::variant<int, bool, std::string>;
struct Row {
  int name;  // lt::settings_pack::*
  Value value;
  char const* why;
};

std::vector<Row> settings_table(Config const& cfg) {
  using sp = lt::settings_pack;
  namespace ac = lt::alert_category;
  // ENGINE_DEBUG adds connect: peer connects and disconnects, with reasons, in the log.
  int const alerts = static_cast<int>(static_cast<std::uint32_t>(
      ac::status | ac::error | ac::storage | ac::performance_warning | ac::piece_progress | ac::tracker | ac::peer |
      (env_int("ENGINE_DEBUG", 0) != 0 ? ac::connect : lt::alert_category_t{}) |
      (trace_enabled() ? ac::connect | ac::peer_log | ac::block_progress | ac::torrent_log : lt::alert_category_t{})));
  return {
      // Network.
      {sp::listen_interfaces, format_listen_interfaces(cfg.peer_listen, cfg.peer_port),
       "configured listen interfaces (IPv4 only by default, as ENGINE_PEER_PORT)"},
      {sp::enable_outgoing_utp, cfg.utp || cfg.utp_fallback,
       "spec §3.2: uTP costs streaming 2-5x on a LAN swarm; with patch 4 a dial is TCP and goes uTP only after TCP "
       "failed (§2.4: seeds behind NAT that answer only over UDP) — ENGINE_UTP_FALLBACK, default on"},
      {sp::enable_incoming_utp, cfg.utp, "spec §3.2 (ENGINE_UTP, default off): a peer that dials us falls back to TCP"},
      {sp::enable_dht, cfg.dht, "ENGINE_DHT (the Go engine always runs DHT; tests and e2e turn it off)"},
      {sp::enable_lsd, false, "no LAN discovery on a server"},
      {sp::enable_upnp, cfg.enable_upnp, "port mapping (false by default on server, opt-in via Config)"},
      {sp::enable_natpmp, cfg.enable_natpmp, "port mapping (false by default on server, opt-in via Config)"},
      {sp::connections_limit, cfg.connections,
       "ENGINE_CONNECTIONS (lt-only); per torrent: ENGINE_CONNS_PER_TORRENT in add_torrent_params (Registry)"},
      {sp::connection_speed, cfg.dials_per_sec, "ENGINE_DIALS_PER_SEC, as the Go engine"},
      {sp::peer_connect_timeout, 7, "spec §3.7: a dial that has not answered in 7 s will not; the slot goes to the next"},
      {sp::recv_socket_buffer_size, cfg.recv_socket_buffer_bytes, "explicit SO_RCVBUF for 4K uTP/TCP bursts"},
      {sp::send_socket_buffer_size, cfg.send_socket_buffer_bytes, "explicit SO_SNDBUF"},
      {sp::min_reconnect_time, int(env_int("ENGINE_MIN_RECONNECT_S", 10)),
       "spec §3.9 (ENGINE_MIN_RECONNECT_S): a closed peer waits (failcount+1) x this before a redial — 60 s by default, "
       "a minute of nothing on a one-seeder swarm"},
      // Upload & Download.
      {sp::upload_rate_limit, cfg.upload_bytes_per_sec(), "ENGINE_UPLOAD_KBIT, payload, as the Go engine"},
      {sp::download_rate_limit, cfg.download_bytes_per_sec(), "download rate limit (0 = unlimited)"},
      {sp::rate_limit_ip_overhead, false,
       "spec §3.4: counting the TCP/IP overhead of a gigabit coming in, the upload cap throttled our own requests"},
      // Streaming, not completion.
      {sp::close_redundant_connections, false,
       "spec §3.1: every piece at priority 0 makes a torrent «finished», and a finished torrent drops its seeds"},
      {sp::strict_end_game_mode, false, "spec §3.7: a block late from one peer is asked of another"},
      {sp::request_timeout, 5, "spec §3.7: libtorrent's 60 s holds a piece a reader waits on"},
      {sp::piece_timeout, 5, "spec §3.7: as request_timeout"},
      {sp::whole_pieces_threshold, 2, "spec §3.7: whole pieces only from peers that send one in 2 s (default 20)"},
      // No queueing: every held torrent is active (torrents are added without auto_managed).
      {sp::active_downloads, -1, "plan §3.5: no queue"},
      {sp::active_seeds, -1, "plan §3.5: no queue"},
      {sp::active_limit, -1, "plan §3.5: no queue"},
      // Trackers (plan §1.1).
      {sp::announce_to_all_trackers, true, "every tracker of a tier, as the Go engine's one routine per tracker"},
      {sp::announce_to_all_tiers, true, "every tier, as the Go engine"},
      {sp::min_announce_interval, 60, "contract §3: wait max(interval, 60 s)"},
      {sp::tracker_backoff, 1000, "plan §1.1: first retry of a failing tracker near a minute (Go: 60 s doubling)"},
      {sp::tracker_completion_timeout, 15, "contract §3: per-announce timeout 15 s"},
      {sp::tracker_receive_timeout, 10, "plan §1.1"},
      {sp::stop_tracker_timeout, 5, "contract §3: Stopped with a 5 s timeout"},
      {sp::num_want, 200, "contract §3: numwant 200 (lt sends 200 always; Go 0 above 50 peers)"},
      // Alerts. The dht category is left out (noisy: every DHT request); no dht_bootstrap_alert.
      {sp::alert_mask, alerts,
       "status|error|storage|performance_warning|piece_progress|tracker (sources plugin, re-ask)|peer (bans)"},
      {sp::alert_queue_size, 100000, "a burst of piece alerts must not drop a piece_finished a reader waits on"},
      {sp::tick_interval, cfg.tick_ms > 0 ? cfg.tick_ms : int(env_int("ENGINE_TICK_MS", 500)),
       "spec §2.1 (ENGINE_TICK_MS): the session's clock — request timeouts, unchokes and the deadline picker run on "
       "it; libtorrent's 500 by default, a host bench question"},
      {sp::request_queue_time, int(env_int("ENGINE_REQUEST_QUEUE_S", 1)),
       "spec §2.4 (ENGINE_REQUEST_QUEUE_S): seconds of a peer's rate kept requested. libtorrent's 3 s held a seek "
       "behind the old window: on the host 1 s brought a seek's first byte from +1.4 to -1.2 s against the Go engine "
       "and the tail level with it; the parallel run's throughput with 1 s is not yet measured"},
      // smart_ban, ut_pex, ut_metadata stay in the default plugins; use_parole_mode stays on (plan §1.2).
  };
}

lt::settings_pack make_settings(std::vector<Row> const& rows) {
  lt::settings_pack pack;
  for (auto const& r : rows) {
    if (auto const* i = std::get_if<int>(&r.value)) pack.set_int(r.name, *i);
    else if (auto const* b = std::get_if<bool>(&r.value)) pack.set_bool(r.name, *b);
    else pack.set_str(r.name, std::get<std::string>(r.value));
  }
  return pack;
}

std::string show(Value const& v) {
  if (auto const* i = std::get_if<int>(&v)) return std::to_string(*i);
  if (auto const* b = std::get_if<bool>(&v)) return *b ? "true" : "false";
  return std::get<std::string>(v);
}

void save_dht(lt::session& ses, Persist& persist, Config const& cfg) {
  if (!cfg.dht) return;
  // A synchronous session call: on the tick or main thread, no lock held.
  auto const state = ses.session_state(lt::session::save_dht_state);
  persist.save_dht(lt::write_session_params_buf(state, lt::session::save_dht_state));
}

void purge_allocator_heap() {
#if defined(__ANDROID__)
  // M_PURGE (-101) was added in Android API 29; resolve dynamically so minSdk 24 builds stay compatible.
  if (android_get_device_api_level() >= 29) {
    using MalloptFn = int (*)(int, int);
    static MalloptFn const fn = reinterpret_cast<MalloptFn>(dlsym(RTLD_DEFAULT, "mallopt"));
    if (fn) fn(-101, 0);
  }
#elif defined(__GLIBC__)
  malloc_trim(0);
#elif defined(__APPLE__)
  malloc_zone_pressure_relief(nullptr, 0);
#elif defined(_WIN32)
  _heapmin();
#endif
}

std::vector<std::pair<lt::torrent_handle, std::shared_ptr<MemStorage>>> collect_live_storages(Registry& registry) {
  // Handles copied out under Registry::mu, storages looked up after: one lock at a time.
  auto const handles = registry.handles();
  std::vector<std::pair<lt::torrent_handle, std::shared_ptr<MemStorage>>> live;
  live.reserve(handles.size());
  for (auto const& [hash, h] : handles)
    if (auto ih = sha1_from_hex(hash))
      if (auto st = MemDiskIO::find(*ih)) live.emplace_back(h, std::move(st));
  return live;
}

}  // namespace

EngineRuntime::EngineRuntime(std::shared_ptr<Config const> cfg_in)
    : cfg(std::move(cfg_in)), persist(cfg->data), trackers(cfg->trackers_file) {}

EngineRuntime::~EngineRuntime() { stop(); }

Result<std::unique_ptr<EngineRuntime>> EngineRuntime::start(std::shared_ptr<Config const> cfg_in, RuntimeOptions opts) {
  if (!cfg_in) return Result<std::unique_ptr<EngineRuntime>>::fail(500, "missing config");

#ifdef __GLIBC__
  // Piece buffers (256 KiB–16 MiB) are mmapped and so given back when freed.
  // glibc's threshold is dynamic: after the first frees it climbs to 32 MiB,
  // buffers land in the heap, and a drained engine kept 1.2 GiB of RSS with
  // no payload held (2026-10-23, swarm drop test). A fixed threshold also
  // stops the climb.
  mallopt(M_MMAP_THRESHOLD, 128 * 1024);
#endif

  if (cfg_in->persist_records) {
    std::error_code ec;
    std::filesystem::create_directories(cfg_in->records_dir(), ec);
    if (ec) {
      return Result<std::unique_ptr<EngineRuntime>>::fail(
          500, "cannot create " + cfg_in->records_dir() + ": " + ec.message());
    }
  }

  std::unique_ptr<EngineRuntime> rt(new EngineRuntime(std::move(cfg_in)));
  Config const& cfg = *rt->cfg;
  if (cfg.persist_records) rt->persist.prune(unix_now());

  // ---- session
  auto const rows = settings_table(cfg);
  for (auto const& r : rows)
    log_debug(std::string("setting ") + lt::name_for_setting(r.name) + "=" + show(r.value) + " — " + r.why);
  lt::session_params params(make_settings(rows));  // default plugins: ut_metadata, ut_pex, smart_ban
  if (cfg.dht) {
    auto const buf = rt->persist.load_dht();
    if (!buf.empty()) {
      try {
        auto saved = lt::read_session_params(lt::span<char const>(buf.data(), std::ptrdiff_t(buf.size())),
                                             lt::session::save_dht_state);
        params.dht_state = std::move(saved.dht_state);
      } catch (std::exception const& e) {
        log_line(std::string("engine: DHT state unreadable, starting cold: ") + e.what());
      }
    }
  }
  // Leave headroom above cfg.mem_total so Evictor::tick can free verified pieces before write backpressure stalls peers.
  std::int64_t const hard_cap = Config::hard_cap_for(cfg.mem_total);
  MemDiskIO::set_limits(cfg.mem_per_torrent, cfg.readahead, hard_cap);
  MemDiskIO::set_soft_keep_head(cfg.soft_keep_head);
  int const hash_threads = cfg.hash_threads;
  params.disk_io_constructor = [hash_threads, stopping = rt->stopping](lt::io_context& ioc, lt::settings_interface const&,
                                                                       lt::counters&) {
    return std::unique_ptr<lt::disk_interface>(new MemDiskIO(ioc, hash_threads, stopping));
  };
  params.extensions.push_back(make_sources_plugin(rt->sources));
  rt->ses = std::make_unique<lt::session>(std::move(params));

  // ---- objects
  rt->registry = std::make_unique<Registry>(*rt->ses, rt->persist, cfg, system_now(), rt->stopping);
  rt->announce = std::make_unique<Announce>(rt->trackers, *rt->registry);
  rt->evictor = std::make_unique<Evictor>(cfg, rt->stopping);
  rt->watchdog = std::make_unique<Watchdog>(*rt->ses);
  if (opts.on_wedged) rt->watchdog->on_wedged = std::move(opts.on_wedged);
  rt->health = std::make_unique<Health>(*rt->registry, *rt->watchdog);

  EngineRuntime* self = rt.get();
  rt->registry->make_hold = [self](std::string const& hash, std::vector<std::string> const& own) {
    return self->sources.hold(hash, own);
  };
  rt->registry->trackers_for = [self](std::vector<std::string> const& own, bool known_private) {
    return self->trackers.for_torrent(own, known_private);
  };
  rt->registry->on_phase.push_back([self](Entry& e, Phase p) { self->announce->on_phase(e, p); });
  rt->registry->on_phase.push_back([self](Entry& e, Phase p) {
    if (p == Phase::Added) {
      std::vector<std::string> own;
      std::uint64_t hold = 0;
      {
        std::lock_guard<std::mutex> l(self->registry->mu);
        own = e.own_trackers;
        hold = e.source_hold;
      }
      self->sources.set_own(hold, own);
    } else if (p == Phase::Dropping) {
      // A magnet dropped before metadata counts as private (contract §3).
      bool is_public = false;
      std::uint64_t hold = 0;
      {
        std::lock_guard<std::mutex> l(self->registry->mu);
        is_public = e.ti && !e.known_private;
        hold = e.source_hold;
      }
      auto const urls = self->trackers.urls();
      self->sources.drop(hold, is_public, std::set<std::string>(urls.begin(), urls.end()));
    }
  });
  rt->health->extras = [self] {
    return nlohmann::json{{"payload_bytes", MemDiskIO::payload_bytes()},
                          {"evicted", self->evictor->evicted.load()},
                          {"perf_warnings", self->perf_warnings.load()},
                          {"file_errors", self->file_errors.load()},
                          {"upload_kbit", self->registry->upload_kbit.load(std::memory_order_relaxed)}};
  };

  // ---- alert thread: MemDiskIO first (verified pieces wake readers), then the registry, then announce.
  rt->alerts = std::make_unique<Alerts>(*rt->ses);
  rt->alerts->add_handler(&MemDiskIO::on_alert);
  rt->alerts->add_handler([self](lt::alert* a) { self->registry->on_alert(a); });
  rt->alerts->add_handler([self](lt::alert* a) { self->announce->on_alert(a); });
  if (trace_enabled())
    rt->alerts->add_handler([](lt::alert* a) {
      int const t = a->type();
      if (t == lt::peer_log_alert::alert_type || t == lt::block_finished_alert::alert_type ||
          t == lt::block_downloading_alert::alert_type || t == lt::piece_finished_alert::alert_type ||
          t == lt::metadata_received_alert::alert_type || t == lt::tracker_reply_alert::alert_type ||
          t == lt::dht_reply_alert::alert_type || t == lt::peer_connect_alert::alert_type ||
          t == lt::peer_disconnected_alert::alert_type || t == lt::add_torrent_alert::alert_type ||
          t == lt::peer_unsnubbed_alert::alert_type || t == lt::incoming_connection_alert::alert_type ||
          t == lt::torrent_log_alert::alert_type)
        log_line("trace " + std::to_string(trace_ms(a->timestamp())) + " " + a->what() + " " + a->message());
    });
  rt->alerts->add_handler([self](lt::alert* a) {
    if (lt::alert_cast<lt::performance_alert>(a)) {
      ++self->perf_warnings;
      log_line("perf: " + a->message());
    } else if (lt::alert_cast<lt::file_error_alert>(a)) {
      ++self->file_errors;
      log_line("file error: " + a->message());
    } else if (lt::alert_cast<lt::torrent_error_alert>(a)) {
      // A torrent libtorrent stopped (a hybrid's v1 and v2 hashes disagreeing,
      // patch 9): its readers wait, the rest go on.
      log_line("torrent error: " + a->message());
    } else if (lt::alert_cast<lt::peer_ban_alert>(a)) {
      log_debug("ban: " + a->message());
    } else if (lt::alert_cast<lt::peer_disconnected_alert>(a) || lt::alert_cast<lt::peer_connect_alert>(a)) {
      log_debug("peer: " + a->message());
    } else if (lt::alert_cast<lt::listen_failed_alert>(a) || lt::alert_cast<lt::listen_succeeded_alert>(a)) {
      log_line("peers: " + a->message());
    }
  });

  // ---- tick hooks (1 s, in order)
  rt->tick = std::make_unique<Tick>(*rt->ses);
  rt->tick->add_hook([self] { self->registry->lifetimes(); });
  rt->tick->add_hook([self] {
    auto const live = collect_live_storages(*self->registry);
    self->evictor->tick(live);
    if (MemDiskIO::has_waiters()) self->registry->drop_oldest_idle(2);
  });
  rt->tick->add_hook([self] { self->announce->tick(); });
  rt->tick->add_hook([self, n = std::int64_t(0)]() mutable {
    ++n;
    if (n % 3600 == 0 && self->cfg->persist_records) self->persist.prune(unix_now());  // hourly record prune
    if (n % 600 == 0) save_dht(*self->ses, self->persist, *self->cfg);                 // DHT table every 10 min
  });

  // ---- start
  if (opts.restore_records && cfg.persist_records) rt->registry->restore();
  rt->alerts_thread = std::thread([self] { self->alerts->run(); });
  rt->tick_thread = std::thread([self] { self->tick->run(); });
  rt->watchdog_thread = std::thread([self] { self->watchdog->run(); });

  return Result<std::unique_ptr<EngineRuntime>>::success(std::move(rt));
}

void EngineRuntime::begin_stop() {
  stopping->store(true, std::memory_order_relaxed);
  if (registry) registry->cv.notify_all();
  MemDiskIO::notify_all_waiters();
}

void EngineRuntime::stop() {
  if (stopped.exchange(true)) return;
  begin_stop();
  if (tick) tick->stop();
  if (tick_thread.joinable()) tick_thread.join();
  if (watchdog) watchdog->stop();
  if (watchdog_thread.joinable()) watchdog_thread.join();
  if (ses) save_dht(*ses, persist, *cfg);
  if (alerts) alerts->stop();
  if (alerts_thread.joinable()) alerts_thread.join();
  if (ses) {
    lt::session_proxy proxy = ses->abort();
    ses.reset();
    // proxy's destructor waits for the network thread to finish.
  }
}

void EngineRuntime::trim_memory(TrimMode mode) {
  if (::is_stopping(stopping) || stopped.load()) return;
  switch (mode) {
    case TrimMode::HeapOnly:
      purge_allocator_heap();
      return;
    case TrimMode::EvictToLimit:
      if (registry && evictor) {
        auto const live = collect_live_storages(*registry);
        evictor->tick(live);
      }
      purge_allocator_heap();
      return;
    case TrimMode::EvictPieces:
      if (registry && evictor) {
        auto const live = collect_live_storages(*registry);
        evictor->trim(live);
      }
      purge_allocator_heap();
      return;
    case TrimMode::DropIdleAndEvict:
      if (registry) registry->drop_idle_now();
      if (registry && evictor) {
        auto const live = collect_live_storages(*registry);
        evictor->trim(live);
      }
      purge_allocator_heap();
      return;
  }
}
