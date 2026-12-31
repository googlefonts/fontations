//! impl subset() for GPOS table

mod anchor;
mod cursive_pos;
mod mark_array;
mod mark_base_pos;
mod mark_lig_pos;
mod mark_mark_pos;
mod pair_pos;
mod single_pos;
mod value_record;

use crate::FastHashMap;
use crate::{
    collect_features_with_retained_subs, collect_layout_name_ids, collect_variable_feature_indices,
    find_duplicate_features,
    layout::{subset_extension_subtables, CountOps, OpsBudget, OpsWalk},
    offset::SerializeSubset,
    prune_features, remap_feature_indices, remap_indices,
    serialize::{SerializeErrorFlags, SerializeResultEmpty, Serializer},
    CollectVariationIndices, CollectVariationIndicesContext, LayoutClosure, NameIdClosure, Plan,
    PruneLangSysContext, Subset, SubsetError, SubsetLayoutContext, SubsetState, SubsetTable,
};
use read_fonts::{
    collections::IntSet,
    limits::MAX_OPS_EXCEEDED,
    tables::{
        gpos::{ExtensionPosFormat1, ExtensionSubtable, Gpos, PositionLookup, PositionSubtables},
        layout::{ExtensionLookup, FeatureRecord, Intersect, LookupFlag, Subtables},
    },
    types::Tag,
    types::{Compatible, MajorMinor, Offset16, Offset32},
    FontRead, FontRef, ReadError, TopLevelTable,
};
use write_fonts::FontBuilder;

impl NameIdClosure for Gpos<'_> {
    //TODO: support instancing: collect from feature substitutes if exist
    fn collect_name_ids(&self, plan: &mut Plan) {
        let Ok(feature_list) = self.feature_list() else {
            return;
        };
        collect_layout_name_ids(
            self.offset_data(),
            &feature_list,
            self.feature_variations().and_then(Result::ok),
            Gpos::TAG,
            plan,
        );
    }
}

impl LayoutClosure for Gpos<'_> {
    fn prune_features(
        &self,
        lookup_indices: &IntSet<u16>,
        feature_indices: IntSet<u16>,
        budget: &mut OpsBudget,
    ) -> IntSet<u16> {
        let alternate_features = if let Some(Ok(feature_variations)) = self.feature_variations() {
            collect_features_with_retained_subs(&feature_variations, lookup_indices, budget)
        } else {
            IntSet::empty()
        };

        let Ok(feature_list) = self.feature_list() else {
            return IntSet::empty();
        };
        prune_features(
            &feature_list,
            &alternate_features,
            lookup_indices,
            feature_indices,
            budget,
        )
    }

    fn find_duplicate_features(
        &self,
        lookup_indices: &IntSet<u16>,
        feature_indices: IntSet<u16>,
    ) -> FastHashMap<u16, u16> {
        let Ok(feature_list) = self.feature_list() else {
            return FastHashMap::default();
        };
        // This reads more than HarfBuzz's sanitizer does only if feature hashes collide,
        // so running out of this budget is not recorded as a failure. It only stops the
        // deduplication, which is always valid.
        let mut budget = OpsBudget::new(self.offset_data());
        let variable_features = match self.feature_variations() {
            Some(Ok(variations)) => collect_variable_feature_indices(&variations, &mut budget),
            _ => IntSet::empty(),
        };
        find_duplicate_features(
            &feature_list,
            lookup_indices,
            feature_indices,
            &variable_features,
            &mut budget,
        )
    }

    fn prune_langsys(
        &self,
        duplicate_feature_index_map: &FastHashMap<u16, u16>,
        layout_scripts: &IntSet<Tag>,
        budget: &mut OpsBudget,
    ) -> (FastHashMap<u16, IntSet<u16>>, IntSet<u16>) {
        let mut c = PruneLangSysContext::new(duplicate_feature_index_map, budget);
        let Ok(script_list) = self.script_list() else {
            return (c.script_langsys_map(), c.feature_indices());
        };
        c.prune_langsys(&script_list, layout_scripts)
    }

    fn closure_glyphs_lookups_features(&self, plan: &mut Plan) {
        let Ok(feature_indices) =
            self.collect_features(&plan.layout_scripts, &IntSet::all(), &plan.layout_features)
        else {
            return;
        };

        let mut lookup_indices = match self.collect_lookups(&feature_indices) {
            Ok(lookup_indices) => lookup_indices,
            Err(err) => {
                if err == MAX_OPS_EXCEEDED {
                    plan.layout_ops_exceeded.insert(Gpos::TAG);
                }
                return;
            }
        };
        match self.closure_lookups(&plan.glyphset_gsub, &mut lookup_indices) {
            Ok(()) => {}
            // MAX_OPS_EXCEEDED is a ReadError::MalformedData variant.
            Err(ReadError::MalformedData(_) | ReadError::InvalidFormat(_)) => {
                plan.layout_ops_exceeded.insert(Gpos::TAG);
                return;
            }
            Err(_) => return,
        }

        let mut budget = OpsBudget::new(self.offset_data());
        let feature_indices = self.prune_features(&lookup_indices, feature_indices, &mut budget);
        let duplicate_feature_index_map =
            self.find_duplicate_features(&lookup_indices, feature_indices);

        let (script_langsys_map, feature_indices) = self.prune_langsys(
            &duplicate_feature_index_map,
            &plan.layout_scripts,
            &mut budget,
        );
        budget.record(Gpos::TAG, plan);

        plan.gpos_lookups = remap_indices(lookup_indices);

        (plan.gpos_features, plan.gpos_features_w_duplicates) =
            remap_feature_indices(&feature_indices, &duplicate_feature_index_map);
        plan.gpos_script_langsys = script_langsys_map;
    }
}

