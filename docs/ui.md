# Web UI

The image serves a web UI on the same address as the API: open the instance's
address in a browser, sign in, and see its sources, endpoints, projects,
credentials, federation topology, metrics and configuration, with a host
search across all of it.

The UI lives in this repository, in `ui/`, and is released with the service: the
image holds the UI of the same commit, and the service serves the built files
itself, with no proxy in front and no second container. What it shares with
unified-gitops' UI comes from the packages of [ui](https://github.com/OpusProjects/ui).

## Turning it on

```yaml
# config.yaml
server:
  ui:
    enabled: true
    assets_dir: "/usr/share/unified-api/ui"   # where the image puts the build
```

The bundled `config/config.yaml` already has this block, so the image serves
the UI out of the box. A deployment with its own configuration adds it.

- `assets_dir` needs `enabled: true`: the UI signs in through the API's login
  page and its session cookie, which exist only with it. Validation refuses
  the one without the other.
- `assets_dir` is restart-only: the routes are built once at startup. A
  reload that changes it says so in `restart_required`.
- A directory with no `index.html` is logged as a warning at startup; the API
  works as before and only the UI is missing.

## What is served where

| Path | With a UI | Without |
|---|---|---|
| `/` | the UI | redirect to `/swagger-ui/` |
| `/sources`, `/topology`, … (any page of the UI) | the UI | 404 |
| `/assets/*` | the UI's files, cached for good (their names change with their content) | 404 |
| `/metrics` | the UI's Metrics page for a browser (`Accept: text/html`); the Prometheus text for everyone else | the Prometheus text |
| `/api/...`, `/swagger-ui/`, `/api-docs/` | unchanged; an unknown API path is still a JSON 404, never the UI | unchanged |

The UI's own files are public: they hold no data. Every call the UI makes for
data goes through the same authentication as any other client.

## Signing in

The UI has no login of its own. A call without a session gets a 401, and the
UI sends the browser to the API's login page (`/api/v1/login`, an API key or
LDAP: see [ldap-login.md](ldap-login.md)), with `?next=` set to the page it
was on. After signing in the browser returns there.

A session lasts one hour (`server.ui.session_ttl_seconds`). A minute before the
end, the page counts down, and **Stay signed in** starts the hour again, up to
12 hours after the login.

A login with no `next` (someone opening `/api/v1/login` directly) lands on
`server.ui.home`, which defaults to `/` when `assets_dir` is set and to the
API's own pages (`/api/v1/`) when it is not. Signing out from the UI returns to
the login page with `next=/`, so signing straight back in returns to the UI.

What a person can see and do is what their key, or their LDAP access rule,
allows: a restricted key sees only its sources and endpoints, and the
admin-only pages (projects, credentials, configuration) are left out of the
menu.

## Ordering and filtering a table

Click a column's name to order the table by it, either way, or to filter it:
by a text, or by ticking the values you want. Filters of several columns add
up, and **Clear filters** under the table takes them all off.

## Working on the UI

Its code is in `ui/`, beside the API it shows. [CONTRIBUTING.md](../CONTRIBUTING.md#working-on-the-web-ui)
says how to run it against a local service, its checks, and how to regenerate the API types.
