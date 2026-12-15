//! support closure for GPOS
mod extended;

use super::{
    CursivePosFormat1, ExtensionPosFormat1, ExtensionSubtable, Gpos, MarkBasePosFormat1,
    MarkLigPosFormat1, MarkMarkPosFormat1, PairPos, PairPosFormat1, PairPosFormat2, PairSet,
    PositionLookup, PositionLookupList, PositionSubtables, SinglePos, SinglePosFormat1,
    SinglePosFormat2,
};
use crate::{
    collections::IntSet, tables::layout::CoverageTable, ArrayOfOffsets, FontRead, GlyphId, Offset,
    ReadError, Tag,
};
use font_types::Scalar;

#[cfg(feature = "std")]
use crate::tables::layout::{
    charge_records, coverage_intersects, Intersect, LayoutLookupList, LookupClosure,
    LookupClosureCtx,
};

impl Gpos<'_> {
    /// Return a set of all feature indices underneath the specified scripts, languages and features
    pub fn collect_features(
        &self,
        scripts: &IntSet<Tag>,
        languages: &IntSet<Tag>,
        features: &IntSet<Tag>,
    ) -> Result<IntSet<u16>, ReadError> {
        if self.selected_script_list_offset()?.is_null()
            || self.selected_feature_list_offset()?.is_null()
        {
            return Ok(IntSet::empty());
        }
        let feature_list = self.feature_list()?;
        let script_list = self.script_list()?;
        let head_ptr = self.offset_data().as_bytes().as_ptr() as usize;
        script_list.collect_features(head_ptr, &feature_list, scripts, languages, features)
    }

    /// Return a set of lookups referenced by the specified features
    pub fn collect_lookups(&self, feature_indices: &IntSet<u16>) -> Result<IntSet<u16>, ReadError> {
        if self.selected_feature_list_offset()?.is_null() {
            return Ok(IntSet::empty());
        }
        // One budget for the whole table, as when HarfBuzz sanitizes it.
        let mut ops_left = crate::limits::max_ops(self.offset_data().len());
        let feature_list = self.feature_list()?;
        let mut lookup_indices = feature_list.collect_lookups(feature_indices, &mut ops_left)?;

        if let Some(feature_variations) = self.feature_variations().transpose()? {
            let subs_lookup_indices =
                feature_variations.collect_lookups(feature_indices, &mut ops_left)?;
            lookup_indices.union(&subs_lookup_indices);
        }
        Ok(lookup_indices)
    }

    /// Update the set of lookup indices with all lookups reachable from specified glyph set and lookup_indices.
    pub fn closure_lookups(
        &self,
        glyphs: &IntSet<GlyphId>,
        lookup_indices: &mut IntSet<u16>,
    ) -> Result<(), ReadError> {
        if self.selected_lookup_list_offset()?.is_null() {
            return Ok(());
        }
        let lookup_list = self.lookup_list()?;
        // One budget for the whole table, as when HarfBuzz sanitizes it.
        let max_ops = crate::limits::max_ops(self.offset_data().len());
        lookup_list.closure_lookups(glyphs, lookup_indices, max_ops)
    }
}

impl PositionLookupList<'_> {
    /// Update the set of lookup indices with all lookups reachable from the
    /// specified glyph set and lookup indices.
    ///
    /// The closure may read `max_ops` records of the lookups, which should be
    /// [`max_ops`](crate::limits::max_ops) of the table the lookups are in.
    /// Beyond that it returns
    /// [`MAX_OPS_EXCEEDED`](crate::limits::MAX_OPS_EXCEEDED).
    pub fn closure_lookups(
        &self,
        glyph_set: &IntSet<GlyphId>,
        lookup_indices: &mut IntSet<u16>,
        max_ops: usize,
    ) -> Result<(), ReadError> {
        lookup_indices.remove_range(self.lookup_count()..=u16::MAX);
        if lookup_indices.is_empty() {
            return Ok(());
        }
        let lookup_list = LayoutLookupList::Gpos(self);
        let mut c = LookupClosureCtx::new(glyph_set, &lookup_list, max_ops);

        let lookups = self.lookups();
        for idx in lookup_indices.iter() {
            let lookup = match lookups.get(idx as usize) {
                Err(ReadError::NullOffset) => {
                    c.set_lookup_inactive(idx);
                    continue;
                }
                other => other,
            }?;
            lookup.closure_lookups(&mut c, idx)?;
        }

        lookup_indices.union(c.visited_lookups());
        lookup_indices.subtract(c.inactive_lookups());
        Ok(())
    }
}

