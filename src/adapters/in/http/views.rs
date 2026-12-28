use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use serde::Serialize;
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;
use utoipa::ToSchema;

use crate::AppState;
use crate::adapters::r#in::http::error::{ApiError, SourceErrors};
use crate::adapters::r#in::http::sources::{
    CachedSourceInfo, DatasetParams, GroupInfo, GroupsMode, HostList, HostStatus, HostsParams,
    SourceStatus, StatusParams, SyncHealthInfo, VarShape, comma_names, inheritable,
    sanitize_header_value,
};
use crate::application::refresh::{RefreshOutcome, refresh_hosts};
use crate::application::views::{MergedGroup, UnclaimedHosts, ViewSnapshot, snapshot};
use crate::domain::dataset::HostVars;
use crate::domain::group_trim;
use crate::domain::host_filter::HostFilter;
use crate::domain::inherit::{self, GroupRef, Inherited};
use crate::domain::var_path::VarSelect;
use crate::domain::view::View;

// Serving a view on the source read routes.
//
// There is no `#[utoipa::path]` here and no route of its own: a view answers at
// `/api/v1/sources/{id}/...`, in the same shapes, which is the entire point.
// A consumer migrating from a member to the view changes one id and its parsing
// is untouched. sources.rs dispatches here when the id names a view.
//
// The permission check happens in sources.rs before the dispatch, against the
// VIEW's id — a key granted the view needs no grant on the members, because the
// members are internal topology and the view is the contract.

// What the members look like right now. Reported by /status because the two
// ways a view can answer "nothing" need different fixes: a member that has
// never synced (no data to serve) and an ownership source that has never synced
// (no routing table, so nothing is claimed at all).
#[derive(Serialize, ToSchema)]
pub struct ViewMemberStatus {
    pub source_id: String,
    /// Whether this member's data is in the cache
    pub cached: bool,
    /// Whether the source this member's ownership resolves against is cached.
    /// false = its group patterns cannot be expanded, so it claims nothing
    /// beyond the hosts named literally in the config.
    pub ownership_cached: bool,
    /// How this member's ownership pattern was determined: "declared" (written
    /// in the view), "advertised" (resolved from the member's own claim),
    /// "fallback" (advertised wanted, declared pattern standing in until a
    /// claim is known), or "unknown" (advertised wanted, nothing to route by —
    /// the member claims nothing)
    pub ownership_mode: &'static str,
    /// Absent while the member has never synced
    pub age_seconds: Option<u64>,
    pub is_fresh: bool,
    /// The TTL that governs this member's hosts under this view — the view's
    /// declared `ttl_seconds` if it has one, otherwise the member's own
    pub ttl_seconds: u64,
    pub total_hosts: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sync_health: Option<SyncHealthInfo>,
}

