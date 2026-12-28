// The session plugin that feeds Sources (package D; plan §1.1): on_add_peer
// for the class of every offer (tracker-class offers pending until the
// tracker_reply_alert names their URL), new_connection → a peer_plugin for
// connected / incoming (listen port from the extension handshake) / closed
// bytes, tracker_reply/error alerts for per-URL ok/failed, torrent_removed for
// the fold of a dropped torrent, and a 1 s torrent tick for open connections'
// bytes.
//
// Attribution of tracker peers is exact because torrent::tracker_response
// (libtorrent 2.0.15 torrent.cpp:3744-3755) runs its add_peer loop over
// peers4/peers6 and then emplaces tracker_reply_alert, and
// alert_manager::emplace_alert → maybe_notify calls plugin::on_alert
// synchronously on that same (network) thread: nothing else runs between the
// loop and the alert. Verified on the 2.0.15 source. Two edges: hostname peers
// (non-compact `peers`, resolved asynchronously) land in the next reply of any
// tracker of that torrent; an alert dropped by a full queue (alert_queue_size
// 100000) skips on_alert, so its peers too ride into the next reply.
//
// NETWORK-THREAD RULES: every hook here runs on libtorrent's network thread
// (plugin::on_alert included). Write into Sources under Sources::mu and return.
// No torrent_handle/session call (self-deadlock), no condition wait, never
// Registry::mu. The torrent is identified by hold_of(userdata) (util.hpp).
// The plugin's own small mutexes (handle → torrent map, pending offers) are
// leaves: never held while Sources is called.
// implemented_features() returns plugin::alert_feature, and the session's
// alert mask must include alert_category::tracker (main.cpp sets it).
#pragma once

#include "sources.hpp"

#include <libtorrent/extensions.hpp>

#include <memory>

std::shared_ptr<lt::plugin> make_sources_plugin(Sources&);
