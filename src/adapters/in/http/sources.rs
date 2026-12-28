use axum::Extension;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use utoipa::{IntoParams, ToSchema};

use std::borrow::Cow;
use std::hash::{DefaultHasher, Hash, Hasher};

use crate::AppState;
use crate::adapters::r#in::http::auth::AuthContext;
use crate::adapters::r#in::http::error::{ApiError, ErrorBody, SourceErrors};
use crate::adapters::r#in::http::index;
use crate::adapters::r#in::http::views;
use crate::application::refresh::{RefreshOutcome, refresh_hosts};
use crate::domain::cache_entry::CacheEntry;
use crate::domain::dataset::{Group, HostVars};
use crate::domain::group_trim;
use crate::domain::host_filter::HostFilter;
use crate::domain::inherit::{self, GroupRef, Inherited};
use crate::domain::sync_health::SyncHealth;
use crate::domain::var_path::VarSelect;

// Read from the sources cache: list, full dataset, and per-host status.
// Write operations live in sync.rs, enrichers.rs, and hosts.rs.
//
// Authorization pattern used by every handler that takes an id: the auth
// middleware already verified WHO calls (AuthContext in the extensions);
// each handler checks whether that identity may touch THIS id and answers
// 403 Forbidden if not. List endpoints filter instead of failing: a scoped
// key sees its slice of the world, not an error.

// Resolve the ?host= / ?group= filter into the hostnames it selects, sorted
// and deduplicated.
//
// Shared by /dataset and /status because the two must answer the same filter
// the same way, and twice they had not: only the dataset path deduplicated its
// selection, and until recently both refused an unmatched group with 404 while
// an unmatched host returned an empty result. One implementation removes the
// room for a third divergence.
//
// Neither input is unique: a group's member list can name a host twice (a
// connector emitting it under two nested groups that get merged), and
// ?host=a,a is a query a caller can build. Sorting also gives the callers
// their ordering for free — /status needs no separate sort, and /dataset's
// limit/offset pages stay stable.
//
// A filter matching nothing yields an empty selection, never an error: 404 on
// these routes means the SOURCE is not in the cache, which both callers check
// before getting here.
// The non-empty, trimmed entries of a comma-separated parameter.
pub(super) fn comma_names(raw: &str) -> impl Iterator<Item = &str> {
    raw.split(',').map(str::trim).filter(|n| !n.is_empty())
}

// How the response shapes vars: on hosts, only `fields` when given, then
// without `exclude_fields`; on groups, without `exclude_fields` — a var left
// on a group reaches its members when the consumer resolves the inventory,
// the same rule the builtin endpoints follow. Built once per request, and
// borrowed through when neither is set, so the common read clones nothing.
// The vars a request can read through a host's groups: the ones it returns and
// the ones it filters by.
pub(super) fn inheritable<'a>(
    fields: Option<&'a str>,
    host_filter: &'a HostFilter,
) -> impl Iterator<Item = &'a str> {
    fields
        .into_iter()
        .flat_map(comma_names)
        .chain(host_filter.keys())
}

pub(super) struct VarShape<'p> {
    select: VarSelect<'p>,
}

impl<'p> VarShape<'p> {
    pub(super) fn new(params: &'p DatasetParams) -> Self {
        VarShape {
            select: VarSelect::new(
                params.fields.as_deref().map(comma_names),
                params
                    .exclude_fields
                    .as_deref()
                    .into_iter()
                    .flat_map(comma_names),
            ),
        }
    }

    // Names may be dotted paths (`monitor.name`): see domain::var_path.
    pub(super) fn host<'a>(&self, vars: &'a HostVars) -> Cow<'a, HostVars> {
        if self.select.is_identity() {
            return Cow::Borrowed(vars);
        }
        Cow::Owned(self.select.host(vars))
    }

    // The same with what the host's groups say, when the request inherits.
    pub(super) fn host_with<'a>(
        &self,
        inherited: Option<&Inherited>,
        host: &str,
        vars: &'a HostVars,
    ) -> Cow<'a, HostVars> {
        match inherited {
            None => self.host(vars),
            Some(inherited) => Cow::Owned(self.select.host(&inherited.row(host, vars))),
        }
    }

    pub(super) fn group<'a>(&self, group: &'a Group) -> Cow<'a, Group> {
        if self.select.drops_nothing() {
            return Cow::Borrowed(group);
        }
        let mut owned = group.clone();
        if let Some(vars) = owned.vars.as_mut() {
            self.select.group_vars(vars);
        }
        Cow::Owned(owned)
    }
}

fn resolve_hostnames<'a>(
    entry: &'a CacheEntry,
    host: Option<&str>,
    group: Option<&str>,
) -> Vec<&'a String> {
    // `group` takes several names (a host in ANY of them), and `host` and
    // `group` together are ANDed, like every other selector on this route.
    let in_groups: Option<HashSet<&String>> = group.map(|groups| {
        comma_names(groups)
            .filter_map(|name| entry.dataset.groups.get(name))
            .flat_map(|g| g.hosts.iter())
            .collect()
    });
    let mut hostnames: Vec<&String> = match (host, &in_groups) {
        (Some(host), _) => comma_names(host)
            .filter_map(|h| {
                entry
                    .dataset
                    .hostvars
                    .get_key_value(h)
                    .map(|(name, _)| name)
            })
            .filter(|name| in_groups.as_ref().is_none_or(|set| set.contains(name)))
            .collect(),
        (None, Some(set)) => set.iter().copied().collect(),
        (None, None) => entry.dataset.hostvars.keys().collect(),
    };

    hostnames.sort();
    hostnames.dedup();
    hostnames
}

