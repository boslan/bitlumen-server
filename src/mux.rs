#![forbid(unsafe_code)]

//! Single-port HTTP/HTTPS listener and its connection policy. A viewer is never cut for not reading: every timer
//! below acts only while nothing is being served.
//!
//! | Connection state                              | Rule                                                   | Peers | Client sees                 |
//! |-----------------------------------------------|--------------------------------------------------------|-------|-----------------------------|
//! | accepted: first byte and TLS handshake        | 10 s for both together                                 | all   | closed                      |
//! | h1 waiting for a request head                 | 20 s header-read (hyper), re-armed after each response | all   | closed                      |
//! | h2 preface / protocol detection / no stream   | idle 30 s                                              | all   | closed                      |
//! | request body uploading                        | 60 s without new body bytes while the handler waits    | all   | handler gets a body error   |
//! | handler holding the request, no bytes moving  | none (the handler's own limits: `/stream` 90 s)        | all   | waits                       |
//! | response streaming, waiting on the server,    | none                                                   | all   | stays connected             |
//! |   or held by a client that does not read      |                                                        |       |                             |
//! | idle keep-alive h1 / idle h2 (nothing in      | idle 30 s, counted from when the last tail flushed     | all   | closed; next request        |
//! |   flight, nothing left to flush)              |   (h1 also: 20 s header-read)                          |       |   reconnects                |
//!
//! Admission (decided once, with the global permit, never closing an existing connection; at a cap the new one is
//! refused): 2048 connections; public peers 64 per IPv4 address or IPv6 /64, 256 per /48, 1792 together; each
//! LAN-classified address 256. LAN = loopback, private and link-local, ULA, 100.64/10, and an IPv6 peer in the /64
//! of the server address it reached.
//!
//! Must survive: a TV paused for an hour (h1 Range, h2: the response stays in flight; HLS: the idle connection
//! closes and the next segment opens a new one); a slow torrent giving no bytes for minutes; a held request; a slow
//! but moving upload (each byte restarts its 60 s).
//!
//! Open — not defended, and what it costs:
//! - Connections that hold a response without reading (h1 with a full socket buffer, h2 with a zero window) are never
//!   cut, so about 28 IPv4 addresses × 64 connections (or 7 IPv6 /48s) fill the public pool and deny new public
//!   viewers; LAN viewers keep their 256. Closing it needs a decision not yet made: it trades against playback that
//!   survives a pause of any length.
//! - Held requests (a tokenless `/stream?play` on a known hash waits up to 90 s) cost the same 28 addresses.
//! - A carrier-grade NAT exit outside 100.64/10 is one public peer: its users share 64 connections.

use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::Router;
use hyper::body::Incoming;
use hyper::Request;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto::Builder as AutoConnBuilder;
use hyper_util::service::TowerToHyperService;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio_rustls::TlsAcceptor;
use tower::Service;

mod activity;
mod peer_limit;

#[cfg(test)]
use crate::tls::TlsMaterial;
use crate::tls::{build_rustls_server_config, DynamicCertResolver, TlsError};
use activity::{ActivityLimits, ConnActivity, StallGuardBody, TrackedBody, TrackedIo};
use peer_limit::{ConnEnds, ConnPool, PeerCaps};

const TLS_HANDSHAKE_BYTE: u8 = 0x16;
/// First byte and TLS handshake together.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_CONCURRENT_CONNECTIONS: usize = 2048;
/// See the policy table above.
const PEER_CAPS: PeerCaps = PeerCaps {
    total: MAX_CONCURRENT_CONNECTIONS,
    per_peer: 64,
    per_v6_site: 256,
    public_total: MAX_CONCURRENT_CONNECTIONS - 256,
    per_lan_addr: 256,
};
/// HTTP/1: the whole request head must arrive within this; hyper re-arms it after each response, so it is also the
/// keep-alive idle limit. It never runs while a response body is streaming or a handler is still holding the request.
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(20);
const CONN_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const BODY_STALL_TIMEOUT: Duration = Duration::from_secs(60);
const H2_KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(30);
const H2_KEEP_ALIVE_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Copy)]
struct ConnTimeouts {
    handshake: Duration,
    header_read: Duration,
    activity: ActivityLimits,
}

