// The held torrents (plan §6 B4, B6): add / upload / add_back / restore / rem,
// metadata waits, the status cache from state_update_alert, lifetimes, records.
// The Go engine's engine.go and stream.go (sample) carried over; the lock rules
// are in registry.hpp — Registry::mu is never held across a session or handle
// call, and never together with another engine lock (Persist's included).
#include "registry.hpp"

#include "link.hpp"
#include "persist.hpp"
#include "status.hpp"

#include <libtorrent/alert_types.hpp>
#include <libtorrent/error_code.hpp>
#include <libtorrent/settings_pack.hpp>
#include <libtorrent/torrent_flags.hpp>

#include <algorithm>
#include <thread>

namespace {

using steady = std::chrono::steady_clock;

// How long an add waits for the same hash to finish a remove or another add
// (the Go engine's closingWait), and after how long a remove whose alert never
// came stops blocking adds.
constexpr auto kClosingWait = std::chrono::seconds(10);
constexpr auto kRemovingStale = std::chrono::seconds(30);
// rem waits this long for torrent_removed_alert.
constexpr auto kRemWait = std::chrono::seconds(5);

void merge_urls(std::vector<std::string>& into, std::vector<std::string> const& more) {
  for (auto const& u : more)
    if (!u.empty() && std::find(into.begin(), into.end(), u) == into.end()) into.push_back(u);
}

std::vector<std::string> urls_of(lt::torrent_info const& ti) {
  std::vector<std::string> out;
  for (auto const& ae : ti.trackers())
    if (!ae.url.empty() && std::find(out.begin(), out.end(), ae.url) == out.end()) out.push_back(ae.url);
  return out;
}

// .torrent bytes → torrent_info; the Go engine's specOf errors.
Result<std::shared_ptr<lt::torrent_info>> torrent_of(std::string const& bytes) {
  using R = Result<std::shared_ptr<lt::torrent_info>>;
  if (bytes.empty()) return R::fail(400, "not a torrent file: empty");
  lt::error_code ec;
  auto ti = std::make_shared<lt::torrent_info>(lt::span<char const>(bytes.data(), std::ptrdiff_t(bytes.size())), ec,
                                               lt::from_span);
  if (ec) return R::fail(400, "not a torrent file: " + ec.message());
  if (!ti->info_hashes().has_v1()) return R::fail(400, "a BitTorrent v2-only torrent is not supported");
  return R::success(std::move(ti));
}

}  // namespace

// ---------------------------------------------------------------- pure helpers

void update_speed(Entry& e, std::int64_t total_down, std::int64_t total_up, steady::time_point at) {
  if (e.base_down >= 0 && total_down >= e.base_down && total_up >= e.base_up && at > e.base_at) {
    double const secs = std::chrono::duration<double>(at - e.base_at).count();
    e.down_speed = std::int64_t(double(total_down - e.base_down) / secs);
    e.up_speed = std::int64_t(double(total_up - e.base_up) / secs);
  } else if (e.base_down >= 0 && at > e.base_at) {
    e.down_speed = e.up_speed = 0;  // counters went backwards: a new baseline
  }
  e.base_down = total_down;
  e.base_up = total_up;
  e.base_at = at;
}

std::string drop_reason(bool has_info, std::int64_t since, int readers, std::int64_t last_use, std::int64_t now,
                        std::int64_t idle_s) {
  if (!has_info) return now - since >= kNoInfoDropS ? "no metadata" : "";
  if (readers == 0 && now - last_use >= idle_s) return "idle";
  return "";
}

// ---------------------------------------------------------------- Registry

struct Registry::AddSpec {
  lt::add_torrent_params atp;  // from a magnet, or atp.ti from a .torrent
  std::string hash;            // lowercase v1 hex
  std::vector<std::string> own;
  Record rec;  // saved on a fresh add; rec.added != 0 only from Restore (kept)
};