impl LookupClosure for PositionLookup<'_> {
    fn closure_lookups(
        &self,
        c: &mut LookupClosureCtx,
        lookup_index: u16,
    ) -> Result<(), ReadError> {
        if !c.should_visit_lookup(lookup_index) {
            return Ok(());
        }
        c.visit_subtables(usize::from(self.of_unit_type().sub_table_count()))?;

        let subtables = self.subtables()?;
        // Contextual subtables are checked for intersection as they are
        // visited, and mark the lookup inactive if none of them intersect.
        if matches!(
            subtables,
            PositionSubtables::Contextual(_) | PositionSubtables::ChainContextual(_)
        ) {
            return subtables.closure_lookups(c, lookup_index);
        }

        if !c.intersects(self)? {
            c.set_lookup_inactive(lookup_index);
        }
        Ok(())
    }
}

impl LookupClosure for PositionSubtables<'_> {
    fn closure_lookups(&self, c: &mut LookupClosureCtx, arg: u16) -> Result<(), ReadError> {
        match self {
            PositionSubtables::Contextual(subtables) => subtables.closure_lookups(c, arg),
            PositionSubtables::ChainContextual(subtables) => subtables.closure_lookups(c, arg),
            _ => Ok(()),
        }
    }
}

impl Intersect for PositionLookup<'_> {
    fn intersects(
        &self,
        glyph_set: &IntSet<GlyphId>,
        ops_left: &mut usize,
    ) -> Result<bool, ReadError> {
        match self {
            PositionLookup::Single(inner) => inner.subtables().intersects(glyph_set, ops_left),
            PositionLookup::Pair(inner) => inner.subtables().intersects(glyph_set, ops_left),
            PositionLookup::Cursive(inner) => inner.subtables().intersects(glyph_set, ops_left),
            PositionLookup::MarkToBase(inner) => inner.subtables().intersects(glyph_set, ops_left),
            PositionLookup::MarkToLig(inner) => inner.subtables().intersects(glyph_set, ops_left),
            PositionLookup::MarkToMark(inner) => inner.subtables().intersects(glyph_set, ops_left),
            PositionLookup::Contextual(inner) => inner.subtables().intersects(glyph_set, ops_left),
            PositionLookup::ChainContextual(inner) => {
                inner.subtables().intersects(glyph_set, ops_left)
            }
            PositionLookup::Extension(inner) => inner.subtables().intersects(glyph_set, ops_left),
        }
    }
}

impl Intersect for ExtensionSubtable<'_> {
    fn intersects(
        &self,
        glyph_set: &IntSet<GlyphId>,
        ops_left: &mut usize,
    ) -> Result<bool, ReadError> {
        match self {
            ExtensionSubtable::Single(inner) => inner.intersects(glyph_set, ops_left),
            ExtensionSubtable::Pair(inner) => inner.intersects(glyph_set, ops_left),
            ExtensionSubtable::Cursive(inner) => inner.intersects(glyph_set, ops_left),
            ExtensionSubtable::MarkToBase(inner) => inner.intersects(glyph_set, ops_left),
            ExtensionSubtable::MarkToLig(inner) => inner.intersects(glyph_set, ops_left),
            ExtensionSubtable::MarkToMark(inner) => inner.intersects(glyph_set, ops_left),
            ExtensionSubtable::Contextual(inner) => inner.intersects(glyph_set, ops_left),
            ExtensionSubtable::ChainContextual(inner) => inner.intersects(glyph_set, ops_left),
        }
    }
}

impl<'a, T> Intersect for ExtensionPosFormat1<'a, T>
where
    T: Intersect + FontRead<'a, Args = ()>,
{
    fn intersects(
        &self,
        glyph_set: &IntSet<GlyphId>,
        ops_left: &mut usize,
    ) -> Result<bool, ReadError> {
        if self.extension_offset().is_null() {
            return Ok(false);
        }
        self.extension()?.intersects(glyph_set, ops_left)
    }
}

