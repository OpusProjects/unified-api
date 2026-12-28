use std::collections::HashSet;

use crate::domain::api_key::ApiKeyRole;

// API keys, the middleware that checks them and the browser sessions behind
// it come from auth-rs, shared with unified-gitops, and web-rs puts the
// middleware around the routes; what stays here is what only this service
// has: what a key may touch (Permissions) and how api_keys.yaml becomes keys.
//
// The shared types are generic over the permissions type. These aliases fix
// it to ours, so the rest of the service names them as before.
pub use auth_rs::http::{AuthMethod, BrowserIdentity};

// A configured key with its secret already resolved from the environment
// (main.rs does the resolution at the boundary; nothing here touches env vars).
// Its `id` is its `name` in the api_keys item — what a peer is recorded under
// when it pushes the federation map; its `name` is the label.
pub type ResolvedApiKey = auth_rs::http::ResolvedApiKey<Permissions>;
pub type ApiKeyRegistry = auth_rs::http::ApiKeyRegistry<Permissions>;
pub type ApiKeys = auth_rs::http::ApiKeys<Permissions>;
pub type AuthContext = auth_rs::http::AuthContext<Permissions>;

// What a caller is allowed to touch. Admin sees everything; Scoped only the
// listed ids. HashSet instead of Vec: `contains` is O(1) and the lists are
// checked on every request.
#[derive(Clone, Debug)]
pub enum Permissions {
    Admin,
    Scoped {
        sources: HashSet<String>,
        endpoints: HashSet<String>,
    },
}

// What an instance with no API keys grants every caller.
impl auth_rs::http::Permission for Permissions {
    fn admin() -> Self {
        Permissions::Admin
    }
}

impl Permissions {
    // Operational routes (project sync, listing projects) are admin-only:
    // they are deploy tooling, not consumer data access.
    pub fn is_admin(&self) -> bool {
        matches!(self, Permissions::Admin)
    }

    pub fn allows_source(&self, id: &str) -> bool {
        match self {
            Permissions::Admin => true,
            Permissions::Scoped { sources, .. } => sources.contains(id),
        }
    }

    pub fn allows_endpoint(&self, id: &str) -> bool {
        match self {
            Permissions::Admin => true,
            Permissions::Scoped { endpoints, .. } => endpoints.contains(id),
        }
    }
}

// Turn api_keys.yaml definitions into runtime keys by reading each declared
// env var. A declared-but-missing env var is a hard error: the alternative
// (skip the key with a warn) means a typo silently locks a consumer out. The
// legacy UNIFIED_API_KEY, if set, joins as an admin key — existing
// deployments keep working unchanged.
//
// In the adapter that owns the keys rather than in main, because a
// configuration reload has to do exactly this again, against the file it just
// accepted, and a second copy of the rules is a second set of rules.
pub fn resolve_api_keys(cfg: &crate::config::AppConfig) -> Result<Vec<ResolvedApiKey>, String> {
    let declared = cfg
        .api_keys
        .iter()
        .map(|(id, def)| auth_rs::http::DeclaredApiKey {
            id,
            name: &def.name,
            env_var: Some(def.env_var()),
            permissions: match def.role {
                ApiKeyRole::Admin => Permissions::Admin,
                ApiKeyRole::Restricted => Permissions::Scoped {
                    sources: def.sources.iter().cloned().collect(),
                    endpoints: def.endpoints.iter().cloned().collect(),
                },
            },
        });
    auth_rs::http::resolve_api_keys(declared, "UNIFIED_API_KEY")
}

// LDAP login without a single API key is refused outright: with no keys the
// API runs OPEN and never consults a session, so the sign-in page would
// protect nothing. Checked where keys are resolved: at start-up (the process
// will not run) and before a reload is committed (it is refused).
pub fn ldap_requires_keys(
    cfg: &crate::config::AppConfig,
    keys: &[ResolvedApiKey],
) -> Result<(), String> {
    auth_rs::http::ldap_requires_keys(cfg.server.ui.ldap.as_ref(), keys)
}

#[cfg(test)]
mod tests {
    use super::*;

    // An LDAP-only instance would run open (no key = no authentication), so
    // the combination is refused; one key is enough to close it.
    #[test]
    fn ldap_without_any_api_key_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.yaml"),
            "server:\n  host: \"127.0.0.1\"\n  port: 9090\n  ui:\n    enabled: true\n    ldap:\n      \
             url: \"ldaps://ldap.example.com\"\n      bind_credential: cred-ldap\n      search_base: \"DC=x\"\n      \
             access:\n        - name: ops\n          groups: [DL-ops]\n          role: admin\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("credentials.yaml"),
            "credentials:\n  - name: cred-ldap\n    description: \"LDAP\"\n    type: username_password\n    env_prefix: \"LDAP\"\n",
        )
        .unwrap();
        let cfg = crate::config::load_config(dir.path().to_str().unwrap()).unwrap();

        let err = ldap_requires_keys(&cfg, &[]).expect_err("no key with LDAP is refused");
        assert!(err.contains("no authentication"), "{err}");

        let key = ResolvedApiKey {
            id: "admin".to_string(),
            name: "admin".to_string(),
            secret: "s".to_string(),
            permissions: Permissions::Admin,
        };
        assert!(ldap_requires_keys(&cfg, &[key]).is_ok());
    }

    #[test]
    fn scoped_permissions_only_allow_listed_ids() {
        let perms = Permissions::Scoped {
            sources: ["src-a".to_string()].into_iter().collect(),
            endpoints: ["ep-a".to_string()].into_iter().collect(),
        };
        assert!(perms.allows_source("src-a"));
        assert!(!perms.allows_source("src-b"));
        assert!(perms.allows_endpoint("ep-a"));
        assert!(!perms.allows_endpoint("ep-b"));
    }

    #[test]
    fn admin_permissions_allow_everything() {
        assert!(Permissions::Admin.allows_source("anything"));
        assert!(Permissions::Admin.allows_endpoint("anything"));
    }
}