impl Subset for Gpos<'_> {
    fn subset_with_state(
        &self,
        plan: &Plan,
        font: &FontRef,
        state: &mut SubsetState,
        s: &mut Serializer,
        _builder: &mut FontBuilder,
    ) -> Result<(), SubsetError> {
        subset_gpos(self, plan, font, state, s)
            .map_err(|_| SubsetError::SubsetTableError(Gpos::TAG))
    }
}

fn subset_gpos(
    gpos: &Gpos,
    plan: &Plan,
    font: &FontRef,
    state: &SubsetState,
    s: &mut Serializer,
) -> Result<(), SerializeErrorFlags> {
    // HarfBuzz fails to subset a table that its sanitizer rejects.
    if plan.layout_ops_exceeded.contains(Gpos::TAG) || gpos.version().major != 1 {
        return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
    }
    s.set_layout_walk(OpsWalk::new(gpos.offset_data()));
    if gpos.version() >= MajorMinor::new(1, 2) {
        return subset_extended_layout(gpos, plan, font, state, s);
    }
    let version_pos = s.embed(gpos.version())?;
    let mut c = SubsetLayoutContext::new(Gpos::TAG, gpos.offset_data());
    let script_list_offset_pos = s.embed(0_u16)?;
    let feature_list_offset_pos = s.embed(0_u16)?;
    let lookup_list_offset_pos = s.embed(0_u16)?;

    // Subset the lists in the same order as harfbuzz: lookup list, feature list, then
    // script list. Objects packed later are placed closer to the header, so this keeps
    // the small script and feature lists within reach of the header's 16-bit offsets
    // when the lookups are large.
    // ref: <https://github.com/harfbuzz/harfbuzz/blob/main/src/hb-ot-layout-gsubgpos.hh>
    if !gpos.lookup_list_offset().is_null() {
        let lookup_list = gpos
            .lookup_list()
            .map_err(|_| s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR))?;
        Offset16::serialize_subset(
            &lookup_list,
            s,
            plan,
            (state, font, &plan.gpos_lookups),
            lookup_list_offset_pos,
        )?;
    }

    let mut feature_records: &[FeatureRecord] = &[];
    if !gpos.feature_list_offset().is_null() {
        let feature_list = gpos
            .feature_list()
            .map_err(|_| s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR))?;
        feature_records = feature_list.feature_records();
        Offset16::serialize_subset(&feature_list, s, plan, &mut c, feature_list_offset_pos)?;
    }

    if !gpos.script_list_offset().is_null() {
        let script_list = gpos
            .script_list()
            .map_err(|_| s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR))?;

        Offset16::serialize_subset(&script_list, s, plan, &mut c, script_list_offset_pos)?;
    }

    if let Some(feature_variations) = gpos
        .feature_variations()
        .transpose()
        .map_err(|_| SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR)?
    {
        let snap = s.snapshot();
        let feature_vars_offset_pos = s.embed(0_u32)?;
        if Offset32::serialize_subset(
            &feature_variations,
            s,
            plan,
            (feature_records, &mut c),
            feature_vars_offset_pos,
        )
        .is_empty()?
        {
            // downgrade table version if there are no FeatureVariations
            s.revert_snapshot(snap);
            s.copy_assign(version_pos, MajorMinor::VERSION_1_0);
        }
    } else if gpos.version().compatible((1u16, 1u16)) {
        // If version 1.1 was written but no FeatureVariations exist, downgrade to 1.0
        s.copy_assign(version_pos, MajorMinor::VERSION_1_0);
    }
    Ok(())
}

