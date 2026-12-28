// Metadata peek plugin (patch 8). new_torrent and the hook run on libtorrent's
// network thread: see the rules in metadata_peek.hpp.
#include "metadata_peek.hpp"

#include <libtorrent/torrent.hpp>
#include <libtorrent/torrent_handle.hpp>

#include <utility>

namespace {

// One torrent object's tie to the store. The torrent's hook holds the only
// reference, so this ends with the torrent object and drops its record.
struct Tie {
  Tie(std::shared_ptr<MetadataPeekStore> s, lt::info_hash_t ih, std::uint64_t owner)
      : store(std::move(s)), ih(ih), owner(owner) {}
  ~Tie() { store->drop(ih, owner); }  // may run off the network thread: the store's mutex covers it
  Tie(Tie const&) = delete;
  Tie& operator=(Tie const&) = delete;

  std::shared_ptr<MetadataPeekStore> const store;
  lt::info_hash_t const ih;
  std::uint64_t const owner;
};

struct PeekPlugin final : lt::plugin {
  PeekPlugin(std::shared_ptr<MetadataPeekStore> s, int pieces) : store(std::move(s)), pieces(pieces) {}

  std::shared_ptr<lt::torrent_plugin> new_torrent(lt::torrent_handle const& h, lt::client_data_t) override {
    auto const t = h.native_handle();  // a lock of the handle's weak_ptr: no round trip
    if (!t || t->valid_metadata()) return {};
    auto tie = std::make_shared<Tie>(store, t->info_hash(), ++next_owner);
    t->set_metadata_peek_hook([tie](int piece, int total_size, lt::span<char const> bytes) {
      tie->store->note(tie->ih, tie->owner, piece, total_size, bytes);
    });
    if (pieces > 0) t->set_metadata_peek(pieces);
    return {};
  }

  std::shared_ptr<MetadataPeekStore> const store;
  int const pieces;
  std::uint64_t next_owner = 0;  // network thread only
};

}  // namespace

std::optional<PeekRecord> MetadataPeekStore::get(lt::info_hash_t const& ih) const {
  std::lock_guard<std::mutex> l(mu);
  auto const it = entries.find(ih);
  if (it == entries.end()) return std::nullopt;
  return it->second.rec;
}

std::optional<PeekRecord> MetadataPeekStore::take(lt::info_hash_t const& ih) {
  std::lock_guard<std::mutex> l(mu);
  auto it = entries.find(ih);
  if (it == entries.end()) return std::nullopt;
  auto rec = std::move(it->second.rec);
  entries.erase(it);
  return rec;
}

void MetadataPeekStore::note(lt::info_hash_t const& ih, std::uint64_t owner, int piece, int total_size,
                             lt::span<char const> bytes) {
  std::lock_guard<std::mutex> l(mu);
  auto& e = entries[ih];
  if (e.owner != owner) e = Entry{owner, {}};  // a new torrent object of the same hash
  e.rec.total_size = total_size;
  e.rec.data_bytes += std::int64_t(bytes.size());
  e.rec.pieces.insert_or_assign(piece, std::string(bytes.data(), std::size_t(bytes.size())));
}

void MetadataPeekStore::drop(lt::info_hash_t const& ih, std::uint64_t owner) {
  std::lock_guard<std::mutex> l(mu);
  auto const it = entries.find(ih);
  if (it != entries.end() && it->second.owner == owner) entries.erase(it);
}

std::shared_ptr<lt::plugin> make_metadata_peek_plugin(std::shared_ptr<MetadataPeekStore> store, int peek_pieces) {
  return std::make_shared<PeekPlugin>(std::move(store), peek_pieces);
}
