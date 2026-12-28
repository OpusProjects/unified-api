use std::sync::Arc;

use axum::http::HeaderValue;
use axum::{
    Router, middleware,
    response::{IntoResponse, Redirect},
    routing::{get, post, put},
};
use tower_http::compression::CompressionLayer;
use tower_http::cors::{Any, CorsLayer};
use tower_http::request_id::{
    MakeRequestId, PropagateRequestIdLayer, RequestId, SetRequestIdLayer,
};
use tower_http::trace::{DefaultOnResponse, TraceLayer};
use tracing::{Level, warn};
use utoipa::OpenApi;
use utoipa_swagger_ui::{Config, SwaggerUi};

use crate::AppState;
use crate::adapters::r#in::http;
use crate::adapters::r#in::http::auth::{ApiKeyRegistry, ApiKeys};
use crate::adapters::r#in::http::openapi::ApiDoc;
use crate::adapters::r#in::http::session::Sessions;

// Build the complete router: API routes (protected by API keys if
// configured), public health probes, and Swagger UI.
pub fn create_router(state: Arc<AppState>, api_keys: Arc<ApiKeyRegistry>) -> Router<()> {
    // The store lives on the state so the configuration handlers can reach it
    // through State rather than being handed it: a reload revokes keys, and
    // revoking a key has to end its browser sessions in the same breath.
    let sessions = Arc::clone(&state.sessions);
    let api_routes = Router::new()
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

    // Everything the browsable API adds is behind one flag, and it is OFF
    // unless asked for. A deployment that upgrades and wants nothing to do
    // with browsers gets exactly the router it had: no login form, no cookie
    // credential, no HTML renderer, no method override.
    let ui = state.ui.clone();

    // "Stay signed in". Behind the key middleware, unlike the sign-in below:
    // only a live session can be extended, and only with its CSRF token.
    let api_routes = if ui.enabled {
        api_routes.route("/api/v1/session/extend", post(http::login::extend))
    } else {
        api_routes
    };

    let api_routes = api_routes
        .layer(middleware::from_fn(http::auth::require_api_key))
        .layer(axum::Extension(ApiKeys::new(Arc::clone(&api_keys))));

    let api_routes = if ui.enabled {
        api_routes
            .layer(axum::Extension(Sessions::new(Arc::clone(&sessions))))
            // Outside the key middleware: it lifts a browser form's CSRF token
            // and _method out of the body before auth needs them.
            .layer(middleware::from_fn(http::session::form_action))
            // Outside the key middleware, so a browser that has not
            // authenticated gets a page saying so rather than a JSON body it
            // renders as raw text. Inside the compression layer added further
            // down, so the HTML is gzipped like every other response.
            .layer(middleware::from_fn_with_state(
                http::html::site(),
                web_rs::pages::negotiate,
            ))
    } else {
        api_routes
    };

    // /metrics is always registered on the PUBLIC router; whether it needs a
    // key is the handler's per-scrape decision (server.metrics_require_auth,
    // read from the current snapshot), which is what lets a reload flip it.
    // It carries the key registry itself, since the auth middleware only
    // wraps the group above.
    // The session store too: with metrics_require_auth on, a signed-in
    // browser (the UI's Metrics and Overview pages) is let in by its session,
    // as it is everywhere else.
    let metrics_route = Router::new()
        .route("/metrics", get(http::metrics::metrics))
        .layer(axum::Extension(ApiKeys::new(Arc::clone(&api_keys))))
        .layer(axum::Extension(Sessions::new(Arc::clone(&sessions))));

    // The built UI, when this instance serves one (server.ui.assets_dir, and
    // only with the browsable UI on: it signs in through the login page).
    let ui_assets = ui.assets_dir.as_ref().filter(|_| ui.enabled).map(|dir| {
        http::ui_assets::UiAssets::new(dir, http::session::COOKIE_NAME)
            .with_gate(Arc::clone(&api_keys), Arc::clone(&sessions))
    });
    let metrics_route = match &ui_assets {
        Some(assets) => metrics_route.layer(middleware::from_fn_with_state(
            assets.clone(),
            http::ui_assets::page_for_browsers,
        )),
        None => metrics_route,
    };

    // Login is public by necessity: a page that asks for a credential cannot
    // require one. It carries the key registry and the session store itself,
    // since the auth middleware wraps only the group above.
    // Logout is POST only: a state change does not belong on a GET, where a
    // prefetch, an <img> or a link in someone else's page can reach it.
    let login_routes = if ui.enabled {
        Router::new()
            .route(
                "/api/v1/login",
                get(http::login::login_form).post(http::login::login_submit),
            )
            .route("/api/v1/logout", post(http::login::logout))
            .layer(axum::Extension(ApiKeys::new(Arc::clone(&api_keys))))
            .layer(axum::Extension(Sessions::new(Arc::clone(&sessions))))
            .layer(axum::Extension(http::login::SessionTtl(
                std::time::Duration::from_secs(ui.session_ttl_seconds),
            )))
    } else {
        Router::new()
    };

    // "/" is the UI when there is one (the fallback below serves its
    // index.html), and the API's documentation otherwise.
    let router = Router::new()
        .route("/healthz", get(http::health::healthz))
        .route("/readyz", get(http::health::readyz));
    let router = match &ui_assets {
        Some(_) => router,
        None => router.route("/", get(|| async { Redirect::permanent("/swagger-ui/") })),
    };

    // The CORS and body-limit middlewares below read their reloadable
    // settings from the state; kept as clones because with_state consumes
    // the original.
    let cors_state = Arc::clone(&state);
    let body_limit_state = Arc::clone(&state);
    let router = router
        .merge(metrics_route)
        .merge(login_routes)
        .merge(api_routes)
        .merge(
            SwaggerUi::new("/swagger-ui")
                .url("/api-docs/openapi.json", ApiDoc::openapi())
                .config(swagger_config()),
        )
        .with_state(state);
    // Everything no route matched: the UI's files and pages (ui_assets keeps
    // unmatched API paths a JSON 404).
    let router = match ui_assets {
        Some(assets) => {
            router.fallback(axum::routing::any(http::ui_assets::serve).with_state(assets))
        }
        None => router,
    };

    // The request body limit, from the current snapshot per request — which
    // is what makes server.max_body_bytes reloadable (a DefaultBodyLimit
    // layer would freeze the boot value into the router). The middleware
    // also gives the 413 the standard {"error": ...} body naming the setting
    // and the limit that actually refused the body.
    let router = router.layer(middleware::from_fn_with_state(body_limit_state, body_limit));

    // CORS as a per-request middleware reading the CURRENT snapshot, which is
    // what makes server.cors_allowed_origins reloadable — the old CorsLayer
    // was built into the router once. No configured origins = a plain
    // passthrough, no CORS headers at all (the documented default for
    // server-to-server consumers).
    let router = router.layer(middleware::from_fn_with_state(
        Arc::clone(&cors_state),
        cors,
    ));

    // Request metrics sit inside the compression layer, so the histogram
    // measures handler latency — what the service did — rather than handler
    // plus gzip of the response body.
    let router = router.layer(middleware::from_fn(|request, next| {
        metrics_rs::track_requests("unified_api", request, next)
    }));

    // Gzip responses when the client sends Accept-Encoding: gzip (clients
    // that don't are served identity bytes, unchanged). Inventory JSON
    // repeats the same var names for every host, so it compresses ~10x —
    // for WAN consumers (remote federation) transfer time dominates, and
    // this trades a little CPU for most of that.
    let router = router.layer(CompressionLayer::new());

    // The response echoes the request id (inside the trace layer: it copies
    // the id the Set layer below has already assigned).
    let router = router.layer(PropagateRequestIdLayer::x_request_id());

    // One span + response log per request (method, path, status, latency) at
    // INFO, so there are access logs, not just business logs. The span also
    // carries the request id and — filled in by the auth middleware once it
    // knows — the authenticated key's name, so a log line answers WHO did
    // what and an error report quoting an id finds its exact line. Tune
    // verbosity with RUST_LOG (e.g. tower_http=debug for bodies).
    let router = router.layer(
        TraceLayer::new_for_http()
            .make_span_with(|request: &axum::http::Request<axum::body::Body>| {
                let request_id = request
                    .headers()
                    .get("x-request-id")
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or("-");
                tracing::info_span!(
                    "request",
                    method = %request.method(),
                    uri = %request.uri(),
                    version = ?request.version(),
                    request_id = %request_id,
                    key_name = tracing::field::Empty,
                )
            })
            .on_response(DefaultOnResponse::new().level(Level::INFO)),
    );

    // Outermost: assign the request id before anything can log it. A
    // client-provided x-request-id is kept (the layer only fills the header
    // when absent), so a consumer can stitch our lines into its own trace.
    router.layer(SetRequestIdLayer::x_request_id(CounterRequestId::default()))
}

