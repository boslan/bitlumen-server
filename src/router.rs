#![forbid(unsafe_code)]

use std::sync::Arc;

use axum::extract::State;
use axum::http::Request;
use axum::middleware::{from_fn_with_state, Next};
use axum::response::Response;
use axum::routing::{any, delete, get, post, MethodRouter};
use axum::Router;
use source_protocol::spec::ProtocolMethod;

use crate::AppState;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RecordedRoute {
    pub(crate) path: &'static str,
    pub(crate) methods: Vec<ProtocolMethod>,
}

struct RouteGroup {
    inner: Router<Arc<AppState>>,
    routes: Vec<RecordedRoute>,
}

impl RouteGroup {
    fn new() -> Self {
        Self {
            inner: Router::new(),
            routes: Vec::new(),
        }
    }

    fn route(
        mut self,
        path: &'static str,
        methods: &[ProtocolMethod],
        handler: MethodRouter<Arc<AppState>>,
    ) -> Self {
        self.inner = self.inner.route(path, handler);
        self.routes.push(RecordedRoute {
            path,
            methods: methods.to_vec(),
        });
        self
    }

    fn finish(self, manifest: &mut Vec<RecordedRoute>) -> Router<Arc<AppState>> {
        manifest.extend(self.routes);
        self.inner
    }
}

pub(crate) fn build_router(state: Arc<AppState>) -> Router {
    build_router_with_manifest(state).0
}

pub(crate) fn build_router_with_manifest(state: Arc<AppState>) -> (Router, Vec<RecordedRoute>) {
    let owner_hosts = Arc::new(crate::auth::OwnerHostCache::new(
        &state.cfg.direct_domain,
        crate::auth::machine_host_names(&state.cfg.allowed_hosts),
    ));
    let mut manifest = Vec::new();
    let router = Router::new()
        .merge(v1_core_routes(&mut manifest))
        .merge(v1_async_routes(&mut manifest))
        .merge(v1_media_routes(&mut manifest))
        .merge(local_owner_routes(&mut manifest))
        .merge(owner_ui_asset_routes(&mut manifest))
        .layer(from_fn_with_state(
            (state.clone(), owner_hosts),
            auth_cors_middleware,
        ))
        .with_state(state);
    (router, manifest)
}

fn v1_core_routes(manifest: &mut Vec<RecordedRoute>) -> Router<Arc<AppState>> {
    RouteGroup::new()
        .route(
            "/api/v1/health",
            &[ProtocolMethod::Get],
            get(crate::v1::handle_v1_health),
        )
        .route(
            "/api/v1/device/code",
            &[ProtocolMethod::Post],
            post(crate::v1::device::handle_v1_device_code),
        )
        .route(
            "/api/v1/device/token",
            &[ProtocolMethod::Post],
            post(crate::v1::device::handle_v1_device_token),
        )
        .route(
            "/api/v1/device/revoke",
            &[ProtocolMethod::Post],
            post(crate::v1::device::handle_v1_device_revoke),
        )
        .route(
            "/api/v1/device/claim",
            &[ProtocolMethod::Post],
            post(crate::v1::device::handle_v1_device_claim),
        )
        .route(
            "/api/v1/me",
            &[ProtocolMethod::Get],
            get(crate::v1::handle_v1_me),
        )
        .route(
            "/api/v1/resolve",
            &[ProtocolMethod::Get],
            get(crate::v1::resolve::handle_v1_resolve),
        )
        .route(
            "/api/v1/diag/download",
            &[ProtocolMethod::Get],
            get(crate::v1::diag::handle_v1_diag_download),
        )
        .finish(manifest)
}

fn v1_async_routes(manifest: &mut Vec<RecordedRoute>) -> Router<Arc<AppState>> {
    RouteGroup::new()
        .route(
            "/api/v1/request",
            &[ProtocolMethod::Post],
            post(crate::v1::requests::handle_v1_request),
        )
        .route(
            "/api/v1/progress",
            &[ProtocolMethod::Get],
            get(crate::v1::requests::handle_v1_progress),
        )
        .route(
            "/api/v1/request/{job_id}",
            &[ProtocolMethod::Delete],
            delete(crate::v1::requests::handle_v1_request_delete),
        )
        .finish(manifest)
}

fn v1_media_routes(manifest: &mut Vec<RecordedRoute>) -> Router<Arc<AppState>> {
    RouteGroup::new()
        .route(
            "/api/v1/hls/{hash}/{file_spec}/{resource}",
            &[ProtocolMethod::Get, ProtocolMethod::Head],
            any(crate::v1::resolve_hls::handle_v1_hls),
        )
        .route(
            "/api/v1/hls/{hash}/{file_spec}/{track}/{resource}",
            &[ProtocolMethod::Get, ProtocolMethod::Head],
            any(crate::v1::resolve_hls::handle_v1_hls_track),
        )
        .route(
            "/api/v1/stream/{hash}/{file_spec}",
            &[ProtocolMethod::Get, ProtocolMethod::Head],
            any(crate::v1::media::handle_v1_stream),
        )
        .route(
            "/api/v1/subtitle/{hash}/{file_spec}/{track}",
            &[ProtocolMethod::Get],
            get(crate::v1::media::handle_v1_subtitle),
        )
        .finish(manifest)
}