Registry::Registry(lt::session& ses, Persist& persist, Config const& cfg, NowFn now,
                   std::shared_ptr<std::atomic<bool> const> stopping_in)
    : ses(ses), persist(persist), cfg(cfg), conns_per_torrent(cfg.conns_per_torrent), idle_min(cfg.idle_min),
      upload_kbit(cfg.upload_kbit), now(std::move(now)), stopping(std::move(stopping_in)) {}

int Registry::set_upload_kbit(int kbit) {
  kbit = std::max(0, kbit);
  std::lock_guard<std::mutex> l(limits_mu_);
  lt::settings_pack pack;
  pack.set_int(lt::settings_pack::upload_rate_limit, Config::upload_bytes_per_sec_for(kbit));
  ses.apply_settings(pack);
  return upload_kbit.exchange(kbit, std::memory_order_relaxed);
}

void Registry::run_hooks(Entry& e, Phase p) {
  for (auto const& hook : on_phase) {
    try {
      hook(e, p);
    } catch (std::exception const& ex) {
      log_line("registry: phase hook failed for " + e.hash + ": " + ex.what());
    }
  }
}

Result<std::shared_ptr<Entry>> Registry::add(std::string const& link, std::string const& title) {
  using R = Result<std::shared_ptr<Entry>>;
  auto parsed = parse_link(link);
  if (!parsed.ok()) return R::fail(parsed.http, parsed.error);
  AddSpec spec;
  spec.atp = std::move(parsed.value);
  spec.hash = hex(spec.atp.info_hashes.v1);
  std::vector<std::string> magnet_trackers;
  merge_urls(magnet_trackers, spec.atp.trackers);

  // A record that kept its .torrent brings the torrent back from it, the
  // magnet's trackers merged (engine.go Add): bitlumen adds back by bare hash.
  if (cfg.persist_records) {
    if (auto kept = persist.load(spec.hash); kept && !kept->torrent.empty()) {
      if (auto ti = torrent_of(kept->torrent); ti.ok()) {
        spec.own = urls_of(*ti.value);
        merge_urls(spec.own, magnet_trackers);
        spec.rec.title = title.empty() ? ti.value->name() : title;
        spec.rec.torrent = kept->torrent;
        spec.atp = lt::add_torrent_params{};
        spec.atp.ti = std::move(ti.value);
        return add_spec(std::move(spec));
      }
    }
  }
  spec.own = magnet_trackers;
  spec.rec.title = title.empty() ? spec.atp.name : title;
  spec.rec.magnet = magnet_of(spec.hash, spec.atp.name, spec.own);
  return add_spec(std::move(spec));
}

Result<std::shared_ptr<Entry>> Registry::upload(std::string const& torrent_bytes, std::string const& title) {
  using R = Result<std::shared_ptr<Entry>>;
  auto ti = torrent_of(torrent_bytes);
  if (!ti.ok()) return R::fail(ti.http, ti.error);
  AddSpec spec;
  spec.hash = hex(ti.value->info_hashes().v1);
  spec.own = urls_of(*ti.value);
  spec.rec.title = title.empty() ? ti.value->name() : title;
  spec.rec.torrent = torrent_bytes;
  spec.atp.ti = std::move(ti.value);
  return add_spec(std::move(spec));
}

// A record → its add: from the kept .torrent, else its magnet (engine.go addRecord).
static Result<lt::add_torrent_params> params_of(Record const& rec, std::vector<std::string>& own) {
  using R = Result<lt::add_torrent_params>;
  if (!rec.torrent.empty()) {
    auto ti = torrent_of(rec.torrent);
    if (!ti.ok()) return R::fail(ti.http, ti.error);
    own = urls_of(*ti.value);
    lt::add_torrent_params atp;
    atp.ti = std::move(ti.value);
    return R::success(std::move(atp));
  }
  auto atp = parse_link(rec.magnet);
  if (atp.ok()) {
    own.clear();
    merge_urls(own, atp.value.trackers);
  }
  return atp;
}

