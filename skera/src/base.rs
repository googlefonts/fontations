//! impl subset() for hmtx

use crate::{
    layout::OpsWalk,
    offset::{SerializeCopy, SerializeSubset},
    offset_array::IterNullableHelper,
    serialize::{SerializeErrorFlags, SerializeResultEmpty, Serializer},
    CollectVariationIndices, CollectVariationIndicesContext, Plan, Subset, SubsetError,
    SubsetTable,
};
use read_fonts::{
    tables::base::{
        Axis, Base, BaseCoord, BaseCoordFormat1, BaseCoordFormat2, BaseCoordFormat3,
        BaseLangSysRecord, BaseScript, BaseScriptList, BaseScriptRecord, BaseValues,
        FeatMinMaxRecord, MinMax,
    },
    types::{Compatible, FixedSize, GlyphId, MajorMinor, Offset16, Offset32},
    FontData, FontRef, MinByteRange, TopLevelTable,
};
use write_fonts::FontBuilder;

// reference: subset() for BASE in harfbuzz
// <https://github.com/harfbuzz/harfbuzz/blob/fc42cdd68df0ce710b507981184ade7bf1b164e6/src/hb-ot-layout-base-table.hh#L763>
impl Subset for Base<'_> {
    fn subset(
        &self,
        plan: &Plan,
        _font: &FontRef,
        s: &mut Serializer,
        _builder: &mut FontBuilder,
    ) -> Result<(), SubsetError> {
        // The variation store has a subtable that can't be read: HarfBuzz fails
        // to subset a table that its sanitizer rejects. Without an error in the
        // serializer the table would be dropped as empty, rather than failing.
        if plan.layout_ops_exceeded.contains(Base::TAG) {
            s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR);
            return Err(SubsetError::SubsetTableError(Base::TAG));
        }
        s.embed(self.version())
            .map_err(|_| SubsetError::SubsetTableError(Base::TAG))?;
        // Nothing stops all script records from pointing at one BaseScript and
        // all of its language system records at one MinMax, which is then read
        // once for every path that leads to it. So the BaseScript, BaseValues
        // and MinMax tables count as often as they are reached, against what
        // HarfBuzz's sanitizer may read of the whole table. The coordinates
        // they lead to are a few bytes each, so the offsets that lead to them
        // are count enough.
        s.set_layout_walk(OpsWalk::new(self.offset_data()));

        //hAxis offset
        // ref: <https://github.com/harfbuzz/harfbuzz/commit/ad68ba96a80acc9f07d3fa7aceeb33c8e2d39d8f>
        let mut non_empty = false;
        let haxis_offset_pos = s
            .embed(0_u16)
            .map_err(|_| SubsetError::SubsetTableError(Base::TAG))?;

        if let Some(h_axis) = self
            .horiz_axis()
            .transpose()
            .map_err(|_| SubsetError::SubsetTableError(Base::TAG))?
        {
            non_empty |= !Offset16::serialize_subset(&h_axis, s, plan, (), haxis_offset_pos)
                .is_empty()
                .map_err(|_| SubsetError::SubsetTableError(Base::TAG))?;
        }

        //vertAxis offset
        let vaxis_offset_pos = s
            .embed(0_u16)
            .map_err(|_| SubsetError::SubsetTableError(Base::TAG))?;

        if let Some(v_axis) = self
            .vert_axis()
            .transpose()
            .map_err(|_| SubsetError::SubsetTableError(Base::TAG))?
        {
            non_empty |= !Offset16::serialize_subset(&v_axis, s, plan, (), vaxis_offset_pos)
                .is_empty()
                .map_err(|_| SubsetError::SubsetTableError(Base::TAG))?;
        }

        //itemVarStore offset: downgrade 1.1 to 1.0 when absent or subsetted to
        //empty (matching GDEF/GPOS/GSUB).
        let mut has_var_store = false;
        if let Some(var_store) = self
            .item_var_store()
            .transpose()
            .map_err(|_| SubsetError::SubsetTableError(Base::TAG))?
        {
            let snap = s.snapshot();
            let varstore_offset_pos = s
                .embed(0_u32)
                .map_err(|_| SubsetError::SubsetTableError(Base::TAG))?;

            if Offset32::serialize_subset(
                &var_store,
                s,
                plan,
                (&plan.base_varstore_inner_maps, false),
                varstore_offset_pos,
            )
            .is_empty()
            .map_err(|_| SubsetError::SubsetTableError(Base::TAG))?
            {
                s.revert_snapshot(snap);
            } else {
                has_var_store = true;
                non_empty = true;
            }
        }
        if !has_var_store && self.version().compatible((1_u16, 1_u16)) {
            s.copy_assign(0, MajorMinor::VERSION_1_0);
        }
        if !non_empty {
            return Err(SubsetError::SubsetTableError(Base::TAG));
        }
        Ok(())
    }
}