// Validate what the caller asked for, then hand off to the use case.
//
// The two refusals are checked here because they are about the REQUEST, not
// about the refresh: naming no hosts, and a source that has not been given the
// capability. Everything after that is best effort — a refresh that fails
// reports itself in the headers and the read still answers from cache.
async fn refresh_before_reading(
    state: &Arc<AppState>,
    id: &str,
    host: Option<&str>,
) -> Result<RefreshOutcome, ApiError> {
    // source_for_sync rather than sources.get: the refresh executes the
    // connector, so the script path resolves into its checkout per execution
    let source = state
        .source_for_sync(id)
        .ok_or_else(|| ApiError::source_not_configured(id))?;

    if !source.allow_on_demand_refresh {
        return Err(ApiError::refresh_not_allowed(id));
    }

    let hosts: Vec<String> = host
        .map(|h| {
            h.split(',')
                .map(|name| name.trim())
                .filter(|name| !name.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();

    if hosts.is_empty() {
        return Err(ApiError::refresh_needs_hosts());
    }

    let connector = state.connector_for(&source.connector_type);
    let config = state.config();
    let enrichment = state.enrichment(&config);
    Ok(refresh_hosts(
        &*state.cache,
        &**connector,
        &*state.secrets,
        &state.sync_health,
        &state.advertised_scopes,
        &state.refresh,
        &state.syncs,
        id,
        &source,
        &hosts,
        // No view in play: the source's own TTL is the gate
        None,
        Some(&enrichment),
    )
    .await)
}

// Stamp the outcome onto whatever response the read produced, including a 304:
// a caller that asked for a refresh is told whether it happened even when the
// answer is "nothing changed".
fn with_refresh_headers(
    mut builder: axum::http::response::Builder,
    refresh: &Option<RefreshOutcome>,
) -> axum::http::response::Builder {
    if let Some(outcome) = refresh {
        builder = builder.header(HEADER_REFRESHED, (outcome.error.is_none()).to_string());
        if !outcome.refreshed.is_empty() {
            builder = header_if_valid(builder, HEADER_REFRESHED_HOSTS, outcome.refreshed.join(","));
        }
        if let Some(error) = &outcome.error {
            builder = header_if_valid(builder, HEADER_REFRESH_ERROR, sanitize_header_value(error));
        }
    }
    builder
}

// Header values cannot carry control characters, and both of these carry text
// from outside: a connector's stderr, and the hostnames the CALLER named in
// `?host=` — which come back in `refreshed` for any host a successful sync did
// not return, so a percent-encoded control byte in the query string reaches
// here verbatim.
//
// `Builder::header` defers an invalid value to `body()`, where every caller
// unwraps, so this used to panic the handler: a request for a host with a funny
// name dropped the connection. Skipping the header instead is the proportionate
// answer — it is metadata about the response, and failing to describe a response
// is no reason to refuse to send it.
fn header_if_valid(
    builder: axum::http::response::Builder,
    name: &'static str,
    value: String,
) -> axum::http::response::Builder {
    match axum::http::HeaderValue::try_from(value) {
        Ok(value) => builder.header(name, value),
        Err(_) => builder,
    }
}

// Replaces what a header cannot carry, so the common case — a script's stderr
// with newlines in it — still reaches the caller instead of being dropped.
pub(crate) fn sanitize_header_value(value: &str) -> String {
    value
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

#[derive(Deserialize, IntoParams)]
pub struct ListParams {
    /// Only ids that currently hold data. The list used to be cache entries
    /// only, so a consumer that iterates it and then fetches each
    /// `/dataset` — the canonical pattern — never met an id without one. Now
    /// that configured-but-empty sources are listed, that loop can meet a 404;
    /// `?cached=true` is the old list, for a consumer that wants it back
    /// without changing its logic.
    pub cached: Option<bool>,
}

// ToSchema = utoipa generates the JSON Schema definition for this struct
// It will appear in the "Schemas" section of the Swagger UI
#[derive(Serialize, ToSchema)]
pub struct CachedSourceInfo {
    pub source_id: String,
    /// This object's own address, so a consumer can follow the list into the
    /// thing it listed — the same role `url` plays on an AWX object.
    pub url: String,
    /// "source" for a cached source, "view" for a read-only composite over
    /// several of them. A view answers on the same routes in the same shapes,
    /// so this is the only place the difference shows.
    pub kind: &'static str,
    /// Whether there is data behind this id right now. False for a source that
    /// is configured but has never completed a sync — the case `sync_health`
    /// exists to explain.
    pub cached: bool,
    /// Whether its data is copied from another unified-api (the remote
    /// connector): what a Sync must ask that instance to gather again
    /// (`refresh_origin`). Shown to every caller: the federation map already
    /// names each remote source's origin.
    pub federated: bool,
    pub is_fresh: bool,
    /// Null when nothing is cached. Not zero: a zero here reads as "synced
    /// just now, and empty", which is the opposite of what it would mean.
    pub age_seconds: Option<u64>,
    /// Null when nothing is cached, for the same reason as `age_seconds`.
    pub total_hosts: Option<usize>,
    /// Absent until the source has been synced at least once through this process
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sync_health: Option<SyncHealthInfo>,
    /// Where to go next: the routes this id answers, by name. A view carries
    /// no write links, because it refuses writes.
    pub related: crate::adapters::r#in::http::index::Related,
}

// The freshness fields above say how old the data is. These say whether
// anything is still managing to refresh it — the difference between "syncs
// hourly, last one 20 minutes ago" and "connector has been failing since
// Tuesday", which used to be visible only in the logs.
#[derive(Serialize, ToSchema)]
pub struct SyncHealthInfo {
    pub last_attempt_age_seconds: Option<u64>,
    pub last_success_age_seconds: Option<u64>,
    pub last_error: Option<String>,
    pub consecutive_failures: u32,
}

impl From<SyncHealth> for SyncHealthInfo {
    fn from(health: SyncHealth) -> Self {
        Self {
            last_attempt_age_seconds: health.last_attempt_age_seconds,
            last_success_age_seconds: health.last_success_age_seconds,
            last_error: health.last_error,
            consecutive_failures: health.consecutive_failures,
        }
    }
}

// One run of a source's syncs or a project's pulls, newest first in the
// `history` beside the health above: what that health sums up, run by run.
// The fields a kind does not have are left out.
#[derive(Serialize, ToSchema)]
pub struct RunInfo {
    /// When it started, unix seconds
    pub started_at: u64,
    /// Seconds since it started, measured on this instance when the answer
    /// was built: what a client counts a live age from, so its own clock
    /// being off does not move it (as `sync_health`'s ages)
    pub age_seconds: u64,
    /// How long it took. A sync's is the gather and the cache write (the
    /// sync response's `sync_duration_ms`), not the enrichment after it
    pub duration_ms: u64,
    /// "scheduled", "manual" (Sync, Pull, the API), "refresh" (an on-demand
    /// read, here or on a downstream instance federating the source) or
    /// "startup" (a clone of a missing checkout, at boot or on a reload)
    pub trigger: &'static str,
    /// Who asked, for a manual run or a downstream instance's refresh: the
    /// API key's name or the signed-in user. Admin keys only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    /// What a sync covered: "full", "host:a,b" or "group:x"
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// Why it failed; absent when it worked
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// What a sync that worked brought
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hosts: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub groups: Option<usize>,
    /// How many hosts this sync added. Absent when it added and removed none,
    /// and on the source's first data, which has nothing to compare against
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hosts_added: Option<usize>,
    /// The first 20 hosts added, by name
    #[serde(skip_serializing_if = "Option::is_none")]
    pub added: Option<Vec<String>>,
    /// How many hosts this sync removed, absent as `hosts_added` is
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hosts_removed: Option<usize>,
    /// The first 20 hosts removed, by name
    #[serde(skip_serializing_if = "Option::is_none")]
    pub removed: Option<Vec<String>>,
    /// The commit a pull found the checkout at, and left it at
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision_before: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
}

impl RunInfo {
    // `who`: whether this caller may see who asked (admin keys).
    pub fn from_run(run: crate::domain::sync_health::RunRecord, who: bool) -> Self {
        let changed = run.changes.is_some();
        let changes = run.changes.unwrap_or_default();
        let added = (changes.added_count > 0).then_some(changes.added);
        let removed = (changes.removed_count > 0).then_some(changes.removed);
        Self {
            age_seconds: crate::domain::unix_now().saturating_sub(run.started_at),
            started_at: run.started_at,
            duration_ms: run.duration_ms,
            trigger: run.trigger.name(),
            by: run.by.filter(|_| who),
            scope: run.scope,
            error: run.error,
            hosts: run.hosts,
            groups: run.groups,
            // Both counts or neither: a row that names a change says how
            // many on each side, 0 included, so a reader never has to guess
            // whether a missing side means none or unknown.
            hosts_added: changed.then_some(changes.added_count),
            added,
            hosts_removed: changed.then_some(changes.removed_count),
            removed,
            revision_before: run.revision_before,
            revision: run.revision,
        }
    }
}

// #[utoipa::path] describes the endpoint for documentation:
// - get = HTTP method
// - path = the URL
// - responses = what it returns and with which status code
// - tag = grouping in the Swagger UI
#[utoipa::path(
    get,
    path = "/api/v1/sources",
    tag = "Sources",
    params(ListParams),
    responses(
        (status = 200, description = "Every configured source and view this key may read, whether or not it holds data. `cached` says which do; a source that has never synced reports null freshness and its `sync_health` says why. Pass ?cached=true for only the ids that currently hold data", body = Vec<CachedSourceInfo>)
    )
)]
pub async fn list_cached_sources(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<AuthContext>,
    Query(params): Query<ListParams>,
) -> Json<Vec<CachedSourceInfo>> {
    let config = state.config();

    // Every CONFIGURED source, not only the cached ones.
    //
    // Listing cache entries meant a source that had never completed a sync did
    // not appear at all — and that is precisely the source an operator is
    // looking for. `sync_health` exists to record why a source that never
    // synced failed, and the route that surfaces it was the one route that
    // never listed the source. The union with the cache keys covers the other
    // direction too: an id dropped from sources.yaml whose entry is still in
    // memory until it is evicted.
    let mut ids: BTreeSet<String> = config.sources.keys().cloned().collect();
    ids.extend(state.cache.keys());

    let only_cached = params.cached.unwrap_or(false);

    let mut sources: Vec<CachedSourceInfo> = ids
        .into_iter()
        .filter(|id| auth.permissions.allows_source(id))
        .filter(|id| !only_cached || state.cache.get(id).is_some())
        .map(|id| {
            let entry = state.cache.get(&id);
            CachedSourceInfo {
                kind: "source",
                cached: entry.is_some(),
                federated: config.sources.get(&id).is_some_and(|s| {
                    s.connector_type == crate::domain::source::ConnectorType::Remote
                }),
                is_fresh: entry.as_ref().is_some_and(|e| e.is_fresh()),
                age_seconds: entry.as_ref().map(|e| e.age_seconds()),
                total_hosts: entry.as_ref().map(|e| e.dataset.hostvars.len()),
                sync_health: state.sync_health.get(&id).map(Into::into),
                related: index::source_related(&id),
                url: format!("/api/v1/sources/{id}"),
                source_id: id,
            }
        })
        .collect();

    // Views are appended sorted by id, and are listed whether or not their
    // members have synced: a view is a contract to discover, not a cache entry
    // that appears once there is data.
    let mut view_ids: Vec<&String> = config
        .views
        .keys()
        .filter(|id| auth.permissions.allows_source(id))
        .collect();
    view_ids.sort();
    sources.extend(
        view_ids
            .into_iter()
            .map(|id| views::info(&state, id, &config.views[id])),
    );

    Json(sources)
}

// Query parameters for the dataset endpoint. All optional — without any of
// them the response is the raw Dataset, exactly as before (consumers depend
// on that shape). With any of them, the response becomes a paginated
// envelope; large inventories (a 1000-host dataset is ~10MB of JSON) hang
// browser UIs like Swagger when rendered whole.
#[derive(Deserialize, IntoParams)]
pub struct DatasetParams {
    /// Return only these hosts (comma-separated names). With a `*` or `?`
    /// anywhere in the list, every entry is a case-insensitive pattern
    /// (`*.aa1.pqe`): an unmatched pattern is an empty result rather than a
    /// 404 on a view, and `refresh=true` refuses patterns
    pub host: Option<String>,
    /// Return only the hosts of these groups (comma-separated, a host in any
    /// of them); with `host`, both must hold. Only these groups are returned
    pub group: Option<String>,
    /// Max hosts to return (hosts are sorted by name for stable pages).
    /// Omitting it returns every host — Swagger prefills 50 from the example
    /// below so that clicking Execute doesn't hand the browser a whole
    /// datacenter; clear the field there to get the raw, unpaginated Dataset.
    // The example is not a server-side default (that would be a `default`, and
    // the server has none): it is what Swagger UI puts in the input box, which
    // is the only place the accidental 10MB request comes from.
    #[param(example = 50)]
    pub limit: Option<usize>,
    /// How many hosts to skip (use with limit to page)
    pub offset: Option<usize>,
    /// Return only these hostvars (comma-separated). A dotted name is a path
    /// into objects (`monitor.name`); a top-level key of that exact name wins
    pub fields: Option<String>,
    /// Drop these hostvars (comma-separated, dotted paths too), from hosts and
    /// from group vars
    pub exclude_fields: Option<String>,
    /// Keep only hosts whose hostvars meet every condition (`;`-separated):
    /// `key<op>value` with op one of `=` `!=` `~` (contains) `!~` `>` `>=`
    /// `<` `<=`. Orderings are numeric when both sides are numbers, text
    /// otherwise (ISO dates compare). `key=` matches a missing or empty var.
    /// A dotted key walks into objects (`monitor.status=UP`)
    pub filter: Option<String>,
    /// Which groups come back: `all` (default) every group with its full
    /// member list; `matching` only the groups of the returned hosts, members
    /// cut to those hosts, plus the parents of kept groups; `none` no `groups`
    /// key. On a large source the group lists dominate a narrow read
    pub groups: Option<GroupsMode>,
    /// `true`: `fields` and `filter` also read what a host's groups say, as
    /// Ansible resolves it (the host's own var, then its deepest group, then
    /// `all`). Needs `fields`: a 400 without it
    pub inherit: Option<bool>,
    /// Bring the requested hosts up to date before answering, if the source's
    /// TTL says they are stale. Requires `host` and a source configured with
    /// `allow_on_demand_refresh`. A refresh that fails does not fail the read:
    /// the cached data is served and the `x-unified-api-refreshed` header says
    /// what happened.
    pub refresh: Option<bool>,
}

// `groups=`: how much group membership a dataset read carries.
#[derive(Deserialize, ToSchema, Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum GroupsMode {
    #[default]
    All,
    Matching,
    // `none` on the wire; not `None`, which would read as Option's
    #[serde(rename = "none")]
    Omit,
}

impl DatasetParams {
    // `refresh` is deliberately not part of this: it changes how current the
    // data is, not the shape of the response. A consumer that adds
    // `&refresh=true` to an existing call keeps getting the shape it parses.
    pub fn is_plain(&self) -> bool {
        self.host.is_none()
            && self.group.is_none()
            && self.limit.is_none()
            && self.offset.is_none()
            && self.fields.is_none()
            && self.exclude_fields.is_none()
            && self.filter.is_none()
            && self.groups.is_none()
            && !self.inherit.unwrap_or(false)
    }

    // Whether to read group vars. Only for named fields: resolving every group
    // var onto every host is the size a dataset avoids by keeping them apart.
    pub fn inherits(&self) -> Result<bool, ApiError> {
        let inherit = self.inherit.unwrap_or(false);
        let named = self
            .fields
            .as_deref()
            .is_some_and(|f| comma_names(f).next().is_some());
        if inherit && !named {
            return Err(ApiError::bad_request(
                "inherit=true needs fields: name the vars to read from the groups",
            ));
        }
        Ok(inherit)
    }

    // `host` is either a list of exact names or, with a wildcard anywhere in
    // it, a list of patterns. One parameter, two readings: exact names keep
    // their routing (a view's 404 for an unclaimed host) and can be
    // refreshed; patterns select, so they are matched like `filter`.
    pub fn host_is_pattern(&self) -> bool {
        self.host.as_deref().is_some_and(|h| h.contains(['*', '?']))
    }

    // The exact names to select by, or None when `host` is a pattern list
    // (then the selection starts from the group, or the whole source).
    pub fn exact_hosts(&self) -> Option<&str> {
        if self.host_is_pattern() {
            None
        } else {
            self.host.as_deref()
        }
    }

    // The host filter these params describe: `host` when it holds patterns,
    // and `filter`. A malformed condition is the caller's mistake,
    // answered 400 with the condition named; so is asking to refresh hosts
    // picked by a pattern.
    pub fn host_filter(&self) -> Result<HostFilter, ApiError> {
        if self.host_is_pattern() && self.refresh.unwrap_or(false) {
            return Err(ApiError::bad_request(
                "refresh=true needs exact host names: a pattern could gather hundreds of hosts from one read. POST the source's /sync for a wider refresh",
            ));
        }
        let patterns = if self.host_is_pattern() {
            self.host.as_deref().unwrap_or("")
        } else {
            ""
        };
        HostFilter::parse(patterns, self.filter.as_deref().unwrap_or(""))
            .map_err(ApiError::bad_request)
    }
}

// What the refresh did, as response headers rather than body fields — it is
// metadata about the response, not part of the resource, and putting it in
// headers is what lets both the raw Dataset and the paginated envelope carry it
// without either shape changing.
const HEADER_REFRESHED: &str = "x-unified-api-refreshed";
const HEADER_REFRESH_ERROR: &str = "x-unified-api-refresh-error";
const HEADER_REFRESHED_HOSTS: &str = "x-unified-api-refreshed-hosts";

#[utoipa::path(
    get,
    path = "/api/v1/sources/{id}/dataset",
    tag = "Sources",
    params(
        ("id" = String, Path, description = "Source identifier (e.g. src-section9)"),
        DatasetParams
    ),
    responses(
        (status = 200, description = "Without query params: the raw Dataset (hostvars + groups), with an ETag header. With any of host/group/filter/fields/exclude_fields/limit/offset: a paginated envelope with total_hosts (the hosts every selector matched), offset, limit, hostvars and groups. host, group and filter select hosts and are ANDed; fields keeps only the named hostvars, exclude_fields drops the named vars from hosts and groups. A malformed filter, or a host pattern with refresh=true, is a 400. With refresh=true the response also carries x-unified-api-refreshed (whether the refresh succeeded), x-unified-api-refreshed-hosts (which hosts were re-gathered) and, on failure, x-unified-api-refresh-error — the data is served either way."),
        (status = 304, description = "If-None-Match matched the current ETag — nothing changed, no body"),
        (status = 400, description = "refresh=true without ?host=: the hosts to refresh must be named; or a malformed `filter` condition, or refresh=true with a host pattern", body = ErrorBody),
        (status = 403, description = "API key not allowed to read this source, or refresh=true on a source without allow_on_demand_refresh (on a view, on the member that owns the named hosts)", body = ErrorBody),
        (status = 404, description = "Source not in cache. An unmatched host/group filter is an empty result, not a 404 — except on a view, where a NAMED host that no member claims is a 404, because the request cannot be routed at all", body = ErrorBody)
    )
)]
pub async fn get_source_dataset(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<AuthContext>,
    Path(id): Path<String>,
    Query(params): Query<DatasetParams>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    if !auth.permissions.allows_source(&id) {
        return Err(ApiError::source_forbidden(&id));
    }

    // A view answers here, in the same shapes: the id space is shared and
    // config validation rejects a collision, so this dispatch is unambiguous.
    let config = state.config();
    if let Some(view) = config.views.get(&id) {
        return views::dataset(&state, &id, view, params, headers).await;
    }

    // The refresh runs BEFORE the entry is read and before any ETag is
    // computed: doing it after would answer a 304 for data the caller just
    // asked to have replaced.
    let host_filter = params.host_filter()?;
    let inherits = params.inherits()?;
    let refresh = if params.refresh.unwrap_or(false) {
        Some(refresh_before_reading(&state, &id, params.host.as_deref()).await?)
    } else {
        None
    };

    let entry = state
        .cache
        .get(&id)
        .ok_or_else(|| ApiError::source_not_cached(&id))?;

    // No params = the raw Dataset, as consumers (AWX inventory scripts, the
    // remote-federation pattern) already parse it. The bytes come from the
    // entry's serialize-once cache: polls of an unchanged dataset share one
    // buffer instead of re-serializing on every request, and the ETag lets a
    // client that sends If-None-Match skip even the transfer.
    if params.is_plain() {
        let cached = entry
            .serialized_json()
            .map_err(|e| ApiError::internal(format!("failed to serialize dataset: {}", e)))?;

        if let Some(if_none_match) = headers
            .get(header::IF_NONE_MATCH)
            .and_then(|v| v.to_str().ok())
            && if_none_match.split(',').any(|candidate| {
                let candidate = candidate.trim();
                candidate == cached.etag || candidate == "*"
            })
        {
            return Ok(with_refresh_headers(
                Response::builder()
                    .status(StatusCode::NOT_MODIFIED)
                    .header(header::ETAG, &cached.etag),
                &refresh,
            )
            .body(axum::body::Body::empty())
            .unwrap());
        }

        return Ok(with_refresh_headers(
            Response::builder()
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ETAG, &cached.etag),
            &refresh,
        )
        // Bytes clone = shared buffer, not a copy
        .body(axum::body::Body::from(cached.bytes.clone()))
        .unwrap());
    }

    // A filtered response depends on two things: the data and the query. The
    // validator combines both — the cache generation, bumped by every write,
    // and a hash of the parameters.
    //
    // The generation is global, so an unrelated source's sync also invalidates
    // this ETag. That is pessimistic (a needless re-transfer) but never stale,
    // and it costs one integer read instead of hashing the selected hostvars.
    //
    // Unlike the plain path's content-derived ETag, this one does not survive a
    // restart: the generation counter starts from zero again, so a client's
    // stored validator stops matching and it re-fetches once. Correct, just not
    // as good as the plain path.
    let etag = {
        let mut hasher = DefaultHasher::new();
        id.hash(&mut hasher);
        params.host.hash(&mut hasher);
        params.group.hash(&mut hasher);
        params.limit.hash(&mut hasher);
        params.offset.hash(&mut hasher);
        params.fields.hash(&mut hasher);
        params.exclude_fields.hash(&mut hasher);
        params.filter.hash(&mut hasher);
        params.groups.hash(&mut hasher);
        params.inherit.hash(&mut hasher);
        // A refresh request and a plain one get distinct validators: a client
        // polling with refresh=true must not be handed a 304 that was minted
        // for a request that never went to the origin.
        params.refresh.hash(&mut hasher);
        format!("\"{:x}-{}\"", hasher.finish(), state.cache.generation())
    };

    if let Some(if_none_match) = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        && if_none_match.split(',').any(|candidate| {
            let candidate = candidate.trim();
            candidate == etag || candidate == "*"
        })
    {
        return Ok(with_refresh_headers(
            Response::builder()
                .status(StatusCode::NOT_MODIFIED)
                .header(header::ETAG, &etag),
            &refresh,
        )
        .body(axum::body::Body::empty())
        .unwrap());
    }

    let inherited = inherits.then(|| {
        Inherited::resolve(
            entry.dataset.groups.iter().map(GroupRef::from),
            inheritable(params.fields.as_deref(), &host_filter),
        )
    });
    let mut hostnames = resolve_hostnames(&entry, params.exact_hosts(), params.group.as_deref());
    if !host_filter.is_empty() {
        hostnames.retain(|host| {
            entry.dataset.hostvars.get(*host).is_some_and(|vars| {
                host_filter.matches(host, &inherit::view(inherited.as_ref(), host, vars))
            })
        });
    }

    let total_hosts = hostnames.len();
    let offset = params.offset.unwrap_or(0);
    let page: Vec<&String> = hostnames
        .into_iter()
        .skip(offset)
        .take(params.limit.unwrap_or(usize::MAX))
        .collect();

    let shape = VarShape::new(&params);
    let hostvars: HashMap<&String, Cow<HostVars>> = page
        .iter()
        .filter_map(|host| {
            let (k, v) = entry.dataset.hostvars.get_key_value(*host)?;
            Some((k, shape.host_with(inherited.as_ref(), k, v)))
        })
        .collect();

    // With a group filter only those groups are returned. Which of them, and
    // with how much of their membership, is `groups=`: by default all of them
    // in full, which on a large source is most of a narrow read (441 KB of a
    // 444 KB one-host read on a source of about 1,000 hosts) — `matching` keeps the groups
    // of the returned page only, `none` drops the key.
    let wanted: Option<HashSet<&str>> = params.group.as_deref().map(|g| comma_names(g).collect());
    let in_scope = |name: &String| wanted.as_ref().is_none_or(|w| w.contains(name.as_str()));
    let groups: Option<HashMap<&String, Cow<Group>>> = match params.groups.unwrap_or_default() {
        GroupsMode::Omit => None,
        GroupsMode::All => Some(
            entry
                .dataset
                .groups
                .iter()
                .filter(|(name, _)| in_scope(name))
                .map(|(name, group)| (name, shape.group(group)))
                .collect(),
        ),
        GroupsMode::Matching => {
            let on_page: HashSet<&str> = page.iter().map(|h| h.as_str()).collect();
            let trimmed = group_trim::matching(
                entry
                    .dataset
                    .groups
                    .iter()
                    .filter(|(name, _)| in_scope(name))
                    .map(|(name, g)| (name.as_str(), g.hosts.as_slice(), g.children.as_slice())),
                &on_page,
            );
            Some(
                entry
                    .dataset
                    .groups
                    .iter()
                    .filter_map(|(name, group)| {
                        let kept = trimmed.get(name.as_str())?;
                        let mut owned = shape.group(group).into_owned();
                        owned.hosts = kept.hosts.iter().map(|h| h.to_string()).collect();
                        owned.children = kept.children.iter().map(|c| c.to_string()).collect();
                        Some((name, Cow::Owned(owned)))
                    })
                    .collect(),
            )
        }
    };

    // A borrowing struct serialized straight to bytes: no intermediate Value
    // tree (same reasoning as the plain path — a group filter can select most
    // of a large source) and no clone of the selected hostvars.
    #[derive(Serialize)]
    struct DatasetPage<'a> {
        source_id: &'a str,
        total_hosts: usize,
        offset: usize,
        limit: Option<usize>,
        returned: usize,
        hostvars: HashMap<&'a String, Cow<'a, HostVars>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        groups: Option<HashMap<&'a String, Cow<'a, Group>>>,
    }

    let body = serde_json::to_vec(&DatasetPage {
        source_id: &id,
        total_hosts,
        offset,
        limit: params.limit,
        returned: hostvars.len(),
        hostvars,
        groups,
    })
    .map_err(|e| ApiError::internal(format!("failed to serialize dataset page: {}", e)))?;

    Ok(with_refresh_headers(
        Response::builder()
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ETAG, &etag),
        &refresh,
    )
    .body(axum::body::Body::from(body))
    .unwrap())
}

