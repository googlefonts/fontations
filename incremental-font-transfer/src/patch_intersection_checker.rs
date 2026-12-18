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
        let reachable = self.compute_reachable();
        let reachable_count = reachable.iter().filter(|&&r| r).count();
        if reachable_count == 0 {
            return;
        }

        // Walk front to back: children always have lower indices per `PatchMap::new`, so every
        // reachable child has already been assigned its new index in `out` before its parent is
        // visited.
        out.reserve(reachable_count);
        let mut new_indices: Vec<Option<usize>> = Vec::with_capacity(self.entries.len());
        for (mut entry, is_reachable) in self.entries.into_iter().zip(reachable) {
            if !is_reachable {
                new_indices.push(None);
                continue;
            }
            for child_idx in &mut entry.child_indices {
                if let Some(&Some(mapped)) = new_indices.get(*child_idx) {
                    *child_idx = mapped;
                }
            }
            new_indices.push(Some(out.len()));
            out.push(entry);
        }
    }

    /// Computes which entries are reachable during intersection checks, either directly because
    /// `should_check` is `true` or transitively via `child_indices`.
    fn compute_reachable(&self) -> Vec<bool> {
        // Walk back to front: children always have lower indices per `PatchMap::new`, so marking a
        // parent's children ensures they are already marked reachable when visited.
        let mut reachable = vec![false; self.entries.len()];
        for (i, entry) in self.entries.iter().enumerate().rev() {
            if !entry.should_check && !reachable[i] {
                continue;
            }
            reachable[i] = true;
            for &child_index in &entry.child_indices {
                if let Some(slot) = reachable.get_mut(child_index) {
                    *slot = true;
                }
            }
        }
        reachable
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

        // Walk back to front via `split_last_mut`: children always have lower indices per
        // `PatchMap::new`, so this gives disjoint mutable access to `prior` while collapsing chained
        // disjunctive entries in a single pass.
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
        // Walk front to back since children always have lower indices per `PatchMap::new`, so every
        // child's coverage is finalized before its parent is visited (including disjunctive entries
        // whose children were promoted).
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
    use crate::patchmap::{DesignSpace, FeatureSet};
    use font_test_data as test_data;
    use font_test_data::bebuffer::BeBuffer;
    use font_test_data::ift::child_indices;
    use font_types::{Tag, Uint24};
    use read_fonts::collections::IntSet;
    use read_fonts::tables::ift::{EntryFormatFlags, IFTX_TAG, IFT_TAG};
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

    fn format2_table_header(entry_count: u32) -> BeBuffer {
        let mut buffer = BeBuffer::new()
            .push(2u8) // format
            .push(0u32) // reserved
            .extend([1u32, 2, 3, 4]) // compat_id
            .push(3u8) // default patch encoding = glyph keyed
            .push(Uint24::new(entry_count))
            .push_with_tag(0u32, "entries_offset")
            .push(0u32) // entry id string data offset
            .push(6u16) // urlTemplateLength
            .extend([4u8, b'f', b'o', b'o', b'/', 128]); // urlTemplate
        let entries_offset = buffer.len() as u32;
        buffer.write_at("entries_offset", entries_offset);
        buffer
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

    #[test]
    fn omits_all_entries_when_only_unconditional_or_ignored() {
        let base = FontRef::new(test_data::ift::IFT_BASE).unwrap();

        // entries[0]: ignored, codepoints [0..17] (unreachable)
        // entries[1]: non-ignored, codepoints [50..67] (folded into unconditional, then unreachable)
        let table = format2_table_header(2)
            .push((EntryFormatFlags::IGNORED | EntryFormatFlags::CODEPOINTS_BIT_1).bits())
            .extend([0b00001101u8, 0b00000011, 0b00110001])
            .push(EntryFormatFlags::CODEPOINTS_BIT_2.bits())
            .push(50u16)
            .extend([0b00001101u8, 0b00000011, 0b00110001]);

        let font_bytes = create_ift_font(base, Some(&table), None);
        let font = FontRef::new(&font_bytes).unwrap();
        let checker = PatchIntersectionChecker::new(&font).unwrap();

        assert!(checker.entries.is_empty());
        assert!(checker.has_intersecting_patches(&SubsetDefinition::codepoints(IntSet::from([52]))));
        assert!(
            !checker.has_intersecting_patches(&SubsetDefinition::codepoints(IntSet::from([0x02])))
        );
    }

    #[test]
    fn omits_unreachable_entries_and_reindexes_children() {
        let base = FontRef::new(test_data::ift::IFT_BASE).unwrap();

        // entries[0]: ignored, unused codepoints [0..17] (unreachable -> omitted)
        // entries[1]: ignored, codepoints [0..17] (reachable -> reindexed to 0)
        // entries[2]: non-ignored, codepoints [50..67] (folded into unconditional -> omitted)
        // entries[3]: ignored, feature `liga` (reachable -> reindexed to 1)
        // entries[4]: non-ignored, conjunctive children [1, 3] (reachable -> reindexed to 2)
        // entries[5]: ignored, conjunctive children [0, 1] (unreachable -> omitted; does not mark 0)
        let table = format2_table_header(6)
            .push((EntryFormatFlags::IGNORED | EntryFormatFlags::CODEPOINTS_BIT_1).bits())
            .extend([0b00001101u8, 0b00000011, 0b00110001])
            .push((EntryFormatFlags::IGNORED | EntryFormatFlags::CODEPOINTS_BIT_1).bits())
            .extend([0b00001101u8, 0b00000011, 0b00110001])
            .push(EntryFormatFlags::CODEPOINTS_BIT_2.bits())
            .push(50u16)
            .extend([0b00001101u8, 0b00000011, 0b00110001])
            .push((EntryFormatFlags::IGNORED | EntryFormatFlags::FEATURES_AND_DESIGN_SPACE).bits())
            .push(1u8)
            .push(Tag::new(b"liga"))
            .push(0u16)
            .push(EntryFormatFlags::CHILD_INDICES.bits())
            .push(0b10000000u8 | 2u8)
            .push(Uint24::new(1))
            .push(Uint24::new(3))
            .push((EntryFormatFlags::IGNORED | EntryFormatFlags::CHILD_INDICES).bits())
            .push(0b10000000u8 | 2u8)
            .push(Uint24::new(0))
            .push(Uint24::new(1));

        let font_bytes = create_ift_font(base, Some(&table), None);
        let font = FontRef::new(&font_bytes).unwrap();
        let checker = PatchIntersectionChecker::new(&font).unwrap();

        assert_eq!(checker.entries.len(), 3);
        assert_eq!(checker.entries[2].child_indices, vec![0, 1]);

        assert!(checker.has_intersecting_patches(&SubsetDefinition::codepoints(IntSet::from([52]))));
        assert!(
            !checker.has_intersecting_patches(&SubsetDefinition::codepoints(IntSet::from([0x02])))
        );
        assert!(!checker.has_intersecting_patches(&SubsetDefinition::new(
            IntSet::empty(),
            FeatureSet::from([Tag::new(b"liga")]),
            DesignSpace::empty(),
        )));
        assert!(checker.has_intersecting_patches(&SubsetDefinition::new(
            IntSet::from([0x02]),
            FeatureSet::from([Tag::new(b"liga")]),
            DesignSpace::empty(),
        )));
    }

    #[test]
    fn reindexes_children_across_ift_and_iftx_with_omitted_entries() {
        let base = FontRef::new(test_data::ift::IFT_BASE).unwrap();

        // IFT (4 raw entries, 3 reachable -> out indices 0..3):
        // entries[0]: ignored, unused (omitted)
        // entries[1]: ignored, codepoints [0..17] (out[0])
        // entries[2]: ignored, feature `liga` (out[1])
        // entries[3]: non-ignored, feature `dlig`, conjunctive [1, 2] (out[2], children [0, 1])
        let ift = format2_table_header(4)
            .push((EntryFormatFlags::IGNORED | EntryFormatFlags::CODEPOINTS_BIT_1).bits())
            .extend([0b00001101u8, 0b00000011, 0b00110001])
            .push((EntryFormatFlags::IGNORED | EntryFormatFlags::CODEPOINTS_BIT_1).bits())
            .extend([0b00001101u8, 0b00000011, 0b00110001])
            .push((EntryFormatFlags::IGNORED | EntryFormatFlags::FEATURES_AND_DESIGN_SPACE).bits())
            .push(1u8)
            .push(Tag::new(b"liga"))
            .push(0u16)
            .push(
                (EntryFormatFlags::FEATURES_AND_DESIGN_SPACE | EntryFormatFlags::CHILD_INDICES)
                    .bits(),
            )
            .push(1u8)
            .push(Tag::new(b"dlig"))
            .push(0u16)
            .push(0b10000000u8 | 2u8)
            .push(Uint24::new(1))
            .push(Uint24::new(2));

        // IFTX (4 raw entries, 3 reachable -> out indices 3..6):
        // entries[0]: ignored, unused (omitted)
        // entries[1]: ignored, codepoints [50..67] (out[3])
        // entries[2]: ignored, feature `smcp` (out[4])
        // entries[3]: non-ignored, conjunctive [1, 2] (out[5], children [3, 4])
        let iftx = format2_table_header(4)
            .push((EntryFormatFlags::IGNORED | EntryFormatFlags::CODEPOINTS_BIT_2).bits())
            .push(50u16)
            .extend([0b00001101u8, 0b00000011, 0b00110001])
            .push((EntryFormatFlags::IGNORED | EntryFormatFlags::CODEPOINTS_BIT_2).bits())
            .push(50u16)
            .extend([0b00001101u8, 0b00000011, 0b00110001])
            .push((EntryFormatFlags::IGNORED | EntryFormatFlags::FEATURES_AND_DESIGN_SPACE).bits())
            .push(1u8)
            .push(Tag::new(b"smcp"))
            .push(0u16)
            .push(EntryFormatFlags::CHILD_INDICES.bits())
            .push(0b10000000u8 | 2u8)
            .push(Uint24::new(1))
            .push(Uint24::new(2));

        let font_bytes = create_ift_font(base, Some(&ift), Some(&iftx));
        let font = FontRef::new(&font_bytes).unwrap();
        let checker = PatchIntersectionChecker::new(&font).unwrap();

        assert_eq!(checker.entries.len(), 6);
        assert_eq!(checker.entries[2].child_indices, vec![0, 1]);
        assert_eq!(checker.entries[5].child_indices, vec![3, 4]);

        assert!(checker.has_intersecting_patches(&SubsetDefinition::new(
            IntSet::from([52]),
            FeatureSet::from([Tag::new(b"smcp")]),
            DesignSpace::empty(),
        )));
        assert!(!checker.has_intersecting_patches(&SubsetDefinition::new(
            IntSet::from([0x02]),
            FeatureSet::from([Tag::new(b"liga")]),
            DesignSpace::empty(),
        )));
        assert!(checker.has_intersecting_patches(&SubsetDefinition::new(
            IntSet::from([0x02]),
            FeatureSet::from([Tag::new(b"liga"), Tag::new(b"dlig")]),
            DesignSpace::empty(),
        )));
    }

    #[test]
    fn preserves_multilevel_transitively_reachable_entries() {
        let base = FontRef::new(test_data::ift::IFT_BASE).unwrap();

        // Depth-2 chain with omitted entries interspersed between levels:
        // entries[0]: ignored, unused feature `kern` (unreachable -> omitted)
        // entries[1]: ignored, codepoints [0..17] (reachable via 6 -> 4 -> 1 -> out[0])
        // entries[2]: ignored, feature `liga` (reachable via 6 -> 4 -> 2 -> out[1])
        // entries[3]: non-ignored, codepoints [50..67] (folded into unconditional -> omitted)
        // entries[4]: ignored, conjunctive [1, 2] (reachable via 6 -> 4 -> out[2], children [0, 1])
        // entries[5]: ignored, feature `smcp` (reachable via 6 -> 5 -> out[3])
        // entries[6]: non-ignored, conjunctive [4, 5] (root -> out[4], children [2, 3])
        let table = format2_table_header(7)
            .push((EntryFormatFlags::IGNORED | EntryFormatFlags::FEATURES_AND_DESIGN_SPACE).bits())
            .push(1u8)
            .push(Tag::new(b"kern"))
            .push(0u16)
            .push((EntryFormatFlags::IGNORED | EntryFormatFlags::CODEPOINTS_BIT_1).bits())
            .extend([0b00001101u8, 0b00000011, 0b00110001])
            .push((EntryFormatFlags::IGNORED | EntryFormatFlags::FEATURES_AND_DESIGN_SPACE).bits())
            .push(1u8)
            .push(Tag::new(b"liga"))
            .push(0u16)
            .push(EntryFormatFlags::CODEPOINTS_BIT_2.bits())
            .push(50u16)
            .extend([0b00001101u8, 0b00000011, 0b00110001])
            .push((EntryFormatFlags::IGNORED | EntryFormatFlags::CHILD_INDICES).bits())
            .push(0b10000000u8 | 2u8)
            .push(Uint24::new(1))
            .push(Uint24::new(2))
            .push((EntryFormatFlags::IGNORED | EntryFormatFlags::FEATURES_AND_DESIGN_SPACE).bits())
            .push(1u8)
            .push(Tag::new(b"smcp"))
            .push(0u16)
            .push(EntryFormatFlags::CHILD_INDICES.bits())
            .push(0b10000000u8 | 2u8)
            .push(Uint24::new(4))
            .push(Uint24::new(5));

        let font_bytes = create_ift_font(base, Some(&table), None);
        let font = FontRef::new(&font_bytes).unwrap();
        let checker = PatchIntersectionChecker::new(&font).unwrap();

        assert_eq!(checker.entries.len(), 5);
        assert_eq!(checker.entries[2].child_indices, vec![0, 1]);
        assert_eq!(checker.entries[4].child_indices, vec![2, 3]);

        assert!(checker.has_intersecting_patches(&SubsetDefinition::codepoints(IntSet::from([52]))));
        assert!(!checker.has_intersecting_patches(&SubsetDefinition::new(
            IntSet::empty(),
            FeatureSet::from([Tag::new(b"kern")]),
            DesignSpace::empty(),
        )));
        assert!(!checker.has_intersecting_patches(&SubsetDefinition::new(
            IntSet::from([0x02]),
            FeatureSet::from([Tag::new(b"liga")]),
            DesignSpace::empty(),
        )));
        assert!(!checker.has_intersecting_patches(&SubsetDefinition::new(
            IntSet::from([0x02]),
            FeatureSet::from([Tag::new(b"smcp")]),
            DesignSpace::empty(),
        )));
        assert!(!checker.has_intersecting_patches(&SubsetDefinition::new(
            IntSet::empty(),
            FeatureSet::from([Tag::new(b"liga"), Tag::new(b"smcp")]),
            DesignSpace::empty(),
        )));
        assert!(checker.has_intersecting_patches(&SubsetDefinition::new(
            IntSet::from([0x02]),
            FeatureSet::from([Tag::new(b"liga"), Tag::new(b"smcp")]),
            DesignSpace::empty(),
        )));
    }
}