impl SubsetTable<'_> for Axis<'_> {
    type ArgsForSubset = ();
    type Output = ();
    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        _args: (),
    ) -> Result<(), SerializeErrorFlags> {
        let mut non_empty = false;
        let base_taglist_offset_pos = s.embed(0_u16)?;
        let base_scriptlist_offset_pos = s.embed(0_u16)?;

        if let Some(base_taglist) = self
            .base_tag_list()
            .transpose()
            .map_err(|_| SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR)?
        {
            non_empty |=
                !Offset16::serialize_copy(&base_taglist, s, base_taglist_offset_pos).is_empty()?;
        }

        if !self.base_script_list_offset().is_null() {
            let base_scriptlist = self
                .base_script_list()
                .map_err(|_| SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR)?;
            non_empty |= !Offset16::serialize_subset(
                &base_scriptlist,
                s,
                plan,
                (),
                base_scriptlist_offset_pos,
            )
            .is_empty()?;
        }

        if !non_empty {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        Ok(())
    }
}

impl SubsetTable<'_> for BaseScriptList<'_> {
    type ArgsForSubset = ();
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        _args: (),
    ) -> Result<(), SerializeErrorFlags> {
        let script_count_pos = s.embed(0_u16)?;
        let mut count: usize = 0;
        for script_record in self.base_script_records().iter() {
            let script_tag = script_record.base_script_tag();
            if !plan.layout_scripts.contains(script_tag) {
                continue;
            }

            let snap = s.snapshot();
            if script_record
                .subset(plan, s, self.offset_data())
                .is_empty()?
            {
                s.revert_snapshot(snap);
            } else {
                count += 1;
            }
        }

        if count == 0 {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        s.check_assign::<u16>(
            script_count_pos,
            count,
            SerializeErrorFlags::SERIALIZE_ERROR_INT_OVERFLOW,
        )
    }
}

impl<'a> SubsetTable<'a> for BaseScriptRecord {
    type ArgsForSubset = FontData<'a>;
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        data: FontData,
    ) -> Result<(), SerializeErrorFlags> {
        if self.base_script_offset().is_null() {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        s.embed(self.base_script_tag())?;
        let base_script_offset_pos = s.embed(0_u16)?;
        let base_script = self
            .base_script(data)
            .map_err(|_| SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR)?;
        s.visit_table(&base_script)?;
        Offset16::serialize_subset(&base_script, s, plan, (), base_script_offset_pos)
    }
}

impl SubsetTable<'_> for BaseScript<'_> {
    type ArgsForSubset = ();
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        _args: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        let mut non_empty = false;
        let base_values_offset_pos = s.embed(0_u16)?;
        if let Some(base_value) = self
            .base_values()
            .transpose()
            .map_err(|_| SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR)?
        {
            s.visit_table(&base_value)?;
            non_empty |=
                !Offset16::serialize_subset(&base_value, s, plan, (), base_values_offset_pos)
                    .is_empty()?;
        }

        let default_min_max_offset_pos = s.embed(0_u16)?;
        if let Some(default_min_max) = self
            .default_min_max()
            .transpose()
            .map_err(|_| SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR)?
        {
            s.visit_table(&default_min_max)?;
            non_empty |= !Offset16::serialize_subset(
                &default_min_max,
                s,
                plan,
                (),
                default_min_max_offset_pos,
            )
            .is_empty()?;
        }

