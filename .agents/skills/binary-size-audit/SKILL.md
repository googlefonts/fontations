---
name: binary-size-audit
description: >-
  Measure release binary and library size impact in fontations without conflating
  CLI/dev binary dependencies with external library users.
---

# Binary Size Audit

Use this workflow when investigating or reducing binary size in `fontations` (e.g., `incremental-font-transfer`, `skera`).

## 1. Scope Library vs. CLI Dependencies
- Distinguish **library users** of a crate from **CLI/dev binaries** (such as `ift_extend` and `ift_graph` in `incremental-font-transfer/src/bin/`).
- Dependencies only pulled in by `[[bin]]` targets or dev-dependencies (e.g., `regex` in CLI tools) do not affect external library consumers.

## 2. Measure Release Builds
- Build with release profile (`cargo build --release`, which enables `lto = "fat"` and `codegen-units = 1` in root `Cargo.toml`).
- Record exact binary sizes in **absolute bytes** before and after changes.

## 3. Report Results
- Summarize size changes in a markdown table with columns for the target binary, size before, size after, and absolute byte delta.