// Request ids from a process-wide counter, not a UUID: the id only needs to
// be unique within one process's log stream (grep it, read the request's
// whole story), a counter does that with no new dependency, and ordered ids
// sort by arrival — useful in themselves. Restarts reuse ids; logs carry
// timestamps, so collisions across boots do not confuse a search bounded to
// an incident window.
#[derive(Clone, Default)]
struct CounterRequestId {
    counter: Arc<std::sync::atomic::AtomicU64>,
}

impl MakeRequestId for CounterRequestId {
    fn make_request_id<B>(&mut self, _request: &axum::http::Request<B>) -> Option<RequestId> {
        let id = self
            .counter
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        HeaderValue::from_str(&format!("req-{}", id))
            .ok()
            .map(RequestId::new)
    }
}

// Swagger UI colours every response with highlight.js, which turns the body
// into one DOM node per token. An enterprise dataset (2000 hosts is ~10MB of
// JSON) becomes millions of nodes and the tab stops responding — the server
// answered in milliseconds and the browser never finishes painting it. With
// highlighting off the body is a single <pre>: no colours, but it renders.
//
// This is a property of the UI, not of the response, so it has to be fixed
// here: pagination (?limit=) only helps the caller who remembers to ask for
// it, and routes whose body is script-defined (output endpoints) can't
// paginate at all.
fn swagger_config() -> Config<'static> {
    // Urls are left empty on purpose: the axum adapter fills them in from
    // SwaggerUi::url(), so the spec URL stays declared in one place above.
    Config::default().with_syntax_highlight(false)
}

