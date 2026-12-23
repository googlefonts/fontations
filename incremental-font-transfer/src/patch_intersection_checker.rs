//! Lightweight IFT patch intersection checking.

use read_fonts::{FontRef, ReadError};

use crate::patchmap::{entry_subset_intersects, ChildMatchMode, Entry, PatchMap, SubsetDefinition};

/// Checks whether an IFT-encoded font has any patches intersecting a [`SubsetDefinition`].
#[derive(Clone, Debug, Default)]
pub struct PatchIntersectionChecker {
    /// Union of checked, childless, single-axis entries across both tables.
    ///
    /// Unlike [`entry_subset_intersects`], each dimension is checked with OR and an empty
    /// dimension matches nothing (rather than AND with empty acting as a wildcard).
    unconditional: SubsetDefinition,
    entries: Vec<IntersectionEntry>,
}

impl PatchIntersectionChecker {
    /// Decodes the IFT and IFTX patch mappings found in `font`.
    pub fn new(font: &FontRef) -> Result<Self, ReadError> {
        Ok(PatchMap::new(font)?.into())
    }

    /// Returns `true` if [`PatchMap::intersecting_patches`] would return any patches for
    /// `subset_definition`.
    pub fn has_intersecting_patches(&self, subset_definition: &SubsetDefinition) -> bool {
        if self
            .unconditional
            .codepoints
            .intersects_set(&subset_definition.codepoints)
        {
            return true;
        }
        if self
            .unconditional
            .feature_tags
            .intersects(&subset_definition.feature_tags)
        {
            return true;
        }
        if self
            .unconditional
            .design_space
            .intersects(&subset_definition.design_space)
        {
            return true;
        }
        let mut cache = IntersectionCache::new(&self.entries, subset_definition);
        for (order, entry) in self.entries.iter().enumerate() {
            if entry.should_check && cache.intersects(order) {
                return true;
            }
        }
        false
    }
}

impl From<PatchMap> for PatchIntersectionChecker {
    fn from(patch_map: PatchMap) -> Self {
        let mut entries = Vec::new();
        let mut unconditional = SubsetDefinition::empty();
        for table in patch_map.tables.into_iter().flatten() {
            EntryOptimizer::optimize_into(table.entries, &mut entries, &mut unconditional);
        }
        Self {
            unconditional,
            entries,
        }
    }
}

// INVARIANT_REQUIRED: `child_index < entry_index` across all passes.
// Validated in `patchmap::EntryDecoder::decode_next` (VALIDATES_INVARIANT).
struct EntryOptimizer {
    entries: Vec<IntersectionEntry>,
}

impl EntryOptimizer {
    fn optimize_into(
        entries: Vec<Entry>,
        out: &mut Vec<IntersectionEntry>,
        unconditional: &mut SubsetDefinition,
    ) {
        let mut optimizer = Self::new(entries);
        optimizer.promote_disjunctive_children();
        optimizer.demote_covered_entries();
        optimizer.collect_unconditional_set(unconditional);
        optimizer.append_to(out);
    }

    fn new(entries: Vec<Entry>) -> Self {
        Self {
            entries: entries.into_iter().map(IntersectionEntry::from).collect(),
        }
    }

    /// Appends reachable entries from `self.entries` to `out`, omitting unreachable entries and
    /// remapping `child_indices` to their new positions in `out`.
    fn append_to(self, out: &mut Vec<IntersectionEntry>) {
        let (reachable_count, reachable) = self.compute_reachable();
        if reachable_count == 0 {
            return;
        }

        // Walk front to back: every reachable child is already mapped in `out`.
        out.reserve(reachable_count);
        let mut old_to_new_idx: Vec<usize> = Vec::with_capacity(self.entries.len());
        for (mut entry, is_reachable) in self.entries.into_iter().zip(reachable) {
            if !is_reachable {
                // Keep indices aligned; unreachable slots are never referenced by reachable entries.
                old_to_new_idx.push(usize::MAX);
                continue;
            }
            // Defensively fall back to `usize::MAX` if a forward index ever appears.
            for child_idx in &mut entry.child_indices {
                *child_idx = old_to_new_idx
                    .get(*child_idx)
                    .copied()
                    .unwrap_or(usize::MAX);
            }
            old_to_new_idx.push(out.len());
            out.push(entry);
        }
    }