crate::layout::header::subset_extended_layout!(Gpos, gpos_lookups);

impl<'a> SubsetTable<'a> for PositionLookup<'_> {
    type ArgsForSubset = (&'a SubsetState, &'a FontRef<'a>, &'a FastHashMap<u16, u16>);
    type Output = ();
    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        args: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        let lookup_type = self.lookup_type();
        s.embed(lookup_type)?;

        let lookup_flag = self.lookup_flag();
        let lookup_flag_pos = s.embed(lookup_flag)?;
        let lookup_count_pos = s.embed(0_u16)?;

        //subset subtables
        let lookup_count = match self {
            PositionLookup::Single(inner) => inner.subtables().subset(plan, s, args)?,
            PositionLookup::Pair(inner) => inner.subtables().subset(plan, s, args)?,
            PositionLookup::Cursive(inner) => inner.subtables().subset(plan, s, args)?,
            PositionLookup::MarkToBase(inner) => inner.subtables().subset(plan, s, args)?,
            PositionLookup::MarkToLig(inner) => inner.subtables().subset(plan, s, args)?,
            PositionLookup::MarkToMark(inner) => inner.subtables().subset(plan, s, args)?,
            PositionLookup::Contextual(inner) => inner.subtables().subset(plan, s, args)?,
            PositionLookup::ChainContextual(inner) => inner.subtables().subset(plan, s, args)?,
            PositionLookup::Extension(inner) => {
                subset_extension_subtables(&inner.subtables(), plan, s, args)?
            }
        };
        s.copy_assign(lookup_count_pos, lookup_count);

        // ref: <https://github.com/harfbuzz/harfbuzz/blob/a790c38b782f9d8e6f0299d2837229e5726fc669/src/hb-ot-layout-common.hh#L1385>
        if let Some(mark_filtering_set) = self.mark_filtering_set() {
            if let Some(new_idx) = plan.used_mark_sets_map.get(&mark_filtering_set) {
                s.embed(*new_idx)?;
            } else {
                let new_flag =
                    (lookup_flag - LookupFlag::USE_MARK_FILTERING_SET) | LookupFlag::IGNORE_MARKS;
                s.copy_assign(lookup_flag_pos, new_flag);
            }
        }
        Ok(())
    }
}

impl<'a> SubsetTable<'a> for ExtensionSubtable<'a> {
    type ArgsForSubset = (&'a SubsetState, &'a FontRef<'a>, &'a FastHashMap<u16, u16>);
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        args: Self::ArgsForSubset,
    ) -> Result<Self::Output, SerializeErrorFlags> {
        match self {
            ExtensionSubtable::Single(inner) => inner.subset(plan, s, args),
            ExtensionSubtable::Pair(inner) => inner.subset(plan, s, args),
            ExtensionSubtable::Cursive(inner) => inner.subset(plan, s, args),
            ExtensionSubtable::MarkToBase(inner) => inner.subset(plan, s, args),
            ExtensionSubtable::MarkToLig(inner) => inner.subset(plan, s, args),
            ExtensionSubtable::MarkToMark(inner) => inner.subset(plan, s, args),
            ExtensionSubtable::Contextual(inner) => inner.subset(plan, s, args),
            ExtensionSubtable::ChainContextual(inner) => inner.subset(plan, s, args),
        }
    }
}