Result<std::shared_ptr<Entry>> Registry::add_back(std::string const& hash_in) {
  using R = Result<std::shared_ptr<Entry>>;
  std::string const hash = lower(hash_in);
  if (!is_hex40(hash)) return R::fail(400, kErrBadLink);
  Record rec;
  if (cfg.persist_records) {
    if (auto kept = persist.load(hash)) rec = *kept;
  }
  if (rec.hash.empty()) {
    rec.hash = hash;
    rec.magnet = "magnet:?xt=urn:btih:" + hash;
  }
  // Added back now, so stamped now (stream.go addBack); only Restore keeps the recorded time.
  rec.added = rec.dropped = 0;
  AddSpec spec;
  auto atp = params_of(rec, spec.own);
  if (!atp.ok()) return R::fail(atp.http, atp.error);
  spec.atp = std::move(atp.value);
  spec.hash = hash;
  spec.rec = std::move(rec);
  return add_spec(std::move(spec));
}

void Registry::restore() {
  if (!cfg.persist_records) return;
  int restored = 0;
  for (auto& rec : persist.held(unix_seconds(now()))) {
    AddSpec spec;
    auto atp = params_of(rec, spec.own);
    auto const ih = atp.ok() ? (atp.value.ti ? atp.value.ti->info_hashes() : atp.value.info_hashes) : lt::info_hash_t{};
    if (!atp.ok() || !ih.has_v1() || hex(ih.v1) != rec.hash) {
      log_line("registry: not restored " + rec.hash + ": " + (atp.ok() ? "hash mismatch" : atp.error));
      continue;
    }
    spec.atp = std::move(atp.value);
    spec.hash = rec.hash;
    spec.rec = std::move(rec);
    auto r = add_spec(std::move(spec));
    if (r.ok()) ++restored;
    else log_line("registry: not restored: " + r.error);
  }
  log_line("registry: restored " + std::to_string(restored) + " torrents");
}

