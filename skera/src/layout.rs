//! impl subset() for layout common tables

mod classdef;
pub(crate) use classdef::{select_class_def_format_and_size, CLASSDEF_EMPTY_SIZE};
mod condition;
pub(crate) use condition::collect_feature_variation_condition_indices;
use condition::condition_ops_budget;
mod count_ops;
mod extended;
pub(crate) mod header;
pub(crate) use count_ops::{count_gdef_ops, count_math_ops, CountOps};
#[cfg(test)]
mod lookup_list_tests;
mod lookup_variations;

use std::{
    cmp::Ordering,
    hash::{BuildHasher, Hash, Hasher},
    mem,
};

use foldhash::fast::FixedState;

use crate::FastHashMap;
use crate::{
    offset::SerializeSubset,
    offset_array::SubsetOffsetArray,
    serialize::{OffsetWhence, SerializeErrorFlags, SerializeResultEmpty, Serializer},
    CollectVariationIndices, CollectVariationIndicesContext, NameIdClosure, Plan, Serialize,
    SubsetState, SubsetTable, INVALID_GID,
};
use read_fonts::{
    collections::IntSet,
    tables::{
        gsub::Gsub,
        layout::{
            CharacterVariantParams, ClassDef, ClassDefFormat1, ClassDefFormat2, ClassDefFormat3,
            ClassDefFormat4, Condition, ConditionFormat1, ConditionSet, CoverageFormat1,
            CoverageFormat2, CoverageFormat3, CoverageFormat4, CoverageTable, DeltaFormat, Device,
            DeviceOrVariationIndex, Feature, FeatureList, FeatureParams, FeatureRecord,
            FeatureTableSubstitution, FeatureTableSubstitutionRecord, FeatureVariationRecord,
            FeatureVariations, Intersect, LangSys, LangSysRecord, LookupList, LookupList2,
            RangeRecord, Script, ScriptList, ScriptRecord, VariationIndex,
        },
        variations::NO_VARIATION_INDEX,
    },
    types::{FixedSize, GlyphId24, Offset16, Offset32, Tag, Uint24},
    types::{GlyphId, NameId},
    ArrayOfOffsets, FontData, FontRead, FontRef, MinByteRange, ReadError, TopLevelTable,
};

use read_fonts::limits::{
    max_ops, MAX_FEATURE_INDICES, MAX_LANGSYS, MAX_LANGSYS_FEATURE_COUNT, MAX_LOOKUP_SUBTABLES,
    MAX_LOOKUP_VISIT_COUNT, MAX_OPS_EXCEEDED, MAX_SCRIPTS,
};

/// Limits the bytes each walk may read from the tables below a GSUB or GPOS
/// table.
///
/// Offsets may share or overlap their targets, so what a table reaches is not
/// bounded by its size. A target counts once for every offset that leads to
/// it, as it does when HarfBuzz sanitizes a layout table, and every walk may
/// read as much as HarfBuzz's sanitizer may read of the whole table. For
/// well-formed tables, the walks read no more than the sanitizer does, so they
/// run out of budget only on tables that HarfBuzz rejects as well.
/// ref: <https://github.com/harfbuzz/harfbuzz/blob/75d8ac5d2313842550174eaab0cbaf653c8f2f77/src/hb-sanitize.hh#L110>
pub(crate) struct OpsBudget {
    table_len: usize,
    max_ops: usize,
    exceeded: bool,
}

impl OpsBudget {
    /// A budget for walks below a GSUB or GPOS table, given the data of the
    /// whole table.
    pub(crate) fn new(table_data: FontData) -> Self {
        Self {
            table_len: table_data.len(),
            max_ops: max_ops(table_data.len()),
            exceeded: false,
        }
    }

    /// Starts a walk, which may read up to the whole budget.
    pub(crate) fn walk(&mut self) -> OpsWalk<'_> {
        OpsWalk {
            table_len: self.table_len,
            ops_left: self.max_ops,
            subtables_left: MAX_LOOKUP_SUBTABLES - 1,
            ran_out: false,
            exceeded: Some(&mut self.exceeded),
        }
    }

    /// Records in `plan` if a walk of the `table_tag` table ran out of budget,
    /// which makes subsetting that table fail: HarfBuzz doesn't subset a table
    /// that its sanitizer rejects either.
    pub(crate) fn record(&self, table_tag: Tag, plan: &mut Plan) {
        if self.exceeded {
            plan.layout_ops_exceeded.insert(table_tag);
        }
    }
}

/// What one walk may still read of its [`OpsBudget`].
pub(crate) struct OpsWalk<'a> {
    table_len: usize,
    ops_left: usize,
    subtables_left: usize,
    ran_out: bool,
    exceeded: Option<&'a mut bool>,
}

impl OpsWalk<'static> {
    /// The walk that subsets a GSUB, GPOS, BASE, CBLC or COLR table, given the
    /// data of the whole table. It may read as much as the walks of an
    /// [`OpsBudget`], and makes the table fail to subset by itself.
    pub(crate) fn new(table_data: FontData) -> Self {
        Self {
            table_len: table_data.len(),
            ops_left: max_ops(table_data.len()),
            subtables_left: MAX_LOOKUP_SUBTABLES - 1,
            ran_out: false,
            exceeded: None,
        }
    }
}

/// A walk that may read anything, for tables that aren't counted.
impl Default for OpsWalk<'_> {
    fn default() -> Self {
        Self {
            table_len: usize::MAX,
            ops_left: usize::MAX,
            subtables_left: usize::MAX,
            ran_out: false,
            exceeded: None,
        }
    }
}

impl OpsWalk<'_> {
    /// Counts `len` bytes that are about to be read; false once the budget is spent.
    pub(crate) fn charge(&mut self, len: usize) -> bool {
        let within_budget = len <= self.ops_left;
        self.ops_left = self.ops_left.saturating_sub(len);
        self.record(within_budget)
    }

    /// Counts a table that is about to be read; false once the budget is spent.
    ///
    /// A table whose declared length runs past the data has empty
    /// `min_table_bytes()`, but the arrays of it that do fit are still read.
    /// It counts as its declared length, up to the length of the whole table
    /// that the budget is for, which is the most that can be read of it.
    pub(crate) fn visit<'a>(&mut self, table: &impl MinByteRange<'a>) -> bool {
        self.charge(table.min_byte_range().len().min(self.table_len))
    }

    /// Records that the walk ran out of a budget it doesn't hold itself, such
    /// as the operations of the layout conditions it reaches.
    pub(crate) fn exceed(&mut self) {
        self.ops_left = 0;
        self.record(false);
    }

    /// Counts the subtables of a lookup that is about to be read; false once
    /// the lookups have as many subtables as HarfBuzz's sanitizer rejects.
    /// ref: <https://github.com/harfbuzz/harfbuzz/blob/136b04439/src/hb-ot-layout-common.hh#L1425-L1426>
    pub(crate) fn visit_subtables(&mut self, count: usize) -> bool {
        let within_limit = count <= self.subtables_left;
        self.subtables_left = self.subtables_left.saturating_sub(count);
        self.record(within_limit)
    }

    /// Whether `table` intersects `glyphs`, counting what that reads. Running
    /// out of budget is an error, as any other reason for not knowing.
    pub(crate) fn intersects(
        &mut self,
        table: &impl Intersect,
        glyphs: &IntSet<GlyphId>,
    ) -> Result<bool, ReadError> {
        let intersects = table.intersects(glyphs, &mut self.ops_left);
        self.record(intersects != Err(MAX_OPS_EXCEEDED));
        intersects
    }

    /// Whether the walk has run out of budget.
    pub(crate) fn ran_out(&self) -> bool {
        self.ran_out
    }

    fn record(&mut self, within_budget: bool) -> bool {
        self.ran_out |= !within_budget;
        if let Some(exceeded) = self.exceeded.as_deref_mut() {
            *exceeded |= !within_budget;
        }
        within_budget
    }
}

// ref: <https://github.com/harfbuzz/harfbuzz/blob/a69b43c1fd86f43d66f6d84e087d79a5b1e0cf04/src/hb-ot-layout-common.hh#L663-L674>
fn collect_character_variant_name_ids(
    params: &CharacterVariantParams<'_>,
    name_ids: &mut IntSet<NameId>,
) {
    if params.min_table_bytes().is_empty() {
        return;
    }
    // A zero name ID means there is no such name.
    for name_id in [
        params.feat_ui_label_name_id(),
        params.feat_ui_tooltip_text_name_id(),
        params.sample_text_name_id(),
    ] {
        if name_id != NameId::COPYRIGHT_NOTICE {
            name_ids.insert(name_id);
        }
    }

    let first_name_id = params.first_param_ui_label_name_id();
    let num_named_params = params.num_named_parameters();
    if first_name_id == NameId::COPYRIGHT_NOTICE
        || num_named_params == 0
        || num_named_params >= 0x7FFF
    {
        return;
    }

    // Name IDs past 0xFFFF don't exist, so clamp the range rather than let it
    // wrap around.
    let last_name_id =
        (first_name_id.to_u16() as u32 + num_named_params as u32 - 1).min(u16::MAX as u32) as u16;
    name_ids.insert_range(first_name_id..=NameId::new(last_name_id));
}

impl NameIdClosure for CharacterVariantParams<'_> {
    fn collect_name_ids(&self, plan: &mut Plan) {
        collect_character_variant_name_ids(self, &mut plan.name_ids);
    }
}

fn collect_feature_name_ids(
    feature: &Feature,
    table_head: usize,
    visited_params: &mut IntSet<u32>,
    name_ids: &mut IntSet<NameId>,
) {
    let Some(Ok(feature_params)) = feature.feature_params() else {
        return;
    };
    match feature_params {
        FeatureParams::StylisticSet(table) => {
            name_ids.insert(table.ui_name_id());
        }
        FeatureParams::Size(table) => {
            name_ids.insert(NameId::new(table.name_entry()));
        }
        // An alternate or shared feature counts for as little as its 4 bytes,
        // but its CharacterVariantParams may name a range of up to 32766 IDs.
        // Adding that range on every visit is far more work than the walk
        // counts, so add it once per params table offset. The params are told
        // apart by where they are, not by the feature that leads to them: any
        // cvXX feature may share them, while ssXX/size interpretations of the
        // same bytes are still collected above.
        FeatureParams::CharacterVariant(params) => {
            let params_head = params.offset_data().as_bytes().as_ptr() as usize;
            if params_head
                .checked_sub(table_head)
                .and_then(|off| u32::try_from(off).ok())
                .is_none_or(|off| visited_params.insert(off))
            {
                collect_character_variant_name_ids(&params, name_ids);
            }
        }
    }
}

/// Collect the name IDs referenced by the FeatureParams of retained features in
/// a GSUB or GPOS table's FeatureList and FeatureVariations.
pub(crate) fn collect_layout_name_ids(
    table_data: FontData,
    feature_list: &FeatureList,
    feature_variations: Option<FeatureVariations>,
    table_tag: Tag,
    plan: &mut Plan,
) {
    let feature_index_map = if table_tag == Gsub::TAG {
        &plan.gsub_features
    } else {
        &plan.gpos_features
    };
    let name_ids = &mut plan.name_ids;
    let table_head = table_data.as_bytes().as_ptr() as usize;
    let mut visited_params = IntSet::<u32>::empty();
    let feature_records = feature_list.feature_records();
    let feature_count = feature_list.feature_count();

    for (feature_record, i) in feature_records.iter().zip(0..feature_count) {
        if !feature_index_map.contains_key(&i) {
            continue;
        }
        let Ok(feature) = feature_record.feature(feature_list.offset_data()) else {
            continue;
        };
        collect_feature_name_ids(&feature, table_head, &mut visited_params, name_ids);
    }

    if let Some(feature_variations) = feature_variations {
        let mut budget = OpsBudget::new(table_data);
        collect_feature_variations_name_ids(
            &feature_variations,
            feature_records,
            feature_index_map,
            table_head,
            &mut visited_params,
            name_ids,
            &mut budget,
        );
        budget.record(table_tag, plan);
    }
}

/// Collect the name IDs referenced by the FeatureParams of the alternate
/// features that replace a retained feature.
///
/// `feature_records` are the FeatureRecords of the table's FeatureList.
// ref: <https://github.com/harfbuzz/harfbuzz/blob/a69b43c1fd86f43d66f6d84e087d79a5b1e0cf04/src/hb-ot-layout-common.hh#L6046-L6058>
// ref: <https://github.com/harfbuzz/harfbuzz/blob/a69b43c1fd86f43d66f6d84e087d79a5b1e0cf04/src/hb-ot-layout-common.hh#L5456-L5464>
fn collect_feature_variations_name_ids(
    feature_variations: &FeatureVariations,
    feature_records: &[FeatureRecord],
    feature_index_map: &FastHashMap<u16, u16>,
    table_head: usize,
    visited_params: &mut IntSet<u32>,
    name_ids: &mut IntSet<NameId>,
    budget: &mut OpsBudget,
) {
    let font_data = feature_variations.offset_data();
    let mut ops = budget.walk();
    for subs in feature_variations
        .feature_variation_records()
        .iter()
        .filter_map(|rec| rec.feature_table_substitution(font_data)?.ok())
    {
        if !ops.visit(&subs) {
            return;
        }
        for rec in subs.substitutions() {
            let feature_index = rec.feature_index();
            if rec.alternate_feature_offset().is_null()
                || !feature_index_map.contains_key(&feature_index)
            {
                continue;
            }
            // An alternate feature's FeatureParams are read with the tag of the
            // feature it replaces.
            let Some(record) = feature_records.get(feature_index as usize) else {
                continue;
            };
            if let Ok(alternate) =
                rec.alternate_feature_with_tag(subs.offset_data(), record.feature_tag())
            {
                if !ops.visit(&alternate) {
                    return;
                }
                collect_feature_name_ids(&alternate, table_head, visited_params, name_ids);
            }
        }
    }
}

impl<'a> SubsetTable<'a> for DeviceOrVariationIndex<'a> {
    type ArgsForSubset = &'a FastHashMap<u32, (u32, i32)>;
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        args: &FastHashMap<u32, (u32, i32)>,
    ) -> Result<(), SerializeErrorFlags> {
        match self {
            Self::Device(item) => item.subset(plan, s, ()),
            Self::VariationIndex(item) => item.subset(plan, s, args),
        }
    }
}

impl SubsetTable<'_> for Device<'_> {
    type ArgsForSubset = ();
    type Output = ();
    fn subset(
        &self,
        _plan: &Plan,
        s: &mut Serializer,
        _args: (),
    ) -> Result<(), SerializeErrorFlags> {
        // Device tables are not counted along with the offsets that lead to them, so
        // any number of offsets can share one that is many times their size.
        let bytes = self.min_table_bytes();
        s.check_ops(bytes.len())?;
        s.embed_bytes(bytes).map(|_| ())
    }
}

pub(crate) fn variation_index(index: &VariationIndex<'_>) -> u32 {
    ((index.delta_set_outer_index() as u32) << 16) | index.delta_set_inner_index() as u32
}

impl<'a> SubsetTable<'a> for VariationIndex<'a> {
    type ArgsForSubset = &'a FastHashMap<u32, (u32, i32)>;
    type Output = ();

    fn subset(
        &self,
        _plan: &Plan,
        s: &mut Serializer,
        args: &FastHashMap<u32, (u32, i32)>,
    ) -> Result<(), SerializeErrorFlags> {
        let var_idx = variation_index(self);
        if var_idx == NO_VARIATION_INDEX {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        let Some((new_idx, _)) = args.get(&var_idx) else {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        };
        if *new_idx == NO_VARIATION_INDEX {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }

        s.embed(*new_idx)?;
        s.embed(self.delta_format()).map(|_| ())
    }
}

impl CollectVariationIndices for DeviceOrVariationIndex<'_> {
    fn collect_variation_indices(&self, c: &mut CollectVariationIndicesContext) {
        match self {
            Self::Device(_item) => (),
            Self::VariationIndex(item) => item.collect_variation_indices(c),
        }
    }
}

impl CollectVariationIndices for VariationIndex<'_> {
    fn collect_variation_indices(&self, c: &mut CollectVariationIndicesContext) {
        if self.delta_format() == DeltaFormat::VariationIndex {
            let var_idx = variation_index(self);
            c.insert(var_idx);
        }
    }
}

pub(crate) type ClassMap = FastHashMap<u32, u32>;

