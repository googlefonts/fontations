//! Closure support for the ISO OFF extended GSUB formats.

use super::*;
use crate::tables::gsub::{
    AlternateSubstFormat2, Ligature2, LigatureSet2, LigatureSubstFormat2, MultipleSubstFormat2,
    ReverseChainSingleSubstFormat2, SingleSubstFormat3, SingleSubstFormat4,
};

impl GlyphClosure for SingleSubstFormat3<'_> {
    fn closure_glyphs(
        &self,
        ctx: &mut ClosureCtx,
        _lookup_list: &SubstitutionLookupList,
        _lookup_index: u16,
    ) -> Result<(), ReadError> {
        if self.coverage_offset().is_null() {
            return Ok(());
        }
        let coverage = self.coverage()?;
        // as for the 16-bit format, half the covered glyphs are charged
        spend!(ctx, coverage.record_count() + coverage.population() / 2);
        // The sanitizer's own charge, against its own budget.
        if !ctx.spend_sanitize_ops(coverage.population() / 2) {
            return Ok(());
        }
        let mask = 0xffffff;
        // Preserve the same degenerate-font guardrails as the 16-bit format.
        if coverage.population() >= mask as usize {
            return Ok(());
        }
        let intersection = coverage.intersect_set(ctx.parent_active_glyphs());
        let Some(first) = intersection.first() else {
            return Ok(());
        };
        let delta = self.delta_glyph_id().to_i32();
        let min_before = first.to_u32();
        let max_before = intersection.last().unwrap().to_u32();
        let min_after = min_before.wrapping_add_signed(delta) & mask;
        let max_after = max_before.wrapping_add_signed(delta) & mask;
        if intersection.len() == (max_before - min_before + 1) as u64
            && ((min_before <= min_after && min_after <= max_before)
                || (min_before <= max_after && max_after <= max_before))
        {
            return Ok(());
        }
        spend!(ctx, intersection.len());
        ctx.output.extend(
            intersection
                .iter()
                .map(|gid| GlyphId::new(gid.to_u32().wrapping_add_signed(delta) & mask)),
        );
        Ok(())
    }
}

impl GlyphClosure for SingleSubstFormat4<'_> {
    fn closure_glyphs(
        &self,
        ctx: &mut ClosureCtx,
        _lookup_list: &SubstitutionLookupList,
        _lookup_index: u16,
    ) -> Result<(), ReadError> {
        if self.coverage_offset().is_null() || self.glyph_count().to_u32() == 0 {
            return Ok(());
        }
        let coverage = self.coverage()?;
        spend!(ctx, coverage.record_count());
        let glyph_set = ctx.active_glyphs_stack.last().unwrap_or(&*ctx.glyphs);
        let substitutes = self.substitute_glyph_ids();
        if self.glyph_count().to_u32() as u64 > glyph_set.len() * coverage.cost() as u64 {
            spend!(ctx, glyph_set.len());
            ctx.output.extend(
                glyph_set
                    .iter()
                    .filter_map(|gid| coverage.get(gid))
                    .filter_map(|index| substitutes.get(index as usize))
                    .map(|gid| GlyphId::from(gid.get())),
            );
        } else {
            spend!(ctx, substitutes.len());
            ctx.output.extend(
                coverage
                    .iter()
                    .zip(substitutes)
                    .filter(|(gid, _)| glyph_set.contains(*gid))
                    .map(|(_, gid)| GlyphId::from(gid.get())),
            );
        }
        Ok(())
    }
}

macro_rules! intersects_coverage {
    ($($table:ident),* $(,)?) => {$(
        impl Intersect for $table<'_> {
            fn intersects(
                &self,
                glyphs: &IntSet<GlyphId>,
                ops_left: &mut usize,
            ) -> Result<bool, ReadError> {
                if self.coverage_offset().is_null() {
                    return Ok(false);
                }
                coverage_intersects(&self.coverage()?, glyphs, ops_left)
            }
        }
    )*};
}

intersects_coverage!(
    SingleSubstFormat3,
    SingleSubstFormat4,
    MultipleSubstFormat2,
    AlternateSubstFormat2,
);

