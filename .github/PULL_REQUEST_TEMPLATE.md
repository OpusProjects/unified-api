<!--
One logical change per PR (see CONTRIBUTING.md). Describe the problem first,
then the change. Delete sections that don't apply.
-->

## Problem

What's wrong or missing today?

## Change

What this PR does, and why this approach.

## Compatibility

Any behavior change for API consumers or config? Note breaking changes here
(and mark the title with `!`, e.g. `feat!: ...`).

## Checklist

- [ ] `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test` pass locally
- [ ] If `ui/` changed: `npm run lint`, `npm run typecheck`, `npm run build`, `npm run test:e2e` pass in `ui/`
- [ ] Tests added or updated for the change
- [ ] Docs updated (`README.md`, `docs/`, or `CLAUDE.md`) if behavior or config changed
- [ ] The title reads as a CHANGELOG line for users (it becomes one: see `docs/releasing.md`)