#[derive(Serialize, ToSchema)]
pub struct GroupInfo {
    pub name: String,
    pub host_count: usize,
    pub children: Vec<String>,
    /// Whether the group carries group vars (the values are in the dataset)
    pub has_vars: bool,
}

// Discovery: what is in this source, without pulling the facts.
//
// Auto-groups derive their names from fact keys, so the group set is data
// dependent and cannot be read off the config. Before this route the only way
// to learn it was fetching the whole dataset (~11MB on an SSH source) or
// knowing that `?limit=0` returns all groups with no hosts.
#[utoipa::path(
    get,
    path = "/api/v1/sources/{id}/groups",
    tag = "Sources",
    params(("id" = String, Path, description = "Source identifier")),
    responses(
        (status = 200, description = "Groups in the cached dataset, sorted by name", body = Vec<GroupInfo>),
        (status = 403, description = "API key not allowed to read this source", body = ErrorBody),
        (status = 404, description = "Source not in cache", body = ErrorBody)
    )
)]
pub async fn list_source_groups(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<AuthContext>,
    Path(id): Path<String>,
) -> Result<Json<Vec<GroupInfo>>, ApiError> {
    if !auth.permissions.allows_source(&id) {
        return Err(ApiError::source_forbidden(&id));
    }
    let config = state.config();
    if let Some(view) = config.views.get(&id) {
        return Ok(Json(views::groups(&state, &id, view)));
    }
    let entry = state
        .cache
        .get(&id)
        .ok_or_else(|| ApiError::source_not_cached(&id))?;

    let mut groups: Vec<GroupInfo> = entry
        .dataset
        .groups
        .iter()
        .map(|(name, group)| GroupInfo {
            name: name.clone(),
            // Unique members: a member list can repeat a host (a connector
            // emitting it under two nested groups), and a count that included
            // the duplicate would not match what ?group= returns.
            host_count: group
                .hosts
                .iter()
                .collect::<std::collections::HashSet<_>>()
                .len(),
            children: group.children.clone(),
            has_vars: group.vars.is_some(),
        })
        .collect();

    groups.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(Json(groups))
}

