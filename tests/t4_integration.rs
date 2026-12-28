#![allow(clippy::unwrap_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::http::header::{
    CONTENT_SECURITY_POLICY, CONTENT_TYPE, COOKIE, ORIGIN, SET_COOKIE, WWW_AUTHENTICATE,
};
use axum::http::StatusCode;
use serde_json::{json, Value};

use bitlumen::config::AppConfig;
use bitlumen::start_server;

fn unique_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("bitlumen-t4-{label}-{nanos}"));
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

fn extract_session_cookie(resp: &reqwest::Response) -> String {
    let raw = resp
        .headers()
        .get(SET_COOKIE)
        .and_then(|v| v.to_str().ok())
        .expect("missing Set-Cookie header");
    assert!(raw.contains("HttpOnly"), "cookie missing HttpOnly: {raw}");
    assert!(
        raw.contains("SameSite=Strict"),
        "cookie missing SameSite=Strict: {raw}"
    );
    raw.split(';').next().expect("cookie pair").to_string()
}

async fn assert_login_and_owner_surface(client: &reqwest::Client, base: &str) -> String {
    let state: Value = client
        .get(format!("{base}/api/local/state"))
        .send()
        .await
        .expect("local state")
        .json()
        .await
        .expect("local state json");
    assert_eq!(state["passwordSet"], true);
    assert_eq!(state["signedIn"], false);

    let unauth = client
        .get(format!("{base}/api/local/status"))
        .send()
        .await
        .expect("unauth status");
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
    assert!(!unauth.headers().contains_key(WWW_AUTHENTICATE));
    assert!(!unauth.headers().contains_key("access-control-allow-origin"));

    let cross = client
        .get(format!("{base}/api/local/status"))
        .header(ORIGIN, "https://evil.example")
        .send()
        .await
        .expect("cross origin status");
    assert_eq!(cross.status(), StatusCode::FORBIDDEN);
    assert!(!cross.headers().contains_key("access-control-allow-origin"));
    assert!(!cross
        .headers()
        .contains_key("access-control-allow-private-network"));

    let wrong = client
        .post(format!("{base}/api/local/login"))
        .json(&json!({ "password": "wrong" }))
        .send()
        .await
        .expect("wrong login");
    assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        wrong.json::<Value>().await.unwrap()["error"],
        "invalid_password"
    );

    let ok = client
        .post(format!("{base}/api/local/login"))
        .json(&json!({ "password": "s3cret-pass" }))
        .send()
        .await
        .expect("ok login");
    assert_eq!(ok.status(), StatusCode::OK);
    let cookie = extract_session_cookie(&ok);

    let ui_res = client
        .get(format!("{base}/"))
        .header(COOKIE, &cookie)
        .send()
        .await
        .expect("GET /");
    assert_eq!(ui_res.status(), StatusCode::OK);
    let csp = ui_res
        .headers()
        .get(CONTENT_SECURITY_POLICY)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(csp.contains("default-src 'self'"), "unexpected CSP: {csp}");
    cookie
}

async fn assert_config_tasks_and_sse(client: &reqwest::Client, base: &str, cookie: &str) {
    let status: Value = client
        .get(format!("{base}/api/local/status"))
        .header(COOKIE, cookie)
        .send()
        .await
        .expect("status")
        .json()
        .await
        .expect("status json");
    assert_eq!(status["hasPassword"], true);
    assert!(status["effectiveBudgetMb"]
        .as_u64()
        .is_some_and(|n| n >= 32));
    assert!(status.get("viewerToken").is_none());

    let cfg_res: Value = client
        .post(format!("{base}/api/local/config"))
        .header(COOKIE, cookie)
        .header(ORIGIN, base)
        .json(&json!({
            "jackettUrl": "http://127.0.0.1:9117",
            "jackettKey": "secret-jk-key",
            "connectionsLimit": 80
        }))
        .send()
        .await
        .expect("config post")
        .json()
        .await
        .expect("config json");
    assert_eq!(cfg_res["ok"], true);
    assert_eq!(cfg_res["hasJackettKey"], true);
    assert_eq!(cfg_res["settings"]["connectionsLimit"], 80);

    let tasks: Value = client
        .get(format!("{base}/api/local/tasks"))
        .header(COOKIE, cookie)
        .send()
        .await
        .expect("tasks get")
        .json()
        .await
        .expect("tasks json");
    assert_eq!(tasks["tasks"], json!([]));

    let missing_del = client
        .delete(format!(
            "{base}/api/local/tasks/0123456789abcdef0123456789abcdef01234567"
        ))
        .header(COOKIE, cookie)
        .send()
        .await
        .expect("delete missing task");
    assert_eq!(missing_del.status(), StatusCode::NOT_FOUND);

    let sse = client
        .get(format!("{base}/api/local/events"))
        .header(COOKIE, cookie)
        .send()
        .await
        .expect("sse open");
    assert_eq!(sse.status(), StatusCode::OK);
    let ct = sse
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(ct.starts_with("text/event-stream"), "unexpected ct: {ct}");
    drop(sse);
}