// GET /api/v1/sources/{id}/dataset for a view.
pub async fn dataset(
    state: &Arc<AppState>,
    id: &str,
    view: &View,
    params: DatasetParams,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    // The refresh runs first and against a snapshot of its own: it writes into
    // a member's cache, so the snapshot that serves the response has to be
    // taken afterwards or it would answer with the data the refresh replaced.
    let host_filter = params.host_filter()?;
    let inherits = params.inherits()?;
    let refresh = if params.refresh.unwrap_or(false) {
        Some(refresh_before_reading(state, id, view, params.host.as_deref()).await?)
    } else {
        None
    };

    let config = state.config();
    let snap = snapshot(
        &*state.cache,
        &config.sources,
        &state.advertised_scopes,
        id,
        view,
    );

    // Routed before any validator is minted. A named host no member claims is a
    // 404 — the request cannot be routed at all — and that has to be decided
    // before the conditional-request machinery, or `If-None-Match: *` would
    // answer 304 to a request the server cannot serve. The source routes check
    // the entry exists first for the same reason.
    let mut selection = select(&snap, params.exact_hosts(), params.group.as_deref())
        .map_err(|unclaimed| unclaimed_error(id, view, unclaimed))?;

    // Narrowed by name patterns and hostvars before pagination, so
    // total_hosts counts the matches: the same order as on a source.
    //
    // Inheritance reads the view's merged groups, the ones it serves.
    let view_groups = inherits.then(|| snap.groups());
    let inherited = view_groups
        .as_ref()
        .map(|groups| resolve_inherited(groups, params.fields.as_deref(), &host_filter));
    if !host_filter.is_empty() {
        retain_matching(&snap, &mut selection, &host_filter, inherited.as_ref());
    }

    // One validator for both the plain and the filtered shape, unlike a source,
    // whose plain path can derive a strong ETag from bytes it has already
    // serialized. A view serializes on the fly, so the validator is the cache
    // generation (bumped by every write anywhere) plus the query. Pessimistic —
    // an unrelated source's sync invalidates it — but never stale, and it costs
    // one integer read instead of hashing the merged dataset.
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
        params.refresh.hash(&mut hasher);
        format!("\"{:x}-{}\"", hasher.finish(), state.cache.generation())
    };

    if if_none_match(&headers, &etag) {
        return Ok(with_refresh_headers(
            Response::builder()
                .status(StatusCode::NOT_MODIFIED)
                .header(header::ETAG, &etag),
            &refresh,
        )
        .body(axum::body::Body::empty())
        .unwrap());
    }

    // No params = the raw Dataset shape, exactly as a source returns it.
    let body = if params.is_plain() {
        serde_json::to_vec(&snap.dataset(&selection))
    } else {
        let total_hosts = selection.len();
        let offset = params.offset.unwrap_or(0);
        let page: Vec<&str> = selection
            .into_iter()
            .skip(offset)
            .take(params.limit.unwrap_or(usize::MAX))
            .collect();

        let shape = VarShape::new(&params);
        let hostvars: HashMap<&str, Cow<HostVars>> = snap
            .hostvars(&page)
            .into_iter()
            .map(|(host, vars)| (host, shape.host_with(inherited.as_ref(), host, vars)))
            .collect();

        let wanted: Option<HashSet<&str>> =
            params.group.as_deref().map(|g| comma_names(g).collect());
        // exclude_fields on group vars, dotted paths included, as on a source
        let exclude = VarSelect::new(
            None::<Vec<&str>>,
            params
                .exclude_fields
                .as_deref()
                .into_iter()
                .flat_map(comma_names),
        );
        let merged: BTreeMap<&str, _> = snap
            .groups()
            .into_iter()
            .filter(|(name, _)| wanted.as_ref().is_none_or(|w| w.contains(name)))
            .collect();
        // `groups=` as on a source: all (default), only the page's (matching),
        // or no key at all (none).
        let groups: Option<BTreeMap<&str, PageGroup>> = match params.groups.unwrap_or_default() {
            GroupsMode::Omit => None,
            GroupsMode::All => Some(
                merged
                    .into_iter()
                    .map(|(name, group)| {
                        (
                            name,
                            PageGroup {
                                hosts: group.hosts,
                                children: group.children,
                                vars: shape_group_vars(&exclude, group.vars),
                            },
                        )
                    })
                    .collect(),
            ),
            GroupsMode::Matching => {
                let on_page: HashSet<&str> = page.iter().copied().collect();
                let trimmed = group_trim::matching(
                    merged
                        .iter()
                        .map(|(name, g)| (*name, g.hosts.as_slice(), g.children.as_slice())),
                    &on_page,
                );
                Some(
                    merged
                        .iter()
                        .filter_map(|(name, group)| {
                            let kept = trimmed.get(name)?;
                            Some((
                                *name,
                                PageGroup {
                                    hosts: kept.hosts.clone(),
                                    children: kept.children.clone(),
                                    vars: shape_group_vars(&exclude, group.vars),
                                },
                            ))
                        })
                        .collect(),
                )
            }
        };

        serde_json::to_vec(&ViewDatasetPage {
            source_id: id,
            total_hosts,
            offset,
            limit: params.limit,
            returned: hostvars.len(),
            hostvars,
            groups,
        })
    }
    .map_err(|e| ApiError::internal(format!("failed to serialize view dataset: {}", e)))?;

    Ok(with_refresh_headers(
        Response::builder()
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ETAG, &etag),
        &refresh,
    )
    .body(axum::body::Body::from(body))
    .unwrap())
}