macro_rules! closure_array_sets {
    ($table:ident, $count:ident, $sets:ident, $glyphs:ident) => {
        impl GlyphClosure for $table<'_> {
            fn closure_glyphs(
                &self,
                ctx: &mut ClosureCtx,
                _lookup_list: &SubstitutionLookupList,
                _lookup_index: u16,
            ) -> Result<(), ReadError> {
                if self.coverage_offset().is_null() || self.$count().to_u32() == 0 {
                    return Ok(());
                }
                let coverage = self.coverage()?;
                spend!(ctx, coverage.record_count());
                let glyph_set = ctx.active_glyphs_stack.last().unwrap_or(&*ctx.glyphs);
                let sets = self.$sets();
                // Each set that is reached is charged its glyphs.
                let budget = &mut ctx.budget;
                if self.$count().to_u32() as u64 > glyph_set.len() * coverage.cost() as u64 {
                    if !spend_budget(budget, glyph_set.len()) {
                        return Ok(());
                    }
                    ctx.output.extend(
                        glyph_set
                            .iter()
                            .filter_map(|gid| coverage.get(gid))
                            .filter_map(|index| sets.get(index as usize).ok())
                            .take_while(|set| spend_budget(budget, set.$glyphs().len() as u64))
                            .flat_map(|set| {
                                set.$glyphs().iter().map(|gid| GlyphId::from(gid.get()))
                            }),
                    );
                } else {
                    if !spend_budget(budget, u64::from(self.$count().to_u32())) {
                        return Ok(());
                    }
                    ctx.output.extend(
                        coverage
                            .iter()
                            .zip(sets.iter_as_nullable())
                            .filter_map(|(gid, set)| {
                                if glyph_set.contains(gid) {
                                    set.transpose().ok().flatten()
                                } else {
                                    None
                                }
                            })
                            .take_while(|set| spend_budget(budget, set.$glyphs().len() as u64))
                            .flat_map(|set| {
                                set.$glyphs().iter().map(|gid| GlyphId::from(gid.get()))
                            }),
                    );
                }
                Ok(())
            }
        }
    };
}

closure_array_sets!(
    MultipleSubstFormat2,
    sequence_count,
    sequences,
    substitute_glyph_ids
);
closure_array_sets!(
    AlternateSubstFormat2,
    alternate_set_count,
    alternate_sets,
    alternate_glyph_ids
);