const CONN_TIMEOUTS: ConnTimeouts = ConnTimeouts {
    handshake: HANDSHAKE_TIMEOUT,
    header_read: HEADER_READ_TIMEOUT,
    activity: ActivityLimits {
        idle: CONN_IDLE_TIMEOUT,
        body_stall: BODY_STALL_TIMEOUT,
    },
};

fn conn_builder(timeouts: &ConnTimeouts) -> AutoConnBuilder<TokioExecutor> {
    let mut builder = AutoConnBuilder::new(TokioExecutor::new());
    builder
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(timeouts.header_read);
    builder
        .http2()
        .timer(TokioTimer::new())
        .keep_alive_interval(H2_KEEP_ALIVE_INTERVAL)
        .keep_alive_timeout(H2_KEEP_ALIVE_TIMEOUT);
    builder
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct PeerAddr(pub(crate) SocketAddr);

#[derive(Debug, Clone, Copy)]
pub(crate) struct LocalAddr(pub(crate) SocketAddr);

#[derive(Debug, Clone, Copy)]
pub(crate) struct IsTls(pub(crate) bool);

pub(crate) struct MuxHandle {
    pub(crate) port: u16,
    resolver: Arc<DynamicCertResolver>,
    shutdown_tx: watch::Sender<bool>,
}

impl MuxHandle {
    pub(crate) fn has_tls(&self) -> bool {
        self.resolver.has_cert()
    }

    pub(crate) fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }
}

pub(crate) async fn bind_tcp_listener(
    bind_addr: SocketAddr,
) -> Result<(TcpListener, u16), TlsError> {
    let listener = TcpListener::bind(bind_addr)
        .await
        .map_err(|e| TlsError(format!("bind {bind_addr}: {e}")))?;
    let bound_port = listener
        .local_addr()
        .map_err(|e| TlsError(format!("local_addr: {e}")))?
        .port();
    Ok((listener, bound_port))
}

pub(crate) fn spawn_mux_on_listener(
    listener: TcpListener,
    bound_port: u16,
    router: Router,
    resolver: Arc<DynamicCertResolver>,
) -> Result<MuxHandle, TlsError> {
    let server_config = build_rustls_server_config(resolver.clone())?;
    let tls_acceptor = TlsAcceptor::from(server_config);

    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let task_shutdown_tx = shutdown_tx.clone();
    let pool = ConnPool::new(PEER_CAPS);
    let resolver_loop = resolver.clone();

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                accepted = listener.accept() => {
                    let Ok((stream, peer_addr)) = accepted else {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    };
                    let _ = stream.set_nodelay(true);
                    let local_sock_addr = stream
                        .local_addr()
                        .unwrap_or_else(|_| SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0));
                    let ends = ConnEnds { peer: peer_addr.ip(), local: local_sock_addr.ip() };
                    let Some(slot) = pool.admit(ends) else {
                        drop(stream);
                        continue;
                    };
                    let activity = ConnActivity::new();
                    let ctx = ConnCtx {
                        peer_addr,
                        local_addr: local_sock_addr,
                        router: router.clone(),
                        tls_acceptor: tls_acceptor.clone(),
                        resolver: resolver_loop.clone(),
                        activity,
                    };
                    let mut conn_shutdown = task_shutdown_tx.subscribe();
                    tokio::spawn(async move {
                        let _slot = slot;
                        tokio::select! {
                            _ = handle_connection(stream, ctx) => {}
                            _ = conn_shutdown.changed() => {}
                        }
                    });
                }
            }
        }
    });

    Ok(MuxHandle {
        port: bound_port,
        resolver,
        shutdown_tx,
    })
}