#[derive(Serialize, ToSchema)]
pub struct GroupDetail {
    pub name: String,
    /// Unique hosts in the group
    pub host_count: usize,
    pub children: Vec<String>,
    /// The group's own variables, sorted by name; empty when it has none
    #[schema(value_type = Object)]
    pub vars: std::collections::BTreeMap<String, serde_json::Value>,
}

// One group: its variables, children and size, without the rest of the
// dataset. The variables are otherwise only in /dataset, which carries every
// host's facts too.
#[utoipa::path(
    get,
    path = "/api/v1/sources/{id}/groups/{group}",
    tag = "Sources",
    params(
        ("id" = String, Path, description = "Source identifier"),
        ("group" = String, Path, description = "Group name")
    ),
    responses(
        (status = 200, description = "The group: its variables, its child groups and how many hosts it has", body = GroupDetail),
        (status = 403, description = "API key not allowed to read this source", body = ErrorBody),
        (status = 404, description = "Source not in cache, or no such group in it", body = ErrorBody)
    )
)]
pub async fn get_source_group(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<AuthContext>,
    Path((id, group)): Path<(String, String)>,
) -> Result<Json<GroupDetail>, ApiError> {
    if !auth.permissions.allows_source(&id) {
        return Err(ApiError::source_forbidden(&id));
    }
    let not_found = || ApiError::not_found(format!("source '{id}' has no group '{group}'"));
    let config = state.config();
    if let Some(view) = config.views.get(&id) {
        return views::group(&state, &id, view, &group)
            .map(Json)
            .ok_or_else(not_found);
    }
    let entry = state
        .cache
        .get(&id)
        .ok_or_else(|| ApiError::source_not_cached(&id))?;
    let found = entry.dataset.groups.get(&group).ok_or_else(not_found)?;
    Ok(Json(GroupDetail {
        name: group.clone(),
        host_count: found
            .hosts
            .iter()
            .collect::<std::collections::HashSet<_>>()
            .len(),
        children: found.children.clone(),
        vars: found
            .vars
            .as_ref()
            .map(|v| v.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default(),
    }))
}

#[derive(Serialize, ToSchema)]
pub struct HostList {
    pub source_id: String,
    pub total_hosts: usize,
    pub hosts: Vec<String>,
}

// The selectors of /dataset that pick hosts, for a reader that wants only
// their names: the cheap answer to "which hosts are X" — a few KB of names
// instead of the hostvars that decided it.
#[derive(Deserialize, IntoParams)]
pub struct HostsParams {
    /// Only these hosts (comma-separated names); with a `*` or `?` anywhere,
    /// every entry is a case-insensitive pattern, as on /dataset
    pub host: Option<String>,
    /// Only the hosts of these groups (comma-separated, a host in any of them)
    pub group: Option<String>,
    /// Only hosts whose hostvars meet every condition, as on /dataset
    /// (`;`-separated, dotted keys walk into objects: `monitor.status=UP`)
    pub filter: Option<String>,
    /// `true`: `filter` also reads what a host's groups say, as on /dataset
    pub inherit: Option<bool>,
}

impl HostsParams {
    pub fn is_plain(&self) -> bool {
        self.host.is_none() && self.group.is_none() && self.filter.is_none()
    }

    fn host_is_pattern(&self) -> bool {
        self.host.as_deref().is_some_and(|h| h.contains(['*', '?']))
    }

    pub fn exact_hosts(&self) -> Option<&str> {
        if self.host_is_pattern() {
            None
        } else {
            self.host.as_deref()
        }
    }

    pub fn host_filter(&self) -> Result<HostFilter, ApiError> {
        let patterns = if self.host_is_pattern() {
            self.host.as_deref().unwrap_or("")
        } else {
            ""
        };
        HostFilter::parse(patterns, self.filter.as_deref().unwrap_or(""))
            .map_err(ApiError::bad_request)
    }
}

// The hostnames only — the cheap answer to "what is in this source", for a UI
// picker or an operator. Without it, the alternatives were the full dataset or
// passing a deliberately non-existent ?fields= value to empty out the vars.
#[utoipa::path(
    get,
    path = "/api/v1/sources/{id}/hosts",
    tag = "Sources",
    params(("id" = String, Path, description = "Source identifier"), HostsParams),
    responses(
        (status = 200, description = "Hostnames in the cached dataset, sorted; with host/group/filter only the hosts every selector matched, chosen exactly as on /dataset. A malformed filter is a 400", body = HostList),
        (status = 403, description = "API key not allowed to read this source", body = ErrorBody),
        (status = 404, description = "Source not in cache", body = ErrorBody)
    )
)]
pub async fn list_source_hosts(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<AuthContext>,
    Path(id): Path<String>,
    Query(params): Query<HostsParams>,
) -> Result<Json<HostList>, ApiError> {
    if !auth.permissions.allows_source(&id) {
        return Err(ApiError::source_forbidden(&id));
    }
    let host_filter = params.host_filter()?;
    let config = state.config();
    if let Some(view) = config.views.get(&id) {
        return views::hosts(&state, &id, view, &params, &host_filter).map(Json);
    }
    let entry = state
        .cache
        .get(&id)
        .ok_or_else(|| ApiError::source_not_cached(&id))?;

    let mut hosts: Vec<String> = if params.is_plain() {
        entry.dataset.hostvars.keys().cloned().collect()
    } else {
        // Selected exactly as /dataset selects, so the two never disagree
        // about which hosts a query names.
        let inherited = params.inherit.unwrap_or(false).then(|| {
            Inherited::resolve(
                entry.dataset.groups.iter().map(GroupRef::from),
                inheritable(None, &host_filter),
            )
        });
        resolve_hostnames(&entry, params.exact_hosts(), params.group.as_deref())
            .into_iter()
            .filter(|host| {
                host_filter.is_empty()
                    || entry.dataset.hostvars.get(*host).is_some_and(|vars| {
                        host_filter.matches(host, &inherit::view(inherited.as_ref(), host, vars))
                    })
            })
            .cloned()
            .collect()
    };
    hosts.sort();

    Ok(Json(HostList {
        source_id: id,
        total_hosts: hosts.len(),
        hosts,
    }))
}