pub(crate) struct ClassDefSubsetStruct<'a> {
    pub(crate) remap_class: bool,
    pub(crate) keep_empty_table: bool,
    pub(crate) use_class_zero: bool,
    pub(crate) glyph_filter: Option<&'a CoverageTable<'a>>,
}

impl<'a> SubsetTable<'a> for CoverageTable<'a> {
    type ArgsForSubset = ();
    type Output = ();
    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        args: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        match self {
            CoverageTable::Format1(sub) => sub.subset(plan, s, args),
            CoverageTable::Format2(sub) => sub.subset(plan, s, args),
            Self::Format3(_) | Self::Format4(_) => extended::subset_coverage(self, plan, s),
        }
    }
}

impl<'a> SubsetTable<'a> for CoverageFormat1<'a> {
    type ArgsForSubset = ();
    type Output = ();
    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        _args: Self::ArgsForSubset,
    ) -> Result<Self::Output, SerializeErrorFlags> {
        let glyph_count = (self.glyph_count() as usize).min(plan.font_num_glyphs);
        // The glyphs are walked once for every offset that leads to this table,
        // and a range of them takes a few bytes.
        // ref: <https://github.com/harfbuzz/harfbuzz/blob/136b04439/src/OT/Layout/Common/Coverage.hh#L208-L210>
        s.check_ops(glyph_count)?;
        let Some(glyph_array) = self.glyph_array().get(0..glyph_count) else {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR);
        };

        let num_bits = 16 - (glyph_count as u16).leading_zeros() as usize;
        // if/else branches return the same result, it's just an optimization that
        // we pick the faster approach depending on the number of glyphs
        let retained_glyphs: Vec<GlyphId> =
            if glyph_count > (plan.glyphset_gsub.len() as usize) * num_bits {
                plan.glyphset_gsub
                    .iter()
                    .filter_map(|old_gid| {
                        glyph_array
                            .binary_search_by(|g| g.get().to_u32().cmp(&old_gid.to_u32()))
                            .ok()
                            .and_then(|_| map_gsub_glyph(&plan.glyph_map_gsub, old_gid))
                    })
                    .collect()
            } else {
                glyph_array
                    .iter()
                    .filter_map(|g| map_gsub_glyph(&plan.glyph_map_gsub, GlyphId::from(g.get())))
                    .collect()
            };

        if retained_glyphs.is_empty() {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        CoverageTable::serialize(s, &retained_glyphs)
    }
}

impl<'a> SubsetTable<'a> for CoverageFormat2<'a> {
    type ArgsForSubset = ();
    type Output = ();
    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        _args: Self::ArgsForSubset,
    ) -> Result<Self::Output, SerializeErrorFlags> {
        // Ranges that overlap hold more glyphs than the font has. HarfBuzz takes
        // no more than that many, so neither walk below may cost more than that.
        let population = self.population().min(plan.font_num_glyphs);
        // The glyphs are walked once for every offset that leads to this table,
        // and a range of them takes a few bytes.
        // ref: <https://github.com/harfbuzz/harfbuzz/blob/136b04439/src/OT/Layout/Common/Coverage.hh#L208-L210>
        s.check_ops(population)?;
        let range_count = self.range_count();
        if range_count as usize > plan.font_num_glyphs {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
        }
        let num_bits = 16 - range_count.leading_zeros() as usize;
        // if/else branches return the same result, it's just an optimization that
        // we pick the faster approach depending on the number of glyphs
        let retained_glyphs: Vec<GlyphId> =
            if population > (plan.glyphset_gsub.len() as usize) * num_bits {
                let range_records = self.range_records();
                plan.glyphset_gsub
                    .iter()
                    .filter_map(|g| {
                        range_records
                            .binary_search_by(|rec| {
                                if rec.end_glyph_id().to_u32() < g.to_u32() {
                                    Ordering::Less
                                } else if rec.start_glyph_id().to_u32() > g.to_u32() {
                                    Ordering::Greater
                                } else {
                                    Ordering::Equal
                                }
                            })
                            .ok()
                            .and_then(|_| map_gsub_glyph(&plan.glyph_map_gsub, g))
                    })
                    .collect()
            } else {
                let mut retained = Vec::new();
                let mut last = 0u32;
                let mut glyphs_left = population;
                for r in self.range_records() {
                    if glyphs_left == 0 {
                        break;
                    }
                    // Break out of loop for overlapping/reversed/broken tables.
                    let start = r.start_glyph_id().to_u32();
                    let end = r.end_glyph_id().to_u32();
                    if start < last || end < start {
                        break;
                    }
                    last = end + 1;
                    let count = r.population().min(glyphs_left);
                    glyphs_left -= count;
                    retained.extend(
                        (start..start + count as u32)
                            .filter_map(|g| map_gsub_glyph(&plan.glyph_map_gsub, GlyphId::new(g))),
                    );
                }
                retained
            };

        if retained_glyphs.is_empty() {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }

        CoverageTable::serialize(s, &retained_glyphs)
    }
}

impl<'a> Serialize<'a> for CoverageTable<'a> {
    type Args = &'a [GlyphId];
    fn serialize(s: &mut Serializer, glyphs: &[GlyphId]) -> Result<(), SerializeErrorFlags> {
        if glyphs.is_empty() {
            return CoverageFormat1::serialize(s, glyphs);
        }

        let glyph_count = glyphs.len();
        let mut num_ranges = 1_usize;
        let mut last = glyphs[0].to_u32();
        let mut max_gid = last;
        let mut unsorted = false;

        for g in glyphs.iter().skip(1) {
            let gid = g.to_u32();
            unsorted |= gid < last;
            if last.checked_add(1) != Some(gid) {
                num_ranges += 1;
            }

            last = gid;
            max_gid = max_gid.max(gid);
        }

        // A glyph map that doesn't keep the order of the glyphs gives an unsorted glyph list.
        // As in HarfBuzz, such a list is written as ranges, which are sorted once they are
        // written: a range states the coverage index of its first glyph, so every glyph keeps
        // the index it has in the list. An array of glyphs has no room for that.
        // ref: <https://github.com/harfbuzz/harfbuzz/blob/3225861de73b08d656f11cf08508f95d90b918cf/src/OT/Layout/Common/Coverage.hh#L163-L177>
        let use_glyph_array = !unsorted && glyph_count <= num_ranges * 3;
        if max_gid > Uint24::MAX.to_u32() {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_INT_OVERFLOW));
        }
        if max_gid > u16::MAX as u32 {
            if use_glyph_array {
                return CoverageFormat3::serialize(s, glyphs);
            }
            return CoverageFormat4::serialize(s, (glyphs, num_ranges));
        }
        if use_glyph_array && glyph_count <= u16::MAX as usize {
            CoverageFormat1::serialize(s, glyphs)
        } else {
            let num_ranges = u16::try_from(num_ranges)
                .map_err(|_| s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_INT_OVERFLOW))?;
            CoverageFormat2::serialize(s, (glyphs, num_ranges))
        }
    }
}

impl<'a> Serialize<'a> for CoverageFormat1<'a> {
    type Args = &'a [GlyphId];
    fn serialize(s: &mut Serializer, glyphs: &[GlyphId]) -> Result<(), SerializeErrorFlags> {
        //format
        s.embed(1_u16)?;

        // count
        let count = glyphs.len();
        s.embed(count as u16)?;

        let pos = s.allocate_size(count * 2, true)?;
        for (idx, g) in glyphs.iter().enumerate() {
            s.copy_assign(pos + idx * 2, g.to_u32() as u16);
        }
        Ok(())
    }
}

impl<'a> Serialize<'a> for CoverageFormat2<'a> {
    type Args = (&'a [GlyphId], u16);
    fn serialize(s: &mut Serializer, args: Self::Args) -> Result<(), SerializeErrorFlags> {
        let (glyphs, range_count) = args;
        //format
        s.embed(2_u16)?;

        //range_count
        s.embed(range_count)?;

        // range records
        let pos = s.allocate_size((range_count as usize) * RangeRecord::RAW_BYTE_LEN, true)?;
        let mut last = glyphs[0].to_u32() as u16;
        // copy start glyph of first record
        s.copy_assign(pos, last);
        // copy coverage index of firstr ecord
        s.copy_assign(pos + 4, 0_u16);

        let mut range = 0;
        let mut unsorted = false;
        for (idx, g) in glyphs.iter().enumerate().skip(1) {
            let g = g.to_u32() as u16;
            let range_pos = pos + range * RangeRecord::RAW_BYTE_LEN;
            // must agree with the range count in CoverageTable::serialize: 0xFFFF + 1 is not 0
            if last.checked_add(1) != Some(g) {
                unsorted |= g <= last;
                //end glyph
                s.copy_assign(range_pos + 2, last);
                range += 1;

                let new_range_pos = range_pos + RangeRecord::RAW_BYTE_LEN;
                // start glyph of next record
                s.copy_assign(new_range_pos, g);
                // coverage index of next record
                s.copy_assign(new_range_pos + 4, idx as u16);
            }
            last = g;
        }

        let last_range_pos = pos + range * RangeRecord::RAW_BYTE_LEN;
        // end glyph
        s.copy_assign(last_range_pos + 2, last);
        if unsorted {
            sort_coverage_ranges(s, pos, range_count as usize, RangeRecord::RAW_BYTE_LEN);
        }
        Ok(())
    }
}

/// Sorts the `num_ranges` range records of `range_len` bytes at `pos` by their first glyph, as
/// HarfBuzz does when the glyphs they were made from aren't sorted. The fields of a record are
/// big-endian and the first glyph comes first, so comparing the bytes of two records compares
/// their glyphs.
/// ref: <https://github.com/harfbuzz/harfbuzz/blob/3225861de73b08d656f11cf08508f95d90b918cf/src/OT/Layout/Common/CoverageFormat2.hh#L116-L117>
fn sort_coverage_ranges(s: &mut Serializer, pos: usize, num_ranges: usize, range_len: usize) {
    let Some(data) = s.get_mut_data(pos..pos + num_ranges * range_len) else {
        return;
    };
    let mut ranges: Vec<&[u8]> = data.chunks_exact(range_len).collect();
    ranges.sort_unstable();
    let sorted = ranges.concat();
    data.copy_from_slice(&sorted);
}

#[inline]
pub(crate) fn map_gsub_glyph(glyph_map: &[GlyphId], gid: GlyphId) -> Option<GlyphId> {
    glyph_map
        .get(gid.to_u32() as usize)
        .copied()
        .filter(|&g| g != INVALID_GID)
}

/// Call `f(coverage_index, new_gid)` for each glyph in the input Coverage table
/// that intersects with the input glyph set, in increasing glyph id order.
///
/// `new_gid` is the glyph id mapped through `glyph_map`. Glyphs not present in
/// `glyph_map` are skipped.
///
/// A Coverage table is always paired with an array that it indexes into: the
/// ValueRecord array of a SinglePosFormat2, the SequenceRuleSet array of a
/// SequenceContextFormat1, and so on. `array_len` is the length of that array.
/// Coverage entries at or past that index have no corresponding entry and are
/// skipped, which mirrors harfbuzz's `hb_zip (this+coverage, array)`: zipping
/// stops at the end of the shorter of the two sequences.
///
/// Depending on the relative sizes of the coverage and the glyph set, this
/// either walks the glyph set and looks each glyph up in the coverage, or walks
/// the coverage and maps each glyph. Either way a coverage index is passed to
/// `f` at most once: a broken Coverage table can state the same index for
/// several glyphs, and the walk over the glyph set stops when it sees that.
/// Iteration also stops at the first `Err` returned by `f`, which is then
/// propagated.
#[inline]
pub(crate) fn for_each_intersected_glyph_and_index<E>(
    coverage: &CoverageTable,
    glyph_set: &IntSet<GlyphId>,
    glyph_map: &[GlyphId],
    array_len: impl Into<u32>,
    f: impl FnMut(u32, GlyphId) -> Result<(), E>,
) -> Result<(), E> {
    for_each_intersection(coverage, glyph_set, Some(glyph_map), array_len.into(), f)
}

/// Intersects `coverage` with `glyphs`, charging the coverage records before
/// the walk and the retained glyphs after to the per-table ops budget.
/// ref: <https://github.com/harfbuzz/harfbuzz/blob/88548925f0bb20e18deba9910b0852a8f351eb9c/src/OT/Layout/Common/Coverage.hh#L301-L307>
pub(crate) fn intersect_coverage(
    s: &mut Serializer,
    coverage: &CoverageTable,
    glyphs: &IntSet<GlyphId>,
) -> Result<IntSet<GlyphId>, SerializeErrorFlags> {
    s.check_ops(coverage.record_count())?;
    let intersection = coverage.intersect_set(glyphs);
    s.check_ops(usize::try_from(intersection.len()).unwrap_or(usize::MAX))?;
    Ok(intersection)
}

/// Call `f(coverage_index)` for each glyph in the input Coverage table that is
/// in the input glyph set, in increasing glyph id order.
///
/// Unlike [`for_each_intersected_glyph_and_index`] this does not consult the
/// glyph map, so it can be used before `Plan::glyph_map_gsub` is built, e.g.
/// when collecting layout variation indices. See that function for how
/// `array_len` bounds the coverage indices and for the error handling.
#[inline]
pub(crate) fn for_each_intersected_coverage_index<E>(
    coverage: &CoverageTable,
    glyph_set: &IntSet<GlyphId>,
    array_len: impl Into<u32>,
    mut f: impl FnMut(u32) -> Result<(), E>,
) -> Result<(), E> {
    for_each_intersection(coverage, glyph_set, None, array_len.into(), |idx, _| f(idx))
}

/// Shared implementation of the two functions above. With `glyph_map` set,
/// glyphs are mapped (and filtered) through it; otherwise membership is
/// checked against `glyph_set` and the original glyph id is passed through.
#[inline(always)]
fn for_each_intersection<E>(
    coverage: &CoverageTable,
    glyph_set: &IntSet<GlyphId>,
    glyph_map: Option<&[GlyphId]>,
    array_len: u32,
    mut f: impl FnMut(u32, GlyphId) -> Result<(), E>,
) -> Result<(), E> {
    let num_bits = coverage.cost();
    // Coverage entries at or past array_len are skipped, so only the first
    // array_len of them count when choosing the side to walk.
    let coverage_population = coverage.population().min(array_len as usize);

    // Compare in u64: the ranges of a CoverageFormat4 can name more than
    // u32::MAX glyphs, and the product can overflow u32.
    if coverage_population as u64 > glyph_set.len() * u64::from(num_bits) {
        // Every glyph here is already in glyph_set, so only map if asked to.
        //
        // The range formats state the coverage index of each range, so a
        // broken table can give any number of glyphs the same index. Glyphs
        // come in increasing order, and so do their indices in a well-formed
        // table. Stop at one that doesn't increase: the table is broken, and
        // an array entry is then visited at most once, as in the walk over
        // the Coverage table below.
        let mut next_idx = 0;
        for (idx, g) in glyph_set
            .iter()
            .filter_map(|g| coverage.get(g).map(|idx| (idx, g)))
            .filter(|(idx, _)| *idx < array_len)
        {
            if idx < next_idx {
                break;
            }
            next_idx = idx + 1;
            let g = match glyph_map {
                Some(glyph_map) => match map_gsub_glyph(glyph_map, g) {
                    Some(new_g) => new_g,
                    None => continue,
                },
                None => g,
            };
            f(idx, g)?;
        }
    } else {
        for (i, g) in coverage.iter().take(array_len as usize).enumerate() {
            let g = match glyph_map {
                Some(glyph_map) => match map_gsub_glyph(glyph_map, g) {
                    Some(new_g) => new_g,
                    None => continue,
                },
                None if glyph_set.contains(g) => g,
                None => continue,
            };
            f(i as u32, g)?;
        }
    }
    Ok(())
}