        let base_lang_sys_count_pos = s.embed(0_u16)?;
        let mut count = 0_u16;
        for record in self.base_lang_sys_records().iter() {
            let snap = s.snapshot();
            if record.subset(plan, s, self.offset_data()).is_empty()? {
                s.revert_snapshot(snap);
            } else {
                count += 1;
            }
        }

        if count != 0 {
            non_empty = true;
            s.copy_assign(base_lang_sys_count_pos, count);
        }
        if !non_empty {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        Ok(())
    }
}

impl SubsetTable<'_> for BaseValues<'_> {
    type ArgsForSubset = ();
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        _args: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        let base_coord_count = self.base_coord_count();
        if base_coord_count == 0 {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        s.embed(self.default_baseline_index())?;
        s.embed(base_coord_count)?;

        let base_coords = self.base_coords();
        let pos_start =
            s.allocate_size(base_coord_count as usize * Offset16::RAW_BYTE_LEN, true)?;
        let mut non_empty = false;
        for (idx, base_coord) in base_coords.iter_as_nullable().enumerate() {
            let Some(base_coord) = base_coord
                .transpose()
                .map_err(|_| s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR))?
            else {
                continue;
            };
            let offset_pos = pos_start + idx * Offset16::RAW_BYTE_LEN;
            non_empty |=
                !Offset16::serialize_subset(&base_coord, s, plan, (), offset_pos).is_empty()?;
        }
        if !non_empty {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        Ok(())
    }
}

impl SubsetTable<'_> for MinMax<'_> {
    type ArgsForSubset = ();
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        _args: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        let snap = s.snapshot();
        let mut non_empty = false;
        let min_coord_offset_pos = s.embed(0_u16)?;
        if let Some(min_coord) = self
            .min_coord()
            .transpose()
            .map_err(|_| SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR)?
        {
            non_empty |= !Offset16::serialize_subset(&min_coord, s, plan, (), min_coord_offset_pos)
                .is_empty()?;
        }

        let max_coord_offset_pos = s.embed(0_u16)?;
        if let Some(max_coord) = self
            .max_coord()
            .transpose()
            .map_err(|_| SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR)?
        {
            non_empty |= !Offset16::serialize_subset(&max_coord, s, plan, (), max_coord_offset_pos)
                .is_empty()?;
        }

        let feat_min_max_count_pos = s.embed(0_u16)?;
        let mut count: u16 = 0;
        for record in self.feat_min_max_records().iter() {
            let feature_tag = record.feature_table_tag();
            if !plan.layout_features.contains(feature_tag) {
                continue;
            }
            let record_snap = s.snapshot();
            if record.subset(plan, s, self.offset_data()).is_empty()? {
                s.revert_snapshot(record_snap);
            } else {
                count += 1;
            }
        }

        if count != 0 {
            non_empty = true;
            s.copy_assign(feat_min_max_count_pos, count);
        }

        if !non_empty {
            s.revert_snapshot(snap);
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        Ok(())
    }
}

impl<'a> SubsetTable<'a> for FeatMinMaxRecord {
    type ArgsForSubset = FontData<'a>;
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        data: FontData,
    ) -> Result<(), SerializeErrorFlags> {
        if self.max_coord_offset().is_null() && self.min_coord_offset().is_null() {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        s.embed(self.feature_table_tag())?;

        let min_coord_offset_pos = s.embed(0_u16)?;
        let mut non_empty = false;
        if let Some(min_coord) = self
            .min_coord(data)
            .transpose()
            .map_err(|_| SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR)?
        {
            non_empty |= !Offset16::serialize_subset(&min_coord, s, plan, (), min_coord_offset_pos)
                .is_empty()?;
        }

        let max_coord_offset_pos = s.embed(0_u16)?;
        if let Some(max_coord) = self
            .max_coord(data)
            .transpose()
            .map_err(|_| SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR)?
        {
            non_empty |= !Offset16::serialize_subset(&max_coord, s, plan, (), max_coord_offset_pos)
                .is_empty()?;
        }

        if !non_empty {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        Ok(())
    }
}

impl<'a> SubsetTable<'a> for BaseLangSysRecord {
    type ArgsForSubset = FontData<'a>;
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        data: FontData,
    ) -> Result<(), SerializeErrorFlags> {
        if self.min_max_offset().is_null() {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        s.embed(self.base_lang_sys_tag())?;

        let min_max_offset_pos = s.embed(0_u16)?;
        let Ok(min_max) = self.min_max(data) else {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR);
        };
        s.visit_table(&min_max)?;
        Offset16::serialize_subset(&min_max, s, plan, (), min_max_offset_pos)
    }
}

