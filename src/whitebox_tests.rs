#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use axum::body::Body;
    use axum::extract::State;
    use axum::http::header::{ACCEPT_RANGES, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, RANGE};
    use axum::http::{HeaderMap, Method, StatusCode};
    use axum::response::Response;
    use axum::routing::get;
    use axum::Router;
    use ring::digest;
    use serde_json::{json, Value};

    use crate::config::AppConfig;
    use crate::db::BitlumenDb;
    use crate::decoder::{resolve_media_binary, MediaDecoder, MediaDecoderOpts};
    use crate::ffi::{Engine, EngineConfig};
    use crate::http_torrents::{TorrentManager, TorrentMeta};
    use crate::net_guard::{NetGuard, OriginKey};
    use crate::search::SearchService;
    use crate::tls::DynamicCertResolver;
    use crate::{start_server, AppState};

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("bitlumen-wb-{label}-{nanos}"));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn ephemeral_port() -> u16 {
        let sock = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        sock.local_addr().expect("local addr").port()
    }

    fn base_test_config(dir: &Path) -> AppConfig {
        AppConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
            data_dir: dir.to_path_buf(),
            db_path: dir.join("bitlumen.db"),
            engine_mem_total_mb: 32,
            engine_peer_port: ephemeral_port(),
            coordinator_url: None,
            direct_domain: "direct.test.invalid".to_string(),
            ..AppConfig::default()
        }
    }

    fn build_synthetic_single_file_torrent(file_name: &str, size: usize) -> (Vec<u8>, String) {
        let piece_len = 16384usize;
        let num_pieces = size.max(1).div_ceil(piece_len);
        let pieces_len = num_pieces * 20;
        let info_dict = format!(
            "d6:lengthi{size}e4:name{}:{file_name}12:piece lengthi{piece_len}e6:pieces{pieces_len}:",
            file_name.len()
        );
        let mut info_bytes = info_dict.into_bytes();
        info_bytes.resize(info_bytes.len() + pieces_len, 0u8);
        info_bytes.push(b'e');

        let hash_digest = digest::digest(&digest::SHA1_FOR_LEGACY_USE_ONLY, &info_bytes);
        let mut hash_hex = String::with_capacity(40);
        for b in hash_digest.as_ref() {
            use std::fmt::Write as _;
            let _ = write!(&mut hash_hex, "{b:02x}");
        }

        let announce = "http://127.0.0.1:9/ann";
        let mut torrent = format!("d8:announce{}:{announce}4:info", announce.len()).into_bytes();
        torrent.extend_from_slice(&info_bytes);
        torrent.push(b'e');
        (torrent, hash_hex)
    }

    #[tokio::test]
    async fn ssrf_net_guard_blocks_metadata_and_redirects() {
        let dir = unique_temp_dir("ssrf");
        let cfg = base_test_config(&dir);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let r_port = listener.local_addr().expect("addr").port();
        let redirect_app = Router::new()
            .route(
                "/to-imds",
                get(|| async {
                    (
                        StatusCode::FOUND,
                        [(
                            axum::http::header::LOCATION,
                            "http://169.254.169.254/latest/meta-data/",
                        )],
                        "",
                    )
                }),
            )
            .route(
                "/loop",
                get(|| async {
                    (
                        StatusCode::FOUND,
                        [(axum::http::header::LOCATION, "/loop")],
                        "",
                    )
                }),
            );
        let r_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, redirect_app).await;
        });

        let guard = NetGuard::new().expect("NetGuard");
        assert!(guard
            .fetch_torrent_or_magnet(&format!("http://127.0.0.1:{r_port}/to-imds"))
            .await
            .is_err());
        assert!(guard
            .fetch_torrent_or_magnet("http://169.254.169.254/latest/meta-data/")
            .await
            .is_err());
        assert!(guard
            .fetch_torrent_or_magnet("http://[fd00:ec2::254]/latest/meta-data/")
            .await
            .is_err());
        assert!(guard
            .fetch_torrent_or_magnet("http://[::ffff:169.254.169.254]/latest/meta-data/")
            .await
            .is_err());

        let allowed = vec![OriginKey::parse_str(&format!("http://127.0.0.1:{r_port}")).unwrap()];
        let imds_redirect = guard
            .fetch_indexer_response(
                &format!("http://127.0.0.1:{r_port}/to-imds"),
                Duration::from_secs(3),
                &allowed,
            )
            .await;
        assert!(imds_redirect.is_err(), "redirect to IMDS must be blocked");

        let hop_err = guard
            .fetch_indexer_response(
                &format!("http://127.0.0.1:{r_port}/loop"),
                Duration::from_secs(3),
                &allowed,
            )
            .await;
        assert!(hop_err.is_err(), "redirect loop must stop at <= 6 hops");

        let srv = start_server(&cfg).await.expect("start_server");
        let client = reqwest::Client::new();
        let res = client
            .post(format!("http://127.0.0.1:{}/torrents", srv.port))
            .json(&json!({ "action": "add", "link": "http://169.254.169.254/a.torrent" }))
            .send()
            .await
            .expect("post /torrents");
        assert_eq!(res.status(), StatusCode::NOT_FOUND);

        srv.shutdown().await;
        r_handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn synthesize_or_load_hevc_fixture(dir: &Path, ffmpeg_bin: &Path) -> Vec<u8> {
        let fixtures_mkv = std::env::var("BITLUMEN_TEST_FIXTURES")
            .map(|d| PathBuf::from(d).join("hevc-eac3.mkv"))
            .unwrap_or_else(|_| PathBuf::from("/opt/bitlumen-verify/fixtures/hevc-eac3.mkv"));
        let mkv_path = if fixtures_mkv.is_file() {
            fixtures_mkv
        } else {
            let chapters = dir.join("chapters.ffmeta");
            std::fs::write(
                &chapters,
                ";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=4000\ntitle=Intro\n",
            )
            .expect("write chapters.ffmeta");
            let synth = dir.join("hevc-eac3.mkv");
            let output = std::process::Command::new(ffmpeg_bin)
                .args([
                    "-y",
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc=size=128x72:rate=24",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=440:sample_rate=48000",
                    "-f",
                    "ffmetadata",
                    "-i",
                ])
                .arg(&chapters)
                .args([
                    "-map",
                    "0:v:0",
                    "-map",
                    "1:a:0",
                    "-map_metadata",
                    "2",
                    "-map_chapters",
                    "2",
                    "-t",
                    "8.5",
                    "-c:v",
                    "libx265",
                    "-x265-params",
                    "log-level=error:keyint=24:colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc:master-display=G(13250,34500)B(7500,3000)R(34000,16000)WP(15635,16450)L(10000000,1):max-cll=1000,400",
                    "-pix_fmt",
                    "yuv420p10le",
                    "-color_primaries",
                    "bt2020",
                    "-color_trc",
                    "smpte2084",
                    "-colorspace",
                    "bt2020nc",
                    "-c:a",
                    "eac3",
                    "-ac",
                    "6",
                    "-b:a",
                    "384k",
                    "-metadata:s:a:0",
                    "language=rus",
                    "-metadata:s:a:0",
                    "title=Dub",
                ])
                .arg(&synth)
                .output()
                .unwrap_or_else(|e| panic!("failed to invoke {} ({e})", ffmpeg_bin.display()));
            if !output.status.success() || !synth.is_file() {
                panic!(
                    "ffmpeg synthesis failed ({}, status={}): {}",
                    ffmpeg_bin.display(),
                    output.status,
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            synth
        };
        std::fs::read(&mkv_path).expect("read hevc-eac3.mkv")
    }

    fn build_range_stream_router(mkv_bytes: Arc<Vec<u8>>) -> Router {
        let stream_handler = get(
            |State(bytes): State<Arc<Vec<u8>>>, method: Method, headers: HeaderMap| async move {
                let total = bytes.len();
                if let Some(spec) = headers
                    .get(RANGE)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|r| r.strip_prefix("bytes="))
                {
                    if let Some((s, e)) = spec.split_once('-') {
                        let start: usize = s.parse().unwrap_or(0);
                        let end: usize = if e.is_empty() {
                            total - 1
                        } else {
                            e.parse().unwrap_or(total - 1).min(total - 1)
                        };
                        let slice = bytes[start..=end].to_vec();
                        let body = if method == Method::HEAD {
                            Body::empty()
                        } else {
                            Body::from(slice)
                        };
                        return Response::builder()
                            .status(StatusCode::PARTIAL_CONTENT)
                            .header(CONTENT_TYPE, "video/x-matroska")
                            .header(ACCEPT_RANGES, "bytes")
                            .header(CONTENT_RANGE, format!("bytes {start}-{end}/{total}"))
                            .header(CONTENT_LENGTH, (end - start + 1).to_string())
                            .body(body)
                            .unwrap();
                    }
                }
                let body = if method == Method::HEAD {
                    Body::empty()
                } else {
                    Body::from(bytes.as_ref().clone())
                };
                Response::builder()
                    .status(StatusCode::OK)
                    .header(CONTENT_TYPE, "video/x-matroska")
                    .header(ACCEPT_RANGES, "bytes")
                    .header(CONTENT_LENGTH, total.to_string())
                    .body(body)
                    .unwrap()
            },
        );

        Router::new()
            .route("/stream", stream_handler.clone())
            .route("/stream/{*name}", stream_handler.clone())
            .route("/internal/stream/{hash}/{idx}", stream_handler)
            .with_state(mkv_bytes)
    }

    fn signed_v1_hls_url(base: &str, secret: &[u8], hash: &str, target: (&str, i64)) -> String {
        let (resource, exp) = target;
        let sig = source_protocol::sign::sign_url(secret, &format!("v1hls:{hash}:1"), exp);
        format!("{base}/api/v1/hls/{hash}/1/{resource}?exp={exp}&sig={sig}")
    }

    async fn assert_demuxed_master_and_sid(
        client: &reqwest::Client,
        base: &str,
        hash: &str,
        secret: &[u8],
    ) {
        let exp = crate::v1::now_ms() / 1000 + 3600;
        let master = client
            .get(signed_v1_hls_url(base, secret, hash, ("master.m3u8", exp)))
            .send()
            .await
            .expect("master.m3u8");
        assert_eq!(master.status(), StatusCode::OK);
        let master_txt = master.text().await.expect("master text");
        assert!(master_txt.contains("v0/stream.m3u8?v="), "{master_txt}");
        assert!(
            master_txt.contains("#EXT-X-MEDIA:TYPE=AUDIO"),
            "{master_txt}"
        );
        assert!(master_txt.contains("a0/stream.m3u8?v="), "{master_txt}");
        assert!(
            master_txt.contains("VIDEO-RANGE=PQ"),
            "expected VIDEO-RANGE=PQ in master.m3u8: {master_txt}"
        );
        assert!(
            master_txt.contains("RESOLUTION=128x72"),
            "expected RESOLUTION=128x72 in master.m3u8: {master_txt}"
        );

        let sid_url = format!(
            "{}&sid=tv2",
            signed_v1_hls_url(base, secret, hash, ("master.m3u8", exp))
        );
        let sid_master = client
            .get(&sid_url)
            .send()
            .await
            .expect("master sid=tv2")
            .text()
            .await
            .expect("sid master text");
        assert!(
            sid_master.contains("v0/stream.m3u8?v=1&sid=tv2"),
            "expected sid propagation in master.m3u8: {sid_master}"
        );
    }

    async fn assert_demuxed_video_and_audio_segments(
        client: &reqwest::Client,
        base: &str,
        hash: &str,
        secret: &[u8],
    ) {
        let exp = crate::v1::now_ms() / 1000 + 3600;
        let sig = source_protocol::sign::sign_url(secret, &format!("v1hls:{hash}:1"), exp);
        let v_pl = client
            .get(signed_v1_hls_url(
                base,
                secret,
                hash,
                ("v0/stream.m3u8", exp),
            ))
            .send()
            .await
            .expect("v0/stream.m3u8")
            .text()
            .await
            .expect("v0 text");
        assert!(v_pl.contains("#EXT-X-PLAYLIST-TYPE:VOD"), "{v_pl}");
        assert!(v_pl.contains("#EXT-X-ENDLIST"), "{v_pl}");
        let segs: Vec<&str> = v_pl
            .lines()
            .filter(|l| l.starts_with("seg-") && l.contains(".m4s"))
            .collect();
        assert!(segs.len() >= 3, "expected >= 3 video segs, got {segs:?}");
        let v_init = client
            .get(signed_v1_hls_url(base, secret, hash, ("v0/init.mp4", exp)))
            .send()
            .await
            .expect("v0/init.mp4")
            .bytes()
            .await
            .expect("v0 init bytes");
        assert!(v_init.windows(4).any(|w| w == b"ftyp" || w == b"moov"));

        let first_seg = segs[0];
        let last_seg = *segs.last().unwrap();
        for seg in [last_seg, first_seg] {
            let res = client
                .get(format!("{base}/api/v1/hls/{hash}/1/v0/{seg}"))
                .send()
                .await
                .expect("video seg");
            assert_eq!(res.status(), StatusCode::OK, "{seg}");
            let bytes = res.bytes().await.expect("seg bytes");
            assert!(bytes.windows(4).any(|w| w == b"moof" || w == b"mdat"));
        }

        let a_init = client
            .get(format!(
                "{base}/api/v1/hls/{hash}/1/a0/init.mp4?v=1&exp={exp}&sig={sig}"
            ))
            .send()
            .await
            .expect("a0/init.mp4")
            .bytes()
            .await
            .expect("a0 init bytes");
        assert!(a_init.windows(4).any(|w| w == b"ftyp" || w == b"moov"));
        let a_seg = client
            .get(format!(
                "{base}/api/v1/hls/{hash}/1/a0/seg-00000.m4s?v=1&exp={exp}&sig={sig}"
            ))
            .send()
            .await
            .expect("a0 seg-00000.m4s");
        assert_eq!(a_seg.status(), StatusCode::OK);
        let a_bytes = a_seg.bytes().await.expect("a0 seg bytes");
        assert!(a_bytes.windows(4).any(|w| w == b"moof" || w == b"mdat"));
    }

    async fn setup_whitebox_gst_harness(
        dir: &Path,
        mkv_bytes: Arc<Vec<u8>>,
        ffprobe_bin: &Path,
        ffmpeg_bin: PathBuf,
    ) -> (
        Arc<AppState>,
        BitlumenDb,
        String,
        u16,
        tokio::task::JoinHandle<()>,
    ) {
        let stream_app = build_range_stream_router(mkv_bytes.clone());
        let cfg = base_test_config(dir);
        let db = BitlumenDb::open(&cfg.db_path).expect("db");
        let engine = Engine::start(EngineConfig {
            data: Some(dir.to_string_lossy().into_owned()),
            mem_total_mb: Some(16),
            peer_port: Some(ephemeral_port()),
            restore_records: Some(false),
            ..Default::default()
        })
        .await
        .expect("engine");
        let (torrent_bytes, hash_str) =
            build_synthetic_single_file_torrent("hevc-eac3.mkv", mkv_bytes.len());
        let net = NetGuard::new().expect("net");
        let torrents = TorrentManager::new(engine.clone(), db.clone(), net.clone());
        let _ = torrents
            .upload(
                torrent_bytes,
                TorrentMeta {
                    title: Some("hevc-eac3.mkv"),
                    ..Default::default()
                },
                false,
            )
            .await
            .expect("upload synthetic fixture torrent");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind v1 hls test server");
        let port = listener.local_addr().expect("addr").port();
        let temp_root = dir.join("tmp").join("hls");
        std::fs::create_dir_all(temp_root.join("remux-legacy-013")).expect("seed legacy hls dir");
        let (_bg_stop, bg_rx) = tokio::sync::watch::channel(false);
        let (ram, _ram_task) = crate::ram::spawn_ram_regulator(
            engine.clone(),
            crate::ram::RamPolicy::compute(false, Some(256), None),
            bg_rx.clone(),
        );
        let internal_stream =
            crate::internal_stream::InternalStreamEndpoint::new(port).expect("internal endpoint");
        let decoder = MediaDecoder::with_binaries(
            db.clone(),
            torrents.clone(),
            internal_stream.clone(),
            MediaDecoderOpts {
                temp_root_dir: temp_root,
                ffprobe_bin: ffprobe_bin.to_path_buf(),
                ffmpeg_bin,
                ffmpeg_dir: None,
                hls_cfg: crate::decoder::hls::HlsConfig {
                    keep_segments_behind: 1,
                    ..Default::default()
                },
            },
        );
        let state = Arc::new(AppState {
            cfg,
            db: db.clone(),
            engine,
            resolver: Arc::new(DynamicCertResolver::default()),
            torrents,
            search: SearchService::new(),
            decoder,
            net,
            local_port: port,
            candidate_urls: Arc::new(std::sync::RwLock::new(Vec::new())),
            tls_info: tokio::sync::watch::channel(crate::acme::TlsInfo::default()).1,
            owner_sessions: Arc::new(crate::auth::OwnerSessions::new()),
            shutdown_rx: bg_rx,
            v1: Arc::new(crate::v1::V1State::new(vec![0x11u8; 32])),
            ram,
            internal_stream,
        });
        let peer_addr: std::net::SocketAddr = "127.0.0.1:50000".parse().expect("peer addr");
        let local_addr: std::net::SocketAddr =
            format!("127.0.0.1:{port}").parse().expect("local addr");
        let router = crate::router::build_router(state.clone()).layer(axum::middleware::from_fn(
            move |mut req: axum::extract::Request, next: axum::middleware::Next| async move {
                req.extensions_mut().insert(crate::mux::PeerAddr(peer_addr));
                req.extensions_mut()
                    .insert(crate::mux::LocalAddr(local_addr));
                next.run(req).await
            },
        ));
        let combined = stream_app.merge(router);
        let s_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, combined).await;
        });
        (state, db, hash_str, port, s_handle)
    }

    #[tokio::test]
    async fn v1_demuxed_hls_end_to_end_with_real_ffmpeg() {
        let dir = unique_temp_dir("v1-ffmpeg");
        std::fs::create_dir_all(&dir).expect("create ffmpeg test temp dir");
        let ffprobe_bin = resolve_media_binary("ffprobe");
        let ffmpeg_bin = resolve_media_binary("ffmpeg");
        let mkv_bytes = Arc::new(synthesize_or_load_hevc_fixture(&dir, &ffmpeg_bin));
        let (state, _db, hash, port, s_handle) =
            setup_whitebox_gst_harness(&dir, mkv_bytes, &ffprobe_bin, ffmpeg_bin).await;

        let base = format!("http://127.0.0.1:{port}");
        let client = reqwest::Client::new();
        let secret = &state.v1.stream_secret;
        assert_demuxed_master_and_sid(&client, &base, &hash, secret).await;
        assert_demuxed_video_and_audio_segments(&client, &base, &hash, secret).await;

        state.decoder.shutdown_async().await;
        let temp_root = dir.join("tmp").join("hls");
        assert!(
            !temp_root.exists(),
            "HLS must serve init.mp4 and segments strictly from RAM without writing to temp_root"
        );
        s_handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    async fn assert_v1_sync_token_claim_flow(
        client: &reqwest::Client,
        base: &str,
        parent_token: &str,
        sync_token: &str,
    ) -> String {
        let claimed_body: Value = client
            .post(format!("{base}/api/v1/device/claim"))
            .bearer_auth(sync_token)
            .json(&json!({ "label": "Bedroom TV", "device_key": "dk_bedroom_tv_1234" }))
            .send()
            .await
            .expect("claim device")
            .json()
            .await
            .expect("claim json");
        let claimed_token = claimed_body["token"].as_str().unwrap().to_string();
        assert_ne!(claimed_token, parent_token);

        let claimed_me: Value = client
            .get(format!("{base}/api/v1/me"))
            .bearer_auth(&claimed_token)
            .send()
            .await
            .expect("claimed me")
            .json()
            .await
            .expect("claimed me json");
        assert_eq!(claimed_me["user"]["label"], "Bedroom TV");
        let first_claimed_id = claimed_me["user"]["id"].as_str().unwrap().to_string();

        // Re-claiming with the same device_key deduplicates the device row.
        let reclaimed_body: Value = client
            .post(format!("{base}/api/v1/device/claim"))
            .bearer_auth(sync_token)
            .json(&json!({ "label": "Bedroom TV", "device_key": "dk_bedroom_tv_1234" }))
            .send()
            .await
            .expect("reclaim device")
            .json()
            .await
            .expect("reclaim json");
        let reclaimed_token = reclaimed_body["token"].as_str().unwrap().to_string();
        let reclaimed_me: Value = client
            .get(format!("{base}/api/v1/me"))
            .bearer_auth(&reclaimed_token)
            .send()
            .await
            .expect("reclaimed me")
            .json()
            .await
            .expect("reclaimed me json");
        assert_eq!(
            reclaimed_me["user"]["id"].as_str().unwrap(),
            first_claimed_id
        );

        let unconfirmed_sync = client
            .post(format!("{base}/api/v1/device/sync-token"))
            .bearer_auth(&reclaimed_token)
            .send()
            .await
            .expect("unconfirmed sync token removed");
        assert_eq!(unconfirmed_sync.status(), StatusCode::NOT_FOUND);

        let bad_claim = client
            .post(format!("{base}/api/v1/device/claim"))
            .bearer_auth("bogus-sync-token")
            .json(&json!({ "label": "Bad TV" }))
            .send()
            .await
            .expect("bad claim");
        assert_eq!(bad_claim.status(), StatusCode::UNAUTHORIZED);
        reclaimed_token
    }

    async fn assert_v1_sync_token_revoke_flow(
        client: &reqwest::Client,
        base: &str,
        sync_token: &str,
        sibling_token: &str,
    ) {
        let local_devs: Value = client
            .get(format!("{base}/api/local/devices"))
            .send()
            .await
            .expect("local devices")
            .json()
            .await
            .expect("local devices json");
        let parent_id = local_devs["devices"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["label"] == "Living Room TV")
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        let revoke_parent = client
            .post(format!("{base}/api/local/device/revoke"))
            .json(&json!({ "id": parent_id }))
            .send()
            .await
            .expect("owner revoke parent");
        assert_eq!(revoke_parent.status(), StatusCode::OK);

        let revoked_sync_claim = client
            .post(format!("{base}/api/v1/device/claim"))
            .bearer_auth(sync_token)
            .json(&json!({ "label": "Another TV" }))
            .send()
            .await
            .expect("claim with revoked parent sync");
        assert_eq!(revoked_sync_claim.status(), StatusCode::UNAUTHORIZED);

        let sibling_still_ok = client
            .get(format!("{base}/api/v1/me"))
            .bearer_auth(sibling_token)
            .send()
            .await
            .expect("sibling me after parent revoke");
        assert_eq!(sibling_still_ok.status(), StatusCode::OK);
    }

    async fn assert_v1_pairing_and_resolve_flow(
        client: &reqwest::Client,
        base: &str,
        hash: &str,
    ) -> (String, String) {
        let code_body: Value = client
            .post(format!("{base}/api/v1/device/code"))
            .json(&json!({ "label": "Living Room TV" }))
            .send()
            .await
            .expect("device code")
            .json()
            .await
            .expect("code json");
        let device_code = code_body["device_code"].as_str().unwrap().to_string();
        let user_code = code_body["user_code"].as_str().unwrap().to_string();

        let pending_poll = client
            .post(format!("{base}/api/v1/device/token"))
            .json(&json!({ "device_code": device_code }))
            .send()
            .await
            .expect("pending poll");
        assert_eq!(pending_poll.status(), StatusCode::BAD_REQUEST);

        let approve_res = client
            .post(format!("{base}/api/local/device/approve"))
            .json(&json!({ "code": user_code }))
            .send()
            .await
            .expect("approve");
        assert_eq!(approve_res.status(), StatusCode::OK);

        let tok_body: Value = client
            .post(format!("{base}/api/v1/device/token"))
            .json(&json!({ "device_code": device_code }))
            .send()
            .await
            .expect("token")
            .json()
            .await
            .expect("token json");
        let token = tok_body["token"].as_str().unwrap().to_string();
        let sync_token = tok_body["sync_token"].as_str().unwrap().to_string();
        assert!(!sync_token.is_empty());

        let me: Value = client
            .get(format!("{base}/api/v1/me"))
            .bearer_auth(&token)
            .send()
            .await
            .expect("me")
            .json()
            .await
            .expect("me json");
        assert_eq!(me["user"]["label"], "Living Room TV");

        let resolved: Value = client
            .get(format!(
                "{base}/api/v1/resolve?tmdb_id=27205&type=movie&title=hevc-eac3"
            ))
            .bearer_auth(&token)
            .send()
            .await
            .expect("resolve")
            .json()
            .await
            .expect("resolve json");
        assert_eq!(resolved["available"], true);
        let src_url = resolved["sources"][0]["url"].as_str().unwrap().to_string();
        assert!(src_url.contains(&format!("/api/v1/hls/{hash}/")));

        let master_res = client.head(&src_url).send().await.expect("v1 hls master");
        assert_eq!(master_res.status(), StatusCode::OK);

        let bad_sig_url = src_url.replace("sig=", "sig=0");
        let bad_res = client.head(&bad_sig_url).send().await.expect("bad sig");
        assert_eq!(bad_res.status(), StatusCode::FORBIDDEN);
        (token, sync_token)
    }

    #[tokio::test]
    async fn v1_protocol_device_flow_resolve_and_signed_hls_work_end_to_end() {
        crate::config::install_ring_crypto_provider();
        let dir = unique_temp_dir("v1-proto");
        std::fs::create_dir_all(&dir).expect("create v1 test temp dir");
        let ffprobe_bin = resolve_media_binary("ffprobe");
        let ffmpeg_bin = resolve_media_binary("ffmpeg");
        let mkv_bytes = Arc::new(synthesize_or_load_hevc_fixture(&dir, &ffmpeg_bin));
        let (state, _db, hash, _gst_port, s_handle) =
            setup_whitebox_gst_harness(&dir, mkv_bytes, &ffprobe_bin, ffmpeg_bin).await;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind v1 router");
        let port = listener.local_addr().expect("addr").port();
        let peer_addr: std::net::SocketAddr = "127.0.0.1:50000".parse().expect("peer addr");
        let local_addr: std::net::SocketAddr =
            format!("127.0.0.1:{port}").parse().expect("local addr");
        let full_router =
            crate::router::build_router(state.clone()).layer(axum::middleware::from_fn(
                move |mut req: axum::extract::Request, next: axum::middleware::Next| async move {
                    req.extensions_mut().insert(crate::mux::PeerAddr(peer_addr));
                    req.extensions_mut()
                        .insert(crate::mux::LocalAddr(local_addr));
                    next.run(req).await
                },
            ));
        let v1_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, full_router).await;
        });

        let base = format!("http://127.0.0.1:{port}");
        let client = reqwest::Client::new();
        let echo_res = client
            .get(format!("{base}/echo"))
            .send()
            .await
            .expect("echo");
        assert_eq!(echo_res.status(), StatusCode::NOT_FOUND);

        let health: Value = client
            .get(format!("{base}/api/v1/health"))
            .send()
            .await
            .expect("v1 health")
            .json()
            .await
            .expect("health json");
        assert_eq!(health["service"], "bitlumen");
        assert_eq!(health["contract"], "1.2.0");
        assert_eq!(health["reach"], "home");
        assert_eq!(health["fetches"], true);
        assert_eq!(health["cancels"], true);
        assert_eq!(health["sid"], true);
        assert_eq!(health["tombstones"], true);
        assert_eq!(health["library"], false);
        let icon = health["icon"].as_str().expect("health icon string");
        assert!(
            icon.starts_with("data:image/svg+xml,"),
            "unexpected icon: {icon}"
        );
        assert!(
            icon.contains("polygon"),
            "expected graph polygon in health icon: {icon}"
        );

        let unauth = client
            .get(format!("{base}/api/v1/me"))
            .send()
            .await
            .expect("unauth me");
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        let (token, sync_token) = assert_v1_pairing_and_resolve_flow(&client, &base, &hash).await;
        let sibling_token =
            assert_v1_sync_token_claim_flow(&client, &base, &token, &sync_token).await;
        let file_spec = assert_v1_2_demuxed_master(&client, &base, &token, &hash).await;
        assert_v1_2_tombstones_and_expiry(&client, &base, (&hash, &file_spec), &state).await;
        assert_v1_2_cold_request_lifecycle(&client, &base, &token, &state).await;
        assert_v1_2_cached_stream_head_and_sub(&client, &base, &state).await;
        assert_v1_sync_token_revoke_flow(&client, &base, &sync_token, &sibling_token).await;
        let revoke_res = client
            .post(format!("{base}/api/v1/device/revoke"))
            .bearer_auth(&sibling_token)
            .send()
            .await
            .expect("revoke");
        assert_eq!(revoke_res.status(), StatusCode::NO_CONTENT);

        let after_revoke = client
            .get(format!("{base}/api/v1/me"))
            .bearer_auth(&sibling_token)
            .send()
            .await
            .expect("after revoke");
        assert_eq!(after_revoke.status(), StatusCode::UNAUTHORIZED);
        let after_body: Value = after_revoke.json().await.expect("revoke json");
        assert_eq!(after_body["error"], "device_revoked");

        assert_v1_group_management_flow(&client, &base).await;
        assert_v1_2_short_code_and_wait_flow(&client, &base, &state.v1).await;

        state.decoder.shutdown_async().await;
        v1_handle.abort();
        s_handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    async fn assert_v1_group_approve_and_claim(
        client: &reqwest::Client,
        base: &str,
    ) -> (String, String) {
        let code_body: Value = client
            .post(format!("{base}/api/v1/device/code"))
            .json(&json!({
                "label": "Firefox · macOS",
                "kind": "desktop",
                "platform": "web",
                "device_key": "dk_ff_whitebox_1"
            }))
            .send()
            .await
            .expect("group flow code")
            .json()
            .await
            .expect("group flow code json");
        let device_code = code_body["device_code"].as_str().unwrap().to_string();
        let user_code = code_body["user_code"].as_str().unwrap().to_string();

        let pending_list: Value = client
            .get(format!("{base}/api/local/devices"))
            .send()
            .await
            .expect("pending local devices")
            .json()
            .await
            .expect("pending local devices json");
        let pending_item = pending_list["pending"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["label"] == "Firefox · macOS")
            .unwrap();
        assert_eq!(pending_item["kind"], "desktop");
        assert_eq!(pending_item["isLan"], true);
        assert!(pending_item["deviceKeyTag"].as_str().is_some());

        let approve_res = client
            .post(format!("{base}/api/local/device/approve"))
            .json(&json!({ "code": user_code, "groupName": "Main" }))
            .send()
            .await
            .expect("approve with group name");
        assert_eq!(approve_res.status(), StatusCode::OK);

        let tok_body: Value = client
            .post(format!("{base}/api/v1/device/token"))
            .json(&json!({ "device_code": device_code }))
            .send()
            .await
            .expect("token")
            .json()
            .await
            .expect("token json");
        let sync_token = tok_body["sync_token"].as_str().unwrap().to_string();

        let claim_body: Value = client
            .post(format!("{base}/api/v1/device/claim"))
            .bearer_auth(&sync_token)
            .json(&json!({
                "label": "Bedroom TV",
                "kind": "tv",
                "device_key": "dk_tv_whitebox_2"
            }))
            .send()
            .await
            .expect("claim child")
            .json()
            .await
            .expect("claim child json");
        let child_token = claim_body["token"].as_str().unwrap().to_string();

        let devs_body: Value = client
            .get(format!("{base}/api/local/devices"))
            .send()
            .await
            .expect("grouped devices")
            .json()
            .await
            .expect("grouped devices json");
        let devs = devs_body["devices"].as_array().unwrap();
        let parent_dev = devs
            .iter()
            .find(|d| d["label"] == "Firefox · macOS")
            .unwrap();
        let child_dev = devs.iter().find(|d| d["label"] == "Bedroom TV").unwrap();
        let group_id = parent_dev["groupId"].as_str().unwrap().to_string();
        assert!(group_id.starts_with("sync-"));
        assert_eq!(parent_dev["via"], "code");
        assert!(parent_dev["lastSeenAt"].as_i64().is_some());
        assert_eq!(child_dev["groupId"], group_id);
        assert_eq!(child_dev["via"], "sync");
        assert_eq!(child_dev["kind"], "tv");
        let grp = devs_body["groups"]
            .as_array()
            .unwrap()
            .iter()
            .find(|g| g["id"] == group_id)
            .unwrap();
        assert_eq!(grp["name"], "Main");
        (group_id, child_token)
    }

    async fn assert_v1_group_management_flow(client: &reqwest::Client, base: &str) {
        let (group_id, child_token) = assert_v1_group_approve_and_claim(client, base).await;

        let rename_res = client
            .post(format!("{base}/api/local/group/rename"))
            .json(&json!({ "groupId": group_id, "name": "Renamed" }))
            .send()
            .await
            .expect("rename group");
        assert_eq!(rename_res.status(), StatusCode::OK);

        let renamed_devs: Value = client
            .get(format!("{base}/api/local/devices"))
            .send()
            .await
            .expect("renamed devices")
            .json()
            .await
            .expect("renamed devices json");
        let renamed_grp = renamed_devs["groups"]
            .as_array()
            .unwrap()
            .iter()
            .find(|g| g["id"] == group_id)
            .unwrap();
        assert_eq!(renamed_grp["name"], "Renamed");

        let revoke_grp = client
            .post(format!("{base}/api/local/group/revoke"))
            .json(&json!({ "groupId": group_id }))
            .send()
            .await
            .expect("revoke group")
            .json::<Value>()
            .await
            .expect("revoke group json");
        assert_eq!(revoke_grp["ok"], true);
        assert_eq!(revoke_grp["revoked"], 2);

        let child_after = client
            .get(format!("{base}/api/v1/me"))
            .bearer_auth(&child_token)
            .send()
            .await
            .expect("child after group revoke");
        assert_eq!(child_after.status(), StatusCode::UNAUTHORIZED);

        let prune_res: Value = client
            .post(format!("{base}/api/local/devices/prune"))
            .json(&json!({ "olderThanDays": 14 }))
            .send()
            .await
            .expect("prune")
            .json()
            .await
            .expect("prune json");
        assert_eq!(prune_res["ok"], true);
        assert_eq!(prune_res["revoked"], 0);
    }

    async fn assert_v1_2_demuxed_master(
        client: &reqwest::Client,
        base: &str,
        token: &str,
        hash: &str,
    ) -> String {
        let missing_tmdb = client
            .get(format!("{base}/api/v1/resolve?type=movie&title=hevc-eac3"))
            .bearer_auth(token)
            .send()
            .await
            .expect("missing tmdb");
        assert_eq!(missing_tmdb.status(), StatusCode::BAD_REQUEST);
        let missing_json: Value = missing_tmdb.json().await.expect("missing tmdb json");
        assert_eq!(missing_json["error"], "bad_request");
        assert_eq!(missing_json["field"], "tmdb_id");

        let unknown_res = client
            .get(format!(
                "{base}/api/v1/resolve?tmdb_id=99999999&type=movie&title=no-such-movie"
            ))
            .bearer_auth(token)
            .send()
            .await
            .expect("unknown resolve");
        assert_eq!(unknown_res.status(), StatusCode::NOT_FOUND);
        let unknown_json: Value = unknown_res.json().await.expect("unknown json");
        assert_eq!(unknown_json["available"], false);
        assert_eq!(unknown_json["reason"], "not_found");

        let held_res = client
            .get(format!(
                "{base}/api/v1/resolve?tmdb_id=99999999&type=movie&title=no-such-movie&held_back=1"
            ))
            .bearer_auth(token)
            .send()
            .await
            .expect("held back resolve");
        assert_eq!(held_res.status(), StatusCode::NOT_FOUND);
        let held_json: Value = held_res.json().await.expect("held back json");
        assert_eq!(held_json["available"], false);
        assert_eq!(held_json["reason"], "not_out");

        let resolved: Value = client
            .get(format!(
                "{base}/api/v1/resolve?tmdb_id=27205&type=movie&title=hevc-eac3"
            ))
            .bearer_auth(token)
            .send()
            .await
            .expect("resolve")
            .json()
            .await
            .expect("resolve json");
        let src_url = resolved["sources"][0]["url"].as_str().unwrap().to_string();
        let master_txt = client
            .get(&src_url)
            .send()
            .await
            .expect("master get")
            .text()
            .await
            .expect("master text");
        assert!(
            master_txt.contains("v0/stream.m3u8?v="),
            "master: {master_txt}"
        );
        assert!(
            master_txt.contains("#EXT-X-MEDIA:TYPE=AUDIO"),
            "master missing audio: {master_txt}"
        );
        let bad_sid = client
            .get(format!("{src_url}&sid=a%26b"))
            .send()
            .await
            .expect("bad sid");
        assert_eq!(bad_sid.status(), StatusCode::BAD_REQUEST);
        assert_eq!(bad_sid.json::<Value>().await.unwrap()["field"], "sid");

        src_url
            .split(&format!("/api/v1/hls/{hash}/"))
            .nth(1)
            .and_then(|s| s.split('/').next())
            .unwrap()
            .to_string()
    }

    async fn assert_v1_2_tombstones_and_expiry(
        client: &reqwest::Client,
        base: &str,
        target: (&str, &str),
        state: &Arc<AppState>,
    ) {
        let (hash, file_spec) = target;
        let expired_sig = source_protocol::sign::sign_url(
            &state.v1.stream_secret,
            &format!("v1hls:{hash}:{file_spec}"),
            1,
        );
        let expired_resp = client
            .head(format!(
                "{base}/api/v1/hls/{hash}/{file_spec}/master.m3u8?exp=1&sig={expired_sig}"
            ))
            .send()
            .await
            .expect("expired link");
        assert_eq!(expired_resp.status(), StatusCode::GONE);
        assert_eq!(
            expired_resp
                .headers()
                .get(axum::http::header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );

        let valid_exp = crate::v1::now_ms() / 1000 + 3600;
        let valid_sig = source_protocol::sign::sign_url(
            &state.v1.stream_secret,
            &format!("v1hls:{hash}:{file_spec}"),
            valid_exp,
        );
        let stale_resp = client
            .get(format!(
                "{base}/api/v1/hls/{hash}/{file_spec}/v0/stream.m3u8?v=999&exp={valid_exp}&sig={valid_sig}"
            ))
            .send()
            .await
            .expect("stale gen");
        assert_eq!(stale_resp.status(), StatusCode::GONE);
        assert_eq!(
            stale_resp
                .headers()
                .get(axum::http::header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        assert_eq!(
            stale_resp.json::<Value>().await.unwrap()["error"],
            "package_gone"
        );

        let miss_seg = client
            .get(format!(
                "{base}/api/v1/hls/{hash}/{file_spec}/v0/seg999.m4s?v=1&exp={valid_exp}&sig={valid_sig}"
            ))
            .send()
            .await
            .expect("missing seg");
        assert_eq!(miss_seg.status(), StatusCode::NOT_FOUND);

        state.decoder.evict_torrent(hash).await;
        let evicted_resp = client
            .get(format!(
                "{base}/api/v1/hls/{hash}/{file_spec}/v0/stream.m3u8?v=1&exp={valid_exp}&sig={valid_sig}"
            ))
            .send()
            .await
            .expect("evicted gen");
        assert_eq!(evicted_resp.status(), StatusCode::GONE);
        assert_eq!(
            evicted_resp
                .headers()
                .get(axum::http::header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        assert_eq!(
            evicted_resp.json::<Value>().await.unwrap()["error"],
            "package_gone"
        );
    }

    const COLD_TEST_HASH: &str = "0123456789abcdef0123456789abcdef01234567";

    async fn seed_cold_resolved_link(state: &Arc<AppState>, valid_exp: i64) -> String {
        let cold_sid = format!("{COLD_TEST_HASH}:auto");
        let row = crate::db::resolved_links::ResolvedLinkRow {
            source_id: cold_sid.clone(),
            hash: COLD_TEST_HASH.to_string(),
            file_spec: "auto".to_string(),
            link: format!("magnet:?xt=urn:btih:{COLD_TEST_HASH}"),
            title: "Cold Test Film".to_string(),
            size_bytes: 1_000_000,
            quality: Some(1080),
            seeders: 5,
            peers: 10,
            tracker: Some("test".to_string()),
            voices_json: None,
            dynamic_range: None,
            updated_at: valid_exp,
        };
        state
            .db
            .run_blocking(move |db| db.upsert_resolved_links(&[row]))
            .await
            .expect("upsert cold link");
        cold_sid
    }

    async fn assert_v1_2_cold_request_lifecycle(
        client: &reqwest::Client,
        base: &str,
        token: &str,
        state: &Arc<AppState>,
    ) {
        let valid_exp = crate::v1::now_ms() / 1000 + 3600;
        let cold_sid = seed_cold_resolved_link(state, valid_exp).await;

        let cold_res: Value = client
            .get(format!(
                "{base}/api/v1/resolve?tmdb_id=999001&source_id={cold_sid}"
            ))
            .bearer_auth(token)
            .send()
            .await
            .expect("cold resolve")
            .json()
            .await
            .expect("cold resolve json");
        assert_eq!(cold_res["sources"][0]["pending"], true);
        assert!(cold_res["sources"][0]["url"].is_null());

        let req_resp = client
            .post(format!("{base}/api/v1/request"))
            .bearer_auth(token)
            .json(&json!({ "source_id": cold_sid }))
            .send()
            .await
            .expect("post request");
        assert_eq!(req_resp.status(), StatusCode::ACCEPTED);
        let job_id = req_resp.json::<Value>().await.unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(job_id.starts_with("req_"), "unexpected job id: {job_id}");
        assert!(state
            .v1
            .requests
            .list_tasks()
            .iter()
            .any(|t| t.hash == COLD_TEST_HASH && t.active_jobs >= 1));

        let prog_resp = client
            .get(format!("{base}/api/v1/progress?source_id={cold_sid}"))
            .bearer_auth(token)
            .send()
            .await
            .expect("progress get");
        assert_eq!(prog_resp.status(), StatusCode::OK);
        let etag = prog_resp
            .headers()
            .get(axum::http::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .expect("progress etag")
            .to_string();
        assert!(!etag.is_empty());

        let (c_wait, b_wait, t_wait, sid_wait) = (
            client.clone(),
            base.to_string(),
            token.to_string(),
            cold_sid.clone(),
        );
        let started = std::time::Instant::now();
        let waiter = tokio::spawn(async move {
            c_wait
                .get(format!("{b_wait}/api/v1/progress?source_id={sid_wait}"))
                .bearer_auth(&t_wait)
                .header(axum::http::header::IF_NONE_MATCH, etag)
                .send()
                .await
                .expect("progress wait")
        });
        tokio::time::sleep(Duration::from_millis(60)).await;
        let del_resp = client
            .delete(format!("{base}/api/v1/request/{job_id}"))
            .bearer_auth(token)
            .send()
            .await
            .expect("delete request");
        assert_eq!(del_resp.status(), StatusCode::NO_CONTENT);
        let woken = waiter.await.expect("progress waiter join");
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(
            woken.status() == StatusCode::OK || woken.status() == StatusCode::NOT_MODIFIED,
            "unexpected progress status: {}",
            woken.status()
        );
    }

    async fn assert_v1_2_cached_stream_head_and_sub(
        client: &reqwest::Client,
        base: &str,
        state: &Arc<AppState>,
    ) {
        let valid_exp = crate::v1::now_ms() / 1000 + 3600;
        let cached_stats = serde_json::to_string(&vec![crate::types::TorrentFileStat {
            id: 1,
            path: "Cold.Test.Film.mkv".to_string(),
            length: 4_242_424,
        }])
        .unwrap();
        let ch = COLD_TEST_HASH.to_string();
        state
            .db
            .run_blocking(move |db| {
                db.save_info_cache_with_stats(&ch, b"d8:announce0:e", Some(&cached_stats))
            })
            .await
            .expect("save cached stats");
        let stream_sig = source_protocol::sign::sign_url(
            &state.v1.stream_secret,
            &format!("v1stream:{COLD_TEST_HASH}:1"),
            valid_exp,
        );
        let head_stream = client
            .head(format!(
                "{base}/api/v1/stream/{COLD_TEST_HASH}/1?exp={valid_exp}&sig={stream_sig}"
            ))
            .send()
            .await
            .expect("head cached stream");
        assert_eq!(head_stream.status(), StatusCode::OK);
        assert_eq!(
            head_stream
                .headers()
                .get(ACCEPT_RANGES)
                .and_then(|v| v.to_str().ok()),
            Some("bytes")
        );
        assert_eq!(
            head_stream
                .headers()
                .get(CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok()),
            Some("4242424")
        );

        let sub_sig = source_protocol::sign::sign_url(
            &state.v1.stream_secret,
            &format!("v1sub:{COLD_TEST_HASH}:1:1"),
            valid_exp,
        );
        let bad_sub = client
            .get(format!(
                "{base}/api/v1/subtitle/{COLD_TEST_HASH}/1/1.vtt?exp={valid_exp}&sig={sub_sig}"
            ))
            .send()
            .await
            .expect("non-sidecar sub");
        assert_eq!(bad_sub.status(), StatusCode::NOT_FOUND);
    }

    async fn assert_v1_2_short_code_and_wait_flow(
        client: &reqwest::Client,
        base: &str,
        v1: &Arc<crate::v1::V1State>,
    ) {
        // 1. Short 4-digit code formatted as XX-XX.
        let code_body: Value = client
            .post(format!("{base}/api/v1/device/code"))
            .json(&json!({ "label": "Wait TV" }))
            .send()
            .await
            .expect("v1.2 code")
            .json()
            .await
            .expect("v1.2 code json");
        let dc = code_body["device_code"].as_str().unwrap().to_string();
        let uc = code_body["user_code"].as_str().unwrap().to_string();
        assert_eq!(uc.len(), 5, "expected XX-XX user_code, got {uc}");
        assert_eq!(uc.as_bytes()[2], b'-');
        assert!(uc
            .bytes()
            .enumerate()
            .all(|(i, b)| i == 2 || b.is_ascii_digit()));

        // 2. Concurrent wait on same device_code returns immediately, and approval wakes waiter.
        let c1 = client.clone();
        let b1 = base.to_string();
        let dc1 = dc.clone();
        let started = std::time::Instant::now();
        let waiter = tokio::spawn(async move {
            c1.post(format!("{b1}/api/v1/device/token"))
                .json(&json!({ "device_code": dc1, "wait": 5 }))
                .send()
                .await
                .expect("waiter send")
        });
        tokio::time::sleep(Duration::from_millis(80)).await;
        let dup = client
            .post(format!("{base}/api/v1/device/token"))
            .json(&json!({ "device_code": dc, "wait": 5 }))
            .send()
            .await
            .expect("dup wait");
        assert_eq!(dup.status(), StatusCode::BAD_REQUEST);
        let dup_json: Value = dup.json().await.expect("dup json");
        assert_eq!(dup_json["error"], "authorization_pending");

        let approve = client
            .post(format!("{base}/api/local/device/approve"))
            .json(&json!({ "code": uc }))
            .send()
            .await
            .expect("approve short code");
        assert_eq!(approve.status(), StatusCode::OK);
        let woken = waiter.await.expect("waiter join");
        assert_eq!(woken.status(), StatusCode::OK);
        assert!(started.elapsed() < Duration::from_secs(2));
        let tok: Value = woken.json().await.expect("woken json");
        assert!(tok["token"].as_str().is_some_and(|t| !t.is_empty()));

        // 3. Atomic one-time token consumption: second call returns expired_token.
        let replay = client
            .post(format!("{base}/api/v1/device/token"))
            .json(&json!({ "device_code": dc }))
            .send()
            .await
            .expect("replay");
        assert_eq!(replay.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            replay.json::<Value>().await.unwrap()["error"],
            "expired_token"
        );

        // 4. close_device_waits() unblocks an in-flight wait immediately.
        let c2_body: Value = client
            .post(format!("{base}/api/v1/device/code"))
            .json(&json!({ "label": "Shutdown TV" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let dc2 = c2_body["device_code"].as_str().unwrap().to_string();
        let c2 = client.clone();
        let b2 = base.to_string();
        let start2 = std::time::Instant::now();
        let waiter2 = tokio::spawn(async move {
            c2.post(format!("{b2}/api/v1/device/token"))
                .json(&json!({ "device_code": dc2, "wait": 25 }))
                .send()
                .await
                .unwrap()
        });
        tokio::time::sleep(Duration::from_millis(80)).await;
        v1.close_device_waits();
        let unblocked = waiter2.await.unwrap();
        assert_eq!(unblocked.status(), StatusCode::BAD_REQUEST);
        assert!(start2.elapsed() < Duration::from_secs(2));
    }
}