    /// Returns the number of reachable entries along with a vector that maps `entry_index` to
    /// `is_reachable`.
    ///
    /// Computes reachability either directly because `should_check` is `true` or transitively via
    /// `child_indices`.
    fn compute_reachable(&self) -> (usize, Vec<bool>) {
        // Walk back to front: children are marked before they are visited.
        let mut reachable = vec![false; self.entries.len()];
        let mut reachable_count = 0;
        for (i, entry) in self.entries.iter().enumerate().rev() {
            if !entry.should_check && !reachable[i] {
                continue;
            }
            reachable[i] = true;
            reachable_count += 1;
            for child_index in &entry.child_indices {
                // Only check prior indices `..i` to defensively ignore forward/self refs.
                if let Some(slot) = reachable
                    .get_mut(..i)
                    .and_then(|prior| prior.get_mut(*child_index))
                {
                    *slot = true;
                }
            }
        }
        (reachable_count, reachable)
    }

    /// Optimizes top-level checks on accept-all entries that have disjunctive children. Does this by
    /// demoting the parent and promoting the children.
    fn promote_disjunctive_children(&mut self) {
        fn should_promote(entry: &IntersectionEntry) -> bool {
            entry.should_check
                && entry.accepts_all_subsets()
                && entry.child_match_mode == ChildMatchMode::Disjunctive
                && !entry.child_indices.is_empty()
        }

        // Walk back to front via `split_last_mut` to collapse chained entries in one pass.
        let mut entries = self.entries.as_mut_slice();
        while let Some((entry, prior)) = entries.split_last_mut() {
            entries = prior;
            if !should_promote(entry) {
                continue;
            }
            entry.should_check = false;
            for child_index in entry.child_indices.iter() {
                if let Some(child) = entries.get_mut(*child_index) {
                    child.should_check = true;
                }
            }
        }
    }

    /// Optimizes top-level checks on entries covered by their children.
    ///
    /// Does this by demoting entries from top-level checks when they can only match if an earlier
    /// checked entry also matches.
    fn demote_covered_entries(&mut self) {
        fn is_covered_by_children(entry: &IntersectionEntry, is_covered: &[bool]) -> bool {
            if entry.child_indices.is_empty() {
                return false;
            }
            let child_covered = |&i: &usize| is_covered.get(i).copied().unwrap_or(false);
            match entry.child_match_mode {
                // All children must match, so matching on any covered child suffices.
                ChildMatchMode::Conjunctive => entry.child_indices.iter().any(child_covered),
                // Only one child needs to match, so all children must be covered.
                ChildMatchMode::Disjunctive => entry.child_indices.iter().all(child_covered),
            }
        }
        // Walk front to back: every child's coverage is finalized before its parent.
        let mut is_covered = Vec::with_capacity(self.entries.len());
        for entry in self.entries.iter_mut() {
            let covered_by_children = is_covered_by_children(entry, &is_covered);
            if covered_by_children {
                entry.should_check = false;
            }
            is_covered.push(covered_by_children || entry.should_check);
        }
    }

    /// Folds checked, childless, single-axis entries into `unconditional` and disables their top-level
    /// checks.
    fn collect_unconditional_set(&mut self, unconditional: &mut SubsetDefinition) {
        for entry in self.entries.iter_mut() {
            if !entry.should_check {
                continue;
            }
            if !entry.child_indices.is_empty() {
                continue;
            }
            let has_codepoints = !entry.subset_definition.codepoints.is_empty();
            let has_feature_tags = !entry.subset_definition.feature_tags.is_empty();
            let has_design_space = !entry.subset_definition.design_space.is_empty();
            match (has_codepoints, has_feature_tags, has_design_space) {
                (true, false, false) => unconditional
                    .codepoints
                    .union(&entry.subset_definition.codepoints),
                (false, true, false) => unconditional
                    .feature_tags
                    .union(&entry.subset_definition.feature_tags),
                (false, false, true) => unconditional
                    .design_space
                    .union(&entry.subset_definition.design_space),
                _ => continue,
            }
            entry.should_check = false;
        }
    }
}

#[derive(Clone, Debug)]
struct IntersectionEntry {
    subset_definition: SubsetDefinition,
    child_indices: Vec<usize>,
    child_match_mode: ChildMatchMode,
    /// Whether to evaluate this entry directly during top-level intersection checks.
    ///
    /// Entries with `false` may still be evaluated when referenced via `child_indices`.
    should_check: bool,
}