fn resolve_inherited<'a>(
    groups: &'a BTreeMap<&'a str, MergedGroup<'a>>,
    fields: Option<&'a str>,
    host_filter: &'a HostFilter,
) -> Inherited<'a> {
    Inherited::resolve(
        groups.iter().map(|(name, group)| GroupRef {
            name,
            hosts: &group.hosts,
            children: &group.children,
            vars: group.vars,
        }),
        inheritable(fields, host_filter),
    )
}

// Narrow a selection to the hosts whose vars, inherited ones included when the
// request asks for them, meet the filter.
fn retain_matching(
    snap: &ViewSnapshot,
    selection: &mut Vec<&str>,
    host_filter: &HostFilter,
    inherited: Option<&Inherited>,
) {
    let vars = snap.hostvars(selection);
    selection.retain(|host| {
        vars.get(host)
            .is_some_and(|v| host_filter.matches(host, &inherit::view(inherited, host, v)))
    });
}

// A group's vars with `exclude_fields` applied, borrowed through when it
// excludes nothing.
fn shape_group_vars<'a>(
    exclude: &VarSelect,
    vars: Option<&'a HostVars>,
) -> Option<Cow<'a, HostVars>> {
    vars.map(|vars| {
        if exclude.drops_nothing() {
            Cow::Borrowed(vars)
        } else {
            let mut owned = vars.clone();
            exclude.group_vars(&mut owned);
            Cow::Owned(owned)
        }
    })
}

// The per-member report, shared by /status and the view's detail page. One
// implementation because two would be two things that can disagree about the
// same members.
fn member_statuses(
    state: &Arc<AppState>,
    view: &View,
    snap: &crate::application::views::ViewSnapshot<'_>,
) -> Vec<ViewMemberStatus> {
    snap.members
        .iter()
        .map(|member| ViewMemberStatus {
            source_id: member.source_id.to_string(),
            cached: member.entry.is_some(),
            ownership_cached: member.ownership_cached(),
            ownership_mode: member.ownership_mode,
            age_seconds: member.entry.as_ref().map(|entry| entry.age_seconds()),
            is_fresh: member.entry.as_ref().is_some_and(|entry| entry.is_fresh()),
            ttl_seconds: member.default_ttl(view),
            total_hosts: member
                .entry
                .as_ref()
                .map(|entry| entry.dataset.hostvars.len())
                .unwrap_or(0),
            sync_health: state.sync_health.get(member.source_id).map(Into::into),
        })
        .collect()
}

// GET /api/v1/sources/{id}/status for a view.
// `host` and `group` resolved as on a source: `group` takes several names (a
// host in ANY of them), and the two together are ANDed. Each group is resolved
// by the snapshot, which knows which member owns it; with no `host`, the
// groups' members are the selection, so the whole view is never routed for a
// group-only read.
fn select<'a>(
    snap: &'a ViewSnapshot<'a>,
    host: Option<&str>,
    group: Option<&str>,
) -> Result<Vec<&'a str>, UnclaimedHosts> {
    let Some(groups) = group else {
        return snap.select(host, None);
    };
    let mut in_groups: Vec<&str> = Vec::new();
    for name in comma_names(groups) {
        if let Ok(members) = snap.select(None, Some(name)) {
            in_groups.extend(members);
        }
    }
    if host.is_none() {
        // What the whole-view read would have kept of these: hosts the view
        // serves, not every name a member's group happens to list.
        in_groups.retain(|h| snap.serves(h));
        in_groups.sort_unstable();
        in_groups.dedup();
        return Ok(in_groups);
    }
    let in_groups: HashSet<&str> = in_groups.into_iter().collect();
    let mut selection = snap.select(host, None)?;
    selection.retain(|h| in_groups.contains(h));
    Ok(selection)
}