// IntoParams = utoipa generates documentation for query params
// Each Option<String> field appears as an optional parameter in Swagger
#[derive(Deserialize, IntoParams)]
pub struct StatusParams {
    /// Only these hosts, comma-separated exact names (e.g. motoko.section9.net)
    pub host: Option<String>,
    /// Only the hosts of these groups, comma-separated, a host in any of them
    /// (e.g. magi); with `host`, both must hold
    pub group: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub struct HostStatus {
    pub hostname: String,
    pub age_seconds: u64,
    pub is_fresh: bool,
    pub ttl_seconds: u64,
}

#[derive(Serialize, ToSchema)]
pub struct SourceStatus {
    pub source_id: String,
    pub dataset_age_seconds: u64,
    pub dataset_is_fresh: bool,
    pub ttl_seconds: u64,
    /// Hosts in the source, whatever the filter selected
    pub total_hosts: usize,
    /// Hosts described in this response
    pub returned: usize,
    /// Absent until the source has been synced at least once through this
    /// process, and always absent for a view — a view never syncs, so its
    /// members carry the health instead
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sync_health: Option<SyncHealthInfo>,
    pub hosts: Vec<HostStatus>,
    /// Views only: the state of each member, in declared order. This is where
    /// "why is this stale" is answerable for a view
    #[serde(skip_serializing_if = "Option::is_none")]
    pub members: Option<Vec<crate::adapters::r#in::http::views::ViewMemberStatus>>,
}

#[utoipa::path(
    get,
    path = "/api/v1/sources/{id}/status",
    tag = "Sources",
    params(
        ("id" = String, Path, description = "Source identifier"),
        StatusParams
    ),
    responses(
        (status = 200, description = "Cache status per host with TTL info. On a view, each host's age and TTL come from the member that owns it, and `members` reports the state of every member", body = SourceStatus),
        (status = 403, description = "API key not allowed to read this source", body = ErrorBody),
        (status = 404, description = "Source not in cache. An unmatched host/group filter is an empty result, not a 404", body = ErrorBody)
    )
)]
pub async fn source_status(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<AuthContext>,
    Path(id): Path<String>,
    Query(params): Query<StatusParams>,
) -> Result<Json<SourceStatus>, ApiError> {
    if !auth.permissions.allows_source(&id) {
        return Err(ApiError::source_forbidden(&id));
    }
    let config = state.config();
    if let Some(view) = config.views.get(&id) {
        return Ok(Json(views::status(&state, &id, view, params)?));
    }
    let entry = state
        .cache
        .get(&id)
        .ok_or_else(|| ApiError::source_not_cached(&id))?;
    let source = config.sources.get(&id);

    let hostnames = resolve_hostnames(&entry, params.host.as_deref(), params.group.as_deref());

    // Group overrides resolved into a per-host map ONCE, rather than scanning
    // every group's member list for every host, which made a full status
    // quadratic on large sources. Shared with the on-demand refresh, which has
    // to reach the same verdict about the same host.
    let group_ttl_by_host: HashMap<&str, u64> = source
        .map(|s| s.group_ttl_by_host(&entry.dataset))
        .unwrap_or_default();

    let hosts: Vec<HostStatus> = hostnames
        .iter()
        .filter_map(|hostname| {
            // The helper borrows from the entry, so this is a &&String
            let hostname = hostname.as_str();
            let age = entry.host_age_seconds(hostname)?;

            let effective_ttl = source
                .map(|s| s.effective_ttl(hostname, &group_ttl_by_host, entry.ttl.as_secs()))
                .unwrap_or(entry.ttl.as_secs());

            Some(HostStatus {
                hostname: hostname.to_string(),
                age_seconds: age,
                is_fresh: entry.is_host_fresh(hostname, Some(effective_ttl)),
                ttl_seconds: effective_ttl,
            })
        })
        .collect();

    // Read before `id` is moved into the response. No sort here: the shared
    // filter helper already returns the hostnames in order.
    let sync_health = state.sync_health.get(&id).map(Into::into);

    Ok(Json(SourceStatus {
        source_id: id,
        dataset_age_seconds: entry.age_seconds(),
        dataset_is_fresh: entry.is_fresh(),
        ttl_seconds: entry.ttl.as_secs(),
        // The source's host count, not the filtered one: `?host=motoko` used
        // to answer total_hosts: 1, which reads as "this source has one host".
        // How many are in THIS response is `returned`, mirroring the dataset
        // envelope's total_hosts/returned pair.
        total_hosts: entry.dataset.hostvars.len(),
        returned: hosts.len(),
        sync_health,
        hosts,
        // Sources have no members; only a view fills this in
        members: None,
    }))
}