struct IntersectionCache<'a> {
    target_subset_definition: &'a SubsetDefinition,
    entries: &'a [IntersectionEntry],
    intersects: Vec<Option<bool>>,
}

impl<'a> IntersectionCache<'a> {
    fn new(
        entries: &'a [IntersectionEntry],
        target_subset_definition: &'a SubsetDefinition,
    ) -> Self {
        Self {
            target_subset_definition,
            entries,
            intersects: vec![None; entries.len()],
        }
    }

    fn intersects(&mut self, index: usize) -> bool {
        if let Some(&Some(result)) = self.intersects.get(index) {
            return result;
        }

        let Some(entry) = self.entries.get(index) else {
            return false;
        };

        let result = self.compute_intersection(entry);
        if let Some(slot) = self.intersects.get_mut(index) {
            *slot = Some(result);
        }
        result
    }

    fn compute_intersection(&mut self, entry: &IntersectionEntry) -> bool {
        if !entry.intersects(self.target_subset_definition) {
            return false;
        }

        if entry.child_indices.is_empty() {
            return true;
        }

        match entry.child_match_mode {
            ChildMatchMode::Conjunctive => self.all_children_intersect(entry),
            ChildMatchMode::Disjunctive => self.some_children_intersect(entry),
        }
    }

    fn all_children_intersect(&mut self, entry: &IntersectionEntry) -> bool {
        for child_index in entry.child_indices.iter() {
            // RECURSION_BOUNDED: child_indices depth is bounded by MAX_RECURSION_DEPTH during PatchMap::new.
            if !self.intersects(*child_index) {
                return false;
            }
        }
        true
    }

    fn some_children_intersect(&mut self, entry: &IntersectionEntry) -> bool {
        for child_index in entry.child_indices.iter() {
            // RECURSION_BOUNDED: child_indices depth is bounded by MAX_RECURSION_DEPTH during PatchMap::new.
            if self.intersects(*child_index) {
                return true;
            }
        }
        false
    }
}

impl From<Entry> for IntersectionEntry {
    fn from(entry: Entry) -> Self {
        Self {
            subset_definition: entry.subset_definition,
            child_indices: entry.child_indices,
            child_match_mode: entry.child_match_mode,
            should_check: !entry.ignored,
        }
    }
}

impl IntersectionEntry {
    fn intersects(&self, subset_definition: &SubsetDefinition) -> bool {
        entry_subset_intersects(&self.subset_definition, subset_definition)
    }

    /// Returns `true` if `self.intersects(target)` is `true` for every possible `target`
    /// (including [`SubsetDefinition::empty`]).
    ///
    /// In IFT, an empty dimension in an entry acts as a wildcard matching all target subsets.
    fn accepts_all_subsets(&self) -> bool {
        self.subset_definition.codepoints.is_empty()
            && self.subset_definition.feature_tags.is_empty()
            && self.subset_definition.design_space.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use font_test_data as test_data;
    use font_test_data::ift::child_indices;
    use font_types::Uint24;
    use read_fonts::tables::ift::{IFTX_TAG, IFT_TAG};
    use read_fonts::FontRef;
    use write_fonts::FontBuilder;

    fn create_ift_font(font: FontRef, ift: Option<&[u8]>, iftx: Option<&[u8]>) -> Vec<u8> {
        let mut builder = FontBuilder::default();
        if let Some(bytes) = ift {
            builder.add_raw(IFT_TAG, bytes);
        }
        if let Some(bytes) = iftx {
            builder.add_raw(IFTX_TAG, bytes);
        }
        builder.copy_missing_tables(font);
        builder.build()
    }

    #[test]
    fn default_has_no_intersecting_patches() {
        assert!(
            !PatchIntersectionChecker::default().has_intersecting_patches(&SubsetDefinition::all())
        );
    }

    #[test]
    fn new_propagates_malformed_table_error() {
        let mut builder = child_indices();
        builder.write_at("entries[6]_child", Uint24::new(6));

        let font_bytes = create_ift_font(
            FontRef::new(test_data::ift::IFT_BASE).unwrap(),
            Some(&builder),
            None,
        );
        let font = FontRef::new(&font_bytes).unwrap();

        assert_eq!(
            PatchIntersectionChecker::new(&font).unwrap_err(),
            ReadError::MalformedData("Child index must refer to only prior entries.")
        );
    }
}
