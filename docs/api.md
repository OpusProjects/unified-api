# REST API

Interactive documentation lives at **`/swagger-ui/`** (the root `/` redirects there),
with the raw OpenAPI spec at `/api-docs/openapi.json`. This page is the quick
reference; the spec is generated from the code and is always authoritative.

- [Authentication](#authentication)
- [Errors](#errors)
- [Health](#health)
- [Sources](#sources)
- [Enrichers](#enrichers)
- [Output endpoints](#output-endpoints)
- [Connectors (admin-only)](#connectors-admin-only)
- [Projects (admin-only)](#projects-admin-only)
- [Configuration (admin-only)](#configuration-admin-only)

---

## Authentication

API keys are defined as `api_keys` items (see [configuration](configuration.md#api_keys));
each key's secret lives in the environment variable the definition names, never
in the YAML. The legacy `UNIFIED_API_KEY` environment variable still works and
acts as one extra admin key. Either header authenticates:

```
X-API-Key: <key>
Authorization: Bearer <key>
```

Wrong or missing key → `401`. Keys are compared in constant time. Health probes
(`/healthz`, `/readyz`), `/metrics` and the Swagger UI remain public. With no
keys configured at all, authentication is disabled (useful for local
development) and the app logs a warning at startup.

`/metrics` is public because that is what a Prometheus scrape config expects,
but its exposition labels every source id and host count — a description of
your inventory topology. On a shared network set
`server.metrics_require_auth: true` and give the scraper a key; the flag
applies on a [configuration reload](config-api.md), no restart needed. The
health probes stay public regardless, since they carry no inventory data.
With no keys configured the flag has no effect, because authentication is off
entirely.

### Authorization

Each key has a role:

- **`admin`** — every route, every id.
- **`restricted`** (the default) — only the source ids in its `sources` list
  and the endpoint ids in its `endpoints` list.

For a restricted key: list routes (`GET /sources`, `GET /endpoints`) are
*filtered* to the allowed ids; id routes on anything else return `403`.
Running an enricher requires permission on the enricher's **target** (that is
what it writes to). Running an output endpoint requires the **endpoint** id
only — granting an endpoint grants its rendered output even if the key cannot
read the underlying sources raw.

Rotation is external by design: swap the secret in the env var (Secret, Vault,
…) and restart — no config change involved.

**CORS** is off by default (no CORS headers; server-to-server consumers are
unaffected). Browser-based consumers need their origins listed in
`server.cors_allowed_origins` — see [configuration](configuration.md). The
list applies on a [configuration reload](config-api.md), so adding a new
dashboard's origin needs no restart.

---

## Errors

**Every** failure from every route carries the same JSON body:

```json
{ "error": "source 'src-d42' is not in the cache (never synced, or evicted)" }
```

The message distinguishes cases that share a status code — `404` from
`/dataset` means "not in the cache", `404` from `/sync` means "not
configured", and a `404` from `DELETE .../hosts/{hostname}` names whichever
of the two is missing. Treat the text as loggable, not matchable: branch on the
status code, read the message.

That includes `401`: the API-key middleware rejects a request before any
handler runs, but it renders the same shape — `missing API key` names the
header to pass, `invalid API key` means one was passed and matched nothing.
It also includes `413`: a request body larger than `server.max_body_bytes`
(default 2 MiB) is refused with a body naming that key and the limit.

---

## Health

Three unauthenticated probes, meant for load balancers, orchestrators and Prometheus rather than for consumers.

| Route | Meaning |
|---|---|
| `GET /healthz` | Liveness — always `200 ok` while the process runs |
| `GET /readyz` | Readiness — `200` when no sources are configured or at least one has synced; `503` otherwise, with the pending list. `server.readyz_require_all_sources: true` waits for every source |
| `GET /metrics` | Prometheus metrics (sync/enrich/endpoint counters and durations, per-source freshness gauges) — see [observability](observability.md) |

---

## Sources

Reading cached inventory: what is configured, how fresh it is, and the datasets and groups themselves.

| Route | Meaning |
|---|---|
| `GET /api/v1/sources` | Cached sources with freshness, host counts and sync health, then every configured [view](views.md) (`kind: "view"`) |
| `GET /api/v1/sources/{id}/dataset` | The cached dataset (hostvars + groups); supports `ETag`/`If-None-Match`; paginate/filter with `?limit=&offset=&host=&group=&filter=&fields=&exclude_fields=&groups=` — the same selectors as the [builtin endpoints](endpoints.md#builtin-transformers); `?host=x&refresh=true` brings those hosts up to date first — see [on-demand refresh](on-demand-refresh.md) |
| `GET /api/v1/sources/{id}/groups` | Group names with host counts and children — no facts |
| `GET /api/v1/sources/{id}/hosts` | Hostnames only, sorted; `?host=&group=&filter=` select them exactly as on `/dataset` |
| `GET /api/v1/sources/{id}/status` | Per-host age/TTL/freshness; `?host=` names hosts, `?group=` any of several groups, ANDed. `total_hosts` counts the whole source, `returned` this response |
| `GET /api/v1/sources/{id}/scope` | The ownership scope this source advertises — config-derived (an explicit `advertise_scope`, an SSH source's `hosts_from_source` pattern, or a view's member-ownership union), so it answers before anything has synced. `declared: false` = no claim |
| `POST /api/v1/sources/{id}/sync` | Run the connector now. `?host=x` (comma-separated list) or `?group=y` scope the sync; `&refresh_origin=true` makes a federated source's origin re-gather first — see [on-demand refresh](on-demand-refresh.md) |
| `PUT /api/v1/sources/{id}/hosts/{hostname}` | Upsert one host's vars in the cache (body: JSON object) |
| `DELETE /api/v1/sources/{id}/hosts/{hostname}` | Remove a host from the cached dataset |
| `DELETE /api/v1/sources/{id}` | Drop the whole cache entry (the configuration is untouched) |

A sync always answers `200` with a result body — `success: false` carries the
connector or credential error rather than mapping it to an HTTP status:

```json
{
  "source_id": "src-section9",
  "success": true,
  "scope": "full",
  "total_hosts": 42,
  "total_groups": 5,
  "sync_duration_ms": 130,
  "error": null,
  "coalesced": false
}
```

`404` means the source id itself isn't configured. A sync that changed which
hosts the source holds also says which, with `hosts_added`, `added`,
`hosts_removed` and `removed` (see [Sync and pull history](#sync-and-pull-history)).

The request's `x-request-id` travels into the connector as `SOURCE_CONFIG`'s
`trigger` key (scheduled syncs say `scheduled`, on-demand refreshes say
`refresh`), so a connector's own logs can be stitched into the same trace as
the access log — end to end from consumer to script.

Concurrent **full** syncs of one source coalesce: they always ran one after
another (so an older gather can never overwrite a newer one), but each used to
pay for its own complete gather — N impatient requests were N sequential
datacenter inventories. Now a full sync that finds a full sync completed while
it queued answers from that result instead, with `coalesced: true` and
`sync_duration_ms: 0`: a sync that *started after the request began* is
everything the request could have asked for. Scoped syncs (`?host=`,
`?group=`) and `refresh_origin` requests never coalesce — they ask for
something a plain bulk gather does not deliver — and a *failed* sync satisfies
nobody: the next request in the queue gathers for real.

### Views

A [view](views.md) answers on every route above, in the same shapes: a per-host
read is served by whichever member owns that host, and `refresh=true` is
delegated to that member. `GET .../status` gains a `members` array — each with
an `ownership_mode` (`declared`/`advertised`/`fallback`/`unknown`) saying how
its routing pattern was determined — and the
write routes (`POST .../sync`, `DELETE`, host `PUT`/`DELETE`) answer `400` with
a body naming the members — a view gathers nothing and holds no cache entry.

One read semantic differs, deliberately: on a view, a **named** host that no
member claims is a `404` rather than an empty result, because the request cannot
be routed at all. An unmatched `?group=` is still an empty result.

`DELETE /api/v1/sources/{id}` drops the cached entry and reports how many
hosts went with it. It removes **cached data, not configuration**: a source
still configured will be refilled by its next scheduled sync or
an explicit `POST .../sync`. The point is a source you have *removed* from
config, whose entry would otherwise be served — and re-persisted in
snapshots — until the next restart.

### Sync health

`GET /sources` and `GET /sources/{id}/status` carry a `sync_health` block once
a source has synced at least once in the current process:

```json
{
  "sync_health": {
    "last_attempt_age_seconds": 45,
    "last_success_age_seconds": 21600,
    "last_error": "ssh: connection refused (motoko.section9.net)",
    "consecutive_failures": 12
  }
}
```

The freshness fields answer *how old is this data*; these answer *is anything
still managing to refresh it*. The example above is the case that used to be
invisible outside the logs: data six hours old, still being served, with a
connector that has failed twelve times since. A long sync interval and a
broken connector both look like a dataset slowly getting older — only
`last_error` and `consecutive_failures` tell them apart.

The same block, in the same shape, appears on the other periodic work:
`GET /enrichers` carries one per enricher (a permanently failing enricher, or
one whose target never syncs, is the same "only in the logs" problem), and
`GET /projects` carries one per project — which is where "the checkout exists
but is stuck on a stale commit because every pull fails" becomes visible,
since `checkout_present` stays `true` the whole time.

A successful sync clears `last_error` and resets `consecutive_failures` to 0,
but `last_success_age_seconds` is deliberately kept across failures.

The block is absent when no sync has been attempted yet, and a source that
has **never** synced successfully has no cache entry, so it doesn't appear in
`GET /sources` at all — watch `unified_api_source_cached` or `/readyz`'s
`sources_pending` for that case.

### Sync and pull history

The health block sums up the runs; `history` lists them. `GET /sources/{id}`
carries a source's last syncs and `GET /projects` each project's last pulls,
newest first, up to 50 each, kept in memory since the process started (a
restart starts them over, as it does the health):

```json
{
  "history": [
    {
      "started_at": 1793116800,
      "duration_ms": 4210,
      "trigger": "manual",
      "by": "key-ops",
      "scope": "full",
      "hosts": 1234,
      "groups": 12,
      "hosts_added": 2,
      "added": ["web-41.example.com", "web-42.example.com"],
      "hosts_removed": 1,
      "removed": ["db-07.example.com"]
    },
    {
      "started_at": 1793113200,
      "duration_ms": 300000,
      "trigger": "scheduled",
      "scope": "full",
      "error": "sync timed out after 300s"
    }
  ]
}
```

- `trigger`: `scheduled` (the timer), `manual` (Sync, Pull, the API),
  `refresh` (an on-demand read with `?refresh=true`, here or on a downstream
  unified-api federating this source) or `startup` (a clone of a missing
  checkout, at boot or on a reload). Set by unified-api from how the run was
  started: an `x-request-id` reaches the script, not the history. `refresh`
  for a `POST /sync` comes from the `X-Unified-API-Refresh` header a
  downstream instance's remote connector sends with `refresh_origin=true`;
  any key allowed to sync could send it too, and its `by` still names that
  key.
- `by`: who asked, the API key's name or the signed-in user, for a manual run
  and for a downstream instance's refresh (its key); shown to admin keys only.
- A sync has `scope` (`full`, `host:a,b`, `group:x`), and `hosts` and
  `groups` when it worked; a pull has `revision_before` and `revision`, the
  commit it found the checkout at and left it at. `error` when it failed.
- `hosts_added` and `hosts_removed` count the hosts a sync that worked
  brought into the source and took out of it; `added` and `removed` name the
  first 20 of each side, sorted. They are absent when the hosts did not change
  (a sync that only updated variables), on the source's first data, which has
  nothing before it to compare against, and on a failed run. A host or group
  sync can only add what it covered, so the hosts it did not ask about are
  never reported as removed. The response of `POST /sources/{id}/sync` carries
  the same four fields.
- A refresh that outlasts its budget is a row too, with its `error`
  (`refresh did not finish within 10s`) and the time it waited.
- A sync's `duration_ms` is the gather and the cache write, as the
  `sync_duration_ms` of the sync response; enrichment re-applied after it is
  not included. Two pulls of one project never overlap: the second waits.
- A sync that coalesced into one already running is not a run of its own:
  the one that ran is in the history. A view's is empty: it syncs nothing.

### Discovery

Two cheap routes answer "what's in this source" without transferring the
facts, which matters because auto-groups take their names from fact keys —
the group set is data-dependent and can't be read off the config:

```bash
curl localhost:8182/api/v1/sources/src-d42/groups   # [{"name":"linux","host_count":412,...}]
curl localhost:8182/api/v1/sources/src-d42/hosts    # {"total_hosts":987,"hosts":["..."]}
```

Both are served from the cache and answer `404` only when the source isn't
cached. `host_count` counts unique members.

### Dataset pagination

Without query parameters, `/dataset` returns the **raw Dataset** — the exact
shape consumers parse, unchanged. That is a lot of JSON for an enterprise
inventory (1000 hosts ≈ 8-10MB), so add any of `limit`, `offset`, `host`,
`group`, `filter`, `fields`, `exclude_fields` or `groups` and the response becomes a paginated envelope instead:

```
GET /api/v1/sources/src-d42/dataset?limit=50&offset=100
GET /api/v1/sources/src-d42/dataset?group=linux&limit=50
```

```json
{
  "source_id": "src-d42",
  "total_hosts": 987,
  "offset": 100,
  "limit": 50,
  "returned": 50,
  "hostvars": { "...50 hosts, sorted by name for stable pages..." : {} },
  "groups": { "...all groups (or just the filtered one with ?group=)..." : {} }
}
```

`host=` returns a single host, `group=` restricts to that group's members
(and returns only that group). Group membership lists are always included —
they're tiny next to the hostvars, which carry the facts.

`host=` also takes **patterns**: with a `*` or `?` anywhere in the list,
every entry is matched case-insensitively (`host=*.aa1.pqe,web0?`). A
pattern only selects — matching nothing is an empty result, never a view's
404 for an unclaimed host — and `refresh=true` refuses it with a `400`,
because one read could otherwise gather hundreds of hosts.

`group=` takes several groups (a host in any of them), and `filter=`
(conditions on hostvars, `;`-separated) narrows the hosts too. `host`,
`group` and `filter` are ANDed and apply before paging, so `total_hosts`
counts the matches — the condition syntax is in
[endpoints: filtering by hostvars](endpoints.md#filtering-by-hostvars).
`fields=` keeps only some hostvars and `exclude_fields=` drops some, from
host and group vars alike.
Combine them with `fields=` to fetch a few facts of the matching hosts only:

```
GET /api/v1/sources/src-vmware/dataset?filter=vmware_power_state=poweredOff&fields=vmware_vcenter,vmware_num_cpu
```

#### Dotted paths

`fields`, `exclude_fields` and the keys in `filter` may be **paths into
objects**: `monitor.name` is the `name` key of the `monitor` object. The
same holds on the [builtin endpoints](endpoints.md#builtin-transformers),
where a csv column may be a path too.

```
GET /api/v1/sources/src-monitoring/dataset?filter=monitor.status=DOWN&fields=monitor.name,monitor.poller
GET /api/v1/sources/src-monitoring/dataset?exclude_fields=monitor.services
```

- A name that is a top-level key — dots and all — is that key, so a request
  written before paths existed selects what it always did.
- Paths walk into objects only, never into lists: `monitor.services.name`
  finds nothing (a filter sees a missing var).
- Several paths under one root come back as one object:
  `fields=monitor.name,monitor.status` → `{"monitor": {"name": …, "status": …}}`.

#### How much group membership: `groups=`

A dataset read carries the source's groups. By default (`groups=all`) that is
every group with its full member list, whatever hosts were selected — and on
a large source the lists are most of a narrow read:

| ~1,000 hosts, 40 groups, `host=<one>` | Raw | gzip |
|---|---|---|
| `groups=all` (default) | 444,420 B | 24,892 B |
| `groups=matching` | 3,516 B | 709 B |
| `groups=none` | 2,489 B | 613 B |

- `matching`: only the groups a returned host is in, each cut to the returned
  hosts, plus every group that has a kept group among its children (walked
  up, so grandparents stay), with `children` cut to kept groups. Group vars are
  kept as they are (minus `exclude_fields`). `all` stays too: every host is in it,
  listed or not, and its vars are theirs.
- `none`: no `groups` key at all.
- With `group=`, only those groups are candidates, as before.

Measured on a dataset of that size, 2026-10-24.

#### Group vars per host: `inherit=`

A group's vars stay on the group. With `inherit=true`, the vars in `fields` and
`filter` are read through a host's groups too, and come back on the host:

```
GET /api/v1/sources/src-d42/dataset?fields=os,service_level&inherit=true&groups=none
```

- The rules are the ones of the builtin endpoints: see
  [reading group vars per host](endpoints.md#reading-group-vars-per-host).
- `fields` is required on `/dataset`: `400` without it.
- `/hosts` takes it for its `filter`, and needs no `fields`.
- On a view, the groups are the view's merged ones.

#### Names only: `/hosts` with selectors

`GET /sources/{id}/hosts` takes `host=`, `group=` and `filter=`, chosen exactly
as on `/dataset` (patterns, dotted keys, ANDed), and answers names only — the
cheap answer to "which hosts are X":

```
GET /api/v1/sources/src-monitoring/hosts?filter=monitor.poller=poller-1
```

A malformed `filter` answers `400` with the condition named.

An unmatched filter is an **empty result**, not a `404`: a filter that
matches nothing is an empty collection, not a missing resource. This matters
for `group=` in particular, because auto-groups take their names from fact
keys — `?group=autofs` is a valid query that selects nothing until some host
reports autofs data. `404` means the *source* isn't in the cache.

### Conditional requests and compression

Most consumers poll: AWX pulls the same inventory on a schedule, federation
peers re-fetch sources that usually haven't changed. Two standard HTTP
mechanisms keep that cheap, and both are transparent to clients that ignore
them:

**ETag / If-None-Match.** Every plain `/dataset` response (no query
parameters) carries a strong `ETag` derived from the dataset's serialized
bytes. Send it back on the next poll and the server answers `304 Not
Modified` with an empty body while the dataset is unchanged — no
serialization, no transfer, just a header comparison:

```bash
$ curl -sD- localhost:8182/api/v1/sources/src-d42/dataset -o inventory.json | grep -i etag
etag: "cafe1234deadbeef-524288"

# Later polls: full body only when something actually changed
$ curl -s -H 'If-None-Match: "cafe1234deadbeef-524288"' \
       -w '%{http_code}\n' localhost:8182/api/v1/sources/src-d42/dataset
304
```

The ETag changes whenever the dataset does (sync, enricher, host PUT/DELETE)
and is stable across restarts for identical data.

Filtered and paginated queries carry a validator too, so a consumer polling
one slice (`?group=linux` every few minutes) gets `304` while nothing
changes. It is built differently — from the cache's write counter plus the
query parameters, rather than the response bytes — which has two
consequences worth knowing:

- **Any write invalidates it**, including a sync of an unrelated source. You
  may get a full body back when your slice didn't actually change. Never
  stale, occasionally redundant.
- **It does not survive a restart.** The counter starts from zero again, so a
  stored validator stops matching and the client re-fetches once. The plain
  path's content-derived ETag does survive.

**Gzip.** Responses are compressed when the client sends
`Accept-Encoding: gzip` (`curl --compressed`, and most HTTP libraries, do by
default). Inventory JSON repeats the same variable names for every host, so
it typically shrinks ~10×, which matters for WAN consumers like remote
federation. Clients that don't advertise gzip get identity bytes, unchanged.

---

## Enrichers

Listing the configured enrichers, and running one against its target's cached dataset.

| Route | Meaning |
|---|---|
| `GET /api/v1/enrichers` | Configured enrichers with target readiness and `sync_health` |
| `POST /api/v1/enrichers/{id}/run` | Run an enricher against its target's cached dataset |

`404` if the enricher isn't configured **or** its target has never synced.
The result reports `hosts_updated` / `hosts_removed` and any script error.
For declarative merges, `404` is also returned if the source has never synced.
Like a sync, the request's `x-request-id` reaches a script enricher as
`SOURCE_CONFIG`'s `trigger` key (`scheduled` for background runs; a run
re-applying enrichment after a sync inherits that sync's trigger).

---

## Output endpoints

Running a configured transformer and returning whatever it produces, unaltered.

| Route | Meaning |
|---|---|
| `GET /api/v1/endpoints` | Configured endpoints and whether their sources are cached |
| `POST /api/v1/endpoints/{id}` | Run the transformer and return its output verbatim |
| `GET /api/v1/endpoints/{id}` | The same, with query parameters as the dynamic parameters |

The optional JSON body is passed to the script as dynamic parameters
(`ENDPOINT_PARAMS`), overriding static `config` where the script chooses to.
`503` if a required source isn't in the cache yet.

```bash
curl -X POST localhost:8182/api/v1/endpoints/ep-ansible-full \
     -H 'Content-Type: application/json' \
     -d '{"filter": "os=OracleLinux"}'

# Same run, reachable by anything that can only fetch a URL
curl 'localhost:8182/api/v1/endpoints/ep-ansible-full?filter=os=OracleLinux'
```

Rendering an inventory is a read, so `GET` works too — for browsers, proxy
caches, and tools that only take a URL. A query string carries no types, so
every parameter arrives at the script as a **string**; the script sees the
same `ENDPOINT_PARAMS` object either way. Use `POST` when a parameter has to
be a real number, boolean, or nested structure.

---

## Connectors (admin-only)

What each [connector](connectors.md#connectors-and-sources) runs, which sources
use it, and how they are doing — restricted keys always get `403`, since a
connector names a script, its project and its arguments.

| Route | Meaning |
|---|---|
| `GET /api/v1/connectors` | Every connector item, then the two built-ins (`remote`, `static_inventory`, flagged `built_in: true`) |
| `GET /api/v1/connectors/{id}` | One of them; `404` when it is neither an item nor a built-in |

Each carries `connector_id`, `name` (the description, or the id),
`connector_type` (`script`, `ssh`, `remote`, `static_inventory`), `built_in`,
`project_id`, `path`, `script_args`, `host_args`, `timeout_seconds` (null for
the built-ins), `used_by` — each source naming it, with `source_id`, `name`,
the `timeout_seconds` it actually syncs under (its override or the
connector's), `failing` and `synced` — and
`health`, those sources' sync health counted: `sources`, `healthy`, `failing`,
`never_synced`. A broken script reads as a connector whose sources all fail at
once. Full example in [connectors](connectors.md#inspecting-connectors-apiv1connectors).

Connectors are additive to what the API always answered: `GET /api/v1/sources/{id}`
names the source's connector as `gathering.connector`, and `gathering.project_id`
is null for remote and ssh sources (nothing runs from a checkout); `GET
/api/v1/projects` lists under `used_by.connectors` the connectors whose scripts
live in each checkout; and `GET /api/v1/` links `connectors` for an admin key.

---

## Projects (admin-only)

Operational routes for git project checkouts — restricted keys always get `403`.

| Route | Meaning |
|---|---|
| `GET /api/v1/projects` | Configured projects with `checkout_present`, their sync settings, `sync_health`, and `used_by` (the `connectors`, `sources`, `enrichers` and `endpoints` that run from the checkout — `connectors` is new in 0.35) |
| `POST /api/v1/projects/{id}/sync` | Clone/update the checkout to the branch tip, on demand |

The sync route is how a pipeline in the scripts repository rolls new script
versions without restarting the app (see
[configuration → projects](configuration.md#projects)): `200` with the
duration on success, `502` when git fails (bad URL, auth, network), `404` for
an unknown project id. Scripts are re-read from disk on every execution, so an
updated checkout takes effect on the next run.

---

## Configuration (admin-only)

Present only where `config_api.enabled` is set; otherwise every route below
answers `403` with a body saying so. Restricted keys always get `403` — these
files describe the estate.

| Route | Meaning |
|---|---|
| `GET /api/v1/config` | Every file (at any depth) with its sha256, what is missing (only ever `config.yaml`), whether it still loads, whether the process is running it |
| `GET /api/v1/config/{path}` | One file verbatim, by its path with slashes (`sources/dc1/src-d42.yaml`); `ETag` is the sha256, `If-None-Match` answers `304` |
| `PUT /api/v1/config/{path}` | Create or replace one file (raw YAML body); folders are created |
| `DELETE /api/v1/config/{path}` | Remove one file, and the folders it leaves empty |
| `PUT /api/v1/config` | Replace the whole directory in one transaction |
| `POST /api/v1/config/validate` | Dry run — the checks `--check-config` runs, nothing written; unlike it, a previous version's form (0.35 ssh connectors) is refused, not converted |
| `POST /api/v1/config/reload` | Apply what is on disk to the running process |

Writes take `?reload=true` to apply the change as part of the write. Status
codes: `400` the directory would not load (body carries `errors`, an array of
every problem, alongside the usual `error`), `409` it would break the running
process (a key's env var is missing, or authentication would be turned off),
`412` `If-Match` did not match, `404` not a configuration path. The summary and
reload report count `connectors` beside the other sections.

Nothing is written unless the whole proposed directory validates, and nothing
is applied unless it can be applied completely. Full contract, including which
settings still need a restart: [Configuration API](config-api.md).