impl SubsetTable<'_> for BaseCoord<'_> {
    type ArgsForSubset = ();
    type Output = ();
    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        _args: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        match self {
            Self::Format1(item) => item.subset(plan, s, ()),
            Self::Format2(item) => item.subset(plan, s, ()),
            Self::Format3(item) => item.subset(plan, s, ()),
        }
    }
}

impl SubsetTable<'_> for BaseCoordFormat1<'_> {
    type ArgsForSubset = ();
    type Output = ();
    fn subset(
        &self,
        _plan: &Plan,
        s: &mut Serializer,
        _args: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        s.embed_bytes(self.min_table_bytes()).map(|_| ())
    }
}

impl SubsetTable<'_> for BaseCoordFormat2<'_> {
    type ArgsForSubset = ();
    type Output = ();
    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        _args: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        let start = s.embed_bytes(self.min_table_bytes())?;
        let Some(new_gid) = plan.glyph_map.get(&GlyphId::from(self.reference_glyph())) else {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        };
        s.check_assign::<u16>(
            start + 4,
            new_gid.to_u32() as usize,
            SerializeErrorFlags::SERIALIZE_ERROR_INT_OVERFLOW,
        )
    }
}

impl SubsetTable<'_> for BaseCoordFormat3<'_> {
    type ArgsForSubset = ();
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        _args: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        s.embed(self.base_coord_format())?;
        s.embed(self.coordinate())?;

        let device_offset_pos = s.embed(0_u16)?;
        if let Some(device) = self
            .device()
            .transpose()
            .map_err(|_| SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR)?
        {
            Offset16::serialize_subset(
                &device,
                s,
                plan,
                &plan.base_varidx_delta_map,
                device_offset_pos,
            )
            .is_empty()?;
        }
        Ok(())
    }
}

impl CollectVariationIndices for Base<'_> {
    fn collect_variation_indices(&self, c: &mut CollectVariationIndicesContext) {
        for axis in [self.horiz_axis(), self.vert_axis()] {
            if let Some(Ok(axis)) = axis {
                axis.collect_variation_indices(c);
            }
        }
    }
}

impl CollectVariationIndices for Axis<'_> {
    fn collect_variation_indices(&self, c: &mut CollectVariationIndicesContext) {
        if let Ok(base_scriptlist) = self.base_script_list() {
            base_scriptlist.collect_variation_indices(c);
        }
    }
}

/// Counts the tables it reads against the walk of `c`, as subsetting does.
impl CollectVariationIndices for BaseScriptList<'_> {
    fn collect_variation_indices(&self, c: &mut CollectVariationIndicesContext) {
        for script_record in self.base_script_records().iter() {
            let script_tag = script_record.base_script_tag();
            if !c.plan.layout_scripts.contains(script_tag)
                || script_record.base_script_offset().is_null()
            {
                continue;
            }

            let Ok(base_script) = script_record.base_script(self.offset_data()) else {
                return;
            };
            if c.walk.visit(&base_script) {
                base_script.collect_variation_indices(c);
            }
        }
    }
}

impl CollectVariationIndices for BaseScript<'_> {
    fn collect_variation_indices(&self, c: &mut CollectVariationIndicesContext) {
        if let Some(Ok(base_values)) = self.base_values() {
            if c.walk.visit(&base_values) {
                base_values.collect_variation_indices(c);
            }
        }

        if let Some(Ok(default_min_max)) = self.default_min_max() {
            if c.walk.visit(&default_min_max) {
                default_min_max.collect_variation_indices(c);
            }
        }

        for record in self.base_lang_sys_records().iter() {
            if record.min_max_offset().is_null() {
                continue;
            }
            if let Ok(min_max) = record.min_max(self.offset_data()) {
                if c.walk.visit(&min_max) {
                    min_max.collect_variation_indices(c);
                }
            }
        }
    }
}

