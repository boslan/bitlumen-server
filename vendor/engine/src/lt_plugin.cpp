// The sources plugin (package D; plan §6 D3). Every hook runs on libtorrent's
// network thread: see the rules in lt_plugin.hpp.
#include "lt_plugin.hpp"

#include <libtorrent/alert_types.hpp>
#include <libtorrent/bdecode.hpp>
#include <libtorrent/peer_connection.hpp>
#include <libtorrent/peer_connection_handle.hpp>
#include <libtorrent/peer_info.hpp>
#include <libtorrent/socket_io.hpp>
#include <libtorrent/torrent_handle.hpp>

#include <map>
#include <mutex>
#include <string>
#include <utility>
#include <vector>

namespace {

std::string host_port(lt::address const& a, int port) {
  lt::tcp::endpoint const ep(a, std::uint16_t(port));
  return lt::print_endpoint(ep);
}

// One connection of a held torrent. Outgoing: timed at its BitTorrent
// handshake by the address it was dialled at. Incoming: known by the port it
// listens on, which its extension handshake gives (the connection's own port
// is an ephemeral one no tracker would name), and timed there (sources.go:161).
// Its bytes are noted at close, only for a connection that completed the
// handshake (Go's PeerConnClosedStats: a refused dial is no connection).
struct PeerPlugin final : lt::peer_plugin {
  PeerPlugin(Sources& s, std::uint64_t hold, lt::peer_connection_handle const& pc)
      : sources(s), hold(hold), pc(pc), incoming(!pc.is_outgoing()), addr(lt::print_endpoint(pc.remote())) {}
  ~PeerPlugin() override { finish(false); }

  bool on_handshake(lt::span<char const>) override {
    std::string at;
    {
      std::lock_guard<std::mutex> l(mu);
      if (handshaken) return true;
      handshaken = true;
      if (incoming) return true;
      at = addr;
    }
    sources.connected(hold, at);
    return true;
  }

  bool on_extension_handshake(lt::bdecode_node const& msg) override {
    if (!incoming) return true;
    auto const port = msg.dict_find_int_value("p", 0);
    if (port <= 0 || port > 65535) return true;
    std::string named;
    {
      std::lock_guard<std::mutex> l(mu);
      if (named_port) return true;
      named_port = true;
      addr = host_port(pc.remote().address(), int(port));
      named = addr;
    }
    sources.offered(hold, kSourceIncoming, named);
    sources.connected(hold, named);
    return true;
  }

  void on_disconnect(lt::error_code const&) override { finish(true); }

  // The connection's payload bytes so far (network thread: the tick).
  bool live(std::string* at, std::int64_t* bytes) {
    {
      std::lock_guard<std::mutex> l(mu);
      if (!handshaken || done) return false;
      *at = addr;
    }
    auto const c = pc.native_handle();
    if (!c) return false;
    *bytes = c->statistics().total_payload_download();
    return true;
  }

  // Payload bytes, not anacrolix's «useful» bytes: redundant blocks are not
  // tracked per peer, so only_bytes may overcount by them (README).
  void finish(bool alive) {
    std::string at;
    {
      std::lock_guard<std::mutex> l(mu);
      if (done) return;
      done = true;
      if (!handshaken) return;
      at = addr;
    }
    std::int64_t bytes = 0;
    if (alive)
      if (auto const c = pc.native_handle()) bytes = c->statistics().total_payload_download();
    sources.closed(hold, at, bytes);
  }

  Sources& sources;
  std::uint64_t const hold;
  lt::peer_connection_handle pc;
  bool const incoming;
  std::mutex mu;  // leaf: addr and the flags (the destructor may run off the network thread)
  std::string addr;
  bool handshaken = false, named_port = false, done = false;
};

struct TorrentPlugin final : lt::torrent_plugin {
  TorrentPlugin(Sources& s, std::uint64_t hold) : sources(s), hold(hold) {}
  // Backstop for torrent_removed_alert: the torrent object is gone, so are
  // its connections. Sources::removed is idempotent.
  ~TorrentPlugin() override { sources.removed(hold); }

