use axum::Json;
use axum::extract::State;
use serde::Serialize;
use std::sync::Arc;
use utoipa::ToSchema;
use web_rs::credentials::CredentialDetails;
pub use web_rs::credentials::{FileKeyInfo, VaultConnectionInfo};

use crate::AppState;
use crate::adapters::r#in::http::auth::AuthContext;
use crate::adapters::r#in::http::error::{ApiError, ErrorBody};
use crate::application::credentials::users_of;

// The credentials configured on this instance, for the UI's Credentials
// page: what each one is, where its secrets come from, whether they resolve
// right now, and what depends on it.
//
// NEVER a secret value. The page answers "is it there, and who needs it" —
// the first questions when a sync fails with an authentication error, or
// before a credential is rotated or removed — and none of that needs a value.
// What it shows is what credentials.yaml already says (variable names, file
// paths, a Vault path) plus a yes/no. Admin-only all the same, like the
// configuration API that holds the same file: a map of where every secret
// lives is not for every key.
//
// All but its name and its users is web-rs's CredentialDetails, shared with
// unified-gitops.

#[derive(Serialize, ToSchema)]
pub struct CredentialInfo {
    pub credential_id: String,
    pub name: String,
    #[serde(flatten)]
    #[schema(inline)]
    pub details: CredentialDetails,
    pub used_by: CredentialUsersInfo,
}

#[derive(Serialize, ToSchema)]
pub struct CredentialUsersInfo {
    /// For a `type: vault` credential: the credentials reading from it
    pub credentials: Vec<String>,
    pub sources: Vec<String>,
    pub projects: Vec<String>,
    /// Whether the LDAP login's service account binds with it
    pub ldap: bool,
}

#[utoipa::path(
    get,
    path = "/api/v1/credentials",
    tag = "Credentials",
    responses(
        (status = 200, description = "Configured credentials: where their secrets come from, whether they resolve now, and what uses them. Never a secret value", body = Vec<CredentialInfo>),
        (status = 403, description = "API key is not admin", body = ErrorBody)
    )
)]
pub async fn list_credentials(
    State(state): State<Arc<AppState>>,
    axum::Extension(auth): axum::Extension<AuthContext>,
) -> Result<Json<Vec<CredentialInfo>>, ApiError> {
    if !auth.permissions.is_admin() {
        return Err(ApiError::admin_only());
    }
    let config = state.config();
    let listed = web_rs::credentials::list(
        &config.credentials,
        state.secrets.as_ref(),
        config.secrets.cache_ttl_seconds,
    )
    .await;
    let credentials = listed
        .into_iter()
        .map(|(id, credential, mut details)| {
            // This service names the token of a Vault here too.
            details.secret_keys = credential.declared_fields();

            let users = users_of(
                id,
                &config.credentials,
                &config.sources,
                &config.projects,
                config.ldap.as_ref(),
            );

            CredentialInfo {
                credential_id: id.clone(),
                name: credential.name.clone(),
                details,
                used_by: CredentialUsersInfo {
                    credentials: users.credentials,
                    sources: users.sources,
                    projects: users.projects,
                    ldap: users.ldap,
                },
            }
        })
        .collect();
    Ok(Json(credentials))
}