impl Intersect for SinglePos<'_> {
    fn intersects(
        &self,
        glyph_set: &IntSet<GlyphId>,
        ops_left: &mut usize,
    ) -> Result<bool, ReadError> {
        match self {
            Self::Format1(item) => item.intersects(glyph_set, ops_left),
            Self::Format2(item) => item.intersects(glyph_set, ops_left),
            Self::Format3(item) => item.intersects(glyph_set, ops_left),
            Self::Format4(item) => item.intersects(glyph_set, ops_left),
        }
    }
}

impl Intersect for SinglePosFormat1<'_> {
    fn intersects(
        &self,
        glyph_set: &IntSet<GlyphId>,
        ops_left: &mut usize,
    ) -> Result<bool, ReadError> {
        if self.coverage_offset().is_null() {
            return Ok(false);
        }
        coverage_intersects(&self.coverage()?, glyph_set, ops_left)
    }
}

impl Intersect for SinglePosFormat2<'_> {
    fn intersects(
        &self,
        glyph_set: &IntSet<GlyphId>,
        ops_left: &mut usize,
    ) -> Result<bool, ReadError> {
        if self.coverage_offset().is_null() {
            return Ok(false);
        }
        coverage_intersects(&self.coverage()?, glyph_set, ops_left)
    }
}

impl Intersect for PairPos<'_> {
    fn intersects(
        &self,
        glyph_set: &IntSet<GlyphId>,
        ops_left: &mut usize,
    ) -> Result<bool, ReadError> {
        match self {
            Self::Format1(item) => item.intersects(glyph_set, ops_left),
            Self::Format2(item) => item.intersects(glyph_set, ops_left),
            Self::Format3(item) => item.intersects(glyph_set, ops_left),
            Self::Format4(item) => item.intersects(glyph_set, ops_left),
        }
    }
}

/// Returns whether a pair set of a covered glyph in `glyphs` intersects them,
/// for either pair set width.
fn pair_pos_intersects<'a, T, O>(
    coverage: &CoverageTable,
    pair_sets: ArrayOfOffsets<'a, T, O>,
    count: u32,
    glyphs: &IntSet<GlyphId>,
    ops_left: &mut usize,
) -> Result<bool, ReadError>
where
    T: FontRead<'a> + Intersect,
    T::Args: Copy + 'static,
    O: Scalar + Offset,
{
    let num_bits = 32 - count.leading_zeros();
    if count as u64 > glyphs.len() * num_bits as u64 {
        charge_records(
            ops_left,
            usize::try_from(glyphs.len()).unwrap_or(usize::MAX),
        )?;
        let set_count = pair_sets.len();
        let mut next = 0u32;
        for gid in glyphs.iter() {
            let Some(index) = coverage.get(gid) else {
                continue;
            };
            // Coverage indices must increase with glyph id, as the coverage
            // iterator enforces; otherwise a malformed coverage could scan the
            // same PairSet once per glyph.
            // ref: <https://github.com/harfbuzz/harfbuzz/blob/4c4ae97002cc46fff10ff40d6b7e0d1d967200dd/src/OT/Layout/GPOS/PairPosFormat1.hh#L64-L69>
            if index < next || index as usize >= set_count {
                continue;
            }
            next = index + 1;
            let set = match pair_sets.get(index as usize) {
                Err(ReadError::NullOffset) => continue,
                other => other,
            }?;
            if set.intersects(glyphs, ops_left)? {
                return Ok(true);
            }
        }
    } else {
        charge_records(
            ops_left,
            coverage.record_count().saturating_add(count as usize),
        )?;
        for (gid, set) in coverage.iter().zip(pair_sets.iter_as_nullable()) {
            if !glyphs.contains(gid) {
                continue;
            }
            let Some(set) = set.transpose()? else {
                continue;
            };
            if set.intersects(glyphs, ops_left)? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

impl Intersect for PairPosFormat1<'_> {
    fn intersects(
        &self,
        glyph_set: &IntSet<GlyphId>,
        ops_left: &mut usize,
    ) -> Result<bool, ReadError> {
        if self.coverage_offset().is_null() {
            return Ok(false);
        }
        pair_pos_intersects(
            &self.coverage()?,
            self.pair_sets(),
            u32::from(self.pair_set_count()),
            glyph_set,
            ops_left,
        )
    }
}

impl Intersect for PairSet<'_> {
    fn intersects(
        &self,
        glyph_set: &IntSet<GlyphId>,
        ops_left: &mut usize,
    ) -> Result<bool, ReadError> {
        charge_records(ops_left, 1 + usize::from(self.pair_value_count()))?;
        for record in self.pair_value_records().iter() {
            let second_glyph = record?.second_glyph();
            if glyph_set.contains(GlyphId::from(second_glyph)) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

impl Intersect for PairPosFormat2<'_> {
    fn intersects(
        &self,
        glyph_set: &IntSet<GlyphId>,
        ops_left: &mut usize,
    ) -> Result<bool, ReadError> {
        if self.coverage_offset().is_null()
            || self.class_def1_offset().is_null()
            || self.class_def2_offset().is_null()
        {
            return Ok(false);
        }
        Ok(coverage_intersects(&self.coverage()?, glyph_set, ops_left)?
            && self.class_def2()?.intersects(glyph_set, ops_left)?)
    }
}

impl Intersect for CursivePosFormat1<'_> {
    fn intersects(
        &self,
        glyph_set: &IntSet<GlyphId>,
        ops_left: &mut usize,
    ) -> Result<bool, ReadError> {
        if self.coverage_offset().is_null() {
            return Ok(false);
        }
        coverage_intersects(&self.coverage()?, glyph_set, ops_left)
    }
}

impl Intersect for MarkBasePosFormat1<'_> {
    fn intersects(
        &self,
        glyph_set: &IntSet<GlyphId>,
        ops_left: &mut usize,
    ) -> Result<bool, ReadError> {
        if self.mark_coverage_offset().is_null() || self.base_coverage_offset().is_null() {
            return Ok(false);
        }
        Ok(
            coverage_intersects(&self.mark_coverage()?, glyph_set, ops_left)?
                && coverage_intersects(&self.base_coverage()?, glyph_set, ops_left)?,
        )
    }
}

impl Intersect for MarkLigPosFormat1<'_> {
    fn intersects(
        &self,
        glyph_set: &IntSet<GlyphId>,
        ops_left: &mut usize,
    ) -> Result<bool, ReadError> {
        if self.mark_coverage_offset().is_null() || self.ligature_coverage_offset().is_null() {
            return Ok(false);
        }
        Ok(
            coverage_intersects(&self.mark_coverage()?, glyph_set, ops_left)?
                && coverage_intersects(&self.ligature_coverage()?, glyph_set, ops_left)?,
        )
    }
}