pub fn status(
    state: &Arc<AppState>,
    id: &str,
    view: &View,
    params: StatusParams,
) -> Result<SourceStatus, ApiError> {
    let config = state.config();
    let snap = snapshot(
        &*state.cache,
        &config.sources,
        &state.advertised_scopes,
        id,
        view,
    );

    let selection = select(&snap, params.host.as_deref(), params.group.as_deref())
        .map_err(|unclaimed| unclaimed_error(id, view, unclaimed))?;

    // Group overrides resolved once per member, not once per host — the same
    // reason the source path does it (a full status was quadratic otherwise).
    let group_ttls: Vec<HashMap<&str, u64>> = snap
        .members
        .iter()
        .map(|member| member.group_ttls())
        .collect();

    let hosts: Vec<HostStatus> = selection
        .iter()
        .filter_map(|hostname| {
            // The snapshot's routing table, not a second scan of the members:
            // two implementations of "who owns this host" are two things that
            // can disagree, and this one answers a status the other one served.
            let index = snap.owner_index(hostname)?;
            let owner = &snap.members[index];
            let entry = owner.entry.as_ref()?;
            let age = entry.host_age_seconds(hostname)?;
            let ttl = owner.effective_ttl(view, hostname, &group_ttls[index]);

            Some(HostStatus {
                hostname: hostname.to_string(),
                age_seconds: age,
                is_fresh: entry.is_host_fresh(hostname, Some(ttl)),
                ttl_seconds: ttl,
            })
        })
        .collect();

    let members = member_statuses(state, view, &snap);

    Ok(SourceStatus {
        source_id: id.to_string(),
        dataset_age_seconds: snap.age_seconds(),
        dataset_is_fresh: snap.is_fresh(),
        ttl_seconds: snap.ttl_seconds(),
        total_hosts: snap.hosts().len(),
        returned: hosts.len(),
        // A view never syncs, so it has no sync health of its own. Each
        // member's is in `members` below, which is where the answer to "why is
        // this stale" actually lives.
        sync_health: None,
        hosts,
        members: Some(members),
    })
}

// GET /api/v1/sources/{id}/groups for a view.
pub fn groups(state: &Arc<AppState>, id: &str, view: &View) -> Vec<GroupInfo> {
    let config = state.config();
    let snap = snapshot(
        &*state.cache,
        &config.sources,
        &state.advertised_scopes,
        id,
        view,
    );

    // Already sorted: the merged namespace is a BTreeMap
    snap.groups()
        .into_iter()
        .map(|(name, group)| GroupInfo {
            name: name.to_string(),
            // The merge already deduplicated across members
            host_count: group.hosts.len(),
            children: group.children.iter().map(|c| c.to_string()).collect(),
            has_vars: group.vars.is_some(),
        })
        .collect()
}

