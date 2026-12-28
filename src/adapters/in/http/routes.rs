use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::{
    Router, middleware,
    routing::{get, post, put},
};
use web_rs::router::{App, BrowserUi, LiveSettings};

use crate::AppState;
use crate::adapters::r#in::http;
use crate::adapters::r#in::http::auth::ApiKeyRegistry;

// What a reload changes without a new router: web-rs asks for both on every
// request, and the answer is the current configuration snapshot.
impl LiveSettings for AppState {
    fn max_body_bytes(&self) -> usize {
        self.config().max_body_bytes
    }

    fn cors_allowed_origins(&self) -> Vec<String> {
        self.config().cors_allowed_origins.clone()
    }
}

// Build the complete router: API routes (protected by API keys if
// configured), public health probes, and Swagger UI.
//
// Only the routes are this service's own. What goes around them (the key
// check, sign-in, the browsable pages, the web UI, CORS, the body limit,
// compression, the access log) is web-rs's App, shared with unified-gitops.
pub fn create_router(state: Arc<AppState>, api_keys: Arc<ApiKeyRegistry>) -> Router<()> {
    let api = Router::new()
        // The root of the API: where someone who knows no routes starts.
        // Both spellings, because axum matches paths literally and a person
        // typing the address in a browser has no reason to guess our trailing
        // slash — getting a 404 from the one route whose job is discovery
        // would be a poor joke.
        .route("/api/v1", get(http::index::api_index))
        .route("/api/v1/", get(http::index::api_index))
        .route("/api/v1/sources", get(http::sources::list_cached_sources))
        .route(
            "/api/v1/sources/{id}/dataset",
            get(http::sources::get_source_dataset),
        )
        .route(
            "/api/v1/sources/{id}",
            get(http::detail::get_source).delete(http::cache::evict_source),
        )
        .route(
            "/api/v1/sources/{id}/groups",
            get(http::sources::list_source_groups),
        )
        .route(
            "/api/v1/sources/{id}/groups/{group}",
            get(http::sources::get_source_group),
        )
        .route(
            "/api/v1/sources/{id}/hosts",
            get(http::sources::list_source_hosts),
        )
        .route("/api/v1/sources/{id}/sync", post(http::sync::sync_source))
        .route(
            "/api/v1/sources/{id}/status",
            get(http::sources::source_status),
        )
        .route("/api/v1/sources/{id}/scope", get(http::scope::source_scope))
        .route(
            "/api/v1/sources/{id}/hosts/{hostname}",
            put(http::hosts::put_host).delete(http::hosts::delete_host),
        )
        .route("/api/v1/enrichers", get(http::enrichers::list_enrichers))
        .route(
            "/api/v1/enrichers/{id}/run",
            post(http::enrichers::run_enricher),
        )
        .route("/api/v1/endpoints", get(http::endpoints::list_endpoints))
        .route(
            "/api/v1/endpoints/{id}",
            post(http::endpoints::run_endpoint).get(http::endpoints::run_endpoint_get),
        )
        .route(
            "/api/v1/endpoints/{id}/counts",
            get(http::endpoints::endpoint_counts),
        )
        .route("/api/v1/projects", get(http::projects::list_projects))
        .route("/api/v1/connectors", get(http::connectors::list_connectors))
        .route(
            "/api/v1/connectors/{id}",
            get(http::connectors::get_connector),
        )
        .route("/api/v1/settings", get(http::settings::get_settings))
        .route("/api/v1/hosts/search", get(http::host_search::search_hosts))
        .route(
            "/api/v1/credentials",
            get(http::credentials::list_credentials),
        )
        .route("/api/v1/auth", get(http::users::get_auth))
        .route("/api/v1/topology", get(http::topology::get_topology))
        .route(
            "/api/v1/topology/federation",
            get(http::topology::get_federation).put(http::topology::put_federation),
        )
        .route(
            "/api/v1/projects/{id}/sync",
            post(http::projects::sync_project_now),
        )
        // The configuration directory itself. The two static segments and the
        // {file} capture coexist because a static segment wins the match —
        // there is no configuration file called "reload" or "validate", and
        // even if someone made one, the route would still be the route.
        .route(
            "/api/v1/config",
            get(http::config::get_config).put(http::config::put_config),
        )
        .route(
            "/api/v1/config/validate",
            post(http::config::validate_config),
        )
        .route("/api/v1/config/reload", post(http::config::reload_config))
        // `{*file}`: a configuration file may sit in folders, so the capture
        // takes the rest of the path, slashes included.
        .route(
            "/api/v1/config/{*file}",
            get(http::config::get_config_file)
                .put(http::config::put_config_file)
                .delete(http::config::delete_config_file),
        );

    App {
        site: http::html::site(),
        api_keys,
        sessions: Arc::clone(&state.sessions),
        // Everything the browsable API adds is behind one flag, and it is OFF
        // unless asked for. A deployment that upgrades and wants nothing to do
        // with browsers has no login form, no cookie credential, no HTML
        // renderer and no method override.
        browser: state.ui.enabled.then(|| BrowserUi {
            assets_dir: state.ui.assets_dir.as_ref().map(PathBuf::from),
            session_ttl: Duration::from_secs(state.ui.session_ttl_seconds),
        }),
        api,
        public: Router::new()
            .route("/healthz", get(http::health::healthz))
            .route("/readyz", get(http::health::readyz)),
        // Always public here: whether it needs a key is the handler's decision
        // on every scrape (server.metrics_require_auth), which is what lets a
        // reload flip it.
        metrics: get(http::metrics::metrics),
        login: get(http::login::login_form).post(http::login::login_submit),
    }
    .into_router(
        state,
        middleware::from_fn(|request, next| {
            metrics_rs::track_requests("unified_api", request, next)
        }),
    )
}
