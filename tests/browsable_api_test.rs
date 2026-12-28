use axum::body::Body;
use axum::http::{Request, StatusCode};
use std::collections::HashMap;
use tower::ServiceExt;
use unified_api::adapters::r#in::http::auth::{Permissions, ResolvedApiKey};
use unified_api::domain::source::{ConnectorType, Source, TtlOverrides};
use unified_api::domain::sync_mode::SyncMode;

// The browsable API, end to end through the real router.
//
// The thing worth protecting here is not that the pages are pretty: it is that

fn app_with_ui(enabled: bool) -> axum::Router {
    let ui = unified_api::config::UiConfig {
        enabled,
        ..Default::default()
    };
    unified_api::AppBuilder::new()
        .sources(HashMap::new())
        .ui(ui)
        .build()
}

async fn get(app: axum::Router, uri: &str, accept: &str) -> (StatusCode, String, String) {
    let resp = app
        .oneshot(
            Request::builder()
                .uri(uri)
                .header("accept", accept)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let content_type = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        content_type,
        String::from_utf8_lossy(&bytes).to_string(),
    )
}

#[tokio::test]
async fn with_the_ui_off_a_browser_still_gets_json() {
    let app = app_with_ui(false);
    let (status, content_type, body) = get(app, "/api/v1/sources", "text/html").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        content_type.starts_with("application/json"),
        "content-type was {content_type}"
    );
    assert!(body.starts_with('['));
}

#[tokio::test]
async fn with_the_ui_off_there_is_no_login_form() {
    let app = app_with_ui(false);
    let (status, _, _) = get(app.clone(), "/api/v1/login", "text/html").await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a deployment that did not ask for the UI must not grow a login page"
    );
    let (status, _, _) = get(app, "/api/v1/logout", "text/html").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn with_the_ui_on_a_browser_gets_a_page() {
    let app = app_with_ui(true);
    let (status, content_type, body) = get(app, "/api/v1/sources", "text/html").await;
    assert_eq!(status, StatusCode::OK);
    assert!(content_type.starts_with("text/html"));
    assert!(body.contains("<!DOCTYPE html>"));
}

// The same route, the same data, decided by one header.
#[tokio::test]
async fn a_json_client_is_unaffected_either_way() {
    for enabled in [false, true] {
        let app = app_with_ui(enabled);
        let (status, content_type, body) = get(app, "/api/v1/sources", "application/json").await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            content_type.starts_with("application/json"),
            "ui.enabled={enabled} gave {content_type}"
        );
        assert!(body.starts_with('['));
    }
}

#[tokio::test]
async fn a_rendered_page_is_never_cached_and_never_framed() {
    let app = app_with_ui(true);
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/sources")
                .header("accept", "text/html")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    let header = |name: &str| {
        resp.headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string()
    };

    assert!(
        header("cache-control").contains("no-store"),
        "a page carrying a CSRF token must not be storable by a shared cache"
    );
    assert!(header("content-security-policy").contains("frame-ancestors 'none'"));
}

#[tokio::test]
async fn the_index_lists_the_collections() {
    let app = app_with_ui(false);
    let (status, _, body) = get(app, "/api/v1/", "application/json").await;
    assert_eq!(status, StatusCode::OK);
    let index: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(index["sources"], "/api/v1/sources");
    assert_eq!(index["enrichers"], "/api/v1/enrichers");
    assert_eq!(index["version"], env!("CARGO_PKG_VERSION"));

    // Without a trailing slash too: nobody should have to guess ours
    let app = app_with_ui(false);
    let (status, _, _) = get(app, "/api/v1", "application/json").await;
    assert_eq!(status, StatusCode::OK);
}