/// Return a set of feature indices that have alternate features defined in FeatureVariations table
/// and the alternate version(s) intersect the set of lookup indices
pub(crate) fn collect_features_with_retained_subs(
    feature_variations: &FeatureVariations,
    lookup_indices: &IntSet<u16>,
    budget: &mut OpsBudget,
) -> IntSet<u16> {
    let font_data = feature_variations.offset_data();
    let mut ops = budget.walk();
    let mut out = IntSet::empty();
    for subs in feature_variations
        .feature_variation_records()
        .iter()
        .filter_map(|rec| rec.feature_table_substitution(font_data))
    {
        let Ok(subs) = subs else {
            return IntSet::empty();
        };
        if !ops.visit(&subs) {
            return IntSet::empty();
        }

        for rec in subs.substitutions() {
            if rec.alternate_feature_offset().is_null() {
                continue;
            }
            let Ok(sub_f) = rec.alternate_feature(subs.offset_data()) else {
                return IntSet::empty();
            };
            if !ops.visit(&sub_f) {
                return IntSet::empty();
            }
            if !feature_intersects_lookups(&sub_f, lookup_indices) {
                continue;
            }
            out.insert(rec.feature_index());
        }
    }
    out.union(&lookup_variations::features_with_retained_lookups(
        feature_variations,
        lookup_indices,
        budget,
    ));
    out
}

fn feature_intersects_lookups(f: &Feature, lookup_indices: &IntSet<u16>) -> bool {
    f.lookup_list_indices()
        .iter()
        .any(|i| lookup_indices.contains(i.get()))
}

pub(crate) fn prune_features(
    feature_list: &FeatureList,
    alternate_features: &IntSet<u16>,
    lookup_indices: &IntSet<u16>,
    feature_indices: IntSet<u16>,
    budget: &mut OpsBudget,
) -> IntSet<u16> {
    let mut out = IntSet::empty();
    let feature_records = feature_list.feature_records();
    let mut ops = budget.walk();
    for i in feature_indices.iter() {
        let Some(feature_rec) = feature_records.get(i as usize) else {
            continue;
        };
        if feature_rec.feature_offset().is_null() {
            continue;
        }
        let feature_tag = feature_rec.feature_tag();
        // never drop feature "pref"
        // ref: https://github.com/harfbuzz/harfbuzz/blob/fc6231726e514f96bfbb098283aab332fc6b45fb/src/hb-ot-layout-gsubgpos.hh#L4822
        if feature_tag == Tag::new(b"pref") {
            out.insert(i);
            continue;
        }

        let Ok(feature) = feature_rec.feature(feature_list.offset_data()) else {
            return out;
        };
        if !ops.visit(&feature) {
            return out;
        }
        // always keep "size" feature even if it's empty
        // ref: https://github.com/fonttools/fonttools/blob/e857fe5ef7b25e92fd829a445357e45cde16eb04/Lib/fontTools/subset/__init__.py#L1627
        if !feature.feature_params_offset().is_null() && feature_tag == Tag::new(b"size") {
            out.insert(i);
            continue;
        }

        if !feature_intersects_lookups(&feature, lookup_indices) && !alternate_features.contains(i)
        {
            continue;
        }
        out.insert(i);
    }
    out
}

/// Return the indices of features whose behavior can vary: those that have an
/// alternate feature table in a FeatureTableSubstitution, or a
/// LookupVariationRecord.
///
/// Matching default lookups do not make such features interchangeable with
/// another same-tag feature, so they must never be deduplicated.
/// ref: <https://github.com/harfbuzz/harfbuzz/blob/d89fa94461c7ed9c53d8cbe888fd02c527aa546c/src/hb-subset-plan-layout.cc#L297-L330>
pub(crate) fn collect_variable_feature_indices(
    feature_variations: &FeatureVariations,
    budget: &mut OpsBudget,
) -> IntSet<u16> {
    let font_data = feature_variations.offset_data();
    let mut ops = budget.walk();
    let mut out = IntSet::empty();
    for subs in feature_variations
        .feature_variation_records()
        .iter()
        .filter_map(|rec| rec.feature_table_substitution(font_data)?.ok())
    {
        if !ops.visit(&subs) {
            // Any feature may vary, so none may be deduplicated.
            return IntSet::all();
        }
        out.extend(subs.substitutions().iter().map(|rec| rec.feature_index()));
    }
    out.extend(
        feature_variations
            .lookup_variation_records()
            .unwrap_or_default()
            .iter()
            .map(|rec| rec.feature_index()),
    );
    out
}

/// The lookup indices of `f` that are in `lookup_indices`, in order.
fn retained_lookups<'a>(
    f: &Feature<'a>,
    lookup_indices: &'a IntSet<u16>,
) -> impl Iterator<Item = u16> + 'a {
    f.lookup_list_indices()
        .iter()
        .map(|i| i.get())
        .filter(|i| lookup_indices.contains(*i))
}

/// The FeatureParams data compared when deduplicating same-tag features:
/// `Some(None)` for a feature without FeatureParams, `None` if truncated.
///
/// Two features carry identical FeatureParams data when this is `Some` and
/// equal for both.
/// ref: <https://github.com/harfbuzz/harfbuzz/blob/d89fa94461c7ed9c53d8cbe888fd02c527aa546c/src/hb-subset-plan-layout.cc#L260-L286>
fn comparable_feature_params<'a>(f: &Feature<'a>, tag: Tag) -> Option<Option<&'a [u8]>> {
    if f.feature_params_offset().is_null() {
        Some(None)
    } else {
        feature_params_bytes(f, tag).map(Some)
    }
}

/// Raw bytes of the FeatureParams table compared by harfbuzz for `tag`: empty
/// for tags whose params harfbuzz does not compare, `None` if truncated.
fn feature_params_bytes<'a>(f: &Feature<'a>, tag: Tag) -> Option<&'a [u8]> {
    let data = f
        .offset_data()
        .split_off(f.feature_params_offset().offset().to_u32() as usize)?;
    let raw_tag = tag.to_be_bytes();
    let len = if tag == Tag::new(b"size") {
        // FeatureParamsSize::static_size
        10
    } else if raw_tag.starts_with(b"ss") {
        // FeatureParamsStylisticSet::static_size
        4
    } else if raw_tag.starts_with(b"cv") {
        // FeatureParamsCharacterVariants: 14 byte header + 3 bytes per character
        14 + 3 * data.read_at::<u16>(12).ok()? as usize
    } else {
        0
    };
    data.as_bytes().get(..len)
}

/// Whether features with this tag define FeatureParams: only `size`, `ssXX`
/// and `cvXX` do.
fn has_feature_params(tag: Tag) -> bool {
    let raw_tag = tag.to_be_bytes();
    tag == Tag::new(b"size") || raw_tag.starts_with(b"ss") || raw_tag.starts_with(b"cv")
}

/// Map each feature index to the first same-tag feature it duplicates, or to
/// itself.
///
/// Features are duplicates when their FeatureParams data and their retained
/// lookups are equal. Rather than compare every pair of same-tag features, each
/// feature is hashed and compared only with the earlier distinct features of
/// the same tag and hash, which gives the same result.
///
/// Each feature is counted against the budget once, as when HarfBuzz sanitizes
/// it, and again only when its hash collides with a different feature's. Once
/// the budget is spent the remaining features are kept distinct.
pub(crate) fn find_duplicate_features(
    feature_list: &FeatureList,
    lookup_indices: &IntSet<u16>,
    feature_indices: IntSet<u16>,
    variable_features: &IntSet<u16>,
    budget: &mut OpsBudget,
) -> FastHashMap<u16, u16> {
    let mut out = FastHashMap::default();
    if feature_indices.is_empty() {
        return out;
    }

    let feature_recs = feature_list.feature_records();
    let mut ops = budget.walk();
    // distinct features that a later feature may duplicate, by tag and hash
    let mut unique_features: FastHashMap<(Tag, u64), Vec<(u16, Feature)>> = FastHashMap::default();
    for i in feature_indices.iter() {
        let Some(rec) = feature_recs.get(i as usize) else {
            continue;
        };

        let Ok(f) = rec.feature(feature_list.offset_data()) else {
            return out;
        };
        out.insert(i, i);

        // Matching base lookups do not imply matching alternate behavior.
        if variable_features.contains(i) {
            continue;
        }
        let tag = rec.feature_tag();
        // Truncated FeatureParams never compare equal.
        let Some(params) = comparable_feature_params(&f, tag) else {
            continue;
        };
        // Once the budget is spent the remaining features are kept distinct.
        if !ops.visit(&f) || !ops.charge(params.map_or(0, <[u8]>::len)) {
            continue;
        }
        let mut hasher = FixedState::default().build_hasher();
        params.hash(&mut hasher);
        retained_lookups(&f, lookup_indices).for_each(|i| hasher.write_u16(i));

        let candidates = unique_features.entry((tag, hasher.finish())).or_default();
        let mut duplicate_of = None;
        let mut within_budget = true;
        for (other_idx, other_f) in candidates.iter_mut() {
            if comparable_feature_params(other_f, tag) == Some(params)
                && retained_lookups(&f, lookup_indices)
                    .eq(retained_lookups(other_f, lookup_indices))
            {
                duplicate_of = Some(*other_idx);
                // Equal features are interchangeable here. Comparing the later ones with
                // the smaller table keeps what the comparisons of duplicates read within
                // what those features are counted for, so they need not be counted again.
                if f.min_table_bytes().len() < other_f.min_table_bytes().len() {
                    *other_f = f.clone();
                }
                break;
            }
            // Only a feature whose hash collides with a different one gets here. HarfBuzz's
            // sanitizer doesn't read the two this often, so they are counted on top.
            if !(ops.visit(&f) && ops.visit(other_f)) {
                within_budget = false;
                break;
            }
        }
        match duplicate_of {
            Some(other_idx) => {
                out.insert(i, other_idx);
            }
            None if within_budget => candidates.push((i, f)),
            None => (),
        }
    }
    out
}

pub(crate) struct PruneLangSysContext<'a> {
    script_count: u16,
    langsys_feature_count: u32,
    // counts each Script and LangSys for every record that leads to it
    ops: OpsWalk<'a>,
    // IN: retained feature indices map:
    // duplicate features will be mapped to the same value
    feature_index_map: &'a FastHashMap<u16, u16>,
    // OUT: retained feature indices after pruning
    feature_indices: IntSet<u16>,
    // OUT: retained script->langsys map after pruning
    script_langsys_map: FastHashMap<u16, IntSet<u16>>,
}

impl<'a> PruneLangSysContext<'a> {
    pub(crate) fn new(
        feature_index_map: &'a FastHashMap<u16, u16>,
        budget: &'a mut OpsBudget,
    ) -> Self {
        Self {
            script_count: 0,
            langsys_feature_count: 0,
            ops: budget.walk(),
            feature_index_map,
            feature_indices: IntSet::empty(),
            script_langsys_map: FastHashMap::default(),
        }
    }

    fn visit_script(&mut self, script: &Script) -> bool {
        if self.script_count >= MAX_SCRIPTS {
            return false;
        }
        self.script_count += 1;
        self.ops.visit(script)
    }

    fn visit_langsys(&mut self, langsys: &LangSys) -> bool {
        self.langsys_feature_count += u32::from(langsys.feature_index_count());
        self.langsys_feature_count < MAX_LANGSYS_FEATURE_COUNT && self.ops.visit(langsys)
    }

    fn collect_langsys_features(&mut self, langsys: &LangSys) {
        let required_feature_index = langsys.required_feature_index();
        if required_feature_index == 0xFFFF_u16 && langsys.feature_index_count() == 0 {
            return;
        }

        if required_feature_index != 0xFFFF_u16
            && self.feature_index_map.contains_key(&required_feature_index)
        {
            self.feature_indices.insert(required_feature_index);
        }

        self.feature_indices
            .extend_unsorted(langsys.feature_indices().iter().filter_map(|i| {
                self.feature_index_map
                    .contains_key(&i.get())
                    .then_some(i.get())
            }));
    }

    /// The retained features of `langsys`, each as the feature it is a duplicate of.
    fn retained_features<'b>(&'b self, langsys: &'b LangSys) -> impl Iterator<Item = u16> + 'b {
        langsys
            .feature_indices()
            .iter()
            .filter_map(|i| self.feature_index_map.get(&i.get()).copied())
    }

    /// Whether `langsys` is redundant with the `default` LangSys of its script, whose
    /// [`retained_features`](Self::retained_features) are `default_features`.
    fn check_equal(&self, langsys: &LangSys, default: &LangSys, default_features: &[u16]) -> bool {
        langsys.required_feature_index() == default.required_feature_index()
            && self
                .retained_features(langsys)
                .eq(default_features.iter().copied())
    }

    fn add_script_langsys(&mut self, script_index: u16, langsys_index: u16) {
        let langsys_indices = self
            .script_langsys_map
            .entry(script_index)
            .or_insert(IntSet::empty());
        langsys_indices.insert(langsys_index);
    }

    pub(crate) fn prune_script_langsys(&mut self, script_index: u16, script: &Script) {
        let lang_sys_records = script.lang_sys_records();
        if lang_sys_records.is_empty() && script.default_lang_sys_offset().is_null() {
            return;
        }

        if !self.visit_script(script) {
            return;
        }

        if let Some(Ok(default_langsys)) = script.default_lang_sys() {
            // Over the limits, the LangSys records below would not be visited either.
            if !self.visit_langsys(&default_langsys) {
                return;
            }
            self.collect_langsys_features(&default_langsys);
            if lang_sys_records.is_empty() {
                return;
            }
            // Read the default once, not again for each LangSys it is compared with: a
            // comparison then reads no more than the other LangSys, which is counted.
            let default_features: Vec<_> = self.retained_features(&default_langsys).collect();

            for (i, langsys_rec) in lang_sys_records.iter().enumerate() {
                if langsys_rec.lang_sys_offset().is_null() {
                    continue;
                }
                let Ok(l) = langsys_rec.lang_sys(script.offset_data()) else {
                    return;
                };
                if !self.visit_langsys(&l) {
                    return;
                }

                if self.check_equal(&l, &default_langsys, &default_features) {
                    continue;
                }
                self.collect_langsys_features(&l);
                self.add_script_langsys(script_index, i as u16);
            }
        } else {
            for (i, langsys_rec) in lang_sys_records.iter().enumerate() {
                if langsys_rec.lang_sys_offset().is_null() {
                    continue;
                }
                let Ok(l) = langsys_rec.lang_sys(script.offset_data()) else {
                    return;
                };
                if !self.visit_langsys(&l) {
                    return;
                }
                self.collect_langsys_features(&l);
                self.add_script_langsys(script_index, i as u16);
            }
        }
    }

    pub(crate) fn script_langsys_map(&mut self) -> FastHashMap<u16, IntSet<u16>> {
        mem::take(&mut self.script_langsys_map)
    }

    pub(crate) fn feature_indices(&mut self) -> IntSet<u16> {
        mem::take(&mut self.feature_indices)
    }

    pub(crate) fn prune_langsys(
        &mut self,
        script_list: &ScriptList,
        layout_scripts: &IntSet<Tag>,
    ) -> (FastHashMap<u16, IntSet<u16>>, IntSet<u16>) {
        for (i, script_rec) in script_list.script_records().iter().enumerate() {
            if script_rec.script_offset().is_null() {
                continue;
            }
            let script_tag = script_rec.script_tag();
            if !layout_scripts.contains(script_tag) {
                continue;
            }

            let Ok(script) = script_rec.script(script_list.offset_data()) else {
                return (self.script_langsys_map(), self.feature_indices());
            };
            self.prune_script_langsys(i as u16, &script);
        }
        (self.script_langsys_map(), self.feature_indices())
    }
}

// remap feature indices: old-> new
// mapping contains unique old feature indices -> new indices mapping only, used by FeatureList subsetting
// mapping_w_duplicate contains all retained feature indices in ScriptList/FeatureVariations subsetting
pub(crate) fn remap_feature_indices(
    feature_indices: &IntSet<u16>,
    duplicate_feature_map: &FastHashMap<u16, u16>,
) -> (FastHashMap<u16, u16>, FastHashMap<u16, u16>) {
    let mut mapping = FastHashMap::default();
    let mut mapping_w_duplicates = FastHashMap::default();
    let mut i = 0_u16;
    for f_idx in feature_indices.iter() {
        let unique_f_idx = duplicate_feature_map.get(&f_idx).unwrap_or(&f_idx);
        if let Some(new_idx) = mapping.get(unique_f_idx) {
            mapping_w_duplicates.insert(f_idx, *new_idx);
        } else {
            mapping.insert(f_idx, i);
            mapping_w_duplicates.insert(f_idx, i);
            i += 1;
        }
    }
    (mapping, mapping_w_duplicates)
}

pub(crate) struct SubsetLayoutContext {
    script_count: u16,
    langsys_count: u16,
    feature_index_count: u16,
    lookup_count: u16,
    table_tag: Tag,
    // condition operations left for the FeatureVariations table
    condition_ops: usize,
}