#[cfg(test)]
async fn start_mux_listener(
    bind_addr: SocketAddr,
    router: Router,
    initial_cert: Option<&TlsMaterial>,
) -> Result<MuxHandle, TlsError> {
    let resolver = Arc::new(DynamicCertResolver::new(initial_cert)?);
    let (listener, bound_port) = bind_tcp_listener(bind_addr).await?;
    spawn_mux_on_listener(listener, bound_port, router, resolver)
}

struct ConnCtx {
    peer_addr: SocketAddr,
    local_addr: SocketAddr,
    router: Router,
    tls_acceptor: TlsAcceptor,
    resolver: Arc<DynamicCertResolver>,
    activity: Arc<ConnActivity>,
}

async fn handle_connection(stream: TcpStream, ctx: ConnCtx) {
    handle_connection_with_timeouts(stream, ctx, CONN_TIMEOUTS).await;
}

async fn handle_connection_with_timeouts(stream: TcpStream, ctx: ConnCtx, timeouts: ConnTimeouts) {
    let handshake_deadline = tokio::time::Instant::now() + timeouts.handshake;
    let ConnCtx {
        peer_addr,
        local_addr,
        router,
        tls_acceptor,
        resolver,
        activity,
    } = ctx;
    let mut first = [0u8; 1];
    let peeked = tokio::time::timeout_at(handshake_deadline, stream.peek(&mut first)).await;
    let Ok(Ok(n)) = peeked else {
        return;
    };
    if n == 0 {
        return;
    }

    let is_tls = first[0] == TLS_HANDSHAKE_BYTE;
    let svc_activity = activity.clone();
    let body_stall = timeouts.activity.body_stall;
    let svc = TowerToHyperService::new(tower::service_fn(move |mut req: Request<Incoming>| {
        let in_flight = svc_activity.request_started();
        req.extensions_mut().insert(PeerAddr(peer_addr));
        req.extensions_mut().insert(LocalAddr(local_addr));
        req.extensions_mut().insert(IsTls(is_tls));
        let mut app = router.clone();
        let req = req.map(|b| Body::new(StallGuardBody::new(b, body_stall)));
        async move {
            let res = app.call(req).await?;
            Ok::<_, std::convert::Infallible>(
                res.map(|b| Body::new(TrackedBody::new(b, in_flight))),
            )
        }
    }));

    let builder = conn_builder(&timeouts);
    if is_tls {
        if !resolver.has_cert() {
            return;
        }
        let Ok(Ok(tls_stream)) =
            tokio::time::timeout_at(handshake_deadline, tls_acceptor.accept(stream)).await
        else {
            return;
        };
        let io = TokioIo::new(TrackedIo::new(tls_stream, activity.clone()));
        let conn = builder.serve_connection_with_upgrades(io, svc);
        serve_while_active(conn, &activity, timeouts.activity).await;
    } else {
        let io = TokioIo::new(TrackedIo::new(stream, activity.clone()));
        let conn = builder.serve_connection_with_upgrades(io, svc);
        serve_while_active(conn, &activity, timeouts.activity).await;
    }
}

