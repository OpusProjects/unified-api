use crate::adapters::r#in::http::auth::Permissions;

// Browser sessions, for the browsable API: the store, its tokens and cookie,
// CSRF, and the layer that turns a browser form into an API request come from
// auth-rs, shared with unified-gitops. What is ours is the cookie's name
// and the permissions a session holds.
//
// Why a session at all, when the API already has keys: Swagger's Authorize
// button works because Swagger never navigates — it holds the key in
// JavaScript and attaches it to the `fetch` calls it makes itself. A browsable
// API is the opposite. Every click is a document navigation, and a document
// navigation carries no custom headers. That is the whole reason AWX has a
// login form and a session cookie rather than a header box.
pub const COOKIE_NAME: &str = "uapi_session";

pub type SessionStore = auth_rs::http::SessionStore<Permissions>;
pub type Sessions = auth_rs::http::Sessions<Permissions>;