impl CollectVariationIndices for BaseValues<'_> {
    fn collect_variation_indices(&self, c: &mut CollectVariationIndicesContext) {
        for base_coord in self.base_coords().iter_as_nullable().flatten().flatten() {
            base_coord.collect_variation_indices(c);
        }
    }
}

impl CollectVariationIndices for MinMax<'_> {
    fn collect_variation_indices(&self, c: &mut CollectVariationIndicesContext) {
        if let Some(Ok(min_coord)) = self.min_coord() {
            min_coord.collect_variation_indices(c);
        }

        if let Some(Ok(max_coord)) = self.max_coord() {
            max_coord.collect_variation_indices(c);
        }

        for record in self.feat_min_max_records().iter() {
            let feature_tag = record.feature_table_tag();
            if !c.plan.layout_features.contains(feature_tag) {
                continue;
            }

            if let Some(Ok(min_coord)) = record.min_coord(self.offset_data()) {
                min_coord.collect_variation_indices(c);
            }

            if let Some(Ok(max_coord)) = record.max_coord(self.offset_data()) {
                max_coord.collect_variation_indices(c);
            }
        }
    }
}

impl CollectVariationIndices for BaseCoord<'_> {
    fn collect_variation_indices(&self, c: &mut CollectVariationIndicesContext) {
        if let Self::Format3(item) = self {
            item.collect_variation_indices(c);
        }
    }
}

