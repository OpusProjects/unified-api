use std::sync::Arc;

use config_rs::keys::{keys_to_apply, swap_keys};
use serde::Serialize;
use utoipa::ToSchema;

use crate::AppState;
use crate::application::config as reload_use_case;
use crate::config::AppConfig;
use crate::ports::config_store::ConfigStorePort;

use super::auth::{ApiKeys, AuthContext, Permissions, ResolvedApiKey, resolve_api_keys};
use super::error::ApiError;

pub use config_rs::{
    ConfigBundle, ConfigFileInfo, ConfigInventory, ConfigRejected, SectionDelta as DeltaInfo,
};

// The configuration directory, over HTTP.
//
// This exists so a configuration-as-code pipeline can PUSH to an instance
// instead of building an image the instance has to PULL. The unit of work is
// the same one the pipeline already has — whole YAML files — and the contract
// is the one it already relies on: a change is validated exactly as
// `--check-config` validates it, as a DIRECTORY, and is refused whole if it
// does not load. Nothing lands half-applied, and an instance that refuses a
// push keeps serving what it had. Stale beats broken, in both directions.
//
// Admin-only, every route, reads included: config.yaml and credentials.yaml
// describe the estate — which systems exist, which variable holds which
// credential — which is exactly what a restricted consumer key has no
// business enumerating.
//
// The routes' logic is config-rs's (the `libs` repository), shared with the
// sibling service: staging, If-Match, ETags, the order validate → commit →
// reload. What is this service's own is below: what its configuration counts,
// what a reload reports and does, and which API keys a configuration leaves
// in force. The handlers carry the OpenAPI annotations and hand each request
// to the shared function for its route.

// ---------------------------------------------------------------- wire types

#[derive(Serialize, ToSchema)]
pub struct ConfigSummary {
    pub sources: usize,
    pub connectors: usize,
    pub hosts: usize,
    pub groups: usize,
    pub views: usize,
    pub credentials: usize,
    pub enrichers: usize,
    pub endpoints: usize,
    pub projects: usize,
    pub api_keys: usize,
}

#[derive(Serialize, ToSchema)]
pub struct ReloadInfo {
    pub generation: u64,
    /// Sections that changed and are now live
    pub applied: Vec<String>,
    /// config.yaml keys this process cannot adopt without a restart. Present
    /// means the write landed and part of it is waiting for one
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub restart_required: Vec<String>,
    pub sources: DeltaInfo,
    pub connectors: DeltaInfo,
    pub views: DeltaInfo,
    pub enrichers: DeltaInfo,
    pub endpoints: DeltaInfo,
    pub projects: DeltaInfo,
    pub credentials: DeltaInfo,
    /// How many API keys are in force after the reload
    pub api_keys: usize,
}

// ------------------------------------------------------------- this service

fn summarize(cfg: &AppConfig) -> ConfigSummary {
    ConfigSummary {
        sources: cfg.sources.len(),
        connectors: cfg.connectors.len(),
        hosts: cfg.hosts.len(),
        groups: cfg.groups.len(),
        views: cfg.views.len(),
        credentials: cfg.credentials.len(),
        enrichers: cfg.enrichers.len(),
        endpoints: cfg.endpoints.len(),
        projects: cfg.projects.len(),
        api_keys: cfg.api_keys.len(),
    }
}

fn reload_info(report: &reload_use_case::ReloadReport, api_keys: usize) -> ReloadInfo {
    ReloadInfo {
        generation: report.generation,
        applied: report.applied.clone(),
        restart_required: report.restart_required.clone(),
        sources: report.sources.clone(),
        connectors: report.connectors.clone(),
        views: report.views.clone(),
        enrichers: report.enrichers.clone(),
        endpoints: report.endpoints.clone(),
        projects: report.projects.clone(),
        credentials: report.credentials.clone(),
        api_keys,
    }
}

// What the shared config routes need from this service, for one request: the
// state, and the API keys in force (an Extension, so a reload can swap them).
struct Host {
    state: Arc<AppState>,
    keys: ApiKeys,
}

impl config_rs::ConfigHost<Permissions> for Host {
    type Config = AppConfig;
    type Summary = ConfigSummary;
    type Prepared = Vec<ResolvedApiKey>;
    type Report = ReloadInfo;

    fn store(&self) -> Option<&Arc<ConfigStorePort>> {
        self.state.config_store.as_ref()
    }

    fn is_admin(&self, permissions: &Permissions) -> bool {
        permissions.is_admin()
    }

    fn generation(&self) -> u64 {
        self.state.reload.generation()
    }

    fn summarize(&self, config: &AppConfig) -> ConfigSummary {
        summarize(config)
    }

    fn pending(&self, config: &AppConfig) -> config_rs::Pending {
        let pending = reload_use_case::pending(&self.state, config);
        config_rs::Pending {
            changed: pending.changed_anything(),
            restart_required: pending.restart_required,
        }
    }

    fn prepare(&self, config: &AppConfig) -> Result<Vec<ResolvedApiKey>, ApiError> {
        keys_to_apply(
            resolve_api_keys(config),
            |keys| super::auth::ldap_requires_keys(config, keys),
            &self.keys,
        )
    }

    fn apply(&self, config: &AppConfig, keys: Vec<ResolvedApiKey>) -> ReloadInfo {
        let report = reload_use_case::apply(&self.state, config);
        let key_count = swap_keys(&self.keys, &self.state.sessions, keys);
        reload_info(&report, key_count)
    }

    fn count(&self, metric: config_rs::ConfigMetric, outcome: &'static str) {
        match metric {
            config_rs::ConfigMetric::Write => {
                metrics::counter!("unified_api_config_writes_total", "outcome" => outcome)
                    .increment(1)
            }
            config_rs::ConfigMetric::Reload => {
                metrics::counter!("unified_api_config_reloads_total", "outcome" => outcome)
                    .increment(1)
            }
        }
    }
}

// ------------------------------------------------------------------ handlers

config_rs::config_handlers! {
    state: Arc<AppState>,
    auth: AuthContext,
    keys: ApiKeys,
    host: Host,
    summary: ConfigSummary,
    report: ReloadInfo,
    file: "Path inside the configuration directory, e.g. sources/acme/src-d42-acme.yaml (slashes allowed)",
}