fn local_owner_routes(manifest: &mut Vec<RecordedRoute>) -> Router<Arc<AppState>> {
    RouteGroup::new()
        .route(
            "/api/local/state",
            &[ProtocolMethod::Get],
            get(crate::ui::local_auth::handle_local_state),
        )
        .route(
            "/api/local/login",
            &[ProtocolMethod::Post],
            post(crate::ui::local_auth::handle_local_login),
        )
        .route(
            "/api/local/logout",
            &[ProtocolMethod::Post],
            post(crate::ui::local_auth::handle_local_logout),
        )
        .route(
            "/api/local/status",
            &[ProtocolMethod::Get],
            get(crate::ui::handle_api_status),
        )
        .route(
            "/api/local/config",
            &[ProtocolMethod::Post],
            post(crate::ui::handle_api_config_post),
        )
        .route(
            "/api/local/sources",
            &[ProtocolMethod::Get, ProtocolMethod::Post],
            get(crate::search::handle_api_sources_get).post(crate::search::handle_api_sources_post),
        )
        .route(
            "/api/local/tasks",
            &[ProtocolMethod::Get],
            get(crate::ui::local_tasks::handle_local_tasks_get),
        )
        .route(
            "/api/local/tasks/{hash}",
            &[ProtocolMethod::Delete],
            delete(crate::ui::local_tasks::handle_local_task_delete),
        )
        .route(
            "/api/local/devices",
            &[ProtocolMethod::Get],
            get(crate::v1::local_devices::handle_v1_local_devices_get),
        )
        .route(
            "/api/local/device/approve",
            &[ProtocolMethod::Post],
            post(crate::v1::local_devices::handle_v1_local_approve),
        )
        .route(
            "/api/local/device/deny",
            &[ProtocolMethod::Post],
            post(crate::v1::local_devices::handle_v1_local_deny),
        )
        .route(
            "/api/local/device/revoke",
            &[ProtocolMethod::Post],
            post(crate::v1::local_devices::handle_v1_local_revoke),
        )
        .route(
            "/api/local/group/rename",
            &[ProtocolMethod::Post],
            post(crate::v1::local_devices::handle_v1_local_group_rename),
        )
        .route(
            "/api/local/group/revoke",
            &[ProtocolMethod::Post],
            post(crate::v1::local_devices::handle_v1_local_group_revoke),
        )
        .route(
            "/api/local/devices/prune",
            &[ProtocolMethod::Post],
            post(crate::v1::local_devices::handle_v1_local_devices_prune),
        )
        .route(
            "/api/local/events",
            &[ProtocolMethod::Get],
            get(crate::ui::local_tasks::handle_local_events),
        )
        .finish(manifest)
}

fn owner_ui_asset_routes(manifest: &mut Vec<RecordedRoute>) -> Router<Arc<AppState>> {
    RouteGroup::new()
        .route(
            "/",
            &[ProtocolMethod::Get],
            get(crate::ui::handle_index_get),
        )
        .route(
            "/index.html",
            &[ProtocolMethod::Get],
            get(crate::ui::handle_index_get),
        )
        .route(
            "/ui.css",
            &[ProtocolMethod::Get],
            get(crate::ui::handle_css_get),
        )
        .route(
            "/ui-strings.js",
            &[ProtocolMethod::Get],
            get(crate::ui::handle_strings_js_get),
        )
        .route(
            "/ui-devices.js",
            &[ProtocolMethod::Get],
            get(crate::ui::handle_devices_js_get),
        )
        .route(
            "/ui-releases.js",
            &[ProtocolMethod::Get],
            get(crate::ui::handle_releases_js_get),
        )
        .route(
            "/ui-views.js",
            &[ProtocolMethod::Get],
            get(crate::ui::handle_views_js_get),
        )
        .route(
            "/ui-server.js",
            &[ProtocolMethod::Get],
            get(crate::ui::handle_server_js_get),
        )
        .route(
            "/ui-auth.js",
            &[ProtocolMethod::Get],
            get(crate::ui::handle_auth_js_get),
        )
        .route(
            "/ui.js",
            &[ProtocolMethod::Get],
            get(crate::ui::handle_js_get),
        )
        .route(
            "/manifest.webmanifest",
            &[ProtocolMethod::Get],
            get(crate::ui::handle_manifest_get),
        )
        .route(
            "/icon-192.png",
            &[ProtocolMethod::Get],
            get(crate::ui::handle_icon_192_get),
        )
        .finish(manifest)
}