// GET /api/v1/sources/{id}/groups/{group} for a view: the group as the
// members' merge has it. None when no member has it.
pub fn group(
    state: &Arc<AppState>,
    id: &str,
    view: &View,
    name: &str,
) -> Option<super::sources::GroupDetail> {
    let config = state.config();
    let snap = snapshot(
        &*state.cache,
        &config.sources,
        &state.advertised_scopes,
        id,
        view,
    );
    let groups = snap.groups();
    let group = groups.get(name)?;
    Some(super::sources::GroupDetail {
        name: name.to_string(),
        host_count: group.hosts.len(),
        children: group.children.iter().map(|c| c.to_string()).collect(),
        vars: group
            .vars
            .map(|v| v.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default(),
    })
}

// GET /api/v1/sources/{id}/hosts for a view.
pub fn hosts(
    state: &Arc<AppState>,
    id: &str,
    view: &View,
    params: &HostsParams,
    host_filter: &HostFilter,
) -> Result<HostList, ApiError> {
    let config = state.config();
    let snap = snapshot(
        &*state.cache,
        &config.sources,
        &state.advertised_scopes,
        id,
        view,
    );
    let hosts: Vec<String> = if params.is_plain() {
        snap.hosts().into_iter().map(str::to_string).collect()
    } else {
        // Selected as the view's /dataset selects: a named host no member
        // claims is a 404 here too.
        let mut selection = select(&snap, params.exact_hosts(), params.group.as_deref())
            .map_err(|unclaimed| unclaimed_error(id, view, unclaimed))?;
        if !host_filter.is_empty() {
            let view_groups = params.inherit.unwrap_or(false).then(|| snap.groups());
            let inherited = view_groups
                .as_ref()
                .map(|groups| resolve_inherited(groups, None, host_filter));
            retain_matching(&snap, &mut selection, host_filter, inherited.as_ref());
        }
        selection.sort_unstable();
        selection.dedup();
        selection.into_iter().map(str::to_string).collect()
    };

    Ok(HostList {
        source_id: id.to_string(),
        total_hosts: hosts.len(),
        hosts,
    })
}

// One line of GET /api/v1/sources.
//
// A configured view is listed whether or not any member has synced, unlike a
// source, which appears once it is in the cache. A view is a contract rather
// than an entry: it is listed so a consumer can discover it, and `is_fresh` /
// `age_seconds` say what state it is in.
pub fn info(state: &Arc<AppState>, id: &str, view: &View) -> CachedSourceInfo {
    let config = state.config();
    let snap = snapshot(
        &*state.cache,
        &config.sources,
        &state.advertised_scopes,
        id,
        view,
    );

    // A view holds no cache entry of its own, so "cached" means at least one
    // member has data to serve. With none, the freshness fields are null for
    // the same reason a never-synced source's are: a view whose members have
    // not synced is not a view of zero hosts, it is a view of nothing yet.
    let cached = snap.members.iter().any(|m| m.entry.is_some());

    CachedSourceInfo {
        source_id: id.to_string(),
        url: format!("/api/v1/sources/{id}"),
        kind: "view",
        cached,
        // A view gathers nothing; its members say what they are.
        federated: false,
        is_fresh: cached && snap.is_fresh(),
        age_seconds: cached.then(|| snap.age_seconds()),
        total_hosts: cached.then(|| snap.hosts().len()),
        // Nothing syncs a view. The members' health is on the view's /status.
        sync_health: None,
        related: crate::adapters::r#in::http::index::view_related(id),
    }
}

// One view, as a resource: the same shape a source's detail page has, with
// the members it routes to in place of the gathering configuration a view does
// not have.
pub fn detail(
    state: &Arc<AppState>,
    id: &str,
    view: &View,
) -> crate::adapters::r#in::http::detail::SourceDetail {
    let config = state.config();
    let snap = snapshot(
        &*state.cache,
        &config.sources,
        &state.advertised_scopes,
        id,
        view,
    );

    let cached = snap.members.iter().any(|m| m.entry.is_some());

    crate::adapters::r#in::http::detail::SourceDetail {
        source_id: id.to_string(),
        url: format!("/api/v1/sources/{id}"),
        name: view.name.clone(),
        kind: "view",
        cached,
        federated: false,
        is_fresh: cached && snap.is_fresh(),
        age_seconds: cached.then(|| snap.age_seconds()),
        ttl_seconds: snap.ttl_seconds(),
        total_hosts: cached.then(|| snap.hosts().len()),
        total_groups: cached.then(|| snap.groups().len()),
        // A view holds no serialized buffer of its own — it is merged per read
        // — so there is no size to report without doing the merge twice.
        dataset_bytes: None,
        // Nothing syncs a view; each member's health is in `members`.
        sync_health: None,
        // A view syncs nothing: its members' pages have their histories.
        history: Vec::new(),
        gathering: None,
        members: Some(member_statuses(state, view, &snap)),
        related: crate::adapters::r#in::http::index::view_related(id),
    }
}

// Every write route's answer for a view. A view gathers nothing, holds no cache
// entry and owns no host's data, so sync, eviction and host writes have no
// meaning on it — and inventing one (syncing every member, evicting all their
// entries) would let a request aimed at one consumer's view quietly re-gather
// somebody else's datacenter.
pub fn write_refused(id: &str, view: &View, action: &str) -> ApiError {
    ApiError::bad_request(format!(
        "'{}' is a view, not a source: it composes {} at read time and holds no cache \
         entry, so it cannot {}. Address the member source directly.",
        id,
        view.member_ids().join(", "),
        action
    ))
}

fn unclaimed_error(id: &str, view: &View, unclaimed: UnclaimedHosts) -> ApiError {
    metrics::counter!("unified_api_view_unclaimed_hosts_total", "view" => id.to_string())
        .increment(unclaimed.0.len() as u64);

    ApiError::not_found(format!(
        "no member of view '{}' claims {}. Members are {}; a host is routed by the \
         ownership declared in the view, so either its group is not listed or the \
         inventory source that ownership resolves against has not synced yet.",
        id,
        unclaimed.0.join(", "),
        view.member_ids().join(", ")
    ))
}

