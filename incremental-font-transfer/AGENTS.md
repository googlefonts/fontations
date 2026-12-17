# incremental-font-transfer Agent Guidelines

## Commit / PR Descriptions

- Prefix commit and PR descriptions with `ift: `.
- If available, include benchmark results in the change description under a `# Benchmarks` section.

## Architecture

Client-side implementation of the [W3C Incremental Font Transfer (IFT)](https://w3c.github.io/IFT/Overview.html)

## Safety & Robustness

- `#![forbid(unsafe_code)]` is enforced at the crate root.
- **No panics**: Library code must not panic on API misuse or corrupted/malicious fonts or patches. Return `Err(...)` instead of unwrapping untrusted data.
- **Untrusted input bounds**: Guard against maliciously crafted fonts/patches causing excessive memory reservations or deep recursion (e.g. enforce `read_fonts::limits::MAX_RECURSION_DEPTH`).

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