// Enforce the request body limit from the current configuration snapshot —
// the same per-request layer technique as `cors` below. axum's
// DefaultBodyLimit is wrapped around the rest of the stack via oneshot, so
// the extractors see exactly the limit mechanism they always did; only the
// value now comes from the snapshot. The 413 rewrite is safe unconditionally
// because no handler answers 413 itself.
async fn body_limit(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    request: axum::extract::Request,
    next: middleware::Next,
) -> axum::response::Response {
    let limit = state.config().max_body_bytes;

    let mut next = Some(next);
    let service = tower::service_fn(move |request: axum::extract::Request| {
        let next = next.take().expect("oneshot calls the service exactly once");
        async move { Ok::<_, std::convert::Infallible>(next.run(request).await) }
    });
    use tower::Layer as _;
    use tower::ServiceExt as _;
    let response = match axum::extract::DefaultBodyLimit::max(limit)
        .layer(service)
        .oneshot(request)
        .await
    {
        Ok(response) => response,
        Err(never) => match never {},
    };

    if response.status() == axum::http::StatusCode::PAYLOAD_TOO_LARGE {
        return http::error::ApiError::new(
            axum::http::StatusCode::PAYLOAD_TOO_LARGE,
            format!(
                "request body exceeds server.max_body_bytes ({} bytes)",
                limit
            ),
        )
        .into_response();
    }
    response
}

// Apply CORS from the current configuration snapshot. Reuses tower-http's
// CorsLayer per request instead of reimplementing the protocol: the layer is
// built from the snapshot and wrapped around the rest of the stack via
// oneshot, so preflight handling, the allow-* headers and vary behave exactly
// as the build-time layer did. Building it per request costs parsing a
// handful of origin strings — nothing next to the request itself.
async fn cors(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    request: axum::extract::Request,
    next: middleware::Next,
) -> axum::response::Response {
    let Some(layer) = cors_layer(&state.config().cors_allowed_origins) else {
        return next.run(request).await;
    };

    // `next.run` consumes `next`, but service_fn wants an FnMut; Option::take
    // bridges the two, and oneshot guarantees the single call that makes the
    // expect unreachable.
    let mut next = Some(next);
    let service = tower::service_fn(move |request: axum::extract::Request| {
        let next = next.take().expect("oneshot calls the service exactly once");
        async move { Ok::<_, std::convert::Infallible>(next.run(request).await) }
    });
    use tower::Layer as _;
    use tower::ServiceExt as _;
    match layer.layer(service).oneshot(request).await {
        Ok(response) => response,
        Err(never) => match never {},
    }
}

fn cors_layer(origins: &[String]) -> Option<CorsLayer> {
    if origins.is_empty() {
        return None;
    }

    let layer = if origins.iter().any(|o| o == "*") {
        CorsLayer::new().allow_origin(Any)
    } else {
        // Parse each origin, warning (not silently dropping) on a bad one so a
        // typo in config.yaml doesn't fail closed with no explanation.
        let list: Vec<HeaderValue> = origins
            .iter()
            .filter_map(|o| match o.parse() {
                Ok(value) => Some(value),
                Err(_) => {
                    warn!(origin = %o, "ignoring invalid CORS origin");
                    None
                }
            })
            .collect();
        CorsLayer::new().allow_origin(list)
    };

    Some(layer.allow_methods(Any).allow_headers(Any))
}