/// Calls `visit` for the ligatures of the sets of `glyphs`, until it returns true.
///
/// The `budget` is charged for what is walked, whether or not `visit` is
/// called for it; the walk also stops once that is spent.
fn visit_ligatures<'a>(
    table: &LigatureSubstFormat2<'a>,
    glyphs: &IntSet<GlyphId>,
    budget: &mut i64,
    mut visit: impl FnMut(Ligature2<'a>) -> Result<bool, ReadError>,
) -> Result<bool, ReadError> {
    if table.coverage_offset().is_null() || table.ligature_set_count().to_u32() == 0 {
        return Ok(false);
    }
    let coverage = table.coverage()?;
    let sets = table.ligature_sets();
    // Only the first ligature_set_count coverage indices have a set.
    let set_count = sets.len();
    let by_glyph = set_count as u64 > glyphs.len() * coverage.cost() as u64;
    let mut spent = |cost: u64| !spend_budget(budget, cost);
    if spent(
        coverage.record_count() as u64
            + if by_glyph {
                glyphs.len()
            } else {
                set_count as u64
            },
    ) {
        return Ok(true);
    }
    // Each ligature set that is reached is charged its ligatures, and each of
    // those its components.
    let mut visit_set = |index: usize| {
        let set = match sets.get(index) {
            Err(ReadError::NullOffset) => return Ok(false),
            other => other?,
        };
        if spent(set.ligatures().len() as u64) {
            return Ok(true);
        }
        for ligature in set.ligatures().iter_as_nullable() {
            let Some(ligature) = ligature.transpose()? else {
                continue;
            };
            if spent(u64::from(ligature.component_count())) || visit(ligature)? {
                return Ok(true);
            }
        }
        Ok(false)
    };
    if by_glyph {
        for index in glyphs
            .iter()
            .filter_map(|gid| coverage.get(gid))
            .map(|index| index as usize)
            .filter(|&index| index < set_count)
        {
            if visit_set(index)? {
                return Ok(true);
            }
        }
    } else {
        for (index, gid) in coverage.iter().take(set_count).enumerate() {
            if glyphs.contains(gid) && visit_set(index)? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

impl GlyphClosure for LigatureSubstFormat2<'_> {
    fn closure_glyphs(
        &self,
        ctx: &mut ClosureCtx,
        _lookup_list: &SubstitutionLookupList,
        _lookup_index: u16,
    ) -> Result<(), ReadError> {
        let active = ctx.active_glyphs_stack.last().unwrap_or(&*ctx.glyphs);
        // A ligature reads nothing through offsets, so `intersects` has nothing to
        // charge.
        let mut unlimited = usize::MAX;
        visit_ligatures(self, active, &mut ctx.budget, |ligature| {
            if ligature.intersects(ctx.glyphs, &mut unlimited)? {
                ctx.output.insert(ligature.ligature_glyph().into());
            }
            Ok(false)
        })?;
        Ok(())
    }
}

impl Intersect for LigatureSubstFormat2<'_> {
    fn intersects(
        &self,
        glyphs: &IntSet<GlyphId>,
        ops_left: &mut usize,
    ) -> Result<bool, ReadError> {
        // What is left of `ops_left` is the budget of the walk, so that the null
        // ligature offsets of a set, which are never visited, are charged too.
        let mut budget = i64::try_from(*ops_left).unwrap_or(i64::MAX);
        let mut unlimited = usize::MAX;
        let intersects = visit_ligatures(self, glyphs, &mut budget, |ligature| {
            ligature.intersects(glyphs, &mut unlimited)
        })?;
        *ops_left = usize::try_from(budget).map_err(|_| MAX_OPS_EXCEEDED)?;
        Ok(intersects)
    }
}

impl Intersect for LigatureSet2<'_> {
    fn intersects(
        &self,
        glyphs: &IntSet<GlyphId>,
        ops_left: &mut usize,
    ) -> Result<bool, ReadError> {
        // As for the 16-bit format, null offsets are charged as well.
        let ligatures = self.ligatures();
        charge_records(ops_left, 1 + ligatures.len())?;
        for ligature in ligatures.iter_as_nullable().flatten() {
            let ligature = ligature?;
            charge_records(ops_left, ligature.component_glyph_ids().len())?;
            if ligature.intersects(glyphs, ops_left)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

impl Intersect for Ligature2<'_> {
    fn intersects(
        &self,
        glyphs: &IntSet<GlyphId>,
        _ops_left: &mut usize,
    ) -> Result<bool, ReadError> {
        Ok(self
            .component_glyph_ids()
            .iter()
            .all(|gid| glyphs.contains(gid.get().into())))
    }
}

impl Intersect for ReverseChainSingleSubstFormat2<'_> {
    fn intersects(
        &self,
        glyphs: &IntSet<GlyphId>,
        ops_left: &mut usize,
    ) -> Result<bool, ReadError> {
        if self.coverage_offset().is_null()
            || !coverage_intersects(&self.coverage()?, glyphs, ops_left)?
        {
            return Ok(false);
        }
        for coverage in self
            .backtrack_coverages()
            .iter_as_nullable()
            .chain(self.lookahead_coverages().iter_as_nullable())
        {
            let Some(coverage) = coverage.transpose()? else {
                return Ok(false);
            };
            if !coverage_intersects(&coverage, glyphs, ops_left)? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

impl GlyphClosure for ReverseChainSingleSubstFormat2<'_> {
    fn closure_glyphs(
        &self,
        ctx: &mut ClosureCtx,
        _lookup_list: &SubstitutionLookupList,
        _lookup_index: u16,
    ) -> Result<(), ReadError> {
        // as for the 16-bit format, the backtrack and lookahead coverages are
        // charged as they are looked at
        if !ctx.intersects(self)? {
            return Ok(());
        }
        let coverage = self.coverage()?;
        spend!(
            ctx,
            coverage.record_count() + self.substitute_glyph_ids().len()
        );
        let glyphs = ctx.active_glyphs_stack.last().unwrap_or(&*ctx.glyphs);
        let substitutes = self.substitute_glyph_ids();
        if self.glyph_count().to_u32() as u64 > glyphs.len() * coverage.cost() as u64 {
            ctx.output.extend(
                glyphs
                    .iter()
                    .filter_map(|gid| coverage.get(gid))
                    .filter_map(|index| substitutes.get(index as usize))
                    .map(|gid| GlyphId::from(gid.get())),
            );
        } else {
            ctx.output.extend(
                coverage
                    .iter()
                    .zip(substitutes)
                    .filter(|(gid, _)| glyphs.contains(*gid))
                    .map(|(_, gid)| GlyphId::from(gid.get())),
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FontData;
    use font_test_data::bebuffer::BeBuffer;
    use font_types::{GlyphId24, Int24, Uint24};

    fn gsub_with_lookup(kind: u16, subtable: &[u8]) -> Vec<u8> {
        BeBuffer::new()
            .push(1u16)
            .push(2u16)
            .push(0u16)
            .push(0u16)
            .push(0u16)
            .push(0u32)
            .push(0u32)
            .push(0u32)
            .push(26u32)
            .push(1u16)
            .push(6u32)
            .push(kind)
            .push(0u16)
            .push(1u16)
            .push(8u16)
            .extend(subtable.iter().copied())
            .to_vec()
    }

    fn close_lookup(kind: u16, subtable: &[u8], inputs: &[u32]) -> Vec<u32> {
        let bytes = gsub_with_lookup(kind, subtable);
        let gsub = Gsub::read(FontData::new(&bytes)).unwrap();
        let mut glyphs: IntSet<_> = inputs.iter().copied().map(GlyphId::new).collect();
        let mut lookups: IntSet<_> = [0].into_iter().collect();
        gsub.closure_lookups(&glyphs, &mut lookups).unwrap();
        assert_eq!(lookups.iter().collect::<Vec<_>>(), [0]);
        gsub.closure_glyphs(&lookups, &mut glyphs).unwrap();
        glyphs.iter().map(GlyphId::to_u32).collect()
    }

    fn close(subtable: &[u8], inputs: &[u32]) -> Vec<u32> {
        close_lookup(1, subtable, inputs)
    }

    #[test]
    fn single_subst3_closure_wraps_signed_24bit_deltas() {
        for (input, delta, output) in [
            (65535, 1, 65536),
            (65536, -1, 65535),
            (0, -1, 0xffffff),
            (0xffffff, 1, 0),
            (0x800000, -0x800000, 0),
            (0, 0x7fffff, 0x7fffff),
        ] {
            let subtable = BeBuffer::new()
                .push(3u16)
                .push(9u32)
                .push(Int24::new(delta))
                .push(3u16)
                .push(Uint24::new(1))
                .push(GlyphId24::new(input));
            let mut expected = vec![input, output];
            expected.sort_unstable();
            expected.dedup();
            assert_eq!(close(&subtable, &[input]), expected);
        }
    }

    #[test]
    fn single_subst4_closure_repeats_until_stable() {
        let subtable = BeBuffer::new()
            .push(4u16)
            .push(18u32)
            .push(Uint24::new(3))
            .extend([65536, 0, 0xffffff].map(GlyphId24::new))
            .push(3u16)
            .push(Uint24::new(3))
            .extend([65535, 65536, 70000].map(GlyphId24::new));
        assert_eq!(
            close(&subtable, &[65535, 70000]),
            [0, 65535, 65536, 70000, 0xffffff]
        );
    }

    #[test]
    fn single_subst4_closure_keeps_full_width_coverage_indices() {
        let count = 65537u32;
        let subtable = BeBuffer::new()
            .push(4u16)
            .push(9 + count * 3)
            .push(Uint24::new(count))
            .extend((0..count).map(|gid| GlyphId24::new(if gid == 65536 { 70000 } else { 0 })))
            .push(4u16)
            .push(Uint24::new(1))
            .extend([0, 65536, 0].map(Uint24::new));
        assert_eq!(close(&subtable, &[65536]), [65536, 70000]);
    }

    #[test]
    fn single_subst_wide_null_and_truncated_tables() {
        for subtable in [
            BeBuffer::new()
                .push(3u16)
                .push(0u32)
                .push(Int24::new(1))
                .to_vec(),
            BeBuffer::new()
                .push(4u16)
                .push(0u32)
                .push(Uint24::new(0))
                .to_vec(),
        ] {
            let bytes = gsub_with_lookup(1, &subtable);
            let gsub = Gsub::read(FontData::new(&bytes)).unwrap();
            let mut glyphs: IntSet<_> = [GlyphId::new(65536)].into_iter().collect();
            let mut lookups: IntSet<_> = [0].into_iter().collect();
            gsub.closure_lookups(&glyphs, &mut lookups).unwrap();
            assert!(lookups.is_empty());
            gsub.closure_glyphs(&IntSet::all(), &mut glyphs).unwrap();
            assert_eq!(glyphs.iter().collect::<Vec<_>>(), [GlyphId::new(65536)]);
        }
        let truncated = BeBuffer::new()
            .push(4u16)
            .push(12u32)
            .push(Uint24::new(2))
            .push(GlyphId24::new(70000));
        let bytes = gsub_with_lookup(1, &truncated);
        let gsub = Gsub::read(FontData::new(&bytes)).unwrap();
        let mut glyphs = [GlyphId::new(65536)].into_iter().collect();
        assert!(gsub.closure_glyphs(&IntSet::all(), &mut glyphs).is_err());
    }

    #[test]
    fn wide_multiple_and_alternate_closure_is_transitive() {
        let subtable = BeBuffer::new()
            .push(2u16)
            .push(15u32)
            .push(Uint24::new(2))
            .extend([26, 34].map(Uint24::new))
            .push(3u16)
            .push(Uint24::new(2))
            .extend([65536, 70000].map(GlyphId24::new))
            .push(2u16)
            .extend([70000, 65535].map(GlyphId24::new))
            .push(1u16)
            .push(GlyphId24::new(0xffffff));
        for kind in [2, 3] {
            assert_eq!(
                close_lookup(kind, &subtable, &[65536]),
                [65535, 65536, 70000, 0xffffff]
            );
            assert_eq!(
                close_lookup(kind, &subtable, &[65536, 70000]),
                [65535, 65536, 70000, 0xffffff]
            );
        }
    }

    #[test]
    fn wide_multiple_and_alternate_closure_keeps_large_indices_and_offsets() {
        let count = 65537u32;
        let coverage_offset = 9 + count * 3;
        let sequence_offset = coverage_offset + 14;
        let subtable = BeBuffer::new()
            .push(2u16)
            .push(coverage_offset)
            .push(Uint24::new(count))
            .extend(
                (0..count)
                    .map(|index| Uint24::new(if index == 65536 { sequence_offset } else { 0 })),
            )
            .push(4u16)
            .push(Uint24::new(1))
            .extend([0, 65536, 0].map(Uint24::new))
            .push(1u16)
            .push(GlyphId24::new(70000));
        for kind in [2, 3] {
            assert_eq!(close_lookup(kind, &subtable, &[65536]), [65536, 70000]);
        }
    }

    #[test]
    fn wide_multiple_and_alternate_closure_skips_null_and_invalid_sets() {
        for kind in [2, 3] {
            for offset in [0, 0xffffff] {
                let subtable = BeBuffer::new()
                    .push(2u16)
                    .push(12u32)
                    .push(Uint24::new(1))
                    .push(Uint24::new(offset))
                    .push(3u16)
                    .push(Uint24::new(1))
                    .push(GlyphId24::new(65536));
                assert_eq!(close_lookup(kind, &subtable, &[65536]), [65536]);
            }
        }
    }

    fn ligature_subtable() -> Vec<u8> {
        BeBuffer::new()
            .push(2u16)
            .push(12u32)
            .push(Uint24::new(1))
            .push(Uint24::new(20))
            .push(3u16)
            .push(Uint24::new(1))
            .push(GlyphId24::new(65536))
            .push(2u16)
            .extend([8, 16].map(Uint24::new))
            .push(GlyphId24::new(70000))
            .push(2u16)
            .push(GlyphId24::new(65535))
            .push(GlyphId24::new(0xffffff))
            .push(2u16)
            .push(GlyphId24::new(70000))
            .to_vec()
    }

    #[test]
    fn wide_ligature_closure_requires_all_components_and_repeats() {
        assert_eq!(
            close_lookup(4, &ligature_subtable(), &[65535, 65536]),
            [65535, 65536, 70000, 0xffffff]
        );
        let bytes = gsub_with_lookup(4, &ligature_subtable());
        let gsub = Gsub::read(FontData::new(&bytes)).unwrap();
        let mut glyphs = [GlyphId::new(65536)].into_iter().collect();
        let mut lookups = [0].into_iter().collect();
        gsub.closure_lookups(&glyphs, &mut lookups).unwrap();
        assert!(lookups.is_empty());
        gsub.closure_glyphs(&IntSet::all(), &mut glyphs).unwrap();
        assert_eq!(glyphs.iter().collect::<Vec<_>>(), [GlyphId::new(65536)]);
    }

    #[test]
    fn wide_ligature_closure_keeps_large_indices_and_offsets() {
        let count = 65537u32;
        let coverage_offset = 9 + count * 3;
        let set_offset = coverage_offset + 14;
        let subtable = BeBuffer::new()
            .push(2u16)
            .push(coverage_offset)
            .push(Uint24::new(count))
            .extend(
                (0..count).map(|index| Uint24::new(if index == 65536 { set_offset } else { 0 })),
            )
            .push(4u16)
            .push(Uint24::new(1))
            .extend([0, 65536, 0].map(Uint24::new))
            .push(1u16)
            .push(Uint24::new(5))
            .push(GlyphId24::new(70000))
            .push(2u16)
            .push(GlyphId24::new(70001));
        assert_eq!(
            close_lookup(4, &subtable, &[65536, 70001]),
            [65536, 70000, 70001]
        );
    }

    #[test]
    fn wide_ligature_closure_skips_null_offsets_but_reports_invalid_ones() {
        for offset in [0, 0xffffff] {
            let subtable = BeBuffer::new()
                .push(2u16)
                .push(12u32)
                .push(Uint24::new(1))
                .push(Uint24::new(offset))
                .push(3u16)
                .push(Uint24::new(1))
                .push(GlyphId24::new(65536));
            let bytes = gsub_with_lookup(4, &subtable);
            let gsub = Gsub::read(FontData::new(&bytes)).unwrap();
            let mut glyphs = [GlyphId::new(65536)].into_iter().collect();
            let result = gsub.closure_glyphs(&IntSet::all(), &mut glyphs);
            assert_eq!(result.is_ok(), offset == 0);
        }
    }

    /// The null ligature offsets of a set are walked like the others, so the
    /// lookup closure charges them too.
    #[test]
    fn wide_ligature_intersects_charges_null_ligature_offsets() {
        let nulls = 100u16;
        let set = BeBuffer::new()
            .push(nulls)
            .extend((0..nulls).map(|_| Uint24::new(0)));
        let subtable = BeBuffer::new()
            .push(2u16)
            .push(12u32)
            .push(Uint24::new(1))
            .push(Uint24::new(20))
            .push(3u16)
            .push(Uint24::new(1))
            .push(GlyphId24::new(65536))
            .extend(set.iter().copied());
        let glyphs: IntSet<_> = [GlyphId::new(65536)].into_iter().collect();
        let subtable = LigatureSubstFormat2::read(FontData::new(&subtable)).unwrap();
        let set = LigatureSet2::read(FontData::new(&set)).unwrap();

        let mut ops_left = 1000;
        assert_eq!(subtable.intersects(&glyphs, &mut ops_left), Ok(false));
        assert!(ops_left <= 1000 - usize::from(nulls));
        let mut ops_left = 1000;
        assert_eq!(set.intersects(&glyphs, &mut ops_left), Ok(false));
        assert!(ops_left <= 1000 - usize::from(nulls));

        let mut ops_left = usize::from(nulls) - 1;
        assert_eq!(
            subtable.intersects(&glyphs, &mut ops_left),
            Err(MAX_OPS_EXCEEDED)
        );
        let mut ops_left = usize::from(nulls) - 1;
        assert_eq!(
            set.intersects(&glyphs, &mut ops_left),
            Err(MAX_OPS_EXCEEDED)
        );
    }

    fn reverse_subtable(backtrack_offset: u32, lookahead_offset: u32) -> Vec<u8> {
        BeBuffer::new()
            .push(2u16)
            .push(22u32)
            .push(1u16)
            .push(Uint24::new(backtrack_offset))
            .push(1u16)
            .push(Uint24::new(lookahead_offset))
            .push(Uint24::new(1))
            .push(GlyphId24::new(70000))
            .push(3u16)
            .push(Uint24::new(1))
            .push(GlyphId24::new(65536))
            .push(3u16)
            .push(Uint24::new(1))
            .push(GlyphId24::new(65535))
            .push(3u16)
            .push(Uint24::new(1))
            .push(GlyphId24::new(0xffffff))
            .to_vec()
    }

    #[test]
    fn wide_reverse_closure_requires_backtrack_and_lookahead() {
        let subtable = reverse_subtable(30, 38);
        assert_eq!(
            close_lookup(8, &subtable, &[65535, 65536, 0xffffff]),
            [65535, 65536, 70000, 0xffffff]
        );
        for inputs in [vec![65536], vec![65535, 65536], vec![65536, 0xffffff]] {
            let bytes = gsub_with_lookup(8, &subtable);
            let gsub = Gsub::read(FontData::new(&bytes)).unwrap();
            let mut glyphs = inputs.iter().copied().map(GlyphId::new).collect();
            let mut lookups = [0].into_iter().collect();
            gsub.closure_lookups(&glyphs, &mut lookups).unwrap();
            assert!(lookups.is_empty());
            gsub.closure_glyphs(&IntSet::all(), &mut glyphs).unwrap();
            assert_eq!(
                glyphs.iter().map(GlyphId::to_u32).collect::<Vec<_>>(),
                inputs
            );
        }
    }

    #[test]
    fn wide_reverse_closure_keeps_large_coverage_indices() {
        let count = 65537u32;
        let subtable = BeBuffer::new()
            .push(2u16)
            .push(13 + 3 * count)
            .push(0u16)
            .push(0u16)
            .push(Uint24::new(count))
            .extend((0..count).map(|index| GlyphId24::new(if index == 65536 { 70000 } else { 0 })))
            .push(4u16)
            .push(Uint24::new(1))
            .extend([0, 65536, 0].map(Uint24::new));
        assert_eq!(close_lookup(8, &subtable, &[65536]), [65536, 70000]);
    }

    /// Closes a lookup of `kind` over glyphs 1 and 2, where glyph 1 is at
    /// coverage index 0 and glyph 2 at index 1, past the subtable's array.
    fn close_past_array(kind: u16, subtable: &[u8]) -> Result<Vec<u32>, ReadError> {
        let bytes = gsub_with_lookup(kind, subtable);
        let gsub = Gsub::read(FontData::new(&bytes)).unwrap();
        let mut glyphs = [1, 2].map(GlyphId::new).into_iter().collect();
        gsub.closure_glyphs(&[0].into_iter().collect(), &mut glyphs)?;
        Ok(glyphs.iter().map(GlyphId::to_u32).collect())
    }

    /// Walks of a Coverage stop at the end of the array its indices index
    /// into, as the per-glyph lookups skip indices past it.
    #[test]
    fn closure_coverage_walks_stop_at_the_array() {
        // LigatureSubstFormat1: one set holding glyph 500 with no components
        let format1 = BeBuffer::new()
            .extend([1u16, 16, 1, 8])
            .extend([1u16, 4])
            .extend([500u16, 1])
            .extend([2u16, 2, 1, 1, 0, 2, 2, 1]);
        // LigatureSubstFormat2: the same with 24-bit tables
        let format2 = BeBuffer::new()
            .push(2u16)
            .push(22u32)
            .extend([1, 12].map(Uint24::new))
            .push(1u16)
            .push(Uint24::new(5))
            .push(GlyphId24::new(500))
            .push(1u16)
            .push(4u16)
            .push(Uint24::new(2))
            .extend([1, 1, 0, 2, 2, 1].map(Uint24::new));
        for subtable in [format1.to_vec(), format2.to_vec()] {
            assert_eq!(close_past_array(4, &subtable).unwrap(), [1, 2, 500]);
        }
        // ReverseChainSingleSubstFormat1: one substitute, glyph 500
        let reverse = BeBuffer::new()
            .extend([1u16, 12, 0, 0, 1, 500])
            .extend([2u16, 2, 1, 1, 0, 2, 2, 1]);
        assert_eq!(close_past_array(8, &reverse).unwrap(), [1, 2, 500]);
    }

    #[test]
    fn wide_reverse_closure_handles_null_and_invalid_context_offsets() {
        let glyphs: IntSet<_> = [65535, 65536, 0xffffff]
            .map(GlyphId::new)
            .into_iter()
            .collect();
        for (backtrack, lookahead) in [(0, 38), (30, 0), (0xffffff, 38), (30, 0xffffff)] {
            let bytes = reverse_subtable(backtrack, lookahead);
            let subtable = ReverseChainSingleSubstFormat2::read(FontData::new(&bytes)).unwrap();
            let mut unlimited = usize::MAX;
            if backtrack == 0 || lookahead == 0 {
                assert!(!subtable.intersects(&glyphs, &mut unlimited).unwrap());
            } else {
                assert!(subtable.intersects(&glyphs, &mut unlimited).is_err());
            }
        }
    }
}