Result<std::shared_ptr<Entry>> Registry::add_spec(AddSpec spec) {
  using R = Result<std::shared_ptr<Entry>>;
  std::int64_t const now_s = unix_seconds(now());
  if (spec.atp.ti && spec.atp.info_hashes.v1.is_all_zeros()) spec.atp.info_hashes = spec.atp.ti->info_hashes();

  std::shared_ptr<Entry> held_entry;
  bool needs_metadata = false;
  {
    std::unique_lock<std::mutex> l(mu);
    if (!wait_clear(l, spec.hash, std::chrono::duration_cast<std::chrono::milliseconds>(kClosingWait)))
      return R::fail(500, "the same torrent is still being removed");
    if (auto it = held.find(spec.hash); it != held.end()) {
      // A held hash: a new add, so a new time (as TorrServer stamps every add);
      // the title of the first add wins; the link's trackers are merged.
      held_entry = it->second;
      held_entry->stamped = now_s;
      held_entry->last_use = now_s;
      merge_urls(held_entry->own_trackers, spec.own);
      needs_metadata = !held_entry->ti && spec.atp.ti;
    } else {
      adding.insert(spec.hash);
    }
  }

  if (held_entry) {
    // A file for a torrent held by magnet: keep the better record (engine.go addOnce).
    if (cfg.persist_records && !spec.rec.torrent.empty()) {
      if (auto old = persist.load(spec.hash); old && old->torrent.empty()) {
        Record rec = spec.rec;
        rec.hash = spec.hash;
        rec.added = old->added;
        rec.dropped = 0;
        if (auto s = persist.save(rec); !s.ok()) log_line("registry: record not saved " + spec.hash + ": " + s.error);
      }
    }
    // The library takes the info of a held magnet from the uploaded file;
    // metadata_received_alert sets ti (async; no lock held).
    if (needs_metadata) {
      auto const section = spec.atp.ti->info_section();
      held_entry->h.set_metadata(section);
    }
    run_hooks(*held_entry, Phase::Added);
    return R::success(held_entry);
  }

  // A fresh add. The trackers the torrent starts with: own ∪ defaults (D), own first.
  bool const known_private = spec.atp.ti && spec.atp.ti->priv();
  lt::add_torrent_params& atp = spec.atp;
  if (atp.ti) {
    auto ti = std::make_shared<lt::torrent_info>(*atp.ti);
    ti->clear_trackers();  // the list below is the whole list
    atp.ti = std::move(ti);
  }
  atp.trackers = trackers_for ? trackers_for(spec.own, known_private) : spec.own;
  atp.tracker_tiers.clear();
  for (auto const& u : atp.trackers)
    atp.tracker_tiers.push_back(std::find(spec.own.begin(), spec.own.end(), u) != spec.own.end() ? 0 : 1);
  atp.flags &= ~(lt::torrent_flags::auto_managed | lt::torrent_flags::paused);
  atp.flags |= lt::torrent_flags::default_dont_download | lt::torrent_flags::duplicate_is_error;
  atp.max_connections = conns_per_torrent.load(std::memory_order_relaxed);
  atp.save_path = cfg.data;
  std::uint64_t const hold = make_hold ? make_hold(spec.hash, spec.own) : 0;
  atp.userdata = hold_userdata(hold);

  // Synchronous add, no lock held. A duplicate is the same hash still leaving
  // the session after a remove: retried until kClosingWait.
  lt::torrent_handle h;
  lt::error_code ec;
  auto const until = steady::now() + kClosingWait;
  for (;;) {
    ec.clear();
    h = ses.add_torrent(atp, ec);
    if (ec != lt::errors::duplicate_torrent || steady::now() >= until || is_stopping()) break;
    std::this_thread::sleep_for(std::chrono::milliseconds(100));
  }
  if (ec || !h.is_valid()) {
    {
      std::lock_guard<std::mutex> l(mu);
      adding.erase(spec.hash);
    }
    cv.notify_all();
    if (hold) {
      // The hold was taken for this add: fold it (Sources) as a torrent that never was.
      Entry gone;
      gone.hash = spec.hash;
      gone.title = spec.rec.title;
      gone.own_trackers = spec.own;
      gone.source_hold = hold;
      gone.removed = true;
      run_hooks(gone, Phase::Dropping);
    }
    if (ec == lt::errors::duplicate_torrent) return R::fail(500, "the same torrent is still being removed");
    return R::fail(500, ec ? ec.message() : "torrent not added");
  }

  auto e = std::make_shared<Entry>();
  e->hash = spec.hash;
  e->title = spec.rec.title;
  e->added = spec.rec.added ? spec.rec.added : now_s;
  e->stamped = e->added;
  e->since = now_s;
  e->last_use = now_s;
  e->own_trackers = spec.own;
  e->from_this_process = true;
  e->h = h;
  e->ti = atp.ti;  // the object the torrent itself holds; never mutated after this
  if (e->ti) e->order = ordered_files(e->ti->files());
  e->known_private = known_private;
  e->source_hold = hold;
  {
    // In the map from here; `adding` stays until the record and the hooks are
    // done, so a rem of this hash waits for them (the Go engine's addMu).
    std::lock_guard<std::mutex> l(mu);
    held[spec.hash] = e;
  }
  cv.notify_all();

  if (cfg.persist_records) {
    Record rec = spec.rec;
    rec.hash = spec.hash;
    rec.added = e->added;
    rec.dropped = 0;
    if (auto s = persist.save(rec); !s.ok()) log_line("registry: record not saved " + spec.hash + ": " + s.error);
  }
  log_line("added " + spec.hash + " «" + e->title + "»" + (e->ti ? " file" : ""));

  run_hooks(*e, Phase::Added);
  if (e->ti) {
    run_hooks(*e, Phase::Metadata);  // no metadata_received_alert comes for a torrent added with its info
  } else {
    // A metadata_received_alert handled before the entry was in the map found
    // nothing: ask once (sync, no lock held).
    std::shared_ptr<lt::torrent_info const> ti;
    try {
      ti = h.torrent_file();
    } catch (std::exception const&) {
    }
    if (ti && ti->is_valid()) {
      auto order = ordered_files(ti->files());
      bool set = false;
      {
        std::lock_guard<std::mutex> l(mu);
        if (!e->ti) {
          e->ti = ti;
          e->known_private = ti->priv();
          e->order = std::move(order);
          set = true;
        }
      }
      if (set) {
        cv.notify_all();
        run_hooks(*e, Phase::Metadata);
      }
    }
  }
  {
    std::lock_guard<std::mutex> l(mu);
    adding.erase(spec.hash);
  }
  cv.notify_all();
  return R::success(e);
}