impl Intersect for MarkMarkPosFormat1<'_> {
    fn intersects(
        &self,
        glyph_set: &IntSet<GlyphId>,
        ops_left: &mut usize,
    ) -> Result<bool, ReadError> {
        if self.mark1_coverage_offset().is_null() || self.mark2_coverage_offset().is_null() {
            return Ok(false);
        }
        Ok(
            coverage_intersects(&self.mark1_coverage()?, glyph_set, ops_left)?
                && coverage_intersects(&self.mark2_coverage()?, glyph_set, ops_left)?,
        )
    }
}

impl Intersect for super::CursivePos<'_> {
    fn intersects(
        &self,
        glyphs: &IntSet<GlyphId>,
        ops_left: &mut usize,
    ) -> Result<bool, ReadError> {
        match self {
            Self::Format1(table) => table.intersects(glyphs, ops_left),
            Self::Format2(table) => table.intersects(glyphs, ops_left),
        }
    }
}

impl Intersect for super::MarkBasePos<'_> {
    fn intersects(
        &self,
        glyphs: &IntSet<GlyphId>,
        ops_left: &mut usize,
    ) -> Result<bool, ReadError> {
        match self {
            Self::Format1(table) => table.intersects(glyphs, ops_left),
            Self::Format2(table) => table.intersects(glyphs, ops_left),
        }
    }
}

impl Intersect for super::MarkLigPos<'_> {
    fn intersects(
        &self,
        glyphs: &IntSet<GlyphId>,
        ops_left: &mut usize,
    ) -> Result<bool, ReadError> {
        match self {
            Self::Format1(table) => table.intersects(glyphs, ops_left),
            Self::Format2(table) => table.intersects(glyphs, ops_left),
        }
    }
}

