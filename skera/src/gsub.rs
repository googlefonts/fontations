//! impl subset() for GSUB table
mod alternate_subst;
mod extended;
mod ligature_subst;
mod multiple_subst;
mod reverse_chain_single_subst;
mod single_subst;

use crate::FastHashMap;
use crate::{
    collect_features_with_retained_subs, collect_layout_name_ids, collect_variable_feature_indices,
    find_duplicate_features,
    layout::{subset_extension_subtables, OpsBudget, OpsWalk},
    offset::SerializeSubset,
    prune_features, remap_feature_indices, remap_indices,
    serialize::{SerializeErrorFlags, Serializer},
    LayoutClosure, NameIdClosure, Plan, PruneLangSysContext, Subset, SubsetError, SubsetFlags,
    SubsetLayoutContext, SubsetState, SubsetTable,
};
use read_fonts::{
    collections::IntSet,
    limits::MAX_OPS_EXCEEDED,
    tables::{
        gsub::{ExtensionSubstFormat1, ExtensionSubtable, Gsub, SubstitutionLookup},
        layout::{FeatureRecord, LookupFlag},
    },
    types::{Compatible, MajorMinor, Offset16, Offset32, Tag},
    FontRead, FontRef, ReadError, TopLevelTable,
};
use write_fonts::FontBuilder;

impl NameIdClosure for Gsub<'_> {
    //TODO: support instancing: collect from feature substitutes if exist
    fn collect_name_ids(&self, plan: &mut Plan) {
        let Ok(feature_list) = self.feature_list() else {
            return;
        };
        collect_layout_name_ids(
            self.offset_data(),
            &feature_list,
            self.feature_variations().and_then(Result::ok),
            Gsub::TAG,
            plan,
        );
    }
}

impl LayoutClosure for Gsub<'_> {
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
                    plan.layout_ops_exceeded.insert(Gsub::TAG);
                }
                return;
            }
        };
        // Glyphs outside the font must not make further lookups reachable.
        let num_glyphs = u32::try_from(plan.font_num_glyphs).unwrap_or(u32::MAX);
        if !plan
            .subset_flags
            .contains(SubsetFlags::SUBSET_FLAGS_NO_LAYOUT_CLOSURE)
        {
            match self.closure_glyphs_with_num_glyphs(
                &lookup_indices,
                &mut plan.glyphset_gsub,
                num_glyphs,
            ) {
                Ok(()) => {}
                // A closure that ran out of its budget (MAX_OPS_EXCEEDED, which is
                // MalformedData) or hit a malformed lookup stopped early. Subsetting
                // the table would walk it all again or accept malformed data, so the
                // table is not subset.
                Err(ReadError::MalformedData(_) | ReadError::InvalidFormat(_)) => {
                    plan.layout_ops_exceeded.insert(Gsub::TAG);
                    return;
                }
                Err(_) => return,
            }
        }
        match self.closure_lookups(&plan.glyphset_gsub, &mut lookup_indices) {
            Ok(()) => {}
            Err(ReadError::MalformedData(_) | ReadError::InvalidFormat(_)) => {
                plan.layout_ops_exceeded.insert(Gsub::TAG);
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
        budget.record(Gsub::TAG, plan);

        plan.gsub_lookups = remap_indices(lookup_indices);
        (plan.gsub_features, plan.gsub_features_w_duplicates) =
            remap_feature_indices(&feature_indices, &duplicate_feature_index_map);
        plan.gsub_script_langsys = script_langsys_map;
    }
}

impl Subset for Gsub<'_> {
    fn subset_with_state(
        &self,
        plan: &Plan,
        font: &FontRef,
        state: &mut SubsetState,
        s: &mut Serializer,
        _builder: &mut FontBuilder,
    ) -> Result<(), SubsetError> {
        subset_gsub(self, plan, font, state, s)
            .map_err(|_| SubsetError::SubsetTableError(Gsub::TAG))
    }
}