#[tokio::test]
async fn v02_cookie_auth_local_api_and_sse_lifecycle() {
    let dir = unique_temp_dir("cookie-auth");
    let mut cfg = base_test_config(&dir);
    cfg.auth_password = Some("s3cret-pass".to_string());
    let srv = start_server(&cfg).await.expect("start_server");
    let base = format!("http://127.0.0.1:{}", srv.port);
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("reqwest client");

    let cookie = assert_login_and_owner_surface(&client, &base).await;
    assert_config_tasks_and_sse(&client, &base, &cookie).await;

    let sse_resp = client
        .get(format!("{base}/api/local/events"))
        .header(COOKIE, &cookie)
        .timeout(Duration::from_secs(3))
        .send()
        .await
        .expect("sse for shutdown");
    let logout = client
        .post(format!("{base}/api/local/logout"))
        .header(COOKIE, &cookie)
        .send()
        .await
        .expect("logout");
    assert_eq!(logout.status(), StatusCode::OK);
    assert_eq!(
        client
            .get(format!("{base}/api/local/status"))
            .header(COOKIE, &cookie)
            .send()
            .await
            .expect("after logout")
            .status(),
        StatusCode::UNAUTHORIZED
    );

    srv.shutdown().await;
    let body = sse_resp.bytes().await;
    assert!(body.is_ok(), "SSE stream should close cleanly on shutdown");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn v02_removed_legacy_routes_return_404() {
    let dir = unique_temp_dir("legacy-404");
    let cfg = base_test_config(&dir);
    let srv = start_server(&cfg).await.expect("start_server");
    let base = format!("http://127.0.0.1:{}", srv.port);
    let client = reqwest::Client::new();

    for path in [
        "/echo",
        "/health",
        "/playlist",
        "/playlistall/all.m3u",
        "/stream",
        "/play/0123456789abcdef0123456789abcdef01234567/1",
        "/gst/0123456789abcdef0123456789abcdef01234567/master.m3u8",
        "/torznab/search?query=dune",
        "/torznab/api?t=caps",
        "/download/1",
        "/api/status",
        "/api/sources",
        "/api/v1/library",
        "/api/v1/local/devices",
    ] {
        let resp = client
            .get(format!("{base}{path}"))
            .send()
            .await
            .expect("legacy GET");
        assert_eq!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "expected 404 for {path}"
        );
    }
    for path in [
        "/torrents",
        "/torrent/upload",
        "/viewed",
        "/settings",
        "/cache",
        "/api/config",
    ] {
        let resp = client
            .post(format!("{base}{path}"))
            .json(&json!({}))
            .send()
            .await
            .expect("legacy POST");
        assert_eq!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "expected 404 for {path}"
        );
    }

    srv.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn v02_v1_health_pairing_diag_and_request_cancel() {
    let dir = unique_temp_dir("v1-surface");
    let cfg = base_test_config(&dir);
    let srv = start_server(&cfg).await.expect("start_server");
    let base = format!("http://127.0.0.1:{}", srv.port);
    let client = reqwest::Client::new();

    let health_resp = client
        .get(format!("{base}/api/v1/health"))
        .send()
        .await
        .expect("health");
    assert_eq!(health_resp.status(), StatusCode::OK);
    assert_eq!(
        health_resp
            .headers()
            .get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok()),
        Some("*")
    );
    let health: Value = health_resp.json().await.expect("health json");
    assert_eq!(health["contract"], "1.2.0");
    assert_eq!(health["fetches"], true);
    assert_eq!(health["cancels"], true);
    assert_eq!(health["tombstones"], true);
    assert_eq!(health["library"], false);

    let code: Value = client
        .post(format!("{base}/api/v1/device/code"))
        .json(&json!({ "label": "Living Room TV" }))
        .send()
        .await
        .expect("device code")
        .json()
        .await
        .expect("code json");
    let dc = code["device_code"].as_str().unwrap().to_string();
    let uc = code["user_code"].as_str().unwrap().to_string();
    assert_eq!(uc.len(), 5);

    assert_eq!(
        client
            .post(format!("{base}/api/local/device/approve"))
            .json(&json!({ "code": uc }))
            .send()
            .await
            .expect("approve")
            .status(),
        StatusCode::OK
    );
    let tok: Value = client
        .post(format!("{base}/api/v1/device/token"))
        .json(&json!({ "device_code": dc }))
        .send()
        .await
        .expect("token")
        .json()
        .await
        .expect("token json");
    let token = tok["token"].as_str().unwrap().to_string();

    let diag = client
        .get(format!("{base}/api/v1/diag/download?bytes=65536"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("diag download");
    assert_eq!(diag.status(), StatusCode::OK);
    assert_eq!(diag.bytes().await.expect("diag bytes").len(), 65_536);

    srv.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn sources_edit_remove_and_dedupe_over_http() {
    let dir = unique_temp_dir("sources-crud");
    let mut cfg = base_test_config(&dir);
    cfg.indexer_url = Some("http://127.0.0.1:9110".to_string());
    let srv = start_server(&cfg).await.expect("start_server");
    let base = format!("http://127.0.0.1:{}", srv.port);
    let client = reqwest::Client::new();

    seed_and_check_source_guards(&client, &base).await;
    assert_custom_source_edit_over_http(&client, &base).await;
    assert_builtin_edit_and_remove_over_http(&client, &base).await;

    srv.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

async fn seed_and_check_source_guards(client: &reqwest::Client, base: &str) {
    assert_eq!(
        client
            .post(format!("{base}/api/local/config"))
            .json(&json!({
                "jackettUrl": "http://127.0.0.1:9117",
                "jackettKey": "jk-secret",
                "prowlarrUrl": "http://127.0.0.1:9696",
                "prowlarrKey": "pr-secret"
            }))
            .send()
            .await
            .expect("seed direct indexers")
            .status(),
        StatusCode::OK
    );

    assert_eq!(
        client
            .post(format!("{base}/api/local/sources"))
            .json(&json!({
                "addSource": {
                    "name": "Custom Torznab",
                    "kind": "torznab",
                    "url": "http://127.0.0.1:9118/api",
                    "apiKey": "tz-secret"
                }
            }))
            .send()
            .await
            .expect("add custom-1")
            .status(),
        StatusCode::OK
    );

    assert_eq!(
        client
            .post(format!("{base}/api/local/sources"))
            .json(&json!({
                "addSource": {
                    "name": "Duplicate Jackett",
                    "kind": "jackett",
                    "url": "http://127.0.0.1:9117/"
                }
            }))
            .send()
            .await
            .expect("duplicate add")
            .status(),
        StatusCode::BAD_REQUEST
    );

    assert_eq!(
        client
            .post(format!("{base}/api/local/sources"))
            .json(&json!({ "removeSourceId": "env" }))
            .send()
            .await
            .expect("remove env")
            .status(),
        StatusCode::BAD_REQUEST
    );
}

async fn assert_custom_source_edit_over_http(client: &reqwest::Client, base: &str) {
    let upd_keep: Value = client
        .post(format!("{base}/api/local/sources"))
        .json(&json!({
            "updateSource": {
                "id": "custom-1",
                "name": "Custom Edited",
                "kind": "prowlarr",
                "url": "http://127.0.0.1:9118/api/v1"
            }
        }))
        .send()
        .await
        .expect("update custom-1 keep key")
        .json()
        .await
        .expect("upd_keep json");
    let custom_keep = upd_keep["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "custom-1")
        .expect("custom-1 present");
    assert_eq!(custom_keep["name"], "Custom Edited");
    assert_eq!(custom_keep["hasKey"], true);

    let upd_clear: Value = client
        .post(format!("{base}/api/local/sources"))
        .json(&json!({
            "updateSource": {
                "id": "custom-1",
                "name": "Custom Edited",
                "kind": "prowlarr",
                "url": "http://127.0.0.1:9118/api/v1",
                "clearApiKey": true
            }
        }))
        .send()
        .await
        .expect("update custom-1 clear key")
        .json()
        .await
        .expect("upd_clear json");
    let custom_cleared = upd_clear["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "custom-1")
        .expect("custom-1 present");
    assert_eq!(custom_cleared["hasKey"], false);
}

async fn assert_builtin_edit_and_remove_over_http(client: &reqwest::Client, base: &str) {
    let jk_inplace: Value = client
        .post(format!("{base}/api/local/sources"))
        .json(&json!({
            "updateSource": {
                "id": "jackett",
                "name": "Jackett",
                "kind": "jackett",
                "url": "http://127.0.0.1:9119"
            }
        }))
        .send()
        .await
        .expect("update jackett in place")
        .json()
        .await
        .expect("jk_inplace json");
    let jk_entry = jk_inplace["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "jackett")
        .expect("jackett present");
    assert_eq!(jk_entry["url"], "http://127.0.0.1:9119");
    assert_eq!(jk_entry["hasKey"], true);

    let after_rem: Value = client
        .post(format!("{base}/api/local/sources"))
        .json(&json!({ "removeSourceId": "prowlarr" }))
        .send()
        .await
        .expect("remove prowlarr")
        .json()
        .await
        .expect("after_rem json");
    assert!(!after_rem["sources"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["id"] == "prowlarr"));

    let status_after: Value = client
        .get(format!("{base}/api/local/status"))
        .send()
        .await
        .expect("GET /api/local/status")
        .json()
        .await
        .expect("status_after json");
    assert_eq!(status_after["hasProwlarrKey"], false);
    assert_eq!(status_after["settings"]["prowlarrUrl"], "");
}