impl SubsetLayoutContext {
    /// A context for subsetting the `table_tag` table, given the data of the
    /// whole GSUB or GPOS table.
    pub(crate) fn new(table_tag: Tag, table_data: FontData) -> Self {
        Self {
            script_count: 0,
            langsys_count: 0,
            feature_index_count: 0,
            lookup_count: 0,
            table_tag,
            condition_ops: condition_ops_budget(max_ops(table_data.len())),
        }
    }

    fn visit_script(&mut self) -> bool {
        if self.script_count >= MAX_SCRIPTS {
            return false;
        }
        self.script_count += 1;
        true
    }

    fn visit_langsys(&mut self) -> bool {
        if self.langsys_count >= MAX_LANGSYS {
            return false;
        }
        self.langsys_count += 1;
        true
    }

    fn visit_feature_index(&mut self, count: u16) -> bool {
        let Some(sum) = self.feature_index_count.checked_add(count) else {
            return false;
        };
        self.feature_index_count = sum;
        self.feature_index_count < MAX_FEATURE_INDICES
    }

    fn visit_lookup(&mut self) -> bool {
        if self.lookup_count >= MAX_LOOKUP_VISIT_COUNT {
            return false;
        }
        self.lookup_count += 1;
        true
    }
}

impl<'a> SubsetTable<'a> for ScriptList<'_> {
    type ArgsForSubset = &'a mut SubsetLayoutContext;
    type Output = ();
    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        c: &mut SubsetLayoutContext,
    ) -> Result<(), SerializeErrorFlags> {
        let script_count_pos = s.embed(0_u16)?;
        let mut num_records = 0_u16;
        let font_data = self.offset_data();
        for (i, script_record) in self.script_records().iter().enumerate() {
            if script_record.script_offset().is_null() {
                continue;
            }
            let tag = script_record.script_tag();
            if !plan.layout_scripts.contains(tag) {
                continue;
            }

            if !c.visit_script() {
                break;
            }

            let snap = s.snapshot();
            if !script_record
                .subset(plan, s, (c, font_data, i))
                .is_empty()?
            {
                num_records += 1;
            } else {
                s.revert_snapshot(snap);
            }
        }
        if num_records != 0 {
            s.copy_assign(script_count_pos, num_records);
        }
        Ok(())
    }
}

impl<'a> SubsetTable<'a> for ScriptRecord {
    type ArgsForSubset = (&'a mut SubsetLayoutContext, FontData<'a>, usize);
    type Output = ();
    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        args: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        let tag = self.script_tag();
        s.embed(tag)?;
        let script_offset_pos = s.embed(0_u16)?;

        let (c, font_data, script_index) = args;
        let Ok(script) = self.script(font_data) else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
        };

        Offset16::serialize_subset(&script, s, plan, (c, script_index, tag), script_offset_pos)
    }
}

impl<'a> SubsetTable<'a> for Script<'_> {
    type ArgsForSubset = (&'a mut SubsetLayoutContext, usize, Tag);
    type Output = ();
    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        args: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        let default_langsys_offset_pos = s.embed(0_u16)?;
        let langsys_count_pos = s.embed(0_u16)?;
        let mut langsys_count = 0_u16;

        let (c, script_index, script_tag) = args;
        let has_default_langsys = if let Some(default_langsys) = self
            .default_lang_sys()
            .transpose()
            .map_err(|_| s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR))?
        {
            s.push()?;
            let ret = default_langsys.subset(plan, s, c);
            if s.in_error() {
                return Err(s.error());
            }

            // harfbuzz ref: <https://github.com/harfbuzz/harfbuzz/blob/567a0307fa65db03d51a3bcf19d995e57ffc1d24/src/hb-ot-layout-common.hh#L1200>
            // If there is a DFLT script table, it must have a default language system table
            if ret.is_err() && script_tag != Tag::new(b"DFLT") {
                s.pop_discard();
                false
            } else {
                let Some(obj_idx) = s.pop_pack(true) else {
                    return Err(s.error());
                };
                s.add_link(
                    default_langsys_offset_pos..default_langsys_offset_pos + Offset16::RAW_BYTE_LEN,
                    obj_idx,
                    OffsetWhence::Head,
                    0,
                    false,
                )?;
                true
            }
        } else {
            false
        };

        let script_langsys_map = if c.table_tag == Gsub::TAG {
            &plan.gsub_script_langsys
        } else {
            &plan.gpos_script_langsys
        };

        if let Some(retained_langsys_idxes) = script_langsys_map.get(&(script_index as u16)) {
            let langsys_records = self.lang_sys_records();
            for i in retained_langsys_idxes.iter() {
                let Some(langsys_rec) = langsys_records.get(i as usize) else {
                    continue;
                };

                if !c.visit_langsys() {
                    break;
                }

                let snap = s.snapshot();
                match langsys_rec.subset(plan, s, (c, self.offset_data())) {
                    Ok(()) => langsys_count += 1,
                    Err(e) => {
                        if s.in_error() {
                            return Err(e);
                        }
                        s.revert_snapshot(snap);
                        continue;
                    }
                };
            }
        }

        if has_default_langsys || langsys_count != 0 || c.table_tag == Gsub::TAG {
            s.copy_assign(langsys_count_pos, langsys_count);
            Ok(())
        } else {
            Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY)
        }
    }
}

impl<'a> SubsetTable<'a> for LangSysRecord {
    type ArgsForSubset = (&'a mut SubsetLayoutContext, FontData<'a>);
    type Output = ();
    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        args: Self::ArgsForSubset,
    ) -> Result<Self::Output, SerializeErrorFlags> {
        let tag = self.lang_sys_tag();
        s.embed(tag)?;
        let langsys_offset_pos = s.embed(0_u16)?;

        let (c, font_data) = args;
        let Ok(langsys) = self.lang_sys(font_data) else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
        };

        Offset16::serialize_subset(&langsys, s, plan, c, langsys_offset_pos)
    }
}

impl<'a> SubsetTable<'a> for LangSys<'a> {
    type ArgsForSubset = &'a mut SubsetLayoutContext;
    type Output = ();
    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        c: &mut SubsetLayoutContext,
    ) -> Result<Self::Output, SerializeErrorFlags> {
        // reserved field
        s.embed(0_u16)?;

        let feature_index_map = if c.table_tag == Gsub::TAG {
            &plan.gsub_features_w_duplicates
        } else {
            &plan.gpos_features_w_duplicates
        };
        // required feature index
        let required_feature_idx = self.required_feature_index();
        let new_required_idx = *feature_index_map
            .get(&required_feature_idx)
            .unwrap_or(&0xFFFF_u16);
        s.embed(new_required_idx)?;

        let mut index_count = 0_u16;
        let index_count_pos = s.embed(index_count)?;

        if !c.visit_feature_index(self.feature_index_count()) {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER);
        }
        for new_idx in self
            .feature_indices()
            .iter()
            .filter_map(|i| feature_index_map.get(&i.get()))
        {
            s.embed(*new_idx)?;
            index_count += 1;
        }

        if index_count == 0 && new_required_idx == 0xFFFF {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        s.copy_assign(index_count_pos, index_count);
        Ok(())
    }
}

impl<'a> SubsetTable<'a> for FeatureList<'_> {
    type ArgsForSubset = &'a mut SubsetLayoutContext;
    type Output = ();
    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        c: &mut SubsetLayoutContext,
    ) -> Result<(), SerializeErrorFlags> {
        let feature_count_pos = s.embed(0_u16)?;
        let mut num_records = 0_u16;
        let font_data = self.offset_data();
        let feature_index_map = if c.table_tag == Gsub::TAG {
            &plan.gsub_features
        } else {
            &plan.gpos_features
        };
        for (_, feature_record) in self
            .feature_records()
            .iter()
            .enumerate()
            .filter(|&(i, _)| feature_index_map.contains_key(&(i as u16)))
        {
            feature_record.subset(plan, s, (c, font_data))?;
            num_records += 1;
        }
        if num_records != 0 {
            s.copy_assign(feature_count_pos, num_records);
        }
        Ok(())
    }
}

impl<'a> SubsetTable<'a> for FeatureRecord {
    type ArgsForSubset = (&'a mut SubsetLayoutContext, FontData<'a>);
    type Output = ();
    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        args: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        let tag = self.feature_tag();
        s.embed(tag)?;
        let feature_offset_pos = s.embed(0_u16)?;

        let (c, font_data) = args;
        let Ok(feature) = self.feature(font_data) else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
        };

        Offset16::serialize_subset(&feature, s, plan, (tag, c), feature_offset_pos)
    }
}

impl<'a> SubsetTable<'a> for Feature<'_> {
    /// The tag of this feature, which determines the format of its FeatureParams.
    type ArgsForSubset = (Tag, &'a mut SubsetLayoutContext);
    type Output = ();
    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        args: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        let (tag, c) = args;
        //FeatureParams offset
        let feature_params_offset_pos = s.embed(0_u16)?;
        let lookup_count_pos = s.embed(0_u16)?;
        let mut lookup_count = 0_u16;
        let lookup_index_map = if c.table_tag == Gsub::TAG {
            &plan.gsub_lookups
        } else {
            &plan.gpos_lookups
        };

        for idx in self
            .lookup_list_indices()
            .iter()
            .filter_map(|i| lookup_index_map.get(&i.get()))
        {
            if !c.visit_lookup() {
                break;
            }
            s.embed(*idx)?;
            lookup_count += 1;
        }

        if lookup_count != 0 {
            s.copy_assign(lookup_count_pos, lookup_count);
        }

        // Only size, ssXX and cvXX features define FeatureParams; drop them for
        // any other tag.
        // ref: <https://github.com/harfbuzz/harfbuzz/blob/a69b43c1fd86f43d66f6d84e087d79a5b1e0cf04/src/hb-ot-layout-common.hh#L751-L765>
        if !has_feature_params(tag) {
            return Ok(());
        }
        if let Some(feature_params) = self
            .feature_params()
            .transpose()
            .map_err(|_| s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR))?
        {
            Offset16::serialize_subset(&feature_params, s, plan, (), feature_params_offset_pos)?;
        }
        Ok(())
    }
}

impl SubsetTable<'_> for FeatureParams<'_> {
    type ArgsForSubset = ();
    type Output = ();
    fn subset(
        &self,
        _plan: &Plan,
        s: &mut Serializer,
        _args: (),
    ) -> Result<(), SerializeErrorFlags> {
        let bytes = match self {
            FeatureParams::StylisticSet(table) => table.min_table_bytes(),
            FeatureParams::Size(table) => table.min_table_bytes(),
            FeatureParams::CharacterVariant(table) => table.min_table_bytes(),
        };
        // CharacterVariantParams::read only checks the 14-byte fixed header;
        // min_table_bytes returns empty if its trailing character array is
        // truncated. Reject it instead of emitting a 0-byte object without
        // setting an error on the serializer.
        if bytes.is_empty() {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
        }
        // FeatureParams are not counted along with the offsets that lead to them, so
        // any number of offsets can share one that is many times their size.
        s.check_ops(bytes.len())?;
        s.embed_bytes(bytes).map(|_| ())
    }
}

macro_rules! subset_lookup_list {
    ($table:ident) => {
        impl<
                'a,
                T: FontRead<'a, Args = ()>
                    + SubsetTable<
                        'a,
                        ArgsForSubset = (
                            &'a SubsetState,
                            &'a FontRef<'a>,
                            &'a FastHashMap<u16, u16>,
                        ),
                    >,
            > SubsetTable<'a> for $table<'a, T>
        {
            type ArgsForSubset = (&'a SubsetState, &'a FontRef<'a>, &'a FastHashMap<u16, u16>);
            type Output = ();
            fn subset(
                &self,
                plan: &Plan,
                s: &mut Serializer,
                args: Self::ArgsForSubset,
            ) -> Result<(), SerializeErrorFlags> {
                let lookup_index_map = args.2;
                let lookup_count = u16::try_from(lookup_index_map.len())
                    .map_err(|_| s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_INT_OVERFLOW))?;
                if self.min_table_bytes().is_empty()
                    || lookup_index_map
                        .keys()
                        .any(|idx| *idx >= self.lookup_count())
                {
                    return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
                }
                s.embed(lookup_count)?;

                let lookup_offsets = self.lookups();
                for i in (0..self.lookup_count()).filter(|idx| lookup_index_map.contains_key(idx)) {
                    lookup_offsets.subset_offset(i as usize, s, plan, args)?;
                }
                Ok(())
            }
        }
    };
}
subset_lookup_list!(LookupList);
subset_lookup_list!(LookupList2);

impl<'a> SubsetTable<'a> for FeatureVariations<'_> {
    /// The FeatureRecords of the source table's FeatureList, used to find the
    /// tag of the feature each alternate feature replaces.
    type ArgsForSubset = (&'a [FeatureRecord], &'a mut SubsetLayoutContext);
    type Output = ();
    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        args: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        let (feature_records, c) = args;
        if !matches!(
            self.version(),
            read_fonts::types::MajorMinor {
                major: 1,
                minor: 0 | 1
            }
        ) {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER));
        }
        let feature_index_map = if c.table_tag == Gsub::TAG {
            &plan.gsub_features_w_duplicates
        } else {
            &plan.gpos_features_w_duplicates
        };
        let num_retained_records = num_variation_record_to_retain(self, feature_index_map)
            .map_err(|error| s.set_err(error))?;
        let lookup_records = if self.version().minor == 1 {
            Some(
                self.lookup_variation_records()
                    .ok_or_else(|| s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR))?,
            )
        } else {
            None
        };
        let num_lookup_records = lookup_records.map_or(0, |records| {
            records
                .iter()
                .filter(|record| {
                    feature_index_map.contains_key(&record.feature_index())
                        && !record.feature_lookups_offset().is_null()
                })
                .count()
        });
        if num_retained_records == 0 && num_lookup_records == 0 {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }

        s.embed(self.version())?;
        s.embed(num_retained_records)?;

        let font_data = self.offset_data();

        let variation_records = self.feature_variation_records();
        for i in 0..num_retained_records {
            variation_records[i as usize].subset(
                plan,
                s,
                (font_data, feature_index_map, feature_records, c),
            )?;
        }
        if let Some(records) = lookup_records {
            let count = u32::try_from(num_lookup_records)
                .map_err(|_| s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_INT_OVERFLOW))?;
            s.embed(count)?;
            let lookup_map = if c.table_tag == Gsub::TAG {
                &plan.gsub_lookups
            } else {
                &plan.gpos_lookups
            };
            for record in records {
                record
                    .subset(
                        plan,
                        s,
                        (
                            font_data,
                            feature_index_map,
                            lookup_map,
                            &mut c.condition_ops,
                        ),
                    )
                    .is_empty()?;
            }
        }
        Ok(())
    }
}

// Prune empty records at the end only
// ref: <https://github.com/fonttools/fonttools/blob/3c1822544d608f87c41fc8fb9ba41ea129257aa8/Lib/fontTools/subset/__init__.py#L1782>
fn num_variation_record_to_retain(
    feature_variations: &FeatureVariations,
    feature_index_map: &FastHashMap<u16, u16>,
) -> Result<u32, SerializeErrorFlags> {
    let num_records = feature_variations.feature_variation_record_count();
    if u64::from(num_records) * 8 > feature_variations.offset_data().len().saturating_sub(8) as u64
    {
        return Err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR);
    }
    let variation_records = feature_variations.feature_variation_records();
    let font_data = feature_variations.offset_data();

    for i in (0..num_records).rev() {
        let Some(feature_substitution) = variation_records[i as usize]
            .feature_table_substitution(font_data)
            .transpose()
            .map_err(|_| SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR)?
        else {
            continue;
        };

        if feature_substitution
            .substitutions()
            .iter()
            .any(|subs| feature_index_map.contains_key(&subs.feature_index()))
        {
            return Ok(i + 1);
        }
    }
    Ok(0)
}