fn subset_gsub(
    gsub: &Gsub,
    plan: &Plan,
    font: &FontRef,
    state: &SubsetState,
    s: &mut Serializer,
) -> Result<(), SerializeErrorFlags> {
    // HarfBuzz fails to subset a table that its sanitizer rejects.
    if plan.layout_ops_exceeded.contains(Gsub::TAG) || gsub.version().major != 1 {
        return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
    }
    s.set_layout_walk(OpsWalk::new(gsub.offset_data()));
    if gsub.version() >= MajorMinor::new(1, 2) {
        return subset_extended_layout(gsub, plan, font, state, s);
    }
    let version_pos = s.embed(gsub.version())?;
    let mut c = SubsetLayoutContext::new(Gsub::TAG, gsub.offset_data());
    let script_list_offset_pos = s.embed(0_u16)?;
    let feature_list_offset_pos = s.embed(0_u16)?;
    let lookup_list_offset_pos = s.embed(0_u16)?;

    // Subset the lists in the same order as harfbuzz: lookup list, feature list, then
    // script list. Objects packed later are placed closer to the header, so this keeps
    // the small script and feature lists within reach of the header's 16-bit offsets
    // when the lookups are large.
    // ref: <https://github.com/harfbuzz/harfbuzz/blob/main/src/hb-ot-layout-gsubgpos.hh>
    if !gsub.lookup_list_offset().is_null() {
        let lookup_list = gsub
            .lookup_list()
            .map_err(|_| s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR))?;
        Offset16::serialize_subset(
            &lookup_list,
            s,
            plan,
            (state, font, &plan.gsub_lookups),
            lookup_list_offset_pos,
        )?;
    }

    let mut feature_records: &[FeatureRecord] = &[];
    if !gsub.feature_list_offset().is_null() {
        let feature_list = gsub
            .feature_list()
            .map_err(|_| s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR))?;
        feature_records = feature_list.feature_records();
        Offset16::serialize_subset(&feature_list, s, plan, &mut c, feature_list_offset_pos)?;
    }

    if !gsub.script_list_offset().is_null() {
        let script_list = gsub
            .script_list()
            .map_err(|_| s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR))?;

        Offset16::serialize_subset(&script_list, s, plan, &mut c, script_list_offset_pos)?;
    }

    if let Some(feature_variations) = gsub
        .feature_variations()
        .transpose()
        .map_err(|_| SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR)?
    {
        let snap = s.snapshot();
        let feature_vars_offset_pos = s.embed(0_u32)?;
        match Offset32::serialize_subset(
            &feature_variations,
            s,
            plan,
            (feature_records, &mut c),
            feature_vars_offset_pos,
        ) {
            Ok(()) => (),
            // downgrade table version if there are no FeatureVariations
            Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY) => {
                s.revert_snapshot(snap);
                s.copy_assign(version_pos, MajorMinor::VERSION_1_0);
            }
            Err(e) => return Err(e),
        }
    } else if gsub.version().compatible((1u16, 1u16)) {
        // If version 1.1 was written but no FeatureVariations exist, downgrade to 1.0
        s.copy_assign(version_pos, MajorMinor::VERSION_1_0);
    }

    Ok(())
}

crate::layout::header::subset_extended_layout!(Gsub, gsub_lookups);

impl<'a> SubsetTable<'a> for SubstitutionLookup<'_> {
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
            SubstitutionLookup::Single(inner) => inner.subtables().subset(plan, s, args)?,
            SubstitutionLookup::Multiple(inner) => inner.subtables().subset(plan, s, args)?,
            SubstitutionLookup::Alternate(inner) => inner.subtables().subset(plan, s, args)?,
            SubstitutionLookup::Ligature(inner) => inner.subtables().subset(plan, s, args)?,
            SubstitutionLookup::Contextual(inner) => inner.subtables().subset(plan, s, args)?,
            SubstitutionLookup::ChainContextual(inner) => {
                inner.subtables().subset(plan, s, args)?
            }
            SubstitutionLookup::Extension(inner) => {
                subset_extension_subtables(&inner.subtables(), plan, s, args)?
            }
            SubstitutionLookup::Reverse(inner) => inner.subtables().subset(plan, s, args)?,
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
            ExtensionSubtable::Multiple(inner) => inner.subset(plan, s, args),
            ExtensionSubtable::Alternate(inner) => inner.subset(plan, s, args),
            ExtensionSubtable::Ligature(inner) => inner.subset(plan, s, args),
            ExtensionSubtable::Contextual(inner) => inner.subset(plan, s, args),
            ExtensionSubtable::ChainContextual(inner) => inner.subset(plan, s, args),
            ExtensionSubtable::Reverse(inner) => inner.subset(plan, s, args),
        }
    }
}