impl Intersect for super::MarkMarkPos<'_> {
    fn intersects(
        &self,
        glyphs: &IntSet<GlyphId>,
        ops_left: &mut usize,
    ) -> Result<bool, ReadError> {
        match self {
            Self::Format1(table) => table.intersects(glyphs, ops_left),
            Self::Format2(table) => table.intersects(glyphs, ops_left),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        limits::{max_ops, MAX_OPS_EXCEEDED},
        FontData,
    };
    use font_test_data::bebuffer::BeBuffer;

    /// A lookup list whose `n` entries name one PairPos lookup, whose `n`
    /// subtable offsets name one PairPosFormat1 covering glyphs `0..n`, whose
    /// `n` PairSet offsets name one PairSet of `n` records, none for a glyph
    /// in `0..n`.
    fn shared_offsets_pair_pos1(n: u16) -> Vec<u8> {
        let coverage_offset = 10 + 2 * n;
        let subtable = BeBuffer::new()
            .extend([1u16, coverage_offset, 4, 0, n])
            .extend((0..n).map(|_| coverage_offset + 10))
            .extend([2u16, 1, 0, n - 1, 0])
            .push(n)
            .extend((0..n).flat_map(|_| [60000u16, 0]));
        BeBuffer::new()
            .push(n)
            .extend((0..n).map(|_| 2 + 2 * n))
            .extend([2u16, 0, n])
            .extend((0..n).map(|_| 6 + 2 * n))
            .extend(subtable.iter().copied())
            .to_vec()
    }

    /// A lookup list with one PairPos lookup whose `subtables` offsets all
    /// name one PairPosFormat2 referencing a ClassDefFormat2 of `ranges`
    /// class-0 ranges (so it never intersects).
    fn shared_offsets_pair_pos2(subtables: u16, ranges: u16) -> Vec<u8> {
        let subtable = BeBuffer::new()
            // format 2, coverage at 18, vf1 = 4, vf2 = 0, cd1 at 24, cd2 at 28,
            // class1Count = 1, class2Count = 1, class1Record = 0
            .extend([2u16, 18, 4, 0, 24, 28, 1, 1, 0])
            // CoverageFormat1: glyph 0
            .extend([1u16, 1, 0])
            // ClassDef1: empty Format2
            .extend([2u16, 0])
            // ClassDef2: `ranges` class-0 ranges
            .extend([2u16, ranges])
            .extend((0..ranges).flat_map(|_| [100u16, 100, 0]));
        BeBuffer::new()
            .extend([1u16, 4])
            .extend([2u16, 0, subtables])
            .extend((0..subtables).map(|_| 6 + 2 * subtables))
            .extend(subtable.iter().copied())
            .to_vec()
    }

    /// Repeated offsets make checking PairPosFormat1 lookups cost n^4 record
    /// reads in n * 10 bytes, and PairPosFormat2 lookups walk ClassDef2 once
    /// per shared subtable; both stop once `max_ops` is spent.
    #[test]
    fn closure_lookups_charges_shared_pair_sets() {
        let closure1 = |n: u16| {
            let bytes = shared_offsets_pair_pos1(n);
            let list = crate::tables::layout::LookupList::read(FontData::new(&bytes));
            let list = PositionLookupList::from(list.unwrap());
            let glyphs: IntSet<GlyphId> = (0..n as u32).map(GlyphId::new).collect();
            let mut lookups: IntSet<u16> = (0..n).collect();
            list.closure_lookups(&glyphs, &mut lookups, max_ops(bytes.len()))
                .map(|()| lookups)
        };
        // With 8^4 reads every lookup is checked, and none intersects...
        assert_eq!(closure1(8), Ok(IntSet::empty()));
        // ...but 40^4 exceeds max_ops for this ~0.4 KB lookup list.
        assert_eq!(closure1(40), Err(MAX_OPS_EXCEEDED));

        let closure2 = |subtables: u16, ranges: u16| {
            let bytes = shared_offsets_pair_pos2(subtables, ranges);
            let list = crate::tables::layout::LookupList::read(FontData::new(&bytes));
            let list = PositionLookupList::from(list.unwrap());
            let glyphs: IntSet<GlyphId> = (0..1000u32).map(GlyphId::new).collect();
            let mut lookups = IntSet::from([0u16]);
            list.closure_lookups(&glyphs, &mut lookups, max_ops(bytes.len()))
                .map(|()| lookups)
        };
        assert_eq!(closure2(4, 1000), Ok(IntSet::empty()));
        assert_eq!(closure2(500, 1000), Err(MAX_OPS_EXCEEDED));
    }

    /// Exercises the by-glyph branch of `pair_pos_intersects`
    /// (`count > glyphs.len() * num_bits`): budget charging on missed/null
    /// lookups, skipping non-monotonic coverage indices, and skipping
    /// out-of-range coverage indices.
    #[test]
    fn pair_pos_intersects_by_glyph_branch() {
        // PairPosFormat1 with 64 PairSet slots (num_bits = 7), so any glyph set
        // with <= 9 glyphs enters the by-glyph branch:
        // - slot 0: null offset
        // - slot 1: PairSet of 10 records for second_glyph = 99
        // - slot 2: PairSet of 1 record for second_glyph = 20
        // - slots 3..64: null offsets
        let pair_set_count = 64u16;
        let coverage_offset = 10 + 2 * pair_set_count;
        let pair_set1_offset = coverage_offset + 4 + 5 * 6;
        let pair_set2_offset = pair_set1_offset + 2 + 10 * 4;

        let bytes = BeBuffer::new()
            .extend([1u16, coverage_offset, 4, 0, pair_set_count])
            .extend([0u16, pair_set1_offset, pair_set2_offset])
            .extend(std::iter::repeat_n(0u16, pair_set_count as usize - 3))
            // CoverageFormat2 with sorted glyph ranges whose coverage indices
            // exercise: null slot (gid 5 -> 0), valid slot (gid 10 -> 1),
            // non-monotonic duplicate index (gid 20 -> 1), next valid slot
            // (gid 25 -> 2), and out-of-range index (gid 30 -> 100).
            .extend([2u16, 5])
            .extend([
                5u16, 5, 0, // gid 5 -> index 0 (null)
                10, 10, 1, // gid 10 -> index 1 (PairSet 1)
                20, 20, 1, // gid 20 -> index 1 (non-monotonic)
                25, 25, 2, // gid 25 -> index 2 (PairSet 2)
                30, 30, 100, // gid 30 -> index 100 (>= pair_set_count)
            ])
            // PairSet 1: 10 records targeting glyph 99
            .push(10u16)
            .extend((0..10).flat_map(|_| [99u16, 0]))
            // PairSet 2: 1 record targeting glyph 20
            .extend([1u16, 20, 0])
            .to_vec();
        let pp = PairPosFormat1::read(FontData::new(&bytes)).unwrap();

        // Missed coverage lookups (1, 2, 3) and null PairSet offset (5) still
        // charge glyphs.len() = 4 ops.
        let missed_and_null: IntSet<GlyphId> = [1, 2, 3, 5].map(GlyphId::new).into_iter().collect();
        let mut ops = 4;
        assert_eq!(pp.intersects(&missed_and_null, &mut ops), Ok(false));
        assert_eq!(ops, 0);
        let mut ops = 3;
        assert_eq!(
            pp.intersects(&missed_and_null, &mut ops),
            Err(MAX_OPS_EXCEEDED)
        );

        // Non-monotonic coverage index (gid 20 -> index 1 after gid 10 -> 1) is
        // skipped, so PairSet 1 (1 + 10 ops) is scanned once, not twice.
        let dup_index: IntSet<GlyphId> = [10, 20].map(GlyphId::new).into_iter().collect();
        let mut ops = 100;
        assert_eq!(pp.intersects(&dup_index, &mut ops), Ok(false));
        assert_eq!(ops, 100 - 2 - 11);

        // A later monotonic index (gid 25 -> index 2) is still checked and
        // matches glyph 20.
        let with_match: IntSet<GlyphId> = [10, 20, 25].map(GlyphId::new).into_iter().collect();
        let mut ops = 100;
        assert_eq!(pp.intersects(&with_match, &mut ops), Ok(true));
        assert_eq!(ops, 100 - 3 - 11 - 2);

        // Out-of-range coverage index (gid 30 -> 100 >= 64) is skipped rather
        // than returning ReadError::InvalidCollectionIndex.
        let out_of_range: IntSet<GlyphId> = [30].map(GlyphId::new).into_iter().collect();
        let mut ops = 100;
        assert_eq!(pp.intersects(&out_of_range, &mut ops), Ok(false));
        assert_eq!(ops, 99);
    }
}