impl<'a> SubsetTable<'a> for FeatureVariationRecord {
    type ArgsForSubset = (
        FontData<'a>,
        &'a FastHashMap<u16, u16>,
        &'a [FeatureRecord],
        &'a mut SubsetLayoutContext,
    );
    type Output = ();
    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        args: Self::ArgsForSubset,
    ) -> Result<Self::Output, SerializeErrorFlags> {
        let (font_data, feature_index_map, feature_records, c) = args;
        let condition_set_offset_pos = s.embed(0_u32)?;
        if let Some(condition_set) = self
            .condition_set(font_data)
            .transpose()
            .map_err(|_| s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR))?
        {
            Offset32::serialize_subset(
                &condition_set,
                s,
                plan,
                &mut c.condition_ops,
                condition_set_offset_pos,
            )?;
        }

        let feature_substitutions_offset_pos = s.embed(0_u32)?;
        if let Some(feature_subs) = self
            .feature_table_substitution(font_data)
            .transpose()
            .map_err(|_| s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR))?
        {
            Offset32::serialize_subset(
                &feature_subs,
                s,
                plan,
                (feature_index_map, feature_records, c),
                feature_substitutions_offset_pos,
            )?;
        }

        Ok(())
    }
}

impl<'a> SubsetTable<'a> for FeatureTableSubstitution<'_> {
    type ArgsForSubset = (
        &'a FastHashMap<u16, u16>,
        &'a [FeatureRecord],
        &'a mut SubsetLayoutContext,
    );
    type Output = ();
    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        args: Self::ArgsForSubset,
    ) -> Result<Self::Output, SerializeErrorFlags> {
        s.embed(self.version())?;

        // substitution count
        let subs_count_pos = s.embed(0_u16)?;
        let mut subs_count = 0_u16;

        let (feature_index_map, feature_records, c) = args;
        let font_data = self.offset_data();
        for sub in self.substitutions() {
            if !sub
                .subset(plan, s, (feature_index_map, feature_records, c, font_data))
                .is_empty()?
            {
                subs_count += 1;
            }
        }

        if subs_count != 0 {
            s.copy_assign(subs_count_pos, subs_count);
        }
        Ok(())
    }
}

impl<'a> SubsetTable<'a> for FeatureTableSubstitutionRecord {
    type ArgsForSubset = (
        &'a FastHashMap<u16, u16>,
        &'a [FeatureRecord],
        &'a mut SubsetLayoutContext,
        FontData<'a>,
    );
    type Output = ();
    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        args: Self::ArgsForSubset,
    ) -> Result<Self::Output, SerializeErrorFlags> {
        if self.alternate_feature_offset().is_null() {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        let (feature_index_map, feature_records, c, font_data) = args;
        let Some(new_feature_index) = feature_index_map.get(&self.feature_index()) else {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        };

        // The alternate feature is read, and its FeatureParams subset, with the
        // tag of the feature it replaces.
        // ref: <https://github.com/harfbuzz/harfbuzz/blob/a69b43c1fd86f43d66f6d84e087d79a5b1e0cf04/src/hb-ot-layout-common.hh#L5390-L5406>
        let tag = feature_records
            .get(self.feature_index() as usize)
            .map_or(Tag::new(b"NULL"), |record| record.feature_tag());
        let alternate_feature = self
            .alternate_feature_with_tag(font_data, tag)
            .map_err(|_| s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR))?;
        s.embed(*new_feature_index)?;

        let feature_offset_pos = s.embed(0_u32)?;
        Offset32::serialize_subset(&alternate_feature, s, plan, (tag, c), feature_offset_pos)
    }
}

/// Subsets the subtables of a lookup. When `UNIFORM_VARIANT` is true (for
/// Extension lookups), all non-null subtables must share the same enum variant
/// (i.e. `extensionLookupType`).
fn subset_lookup_subtables<'a, T, const UNIFORM_VARIANT: bool>(
    subtables: &ArrayOfOffsets<'a, T, Offset16>,
    plan: &Plan,
    s: &mut Serializer,
    args: T::ArgsForSubset,
) -> Result<u16, SerializeErrorFlags>
where
    T: SubsetTable<
            'a,
            ArgsForSubset = (&'a SubsetState, &'a FontRef<'a>, &'a FastHashMap<u16, u16>),
        > + Intersect
        + CountOps
        + FontRead<'a, Args = ()>
        + 'a,
{
    // Any number of offsets can lead to one subtable, and to each of the tables
    // below it, so the subtables are counted as they are visited, and what will
    // be read of a subtable is counted before it is subset. HarfBuzz's sanitizer
    // counts both for all the lookups of the table before it subsets any.
    // ref: <https://github.com/harfbuzz/harfbuzz/blob/136b04439/src/hb-ot-layout-common.hh#L1418-L1452>
    if !s.layout_walk().visit_subtables(subtables.len()) {
        return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
    }
    let mut count = 0_u16;
    let mut expected_variant = None;
    for sub in subtables.iter().filter_map(|table| match table {
        Err(ReadError::NullOffset) => None,
        other => Some(other),
    }) {
        let sub = sub.map_err(|_| s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR))?;
        if UNIFORM_VARIANT {
            let variant = mem::discriminant(&sub);
            if *expected_variant.get_or_insert(variant) != variant {
                return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
            }
        }
        if !s
            .layout_walk()
            .intersects(&sub, &plan.glyphset_gsub)
            .map_err(|_| s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR))?
        {
            continue;
        }
        if !sub.count_ops(s.layout_walk(), &plan.glyphset_gsub) {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
        }
        let snap = s.snapshot();
        let offset_pos = s.embed(0_u16)?;
        match Offset16::serialize_subset(&sub, s, plan, args, offset_pos) {
            Ok(_) => count += 1,
            Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY) => s.revert_snapshot(snap),
            Err(e) => {
                s.revert_snapshot(snap);
                return Err(e);
            }
        }
    }
    Ok(count)
}

pub(crate) fn subset_extension_subtables<'a, T>(
    subtables: &ArrayOfOffsets<'a, T, Offset16>,
    plan: &Plan,
    s: &mut Serializer,
    args: T::ArgsForSubset,
) -> Result<u16, SerializeErrorFlags>
where
    T: SubsetTable<
            'a,
            ArgsForSubset = (&'a SubsetState, &'a FontRef<'a>, &'a FastHashMap<u16, u16>),
        > + Intersect
        + CountOps
        + FontRead<'a, Args = ()>
        + 'a,
{
    subset_lookup_subtables::<T, true>(subtables, plan, s, args)
}

impl<'a, T> SubsetTable<'a> for ArrayOfOffsets<'a, T, Offset16>
where
    T: SubsetTable<
            'a,
            ArgsForSubset = (&'a SubsetState, &'a FontRef<'a>, &'a FastHashMap<u16, u16>),
        > + Intersect
        + CountOps
        + FontRead<'a, Args = ()>
        + 'a,
{
    type ArgsForSubset = T::ArgsForSubset;
    type Output = u16;
    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        args: Self::ArgsForSubset,
    ) -> Result<Self::Output, SerializeErrorFlags> {
        subset_lookup_subtables::<T, false>(self, plan, s, args)
    }
}