impl<'a, T> SubsetTable<'a> for ExtensionPosFormat1<'a, T>
where
    T: SubsetTable<
            'a,
            ArgsForSubset = (&'a SubsetState, &'a FontRef<'a>, &'a FastHashMap<u16, u16>),
            Output = (),
        > + FontRead<'a, Args = ()>,
{
    type ArgsForSubset = (&'a SubsetState, &'a FontRef<'a>, &'a FastHashMap<u16, u16>);
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        args: Self::ArgsForSubset,
    ) -> Result<Self::Output, SerializeErrorFlags> {
        if self.extension_offset().is_null() {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        s.embed(self.pos_format())?;
        s.embed(self.extension_lookup_type())?;

        let offset_pos = s.embed(0_u32)?;
        let subtable = self
            .extension()
            .map_err(|_| s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR))?;

        Offset32::serialize_subset(&subtable, s, plan, args, offset_pos)
    }
}

/// Collects the variation indices of the lookups that are retained.
///
/// Like the walk that subsets them, this counts the subtables it visits, and
/// what a subtable reaches before it reads that, against the walk of `c`.
impl CollectVariationIndices for Gpos<'_> {
    fn collect_variation_indices(&self, c: &mut CollectVariationIndicesContext) {
        let Ok(lookups) = self.lookup_list() else {
            return;
        };

        let lookups = lookups.lookups();
        let plan = c.plan;
        for i in plan.gpos_lookups.keys() {
            let Ok(lookup) = lookups.get(*i as usize) else {
                return;
            };

            match lookup.subtables() {
                Ok(subs) => subs.collect_variation_indices(c),
                Err(ReadError::NullOffset) => continue,
                Err(_) => return,
            }
            if c.walk.ran_out() {
                return;
            }
        }
    }
}

//TODO: support all lookup types
impl CollectVariationIndices for PositionSubtables<'_> {
    fn collect_variation_indices(&self, c: &mut CollectVariationIndicesContext) {
        match self {
            PositionSubtables::Single(subtables) => subtables.collect_variation_indices(c),
            PositionSubtables::Pair(subtables) => subtables.collect_variation_indices(c),
            PositionSubtables::Cursive(subtables) => subtables.collect_variation_indices(c),
            PositionSubtables::MarkToBase(subtables) => subtables.collect_variation_indices(c),
            PositionSubtables::MarkToLig(subtables) => subtables.collect_variation_indices(c),
            PositionSubtables::MarkToMark(subtables) => subtables.collect_variation_indices(c),
            _ => (),
        }
    }
}