  void on_add_peer(lt::tcp::endpoint const& ep, lt::peer_source_flags_t src, lt::add_peer_flags_t) override {
    if (ep.port() == 0) return;  // the Go announcer skips port-0 peers
    if (src & lt::peer_info::tracker) {
      std::lock_guard<std::mutex> l(mu);
      pending.push_back(lt::print_endpoint(ep));
    } else if (src & lt::peer_info::dht) {
      sources.offered(hold, kSourceDHT, lt::print_endpoint(ep));
    } else if (src & lt::peer_info::pex) {
      sources.offered(hold, kSourcePEX, lt::print_endpoint(ep));
    }
    // lsd, resume_data: not counted (sourceOf in sources.go); incoming peers
    // are noted at their extension handshake.
  }

  std::shared_ptr<lt::peer_plugin> new_connection(lt::peer_connection_handle const& pc) override {
    auto p = std::make_shared<PeerPlugin>(sources, hold, pc);
    std::lock_guard<std::mutex> l(mu);
    peers.push_back(p);
    return p;
  }

  void tick() override {
    std::vector<std::shared_ptr<PeerPlugin>> live;
    {
      std::lock_guard<std::mutex> l(mu);
      for (auto it = peers.begin(); it != peers.end();) {
        if (auto p = it->lock()) {
          live.push_back(std::move(p));
          ++it;
        } else {
          it = peers.erase(it);
        }
      }
    }
    std::map<std::string, std::int64_t> bytes;
    for (auto const& p : live) {
      std::string at;
      std::int64_t n = 0;
      if (p->live(&at, &n)) bytes[at] += n;
    }
    if (bytes.empty() && !reported) return;
    reported = !bytes.empty();
    sources.live_bytes(hold, std::move(bytes));
  }

  std::vector<std::string> take_pending() {
    std::lock_guard<std::mutex> l(mu);
    return std::exchange(pending, {});
  }

  Sources& sources;
  std::uint64_t const hold;
  std::mutex mu;  // leaf
  std::vector<std::string> pending;  // tracker-class offers since the last tracker reply
  std::vector<std::weak_ptr<PeerPlugin>> peers;
  bool reported = false;  // tick thread only
};

struct SourcesPlugin final : lt::plugin {
  explicit SourcesPlugin(Sources& s) : sources(s) {}

  lt::feature_flags_t implemented_features() override { return lt::plugin::alert_feature; }

  std::shared_ptr<lt::torrent_plugin> new_torrent(lt::torrent_handle const& h, lt::client_data_t userdata) override {
    auto const hold = hold_of(userdata);
    if (!hold) return {};  // not ours (a test's bare add)
    sources.attach(hold);
    auto t = std::make_shared<TorrentPlugin>(sources, hold);
    std::lock_guard<std::mutex> l(mu);
    torrents[h] = t;
    return t;
  }

  void on_alert(lt::alert const* a) override {
    if (auto const r = lt::alert_cast<lt::tracker_reply_alert>(a)) {
      if (auto t = find(r->handle)) sources.from_tracker(t->hold, r->tracker_url(), t->take_pending(), true, {});
    } else if (auto const e = lt::alert_cast<lt::tracker_error_alert>(a)) {
      // error_message() is only the tracker's own "failure reason"; a
      // timeout, refusal or DNS failure has none, and last_error must not
      // read as no error.
      std::string why = e->error_message();
      if (why.empty()) why = e->error.message();
      if (auto t = find(e->handle)) sources.from_tracker(t->hold, e->tracker_url(), {}, false, why);
    } else if (auto const rm = lt::alert_cast<lt::torrent_removed_alert>(a)) {
      auto const hold = hold_of(rm->userdata);
      {
        std::lock_guard<std::mutex> l(mu);
        torrents.erase(rm->handle);
        for (auto it = torrents.begin(); it != torrents.end();)
          it = it->second.expired() ? torrents.erase(it) : std::next(it);
      }
      if (hold) sources.removed(hold);
    }
  }

  std::shared_ptr<TorrentPlugin> find(lt::torrent_handle const& h) {
    std::lock_guard<std::mutex> l(mu);
    auto it = torrents.find(h);
    return it == torrents.end() ? nullptr : it->second.lock();
  }

  Sources& sources;
  std::mutex mu;  // leaf: on_alert may be posted from more than one thread
  std::map<lt::torrent_handle, std::weak_ptr<TorrentPlugin>> torrents;  // operator< is a weak_ptr owner_before: no round trip
};

}  // namespace

std::shared_ptr<lt::plugin> make_sources_plugin(Sources& s) { return std::make_shared<SourcesPlugin>(s); }
