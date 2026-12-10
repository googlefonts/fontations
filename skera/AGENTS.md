# skera Agent Guidelines

## Collections

Avoid `BTreeMap`, `BTreeSet`, and `std::collections::{HashMap, HashSet}` in subsetting code; prefer:

- **`read_fonts::collections::IntSet<T>`** for sets of `Domain` types (`u8`, `u16`, `u32`, `GlyphId`, `GlyphId16`, `Tag`, `NameId`): compact paged bitset with fast range/membership ops and inherently sorted iteration.
- **`crate::FastHashMap<K, V>` / `crate::FastHashSet<T>`** (`foldhash::fast::RandomState`) for maps and non-`Domain` sets: flat O(1) hashing avoids `BTree*` node allocations/pointer chasing and `std`'s slower randomized SipHash.
- **Sorted output / determinism**: Don't rely on hash iteration order when serializing font data—iterate keys via `IntSet` or collect into a `Vec` and sort once. Only use `BTreeMap`/`BTreeSet` when dynamically maintained sorted order or range queries are genuinely required.