async fn auth_cors_middleware(
    State((st, owner_hosts)): State<(Arc<AppState>, Arc<crate::auth::OwnerHostCache>)>,
    mut req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    let settings = st.db.cached_settings();
    let owner = {
        let urls = st.candidate_urls.read();
        let tls = st.tls_info.borrow();
        owner_hosts.current_with_extra(
            urls.as_ref().map(|g| g.as_slice()).unwrap_or(&[]),
            &settings.custom_url,
            Some(&tls),
        )
    };
    let auth_cfg = crate::auth::AuthConfig::from_runtime(&st.cfg, &settings, owner);
    match crate::auth::enforce_auth_and_cors(&req, &auth_cfg, &st.owner_sessions) {
        Ok(outcome) => {
            req.extensions_mut()
                .insert(crate::auth::OwnerSurfaceVerified(outcome.owner_verified));
            let mut res = next.run(req).await;
            if outcome.with_cors {
                crate::auth::apply_viewer_cors_headers(res.headers_mut());
            }
            res
        }
        Err(resp) => *resp,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use source_protocol::spec::{verify_openapi_route_parity, ASYNC_V1_ROUTES, CORE_V1_ROUTES};

    fn normalize(routes: Vec<RecordedRoute>) -> Vec<(&'static str, Vec<ProtocolMethod>)> {
        let mut out: Vec<(&'static str, Vec<ProtocolMethod>)> = routes
            .into_iter()
            .map(|r| {
                let mut m = r.methods;
                m.sort();
                m.dedup();
                (r.path, m)
            })
            .collect();
        out.sort_by(|a, b| a.0.cmp(b.0));
        out
    }

    #[test]
    fn openapi_and_tracked_router_manifest_have_exact_parity() {
        verify_openapi_route_parity().expect("OpenAPI YAML parity");

        let mut actual_routes = Vec::new();
        let _ = v1_core_routes(&mut actual_routes);
        let _ = v1_async_routes(&mut actual_routes);
        let _ = v1_media_routes(&mut actual_routes);
        let _ = local_owner_routes(&mut actual_routes);
        let _ = owner_ui_asset_routes(&mut actual_routes);

        let mut expected: Vec<(&'static str, Vec<ProtocolMethod>)> = CORE_V1_ROUTES
            .iter()
            .filter(|r| r.path != "/api/v1/library")
            .chain(ASYNC_V1_ROUTES.iter())
            .map(|r| {
                let mut m = r.methods.to_vec();
                m.sort();
                (r.path, m)
            })
            .collect();

        for (path, methods) in [
            (
                "/api/v1/hls/{hash}/{file_spec}/{resource}",
                vec![ProtocolMethod::Get, ProtocolMethod::Head],
            ),
            (
                "/api/v1/hls/{hash}/{file_spec}/{track}/{resource}",
                vec![ProtocolMethod::Get, ProtocolMethod::Head],
            ),
            (
                "/api/v1/stream/{hash}/{file_spec}",
                vec![ProtocolMethod::Get, ProtocolMethod::Head],
            ),
            (
                "/api/v1/subtitle/{hash}/{file_spec}/{track}",
                vec![ProtocolMethod::Get],
            ),
            ("/api/local/state", vec![ProtocolMethod::Get]),
            ("/api/local/login", vec![ProtocolMethod::Post]),
            ("/api/local/logout", vec![ProtocolMethod::Post]),
            ("/api/local/status", vec![ProtocolMethod::Get]),
            ("/api/local/config", vec![ProtocolMethod::Post]),
            (
                "/api/local/sources",
                vec![ProtocolMethod::Get, ProtocolMethod::Post],
            ),
            ("/api/local/tasks", vec![ProtocolMethod::Get]),
            ("/api/local/tasks/{hash}", vec![ProtocolMethod::Delete]),
            ("/api/local/devices", vec![ProtocolMethod::Get]),
            ("/api/local/device/approve", vec![ProtocolMethod::Post]),
            ("/api/local/device/deny", vec![ProtocolMethod::Post]),
            ("/api/local/device/revoke", vec![ProtocolMethod::Post]),
            ("/api/local/group/rename", vec![ProtocolMethod::Post]),
            ("/api/local/group/revoke", vec![ProtocolMethod::Post]),
            ("/api/local/devices/prune", vec![ProtocolMethod::Post]),
            ("/api/local/events", vec![ProtocolMethod::Get]),
            ("/", vec![ProtocolMethod::Get]),
            ("/index.html", vec![ProtocolMethod::Get]),
            ("/ui.css", vec![ProtocolMethod::Get]),
            ("/ui-strings.js", vec![ProtocolMethod::Get]),
            ("/ui-devices.js", vec![ProtocolMethod::Get]),
            ("/ui-releases.js", vec![ProtocolMethod::Get]),
            ("/ui-views.js", vec![ProtocolMethod::Get]),
            ("/ui-server.js", vec![ProtocolMethod::Get]),
            ("/ui-auth.js", vec![ProtocolMethod::Get]),
            ("/ui.js", vec![ProtocolMethod::Get]),
            ("/manifest.webmanifest", vec![ProtocolMethod::Get]),
            ("/icon-192.png", vec![ProtocolMethod::Get]),
        ] {
            let mut m = methods;
            m.sort();
            expected.push((path, m));
        }
        expected.sort_by(|a, b| a.0.cmp(b.0));

        assert_eq!(normalize(actual_routes), expected);
    }
}