// Delegate the refresh to whoever owns each named host.
//
// Validation happens for EVERY routed member before any gather starts: a
// request naming hosts across two members, one of which does not allow
// on-demand refresh, is refused whole rather than half-refreshed.
async fn refresh_before_reading(
    state: &Arc<AppState>,
    view_id: &str,
    view: &View,
    host: Option<&str>,
) -> Result<RefreshOutcome, ApiError> {
    let hosts: Vec<String> = host
        .map(|h| {
            h.split(',')
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();

    if hosts.is_empty() {
        return Err(ApiError::refresh_needs_hosts());
    }

    let config = state.config();
    let snap = snapshot(
        &*state.cache,
        &config.sources,
        &state.advertised_scopes,
        view_id,
        view,
    );
    let routed = snap
        .route(&hosts)
        .map_err(|unclaimed| unclaimed_error(view_id, view, unclaimed))?;

    for (member, _) in &routed {
        let source = member
            .source
            .ok_or_else(|| ApiError::source_not_configured(member.source_id))?;
        if !source.allow_on_demand_refresh {
            return Err(ApiError::forbidden(format!(
                "view '{}' routes {} to source '{}', which does not allow on-demand \
                 refresh — set allow_on_demand_refresh: true on it to let a read \
                 trigger a gather",
                view_id,
                hosts.join(", "),
                member.source_id
            )));
        }
    }

    let mut merged = RefreshOutcome::default();
    let mut errors: Vec<String> = Vec::new();

    for (member, member_hosts) in routed {
        // Resolved for execution (script path into its checkout), not the bare
        // config entry: the refresh is about to run the member's connector.
        // Members come from the snapshot's sources, so the id is always configured.
        let source = state
            .source_for_sync(member.source_id)
            .expect("view members are configured sources");
        let connector = state.connector_for(&source.connector_type);
        let enrichment = state.enrichment(&config);

        let outcome = refresh_hosts(
            &*state.cache,
            &**connector,
            &*state.secrets,
            &state.sync_health,
            &state.advertised_scopes,
            &state.refresh,
            &state.syncs,
            member.source_id,
            &source,
            &member_hosts,
            // The view's TTL is the refresh GATE, not just a freshness label:
            // refresh_hosts only gathers hosts older than it. Passing None
            // leaves the member's own TTL governing, which is what "inherit"
            // has to mean for the answer to stay predictable.
            view.ttl_seconds,
            Some(&enrichment),
        )
        .await;

        merged.refreshed.extend(outcome.refreshed);
        merged.already_fresh += outcome.already_fresh;
        if let Some(error) = outcome.error {
            errors.push(format!("{}: {}", member.source_id, error));
        }
    }

    if !errors.is_empty() {
        merged.error = Some(errors.join("; "));
    }
    Ok(merged)
}

// Same headers, same meaning as the source path (sources.rs owns the constants;
// these are the same names, kept here so the two files do not have to expose
// each other's internals).
const HEADER_REFRESHED: &str = "x-unified-api-refreshed";
const HEADER_REFRESH_ERROR: &str = "x-unified-api-refresh-error";
const HEADER_REFRESHED_HOSTS: &str = "x-unified-api-refreshed-hosts";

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

// Same reasoning as the source path, which owns the explanation: an invalid
// value skips its header rather than being deferred into a `body()` unwrap that
// panics the handler.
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

fn if_none_match(headers: &HeaderMap, etag: &str) -> bool {
    headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|value| {
            value.split(',').any(|candidate| {
                let candidate = candidate.trim();
                candidate == etag || candidate == "*"
            })
        })
}

// The paginated envelope, field for field the one a source returns. Borrowing,
// like its counterpart: a group filter can select most of a large view.
#[derive(Serialize)]
struct ViewDatasetPage<'a> {
    source_id: &'a str,
    total_hosts: usize,
    offset: usize,
    limit: Option<usize>,
    returned: usize,
    hostvars: HashMap<&'a str, Cow<'a, HostVars>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    groups: Option<BTreeMap<&'a str, PageGroup<'a>>>,
}

// A view's group on a filtered page: MergedGroup's three keys, with
// `exclude_fields` applied to its vars, as on a source.
#[derive(Serialize)]
struct PageGroup<'a> {
    hosts: Vec<&'a str>,
    children: Vec<&'a str>,
    vars: Option<Cow<'a, HostVars>>,
}