impl CollectVariationIndices for BaseCoordFormat3<'_> {
    fn collect_variation_indices(&self, c: &mut CollectVariationIndicesContext) {
        let Some(Ok(device)) = self.device() else {
            return;
        };
        device.collect_variation_indices(c);
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use font_test_data::bebuffer::BeBuffer;
    use read_fonts::collections::IntSet;
    use read_fonts::{types::Tag, FontRead};

    // One BaseScript and one MinMax, each the target of the given number of
    // offsets.
    fn base_with_shared_tables(
        scripts: u16,
        lang_systems: u16,
        features: u16,
        min_coord: &[u16],
    ) -> Vec<u8> {
        let mut base = BeBuffer::new()
            .extend([1_u16, 0, 8, 0])
            // Axis
            .extend([0_u16, 4])
            // BaseScriptList
            .push(scripts);
        for _ in 0..scripts {
            base = base.push(Tag::new(b"DFLT")).push(2 + 6 * scripts);
        }
        // BaseScript
        base = base.extend([0, 0, lang_systems]);
        for _ in 0..lang_systems {
            base = base.push(Tag::new(b"ENG ")).push(6 + 6 * lang_systems);
        }
        // MinMax
        base = base.extend([6 + 8 * features, 0, features]);
        for _ in 0..features {
            base = base.push(Tag::new(b"zzzz")).extend([0_u16, 0]);
        }
        base.extend(min_coord.iter().copied()).to_vec()
    }

    fn subset_with_plan(data: &[u8], plan: &Plan) -> Result<Vec<u8>, bool> {
        let font = FontRef::new(font_test_data::GLYF_COMPONENTS).unwrap();
        let base = Base::read(FontData::new(data)).unwrap();
        let mut s = Serializer::new(1024 * 1024).unwrap();
        s.start_serialize().unwrap();
        let ret = base.subset(plan, &font, &mut s, &mut FontBuilder::new());
        s.end_serialize();
        match ret {
            Ok(()) => Ok(s.copy_bytes()),
            Err(_) => Err(s.in_error()),
        }
    }

    // The subset BASE, or whether the serializer is in error.
    fn subset(data: &[u8]) -> Result<Vec<u8>, bool> {
        subset_with_plan(data, &plan())
    }

    fn plan() -> Plan {
        Plan {
            layout_scripts: IntSet::all(),
            ..Default::default()
        }
    }

    #[test]
    fn shared_tables_count_once_per_path() {
        // BaseCoordFormat1
        let coord = [1, 100];
        // n scripts lead to a BaseScript of 6 + 6n bytes and n MinMax tables of
        // 6 bytes each: 12n² + 6n bytes against 64 for each of the 30 + 12n.
        let data = base_with_shared_tables(65, 65, 0, &coord);
        let out = subset(&data).unwrap();
        let base = Base::read(FontData::new(&out)).unwrap();
        let script_list = base.horiz_axis().unwrap().unwrap().base_script_list();
        let script_list = script_list.unwrap();
        assert_eq!(script_list.base_script_count(), 65);
        let script = script_list.base_script_records()[64]
            .base_script(script_list.offset_data())
            .unwrap();
        assert_eq!(script.base_lang_sys_count(), 65);
        let record = script.base_lang_sys_records().last().unwrap();
        let min_max = record.min_max(script.offset_data()).unwrap();
        let min_coord = min_max.min_coord().unwrap().unwrap();
        assert_eq!(min_coord.coordinate(), 100);
        // the serializer shares what is the same
        assert_eq!(out, data);

        // 52668 bytes, against 52608
        let data = base_with_shared_tables(66, 66, 0, &coord);
        assert_eq!(subset(&data), Err(true));
    }

    #[test]
    fn shared_tables_over_budget_fail_to_subset() {
        // a billion feature records, without a budget
        let data = base_with_shared_tables(1000, 1000, 1000, &[1, 100]);
        assert_eq!(subset(&data), Err(true));
    }

    #[test]
    fn shared_tables_collect_variation_indices_within_budget() {
        // the walk of the plan, which counts what it reads as subsetting does
        fn collect_variation_indices(data: &[u8]) -> IntSet<u32> {
            let base = Base::read(FontData::new(data)).unwrap();
            let mut varidx_set = IntSet::empty();
            let plan = plan();
            base.collect_variation_indices(
                &mut CollectVariationIndicesContext::new(&plan, &mut varidx_set)
                    .with_walk(OpsWalk::new(base.offset_data())),
            );
            varidx_set
        }

        // BaseCoordFormat3 with a VariationIndex
        let coord = [3, 100, 6, 1, 2, 0x8000];
        let data = base_with_shared_tables(2, 3, 4, &coord);
        let varidx_set = collect_variation_indices(&data);
        assert_eq!(varidx_set.iter().collect::<Vec<_>>(), [0x10002]);

        // a billion feature records, without a budget
        let data = base_with_shared_tables(1000, 1000, 1000, &coord);
        let varidx_set = collect_variation_indices(&data);
        assert!(varidx_set.iter().all(|idx| idx == 0x10002));
    }

    // ref: <https://github.com/harfbuzz/harfbuzz/commit/ad68ba96a80acc9f07d3fa7aceeb33c8e2d39d8f>
    #[test]
    fn drops_empty_base_records_without_stray_bytes() {
        // Layout (offsets relative to BASE start):
        //   0: BASE v1.0 (hAxis=8, vAxis=0)
        //   8: Axis (baseTagList=0, baseScriptList=4 -> 12)
        //  12: BaseScriptList (count=2):
        //        "DFLT" -> +14 (26), "latn" -> +26 (38)
        //  26: BaseScript "DFLT" (baseValues=0, defaultMinMax=0, langSysCount=1):
        //        "ENG " -> +38 (64)
        //  38: BaseScript "latn" (baseValues=+18 -> 56, defaultMinMax=0, langSysCount=2):
        //        "ENG " -> +26 (64), "FRA " -> +40 (78)
        //  56: BaseValues (default=0, count=2): [+44 -> 100, +52 -> 108]
        //  64: MinMax empty (min=0, max=0, featCount=1): "drop" min=+36 (100), max=0
        //  78: MinMax mixed (min=0, max=0, featCount=2):
        //        "drop" min=+22 (100), max=0
        //        "keep" min=+38 (116), max=0
        // 100: BaseCoordFormat2 (coord=10, refGlyph=9 [unmapped], point=1)
        // 108: BaseCoordFormat2 (coord=20, refGlyph=5 [mapped -> 12], point=2)
        // 116: BaseCoordFormat1 (coord=42)
        let data = BeBuffer::new()
            .extend([1_u16, 0, 8, 0]) // 0: BASE
            .extend([0_u16, 4]) // 8: Axis
            .push(2_u16) // 12: BaseScriptList
            .push(Tag::new(b"DFLT"))
            .push(14_u16)
            .push(Tag::new(b"latn"))
            .push(26_u16)
            .extend([0_u16, 0, 1]) // 26: BaseScript "DFLT"
            .push(Tag::new(b"ENG "))
            .push(38_u16)
            .extend([18_u16, 0, 2]) // 38: BaseScript "latn"
            .push(Tag::new(b"ENG "))
            .push(26_u16)
            .push(Tag::new(b"FRA "))
            .push(40_u16)
            .extend([0_u16, 2, 44, 52]) // 56: BaseValues
            .extend([0_u16, 0, 1]) // 64: MinMax (all empty)
            .push(Tag::new(b"drop"))
            .extend([36_u16, 0])
            .extend([0_u16, 0, 2]) // 78: MinMax (1 dropped, 1 kept)
            .push(Tag::new(b"drop"))
            .extend([22_u16, 0])
            .push(Tag::new(b"keep"))
            .extend([38_u16, 0])
            .extend([2_u16, 10, 9, 1]) // 100: BaseCoordFormat2 (gid 9)
            .extend([2_u16, 20, 5, 2]) // 108: BaseCoordFormat2 (gid 5)
            .extend([1_u16, 42]) // 116: BaseCoordFormat1 (42)
            .to_vec();

        let mut p = plan();
        p.layout_features = IntSet::all();
        p.glyph_map
            .insert(GlyphId::from(5_u16), GlyphId::from(12_u16));
        let out = subset_with_plan(&data, &p).unwrap();

        let base = Base::read(FontData::new(&out)).unwrap();
        let axis = base.horiz_axis().unwrap().unwrap();
        let script_list = axis.base_script_list().unwrap();
        assert_eq!(script_list.base_script_count(), 1);
        let rec = &script_list.base_script_records()[0];
        assert_eq!(rec.base_script_tag(), Tag::new(b"latn"));

        let script = rec.base_script(script_list.offset_data()).unwrap();
        let values = script.base_values().unwrap().unwrap();
        assert_eq!(values.base_coord_count(), 2);
        let coords: Vec<_> = values.base_coords().iter_as_nullable().collect();
        assert!(coords[0].is_none());
        let Some(Ok(BaseCoord::Format2(c1))) = &coords[1] else {
            panic!("expected BaseCoordFormat2 at index 1");
        };
        assert_eq!(c1.coordinate(), 20);
        assert_eq!(c1.reference_glyph(), 12);

        assert_eq!(script.base_lang_sys_count(), 1);
        let lang = &script.base_lang_sys_records()[0];
        assert_eq!(lang.base_lang_sys_tag(), Tag::new(b"FRA "));

        let mm = lang.min_max(script.offset_data()).unwrap();
        assert_eq!(mm.feat_min_max_count(), 1);
        let feat = &mm.feat_min_max_records()[0];
        assert_eq!(feat.feature_table_tag(), Tag::new(b"keep"));
        assert_eq!(
            feat.min_coord(mm.offset_data())
                .unwrap()
                .unwrap()
                .coordinate(),
            42
        );
        // Exact packed size (no 6-byte BaseScriptRecord / BaseLangSysRecord or
        // 4-byte FeatMinMaxRecord stray bytes):
        // BASE(8) + Axis(4) + BaseScriptList(8) + BaseScript(12) + BaseValues(8)
        // + BaseCoordFormat2(8) + MinMax(14) + BaseCoordFormat1(4) = 66.
        assert_eq!(out.len(), 66);

        // Dropping gid 5 and all features leaves everything empty (dropped, no error).
        let empty_plan = plan();
        assert_eq!(subset_with_plan(&data, &empty_plan), Err(false));

        // BaseScript with only an empty BaseValues still retains defaultMinMax.
        //   0: BASE(8) -> 8: Axis(4) -> 12: BaseScriptList(8) -> 20: BaseScript(6)
        //  26: BaseValues(6) [coord 0 -> +6 (32)]
        //  32: BaseCoordFormat2(8, gid 9)
        //  40: MinMax(6, min=+6 -> 46)
        //  46: BaseCoordFormat1(4, coord=7)
        let data_with_default = BeBuffer::new()
            .extend([1_u16, 0, 8, 0])
            .extend([0_u16, 4])
            .push(1_u16)
            .push(Tag::new(b"DFLT"))
            .push(8_u16)
            .extend([6_u16, 20, 0]) // BaseScript: baseValues=26, defaultMinMax=40
            .extend([0_u16, 1, 6]) // BaseValues: count=1, coord=32
            .extend([2_u16, 10, 9, 0]) // unmapped gid 9
            .extend([6_u16, 0, 0]) // MinMax: min=46
            .extend([1_u16, 7]) // BaseCoordFormat1(7)
            .to_vec();
        let out = subset(&data_with_default).unwrap();
        let base = Base::read(FontData::new(&out)).unwrap();
        let sl = base
            .horiz_axis()
            .unwrap()
            .unwrap()
            .base_script_list()
            .unwrap();
        let bs = sl.base_script_records()[0]
            .base_script(sl.offset_data())
            .unwrap();
        assert!(bs.base_values().is_none());
        let dmm = bs.default_min_max().unwrap().unwrap();
        assert_eq!(dmm.min_coord().unwrap().unwrap().coordinate(), 7);
    }

    // ref: <https://github.com/harfbuzz/harfbuzz/commit/ad68ba96a80acc9f07d3fa7aceeb33c8e2d39d8f>
    #[test]
    fn handles_null_axes_tag_list_only_and_v1_1_downgrade() {
        // Both axes null -> dropped as empty (v1.0 and v1.1).
        let empty_v1_0 = BeBuffer::new().extend([1_u16, 0, 0, 0]).to_vec();
        assert_eq!(subset(&empty_v1_0), Err(false));
        let empty_v1_1 = BeBuffer::new().extend([1_u16, 1, 0, 0, 0, 0]).to_vec();
        assert_eq!(subset(&empty_v1_1), Err(false));

        // Axis with BaseTagList(["ideo"]) and a BaseScriptList whose script is dropped:
        // Axis and BASE survive with baseTagList kept and baseScriptList null, and
        // v1.1 downgrades to v1.0 both when itemVarStoreOffset is null and when it
        // points at an ItemVariationStore that subsets to empty.
        //   0: BASE v1.1 (12): hAxis=12, vAxis=0, varStore=0 or 30
        //  12: Axis (4): baseTagList=+4 (16), baseScriptList=+10 (22)
        //  16: BaseTagList (6): count=1, "ideo"
        //  22: BaseScriptList (8): count=1, "latn" -> 0 (null)
        //  30 (optional): ItemVariationStore (format=1, regionListOffset=8, dataCount=0)
        //  38: VariationRegionList (axisCount=1, regionCount=0)
        for with_var_store in [false, true] {
            let mut buf = BeBuffer::new()
                .extend([1_u16, 1, 12, 0])
                .push(if with_var_store { 30_u32 } else { 0_u32 })
                .extend([4_u16, 10])
                .push(1_u16)
                .push(Tag::new(b"ideo"))
                .push(1_u16)
                .push(Tag::new(b"latn"))
                .push(0_u16);
            if with_var_store {
                buf = buf.push(1_u16).push(8_u32).push(0_u16).extend([1_u16, 0]);
            }
            let out = subset(&buf).unwrap();
            let base = Base::read(FontData::new(&out)).unwrap();
            assert_eq!(base.version(), MajorMinor::VERSION_1_0);
            assert!(base.item_var_store_offset().is_none());
            let axis = base.horiz_axis().unwrap().unwrap();
            assert!(axis.base_script_list_offset().is_null());
            let tags = axis.base_tag_list().unwrap().unwrap();
            assert_eq!(tags.base_tag_count(), 1);
            assert_eq!(tags.baseline_tags()[0].get(), Tag::new(b"ideo"));
            // BASE v1.0(8) + Axis(4) + BaseTagList(6) = 18.
            assert_eq!(out.len(), 18);
        }

        // Unknown major versions (e.g. 2.1) are not downgraded to 1.0.
        let v2_1 = BeBuffer::new()
            .extend([2_u16, 1, 8, 0])
            .extend([4_u16, 0])
            .push(1_u16)
            .push(Tag::new(b"ideo"))
            .to_vec();
        let out = subset(&v2_1).unwrap();
        let base = Base::read(FontData::new(&out)).unwrap();
        assert_eq!(base.version(), MajorMinor::new(2, 1));
    }
}