// With mu held through `l`: waits on cv until no add and no remove of `hash`
// is in flight. False on timeout or shutdown; mu is held again on return.
bool Registry::wait_clear(std::unique_lock<std::mutex>& l, std::string const& hash, std::chrono::milliseconds timeout) {
  auto const until = steady::now() + timeout;
  auto busy = [&] {
    if (adding.count(hash)) return true;
    auto it = removing.find(hash);
    if (it == removing.end()) return false;
    if (steady::now() - it->second > kRemovingStale) {
      removing.erase(it);  // the alert never came (an invalid handle, a session going down)
      return false;
    }
    return true;
  };
  bool clear = true;
  while (busy()) {
    if (is_stopping() || steady::now() >= until) {
      clear = false;
      break;
    }
    cv.wait_for(l, std::chrono::milliseconds(250));
  }
  return clear;
}

std::shared_ptr<Entry> Registry::find(std::string const& hash) {
  std::string const key = lower(hash);
  std::lock_guard<std::mutex> l(mu);
  auto it = held.find(key);
  return it == held.end() ? nullptr : it->second;
}

std::vector<std::shared_ptr<Entry>> Registry::list() {
  std::lock_guard<std::mutex> l(mu);
  std::vector<std::shared_ptr<Entry>> out;
  out.reserve(held.size());
  for (auto const& [hash, e] : held) out.push_back(e);
  std::sort(out.begin(), out.end(), [](auto const& a, auto const& b) {
    if (a->stamped != b->stamped) return a->stamped > b->stamped;
    return a->title > b->title;
  });
  return out;
}

bool Registry::wait_metadata(std::shared_ptr<Entry> const& e, std::chrono::milliseconds timeout,
                             std::function<bool()> const& cancelled) {
  if (!e) return false;
  auto const until = steady::now() + timeout;
  bool got = false;
  for (;;) {
    {
      std::unique_lock<std::mutex> l(mu);
      auto const left = until - steady::now();
      if (left > steady::duration::zero())
        cv.wait_for(l, std::min<steady::duration>(left, std::chrono::milliseconds(250)),
                    [&] { return e->ti != nullptr || e->removed; });
      got = e->ti != nullptr;
      if (got || e->removed) break;
    }
    // Outside mu: the caller's check may touch its own locks.
    if (is_stopping() || steady::now() >= until || (cancelled && cancelled())) break;
  }
  touch(e);
  return got;
}

void Registry::touch(std::shared_ptr<Entry> const& e) {
  if (e) e->last_use = unix_seconds(now());
}

void Registry::rem(std::string const& hash_in) {
  std::string const hash = lower(hash_in);
  if (!is_hex40(hash)) return;
  std::shared_ptr<Entry> e;
  {
    std::unique_lock<std::mutex> l(mu);
    // An add of this hash in flight finishes first, so its record and entry go too.
    auto const until = steady::now() + kClosingWait;
    while (adding.count(hash) && steady::now() < until && !is_stopping())
      cv.wait_for(l, std::chrono::milliseconds(250));
    if (auto it = held.find(hash); it != held.end()) {
      e = it->second;
      held.erase(it);
      e->removed = true;
      if (e->h.is_valid()) removing[hash] = steady::now();
    }
  }
  cv.notify_all();
  if (cfg.persist_records) persist.del(hash);  // rem forgets it, held or not (engine.go Remove)
  if (!e) return;
  run_hooks(*e, Phase::Dropping);
  if (e->h.is_valid()) ses.remove_torrent(e->h);
  log_line("dropped " + hash + " why=removed");
  std::unique_lock<std::mutex> l(mu);
  cv.wait_for(l, kRemWait, [&] { return !removing.count(hash); });
}