impl<'a, T> SubsetTable<'a> for ExtensionSubstFormat1<'a, T>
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
        s.embed(self.subst_format())?;
        s.embed(self.extension_lookup_type())?;

        let offset_pos = s.embed(0_u32)?;
        let subtable = self
            .extension()
            .map_err(|_| s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR))?;

        Offset32::serialize_subset(&subtable, s, plan, args, offset_pos)
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::subset_font;
    use font_test_data::{bebuffer::BeBuffer, closure as test_data};
    use read_fonts::{
        tables::layout::FeatureParams,
        types::{GlyphId, NameId},
        FontRef, TableProvider,
    };

    /// GSUB has cv01 (index 1), size (2) and ss01 (3) features whose params
    /// use name IDs 300-305. A FeatureVariations record replaces each of them
    /// with an alternate whose params use name IDs 400-405.
    static FEATURE_PARAMS_VARIATIONS: &[u8] =
        include_bytes!("../test-data/fonts/FeatureParams-variations.ttf");

    #[test]
    fn test_nameid_closure_alternate_features() {
        let font = FontRef::new(FEATURE_PARAMS_VARIATIONS).unwrap();
        let gsub = font.gsub().unwrap();
        let mut plan = Plan::default();
        plan.gsub_features.extend([(1, 0), (2, 1), (3, 2)]);
        gsub.collect_name_ids(&mut plan);
        let expected: IntSet<NameId> = (300u16..=305).chain(400..=405).map(NameId::new).collect();
        assert_eq!(plan.name_ids, expected);
    }

    #[test]
    fn test_subset_alternate_feature_params() {
        let font = FontRef::new(FEATURE_PARAMS_VARIATIONS).unwrap();
        let layout_features = [b"cv01", b"ss01", b"size"]
            .map(Tag::new)
            .into_iter()
            .collect();
        // cv01 and ss01 are only retained if glyph 1, which their lookups
        // substitute, is.
        let plan = Plan::new(
            &[GlyphId::new(1)].into_iter().collect(),
            &IntSet::all(),
            &font,
            SubsetFlags::SUBSET_FLAGS_DEFAULT,
            &IntSet::empty(),
            &IntSet::all(),
            &layout_features,
            &(0u16..=6).map(NameId::new).collect(),
            &IntSet::all(),
        );
        assert!(plan.name_ids.contains(NameId::new(400)));

        // Alternate features keep their params, which are read with the tag
        // of the feature they replace.
        let output = subset_font(&font, &plan).unwrap();
        let output = FontRef::new(&output).unwrap();
        let gsub = output.gsub().unwrap();
        let feature_records = gsub.feature_list().unwrap().feature_records();
        let variations = gsub.feature_variations().unwrap().unwrap();
        let subs = variations.feature_variation_records()[0]
            .feature_table_substitution(variations.offset_data())
            .unwrap()
            .unwrap();
        let params: Vec<_> = subs
            .substitutions()
            .iter()
            .map(|rec| {
                let tag = feature_records[rec.feature_index() as usize].feature_tag();
                let feature = rec
                    .alternate_feature_with_tag(subs.offset_data(), tag)
                    .unwrap();
                let name_id = match feature.feature_params().unwrap().unwrap() {
                    FeatureParams::CharacterVariant(params) => params.feat_ui_label_name_id(),
                    FeatureParams::Size(params) => NameId::new(params.name_entry()),
                    FeatureParams::StylisticSet(params) => params.ui_name_id(),
                };
                (tag, name_id)
            })
            .collect();
        assert_eq!(
            params,
            [b"cv01", b"size", b"ss01"].map(|tag| (Tag::new(tag), NameId::new(400)))
        );
    }

    #[test]
    fn test_nameid_closure() {
        let mut plan = Plan::default();
        let font = FontRef::new(include_bytes!(
            "../test-data/fonts/NotoSansOriya-subset.ttf"
        ))
        .unwrap();
        let gsub = font.gsub().unwrap();
        gsub.collect_name_ids(&mut plan);
        assert!(plan.name_ids.is_empty());

        plan.gsub_features.insert(2, 1);
        gsub.collect_name_ids(&mut plan);
        assert_eq!(plan.name_ids.len(), 1);
        assert!(plan.name_ids.contains(NameId::new(257)));
    }

    #[test]
    fn test_prune_features_wo_variations() {
        let font = FontRef::new(test_data::CONTEXTUAL).unwrap();
        let gsub = font.gsub().unwrap();

        let mut lookup_indices = IntSet::empty();
        lookup_indices.extend(1_u16..=3_u16);

        let mut feature_indices = IntSet::empty();
        feature_indices.extend(0_u16..=1_u16);

        // only feature indexed at 1 intersect with lookup_indices
        let retained_features = gsub.prune_features(
            &lookup_indices,
            feature_indices,
            &mut OpsBudget::new(gsub.offset_data()),
        );
        assert_eq!(retained_features.len(), 1);
        assert!(retained_features.contains(1));
    }

    #[test]
    fn test_prune_features_w_variations() {
        let font = FontRef::new(test_data::VARIATIONS_CLOSURE).unwrap();
        let gsub = font.gsub().unwrap();

        let mut lookup_indices = IntSet::empty();
        lookup_indices.insert(1_u16);

        let mut feature_indices = IntSet::empty();
        feature_indices.extend(0_u16..=1_u16);

        // feature indexed at 0 has an alternate version that intersects lookup indexed at 1
        let retained_features = gsub.prune_features(
            &lookup_indices,
            feature_indices,
            &mut OpsBudget::new(gsub.offset_data()),
        );
        assert_eq!(retained_features.len(), 1);
        assert!(retained_features.contains(0));
    }

    // HarfBuzz fails to subset a GSUB that its sanitizer rejects for sharing more data than
    // 64 times the table's size. Such a table must not be subset to one without layout.
    #[test]
    fn test_gsub_over_ops_budget_fails_to_subset() {
        // The default LangSys lists 400 liga features that share one Feature with lookups
        // `0..400`; `padding` unused bytes come before the FeatureList.
        let subset = |padding: u16| {
            let mut buf = BeBuffer::new()
                .extend([1u16, 0, 10, 828 + padding, 0])
                .push(1u16)
                .push(Tag::new(b"DFLT"))
                .extend([8u16, 4, 0])
                .extend([0u16, 0xFFFF, 400])
                .extend(0..400u16)
                .extend(std::iter::repeat_n(0u8, usize::from(padding)))
                .push(400u16);
            for _ in 0..400 {
                buf = buf.push(Tag::new(b"liga")).push(2402u16);
            }
            buf = buf.extend([0u16, 400]).extend(0..400u16);

            let mut builder = FontBuilder::new();
            builder.add_raw(Gsub::TAG, buf.to_vec());
            let data = builder.build();
            let font = FontRef::new(&data).unwrap();
            let mut plan = Plan {
                layout_scripts: IntSet::all(),
                layout_features: IntSet::all(),
                ..Default::default()
            };
            font.gsub()
                .unwrap()
                .closure_glyphs_lookups_features(&mut plan);
            (
                plan.layout_ops_exceeded.contains(Gsub::TAG),
                subset_font(&font, &plan),
            )
        };

        // 400 reads of the 804 byte Feature are within 64 times 5534 bytes
        let (ops_exceeded, output) = subset(1500);
        assert!(!ops_exceeded);
        assert!(output.is_ok());

        // but not within 64 times 4034 bytes
        let (ops_exceeded, output) = subset(0);
        assert!(ops_exceeded);
        assert!(matches!(
            output,
            Err(SubsetError::SubsetTableError(tag)) if tag == Gsub::TAG
        ));
    }

    // HarfBuzz stops a glyph closure that walks more than its budget. The closure is then
    // incomplete, so such a table must not be subset.
    #[test]
    fn test_gsub_over_closure_budget_fails_to_subset() {
        // The liga feature has one lookup, whose `subtables` subtable offsets all point to
        // one SingleSubst that maps each of the glyphs `1..=glyphs` to glyph `glyphs + 1`.
        let subset = |subtables: u16, glyphs: u16| {
            let subtable_len = 6 + 2 * glyphs;
            let buf = BeBuffer::new()
                .extend([1u16, 0, 10, 30, 44])
                .push(1u16)
                .push(Tag::new(b"DFLT"))
                .extend([8u16, 4, 0])
                .extend([0u16, 0xFFFF, 1, 0])
                .push(1u16)
                .push(Tag::new(b"liga"))
                .extend([8u16, 0, 1, 0])
                .extend([1u16, 4])
                .extend([1u16, 0, subtables])
                .extend(std::iter::repeat_n(
                    6 + 2 * subtables,
                    usize::from(subtables),
                ))
                .extend([2u16, subtable_len, glyphs])
                .extend(std::iter::repeat_n(glyphs + 1, usize::from(glyphs)))
                .extend([1u16, glyphs])
                .extend(1..=glyphs);

            let mut builder = FontBuilder::new();
            builder.add_raw(Gsub::TAG, buf.to_vec());
            let data = builder.build();
            let font = FontRef::new(&data).unwrap();
            let mut plan = Plan {
                layout_scripts: IntSet::all(),
                layout_features: IntSet::all(),
                glyphset_gsub: IntSet::from([GlyphId::new(1)]),
                ..Default::default()
            };
            font.gsub()
                .unwrap()
                .closure_glyphs_lookups_features(&mut plan);
            (
                plan.layout_ops_exceeded.contains(Gsub::TAG),
                subset_font(&font, &plan),
            )
        };

        // 100 visits of the 100 glyph subtable are within the budget
        let (ops_exceeded, output) = subset(100, 100);
        assert!(!ops_exceeded);
        assert!(output.is_ok());

        // but 16000 visits of the 32000 glyph subtable are not
        let (ops_exceeded, output) = subset(16000, 32000);
        assert!(ops_exceeded);
        assert!(matches!(
            output,
            Err(SubsetError::SubsetTableError(tag)) if tag == Gsub::TAG
        ));
    }

    // Any number of offsets can lead to one lookup or subtable. Like HarfBuzz's sanitizer, a
    // walk of the lookups reads at most 64 times the table's size, and visits fewer than
    // 16384 subtables.
    #[test]
    fn test_gsub_lookups_over_ops_budget_fail_to_subset() {
        // The liga feature lists `count` lookups: `count` LookupList offsets lead to one
        // lookup, whose `count` subtable offsets lead to one SingleSubst of glyph 1.
        // `padding` unused bytes come before the ScriptList.
        let subsets = |count: u16, padding: u16| {
            let lookup_list = 42 + padding + 2 * count;
            let buf = BeBuffer::new()
                .extend([1u16, 0, 10 + padding, 30 + padding, lookup_list])
                .extend(std::iter::repeat_n(0u8, usize::from(padding)))
                .push(1u16)
                .push(Tag::new(b"DFLT"))
                .extend([8u16, 4, 0])
                .extend([0u16, 0xFFFF, 1, 0])
                .push(1u16)
                .push(Tag::new(b"liga"))
                .extend([8u16, 0, count])
                .extend(0..count)
                .push(count)
                .extend(std::iter::repeat_n(2 + 2 * count, usize::from(count)))
                .extend([1u16, 0, count])
                .extend(std::iter::repeat_n(6 + 2 * count, usize::from(count)))
                .extend([1u16, 6, 1])
                .extend([1u16, 1, 1]);

            let mut builder = FontBuilder::new();
            builder.add_raw(Gsub::TAG, buf.to_vec());
            let data = builder.build();
            let font = FontRef::new(&data).unwrap();
            let mut plan = Plan {
                layout_scripts: IntSet::all(),
                layout_features: IntSet::all(),
                glyphset_gsub: IntSet::from([GlyphId::new(1)]),
                ..Default::default()
            };
            font.gsub()
                .unwrap()
                .closure_glyphs_lookups_features(&mut plan);
            subset_font(&font, &plan).is_ok()
        };

        // subsetting 900 times the 12 byte subtable is within the 16384 bytes that a walk
        // of any table may read
        assert!(subsets(30, 0));
        // 2500 times is not within 64 times the 362 bytes of the table either
        assert!(!subsets(50, 0));

        // in a table whose walks may read more, 127 lookups of 127 subtables are within
        // the subtable limit, 128 of 128 are not
        assert!(subsets(127, 2800));
        assert!(!subsets(128, 2800));
    }

    // Any number of script records can lead to one Script, and any number of its records
    // to one LangSys. Pruning the language systems reads each of them for every record, so
    // like HarfBuzz's sanitizer it reads at most 64 times the table's size.
    #[test]
    fn test_gsub_langsys_over_ops_budget_fails_to_subset() {
        // `scripts` script records share one Script, whose 100 LangSys records all lead
        // to its default LangSys.
        let subset = |scripts: u16| {
            let feature_list = 624 + 6 * scripts;
            let mut buf = BeBuffer::new()
                .extend([1u16, 0, 10, feature_list, feature_list + 14])
                .push(scripts);
            for _ in 0..scripts {
                buf = buf.push(Tag::new(b"latn")).push(2 + 6 * scripts);
            }
            buf = buf.extend([604u16, 100]);
            for _ in 0..100 {
                buf = buf.push(Tag::new(b"ENG ")).push(604u16);
            }
            let buf = buf
                .extend([0u16, 0xFFFF, 1, 0])
                .push(1u16)
                .push(Tag::new(b"liga"))
                .extend([8u16, 0, 1, 0])
                .extend([1u16, 4])
                .extend([1u16, 0, 1, 8])
                .extend([1u16, 6, 1])
                .extend([1u16, 1, 1]);

            let mut builder = FontBuilder::new();
            builder.add_raw(Gsub::TAG, buf.to_vec());
            let data = builder.build();
            let font = FontRef::new(&data).unwrap();
            let mut plan = Plan {
                layout_scripts: IntSet::all(),
                layout_features: IntSet::all(),
                glyphset_gsub: IntSet::from([GlyphId::new(1)]),
                ..Default::default()
            };
            font.gsub()
                .unwrap()
                .closure_glyphs_lookups_features(&mut plan);
            (
                plan.layout_ops_exceeded.contains(Gsub::TAG),
                plan.gsub_script_langsys.is_empty(),
                subset_font(&font, &plan),
            )
        };

        // 30 reads of the 604 byte Script and its 101 LangSys of 8 bytes are within 64
        // times 842 bytes, and no LangSys is kept that equals the default
        let (ops_exceeded, langsys_pruned, output) = subset(30);
        assert!(!ops_exceeded);
        assert!(langsys_pruned);
        assert!(output.is_ok());

        // but 60 reads are not within 64 times 1022 bytes
        let (ops_exceeded, _, output) = subset(60);
        assert!(ops_exceeded);
        assert!(matches!(
            output,
            Err(SubsetError::SubsetTableError(tag)) if tag == Gsub::TAG
        ));
    }

    // Per the OpenType spec, all Extension subtables in a GSUB lookup must share
    // the same extensionLookupType.
    #[test]
    fn test_gsub_mixed_extension_lookup_fails_to_subset() {
        let subset = |second_type: u16| {
            let mut buf = BeBuffer::new()
                .extend([1u16, 0, 10, 30, 44])
                .push(1u16)
                .push(Tag::new(b"DFLT"))
                .extend([8u16, 4, 0])
                .extend([0u16, 0xFFFF, 1, 0])
                .push(1u16)
                .push(Tag::new(b"liga"))
                .extend([8u16, 0, 1, 0])
                .extend([1u16, 4])
                // ExtensionSubst lookup with 2 subtables at +10 and +18
                .extend([7u16, 0, 2, 10, 18])
                // ext0 -> SingleSubstFormat1 at Lookup+26
                .extend([1u16, 1])
                .push(16u32)
                // ext1 -> subtable1 at Lookup+38
                .extend([1u16, second_type])
                .push(20u32)
                // subtable0: SingleSubstFormat1 (6 bytes) + CoverageFormat1 (6 bytes)
                .extend([1u16, 6, 1])
                .extend([1u16, 1, 1]);

            if second_type == 1 {
                // SingleSubstFormat1 (6 bytes) + CoverageFormat1 (6 bytes)
                buf = buf.extend([1u16, 6, 1]).extend([1u16, 1, 2]);
            } else {
                // MultipleSubstFormat1 (8 bytes) + CoverageFormat1 (6 bytes) + Sequence (6 bytes)
                buf = buf
                    .extend([1u16, 8, 1, 14])
                    .extend([1u16, 1, 2])
                    .extend([2u16, 1, 2]);
            }

            let mut builder = FontBuilder::new();
            builder.add_raw(Gsub::TAG, buf.to_vec());
            let data = builder.build();
            let font = FontRef::new(&data).unwrap();
            let mut plan = Plan {
                layout_scripts: IntSet::all(),
                layout_features: IntSet::all(),
                glyphset_gsub: IntSet::from([GlyphId::new(1), GlyphId::new(2)]),
                ..Default::default()
            };
            font.gsub()
                .unwrap()
                .closure_glyphs_lookups_features(&mut plan);
            subset_font(&font, &plan)
        };

        assert!(subset(1).is_ok());
        assert!(matches!(
            subset(2),
            Err(SubsetError::SubsetTableError(tag)) if tag == Gsub::TAG
        ));
    }

    // Even when closure stops at MAX_LOOKUP_VISIT_COUNT (and glyph closure is
    // disabled) before reaching a mixed Extension lookup,
    // SubstitutionLookup::subset still rejects it.
    #[test]
    fn test_gsub_mixed_extension_lookup_past_visit_limit_fails_to_subset() {
        use read_fonts::limits::MAX_LOOKUP_VISIT_COUNT;

        let run = |second_type: u16| {
            let empty_count = MAX_LOOKUP_VISIT_COUNT as usize + 1;
            let lookup_count = (empty_count + 1) as u16;
            let lookup_list_off = (46 + 8 + 4 + lookup_count as usize * 2) as u32;
            let empty_lookup_off = (2 + lookup_count as usize * 4) as u32;
            let ext_lookup_off = empty_lookup_off + 6;

            let mut buf = BeBuffer::new()
                // GSUB v1.2 header (26 bytes): legacy ScriptList/FeatureList, wide LookupList2.
                .extend([1u16, 2, 26, 46, 0])
                .extend([0u32, 0, 0, lookup_list_off])
                // ScriptList at 26 (20 bytes)
                .push(1u16)
                .push(Tag::new(b"DFLT"))
                .extend([8u16, 4, 0, 0, 0xFFFF, 1, 0])
                // FeatureList at 46: 1 feature referencing all lookup_count lookups
                .push(1u16)
                .push(Tag::new(b"liga"))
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
                // Empty SingleSubst lookup (6 bytes)
                .extend([1u16, 0, 0])
                // ExtensionSubst lookup with 2 subtables
                .extend([7u16, 0, 2, 10, 18])
                .extend([1u16, 1])
                .push(16u32)
                .extend([1u16, second_type])
                .push(20u32)
                .extend([1u16, 6, 1])
                .extend([1u16, 1, 1]);

            if second_type == 1 {
                buf = buf.extend([1u16, 6, 1]).extend([1u16, 1, 2]);
            } else {
                buf = buf
                    .extend([1u16, 8, 1, 14])
                    .extend([1u16, 1, 2])
                    .extend([2u16, 1, 2]);
            }

            let mut builder = FontBuilder::new();
            builder.add_raw(Gsub::TAG, buf.to_vec());
            let data = builder.build();
            let font = FontRef::new(&data).unwrap();
            let mut plan = Plan {
                subset_flags: SubsetFlags::SUBSET_FLAGS_NO_LAYOUT_CLOSURE,
                layout_scripts: IntSet::all(),
                layout_features: IntSet::all(),
                glyphset_gsub: IntSet::from([GlyphId::new(1), GlyphId::new(2)]),
                glyph_map_gsub: crate::GsubGlyphMap::Flat(vec![
                    GlyphId::new(0),
                    GlyphId::new(1),
                    GlyphId::new(2),
                ]),
                ..Default::default()
            };
            font.gsub()
                .unwrap()
                .closure_glyphs_lookups_features(&mut plan);
            assert!(!plan.layout_ops_exceeded.contains(Gsub::TAG));
            assert!(plan.gsub_lookups.contains_key(&(empty_count as u16)));

            subset_font(&font, &plan)
        };

        assert!(run(1).is_ok());
        assert!(matches!(
            run(2),
            Err(SubsetError::SubsetTableError(tag)) if tag == Gsub::TAG
        ));
    }
}