/// Collects the variation indices of the subtables of a lookup that intersect
/// the glyphs of the subset.
impl<'a, T, Ext> CollectVariationIndices for Subtables<'a, T, Ext>
where
    T: CollectVariationIndices + CountOps + Intersect + FontRead<'a, Args = ()> + 'a,
    Ext: ExtensionLookup<'a, T> + 'a,
{
    fn collect_variation_indices(&self, c: &mut CollectVariationIndicesContext) {
        if !c.walk.visit_subtables(self.len()) {
            return;
        }
        for t in self.iter().filter_map(|table| match table {
            Err(ReadError::NullOffset) => None,
            other => Some(other),
        }) {
            let Ok(t) = t else {
                return;
            };

            match c.walk.intersects(&t, &c.plan.glyphset_gsub) {
                Ok(true) => (),
                Ok(false) => continue,
                Err(_) => return,
            }
            if !t.count_ops(&mut c.walk, &c.plan.glyphset_gsub) {
                return;
            }
            t.collect_variation_indices(c);
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use read_fonts::{FontRef, TableProvider};

    #[test]
    fn test_prune_langsys() {
        let font = FontRef::new(include_bytes!("../test-data/fonts/Amiri-Regular.ttf")).unwrap();
        let gpos = font.gpos().unwrap();

        let mut layout_scripts = IntSet::all();
        let mut duplicate_feature_index_map = FastHashMap::default();
        duplicate_feature_index_map.insert(0, 0);
        duplicate_feature_index_map.insert(2, 2);
        duplicate_feature_index_map.insert(4, 2);

        let mut budget = OpsBudget::new(gpos.offset_data());
        let (script_langsys_map, features) =
            gpos.prune_langsys(&duplicate_feature_index_map, &layout_scripts, &mut budget);
        // script langsys map is empty cause all langsys duplicate with default langsys
        assert!(script_langsys_map.is_empty());
        assert_eq!(features.len(), 3);
        assert!(features.contains(0));
        assert!(features.contains(2));
        assert!(features.contains(4));

        // test script filter
        layout_scripts.clear();
        layout_scripts.insert(Tag::new(b"arab"));
        let (script_langsys_map, features) =
            gpos.prune_langsys(&duplicate_feature_index_map, &layout_scripts, &mut budget);
        // script langsys map is still empty cause all langsys duplicate with default langsys
        assert!(script_langsys_map.is_empty());
        assert_eq!(features.len(), 1);
        assert!(features.contains(0));
    }

    #[test]
    fn test_find_duplicate_features() {
        let font = FontRef::new(include_bytes!("../test-data/fonts/Amiri-Regular.ttf")).unwrap();
        let gpos = font.gpos().unwrap();

        let mut lookups = IntSet::empty();
        lookups.insert(0_u16);

        let mut feature_indices = IntSet::empty();
        // 1 and 2 diffs: 2 has one more lookup that's indexed at 82
        feature_indices.insert(1_u16);
        feature_indices.insert(2_u16);
        // 3 and 4 diffs:
        // feature indexed at 4 has only 2 lookups: index 2 and 58
        // feature indexed at 3 has 13 more lookups
        feature_indices.insert(3_u16);
        feature_indices.insert(4_u16);

        let feature_index_map = gpos.find_duplicate_features(&lookups, feature_indices);
        // with only lookup index=0
        // feature=1 and feature=2 are duplicates
        // feature=3 and feature=4 are duplicates
        assert_eq!(feature_index_map.len(), 4);
        assert_eq!(feature_index_map.get(&1), Some(&1));
        assert_eq!(feature_index_map.get(&2), Some(&1));
        assert_eq!(feature_index_map.get(&3), Some(&3));
        assert_eq!(feature_index_map.get(&4), Some(&3));

        // lookup=82 only referenced by feature=2
        lookups.insert(82_u16);
        // lookup=81 only referenced by feature=3
        lookups.insert(81_u16);
        let mut feature_indices = IntSet::empty();
        // 1 and 2 diffs: 2 has one more lookup that's indexed at 82
        feature_indices.insert(1_u16);
        feature_indices.insert(2_u16);
        feature_indices.insert(3_u16);
        feature_indices.insert(4_u16);
        let feature_index_map = gpos.find_duplicate_features(&lookups, feature_indices);
        // with only lookup index=0
        // feature=1 and feature=2 are duplicates
        // feature=3 and feature=4 are duplicates
        assert_eq!(feature_index_map.len(), 4);
        assert_eq!(feature_index_map.get(&1), Some(&1));
        assert_eq!(feature_index_map.get(&2), Some(&2));
        assert_eq!(feature_index_map.get(&3), Some(&3));
        assert_eq!(feature_index_map.get(&4), Some(&4));
    }

    // Any number of offsets can lead to one PairSet. Like HarfBuzz's sanitizer, the walk that
    // subsets the lookups reads at most 64 times the table's size.
    #[test]
    fn test_gpos_lookups_over_ops_budget_fail_to_subset() {
        use crate::subset_font;
        use font_test_data::bebuffer::BeBuffer;
        use read_fonts::types::GlyphId;

        // The `count` PairSet offsets of a PairPos lead to one PairSet of 50 pairs, in a
        // font with 1294 glyphs. The subset keeps the `count` glyphs with a PairSet.
        let subsets = |count: u16| {
            let mut buf = BeBuffer::new()
                .extend([1u16, 0, 10, 30, 44])
                .push(1u16)
                .push(Tag::new(b"DFLT"))
                .extend([8u16, 4, 0])
                .extend([0u16, 0xFFFF, 1, 0])
                .push(1u16)
                .push(Tag::new(b"kern"))
                .extend([8u16, 0, 1, 0])
                .extend([1u16, 4])
                .extend([2u16, 0, 1, 8])
                .extend([1u16, 10 + 2 * count, 4, 0, count])
                .extend(std::iter::repeat_n(20 + 2 * count, usize::from(count)))
                .extend([2u16, 1, 1, count, 0])
                .push(50u16);
            for glyph in 1..=50u16 {
                buf = buf.extend([glyph, 10]);
            }

            let roboto = include_bytes!("../test-data/fonts/Roboto-Regular.ttf");
            let mut builder = FontBuilder::new();
            builder.add_raw(Gpos::TAG, buf.to_vec());
            builder.copy_missing_tables(FontRef::new(roboto).unwrap());
            let data = builder.build();
            let font = FontRef::new(&data).unwrap();
            let plan = Plan::new(
                &(1..=u32::from(count)).map(GlyphId::new).collect(),
                &IntSet::empty(),
                &font,
                crate::SubsetFlags::default(),
                &IntSet::empty(),
                &IntSet::all(),
                &IntSet::all(),
                &IntSet::empty(),
                &IntSet::empty(),
            );
            subset_font(&font, &plan)
        };

        // 200 reads of the 202 byte PairSet are within 64 times the 678 bytes of the table
        assert!(subsets(200).is_ok());

        // but 400 reads are not within 64 times 1078 bytes
        assert!(matches!(
            subsets(400),
            Err(SubsetError::SubsetTableError(tag)) if tag == Gpos::TAG
        ));
    }

    // Per the OpenType spec, all Extension subtables in a GPOS lookup must share
    // the same extensionLookupType.
    #[test]
    fn test_gpos_mixed_extension_lookup_fails_to_subset() {
        use crate::subset_font;
        use font_test_data::bebuffer::BeBuffer;
        use read_fonts::types::GlyphId;

        let subset = |first_type: u16, second_glyph: u16| {
            let sub1_off = if first_type == 1 { 22u32 } else { 32u32 };
            let mut buf = BeBuffer::new()
                .extend([1u16, 0, 10, 30, 44])
                .push(1u16)
                .push(Tag::new(b"DFLT"))
                .extend([8u16, 4, 0])
                .extend([0u16, 0xFFFF, 1, 0])
                .push(1u16)
                .push(Tag::new(b"kern"))
                .extend([8u16, 0, 1, 0])
                .extend([1u16, 4])
                // ExtensionPos lookup with 2 subtables at +10 and +18
                .extend([9u16, 0, 2, 10, 18])
                // ext0 -> subtable0 at Lookup+26
                .extend([1u16, first_type])
                .push(16u32)
                // ext1 -> subtable1
                .extend([1u16, 1])
                .push(sub1_off);

            if first_type == 1 {
                // SinglePosFormat1 (8 bytes) + CoverageFormat1 (6 bytes)
                buf = buf.extend([1u16, 8, 4, 10]).extend([1u16, 1, 1]);
            } else {
                // PairPosFormat1 (12 bytes) + CoverageFormat1 (6 bytes) + PairSet (6 bytes)
                buf = buf
                    .extend([1u16, 12, 4, 0, 1, 18])
                    .extend([1u16, 1, 1])
                    .extend([1u16, 2, 10]);
            }
            // subtable1: SinglePosFormat1 (8 bytes) + CoverageFormat1 (6 bytes)
            let buf = buf.extend([1u16, 8, 4, 20]).extend([1u16, 1, second_glyph]);

            let roboto = include_bytes!("../test-data/fonts/Roboto-Regular.ttf");
            let mut builder = FontBuilder::new();
            builder.add_raw(Gpos::TAG, buf.to_vec());
            builder.copy_missing_tables(FontRef::new(roboto).unwrap());
            let data = builder.build();
            let font = FontRef::new(&data).unwrap();
            let plan = Plan::new(
                &IntSet::from([GlyphId::new(1), GlyphId::new(2)]),
                &IntSet::empty(),
                &font,
                crate::SubsetFlags::default(),
                &IntSet::empty(),
                &IntSet::all(),
                &IntSet::all(),
                &IntSet::empty(),
                &IntSet::empty(),
            );
            subset_font(&font, &plan)
        };

        // Uniform SinglePos Extension subtables succeed.
        assert!(subset(1, 2).is_ok());

        // Mixed PairPos + SinglePos fails, whether or not the second subtable intersects.
        assert!(matches!(
            subset(2, 2),
            Err(SubsetError::SubsetTableError(tag)) if tag == Gpos::TAG
        ));
        assert!(matches!(
            subset(2, 5),
            Err(SubsetError::SubsetTableError(tag)) if tag == Gpos::TAG
        ));
    }

    // Even when closure_lookups stops at MAX_LOOKUP_VISIT_COUNT before reaching
    // a mixed Extension lookup, PositionLookup::subset still rejects it.
    #[test]
    fn test_gpos_mixed_extension_lookup_past_visit_limit_fails_to_subset() {
        use crate::subset_font;
        use font_test_data::bebuffer::BeBuffer;
        use read_fonts::{limits::MAX_LOOKUP_VISIT_COUNT, types::GlyphId};

        let run = |first_type: u16| {
            let empty_count = MAX_LOOKUP_VISIT_COUNT as usize + 1;
            let lookup_count = (empty_count + 1) as u16;
            let lookup_list_off = (46 + 8 + 4 + lookup_count as usize * 2) as u32;
            let empty_lookup_off = (2 + lookup_count as usize * 4) as u32;
            let ext_lookup_off = empty_lookup_off + 6;
            let sub1_off = if first_type == 1 { 22u32 } else { 32u32 };

            let mut buf = BeBuffer::new()
                // GPOS v1.2 header (26 bytes): legacy ScriptList/FeatureList, wide LookupList2.
                .extend([1u16, 2, 26, 46, 0])
                .extend([0u32, 0, 0, lookup_list_off])
                // ScriptList at 26 (20 bytes)
                .push(1u16)
                .push(Tag::new(b"DFLT"))
                .extend([8u16, 4, 0, 0, 0xFFFF, 1, 0])
                // FeatureList at 46: 1 feature referencing all lookup_count lookups
                .push(1u16)
                .push(Tag::new(b"kern"))
                .extend([8u16, 0, lookup_count]);
            for i in 0..lookup_count {
                buf = buf.push(i);
            }
            // LookupList2: empty_count offsets to empty lookup + 1 offset to Extension lookup
            buf = buf.push(lookup_count);
            for _ in 0..empty_count {
                buf = buf.push(empty_lookup_off);
            }
            buf = buf
                .push(ext_lookup_off)
                // Empty SinglePos lookup (6 bytes)
                .extend([1u16, 0, 0])
                // ExtensionPos lookup with 2 subtables
                .extend([9u16, 0, 2, 10, 18])
                .extend([1u16, first_type])
                .push(16u32)
                .extend([1u16, 1])
                .push(sub1_off);

            if first_type == 1 {
                buf = buf.extend([1u16, 8, 4, 10]).extend([1u16, 1, 1]);
            } else {
                buf = buf
                    .extend([1u16, 12, 4, 0, 1, 18])
                    .extend([1u16, 1, 1])
                    .extend([1u16, 2, 10]);
            }
            let buf = buf.extend([1u16, 8, 4, 20]).extend([1u16, 1, 2]);

            let roboto = include_bytes!("../test-data/fonts/Roboto-Regular.ttf");
            let mut builder = FontBuilder::new();
            builder.add_raw(Gpos::TAG, buf.to_vec());
            builder.copy_missing_tables(FontRef::new(roboto).unwrap());
            let data = builder.build();
            let font = FontRef::new(&data).unwrap();
            let plan = Plan::new(
                &IntSet::from([GlyphId::new(1), GlyphId::new(2)]),
                &IntSet::empty(),
                &font,
                crate::SubsetFlags::default(),
                &IntSet::empty(),
                &IntSet::all(),
                &IntSet::all(),
                &IntSet::empty(),
                &IntSet::empty(),
            );
            // Closure hit MAX_LOOKUP_VISIT_COUNT before visiting the Extension lookup,
            // so it stayed active in gpos_lookups without failing closure.
            assert!(!plan.layout_ops_exceeded.contains(Gpos::TAG));
            assert!(plan.gpos_lookups.contains_key(&(empty_count as u16)));

            subset_font(&font, &plan)
        };

        assert!(run(1).is_ok());
        assert!(matches!(
            run(2),
            Err(SubsetError::SubsetTableError(tag)) if tag == Gpos::TAG
        ));
    }
}