void Registry::forget(std::shared_ptr<Entry> const& e, bool keep_record) {
  // e has already left the map (under mu, by the caller).
  if (keep_record && cfg.persist_records) {
    // Kept for a comeback (KeepDropped): dropped = now.
    bool readded = false;
    {
      std::lock_guard<std::mutex> l(mu);
      readded = held.count(e->hash) != 0;
    }
    if (!readded) {
      if (auto rec = persist.load(e->hash)) {
        rec->dropped = unix_seconds(now());
        if (auto s = persist.save(*rec); !s.ok())
          log_line("registry: record not marked dropped " + e->hash + ": " + s.error);
      }
    }
  }
  run_hooks(*e, Phase::Dropping);
  if (e->h.is_valid()) ses.remove_torrent(e->h);
}

void Registry::drop(std::shared_ptr<Entry> const& e, std::string const& reason) {
  if (!e) return;
  {
    std::lock_guard<std::mutex> l(mu);
    auto it = held.find(e->hash);
    if (it == held.end() || it->second != e) return;  // already gone
    held.erase(it);
    e->removed = true;
    if (e->h.is_valid()) removing[e->hash] = steady::now();
  }
  cv.notify_all();
  forget(e, true);
  log_line("dropped " + e->hash + " why=" + reason);
}

void Registry::lifetimes() {
  if (cfg.disable_idle_drop) return;
  std::int64_t const now_s = unix_seconds(now());
  std::int64_t const idle_s = std::int64_t(idle_min.load(std::memory_order_relaxed)) * 60;
  std::vector<std::pair<std::shared_ptr<Entry>, std::string>> drops;
  {
    std::lock_guard<std::mutex> l(mu);
    for (auto it = held.begin(); it != held.end();) {
      auto const& e = it->second;
      std::string why = drop_reason(e->ti != nullptr, e->since, e->readers.load(), e->last_use.load(), now_s, idle_s);
      if (why.empty()) {
        ++it;
        continue;
      }
      e->removed = true;
      if (e->h.is_valid()) removing[e->hash] = steady::now();
      drops.emplace_back(e, std::move(why));
      it = held.erase(it);
    }
  }
  if (drops.empty()) return;
  cv.notify_all();
  for (auto const& [e, why] : drops) {
    forget(e, true);
    log_line("dropped " + e->hash + " why=" + why);
  }
}

void Registry::drop_idle_now() {
  std::vector<std::shared_ptr<Entry>> drops;
  {
    std::lock_guard<std::mutex> l(mu);
    for (auto it = held.begin(); it != held.end();) {
      auto const& e = it->second;
      if (e->readers.load(std::memory_order_relaxed) != 0) {
        ++it;
        continue;
      }
      e->removed = true;
      if (e->h.is_valid()) removing[e->hash] = steady::now();
      drops.push_back(e);
      it = held.erase(it);
    }
  }
  if (drops.empty()) return;
  cv.notify_all();
  for (auto const& e : drops) {
    forget(e, true);
    log_line("dropped " + e->hash + " why=trim_memory");
  }
}

std::size_t Registry::drop_oldest_idle(std::size_t max_count) {
  if (max_count == 0) return 0;
  std::vector<std::shared_ptr<Entry>> drops;
  {
    std::lock_guard<std::mutex> l(mu);
    std::vector<std::shared_ptr<Entry>> candidates;
    for (auto const& [hash, e] : held) {
      if (!e->removed && e->readers.load(std::memory_order_relaxed) == 0) candidates.push_back(e);
    }
    std::sort(candidates.begin(), candidates.end(), [](auto const& a, auto const& b) {
      auto const la = a->last_use.load(std::memory_order_relaxed);
      auto const lb = b->last_use.load(std::memory_order_relaxed);
      if (la != lb) return la < lb;
      return a->hash < b->hash;
    });
    if (candidates.size() > max_count) candidates.resize(max_count);
    for (auto const& e : candidates) {
      e->removed = true;
      if (e->h.is_valid()) removing[e->hash] = steady::now();
      held.erase(e->hash);
      drops.push_back(e);
    }
  }
  if (drops.empty()) return 0;
  cv.notify_all();
  for (auto const& e : drops) {
    forget(e, true);
    log_line("dropped " + e->hash + " why=mem_pressure");
  }
  return drops.size();
}

