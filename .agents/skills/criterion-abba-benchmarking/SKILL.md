---
name: criterion-abba-benchmarking
description: >-
  Run and analyze Criterion benchmarks in fontations with ABBA paired testing to
  reduce workstation noise, structure realistic IFT benchmarks, and format results
  as markdown tables for commit/PR descriptions.
---

# Criterion ABBA Benchmarking

Use this workflow when measuring performance changes in `fontations` (especially `incremental-font-transfer` and `read-fonts`).

## 1. Isolate Benchmarks from Optimizations
- Put benchmark additions or updates in a **base revision** and optimization changes in **downstream revisions** so baseline vs. candidate comparisons share identical benchmarks.
- Keep throwaway experimentation in a separate branch/revision from the clean production change.

## 2. Use ABBA Paired Testing
Workstations often have noisy background load:
1. Run the benchmark suite on **A (baseline)**, then **B (candidate)**, then **B (candidate)**, then **A (baseline)** (or interleave multiple rounds) using `cargo bench`.
2. Compare A vs. B across pairs to verify the direction and magnitude of the change exceed run-to-run variance before claiming a speedup.

## 3. IFT Benchmark Conventions (`incremental-font-transfer/benches/ift-benchmarks.rs`)
- **Realistic inputs**: When benchmarking shaping/intersection paths (e.g., `has_intersecting_patches`), populate realistic design-space coordinates (such as `wght=400`) and default layout features per W3C IFT §4.2, and cover both `true` and `false` return cases.
- **Clear naming**: Name Criterion groups descriptively (e.g., `shaper/has-intersecting/{text}/{font}`) rather than ambiguous verbs like `build`.

## 4. Reporting Results
- Include a markdown table in the commit/PR description with **Benchmark Name**, **Before**, **After**, and **Change** (with explicit units like `ns`/`µs`, not only percentages).