impl<
        'a,
        T: FontRead<'a, Args = ()>
            + SubsetTable<
                'a,
                ArgsForSubset = (&'a SubsetState, &'a FontRef<'a>, &'a FastHashMap<u16, u16>),
            >,
    > SubsetTable<'a> for read_fonts::tables::layout::SelectedLookupList<'a, T>
{
    type ArgsForSubset = (&'a SubsetState, &'a FontRef<'a>, &'a FastHashMap<u16, u16>);
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        args: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        match self {
            Self::Original(t) => t.subset(plan, s, args),
            Self::Extended(t) => t.subset(plan, s, args),
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use font_test_data::bebuffer::BeBuffer;
    use read_fonts::{
        tables::{
            gpos::{PairPos, PositionSubtables},
            layout::{SizeParams, StylisticSetParams},
        },
        types::GlyphId,
        FontRef, TableProvider,
    };

    #[test]
    fn intersection_stops_at_broken_coverage() {
        // Glyph 2 states coverage index 0 again, so the one array entry used
        // to be visited once per glyph. The walk stops there, before glyph 3.
        // The last range holds glyphs that aren't retained and the array is
        // long, which makes the glyph set the cheaper side to walk.
        let data = BeBuffer::new()
            .extend([2u16, 4])
            .extend([1u16, 1, 0, 2, 2, 0, 3, 3, 1, 4, 1000, 3]);
        let coverage = CoverageTable::read(data.data().into()).unwrap();
        let glyph_set: IntSet<GlyphId> = (1..4).map(GlyphId::new).collect();
        let glyph_map: Vec<GlyphId> = (0..4).map(GlyphId::new).collect();
        let mut visited = Vec::new();
        for_each_intersected_glyph_and_index::<()>(
            &coverage,
            &glyph_set,
            &glyph_map,
            1000u32,
            |idx, g| {
                visited.push((idx, g.to_u32()));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(visited, [(0, 1)]);
    }

    /// Build a FeatureList where every feature has `tag`, lookup [0], and the
    /// given (optional) FeatureParams bytes.
    fn feature_list_with_params(tag: &[u8; 4], params: &[Option<&[u8]>]) -> Vec<u8> {
        let n = params.len();
        let mut bytes = (n as u16).to_be_bytes().to_vec();
        let mut offset = 2 + n * 6;
        let mut tables = Vec::new();
        for p in params {
            bytes.extend_from_slice(tag);
            bytes.extend_from_slice(&(offset as u16).to_be_bytes());
            // Feature: featureParams offset, lookupIndexCount=1, lookup 0
            let params_offset: u16 = if p.is_some() { 6 } else { 0 };
            let mut table = params_offset.to_be_bytes().to_vec();
            table.extend_from_slice(&[0, 1, 0, 0]);
            table.extend_from_slice(p.unwrap_or_default());
            offset += table.len();
            tables.extend(table);
        }
        bytes.extend(tables);
        bytes
    }

    fn dedup(tag: &[u8; 4], params: &[Option<&[u8]>]) -> Vec<u16> {
        let bytes = feature_list_with_params(tag, params);
        let list = FeatureList::read(FontData::new(&bytes)).unwrap();
        let lookups = [0u16].into_iter().collect();
        let features = (0..params.len() as u16).collect();
        let map = find_duplicate_features(
            &list,
            &lookups,
            features,
            &IntSet::empty(),
            &mut OpsBudget::new(list.offset_data()),
        );
        (0..params.len() as u16).map(|i| map[&i]).collect()
    }

    #[test]
    fn find_duplicate_features_compares_feature_params() {
        // ss01 params: version 0, UINameID
        let ss_a: &[u8] = &[0, 0, 1, 0];
        let ss_b: &[u8] = &[0, 0, 1, 1];
        assert_eq!(
            dedup(b"ss01", &[Some(ss_a), Some(ss_b), Some(ss_a), None]),
            [0, 1, 0, 3]
        );

        // size params: 10 bytes
        let size_a: &[u8] = &[0, 100, 0, 0, 0, 0, 0, 0, 0, 0];
        let size_b: &[u8] = &[0, 120, 0, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(
            dedup(b"size", &[Some(size_a), Some(size_b), Some(size_a)]),
            [0, 1, 0]
        );

        // cv01 params: 14 byte header + 3 bytes per character; differing
        // only in the character array.
        let mut cv_a = vec![0u8; 12];
        cv_a.extend_from_slice(&[0, 1, 0, 0, 0x41]);
        let mut cv_b = cv_a.clone();
        cv_b[16] = 0x42;
        assert_eq!(
            dedup(b"cv01", &[Some(&cv_a), Some(&cv_b), Some(&cv_a)]),
            [0, 1, 0]
        );

        // tags whose params harfbuzz does not compare only need both present
        assert_eq!(
            dedup(b"liga", &[Some(&[1, 2]), Some(&[3, 4]), None]),
            [0, 0, 2]
        );
    }

    #[test]
    fn find_duplicate_features_skips_variable_features() {
        let bytes = feature_list_with_params(b"palt", &[None, None, None]);
        let list = FeatureList::read(FontData::new(&bytes)).unwrap();
        let lookups = [0u16].into_iter().collect();
        let variable = [1u16].into_iter().collect();
        let map = find_duplicate_features(
            &list,
            &lookups,
            (0..3).collect(),
            &variable,
            &mut OpsBudget::new(list.offset_data()),
        );
        assert_eq!(map[&0], 0);
        assert_eq!(map[&1], 1);
        assert_eq!(map[&2], 0);
    }

    /// A cvXX FeatureParams table with no characters.
    fn character_variant_params(name_ids: [u16; 3], num_params: u16, first_param: u16) -> Vec<u8> {
        [
            0,
            name_ids[0],
            name_ids[1],
            name_ids[2],
            num_params,
            first_param,
            0,
        ]
        .iter()
        .flat_map(|v: &u16| v.to_be_bytes())
        .collect()
    }

    fn character_variant_name_ids(bytes: &[u8]) -> Vec<u16> {
        let params = CharacterVariantParams::read(FontData::new(bytes)).unwrap();
        let mut plan = Plan::default();
        params.collect_name_ids(&mut plan);
        plan.name_ids.iter().map(|id| id.to_u16()).collect()
    }

    #[test]
    fn character_variant_name_ids_skip_zero() {
        // Like harfbuzz, a zero label, tooltip or sample text name ID means
        // there is no such name, so name ID 0 isn't retained.
        let bytes = character_variant_params([256, 0, 0], 0, 0);
        assert_eq!(character_variant_name_ids(&bytes), [256]);
    }

    #[test]
    fn character_variant_name_ids_clamp_param_range() {
        // The named parameter IDs run past 0xFFFF: keep the ones that exist
        // instead of letting the range wrap around and drop all of them.
        let bytes = character_variant_params([0, 0, 0], 3, 0xFFFE);
        assert_eq!(character_variant_name_ids(&bytes), [0xFFFE, 0xFFFF]);

        let bytes = character_variant_params([0, 0, 0], 3, 300);
        assert_eq!(character_variant_name_ids(&bytes), [300, 301, 302]);
    }

    #[test]
    fn test_subset_gpos_classdefs() {
        let font = FontRef::new(include_bytes!("../test-data/fonts/AdobeVFPrototype.otf")).unwrap();
        let gpos = font.gpos().unwrap();
        let gpos_lookup = gpos.lookup_list().unwrap().lookups().get(0).unwrap();

        let Ok(PositionSubtables::Pair(subtables)) = gpos_lookup.subtables() else {
            panic!("invalid lookup!")
        };
        let Ok(PairPos::Format2(pair_pos2)) = subtables.get(1) else {
            panic!("invalid lookup!")
        };

        let class_def1 = pair_pos2.class_def1().unwrap();
        let class_def2 = pair_pos2.class_def2().unwrap();
        let coverage = pair_pos2.coverage().unwrap();

        let mut plan = Plan::default();
        plan.glyphset_gsub.insert(GlyphId::NOTDEF);
        plan.glyphset_gsub.insert(GlyphId::from(34_u32));
        plan.glyphset_gsub.insert(GlyphId::from(35_u32));

        plan.glyph_map_gsub = vec![INVALID_GID; 36];
        plan.glyph_map_gsub[0] = GlyphId::NOTDEF;
        plan.glyph_map_gsub[34] = GlyphId::from(1_u32);
        plan.glyph_map_gsub[35] = GlyphId::from(2_u32);

        let mut s = Serializer::new(1024).unwrap();
        assert_eq!(s.start_serialize(), Ok(()));
        //test ClassDef1: remap_class: true, keep_empty_table: true, use_class_zero: true, use glyph_filter:Some(&Coverage)
        let ret = class_def1.subset(
            &plan,
            &mut s,
            &ClassDefSubsetStruct {
                remap_class: true,
                keep_empty_table: true,
                use_class_zero: true,
                glyph_filter: Some(&coverage),
            },
        );
        assert!(ret.is_ok());
        assert!(!s.in_error());
        s.end_serialize();

        let subsetted_data = s.copy_bytes();
        let expected_bytes: [u8; 8] = [0x00, 0x01, 0x00, 0x02, 0x00, 0x01, 0x00, 0x01];
        assert_eq!(subsetted_data, expected_bytes);

        let ret_hashmap = ret.unwrap().unwrap();
        assert_eq!(ret_hashmap.len(), 2);
        assert_eq!(ret_hashmap.get(&2), Some(&0));
        assert_eq!(ret_hashmap.get(&44), Some(&1));

        // test subset ClassDef2:
        // remap_class: true, keep_empty_table: true, use_class_zero: false, no glyph_filter: None
        let mut s = Serializer::new(1024).unwrap();
        assert_eq!(s.start_serialize(), Ok(()));
        let ret = class_def2.subset(
            &plan,
            &mut s,
            &ClassDefSubsetStruct {
                remap_class: true,
                keep_empty_table: true,
                use_class_zero: false,
                glyph_filter: None,
            },
        );
        assert!(ret.is_ok());
        assert!(!s.in_error());
        s.end_serialize();

        let subsetted_data = s.copy_bytes();
        let expected_bytes: [u8; 10] = [0x00, 0x01, 0x00, 0x01, 0x00, 0x02, 0x00, 0x02, 0x00, 0x01];
        assert_eq!(subsetted_data, expected_bytes);

        let ret_hashmap = ret.unwrap().unwrap();
        assert_eq!(ret_hashmap.len(), 3);
        assert_eq!(ret_hashmap.get(&0), Some(&0));
        assert_eq!(ret_hashmap.get(&1), Some(&1));
        assert_eq!(ret_hashmap.get(&5), Some(&2));
    }

    // An empty ClassDefFormat1 assigns class 0 to every glyph. Subsetting one
    // with start_glyph_id == 0 used to overflow computing the end glyph.
    // <https://github.com/googlefonts/fontations/issues/2142>
    #[test]
    fn test_subset_empty_classdef1() {
        use read_fonts::{tables::layout::ClassDefFormat1, FontData, FontRead};

        let mut plan = Plan::default();
        plan.glyphset_gsub.insert(GlyphId::NOTDEF);
        plan.glyphset_gsub.insert(GlyphId::from(1_u32));
        plan.glyph_map_gsub = vec![INVALID_GID; 2];
        plan.glyph_map_gsub[0] = GlyphId::NOTDEF;
        plan.glyph_map_gsub[1] = GlyphId::from(1_u32);

        // format = 1, start_glyph_id, glyph_count = 0. A zero start glyph is
        // the case that overflowed; a non-zero one must behave the same.
        for start_glyph in [0u8, 60] {
            let bytes: [u8; 6] = [0, 1, 0, start_glyph, 0, 0];
            let class_def = ClassDefFormat1::read(FontData::new(&bytes)).unwrap();

            let mut s = Serializer::new(1024).unwrap();
            assert_eq!(s.start_serialize(), Ok(()));
            let ret = class_def.subset(
                &plan,
                &mut s,
                &ClassDefSubsetStruct {
                    remap_class: true,
                    keep_empty_table: true,
                    use_class_zero: true,
                    glyph_filter: None,
                },
            );
            assert!(ret.is_ok(), "start_glyph {start_glyph}");
            assert!(!s.in_error(), "start_glyph {start_glyph}");
            s.end_serialize();

            // no glyph has a non-zero class, so the output is an empty ClassDef
            let subsetted_data = s.copy_bytes();
            let expected_bytes: [u8; 4] = [0x00, 0x02, 0x00, 0x00];
            assert_eq!(subsetted_data, expected_bytes, "start_glyph {start_glyph}");

            // and it is reported as empty when the caller doesn't want empties
            let mut s = Serializer::new(1024).unwrap();
            assert_eq!(s.start_serialize(), Ok(()));
            let ret = class_def.subset(
                &plan,
                &mut s,
                &ClassDefSubsetStruct {
                    remap_class: true,
                    keep_empty_table: false,
                    use_class_zero: true,
                    glyph_filter: None,
                },
            );
            assert_eq!(
                ret.err(),
                Some(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY),
                "start_glyph {start_glyph}"
            );
        }
    }

    #[test]
    fn test_subset_gdef_glyph_classdef() {
        let font = FontRef::new(include_bytes!(
            "../test-data/fonts/IndicTestHowrah-Regular.ttf"
        ))
        .unwrap();
        let gdef = font.gdef().unwrap();
        let glyph_class_def = gdef.glyph_class_def().unwrap().unwrap();

        let mut plan = Plan::default();
        plan.glyphset_gsub.insert(GlyphId::NOTDEF);
        plan.glyphset_gsub.insert(GlyphId::from(68_u32));

        plan.glyph_map_gsub = vec![INVALID_GID; 69];
        plan.glyph_map_gsub[0] = GlyphId::NOTDEF;
        plan.glyph_map_gsub[68] = GlyphId::from(1_u32);

        let mut s = Serializer::new(1024).unwrap();
        assert_eq!(s.start_serialize(), Ok(()));
        //remap_class: false, keep_empty_table: false, use_class_zero: true, no glyph_filter:None
        let ret = glyph_class_def.subset(
            &plan,
            &mut s,
            &ClassDefSubsetStruct {
                remap_class: false,
                keep_empty_table: false,
                use_class_zero: true,
                glyph_filter: None,
            },
        );
        assert!(ret.is_ok());
        assert!(ret.unwrap().is_none());

        assert!(!s.in_error());
        s.end_serialize();

        let subsetted_data = s.copy_bytes();
        let expected_bytes: [u8; 8] = [0x00, 0x01, 0x00, 0x01, 0x00, 0x01, 0x00, 0x01];
        assert_eq!(subsetted_data, expected_bytes);
    }

    #[test]
    fn test_subset_coverage_format2_to_format1() {
        let font = FontRef::new(include_bytes!(
            "../test-data/fonts/IndicTestHowrah-Regular.ttf"
        ))
        .unwrap();
        let gdef = font.gdef().unwrap();
        let attach_list = gdef.attach_list().unwrap().unwrap();
        let coverage = attach_list.coverage().unwrap();

        let mut plan = Plan {
            font_num_glyphs: 611,
            ..Default::default()
        };
        plan.glyphset_gsub.insert(GlyphId::NOTDEF);
        plan.glyphset_gsub.insert(GlyphId::from(68_u32));

        plan.glyph_map_gsub = vec![INVALID_GID; 69];
        plan.glyph_map_gsub[0] = GlyphId::NOTDEF;
        plan.glyph_map_gsub[68] = GlyphId::from(3_u32);

        let mut s = Serializer::new(1024).unwrap();
        assert_eq!(s.start_serialize(), Ok(()));
        let ret = coverage.subset(&plan, &mut s, ());
        assert!(ret.is_ok());

        assert!(!s.in_error());
        s.end_serialize();

        let subsetted_data = s.copy_bytes();
        let expected_bytes: [u8; 6] = [0x00, 0x01, 0x00, 0x01, 0x00, 0x03];
        assert_eq!(subsetted_data, expected_bytes);
    }

    #[test]
    fn test_subset_coverage_stops_at_broken_ranges() {
        use font_test_data::bebuffer::BeBuffer;
        use write_fonts::types::Uint24;

        let mut plan = Plan {
            font_num_glyphs: 32,
            ..Default::default()
        };
        plan.glyph_map_gsub = (0..32u32).map(GlyphId::new).collect();
        for g in 0..32u32 {
            plan.glyphset_gsub.insert(GlyphId::new(g));
        }

        // Overlapping: (1..=3), (1..=3), (10..=12) -> stops at the overlap.
        // Reversed: (1..=3), (5..=2), (10..=12) -> stops at the reversed range.
        let cases: [&[(u32, u32)]; 2] = [&[(1, 3), (1, 3), (10, 12)], &[(1, 3), (5, 2), (10, 12)]];
        for ranges in cases {
            let mut cov2 = BeBuffer::new().extend([2u16, ranges.len() as u16]);
            let mut cov4 = BeBuffer::new()
                .push(4u16)
                .push(Uint24::new(ranges.len() as u32));
            for &(start, end) in ranges {
                cov2 = cov2.extend([start as u16, end as u16, 0]);
                cov4 = cov4
                    .push(Uint24::new(start))
                    .push(Uint24::new(end))
                    .push(Uint24::new(0));
            }
            for bytes in [cov2.to_vec(), cov4.to_vec()] {
                let coverage = CoverageTable::read(FontData::new(&bytes)).unwrap();
                let mut s = Serializer::new(1024).unwrap();
                s.start_serialize().unwrap();
                coverage.subset(&plan, &mut s, ()).unwrap();
                s.end_serialize();
                let out = s.copy_bytes();
                let subset = CoverageTable::read(FontData::new(&out)).unwrap();
                assert_eq!(
                    subset.iter().collect::<Vec<_>>(),
                    [1, 2, 3].map(GlyphId::new)
                );
            }
        }
    }

    #[test]
    fn test_serialize_coverage_format2_glyph_0_after_glyph_65535() {
        // Unsorted glyph lists reach the serializer as written in the font.
        // 0xFFFF + 1 must start a new range, not wrap to 0 and swallow the rest.
        let glyphs: Vec<_> = [0xFFFF_u32, 0, 1, 2, 3, 4, 5].map(GlyphId::new).into();
        let mut s = Serializer::new(1024).unwrap();
        assert_eq!(s.start_serialize(), Ok(()));
        assert_eq!(CoverageTable::serialize(&mut s, &glyphs), Ok(()));
        assert!(!s.in_error());
        s.end_serialize();

        let data = s.copy_bytes();
        let coverage = CoverageTable::read(FontData::new(&data)).unwrap();
        assert_eq!(coverage.coverage_format(), 2);
        // the ranges are sorted, and every glyph has the coverage index of its place in the list
        for (index, glyph) in glyphs.iter().enumerate() {
            assert_eq!(coverage.get(*glyph), Some(index as u32));
        }
    }

    // A glyph map that reorders the glyphs gives an unsorted glyph list. It is written as ranges
    // sorted by first glyph, in which every glyph keeps the coverage index of its place in the
    // list, so that the arrays that go with the Coverage table need no reordering.
    #[test]
    fn test_serialize_coverage_unsorted_glyphs() {
        // (glyphs, format of the Coverage table)
        for (glyphs, format) in [
            (vec![7_u32, 1, 2, 3, 4, 5, 6], 2),
            // few enough glyphs for an array of glyphs, which has no room for the indices
            (vec![5, 3], 2),
            (vec![3, 5, 4], 2),
            (vec![70000, 65536, 65537], 4),
            (vec![65536, 3], 4),
            // sorted lists are written as before
            (vec![3, 5], 1),
            (vec![1, 2, 3, 4, 5, 6, 8], 2),
            (vec![65536, 70000], 3),
        ] {
            let glyphs: Vec<_> = glyphs.into_iter().map(GlyphId::new).collect();
            let mut s = Serializer::new(1024).unwrap();
            assert_eq!(s.start_serialize(), Ok(()));
            // something else comes first, so that the table doesn't start the buffer
            assert_eq!(s.embed(0xFFFF_u16), Ok(0));
            assert_eq!(CoverageTable::serialize(&mut s, &glyphs), Ok(()));
            assert!(!s.in_error());
            s.end_serialize();

            let data = s.copy_bytes();
            let coverage = CoverageTable::read(FontData::new(&data[2..])).unwrap();
            assert_eq!(coverage.coverage_format(), format, "{glyphs:?}");
            for (index, glyph) in glyphs.iter().enumerate() {
                assert_eq!(coverage.get(*glyph), Some(index as u32), "{glyphs:?}");
            }
            let mut sorted_glyphs = glyphs.clone();
            sorted_glyphs.sort();
            assert_eq!(coverage.iter().collect::<Vec<_>>(), sorted_glyphs);
        }
    }

    #[test]
    fn test_subset_coverage_format1() {
        let font = FontRef::new(include_bytes!("../test-data/fonts/AdobeVFPrototype.otf")).unwrap();
        let gpos = font.gpos().unwrap();
        let gpos_lookup = gpos.lookup_list().unwrap().lookups().get(0).unwrap();

        let Ok(PositionSubtables::Pair(subtables)) = gpos_lookup.subtables() else {
            panic!("invalid lookup!")
        };
        let Ok(PairPos::Format1(pair_pos1)) = subtables.get(0) else {
            panic!("invalid lookup!")
        };

        let coverage = pair_pos1.coverage().unwrap();

        let mut plan = Plan {
            font_num_glyphs: 313,
            ..Default::default()
        };
        plan.glyphset_gsub.insert(GlyphId::NOTDEF);
        plan.glyphset_gsub.insert(GlyphId::from(34_u32));
        plan.glyphset_gsub.insert(GlyphId::from(35_u32));
        plan.glyphset_gsub.insert(GlyphId::from(36_u32));
        plan.glyphset_gsub.insert(GlyphId::from(56_u32));

        plan.glyph_map_gsub = vec![INVALID_GID; 57];
        plan.glyph_map_gsub[0] = GlyphId::NOTDEF;
        plan.glyph_map_gsub[34] = GlyphId::from(1_u32);
        plan.glyph_map_gsub[35] = GlyphId::from(2_u32);
        plan.glyph_map_gsub[36] = GlyphId::from(3_u32);
        plan.glyph_map_gsub[56] = GlyphId::from(4_u32);

        let mut s = Serializer::new(1024).unwrap();
        assert_eq!(s.start_serialize(), Ok(()));
        let ret = coverage.subset(&plan, &mut s, ());
        assert!(ret.is_ok());
        assert!(!s.in_error());
        s.end_serialize();

        let subsetted_data = s.copy_bytes();
        let expected_bytes: [u8; 8] = [0x00, 0x01, 0x00, 0x02, 0x00, 0x02, 0x00, 0x04];
        assert_eq!(subsetted_data, expected_bytes);
    }

    #[test]
    fn test_singlepos_closure_lookups() {
        let font = FontRef::new(include_bytes!(
            "../test-data/fonts/gpos_chaining1_multiple_subrules_f1.otf"
        ))
        .unwrap();
        let gpos_lookup_list = font.gpos().unwrap().lookup_list().unwrap();
        let max_ops = max_ops(gpos_lookup_list.offset_data().len());
        let mut lookup_indices = IntSet::empty();
        lookup_indices.insert(1_u16);

        let mut glyphs = IntSet::empty();
        // glyphs set doesn't intersect with any subtable in lookup index=1, lookup_indices set will be emptied
        glyphs.insert(GlyphId::from(3_u32));
        assert!(gpos_lookup_list
            .closure_lookups(&glyphs, &mut lookup_indices, max_ops)
            .is_ok());
        assert!(lookup_indices.is_empty());

        //reset
        lookup_indices.insert(1);
        glyphs.clear();

        // make glyphs intersect with lookup index=1
        glyphs.insert(GlyphId::from(48_u32));

        // no new lookup indices are added, lookup_indices set remains the same
        assert!(gpos_lookup_list
            .closure_lookups(&glyphs, &mut lookup_indices, max_ops)
            .is_ok());
        assert_eq!(lookup_indices.len(), 1);
        assert!(lookup_indices.contains(1_u16));
    }

    #[test]
    fn test_context_format1_closure_lookups() {
        let font = FontRef::new(include_bytes!(
            "../test-data/fonts/gpos_chaining1_multiple_subrules_f1.otf"
        ))
        .unwrap();
        let gpos_lookup_list = font.gpos().unwrap().lookup_list().unwrap();
        let max_ops = max_ops(gpos_lookup_list.offset_data().len());
        let mut lookup_indices = IntSet::empty();
        lookup_indices.insert(4_u16);

        let mut glyphs = IntSet::empty();
        // glyphs set doesn't intersect with any subtable in lookup index=4, lookup_indices set will be emptied
        glyphs.insert(GlyphId::from(3_u32));
        assert!(gpos_lookup_list
            .closure_lookups(&glyphs, &mut lookup_indices, max_ops)
            .is_ok());
        assert!(lookup_indices.is_empty());

        //reset
        lookup_indices.insert(4);
        glyphs.clear();

        // make glyphs intersect with subtable index=1
        // input coverage glyph
        glyphs.insert(GlyphId::from(49_u32));
        // backtrack glyph
        glyphs.insert(GlyphId::from(48_u32));
        // input glyph
        glyphs.insert(GlyphId::from(50_u32));
        // lookahead glyph
        glyphs.insert(GlyphId::from(51_u32));

        assert!(gpos_lookup_list
            .closure_lookups(&glyphs, &mut lookup_indices, max_ops)
            .is_ok());
        assert_eq!(lookup_indices.len(), 2);
        assert!(lookup_indices.contains(4_u16));
        assert!(lookup_indices.contains(1_u16));
    }

    #[test]
    fn test_context_format2_closure_lookups() {
        let font = FontRef::new(include_bytes!(
            "../test-data/fonts/gpos_chaining2_multiple_subrules_f1.otf"
        ))
        .unwrap();
        let gpos_lookup_list = font.gpos().unwrap().lookup_list().unwrap();
        let max_ops = max_ops(gpos_lookup_list.offset_data().len());
        let mut lookup_indices = IntSet::empty();
        lookup_indices.insert(4_u16);

        let mut glyphs = IntSet::empty();
        // glyphs set doesn't intersect with any subtable in lookup index=4, lookup_indices set will be emptied
        glyphs.insert(GlyphId::from(47_u32));
        assert!(gpos_lookup_list
            .closure_lookups(&glyphs, &mut lookup_indices, max_ops)
            .is_ok());
        assert!(lookup_indices.is_empty());

        //reset
        lookup_indices.insert(4);
        glyphs.clear();

        // make glyphs intersect with subtable index=1
        // input coverage glyph
        glyphs.insert(GlyphId::from(49_u32));
        glyphs.insert(GlyphId::from(50_u32));
        // backtrack glyph
        glyphs.insert(GlyphId::from(48_u32));
        // lookahead glyph
        glyphs.insert(GlyphId::from(51_u32));
        glyphs.insert(GlyphId::from(52_u32));

        assert!(gpos_lookup_list
            .closure_lookups(&glyphs, &mut lookup_indices, max_ops)
            .is_ok());
        assert_eq!(lookup_indices.len(), 2);
        assert!(lookup_indices.contains(4_u16));
        assert!(lookup_indices.contains(1_u16));
    }

    #[test]
    fn test_context_format3_closure_lookups() {
        let font = FontRef::new(include_bytes!("../test-data/fonts/Amiri-Regular.ttf")).unwrap();
        let gpos_lookup_list = font.gpos().unwrap().lookup_list().unwrap();
        let max_ops = max_ops(gpos_lookup_list.offset_data().len());
        let mut lookup_indices = IntSet::empty();
        lookup_indices.insert(2_u16);

        let mut glyphs = IntSet::empty();
        // glyphs set doesn't intersect with any subtable in lookup index=2, lookup_indices set will be emptied
        glyphs.insert(GlyphId::from(3_u32));
        assert!(gpos_lookup_list
            .closure_lookups(&glyphs, &mut lookup_indices, max_ops)
            .is_ok());
        assert!(lookup_indices.is_empty());

        //reset
        lookup_indices.insert(2);
        glyphs.clear();

        // make glyphs intersect with subtable index=0
        // input glyph
        glyphs.insert(GlyphId::from(6053_u32));
        // lookahead glyph
        glyphs.insert(GlyphId::from(580_u32));

        // make glyphs intersect with subtable index=2
        // input glyph
        glyphs.insert(GlyphId::from(2033_u32));
        // lookahead glyph
        glyphs.insert(GlyphId::from(435_u32));

        assert!(gpos_lookup_list
            .closure_lookups(&glyphs, &mut lookup_indices, max_ops)
            .is_ok());
        assert_eq!(lookup_indices.len(), 3);
        assert!(lookup_indices.contains(3_u16));
        assert!(lookup_indices.contains(4_u16));
    }

    #[test]
    fn test_subset_script_list() {
        use read_fonts::tables::gpos::Gpos;
        let font = FontRef::new(include_bytes!("../test-data/fonts/Amiri-Regular.ttf")).unwrap();
        let gpos_script_list = font.gpos().unwrap().script_list().unwrap();

        let mut plan = Plan::default();
        plan.gpos_features_w_duplicates.insert(0_u16, 0_u16);
        plan.gpos_features_w_duplicates.insert(2_u16, 1_u16);

        plan.layout_scripts.invert();

        let mut s = Serializer::new(1024).unwrap();
        assert_eq!(s.start_serialize(), Ok(()));

        let mut c = SubsetLayoutContext::new(Gpos::TAG, font.gpos().unwrap().offset_data());
        gpos_script_list.subset(&plan, &mut s, &mut c).unwrap();
        assert!(!s.in_error());
        s.end_serialize();

        let subsetted_data = s.copy_bytes();
        let expected_data: [u8; 58] = [
            0x00, 0x03, 0x44, 0x46, 0x4c, 0x54, 0x00, 0x2c, 0x61, 0x72, 0x61, 0x62, 0x00, 0x20,
            0x6c, 0x61, 0x74, 0x6e, 0x00, 0x14, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0xff, 0xff,
            0x00, 0x01, 0x00, 0x01, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0xff, 0xff, 0x00, 0x01,
            0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0xff, 0xff, 0x00, 0x02, 0x00, 0x00,
            0x00, 0x01,
        ];

        assert_eq!(subsetted_data, expected_data);
    }

    #[test]
    fn test_subset_feature_list() {
        use read_fonts::tables::gpos::Gpos;
        let font = FontRef::new(include_bytes!("../test-data/fonts/Amiri-Regular.ttf")).unwrap();
        let gpos_feature_list = font.gpos().unwrap().feature_list().unwrap();

        let mut plan = Plan::default();
        plan.gpos_features.insert(0_u16, 0_u16);
        plan.gpos_features.insert(2_u16, 1_u16);

        plan.gpos_lookups.insert(82, 1);
        plan.gpos_lookups.insert(57, 0);

        let mut s = Serializer::new(1024).unwrap();
        assert_eq!(s.start_serialize(), Ok(()));

        let mut c = SubsetLayoutContext::new(Gpos::TAG, font.gpos().unwrap().offset_data());
        gpos_feature_list.subset(&plan, &mut s, &mut c).unwrap();
        assert!(!s.in_error());
        s.end_serialize();

        let subsetted_data = s.copy_bytes();
        let expected_data: [u8; 26] = [
            0x00, 0x02, 0x63, 0x75, 0x72, 0x73, 0x00, 0x14, 0x6b, 0x65, 0x72, 0x6e, 0x00, 0x0e,
            0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00,
        ];

        assert_eq!(subsetted_data, expected_data);
    }

    #[test]
    fn test_subset_lookup_list_with_shared_offsets() {
        use read_fonts::tables::gsub::SubstitutionLookup;
        let font = FontRef::new(include_bytes!("../test-data/fonts/Amiri-Regular.ttf")).unwrap();
        // The first two lookup offsets name one lookup. Its first and last subtable
        // offsets name a subtable for glyph 1, the other two a subtable for glyph 5.
        // The third lookup has the subtable for glyph 1 only.
        let data: [u8; 54] = [
            0x00, 0x03, 0x00, 0x08, 0x00, 0x08, 0x00, 0x16, 0x00, 0x01, 0x00, 0x00, 0x00, 0x04,
            0x00, 0x16, 0x00, 0x22, 0x00, 0x22, 0x00, 0x16, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01,
            0x00, 0x08, 0x00, 0x01, 0x00, 0x06, 0x00, 0x01, 0x00, 0x01, 0x00, 0x01, 0x00, 0x01,
            0x00, 0x01, 0x00, 0x06, 0x00, 0x01, 0x00, 0x01, 0x00, 0x01, 0x00, 0x05,
        ];
        let lookup_list = LookupList::<SubstitutionLookup>::read(FontData::new(&data)).unwrap();

        let mut plan = Plan {
            glyph_map_gsub: (0..3_u32).map(GlyphId::new).collect(),
            ..Default::default()
        };
        plan.glyphset_gsub.extend((0..3_u32).map(GlyphId::new));
        plan.gsub_lookups.extend((0..3).map(|i| (i, i)));

        let mut s = Serializer::new(1024).unwrap();
        assert_eq!(s.start_serialize(), Ok(()));

        let subset_state = SubsetState::default();
        lookup_list
            .subset(&plan, &mut s, (&subset_state, &font, &plan.gsub_lookups))
            .unwrap();
        assert!(!s.in_error());
        s.end_serialize();

        let subsetted_data = s.copy_bytes();
        // Glyph 5 is not retained, so the three lookups keep 2, 2 and 1 subtables,
        // all of which are the same object.
        let expected_data: [u8; 38] = [
            0x00, 0x03, 0x00, 0x10, 0x00, 0x10, 0x00, 0x08, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01,
            0x00, 0x12, 0x00, 0x01, 0x00, 0x00, 0x00, 0x02, 0x00, 0x0a, 0x00, 0x0a, 0x00, 0x01,
            0x00, 0x06, 0x00, 0x01, 0x00, 0x01, 0x00, 0x01, 0x00, 0x01,
        ];

        assert_eq!(subsetted_data, expected_data);
    }

    // A FeatureVariations table whose `count` records all point at one
    // FeatureTableSubstitution, whose `count` records all point at one
    // alternate Feature for feature 3 listing lookups `0..count`.
    fn feature_variations_with_shared_tables(count: u16) -> Vec<u8> {
        let n = u32::from(count);
        let mut buf = BeBuffer::new().extend([1_u16, 0]).push(n);
        for _ in 0..n {
            buf = buf.extend([0, 8 + 8 * n]);
        }
        buf = buf.extend([1_u16, 0, count]);
        for _ in 0..n {
            buf = buf.push(3_u16).push(6 + 6 * n);
        }
        buf.extend([0, count]).extend(0..count).to_vec()
    }

    #[test]
    fn feature_variations_walks_are_bounded_by_table_size() {
        let bytes = feature_variations_with_shared_tables(4);
        let table = FeatureVariations::read(FontData::new(&bytes)).unwrap();
        let retained = [3_u16].into_iter().collect();
        assert!(collect_features_with_retained_subs(
            &table,
            &retained,
            &mut OpsBudget::new(table.offset_data())
        )
        .iter()
        .eq([3]));
        assert!(
            collect_variable_feature_indices(&table, &mut OpsBudget::new(table.offset_data()))
                .iter()
                .eq([3])
        );

        // 200 * 200 reads of a 404 byte Feature: far more than the table's
        // budget, so the walks give up instead of reading every path.
        let bytes = feature_variations_with_shared_tables(200);
        let table = FeatureVariations::read(FontData::new(&bytes)).unwrap();
        let retained = [199_u16].into_iter().collect();
        let mut budget = OpsBudget::new(table.offset_data());
        assert!(collect_features_with_retained_subs(&table, &retained, &mut budget).is_empty());
        assert!(budget.exceeded);
        // The budget is that of the whole GSUB or GPOS table, as in HarfBuzz:
        // below a table of 300,000 bytes the same walk finishes.
        let mut budget = OpsBudget::new(FontData::new(&[0; 300_000]));
        assert!(
            collect_features_with_retained_subs(&table, &retained, &mut budget)
                .iter()
                .eq([3])
        );
        assert!(!budget.exceeded);
        // and every feature is treated as variable, so none is deduplicated
        let variable =
            collect_variable_feature_indices(&table, &mut OpsBudget::new(table.offset_data()));
        assert!(variable.contains(0) && variable.contains(u16::MAX));
    }

    #[test]
    fn feature_variations_name_ids_of_shared_params() {
        let feature_list = BeBuffer::new()
            .push(4_u16)
            .extend(*b"cv01\0\0cv02\0\0cv03\0\0ss01\0\0")
            .to_vec();
        let feature_list = FeatureList::read(FontData::new(&feature_list)).unwrap();
        // Two FeatureVariationRecords share one FeatureTableSubstitution. The
        // alternates of cv01 (listed twice) and cv02 are different Features
        // that share one FeatureParams table, cv03 has its own, and ss01
        // shares the alternate of cv02.
        let bytes = BeBuffer::new()
            .extend([1_u16, 0])
            .extend([2_u32, 0, 24, 0, 24])
            .extend([1_u16, 0, 5])
            .extend([0_u16, 0, 36, 0, 0, 36, 1, 0, 40, 2, 0, 44, 3, 0, 40])
            // the alternate Features, without lookups, and their FeatureParams
            .extend([12_u16, 0, 8, 0, 18, 0])
            .extend(character_variant_params([0, 257, 0], 2, 300))
            .extend(character_variant_params([256, 0, 0], 1, 400))
            .to_vec();
        let table = FeatureVariations::read(FontData::new(&bytes)).unwrap();

        let mut plan = Plan::default();
        plan.gsub_features.extend((0..4).map(|i| (i, i)));
        let mut budget = OpsBudget::new(table.offset_data());
        let mut visited_params = IntSet::empty();
        collect_feature_variations_name_ids(
            &table,
            feature_list.feature_records(),
            &plan.gsub_features,
            table.offset_data().as_bytes().as_ptr() as usize,
            &mut visited_params,
            &mut plan.name_ids,
            &mut budget,
        );
        assert!(!budget.exceeded);
        assert_eq!(visited_params.len(), 2);
        // Each params table is collected, however often it is reached. The
        // shared one is also read as the StylisticSetParams of ss01, whose UI
        // name ID is the zero that cvXX has for its label.
        let name_ids = plan.name_ids.iter().map(|id| id.to_u16());
        assert!(name_ids.eq([0, 256, 257, 300, 301, 400]));
    }

    // A FeatureList whose `count` liga records all point at one Feature that
    // lists lookups `0..lookup_count`.
    fn feature_list_with_shared_feature(count: u16, lookup_count: u16) -> Vec<u8> {
        let mut buf = BeBuffer::new().push(count);
        for _ in 0..count {
            buf = buf.push(Tag::new(b"liga")).push(2 + 6 * count);
        }
        buf.extend([0, lookup_count])
            .extend(0..lookup_count)
            .to_vec()
    }

    #[test]
    fn prune_features_is_bounded_by_table_size() {
        let lookups: IntSet<u16> = [399_u16].into_iter().collect();
        let bytes = feature_list_with_shared_feature(4, 400);
        let list = FeatureList::read(FontData::new(&bytes)).unwrap();
        let features = prune_features(
            &list,
            &IntSet::empty(),
            &lookups,
            (0..4).collect(),
            &mut OpsBudget::new(list.offset_data()),
        );
        assert!(features.iter().eq(0..4));

        // 400 reads of an 804 byte Feature exceed the budget of a 3206 byte
        // list, so the remaining features are dropped.
        let bytes = feature_list_with_shared_feature(400, 400);
        let list = FeatureList::read(FontData::new(&bytes)).unwrap();
        let features = prune_features(
            &list,
            &IntSet::empty(),
            &lookups,
            (0..400).collect(),
            &mut OpsBudget::new(list.offset_data()),
        );
        assert!(!features.is_empty() && features.len() < 400);
        assert!(features.iter().eq(0..features.len() as u16));
    }

    #[test]
    fn find_duplicate_features_is_bounded_by_table_size() {
        let lookups: IntSet<u16> = (0..400).collect();
        let bytes = feature_list_with_shared_feature(4, 400);
        let list = FeatureList::read(FontData::new(&bytes)).unwrap();
        let map = find_duplicate_features(
            &list,
            &lookups,
            (0..4).collect(),
            &IntSet::empty(),
            &mut OpsBudget::new(list.offset_data()),
        );
        assert!((0..4).all(|i| map[&i] == 0));

        // 400 reads of the shared 804 byte Feature exceed the budget of a 3206
        // byte table; once it is spent the remaining features are kept distinct.
        let bytes = feature_list_with_shared_feature(400, 400);
        let list = FeatureList::read(FontData::new(&bytes)).unwrap();
        let map = find_duplicate_features(
            &list,
            &lookups,
            (0..400).collect(),
            &IntSet::empty(),
            &mut OpsBudget::new(list.offset_data()),
        );
        assert_eq!(map.len(), 400);
        assert_eq!(map[&1], 0);
        assert_eq!(map[&399], 399);

        // They are within the budget of a 6000 byte table, which HarfBuzz's
        // sanitizer accepts: every feature is counted once and deduplicated.
        let map = find_duplicate_features(
            &list,
            &lookups,
            (0..400).collect(),
            &IntSet::empty(),
            &mut OpsBudget::new(FontData::new(&[0; 6000])),
        );
        assert!((0..400).all(|i| map[&i] == 0));
    }

    #[test]
    fn find_duplicate_features_does_not_compare_every_pair() {
        // 2000 distinct liga features, each with its own lookup. Comparing
        // every pair would read far more than the list's budget allows and
        // stop deduplicating, so the later duplicates would be missed.
        let count = 2000_u16;
        let mut buf = BeBuffer::new().push(count + 1);
        for i in 0..=count {
            let feature = i.min(count - 1);
            buf = buf
                .push(Tag::new(b"liga"))
                .push(2 + 6 * (count + 1) + 6 * feature);
        }
        for i in 0..count {
            buf = buf.extend([0, 1, i]);
        }
        let bytes = buf.to_vec();
        let list = FeatureList::read(FontData::new(&bytes)).unwrap();
        let lookups: IntSet<u16> = (0..count).collect();
        let map = find_duplicate_features(
            &list,
            &lookups,
            (0..=count).collect(),
            &IntSet::empty(),
            &mut OpsBudget::new(list.offset_data()),
        );
        assert!((0..count).all(|i| map[&i] == i));
        assert_eq!(map[&count], count - 1);
    }

    #[test]
    fn test_subset_coverage_ops_budget() {
        // One range of all the 65535 glyphs of the font, which the 2^28 units of a table's
        // budget pay for 4096 times.
        let data = BeBuffer::new().extend([2u16, 1, 0, 0xFFFE, 0]);
        let coverage = CoverageTable::read(FontData::new(&data)).unwrap();
        let plan = Plan {
            font_num_glyphs: 0xFFFF,
            ..Default::default()
        };
        let mut s = Serializer::new(1024).unwrap();
        s.start_serialize().unwrap();
        for _ in 0..4096 {
            assert_eq!(
                coverage.subset(&plan, &mut s, ()),
                Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY)
            );
        }
        assert!(!s.in_error());
        assert!(coverage.subset(&plan, &mut s, ()).is_err());
        assert!(s.in_error());
    }

    #[test]
    fn test_subset_single_lookup_ops_budget() {
        use crate::{subset_font, SubsetFlags, SubsetState};
        use read_fonts::{
            tables::{
                gpos::{Gpos, SinglePosFormat1},
                gsub::{Gsub, SingleSubstFormat1},
            },
            FontRef, TopLevelTable,
        };
        use write_fonts::FontBuilder;

        // 256 shared subtables each covering 65535 glyphs in one range: a
        // sparse subset (glyph 0) succeeds rather than failing in count_ops.
        let build_font = |tag: Tag, subtable: &[u8]| -> Vec<u8> {
            let count = 256u16;
            let script_list = BeBuffer::new()
                .push(1u16)
                .push(Tag::new(b"DFLT"))
                .extend([8u16, 4, 0, 0, 0xFFFF, 1, 0])
                .to_vec();
            let feature_list = BeBuffer::new()
                .push(1u16)
                .push(Tag::new(b"kern"))
                .extend([8u16, 0, 1, 0])
                .to_vec();
            let sub_off = 6 + 2 * count;
            let mut lookup = BeBuffer::new()
                .extend([1u16, 0, count])
                .extend(std::iter::repeat_n(sub_off, usize::from(count)))
                .to_vec();
            lookup.extend_from_slice(subtable);
            let sl = 10u16;
            let fl = sl + script_list.len() as u16;
            let ll = fl + feature_list.len() as u16;
            let mut tbl = BeBuffer::new().extend([1u16, 0, sl, fl, ll]).to_vec();
            tbl.extend(script_list);
            tbl.extend(feature_list);
            tbl.extend([0, 1, 0, 4]);
            tbl.extend(lookup);
            let maxp = BeBuffer::new().push(0x00005000u32).push(65535u16).to_vec();
            let mut builder = FontBuilder::new();
            builder.add_raw(tag, tbl);
            builder.add_raw(Tag::new(b"maxp"), maxp);
            builder.build()
        };

        // SingleSubstFormat1: format=1, cov=6, delta=0; CoverageFormat2(0..=65534)
        let ss1_bytes = BeBuffer::new()
            .extend([1u16, 6, 0])
            .extend([2u16, 1, 0, 65534, 0])
            .to_vec();
        // SinglePosFormat1: format=1, cov=8, vf=4 (XAdvance), val=10; CoverageFormat2(0..=65534)
        let sp1_bytes = BeBuffer::new()
            .extend([1u16, 8, 4, 10])
            .extend([2u16, 1, 0, 65534, 0])
            .to_vec();

        for (tag, sub, flags) in [
            (
                Gsub::TAG,
                &ss1_bytes,
                // GSUB glyph closure keeps its own sanitizer budget in read-fonts.
                SubsetFlags::SUBSET_FLAGS_NO_LAYOUT_CLOSURE,
            ),
            (Gpos::TAG, &sp1_bytes, SubsetFlags::default()),
        ] {
            let font_bytes = build_font(tag, sub);
            let font = FontRef::new(&font_bytes).unwrap();
            let mut gids = IntSet::empty();
            gids.insert(GlyphId::NOTDEF);
            let plan = Plan::new(
                &gids,
                &IntSet::empty(),
                &font,
                flags,
                &IntSet::empty(),
                &IntSet::all(),
                &IntSet::all(),
                &IntSet::empty(),
                &IntSet::empty(),
            );
            assert!(subset_font(&font, &plan).is_ok());
        }

        // Expanding a SingleSubstFormat1 or SinglePosFormat1 charges
        // record_count + retained glyphs to Serializer::check_ops and fails
        // once the per-table ops budget is spent.
        let mut plan = Plan {
            glyph_map_gsub: (0..50u32).map(GlyphId::new).collect(),
            ..Default::default()
        };
        plan.glyphset_gsub
            .insert_range(GlyphId::new(0)..=GlyphId::new(49));

        let ss1 = SingleSubstFormat1::read(FontData::new(&ss1_bytes)).unwrap();
        let mut s = Serializer::new(1024).unwrap();
        s.start_serialize().unwrap();
        // Leave 100 ops: one expansion costs 1 (record) + 50 (retained glyphs) = 51.
        s.check_ops((1 << 28) - 100).unwrap();
        assert!(ss1.subset(&plan, &mut s, ()).is_ok());
        assert!(!s.in_error());
        assert_eq!(
            ss1.subset(&plan, &mut s, ()),
            Err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER)
        );
        assert!(s.in_error());

        let sp1 = SinglePosFormat1::read(FontData::new(&sp1_bytes)).unwrap();
        let dummy_font_bytes = build_font(Gpos::TAG, &sp1_bytes);
        let dummy_font = FontRef::new(&dummy_font_bytes).unwrap();
        let state = SubsetState::default();
        let mut s = Serializer::new(1024).unwrap();
        s.start_serialize().unwrap();
        s.check_ops((1 << 28) - 100).unwrap();
        assert!(sp1.subset(&plan, &mut s, (&state, &dummy_font)).is_ok());
        assert!(!s.in_error());
        assert_eq!(
            sp1.subset(&plan, &mut s, (&state, &dummy_font)),
            Err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER)
        );
        assert!(s.in_error());
    }

    #[test]
    fn feature_params_subset_charges_serializer_ops_budget() {
        // FeatureParams::subset charges the copied table's byte length against
        // Serializer::check_ops so shared FeatureParams cannot multiply copies
        // without bound.
        let cv_bytes = BeBuffer::new()
            .extend([0u16, 0, 0, 0, 0, 0, 100u16])
            .extend(std::iter::repeat_n(0u8, 300))
            .to_vec();
        let cv = FeatureParams::CharacterVariant(
            CharacterVariantParams::read(FontData::new(&cv_bytes)).unwrap(),
        );
        assert_eq!(cv_bytes.len(), 314);

        let plan = Plan::default();
        let mut s = Serializer::new(1024).unwrap();
        s.start_serialize().unwrap();
        // Leave 500 ops: one 314-byte copy fits, a second copy exceeds budget.
        s.check_ops((1 << 28) - 500).unwrap();
        assert!(cv.subset(&plan, &mut s, ()).is_ok());
        assert!(!s.in_error());
        assert_eq!(
            cv.subset(&plan, &mut s, ()),
            Err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER)
        );
        assert!(s.in_error());

        // StylisticSet (4 bytes) and Size (10 bytes) params are also charged.
        let ss_bytes = [0u8; 4];
        let ss = FeatureParams::StylisticSet(
            StylisticSetParams::read(FontData::new(&ss_bytes)).unwrap(),
        );
        let size_bytes = [0u8; 10];
        let size = FeatureParams::Size(SizeParams::read(FontData::new(&size_bytes)).unwrap());

        let mut s = Serializer::new(1024).unwrap();
        s.start_serialize().unwrap();
        s.check_ops((1 << 28) - 12).unwrap();
        assert!(size.subset(&plan, &mut s, ()).is_ok());
        assert_eq!(
            ss.subset(&plan, &mut s, ()),
            Err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER)
        );
        assert!(s.in_error());
    }

    // ref: <https://github.com/harfbuzz/harfbuzz/commit/4a60bf833326633866ba4bdfe8f0ceb60aa2f7c4>
    #[test]
    fn truncated_character_variant_feature_params_are_rejected() {
        // 14-byte header (label name ID 300, char_count = 1) + 3-byte char 'A'.
        let mut cv_bytes = character_variant_params([300, 0, 0], 0, 0);
        cv_bytes[12..14].copy_from_slice(&1_u16.to_be_bytes());
        cv_bytes.extend_from_slice(&[0x00, 0x00, 0x41]);
        assert_eq!(cv_bytes.len(), 17);

        let plan = Plan::default();
        // Complete table succeeds (and collects its name ID).
        let full = FeatureParams::CharacterVariant(
            CharacterVariantParams::read(FontData::new(&cv_bytes)).unwrap(),
        );
        let mut s = Serializer::new(1024).unwrap();
        s.start_serialize().unwrap();
        assert_eq!(full.subset(&plan, &mut s, ()), Ok(()));
        assert!(!s.in_error());
        assert_eq!(character_variant_name_ids(&cv_bytes), [300]);

        // Zero-character table (14 bytes exact) still succeeds.
        let empty_chars = character_variant_params([301, 0, 0], 0, 0);
        let empty_chars_params = FeatureParams::CharacterVariant(
            CharacterVariantParams::read(FontData::new(&empty_chars)).unwrap(),
        );
        let mut s = Serializer::new(1024).unwrap();
        s.start_serialize().unwrap();
        assert_eq!(empty_chars_params.subset(&plan, &mut s, ()), Ok(()));
        assert!(!s.in_error());

        // Dropping the last byte truncates the character array while leaving
        // the 14-byte header intact.
        let truncated_bytes = &cv_bytes[..cv_bytes.len() - 1];
        let truncated = FeatureParams::CharacterVariant(
            CharacterVariantParams::read(FontData::new(truncated_bytes)).unwrap(),
        );
        let mut s = Serializer::new(1024).unwrap();
        s.start_serialize().unwrap();
        assert_eq!(
            truncated.subset(&plan, &mut s, ()),
            Err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR)
        );
        assert!(s.in_error());
        assert!(character_variant_name_ids(truncated_bytes).is_empty());

        // Same truncated cv01 params inside a FeatureTableSubstitutionRecord
        // alternate feature (matching HarfBuzz's test_feature_substitution_params_sanitize).
        let feature_list_bytes = BeBuffer::new()
            .push(1_u16)
            .extend(*b"cv01")
            .push(0_u16)
            .to_vec();
        let feature_list = FeatureList::read(FontData::new(&feature_list_bytes)).unwrap();
        let mut feature_map = FastHashMap::default();
        feature_map.insert(0_u16, 0_u16);

        let build_subs = |params: &[u8]| -> Vec<u8> {
            BeBuffer::new()
                .extend([1_u16, 0, 1]) // FeatureTableSubstitution 1.0, 1 record
                .push(0_u16) // featureIndex = 0 (cv01)
                .push(12_u32) // alternateFeatureOffset = 12
                .extend([4_u16, 0]) // Feature: featureParamsOffset = 4, lookupIndexCount = 0
                .extend(params.iter().copied())
                .to_vec()
        };

        let full_subs_bytes = build_subs(&cv_bytes);
        let full_subs = FeatureTableSubstitution::read(FontData::new(&full_subs_bytes)).unwrap();
        let mut s = Serializer::new(1024).unwrap();
        s.start_serialize().unwrap();
        let mut ctx = SubsetLayoutContext::new(Gsub::TAG, FontData::new(&full_subs_bytes));
        assert_eq!(
            full_subs.subset(
                &plan,
                &mut s,
                (&feature_map, feature_list.feature_records(), &mut ctx)
            ),
            Ok(())
        );
        assert!(!s.in_error());

        let trunc_subs_bytes = build_subs(truncated_bytes);
        let trunc_subs = FeatureTableSubstitution::read(FontData::new(&trunc_subs_bytes)).unwrap();
        let mut s = Serializer::new(1024).unwrap();
        s.start_serialize().unwrap();
        let mut ctx = SubsetLayoutContext::new(Gsub::TAG, FontData::new(&trunc_subs_bytes));
        assert_eq!(
            trunc_subs.subset(
                &plan,
                &mut s,
                (&feature_map, feature_list.feature_records(), &mut ctx)
            ),
            Err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR)
        );
        assert!(s.in_error());
    }

    #[test]
    fn prune_langsys_compares_retained_features_with_default() {
        // Features 0 and 1 are retained, 2 is a duplicate of 1, and 5 is not retained.
        let feature_index_map: FastHashMap<u16, u16> =
            [(0, 0), (1, 1), (2, 1)].into_iter().collect();
        // The required feature and the feature indices of the default LangSys of a
        // Script, and of the LangSys of each of its records.
        let default: (u16, &[u16]) = (0xFFFF, &[5, 0, 5, 1]);
        let langsys: [(u16, &[u16]); 7] = [
            // the retained features of the default, and the same through a duplicate
            (0xFFFF, &[0, 1]),
            (0xFFFF, &[0, 5, 2]),
            // another order, fewer, more, none, and another required feature
            (0xFFFF, &[1, 0]),
            (0xFFFF, &[0]),
            (0xFFFF, &[0, 1, 0]),
            (0xFFFF, &[]),
            (0, &[0, 1]),
        ];

        // The default LangSys follows the LangSys records, and the others follow it.
        let count = langsys.len() as u16;
        let mut offset = 4 + 6 * count;
        let mut buf = BeBuffer::new()
            .push(1u16)
            .push(Tag::new(b"latn"))
            .extend([8u16, offset, count]);
        offset += 6 + 2 * default.1.len() as u16;
        for (_, features) in &langsys {
            buf = buf.push(Tag::new(b"ENG ")).push(offset);
            offset += 6 + 2 * features.len() as u16;
        }
        for (required_feature, features) in std::iter::once(&default).chain(&langsys) {
            buf = buf
                .extend([0, *required_feature, features.len() as u16])
                .extend(features.iter().copied());
        }
        let bytes = buf.to_vec();
        let script_list = ScriptList::read(FontData::new(&bytes)).unwrap();

        let mut budget = OpsBudget::new(script_list.offset_data());
        let mut c = PruneLangSysContext::new(&feature_index_map, &mut budget);
        let (script_langsys_map, features) = c.prune_langsys(&script_list, &IntSet::all());
        // Only the LangSys that differ from the default are kept, and only the retained
        // features of the default and of those.
        assert_eq!(script_langsys_map.len(), 1);
        assert!(script_langsys_map[&0].iter().eq(2..count));
        assert!(features.iter().eq(0..2));
        assert!(!budget.exceeded);
    }

    #[test]
    fn test_subset_coverage_overlapping_ranges() {
        // The first range covers all the 10 glyphs of the font, and those are all
        // that is charged to the budget. The ranges after it must not be walked
        // as well, nor make the table look large enough to search it for every
        // glyph instead: a search for glyph 9 in [0, 9], [0, 8], [0, 8] fails.
        let inputs = [
            BeBuffer::new().extend([2u16, 2, 0, 9, 0, 0, 9, 10]),
            BeBuffer::new().extend([2u16, 3, 0, 9, 0, 0, 8, 10, 0, 8, 19]),
            BeBuffer::new()
                .push(4u16)
                .extend([2, 0, 9, 0, 0, 9, 10].map(Uint24::new)),
            BeBuffer::new()
                .push(4u16)
                .extend([3, 0, 9, 0, 0, 8, 10, 0, 8, 19].map(Uint24::new)),
        ];
        let mut plan = Plan {
            font_num_glyphs: 10,
            ..Default::default()
        };
        plan.glyphset_gsub.extend((0..10).map(GlyphId::new));
        plan.glyph_map_gsub = (0..10).map(GlyphId::new).collect();
        for data in &inputs {
            let coverage = CoverageTable::read(FontData::new(data)).unwrap();
            assert!(coverage.population() > plan.font_num_glyphs);
            let mut s = Serializer::new(1024).unwrap();
            s.start_serialize().unwrap();
            coverage.subset(&plan, &mut s, ()).unwrap();
            s.end_serialize();
            let subset_bytes = s.copy_bytes();
            let subset = CoverageTable::read(FontData::new(&subset_bytes)).unwrap();
            assert!(subset.iter().eq((0..10).map(GlyphId::new)));
        }
    }
}
