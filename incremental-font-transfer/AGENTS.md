# incremental-font-transfer Agent Guidelines

## Commit / PR Descriptions

- Prefix commit and PR descriptions with `ift: `.
- If available, include benchmark results in the change description under a `# Benchmarks` section.

## Architecture

Client-side implementation of the [W3C Incremental Font Transfer (IFT)](https://w3c.github.io/IFT/Overview.html) specification:

- `src/patchmap.rs`: Parses `IFT ` / `IFTX` patch maps and intersects them with `SubsetDefinition` (`DesignSpace`, `FeatureSet`, codepoints).
- `src/patch_group.rs`: Selects maximal compatible groups of patches and coordinates applying them.
- `src/font_patch.rs`: Dispatches patch application (`IncrementalFontPatchBase`, `PatchingError`).
- `src/glyph_keyed.rs`: Applies glyph-keyed patches (`glyf`/`loca`, `gvar`, `CFF `/`CFF2`).
- `src/table_keyed.rs`: Applies table-keyed shared-Brotli binary diff patches.
- `src/url_templates.rs`: Expands IFT binary URL template opcodes.
- `src/short_string.rs`: Small-string optimized UTF-8 buffer for URLs/templates.
- `src/bin/ift_extend.rs`, `src/bin/ift_graph.rs`: CLI utilities (gated behind the `cli` feature).

Low-level binary table definitions live in `read-fonts` (`tables::ift`, feature `ift`) and `write-fonts` (`tables::ift`, features `tables,ift`).

## Safety & Robustness

- `#![forbid(unsafe_code)]` is enforced at the crate root.
- **No panics**: Library code must not panic on API misuse or corrupted/malicious fonts or patches. Return `Err(...)` instead of unwrapping untrusted data.
- **Untrusted input bounds**: Guard against maliciously crafted fonts/patches causing excessive memory reservations or deep recursion (e.g. enforce `read_fonts::limits::MAX_RECURSION_DEPTH`).
- **No debug prints**: Do not leave `println!` or `eprintln!` in library code (checked in CI by `resources/scripts/check_no_println.sh`).

## Comments & Documentation

- **Docstrings (`///`) describe the contract**: Focus on *what* an item does, caller-facing invariants or preconditions, and brief performance/complexity notes when relevant to callers.
- **Inline comments (`//`) explain implementation details**: Keep *how* and *why* the internals work (e.g. iteration order, borrow-splitting tricks, internal invariants) as regular comments in the code rather than in docstrings.

## Verification

Run these checks for changes in this crate:

```bash
cargo test -p incremental-font-transfer --all-targets --all-features
cargo clippy -p incremental-font-transfer --all-features --all-targets -- -D warnings
cargo fmt --all -- --check
RUSTDOCFLAGS="-D warnings" cargo doc -p incremental-font-transfer --all-features --document-private-items --no-deps
```

- **Benchmarks**: `cargo bench -p incremental-font-transfer --bench ift-benchmarks`

## Performance

- **Target specific benchmarks**: The full benchmark suite is slow. When testing a performance hypothesis, filter to one or two relevant benchmarks (e.g. `cargo bench -p incremental-font-transfer --bench ift-benchmarks -- <filter>`).
- **Inspect assembly**: Examining the generated assembly for hot paths can be useful to verify optimizations and spot unexpected overhead.
