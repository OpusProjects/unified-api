# Contributing to Unified API

Thanks for helping out! This is a small project with a few firm conventions —
following them keeps the history clean and the architecture intact.

## Workflow: one logical change per PR

`main` moves only through squash-merged pull requests, one **logical change** per PR —
a fix, a dependency bump, a doc edit each get their own. This keeps every change
independently reviewable, bisectable, and revertable.

```bash
git checkout main && git pull
git checkout -b <type>/<short-name>       # e.g. fix/atomic-cache-updates
# ...make exactly one change, test it...
git commit -am "Short imperative title"
git push -u origin <type>/<short-name>
gh pr create --base main
```

### Commit / PR message style

Commit and PR titles follow [Conventional Commits](https://www.conventionalcommits.org/en/v1.0.0/):
release-please reads them to pick the next version and to write the CHANGELOG.

- Title: `<type>: short imperative summary`, lowercase after the colon —
  `feat: add SSH connector with parallel execution`, `fix: lost updates in
  cache`. Types in use: `feat`, `fix`, `perf`, `refactor`, `docs`, `test`,
  `build`, `chore`.
- A breaking change adds `!` after the type (`feat!: ...`) or a
  `BREAKING CHANGE:` footer in the body.
- The squashed title is the CHANGELOG line and decides the next version, so
  write it for someone reading the release notes: what changes for them. See
  [docs/releasing.md](docs/releasing.md).
- Body (when the change needs explaining): plain prose, *what* and *why*, wrapped
  at ~72 columns. The problem first, then the change.

## CI gates

Every PR must pass, in this order (run them locally before pushing):

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

A change in `ui/` has its own checks, run from that directory:

```bash
npm ci
npm run lint            # formatting (npx prettier --write . fixes it)
npm run typecheck
npm run build
npm run test:e2e        # Playwright, against a mocked API
```

## Architecture rules

The layout is hexagonal — see [docs/architecture.md](docs/architecture.md). The two
rules that matter when writing code:

1. **Use-case logic lives in `src/application/` only.** HTTP handlers and the
   scheduler are thin translators; if you find yourself orchestrating
   connector-cache-secrets work in a handler, move it to an application function.
2. **Cache mutations must use the atomic `CachePort::update` / `merge_or_insert`
   operations.** Never `get` → modify → `set`: the cache returns clones, and that
   pattern silently loses concurrent writes.

Dependency direction is `adapters → application → ports → domain`, never the reverse.
`domain/` stays pure: `std` + `serde` only, plus the types it shares with unified-gitops from
[libs](https://github.com/OpusProjects/libs) (`Credential`, `LdapConfig`).

## Code comments

The codebase carries **teaching comments** that explain Rust concepts to the
maintainers. They are intentional — do not strip them when refactoring; move them
with the code they explain. When you add a non-obvious Rust construct, a comment in
the same spirit is welcome. Beyond those, comment only when the *why* is non-obvious.

## Adding an HTTP endpoint

1. Handler in the matching file under `src/adapters/in/http/` (one file per resource)
2. Route in `src/adapters/in/http/routes.rs`
3. Register the handler in `paths(...)` — and any response structs in
   `components(schemas(...))` — in `src/adapters/in/http/openapi.rs`, or it won't
   appear in Swagger
4. Integration test in `tests/`

## Working on the web UI

The web UI is in `ui/` (TypeScript and React, built with Vite) and needs Node.js 22 or newer.
A change to the API and the page that shows it go in the same PR.

```bash
cargo run                     # the service, on :8182

# in another terminal
cd ui && npm ci
UNIFIED_API_URL=http://localhost:8182 npm run dev    # http://localhost:5173, proxying the API
```

Set `UNIFIED_API_KEY` as well when the service has API keys: the dev server adds the key itself,
so it never reaches the browser. Run `npx playwright install chromium` once before the first
`npm run test:e2e`; a service does not have to be running for the tests.

- **The API's types are generated, never written by hand.** After a change to the API, run
  `npm run generate:api` in `ui/` with the service running; it reads `/api-docs/openapi.json` from
  `UNIFIED_API_URL` and writes `ui/src/api/schema.ts`. The tests' fixtures use the same types, so
  a change that breaks the UI breaks the typecheck.
- **The look comes from two shared packages.** `@opusprojects/ui` (components and styles) and
  `@opusprojects/console` (the shell, lists, health, metrics and sign-in) are used by every UI, and
  are changed in [ui](https://github.com/OpusProjects/ui). Only what is this service's own is here.

## New releases of libs and ui

A new release of [libs](https://github.com/OpusProjects/libs) (the shared crates) or
[ui](https://github.com/OpusProjects/ui) (the two web packages) arrives as a pull request,
`build: move to libs vX.Y.Z` or `build: move to ui vX.Y.Z`. The **Shared libraries** workflow looks for one
every day, and at once when it is run from the Actions tab. Dependabot leaves them alone.

- Review it and merge it once its checks are green. If it changes what a person sees, give it a `feat` or
  `fix` title first, since the title is the CHANGELOG line
- If it needs changes here, push them to its branch: from then on the workflow leaves that branch alone
- If a CI run in it waits for approval, approve it, as in
  [a release PR](docs/releasing.md#when-the-release-prs-checks-wait-for-approval)
- Close it to skip that release: it is not opened again until there is a newer one

## Releases

Releases are cut by release-please; no one bumps a version, edits the CHANGELOG
or pushes a tag by hand. Every merge into `main` updates one open
`chore: release vX.Y.Z` pull request, and merging it creates the tag, the GitHub
Release and the `ghcr.io/opusprojects/unified-api:X.Y.Z` image. Only releases publish
images: `latest` always means the newest release, never the tip of `main` —
consumers should still pin the version tag. See
[docs/releasing.md](docs/releasing.md).

## Running the test suite

```bash
cargo test                # unit + integration; integration tests use the fixtures under tests/
```

The sample scripts under `tests/adapters/out/` (`connectors/`, `enrichers/`,
`output/`) are plain Python — no external services are needed to run the full
suite. See [docs/testing.md](docs/testing.md) for what the suite covers, running
a subset, and where new tests belong.
