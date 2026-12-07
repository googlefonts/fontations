---
name: crate-release-audit
description: >-
  Determine which fontations crates need a release, classify minor (breaking) vs.
  patch bumps, and apply cascading dependency rules per docs/RELEASE.md.
---

# Crate Release Audit

Use this workflow when preparing or checking a crate release in `fontations`.

## 1. Identify Modified Crates
- Run `cargo release changes` or inspect `git log <crate>-v<version>..HEAD -- <crate>/` to see what changed since each crate's last release tag.

## 2. Classify Version Bumps (`0.x.y`)
All workspace crates are currently pre-`1.0`:
- **Breaking changes** require a **minor** bump (`0.x.0`).
- **Non-breaking changes** (bug fixes, internal refactors, purely additive APIs) require a **patch** bump (`0.x.y`).
- Check **upstream API usage**: even for a `patch` bump, if a downstream crate being released depends on new APIs added to an upstream crate since its last release, the upstream crate must also be bumped and released so the root `Cargo.toml` workspace dependency requirement resolves to a published version.

## 3. Apply Cascading Release Rules
For breaking changes, follow the dependency cascade in [docs/RELEASE.md](../../../docs/RELEASE.md):
- `font-types` -> `read-fonts`, `write-fonts`, `skrifa`, `skera`, `incremental-font-transfer`
- `read-fonts` -> `write-fonts`, `skrifa`, `skera`, `incremental-font-transfer`
- `write-fonts` -> `skera`, `incremental-font-transfer` (internal)
- `skrifa` -> `skera`, `incremental-font-transfer`
- `skera` -> `incremental-font-transfer` (internal)

## 4. Execute Bump
- Use `./resources/scripts/bump-version.sh <crate...> <patch|minor>` and follow the remaining steps in [docs/RELEASE.md](../../../docs/RELEASE.md).