void Registry::on_alert(lt::alert* a) {
  if (auto* m = lt::alert_cast<lt::metadata_received_alert>(a)) {
    // One synchronous call per torrent, on the alert thread, no lock held.
    std::shared_ptr<lt::torrent_info const> ti;
    try {
      ti = m->handle.torrent_file();
    } catch (std::exception const&) {
      return;  // removed meanwhile
    }
    if (!ti || !ti->is_valid()) return;
    auto order = ordered_files(ti->files());  // outside mu: a big pack sorts slowly
    std::shared_ptr<Entry> e;
    {
      std::lock_guard<std::mutex> l(mu);
      for (auto const& [hash, x] : held)
        if (x->h == m->handle) {
          if (!x->ti) {
            x->ti = ti;
            x->known_private = ti->priv();
            x->order = std::move(order);
            e = x;
          }
          break;
        }
    }
    if (!e) return;
    cv.notify_all();
    run_hooks(*e, Phase::Metadata);
    return;
  }
  if (auto* u = lt::alert_cast<lt::state_update_alert>(a)) {
    auto const at = steady::now();
    std::lock_guard<std::mutex> l(mu);
    std::vector<std::pair<lt::torrent_handle, Entry*>> by_handle;
    by_handle.reserve(held.size());
    for (auto const& [hash, e] : held) by_handle.emplace_back(e->h, e.get());
    std::vector<bool> seen(by_handle.size(), false);
    for (auto const& st : u->status) {
      for (std::size_t i = 0; i < by_handle.size(); ++i) {
        if (by_handle[i].first != st.handle) continue;
        Entry& e = *by_handle[i].second;
        e.snap = st;
        update_speed(e, st.total_download, st.total_upload, at);
        seen[i] = true;
        break;
      }
    }
    // post_torrent_updates reports only torrents whose status changed: one
    // left out moved no bytes this second.
    for (std::size_t i = 0; i < by_handle.size(); ++i)
      if (!seen[i]) {
        // Counters unchanged: the baseline moves to now, so the next report
        // is one second's bytes over one second, not over the quiet spell.
        Entry& e = *by_handle[i].second;
        e.down_speed = e.up_speed = 0;
        if (e.base_down >= 0) e.base_at = at;
      }
    return;
  }
  auto count_piece = [&](lt::torrent_handle const& h, bool good) {
    std::lock_guard<std::mutex> l(mu);
    for (auto const& [hash, e] : held)
      if (e->h == h) {
        ++(good ? e->dirtied_good : e->dirtied_bad);
        return;
      }
  };
  if (auto* p = lt::alert_cast<lt::piece_finished_alert>(a)) return count_piece(p->handle, true);
  if (auto* f = lt::alert_cast<lt::hash_failed_alert>(a)) return count_piece(f->handle, false);
  if (auto* r = lt::alert_cast<lt::torrent_removed_alert>(a)) {
    auto const& ih = r->info_hashes;
    std::string const hash = hex(ih.has_v1() ? ih.v1 : ih.get_best());
    {
      std::lock_guard<std::mutex> l(mu);
      removing.erase(hash);
    }
    cv.notify_all();
  }
}

int Registry::readers() {
  std::lock_guard<std::mutex> l(mu);
  int n = 0;
  for (auto const& [hash, e] : held) n += e->readers.load();
  return n;
}

std::vector<std::pair<std::string, lt::torrent_handle>> Registry::handles() {
  std::lock_guard<std::mutex> l(mu);
  std::vector<std::pair<std::string, lt::torrent_handle>> out;
  out.reserve(held.size());
  for (auto const& [hash, e] : held) out.emplace_back(hash, e->h);
  return out;
}