// A source that the test inventory script answers for.
fn source() -> Source {
    Source {
        name: "Test Source".to_string(),
        project_id: Some("test".to_string()),
        script_path: "tests/adapters/out/connectors/inventory.py".to_string(),
        script_args: vec![],
        host_args: vec![],
        host_sync_updates_group_vars: false,
        hosts_from_source: None,
        connector: "script-test".to_string(),
        connector_type: ConnectorType::Script,
        ssh_location: None,
        sync_mode: SyncMode::Replace,
        credential_ids: vec![],
        schedule: None,
        sync_interval_seconds: None,
        ttl_seconds: 3600,
        timeout_seconds: 300,
        ttl_overrides: TtlOverrides::default(),
        allow_on_demand_refresh: false,
        advertise_scope: None,
        config: HashMap::new(),
    }
}

// Sends a request the way a signed-in browser does, a form for a POST.
async fn browse(
    app: &axum::Router,
    method: &str,
    uri: &str,
    cookie: &str,
    form: &str,
) -> axum::response::Response {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("accept", "text/html")
        .header("cookie", cookie)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(form.to_string()))
        .unwrap();
    app.clone().oneshot(request).await.unwrap()
}

// The cookie a response sets, as the browser sends it back.
fn cookie_set(resp: &axum::response::Response, name: &str) -> String {
    let set = resp.headers().get_all("set-cookie").iter();
    set.filter_map(|cookie| cookie.to_str().ok()?.split(';').next())
        .find(|cookie| cookie.starts_with(name))
        .expect("the cookie is set")
        .to_string()
}

// The value of the hidden input of a page that comes after `from`.
fn hidden(page: &str, from: &str, name: &str) -> String {
    let page = &page[page.find(from).expect("the page has the form")..];
    let (_, value) = page
        .split_once(&format!("name=\"{name}\" value=\""))
        .expect("the form has the input");
    value.split('"').next().unwrap().to_string()
}

async fn page_of(resp: axum::response::Response) -> String {
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8_lossy(&bytes).to_string()
}

// A form can only POST, so the button says in its body that it deletes. The
// route has no POST of its own: only the translation makes it answer.
#[tokio::test]
async fn the_evict_button_of_a_source_drops_its_cache() {
    let app = unified_api::AppBuilder::new()
        .sources(HashMap::from([("src-test".to_string(), source())]))
        .ui(unified_api::config::UiConfig {
            enabled: true,
            ..Default::default()
        })
        .api_keys(vec![ResolvedApiKey {
            id: "ops".to_string(),
            name: "ops".to_string(),
            secret: "ops-secret".to_string(),
            permissions: Permissions::Admin,
        }])
        .build();

    // Sign in
    let login = browse(&app, "GET", "/api/v1/login", "", "").await;
    let challenge = cookie_set(&login, "uapi_login");
    let (_, token) = challenge.split_once('=').unwrap();
    let form = format!("key=ops-secret&_csrf={token}");
    let signed_in = browse(&app, "POST", "/api/v1/login", &challenge, &form).await;
    let session = cookie_set(&signed_in, "uapi_session");

    // Fill the cache with the Sync button's own request
    let uri = "/api/v1/sources/src-test";
    let sources = page_of(browse(&app, "GET", uri, &session, "").await).await;
    let form = format!("_csrf={}", hidden(&sources, "<form", "_csrf"));
    let synced = browse(&app, "POST", &format!("{uri}/sync"), &session, &form).await;
    assert_eq!(synced.status(), StatusCode::OK);

    // Press the button of the page, with what the page put in its form
    let page = page_of(browse(&app, "GET", uri, &session, "").await).await;
    let form = format!(
        "_csrf={}&_method={}",
        hidden(&page, "<form class=\"action\"", "_csrf"),
        hidden(&page, "<form class=\"action\"", "_method")
    );
    let evicted = browse(&app, "POST", uri, &session, &form).await;
    assert_eq!(evicted.status(), StatusCode::OK);
    let evicted = page_of(evicted).await;
    assert!(evicted.contains("hosts_dropped"), "{evicted}");
    let again = browse(&app, "POST", uri, &session, &form).await;
    assert_eq!(again.status(), StatusCode::NOT_FOUND, "nothing is cached");
}