/// Drops the connection once it has had nothing in flight and nothing to flush for `limits.idle`.
async fn serve_while_active<F: std::future::Future>(
    conn: F,
    activity: &ConnActivity,
    limits: ActivityLimits,
) {
    tokio::select! {
        _ = conn => {}
        _ = activity.watch(limits) => {}
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use axum::routing::{get, post};
    use rcgen::{generate_simple_self_signed, CertifiedKey as RcgenCert};

    #[tokio::test]
    async fn single_port_mux_serves_both_http_and_rustls_https() {
        crate::config::install_ring_crypto_provider();
        let RcgenCert { cert, key_pair } =
            generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let cert_pem = cert.pem();
        let mat = TlsMaterial {
            cert_pem: cert_pem.clone(),
            key_pem: key_pair.serialize_pem(),
        };

        let app = Router::new().route("/echo", get(|| async { "bitlumen-ok" }));
        let mux = start_mux_listener("127.0.0.1:0".parse().unwrap(), app, Some(&mat))
            .await
            .unwrap();
        assert!(mux.has_tls());

        let http_client = reqwest::Client::builder().build().unwrap();
        let http_body = http_client
            .get(format!("http://127.0.0.1:{}/echo", mux.port))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(http_body, "bitlumen-ok");

        let req_cert = reqwest::Certificate::from_pem(cert_pem.as_bytes()).unwrap();
        let https_client = reqwest::Client::builder()
            .add_root_certificate(req_cert)
            .build()
            .unwrap();
        let https_body = https_client
            .get(format!("https://localhost:{}/echo", mux.port))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(https_body, "bitlumen-ok");

        mux.shutdown();
    }

    struct ChanStream(tokio::sync::mpsc::Receiver<Result<bytes::Bytes, std::io::Error>>);

    impl futures_core::Stream for ChanStream {
        type Item = Result<bytes::Bytes, std::io::Error>;
        fn poll_next(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Self::Item>> {
            self.0.poll_recv(cx)
        }
    }

    /// A response body that never ends, for a client that stops reading.
    struct Endless;

    impl futures_core::Stream for Endless {
        type Item = Result<bytes::Bytes, std::io::Error>;
        fn poll_next(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Self::Item>> {
            std::task::Poll::Ready(Some(Ok(bytes::Bytes::from_static(&[b'x'; 64 * 1024]))))
        }
    }

    async fn upload_len(body: Body) -> String {
        match axum::body::to_bytes(body, 1 << 20).await {
            Ok(b) => b.len().to_string(),
            Err(_) => "stalled".to_string(),
        }
    }

    async fn spawn_test_server(timeouts: ConnTimeouts) -> SocketAddr {
        crate::config::install_ring_crypto_provider();
        let resolver = Arc::new(DynamicCertResolver::new(None).unwrap());
        let tls_acceptor = TlsAcceptor::from(build_rustls_server_config(resolver.clone()).unwrap());
        let router = Router::new()
            .route("/echo", get(|| async { "ok" }))
            .route("/", get(|| async { "root" }))
            .route("/endless", get(|| async { Body::from_stream(Endless) }))
            .route("/upload", post(upload_len))
            .route(
                "/hold",
                get(|| async {
                    tokio::time::sleep(Duration::from_millis(1500)).await;
                    "held"
                }),
            )
            .route(
                "/slow-body",
                get(|| async {
                    let (tx, rx) = tokio::sync::mpsc::channel(1);
                    tokio::spawn(async move {
                        for chunk in ["a", "b", "c", "d"] {
                            tokio::time::sleep(Duration::from_millis(400)).await;
                            let _ = tx.send(Ok(bytes::Bytes::from(chunk))).await;
                        }
                    });
                    Body::from_stream(ChanStream(rx))
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, peer_addr)) = listener.accept().await {
                let ctx = ConnCtx {
                    peer_addr,
                    local_addr: addr,
                    router: router.clone(),
                    tls_acceptor: tls_acceptor.clone(),
                    resolver: resolver.clone(),
                    activity: ConnActivity::new(),
                };
                tokio::spawn(handle_connection_with_timeouts(stream, ctx, timeouts));
            }
        });
        addr
    }

    /// Writes `request`, then reads until the server closes; `None` when it is still open after five seconds.
    async fn send_and_read_until_close(addr: SocketAddr, request: &[u8]) -> Option<String> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut client = TcpStream::connect(addr).await.unwrap();
        client.write_all(request).await.unwrap();
        let mut out = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), client.read_to_end(&mut out))
            .await
            .ok()
            .map(|_| String::from_utf8_lossy(&out).into_owned())
    }

    #[tokio::test]
    async fn slow_and_idle_clients_are_cut_but_streams_and_held_requests_are_not() {
        let addr = spawn_test_server(ConnTimeouts {
            handshake: Duration::from_secs(1),
            header_read: Duration::from_millis(500),
            activity: ActivityLimits {
                idle: Duration::from_secs(1),
                body_stall: Duration::from_millis(500),
            },
        })
        .await;

        // A request head that never finishes, and a strict prefix of the h2 preface, are both closed.
        assert!(
            send_and_read_until_close(addr, b"GET /echo HTTP/1.1\r\nHost: x\r\n")
                .await
                .is_some(),
            "stalled request head kept its connection"
        );
        assert!(
            send_and_read_until_close(addr, b"PRI * HT").await.is_some(),
            "stalled h2 preface kept its connection"
        );

        // An idle keep-alive connection is closed after its response.
        let idle = send_and_read_until_close(addr, b"GET /echo HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .expect("idle keep-alive connection kept open");
        assert!(
            idle.starts_with("HTTP/1.1 200") && idle.ends_with("ok"),
            "{idle}"
        );

        // A body streaming for longer than the timers, and a handler holding the request as long, are served whole.
        let streamed = send_and_read_until_close(
            addr,
            b"GET /slow-body HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
        )
        .await
        .expect("slow body not finished");
        assert!(streamed.contains("200 OK"), "{streamed}");
        let body: String = streamed
            .split("\r\n\r\n")
            .nth(1)
            .unwrap_or_default()
            .lines()
            .filter(|l| matches!(*l, "a" | "b" | "c" | "d"))
            .collect();
        assert_eq!(body, "abcd", "{streamed}");
        let held = send_and_read_until_close(
            addr,
            b"GET /hold HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
        )
        .await
        .expect("held request not answered");
        assert!(
            held.starts_with("HTTP/1.1 200") && held.ends_with("held"),
            "{held}"
        );
    }

    const SHORT: ConnTimeouts = ConnTimeouts {
        handshake: Duration::from_secs(1),
        header_read: Duration::from_millis(500),
        activity: ActivityLimits {
            idle: Duration::from_secs(1),
            body_stall: Duration::from_millis(500),
        },
    };

    fn h2_frame(ty: u8, flags: u8, stream: u32, payload: &[u8]) -> Vec<u8> {
        let len = u32::try_from(payload.len()).unwrap().to_be_bytes();
        let mut out = vec![len[1], len[2], len[3], ty, flags];
        out.extend_from_slice(&stream.to_be_bytes());
        out.extend_from_slice(payload);
        out
    }

    /// Reads frames until EOF, acking SETTINGS and PING like a live client; true when a response HEADERS arrived.
    async fn h2_session(mut client: TcpStream) -> bool {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut got_response = false;
        loop {
            let mut head = [0u8; 9];
            if client.read_exact(&mut head).await.is_err() {
                return got_response;
            }
            let len = usize::from(head[0]) << 16 | usize::from(head[1]) << 8 | usize::from(head[2]);
            let mut payload = vec![0u8; len];
            if client.read_exact(&mut payload).await.is_err() {
                return got_response;
            }
            match (head[3], head[4] & 1) {
                (1, _) => got_response = true,
                (4, 0) => client.write_all(&h2_frame(4, 1, 0, &[])).await.unwrap(),
                (6, 0) => client
                    .write_all(&h2_frame(6, 1, 0, &payload))
                    .await
                    .unwrap(),
                _ => {}
            }
        }
    }

    #[tokio::test]
    async fn h2_connection_is_closed_once_no_stream_is_open() {
        use tokio::io::AsyncWriteExt;
        let addr = spawn_test_server(SHORT).await;
        let mut client = TcpStream::connect(addr).await.unwrap();
        let mut hello = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
        hello.extend(h2_frame(4, 0, 0, &[]));
        // GET / over h2c: :method GET, :scheme http, :path /, :authority "x".
        hello.extend(h2_frame(1, 0x5, 1, &[0x82, 0x86, 0x84, 0x41, 0x01, b'x']));
        client.write_all(&hello).await.unwrap();

        // Answer SETTINGS (and pings) like a live client, then stay idle.
        let session = h2_session(client);
        let got_response = tokio::time::timeout(Duration::from_secs(5), session)
            .await
            .expect("idle h2 connection kept open after its only request");
        assert!(got_response);
    }

    #[tokio::test]
    async fn a_viewer_that_stops_reading_stays_connected_past_every_timer() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let addr = spawn_test_server(SHORT).await;
        let mut paused = TcpStream::connect(addr).await.unwrap();
        paused
            .write_all(b"GET /endless HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .unwrap();
        // Past the handshake, header-read, idle and body-stall limits in SHORT, several times over.
        tokio::time::sleep(Duration::from_secs(3)).await;

        // Still streaming: far more than any socket buffer holds arrives after the pause.
        let mut buf = vec![0u8; 256 * 1024];
        let mut total = 0usize;
        let resumed = tokio::time::timeout(Duration::from_secs(10), async {
            while total < 64 * 1024 * 1024 {
                let n = paused.read(&mut buf).await.unwrap();
                assert!(n > 0, "paused viewer was disconnected after {total} bytes");
                total += n;
            }
        })
        .await;
        assert!(resumed.is_ok(), "paused viewer got only {total} bytes");
    }

    #[tokio::test]
    async fn a_stalled_upload_is_failed_but_a_dribbling_one_completes() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let addr = spawn_test_server(SHORT).await;
        let head =
            b"POST /upload HTTP/1.1\r\nHost: x\r\nContent-Length: 10\r\nConnection: close\r\n\r\n";

        let stalled = send_and_read_until_close(addr, &[&head[..], b"a"].concat())
            .await
            .expect("stalled upload kept its connection");
        assert!(stalled.ends_with("stalled"), "{stalled}");

        let mut dribble = TcpStream::connect(addr).await.unwrap();
        dribble.write_all(head).await.unwrap();
        for _ in 0..10 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            dribble.write_all(b"z").await.unwrap();
        }
        let mut out = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), dribble.read_to_end(&mut out))
            .await
            .unwrap()
            .unwrap();
        let out = String::from_utf8_lossy(&out);
        assert!(
            out.starts_with("HTTP/1.1 200") && out.ends_with("10"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn stalled_tls_client_times_out_during_handshake() {
        use tokio::io::AsyncWriteExt;

        crate::config::install_ring_crypto_provider();
        let RcgenCert { cert, key_pair } =
            generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let mat = TlsMaterial {
            cert_pem: cert.pem(),
            key_pem: key_pair.serialize_pem(),
        };
        let resolver = Arc::new(DynamicCertResolver::new(Some(&mat)).unwrap());
        let tls_acceptor = TlsAcceptor::from(build_rustls_server_config(resolver.clone()).unwrap());

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut client = TcpStream::connect(addr).await.unwrap();
        let (server_stream, peer) = listener.accept().await.unwrap();

        // Send only the TLS handshake record byte so peek() succeeds but accept() stalls.
        client.write_all(&[TLS_HANDSHAKE_BYTE]).await.unwrap();
        client.flush().await.unwrap();

        let started = tokio::time::Instant::now();
        let ctx = ConnCtx {
            peer_addr: peer,
            local_addr: addr,
            router: Router::new(),
            tls_acceptor,
            resolver,
            activity: ConnActivity::new(),
        };
        let timeouts = ConnTimeouts {
            handshake: Duration::from_millis(50),
            ..CONN_TIMEOUTS
        };
        handle_connection_with_timeouts(server_stream, ctx, timeouts).await;
        assert!(started.elapsed() < Duration::from_secs(1));
    }
}
