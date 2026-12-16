//! impl subset() for COLR
use crate::offset::SerializeSerialize;
use crate::FastHashMap;
use crate::{
    layout::OpsWalk,
    offset::SerializeSubset,
    offset_array::SubsetOffsetArray,
    serialize::{SerializeErrorFlags, SerializeResultEmpty, Serializer},
    variations::DeltaSetIndexMapSerializePlan,
    Plan, Subset, SubsetError, SubsetTable,
};
use read_fonts::{
    collections::IntSet,
    tables::{
        colr::{
            BaseGlyph, BaseGlyphList, BaseGlyphPaint, ClipBox, ClipBoxFormat1, ClipBoxFormat2,
            ClipList, ColorLine, ColorStop, Colr, Layer, LayerList, Paint, PaintColrGlyph,
            PaintColrLayers, PaintComposite, PaintGlyph, PaintGlyph2, PaintLinearGradient,
            PaintRadialGradient, PaintRotate, PaintRotateAroundCenter, PaintScale,
            PaintScaleAroundCenter, PaintScaleUniform, PaintScaleUniformAroundCenter, PaintSkew,
            PaintSkewAroundCenter, PaintSolid, PaintSweepGradient, PaintTransform, PaintTranslate,
            PaintVarLinearGradient, PaintVarRadialGradient, PaintVarRotate,
            PaintVarRotateAroundCenter, PaintVarScale, PaintVarScaleAroundCenter,
            PaintVarScaleUniform, PaintVarScaleUniformAroundCenter, PaintVarSkew,
            PaintVarSkewAroundCenter, PaintVarSolid, PaintVarSweepGradient, PaintVarTransform,
            PaintVarTranslate, VarAffine2x3, VarColorLine, VarColorStop,
        },
        variations::{DeltaSetIndexMap, NO_VARIATION_INDEX},
    },
    types::{GlyphId, GlyphId16, GlyphId24, Offset24, Offset32},
    FontRef, MinByteRange, TopLevelTable,
};
use skrifa::raw::{tables::colr::Affine2x3, ResolveOffset};
use write_fonts::FontBuilder;

// reference: subset() for COLR in Harfbuzz:
// <https://github.com/harfbuzz/harfbuzz/blob/043980a60eb2fe93dd65b8c2f5eaa021fd8653f2/src/OT/Color/COLR/COLR.hh#L2414>
impl Subset for Colr<'_> {
    fn subset(
        &self,
        plan: &Plan,
        _font: &FontRef,
        s: &mut Serializer,
        _builder: &mut FontBuilder,
    ) -> Result<(), SubsetError> {
        // The v1 closure ran out of ops or the variation store has a subtable
        // that can't be read: HarfBuzz fails to subset a table that its
        // sanitizer rejects. Without an error in the serializer the table would
        // be dropped as empty, rather than failing.
        if plan.layout_ops_exceeded.contains(Colr::TAG) {
            s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR);
            return Err(SubsetError::SubsetTableError(Colr::TAG));
        }
        let base_glyph_list = self
            .base_glyph_list()
            .transpose()
            .map_err(|_| SubsetError::SubsetTableError(Colr::TAG))?;
        let subset_to_v0 = downgrade_to_v0(base_glyph_list.as_ref(), plan);

        match serialize_v0(self, plan, s, subset_to_v0) {
            Ok(()) => {
                if subset_to_v0 {
                    return Ok(());
                }
            }
            Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY) => {
                if subset_to_v0 {
                    return Err(SubsetError::SubsetTableError(Colr::TAG));
                }
            }
            Err(_) => return Err(SubsetError::SubsetTableError(Colr::TAG)),
        }

        // set version to 1, format pos = 0
        s.copy_assign(0, 1_u16);

        // var_store offset pos = 30
        if let Some(var_store) = self
            .item_variation_store()
            .transpose()
            .map_err(|_| SubsetError::SubsetTableError(Colr::TAG))?
        {
            Offset32::serialize_subset(
                &var_store,
                s,
                plan,
                (&plan.colr_varstore_inner_maps, false),
                30,
            )
            .is_empty()
            .map_err(|_| SubsetError::SubsetTableError(Colr::TAG))?;
        }

        // Paints form a graph: any number of offsets can lead to one paint, which
        // is subset once for every path that leads to it. So every paint, color
        // line and transform counts as often as it is reached, against what
        // HarfBuzz's sanitizer may read of the whole table, and so does a
        // PaintComposite once more, as HarfBuzz charges it.
        s.set_layout_walk(OpsWalk::new(self.offset_data()));

        // BaseGlyphList offset pos = 14
        Offset32::serialize_subset(&base_glyph_list.unwrap(), s, plan, (), 14)
            .map_err(|_| SubsetError::SubsetTableError(Colr::TAG))?;

        //LayerList offset pos = 18
        if let Some(layer_list) = self
            .layer_list()
            .transpose()
            .map_err(|_| SubsetError::SubsetTableError(Colr::TAG))?
        {
            Offset32::serialize_subset(&layer_list, s, plan, (), 18)
                .is_empty()
                .map_err(|_| SubsetError::SubsetTableError(Colr::TAG))?;
        }

        //ClipList offset pos = 22
        if let Some(clip_list) = self
            .clip_list()
            .transpose()
            .map_err(|_| SubsetError::SubsetTableError(Colr::TAG))?
        {
            // cliplist could be empty after subsetting
            Offset32::serialize_subset(&clip_list, s, plan, (), 22)
                .is_empty()
                .map_err(|_| SubsetError::SubsetTableError(Colr::TAG))?;
        }

        //varIndexMap offset pos = 26
        if self
            .var_index_map()
            .transpose()
            .map_err(|_| SubsetError::SubsetTableError(Colr::TAG))?
            .is_some()
        {
            if let Some(deltaset_index_map_subset_plan) =
                create_deltaset_index_map_subset_plan(plan)
            {
                Offset32::serialize_serialize::<DeltaSetIndexMap>(
                    s,
                    &deltaset_index_map_subset_plan,
                    26,
                )
                .map_err(|_| SubsetError::SubsetTableError(Colr::TAG))?;
            }
        }
        Ok(())
    }
}

// serialize header and V0 tables, format is decided by subset_to_v0 flag
//ref: <https://github.com/harfbuzz/harfbuzz/blob/bda5b832b0bc0090f7db0577ef501c5ca56f20c8/src/OT/Color/COLR/COLR.hh#L2353>
fn serialize_v0(
    colr: &Colr,
    plan: &Plan,
    s: &mut Serializer,
    subset_to_v0: bool,
) -> Result<(), SerializeErrorFlags> {
    let num_records = colr.num_base_glyph_records();
    if num_records == 0 && subset_to_v0 {
        return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
    }

    let base_glyph_records = colr
        .base_glyph_records()
        .transpose()
        .map_err(|_| SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR)?;

    let layer_records = colr
        .layer_records()
        .transpose()
        .map_err(|_| SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR)?;

    if base_glyph_records.is_none() || layer_records.is_none() {
        if subset_to_v0 {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        } else {
            // allocate V1 header: min byte size = 34
            return s.allocate_size(34, false).map(|_| ());
        }
    }

    let base_glyph_records = base_glyph_records.unwrap();
    let layer_records = layer_records.unwrap();

    // allocate V0 header: min byte size = 14
    s.allocate_size(14, false)?;
    // if needed, allocate additional V1 header size = 20
    if !subset_to_v0 {
        s.allocate_size(20, false)?;
    }

    let num_bit_storage = 16 - num_records.leading_zeros() as usize;
    let glyph_set = &plan.glyphset_colred;
    let retained_record_idxes: Vec<usize> =
        if num_records as usize > glyph_set.len() as usize * num_bit_storage {
            glyph_set
                .iter()
                .filter_map(|g| {
                    base_glyph_records
                        .binary_search_by_key(&g.to_u32(), |record| record.glyph_id().to_u32())
                        .ok()
                })
                .collect()
        } else {
            base_glyph_records
                .iter()
                .enumerate()
                .filter_map(|(idx, record)| {
                    if !glyph_set.contains(GlyphId::from(record.glyph_id())) {
                        None
                    } else {
                        Some(idx)
                    }
                })
                .collect()
        };

    // Base glyphs sharing layers each get their own copy in the output.
    // Drop v0 instead of overflowing the 16-bit numLayerRecords field.
    // ref: <https://github.com/harfbuzz/harfbuzz/blob/c5dedbef338fd9300a38603b24a6137c397c70ec/src/OT/Color/COLR/COLR.hh#L3001-L3009>
    let total_layers = retained_record_idxes.iter().try_fold(0u16, |acc, &idx| {
        acc.checked_add(base_glyph_records[idx].num_layers())
    });
    if retained_record_idxes.is_empty() || total_layers.is_none() {
        if subset_to_v0 {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        return Ok(());
    }

    // serialize base glyph records, offset_pos = 4
    let mut num_layers = 0;
    Offset32::serialize_subset(
        &base_glyph_records,
        s,
        plan,
        (&retained_record_idxes, &mut num_layers),
        4,
    )?;

    //update num base glyph records
    s.copy_assign(2, retained_record_idxes.len() as u16);
    //update num layer records
    s.copy_assign(12, num_layers);

    //serialize layer records, offset_pos = 8
    Offset32::serialize_subset(
        &layer_records,
        s,
        plan,
        (base_glyph_records, &retained_record_idxes),
        8,
    )
}

impl<'a> SubsetTable<'a> for &[BaseGlyph] {
    type ArgsForSubset = (&'a [usize], &'a mut u16);
    type Output = ();
    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        args: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        let (retained_record_idxes, num_layers) = args;
        let glyph_map = &plan.glyph_map;
        for idx in retained_record_idxes {
            let record = self.get(*idx).unwrap();
            let old_gid = GlyphId::from(record.glyph_id());
            let Some(new_gid) = glyph_map.get(&old_gid) else {
                return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER));
            };
            s.embed(new_gid.to_u32() as u16)?;
            s.embed(*num_layers)?;

            let record_num_layers = record.num_layers();
            s.embed(record_num_layers)?;

            *num_layers = num_layers
                .checked_add(record_num_layers)
                .ok_or_else(|| s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER))?;
        }
        Ok(())
    }
}

impl<'a> SubsetTable<'a> for &[Layer] {
    type ArgsForSubset = (&'a [BaseGlyph], &'a [usize]);
    type Output = ();
    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        args: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        let (base_glyph_records, retained_record_idxes) = args;
        let glyph_map = &plan.glyph_map;
        let palettes_map = &plan.colr_palettes;
        for idx in retained_record_idxes {
            let record = base_glyph_records.get(*idx).unwrap();
            let layer_idx = record.first_layer_index() as usize;
            let record_num_layers = record.num_layers() as usize;

            for i in layer_idx..layer_idx + record_num_layers {
                let Some(layer_record) = self.get(i) else {
                    return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER));
                };

                let old_gid = GlyphId::from(layer_record.glyph_id());
                let Some(new_gid) = glyph_map.get(&old_gid) else {
                    return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER));
                };
                let palette_idx = layer_record.palette_index();
                let Some(new_palette_idx) = palettes_map.get(&palette_idx) else {
                    return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER));
                };

                s.embed(new_gid.to_u32() as u16)?;
                s.embed(*new_palette_idx)?;
            }
        }
        Ok(())
    }
}

impl SubsetTable<'_> for BaseGlyphList<'_> {
    type ArgsForSubset = ();
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        _args: Self::ArgsForSubset,
    ) -> Result<Self::Output, SerializeErrorFlags> {
        // num BaseGlyphPaint initialized to 0
        let num_pos = s.embed(0_u32)?;

        let mut num = 0_u32;
        for paint_record in self.base_glyph_paint_records() {
            if paint_record.paint_offset().is_null() {
                continue;
            }
            if !plan
                .glyphset_colred
                .contains(GlyphId::from(paint_record.glyph_id()))
            {
                continue;
            }
            paint_record.subset(plan, s, self)?;
            num += 1;
        }

        s.copy_assign(num_pos, num);
        Ok(())
    }
}

impl<'a> SubsetTable<'a> for BaseGlyphPaint {
    type ArgsForSubset = &'a BaseGlyphList<'a>;
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        base_glyph_list: &BaseGlyphList,
    ) -> Result<Self::Output, SerializeErrorFlags> {
        let old_gid = GlyphId::from(self.glyph_id());
        let Some(new_gid) = plan.glyph_map.get(&old_gid) else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER));
        };

        s.embed(new_gid.to_u32() as u16)?;

        let offset_pos = s.embed(0_u32)?;
        let Ok(paint) = self.paint(base_glyph_list.offset_data()) else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
        };
        Offset32::serialize_subset(&paint, s, plan, 0, offset_pos)
    }
}

impl SubsetTable<'_> for LayerList<'_> {
    type ArgsForSubset = ();
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        _args: Self::ArgsForSubset,
    ) -> Result<Self::Output, SerializeErrorFlags> {
        let layers_map = &plan.colrv1_layers;
        if layers_map.is_empty() {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        s.embed(layers_map.len() as u32)?;

        let paint_offsets = self.paints();
        let num_layers = self.num_layers();
        for idx in 0..num_layers {
            if !layers_map.contains_key(&idx) {
                continue;
            }
            paint_offsets.subset_offset(idx as usize, s, plan, 0)?;
        }
        Ok(())
    }
}

impl SubsetTable<'_> for ClipList<'_> {
    type ArgsForSubset = ();
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        _args: Self::ArgsForSubset,
    ) -> Result<Self::Output, SerializeErrorFlags> {
        // Look up the clip of each retained glyph as skrifa does to draw it, rather
        // than walk the glyphs of every clip: clips are meant to be sorted and not
        // to overlap, but nothing stops each of them from covering every glyph.
        // ref: <https://github.com/harfbuzz/harfbuzz/blob/f2b79d995cb415dcc30db2dda5da083b620ad77c/src/OT/Color/COLR/COLR.hh#L2185>
        let mut new_gids_set = IntSet::empty();
        let mut new_gids_offset_map = FastHashMap::default();
        for gid in plan.glyphset_colred.iter() {
            let Some(new_gid) = plan.glyph_map.get(&gid) else {
                continue;
            };
            let Some(clip) = GlyphId16::try_from(gid).ok().and_then(|gid| self.clip(gid)) else {
                continue;
            };
            let offset = clip.clip_box_offset();
            if offset.is_null() {
                continue;
            }

            let new_gid = new_gid.to_u32() as u16;
            new_gids_set.insert(new_gid);
            new_gids_offset_map.insert(new_gid, offset);
        }

        if new_gids_set.is_empty() {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }

        s.embed(self.format())?;
        let num_clips_pos = s.embed(0_u32)?;
        let num_clips = serialize_clips(self, s, plan, &new_gids_set, &new_gids_offset_map)?;
        s.copy_assign(num_clips_pos, num_clips);
        Ok(())
    }
}

fn serialize_clips(
    clip_list: &ClipList,
    s: &mut Serializer,
    plan: &Plan,
    gids_set: &IntSet<u16>,
    gids_offset_map: &FastHashMap<u16, Offset24>,
) -> Result<u32, SerializeErrorFlags> {
    let mut count = 0;

    let mut start_gid = gids_set.first().unwrap();
    let mut prev_gid = start_gid;

    let mut prev_offset = gids_offset_map.get(&start_gid).unwrap();

    for g in gids_set.iter().skip(1) {
        let offset = gids_offset_map
            .get(&g)
            .ok_or(SerializeErrorFlags::SERIALIZE_ERROR_OTHER)?;
        if g == prev_gid + 1 && offset == prev_offset {
            prev_gid = g;
            continue;
        }

        let clip_box: ClipBox = prev_offset
            .resolve(clip_list.offset_data())
            .map_err(|_| SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR)?;

        serialize_clip(s, plan, start_gid, prev_gid, &clip_box)?;
        count += 1;

        start_gid = g;
        prev_gid = g;
        prev_offset = offset;
    }

    // last one
    let clip_box: ClipBox = prev_offset
        .resolve(clip_list.offset_data())
        .map_err(|_| SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR)?;

    serialize_clip(s, plan, start_gid, prev_gid, &clip_box)?;
    count += 1;

    Ok(count)
}

fn serialize_clip(
    s: &mut Serializer,
    plan: &Plan,
    start: u16,
    end: u16,
    clip_box: &ClipBox,
) -> Result<(), SerializeErrorFlags> {
    s.embed(start)?;
    s.embed(end)?;
    let offset_pos = s.embed_bytes(&[0_u8; 3])?;
    Offset24::serialize_subset(clip_box, s, plan, (), offset_pos)
}

impl SubsetTable<'_> for ClipBox<'_> {
    type ArgsForSubset = ();
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        args: Self::ArgsForSubset,
    ) -> Result<Self::Output, SerializeErrorFlags> {
        match self {
            Self::Format1(item) => item.subset(plan, s, args),
            Self::Format2(item) => item.subset(plan, s, args),
        }
    }
}

impl SubsetTable<'_> for ClipBoxFormat1<'_> {
    type ArgsForSubset = ();
    type Output = ();

    fn subset(
        &self,
        _plan: &Plan,
        s: &mut Serializer,
        _args: Self::ArgsForSubset,
    ) -> Result<Self::Output, SerializeErrorFlags> {
        s.embed_bytes(self.min_table_bytes()).map(|_| ())
    }
}

impl SubsetTable<'_> for ClipBoxFormat2<'_> {
    type ArgsForSubset = ();
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        _args: Self::ArgsForSubset,
    ) -> Result<Self::Output, SerializeErrorFlags> {
        let start_pos = s.embed_bytes(self.min_table_bytes())?;

        let varidx_base = self.var_index_base();
        if varidx_base != NO_VARIATION_INDEX {
            let Some((new_varidx, _)) = plan.colr_varidx_delta_map.get(&varidx_base) else {
                return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER));
            };
            // update VarIdxBase
            s.copy_assign(
                start_pos + self.var_index_base_byte_range().start,
                *new_varidx,
            );
        }
        Ok(())
    }
}

fn create_deltaset_index_map_subset_plan(plan: &Plan) -> Option<DeltaSetIndexMapSerializePlan<'_>> {
    let deltaset_idx_varidx_map = &plan.colr_new_deltaset_idx_varidx_map;
    let count = deltaset_idx_varidx_map.len();
    if count == 0 {
        return None;
    }

    let mut last_idx = count as u32 - 1;
    let last_varidx = deltaset_idx_varidx_map.get(&last_idx).unwrap();

    for i in (0..last_idx).rev() {
        let var_idx = deltaset_idx_varidx_map.get(&i).unwrap();
        if var_idx != last_varidx {
            break;
        }
        last_idx = i;
    }
    let map_count = last_idx + 1;
    let mut outer_bit_count = 1;
    let mut inner_bit_count = 1;

    for idx in 0..map_count {
        let var_idx = deltaset_idx_varidx_map.get(&idx).unwrap();

        let outer = var_idx >> 16;
        let bit_count = 32 - outer.leading_zeros();
        outer_bit_count = outer_bit_count.max(bit_count);

        let inner = var_idx & 0xFFFF;
        let bit_count = 32 - inner.leading_zeros();
        inner_bit_count = inner_bit_count.max(bit_count);
    }
    Some(DeltaSetIndexMapSerializePlan::new(
        outer_bit_count as u8,
        inner_bit_count as u8,
        &plan.colr_new_deltaset_idx_varidx_map,
        map_count,
    ))
}

impl SubsetTable<'_> for ColorStop {
    type ArgsForSubset = ();
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        _args: Self::ArgsForSubset,
    ) -> Result<Self::Output, SerializeErrorFlags> {
        s.embed(self.stop_offset())?;
        let palette_idx = self.palette_index();
        let Some(new_idx) = plan.colr_palettes.get(&palette_idx) else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER));
        };
        s.embed(*new_idx)?;
        s.embed(self.alpha()).map(|_| ())
    }
}

impl SubsetTable<'_> for VarColorStop {
    type ArgsForSubset = ();
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        _args: Self::ArgsForSubset,
    ) -> Result<Self::Output, SerializeErrorFlags> {
        s.embed(self.stop_offset())?;
        let palette_idx = self.palette_index();
        let Some(new_idx) = plan.colr_palettes.get(&palette_idx) else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER));
        };
        s.embed(*new_idx)?;
        s.embed(self.alpha())?;

        let varidx_base = self.var_index_base();
        if varidx_base != NO_VARIATION_INDEX {
            let Some((new_varidx, _)) = plan.colr_varidx_delta_map.get(&varidx_base) else {
                return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER));
            };
            // update VarIdxBase
            s.embed(*new_varidx).map(|_| ())
        } else {
            s.embed(varidx_base).map(|_| ())
        }
    }
}

impl SubsetTable<'_> for ColorLine<'_> {
    type ArgsForSubset = ();
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        _args: Self::ArgsForSubset,
    ) -> Result<Self::Output, SerializeErrorFlags> {
        s.visit_table(self)?;
        s.embed(self.extend())?;
        s.embed(self.num_stops())?;

        for stop in self.color_stops() {
            stop.subset(plan, s, ())?;
        }
        Ok(())
    }
}

impl SubsetTable<'_> for VarColorLine<'_> {
    type ArgsForSubset = ();
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        _args: Self::ArgsForSubset,
    ) -> Result<Self::Output, SerializeErrorFlags> {
        s.visit_table(self)?;
        s.embed(self.extend())?;
        s.embed(self.num_stops())?;

        for stop in self.color_stops() {
            stop.subset(plan, s, ())?;
        }
        Ok(())
    }
}

/// Subsets a paint at `nesting_level`, the number of paints that lead to it.
///
/// Like HarfBuzz's sanitizer, this fails a table whose paints nest deeper than
/// [`MAX_NESTING_LEVEL`](crate::MAX_NESTING_LEVEL), and counts the paint against
/// the [layout walk](Serializer::layout_walk), since any number of offsets can
/// lead to it.
impl SubsetTable<'_> for Paint<'_> {
    type ArgsForSubset = usize;
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        nesting_level: Self::ArgsForSubset,
    ) -> Result<Self::Output, SerializeErrorFlags> {
        if nesting_level >= crate::MAX_NESTING_LEVEL {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
        }
        s.visit_table(self)?;
        let nesting_level = nesting_level + 1;
        match self {
            Self::ColrLayers(item) => item.subset(plan, s, ()),
            Self::Solid(item) => item.subset(plan, s, ()),
            Self::VarSolid(item) => item.subset(plan, s, ()),
            Self::LinearGradient(item) => item.subset(plan, s, ()),
            Self::VarLinearGradient(item) => item.subset(plan, s, ()),
            Self::RadialGradient(item) => item.subset(plan, s, ()),
            Self::VarRadialGradient(item) => item.subset(plan, s, ()),
            Self::SweepGradient(item) => item.subset(plan, s, ()),
            Self::VarSweepGradient(item) => item.subset(plan, s, ()),
            Self::Glyph(item) => item.subset(plan, s, nesting_level),
            Self::Glyph2(item) => item.subset(plan, s, nesting_level),
            Self::ColrGlyph(item) => item.subset(plan, s, ()),
            Self::Transform(item) => item.subset(plan, s, nesting_level),
            Self::VarTransform(item) => item.subset(plan, s, nesting_level),
            Self::Translate(item) => item.subset(plan, s, nesting_level),
            Self::VarTranslate(item) => item.subset(plan, s, nesting_level),
            Self::Scale(item) => item.subset(plan, s, nesting_level),
            Self::VarScale(item) => item.subset(plan, s, nesting_level),
            Self::ScaleAroundCenter(item) => item.subset(plan, s, nesting_level),
            Self::VarScaleAroundCenter(item) => item.subset(plan, s, nesting_level),
            Self::ScaleUniform(item) => item.subset(plan, s, nesting_level),
            Self::VarScaleUniform(item) => item.subset(plan, s, nesting_level),
            Self::ScaleUniformAroundCenter(item) => item.subset(plan, s, nesting_level),
            Self::VarScaleUniformAroundCenter(item) => item.subset(plan, s, nesting_level),
            Self::Rotate(item) => item.subset(plan, s, nesting_level),
            Self::VarRotate(item) => item.subset(plan, s, nesting_level),
            Self::RotateAroundCenter(item) => item.subset(plan, s, nesting_level),
            Self::VarRotateAroundCenter(item) => item.subset(plan, s, nesting_level),
            Self::Skew(item) => item.subset(plan, s, nesting_level),
            Self::VarSkew(item) => item.subset(plan, s, nesting_level),
            Self::SkewAroundCenter(item) => item.subset(plan, s, nesting_level),
            Self::VarSkewAroundCenter(item) => item.subset(plan, s, nesting_level),
            Self::Composite(item) => item.subset(plan, s, nesting_level),
        }
    }
}

impl SubsetTable<'_> for PaintColrLayers<'_> {
    type ArgsForSubset = ();
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        _args: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        let start_pos = s.embed_bytes(self.min_table_bytes())?;

        let old_layer_idx = self.first_layer_index();
        let new_layer_idx = if self.num_layers() == 0 {
            0
        } else {
            let new_idx = plan
                .colrv1_layers
                .get(&old_layer_idx)
                .ok_or_else(|| s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER))?;
            *new_idx
        };
        s.copy_assign(start_pos + 2, new_layer_idx);
        Ok(())
    }
}

impl SubsetTable<'_> for PaintSolid<'_> {
    type ArgsForSubset = ();
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        _args: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        let start_pos = s.embed_bytes(self.min_table_bytes())?;
        let palette_idx = self.palette_index();
        let Some(new_idx) = plan.colr_palettes.get(&palette_idx) else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER));
        };
        s.copy_assign(start_pos + 1, *new_idx);
        Ok(())
    }
}

impl SubsetTable<'_> for PaintVarSolid<'_> {
    type ArgsForSubset = ();
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        _args: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        let start_pos = s.embed_bytes(self.min_table_bytes())?;
        let palette_idx = self.palette_index();
        let Some(new_idx) = plan.colr_palettes.get(&palette_idx) else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER));
        };
        s.copy_assign(start_pos + 1, *new_idx);

        let varidx_base = self.var_index_base();
        if varidx_base != NO_VARIATION_INDEX {
            let Some((new_varidx, _)) = plan.colr_varidx_delta_map.get(&varidx_base) else {
                return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER));
            };
            // update VarIdxBase
            s.copy_assign(start_pos + 5, *new_varidx);
        }
        Ok(())
    }
}

impl SubsetTable<'_> for PaintLinearGradient<'_> {
    type ArgsForSubset = ();
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        _args: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        if self.color_line_offset().is_null() {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        let start_pos = s.embed_bytes(self.min_table_bytes())?;
        let Ok(color_line) = self.color_line() else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
        };
        //colorline offset pos = 1
        Offset24::serialize_subset(&color_line, s, plan, (), start_pos + 1)
    }
}

impl SubsetTable<'_> for PaintVarLinearGradient<'_> {
    type ArgsForSubset = ();
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        _args: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        if self.color_line_offset().is_null() {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        let start_pos = s.embed_bytes(self.min_table_bytes())?;
        let Ok(color_line) = self.color_line() else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
        };
        //colorline offset pos = 1
        Offset24::serialize_subset(&color_line, s, plan, (), start_pos + 1)?;

        let varidx_base = self.var_index_base();
        if varidx_base != NO_VARIATION_INDEX {
            let Some((new_varidx, _)) = plan.colr_varidx_delta_map.get(&varidx_base) else {
                return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER));
            };
            // update VarIdxBase
            let pos = start_pos + self.var_index_base_byte_range().start;
            s.copy_assign(pos, *new_varidx);
        }
        Ok(())
    }
}

impl SubsetTable<'_> for PaintRadialGradient<'_> {
    type ArgsForSubset = ();
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        _args: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        if self.color_line_offset().is_null() {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        let start_pos = s.embed_bytes(self.min_table_bytes())?;
        let Ok(color_line) = self.color_line() else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
        };
        //colorline offset pos = 1
        Offset24::serialize_subset(&color_line, s, plan, (), start_pos + 1)
    }
}

impl SubsetTable<'_> for PaintVarRadialGradient<'_> {
    type ArgsForSubset = ();
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        _args: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        if self.color_line_offset().is_null() {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        let start_pos = s.embed_bytes(self.min_table_bytes())?;
        let Ok(color_line) = self.color_line() else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
        };
        //colorline offset pos = 1
        Offset24::serialize_subset(&color_line, s, plan, (), start_pos + 1)?;

        let varidx_base = self.var_index_base();
        if varidx_base != NO_VARIATION_INDEX {
            let Some((new_varidx, _)) = plan.colr_varidx_delta_map.get(&varidx_base) else {
                return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER));
            };
            // update VarIdxBase
            let pos = start_pos + self.var_index_base_byte_range().start;
            s.copy_assign(pos, *new_varidx);
        }
        Ok(())
    }
}

impl SubsetTable<'_> for PaintSweepGradient<'_> {
    type ArgsForSubset = ();
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        _args: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        if self.color_line_offset().is_null() {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        let start_pos = s.embed_bytes(self.min_table_bytes())?;
        let Ok(color_line) = self.color_line() else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
        };
        //colorline offset pos = 1
        Offset24::serialize_subset(&color_line, s, plan, (), start_pos + 1)
    }
}

impl SubsetTable<'_> for PaintVarSweepGradient<'_> {
    type ArgsForSubset = ();
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        _args: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        if self.color_line_offset().is_null() {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        let start_pos = s.embed_bytes(self.min_table_bytes())?;

        let Ok(color_line) = self.color_line() else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
        };
        //colorline offset pos = 1
        Offset24::serialize_subset(&color_line, s, plan, (), start_pos + 1)?;

        let varidx_base = self.var_index_base();
        if varidx_base != NO_VARIATION_INDEX {
            let Some((new_varidx, _)) = plan.colr_varidx_delta_map.get(&varidx_base) else {
                return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER));
            };
            // update VarIdxBase
            let pos = start_pos + self.var_index_base_byte_range().start;
            s.copy_assign(pos, *new_varidx);
        }
        Ok(())
    }
}

impl SubsetTable<'_> for PaintGlyph<'_> {
    type ArgsForSubset = usize;
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        nesting_level: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        if self.paint_offset().is_null() {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        s.embed(self.format())?;
        let offset_pos = s.embed_bytes(&[0_u8; 3])?;

        let old_gid = GlyphId::from(self.glyph_id());
        let Some(new_gid) = plan.glyph_map.get(&old_gid) else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER));
        };
        s.embed(new_gid.to_u32() as u16)?;

        let Ok(paint) = self.paint() else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
        };
        Offset24::serialize_subset(&paint, s, plan, nesting_level, offset_pos)
    }
}

impl SubsetTable<'_> for PaintGlyph2<'_> {
    type ArgsForSubset = usize;
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        nesting_level: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        if self.paint_offset().is_null() {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        let old_gid = GlyphId::from(self.glyph_id());
        let Some(new_gid) = plan.glyph_map.get(&old_gid) else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER));
        };
        let Some(new_gid) = GlyphId24::checked_new(new_gid.to_u32()) else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER));
        };
        let fits_u16 = new_gid.to_u32() <= u16::MAX as u32;
        s.embed(if fits_u16 { 10u8 } else { self.format() })?;
        let offset_pos = s.embed_bytes(&[0_u8; 3])?;
        if fits_u16 {
            s.embed(new_gid.to_u32() as u16)?;
        } else {
            s.embed(new_gid)?;
        }

        let Ok(paint) = self.paint() else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
        };
        Offset24::serialize_subset(&paint, s, plan, nesting_level, offset_pos)
    }
}

impl SubsetTable<'_> for PaintColrGlyph<'_> {
    type ArgsForSubset = ();
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        _args: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        s.embed(self.format())?;

        let old_gid = GlyphId::from(self.glyph_id());
        let Some(new_gid) = plan.glyph_map.get(&old_gid) else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER));
        };
        s.embed(new_gid.to_u32() as u16).map(|_| ())
    }
}

impl SubsetTable<'_> for Affine2x3<'_> {
    type ArgsForSubset = ();
    type Output = ();

    fn subset(
        &self,
        _plan: &Plan,
        s: &mut Serializer,
        _args: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        s.visit_table(self)?;
        s.embed_bytes(self.min_table_bytes()).map(|_| ())
    }
}

impl SubsetTable<'_> for VarAffine2x3<'_> {
    type ArgsForSubset = ();
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        _args: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        s.visit_table(self)?;
        let start_pos = s.embed_bytes(self.min_table_bytes())?;
        let varidx_base = self.var_index_base();
        if varidx_base != NO_VARIATION_INDEX {
            let Some((new_varidx, _)) = plan.colr_varidx_delta_map.get(&varidx_base) else {
                return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER));
            };
            // update VarIdxBase
            let pos = start_pos + self.var_index_base_byte_range().start;
            s.copy_assign(pos, *new_varidx);
        }
        Ok(())
    }
}

impl SubsetTable<'_> for PaintTransform<'_> {
    type ArgsForSubset = usize;
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        nesting_level: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        if self.paint_offset().is_null() || self.transform_offset().is_null() {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        s.embed(self.format())?;

        let paint_pos = s.embed_bytes(&[0_u8; 3])?;
        let transform_pos = s.embed_bytes(&[0_u8; 3])?;

        let Ok(paint) = self.paint() else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
        };
        Offset24::serialize_subset(&paint, s, plan, nesting_level, paint_pos)?;

        let Ok(affine) = self.transform() else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
        };
        Offset24::serialize_subset(&affine, s, plan, (), transform_pos)
    }
}

impl SubsetTable<'_> for PaintVarTransform<'_> {
    type ArgsForSubset = usize;
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        nesting_level: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        if self.paint_offset().is_null() || self.transform_offset().is_null() {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        s.embed(self.format())?;

        let paint_pos = s.embed_bytes(&[0_u8; 3])?;
        let transform_pos = s.embed_bytes(&[0_u8; 3])?;

        let Ok(paint) = self.paint() else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
        };
        Offset24::serialize_subset(&paint, s, plan, nesting_level, paint_pos)?;

        let Ok(affine) = self.transform() else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
        };
        Offset24::serialize_subset(&affine, s, plan, (), transform_pos)
    }
}

impl SubsetTable<'_> for PaintTranslate<'_> {
    type ArgsForSubset = usize;
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        nesting_level: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        if self.paint_offset().is_null() {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        let start_pos = s.embed_bytes(self.min_table_bytes())?;
        let Ok(paint) = self.paint() else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
        };
        Offset24::serialize_subset(&paint, s, plan, nesting_level, start_pos + 1)
    }
}

impl SubsetTable<'_> for PaintVarTranslate<'_> {
    type ArgsForSubset = usize;
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        nesting_level: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        if self.paint_offset().is_null() {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        let start_pos = s.embed_bytes(self.min_table_bytes())?;
        let Ok(paint) = self.paint() else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
        };
        Offset24::serialize_subset(&paint, s, plan, nesting_level, start_pos + 1)?;

        let varidx_base = self.var_index_base();
        if varidx_base != NO_VARIATION_INDEX {
            let Some((new_varidx, _)) = plan.colr_varidx_delta_map.get(&varidx_base) else {
                return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER));
            };
            // update VarIdxBase
            let pos = start_pos + self.var_index_base_byte_range().start;
            s.copy_assign(pos, *new_varidx);
        }
        Ok(())
    }
}

impl SubsetTable<'_> for PaintScale<'_> {
    type ArgsForSubset = usize;
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        nesting_level: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        if self.paint_offset().is_null() {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        let start_pos = s.embed_bytes(self.min_table_bytes())?;
        let Ok(paint) = self.paint() else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
        };
        Offset24::serialize_subset(&paint, s, plan, nesting_level, start_pos + 1)
    }
}

impl SubsetTable<'_> for PaintVarScale<'_> {
    type ArgsForSubset = usize;
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        nesting_level: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        if self.paint_offset().is_null() {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        let start_pos = s.embed_bytes(self.min_table_bytes())?;
        let Ok(paint) = self.paint() else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
        };
        Offset24::serialize_subset(&paint, s, plan, nesting_level, start_pos + 1)?;

        let varidx_base = self.var_index_base();
        if varidx_base != NO_VARIATION_INDEX {
            let Some((new_varidx, _)) = plan.colr_varidx_delta_map.get(&varidx_base) else {
                return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER));
            };
            // update VarIdxBase
            let pos = start_pos + self.var_index_base_byte_range().start;
            s.copy_assign(pos, *new_varidx);
        }
        Ok(())
    }
}

impl SubsetTable<'_> for PaintScaleAroundCenter<'_> {
    type ArgsForSubset = usize;
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        nesting_level: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        if self.paint_offset().is_null() {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        let start_pos = s.embed_bytes(self.min_table_bytes())?;
        let Ok(paint) = self.paint() else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
        };
        Offset24::serialize_subset(&paint, s, plan, nesting_level, start_pos + 1)
    }
}

impl SubsetTable<'_> for PaintVarScaleAroundCenter<'_> {
    type ArgsForSubset = usize;
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        nesting_level: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        if self.paint_offset().is_null() {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        let start_pos = s.embed_bytes(self.min_table_bytes())?;
        let Ok(paint) = self.paint() else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
        };
        Offset24::serialize_subset(&paint, s, plan, nesting_level, start_pos + 1)?;

        let varidx_base = self.var_index_base();
        if varidx_base != NO_VARIATION_INDEX {
            let Some((new_varidx, _)) = plan.colr_varidx_delta_map.get(&varidx_base) else {
                return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER));
            };
            // update VarIdxBase
            let pos = start_pos + self.var_index_base_byte_range().start;
            s.copy_assign(pos, *new_varidx);
        }
        Ok(())
    }
}

impl SubsetTable<'_> for PaintScaleUniform<'_> {
    type ArgsForSubset = usize;
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        nesting_level: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        if self.paint_offset().is_null() {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        let start_pos = s.embed_bytes(self.min_table_bytes())?;
        let Ok(paint) = self.paint() else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
        };
        Offset24::serialize_subset(&paint, s, plan, nesting_level, start_pos + 1)
    }
}

impl SubsetTable<'_> for PaintVarScaleUniform<'_> {
    type ArgsForSubset = usize;
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        nesting_level: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        if self.paint_offset().is_null() {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        let start_pos = s.embed_bytes(self.min_table_bytes())?;
        let Ok(paint) = self.paint() else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
        };
        Offset24::serialize_subset(&paint, s, plan, nesting_level, start_pos + 1)?;

        let varidx_base = self.var_index_base();
        if varidx_base != NO_VARIATION_INDEX {
            let Some((new_varidx, _)) = plan.colr_varidx_delta_map.get(&varidx_base) else {
                return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER));
            };
            // update VarIdxBase
            let pos = start_pos + self.var_index_base_byte_range().start;
            s.copy_assign(pos, *new_varidx);
        }
        Ok(())
    }
}

impl SubsetTable<'_> for PaintScaleUniformAroundCenter<'_> {
    type ArgsForSubset = usize;
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        nesting_level: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        if self.paint_offset().is_null() {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        let start_pos = s.embed_bytes(self.min_table_bytes())?;
        let Ok(paint) = self.paint() else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
        };
        Offset24::serialize_subset(&paint, s, plan, nesting_level, start_pos + 1)
    }
}

impl SubsetTable<'_> for PaintVarScaleUniformAroundCenter<'_> {
    type ArgsForSubset = usize;
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        nesting_level: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        if self.paint_offset().is_null() {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        let start_pos = s.embed_bytes(self.min_table_bytes())?;
        let Ok(paint) = self.paint() else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
        };
        Offset24::serialize_subset(&paint, s, plan, nesting_level, start_pos + 1)?;

        let varidx_base = self.var_index_base();
        if varidx_base != NO_VARIATION_INDEX {
            let Some((new_varidx, _)) = plan.colr_varidx_delta_map.get(&varidx_base) else {
                return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER));
            };
            // update VarIdxBase
            let pos = start_pos + self.var_index_base_byte_range().start;
            s.copy_assign(pos, *new_varidx);
        }
        Ok(())
    }
}

impl SubsetTable<'_> for PaintRotate<'_> {
    type ArgsForSubset = usize;
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        nesting_level: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        if self.paint_offset().is_null() {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        let start_pos = s.embed_bytes(self.min_table_bytes())?;
        let Ok(paint) = self.paint() else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
        };
        Offset24::serialize_subset(&paint, s, plan, nesting_level, start_pos + 1)
    }
}

impl SubsetTable<'_> for PaintVarRotate<'_> {
    type ArgsForSubset = usize;
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        nesting_level: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        if self.paint_offset().is_null() {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        let start_pos = s.embed_bytes(self.min_table_bytes())?;
        let Ok(paint) = self.paint() else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
        };
        Offset24::serialize_subset(&paint, s, plan, nesting_level, start_pos + 1)?;

        let varidx_base = self.var_index_base();
        if varidx_base != NO_VARIATION_INDEX {
            let Some((new_varidx, _)) = plan.colr_varidx_delta_map.get(&varidx_base) else {
                return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER));
            };
            // update VarIdxBase
            let pos = start_pos + self.var_index_base_byte_range().start;
            s.copy_assign(pos, *new_varidx);
        }
        Ok(())
    }
}

impl SubsetTable<'_> for PaintRotateAroundCenter<'_> {
    type ArgsForSubset = usize;
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        nesting_level: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        if self.paint_offset().is_null() {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        let start_pos = s.embed_bytes(self.min_table_bytes())?;
        let Ok(paint) = self.paint() else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
        };
        Offset24::serialize_subset(&paint, s, plan, nesting_level, start_pos + 1)
    }
}

impl SubsetTable<'_> for PaintVarRotateAroundCenter<'_> {
    type ArgsForSubset = usize;
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        nesting_level: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        if self.paint_offset().is_null() {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        let start_pos = s.embed_bytes(self.min_table_bytes())?;
        let Ok(paint) = self.paint() else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
        };
        Offset24::serialize_subset(&paint, s, plan, nesting_level, start_pos + 1)?;

        let varidx_base = self.var_index_base();
        if varidx_base != NO_VARIATION_INDEX {
            let Some((new_varidx, _)) = plan.colr_varidx_delta_map.get(&varidx_base) else {
                return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER));
            };
            // update VarIdxBase
            let pos = start_pos + self.var_index_base_byte_range().start;
            s.copy_assign(pos, *new_varidx);
        }
        Ok(())
    }
}

impl SubsetTable<'_> for PaintSkew<'_> {
    type ArgsForSubset = usize;
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        nesting_level: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        if self.paint_offset().is_null() {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        let start_pos = s.embed_bytes(self.min_table_bytes())?;
        let Ok(paint) = self.paint() else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
        };
        Offset24::serialize_subset(&paint, s, plan, nesting_level, start_pos + 1)
    }
}

impl SubsetTable<'_> for PaintVarSkew<'_> {
    type ArgsForSubset = usize;
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        nesting_level: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        if self.paint_offset().is_null() {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        let start_pos = s.embed_bytes(self.min_table_bytes())?;
        let Ok(paint) = self.paint() else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
        };
        Offset24::serialize_subset(&paint, s, plan, nesting_level, start_pos + 1)?;

        let varidx_base = self.var_index_base();
        if varidx_base != NO_VARIATION_INDEX {
            let Some((new_varidx, _)) = plan.colr_varidx_delta_map.get(&varidx_base) else {
                return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER));
            };
            // update VarIdxBase
            let pos = start_pos + self.var_index_base_byte_range().start;
            s.copy_assign(pos, *new_varidx);
        }
        Ok(())
    }
}

impl SubsetTable<'_> for PaintSkewAroundCenter<'_> {
    type ArgsForSubset = usize;
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        nesting_level: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        if self.paint_offset().is_null() {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        let start_pos = s.embed_bytes(self.min_table_bytes())?;
        let Ok(paint) = self.paint() else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
        };
        Offset24::serialize_subset(&paint, s, plan, nesting_level, start_pos + 1)
    }
}

impl SubsetTable<'_> for PaintVarSkewAroundCenter<'_> {
    type ArgsForSubset = usize;
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        nesting_level: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        if self.paint_offset().is_null() {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        let start_pos = s.embed_bytes(self.min_table_bytes())?;
        let Ok(paint) = self.paint() else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
        };
        Offset24::serialize_subset(&paint, s, plan, nesting_level, start_pos + 1)?;

        let varidx_base = self.var_index_base();
        if varidx_base != NO_VARIATION_INDEX {
            let Some((new_varidx, _)) = plan.colr_varidx_delta_map.get(&varidx_base) else {
                return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER));
            };
            // update VarIdxBase
            let pos = start_pos + self.var_index_base_byte_range().start;
            s.copy_assign(pos, *new_varidx);
        }
        Ok(())
    }
}

impl SubsetTable<'_> for PaintComposite<'_> {
    type ArgsForSubset = usize;
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        nesting_level: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        // HarfBuzz counts a PaintComposite once more, as its two child paints can
        // double the paths to the paints below it.
        s.visit_table(self)?;
        let source_paint_offset = self.source_paint_offset();
        let backdrop_paint_offset = self.backdrop_paint_offset();
        if source_paint_offset.is_null() && backdrop_paint_offset.is_null() {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        s.embed(self.format())?;
        let src_paint_pos = s.embed_bytes(&[0_u8; 3])?;
        s.embed(self.composite_mode())?;
        let backdrop_paint_pos = s.embed_bytes(&[0_u8; 3])?;

        if !source_paint_offset.is_null() {
            let Ok(src_paint) = self.source_paint() else {
                return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
            };
            Offset24::serialize_subset(&src_paint, s, plan, nesting_level, src_paint_pos)
                .is_empty()?;
        }

        if !backdrop_paint_offset.is_null() {
            let Ok(backdrop_paint) = self.backdrop_paint() else {
                return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
            };
            Offset24::serialize_subset(&backdrop_paint, s, plan, nesting_level, backdrop_paint_pos)
                .is_empty()?;
        }
        Ok(())
    }
}

// downgrade to v0 if we have no v1 glyphs to retain
fn downgrade_to_v0(base_glyph_list: Option<&BaseGlyphList>, plan: &Plan) -> bool {
    if let Some(base_glyph_list) = base_glyph_list {
        for paint_record in base_glyph_list.base_glyph_paint_records() {
            if paint_record.paint_offset().is_null() {
                continue;
            }
            if plan
                .glyphset_colred
                .contains(GlyphId::from(paint_record.glyph_id()))
            {
                return false;
            }
        }
        true
    } else {
        true
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use read_fonts::{types::GlyphId, FontData, FontRead, TableProvider};

    #[test]
    fn test_subset_paint_glyph2_chooses_smallest_glyph_format() {
        let paint = Paint::read(FontData::new(font_test_data::colr::PAINT_GLYPH2)).unwrap();
        for new_gid in [0, 0xffff, 0x10000, 0xffffff] {
            let mut plan = Plan::default();
            plan.glyph_map
                .insert(GlyphId::new(0x123456), GlyphId::new(new_gid));
            plan.colr_palettes.insert(7, 3);
            let mut serializer = Serializer::new(128).unwrap();
            serializer.start_serialize().unwrap();
            paint.subset(&plan, &mut serializer, 0).unwrap();
            serializer.end_serialize();
            assert!(!serializer.in_error());
            let data = serializer.copy_bytes();
            let (glyph_id, child) = match Paint::read(FontData::new(&data)).unwrap() {
                Paint::Glyph(paint) => {
                    assert!(new_gid <= 0xffff);
                    assert_eq!(paint.paint_offset().to_u32(), 6);
                    (paint.glyph_id().to_u32(), paint.paint().unwrap())
                }
                Paint::Glyph2(paint) => {
                    assert!(new_gid > 0xffff);
                    assert_eq!(paint.paint_offset().to_u32(), 7);
                    (paint.glyph_id().to_u32(), paint.paint().unwrap())
                }
                _ => panic!("expected glyph paint"),
            };
            assert_eq!(glyph_id, new_gid);
            let Paint::Solid(solid) = child else {
                panic!("expected PaintSolid");
            };
            assert_eq!(solid.palette_index(), 3);
        }
    }

    #[test]
    fn test_subset_paint_glyph2_rejects_missing_or_overflowing_mapping() {
        let paint = Paint::read(FontData::new(font_test_data::colr::PAINT_GLYPH2)).unwrap();
        for new_gid in [None, Some(0x1000000)] {
            let mut plan = Plan::default();
            if let Some(new_gid) = new_gid {
                plan.glyph_map
                    .insert(GlyphId::new(0x123456), GlyphId::new(new_gid));
            }
            let mut serializer = Serializer::new(128).unwrap();
            serializer.start_serialize().unwrap();
            assert!(paint.subset(&plan, &mut serializer, 0).is_err());
            assert!(serializer.in_error());
        }
    }

    // Subsets the paint at the start of `paints`, with the budget of a COLR table of that size.
    fn subset_root_paint(paints: &[u8]) -> Result<Vec<u8>, SerializeErrorFlags> {
        let paint = Paint::read(FontData::new(paints)).unwrap();
        let mut plan = Plan::default();
        plan.colr_palettes.insert(0, 0);
        let mut s = Serializer::new(1 << 16).unwrap();
        s.start_serialize().unwrap();
        s.set_layout_walk(OpsWalk::new(FontData::new(paints)));
        let offset_pos = s.embed(0_u32).unwrap();
        Offset32::serialize_subset(&paint, &mut s, &plan, 0, offset_pos)?;
        s.end_serialize();
        assert!(!s.in_error());
        Ok(s.copy_bytes())
    }

    // PaintSolid: format, palette index, alpha
    const PAINT_SOLID: [u8; 5] = [2, 0, 0, 0x40, 0];

    #[test]
    fn test_subset_shared_paints() {
        // both paint offsets of each PaintComposite point to the next one
        let ladder = |steps| {
            let mut paints = [32, 0, 0, 8, 3, 0, 0, 8].repeat(steps);
            paints.extend(PAINT_SOLID);
            paints
        };
        // 2^8 - 1 visits of a PaintComposite, each counted twice, and 2^8 of the
        // PaintSolid: 5360 bytes, within 16384
        let paints = ladder(8);
        let subsetted_data = subset_root_paint(&paints).unwrap();
        assert_eq!(subsetted_data[..4], [0, 0, 0, 4]);
        // the serializer shares what is the same
        assert_eq!(subsetted_data[4..], paints);

        // 2^61 visits
        assert!(subset_root_paint(&ladder(60)).is_err());
    }

    #[test]
    fn test_subset_shared_color_line() {
        // A ladder of PaintComposites leads to a PaintLinearGradient once for every
        // path, and its ColorLine of 1000 stops is subset each time.
        let ladder = |steps| {
            let mut paints = [32, 0, 0, 8, 3, 0, 0, 8].repeat(steps);
            // PaintLinearGradient: format, color line offset, points
            paints.extend([4, 0, 0, 16]);
            paints.extend([0; 12]);
            // ColorLine: extend, number of stops, stops
            paints.extend([0, 0x03, 0xE8]);
            paints.extend([0, 0, 0, 0, 0x40, 0].repeat(1000));
            paints
        };
        // 64 visits of the 6003 bytes of the ColorLine, and 2032 bytes of paints,
        // are within 64 times the 6067 bytes of the paints
        let paints = ladder(6);
        assert_eq!(subset_root_paint(&paints).unwrap()[4..], paints);
        // 128 visits are not
        assert!(subset_root_paint(&ladder(7)).is_err());
    }

    #[test]
    fn test_subset_paint_nesting_limit() {
        // PaintTranslate: format, paint offset, dx, dy
        let nested_paints = |num_translates| {
            let mut paints = [14, 0, 0, 8, 0, 0, 0, 0].repeat(num_translates);
            paints.extend(PAINT_SOLID);
            paints
        };
        let paints = nested_paints(crate::MAX_NESTING_LEVEL - 1);
        assert_eq!(subset_root_paint(&paints).unwrap()[4..], paints);

        let paints = nested_paints(crate::MAX_NESTING_LEVEL);
        assert!(subset_root_paint(&paints).is_err());
    }

    // Subsets `data`, a ClipList, to glyphs `0..num_glyphs`, and returns the (first glyph, last
    // glyph, x_min of the box) of each clip of the subset.
    fn subset_clip_list(data: &[u8], num_glyphs: u32) -> Vec<(u32, u32, i16)> {
        let clip_list = ClipList::read(FontData::new(data)).unwrap();
        let mut plan = Plan::default();
        for gid in 0..num_glyphs {
            plan.glyphset_colred.insert(GlyphId::from(gid));
            plan.glyph_map
                .insert(GlyphId::from(gid), GlyphId::from(gid));
        }

        let mut s = Serializer::new(1024).unwrap();
        assert_eq!(s.start_serialize(), Ok(()));
        assert_eq!(clip_list.subset(&plan, &mut s, ()), Ok(()));
        s.end_serialize();

        let subset_data = s.copy_bytes();
        let subset_clip_list = ClipList::read(FontData::new(&subset_data)).unwrap();
        subset_clip_list
            .clips()
            .iter()
            .map(|clip| {
                let Ok(ClipBox::Format1(clip_box)) = clip.clip_box(subset_clip_list.offset_data())
                else {
                    panic!("expected ClipBoxFormat1");
                };
                (
                    clip.start_glyph_id().to_u32(),
                    clip.end_glyph_id().to_u32(),
                    clip_box.x_min().to_i16(),
                )
            })
            .collect()
    }

    #[test]
    fn test_subset_clip_list_overlapping_ranges() {
        // overlapping and reversed clips, with boxes at 33, 42, 51 and 60
        let mut data = vec![1, 0, 0, 0, 4];
        data.extend([0, 0, 0xFF, 0xFF, 0, 0, 33]);
        data.extend([0, 1, 0, 2, 0, 0, 42]);
        data.extend([0, 2, 0xFF, 0xFF, 0, 0, 51]);
        data.extend([0, 3, 0, 1, 0, 0, 60]);
        data.extend([1, 0, 1, 0, 1, 0, 1, 0, 1]);
        data.extend([1, 0, 2, 0, 2, 0, 2, 0, 2]);
        data.extend([1, 0, 3, 0, 3, 0, 3, 0, 3]);
        data.extend([1, 0, 4, 0, 4, 0, 4, 0, 4]);

        // each glyph keeps the box that skrifa draws it with, if any
        let clip_list = ClipList::read(FontData::new(&data)).unwrap();
        let expected: Vec<_> = (0..4_u16)
            .filter_map(|gid| {
                let clip = clip_list.clip(GlyphId16::new(gid))?;
                let Ok(ClipBox::Format1(clip_box)) = clip.clip_box(clip_list.offset_data()) else {
                    panic!("expected ClipBoxFormat1");
                };
                Some((gid as u32, clip_box.x_min().to_i16()))
            })
            .collect();
        assert!(!expected.is_empty());
        let subset: Vec<_> = subset_clip_list(&data, 4)
            .into_iter()
            .flat_map(|(first, last, x_min)| (first..=last).map(move |gid| (gid, x_min)))
            .collect();
        assert_eq!(subset, expected);
    }

    #[test]
    fn test_subset_clip_list_many_overlapping_ranges() {
        // Thousands of clips covering every glyph id. Walking each of their ranges in full takes
        // hundreds of millions of steps.
        const NUM_CLIPS: u32 = 2000;
        let mut data = vec![1];
        data.extend(NUM_CLIPS.to_be_bytes());
        let box_offset = 5 + NUM_CLIPS * 7;
        for _ in 0..NUM_CLIPS {
            data.extend([0, 0, 0xFF, 0xFF]);
            data.extend(&box_offset.to_be_bytes()[1..]);
        }
        data.extend([1, 0, 1, 0, 1, 0, 1, 0, 1]);
        assert_eq!(subset_clip_list(&data, 3), [(0, 2, 1)]);
    }

    #[test]
    fn test_subset_colr_retain_all() {
        let ttf: &[u8] = include_bytes!("../test-data/fonts/TwemojiMozilla.subset.ttf");
        let font = FontRef::new(ttf).unwrap();
        let colr = font.colr().unwrap();

        let mut builder = FontBuilder::new();

        let mut plan = Plan::default();

        plan.glyphset_colred
            .insert_range(GlyphId::NOTDEF..=GlyphId::from(6_u32));

        plan.glyph_map.insert(GlyphId::NOTDEF, GlyphId::NOTDEF);
        plan.glyph_map
            .insert(GlyphId::from(1_u32), GlyphId::from(1_u32));
        plan.glyph_map
            .insert(GlyphId::from(2_u32), GlyphId::from(2_u32));
        plan.glyph_map
            .insert(GlyphId::from(3_u32), GlyphId::from(3_u32));
        plan.glyph_map
            .insert(GlyphId::from(4_u32), GlyphId::from(4_u32));
        plan.glyph_map
            .insert(GlyphId::from(5_u32), GlyphId::from(5_u32));
        plan.glyph_map
            .insert(GlyphId::from(6_u32), GlyphId::from(6_u32));

        plan.colr_palettes.insert(2, 0);
        plan.colr_palettes.insert(11, 1);

        let mut s = Serializer::new(1024).unwrap();
        assert_eq!(s.start_serialize(), Ok(()));
        let ret = colr.subset(&plan, &font, &mut s, &mut builder);
        assert!(ret.is_ok());
        assert!(!s.in_error());
        s.end_serialize();

        let subsetted_data = s.copy_bytes();
        let expected_data: [u8; 42] = [
            0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x1e, 0x00, 0x00, 0x00, 0x0e, 0x00, 0x04,
            0x00, 0x04, 0x00, 0x00, 0x00, 0x05, 0x00, 0x01, 0x00, 0x04, 0x00, 0x00, 0x00, 0x06,
            0x00, 0x01, 0x00, 0x02, 0x00, 0x00, 0x00, 0x02, 0x00, 0x03, 0x00, 0x02, 0x00, 0x02,
        ];
        assert_eq!(subsetted_data, expected_data);
    }

    #[test]
    fn test_subset_colr_keep_one_colr_glyph() {
        let ttf: &[u8] = include_bytes!("../test-data/fonts/TwemojiMozilla.subset.ttf");
        let font = FontRef::new(ttf).unwrap();
        let colr = font.colr().unwrap();

        let mut builder = FontBuilder::new();

        let mut plan = Plan::default();

        plan.glyphset_colred.insert(GlyphId::NOTDEF);
        plan.glyphset_colred.insert(GlyphId::from(2_u32));
        plan.glyphset_colred.insert(GlyphId::from(4_u32));
        plan.glyphset_colred.insert(GlyphId::from(5_u32));

        plan.glyph_map.insert(GlyphId::NOTDEF, GlyphId::NOTDEF);
        plan.glyph_map
            .insert(GlyphId::from(2_u32), GlyphId::from(1_u32));
        plan.glyph_map
            .insert(GlyphId::from(4_u32), GlyphId::from(2_u32));
        plan.glyph_map
            .insert(GlyphId::from(5_u32), GlyphId::from(3_u32));

        plan.colr_palettes.insert(2, 0);
        plan.colr_palettes.insert(11, 1);

        let mut s = Serializer::new(1024).unwrap();
        assert_eq!(s.start_serialize(), Ok(()));
        let ret = colr.subset(&plan, &font, &mut s, &mut builder);
        assert!(ret.is_ok());
        assert!(!s.in_error());
        s.end_serialize();

        let subsetted_data = s.copy_bytes();
        let expected_data: [u8; 28] = [
            0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x16, 0x00, 0x00, 0x00, 0x0e, 0x00, 0x02,
            0x00, 0x02, 0x00, 0x00, 0x00, 0x03, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x02,
        ];
        assert_eq!(subsetted_data, expected_data);
    }

    #[test]
    fn test_subset_colr_keep_mixed_glyph() {
        let ttf: &[u8] = include_bytes!("../test-data/fonts/TwemojiMozilla.subset.ttf");
        let font = FontRef::new(ttf).unwrap();
        let colr = font.colr().unwrap();

        let mut builder = FontBuilder::new();

        let mut plan = Plan::default();

        plan.glyphset_colred.insert(GlyphId::NOTDEF);
        plan.glyphset_colred.insert(GlyphId::from(1_u32));
        plan.glyphset_colred.insert(GlyphId::from(3_u32));
        plan.glyphset_colred.insert(GlyphId::from(4_u32));
        plan.glyphset_colred.insert(GlyphId::from(6_u32));

        plan.glyph_map.insert(GlyphId::NOTDEF, GlyphId::NOTDEF);
        plan.glyph_map
            .insert(GlyphId::from(1_u32), GlyphId::from(1_u32));
        plan.glyph_map
            .insert(GlyphId::from(3_u32), GlyphId::from(2_u32));
        plan.glyph_map
            .insert(GlyphId::from(4_u32), GlyphId::from(3_u32));
        plan.glyph_map
            .insert(GlyphId::from(6_u32), GlyphId::from(4_u32));

        plan.colr_palettes.insert(2, 0);
        plan.colr_palettes.insert(11, 1);

        let mut s = Serializer::new(1024).unwrap();
        assert_eq!(s.start_serialize(), Ok(()));
        let ret = colr.subset(&plan, &font, &mut s, &mut builder);
        assert!(ret.is_ok());
        assert!(!s.in_error());
        s.end_serialize();

        let subsetted_data = s.copy_bytes();
        let expected_data: [u8; 28] = [
            0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x16, 0x00, 0x00, 0x00, 0x0e, 0x00, 0x02,
            0x00, 0x03, 0x00, 0x00, 0x00, 0x04, 0x00, 0x01, 0x00, 0x02, 0x00, 0x00, 0x00, 0x02,
        ];
        assert_eq!(subsetted_data, expected_data);
    }

    #[test]
    fn test_subset_colr_keep_no_colr_glyph() {
        let ttf: &[u8] = include_bytes!("../test-data/fonts/TwemojiMozilla.subset.ttf");
        let font = FontRef::new(ttf).unwrap();
        let colr = font.colr().unwrap();

        let mut builder = FontBuilder::new();

        let mut plan = Plan::default();

        plan.glyphset_colred.insert(GlyphId::NOTDEF);
        plan.glyphset_colred.insert(GlyphId::from(1_u32));

        plan.glyph_map.insert(GlyphId::NOTDEF, GlyphId::NOTDEF);
        plan.glyph_map
            .insert(GlyphId::from(1_u32), GlyphId::from(1_u32));

        let mut s = Serializer::new(1024).unwrap();
        assert_eq!(s.start_serialize(), Ok(()));
        let ret = colr.subset(&plan, &font, &mut s, &mut builder);
        assert!(ret.is_err());
        assert!(!s.in_error());
        s.end_serialize();
    }

    #[test]
    fn test_subset_colr_v0_shared_layers_overflow() {
        use read_fonts::{FontData, FontRead};

        // 256 base glyphs (gids 1..=256) all sharing 256 layers (gid 257, palette 0).
        // 255 * 256 = 65280 fits in u16; 256 * 256 = 65536 overflows u16.
        let num_base: u16 = 256;
        let num_layers: u16 = 256;
        let layer_off: u32 = 14 + u32::from(num_base) * 6;
        let mut data = Vec::with_capacity(layer_off as usize + usize::from(num_layers) * 4);
        data.extend_from_slice(&0u16.to_be_bytes());
        data.extend_from_slice(&num_base.to_be_bytes());
        data.extend_from_slice(&14u32.to_be_bytes());
        data.extend_from_slice(&layer_off.to_be_bytes());
        data.extend_from_slice(&num_layers.to_be_bytes());
        for gid in 1..=num_base {
            data.extend_from_slice(&gid.to_be_bytes());
            data.extend_from_slice(&0u16.to_be_bytes());
            data.extend_from_slice(&num_layers.to_be_bytes());
        }
        for _ in 0..num_layers {
            data.extend_from_slice(&257u16.to_be_bytes());
            data.extend_from_slice(&0u16.to_be_bytes());
        }
        let colr = Colr::read(FontData::new(&data)).unwrap();
        let font = FontRef::new(include_bytes!(
            "../test-data/fonts/TwemojiMozilla.subset.ttf"
        ))
        .unwrap();

        let make_plan = |retained_base: u16| {
            let mut plan = Plan::default();
            for gid in 1..=retained_base {
                plan.glyphset_colred.insert(GlyphId::from(gid));
                plan.glyph_map
                    .insert(GlyphId::from(gid), GlyphId::from(gid));
            }
            plan.glyphset_colred.insert(GlyphId::from(257_u32));
            plan.glyph_map
                .insert(GlyphId::from(257_u32), GlyphId::from(257_u32));
            plan.colr_palettes.insert(0, 0);
            plan
        };

        // 255 base glyphs -> 65280 layers: subsets cleanly.
        let plan_ok = make_plan(255);
        let mut builder = FontBuilder::new();
        let mut s = Serializer::new(300_000).unwrap();
        assert_eq!(s.start_serialize(), Ok(()));
        assert!(colr.subset(&plan_ok, &font, &mut s, &mut builder).is_ok());
        assert!(!s.in_error());
        s.end_serialize();
        let out_bytes = s.copy_bytes();
        let out = Colr::read(FontData::new(&out_bytes)).unwrap();
        assert_eq!(out.num_base_glyph_records(), 255);
        assert_eq!(out.num_layer_records(), 255 * 256);

        // 256 base glyphs -> 65536 layers: dropped cleanly as empty (no panic/wrap).
        let plan_overflow = make_plan(256);
        let mut builder = FontBuilder::new();
        let mut s = Serializer::new(300_000).unwrap();
        assert_eq!(s.start_serialize(), Ok(()));
        assert!(colr
            .subset(&plan_overflow, &font, &mut s, &mut builder)
            .is_err());
        assert!(!s.in_error());
        s.end_serialize();
    }

    #[test]
    fn test_subset_colr_v1_closure_ops_exceeded() {
        use crate::{subset_font, SubsetFlags};
        use font_test_data::bebuffer::BeBuffer;
        use read_fonts::types::{Tag, Uint24};

        let num_grads: u32 = 200;
        let num_stops: u16 = 2000;
        let grad_size: u32 = 12;
        let paints_off = 4 + 4 * num_grads;
        let color_line_off = paints_off + num_grads * grad_size;

        let mut colr = BeBuffer::new()
            // header: version 1, no v0 records, BaseGlyphList at 34, LayerList at 50
            .extend([1u16, 0])
            .extend([0u32, 0])
            .push(0u16)
            .extend([34u32, 50, 0, 0, 0])
            // BaseGlyphList: glyph 1 -> PaintColrLayers of all gradients
            .push(1u32)
            .push(1u16)
            .push(10u32)
            .extend([1u8, num_grads as u8])
            .push(0u32)
            // LayerList offsets
            .push(num_grads);
        for i in 0..num_grads {
            colr = colr.push(paints_off + i * grad_size);
        }
        for i in 0..num_grads {
            let rel_off = color_line_off - (paints_off + i * grad_size);
            colr = colr.push(8u8).push(Uint24::new(rel_off)).extend([0i16; 4]);
        }
        colr = colr.push(0u8).push(num_stops);
        for _ in 0..num_stops {
            colr = colr.extend([0u16, 0, 0]);
        }

        let mut builder = FontBuilder::new();
        builder.add_raw(Tag::new(b"maxp"), vec![0, 0, 0x50, 0, 0, 2]);
        builder.add_raw(Colr::TAG, colr.to_vec());
        let bytes = builder.build();
        let font = FontRef::new(&bytes).unwrap();

        let plan = Plan::new(
            &IntSet::from([GlyphId::new(1)]),
            &IntSet::empty(),
            &font,
            SubsetFlags::default(),
            &IntSet::empty(),
            &IntSet::all(),
            &IntSet::all(),
            &IntSet::empty(),
            &IntSet::empty(),
        );
        assert!(plan.layout_ops_exceeded.contains(Colr::TAG));
        assert!(matches!(
            subset_font(&font, &plan),
            Err(SubsetError::SubsetTableError(Colr::TAG))
        ));
    }

    // ref: <https://github.com/harfbuzz/harfbuzz/commit/23293846703e8851855426d07073376da8e1f7d6>
    #[test]
    fn test_subset_colr_sentinel_map_without_variations() {
        use crate::{subset_font, SubsetFlags};
        use font_test_data::bebuffer::BeBuffer;
        use read_fonts::{
            tables::variations::DeltaSetIndex,
            types::{Tag, Uint24},
            TableProvider,
        };

        let build_font = |map_entries: &[u32], include_empty_store: bool| -> Vec<u8> {
            let var_index_map_off = 87_u32;
            let var_index_map_len = 4 + 4 * map_entries.len() as u32;
            let var_store_off = if include_empty_store {
                var_index_map_off + var_index_map_len
            } else {
                0
            };
            let mut colr = BeBuffer::new()
                // COLRv1 header (34 bytes)
                .extend([1_u16, 0])
                .extend([0_u32, 0])
                .push(0_u16)
                .extend([34_u32, 0, 0, var_index_map_off, var_store_off])
                // BaseGlyphList (10 bytes): glyph 1 -> PaintVarRadialGradient at +10
                .push(1_u32)
                .push(1_u16)
                .push(10_u32)
                // PaintVarRadialGradient (format 7, 20 bytes) with varIndexBase = 2
                .push(7_u8)
                .push(Uint24::new(20))
                .extend([0_i16, 0, 10, 100, 0, 20])
                .push(2_u32)
                // VarColorLine (23 bytes): extend=pad, 2 stops with varIndexBase 8 and 10
                .push(0_u8)
                .push(2_u16)
                .extend([0_i16, 0, 0x4000])
                .push(8_u32)
                .extend([0x4000_i16, 1, 0x4000])
                .push(10_u32)
                // DeltaSetIndexMap (format 0, 4-byte 16/16 entries)
                .extend([0_u8, 0x3F])
                .push(map_entries.len() as u16)
                .extend(map_entries.iter().copied());
            if include_empty_store {
                colr = colr.push(1_u16).push(8_u32).push(0_u16).extend([1_u16, 0]);
            }

            let mut builder = FontBuilder::new();
            builder.add_raw(Tag::new(b"maxp"), vec![0, 0, 0x50, 0, 0, 2]);
            builder.add_raw(Colr::TAG, colr.to_vec());
            builder.build()
        };

        let sentinel_entries = [NO_VARIATION_INDEX; 12];
        for include_empty_store in [false, true] {
            let bytes = build_font(&sentinel_entries, include_empty_store);
            let font = FontRef::new(&bytes).unwrap();
            let plan = Plan::new(
                &IntSet::from([GlyphId::new(1)]),
                &IntSet::empty(),
                &font,
                SubsetFlags::default(),
                &IntSet::empty(),
                &IntSet::all(),
                &IntSet::all(),
                &IntSet::empty(),
                &IntSet::empty(),
            );
            let out_bytes = subset_font(&font, &plan).unwrap();
            let out_font = FontRef::new(&out_bytes).unwrap();
            let out_colr = out_font.colr().unwrap();
            assert!(out_colr.item_variation_store().is_none());
            let map = out_colr.var_index_map().unwrap().unwrap();
            let DeltaSetIndexMap::Format0(map_fmt0) = &map else {
                panic!("expected Format0 DeltaSetIndexMap");
            };
            assert_eq!(map_fmt0.map_count(), 1);
            for i in 0..10 {
                assert_eq!(map.get(i).unwrap(), DeltaSetIndex::NO_VARIATION_INDEX);
            }
            let bgl = out_colr.base_glyph_list().unwrap().unwrap();
            assert_eq!(bgl.num_base_glyph_paint_records(), 1);
            let paint = bgl.base_glyph_paint_records()[0]
                .paint(bgl.offset_data())
                .unwrap();
            let Paint::VarRadialGradient(grad) = paint else {
                panic!("expected PaintVarRadialGradient");
            };
            // Indices 2..12 were compacted to 0..10.
            assert_eq!(grad.var_index_base(), 0);
            let line = grad.color_line().unwrap();
            let stops = line.color_stops();
            assert_eq!(stops.len(), 2);
            assert_eq!(stops[0].var_index_base(), 6);
            assert_eq!(stops[1].var_index_base(), 8);
        }

        // Non-sentinel or mixed sentinel/non-sentinel entries with a NULL
        // ItemVariationStore cannot be remapped and still fail COLR subsetting.
        let mut mixed_entries = [NO_VARIATION_INDEX; 12];
        mixed_entries[10] = 0;
        for entries in [[0; 12], mixed_entries] {
            let bad_bytes = build_font(&entries, false);
            let font = FontRef::new(&bad_bytes).unwrap();
            let plan = Plan::new(
                &IntSet::from([GlyphId::new(1)]),
                &IntSet::empty(),
                &font,
                SubsetFlags::default(),
                &IntSet::empty(),
                &IntSet::all(),
                &IntSet::all(),
                &IntSet::empty(),
                &IntSet::empty(),
            );
            assert!(matches!(
                subset_font(&font, &plan),
                Err(SubsetError::SubsetTableError(Colr::TAG))
            ));
        }
    }

    #[test]
    fn test_subset_colr_empty_var_index_map() {
        use crate::{subset_font, SubsetFlags};
        use font_test_data::bebuffer::BeBuffer;
        use read_fonts::{
            types::{Tag, Uint24},
            TableProvider,
        };

        // 1. NULL store + empty DeltaSetIndexMap (map_count == 0) with a
        // PaintVarRadialGradient whose range spans 0xFFFFFFFA..=0xFFFFFFFF:
        // must not synthesize a stray colr_new_deltaset_idx_varidx_map entry
        // and must fail COLR subsetting.
        let colr_null_store = BeBuffer::new()
            .extend([1_u16, 0])
            .extend([0_u32, 0])
            .push(0_u16)
            .extend([34_u32, 0, 0, 77, 0])
            // BaseGlyphList (10 bytes)
            .push(1_u32)
            .push(1_u16)
            .push(10_u32)
            // PaintVarRadialGradient (20 bytes) with varIndexBase = 0xFFFFFFFA (6 vars -> ..=0xFFFFFFFF)
            .push(7_u8)
            .push(Uint24::new(20))
            .extend([0_i16; 6])
            .push(0xFFFF_FFFA_u32)
            // VarColorLine (13 bytes): 1 stop with NO_VARIATION_INDEX
            .push(0_u8)
            .push(1_u16)
            .extend([0_i16, 0, 0x4000])
            .push(NO_VARIATION_INDEX)
            // Empty DeltaSetIndexMap (format 0, map_count = 0) at offset 77
            .extend([0_u8, 0])
            .push(0_u16)
            .to_vec();

        let mut builder = FontBuilder::new();
        builder.add_raw(Tag::new(b"maxp"), vec![0, 0, 0x50, 0, 0, 2]);
        builder.add_raw(Colr::TAG, colr_null_store);
        let bytes = builder.build();
        let font = FontRef::new(&bytes).unwrap();
        let plan = Plan::new(
            &IntSet::from([GlyphId::new(1)]),
            &IntSet::empty(),
            &font,
            SubsetFlags::default(),
            &IntSet::empty(),
            &IntSet::all(),
            &IntSet::all(),
            &IntSet::empty(),
            &IntSet::empty(),
        );
        assert!(plan.colr_new_deltaset_idx_varidx_map.is_empty());
        assert!(plan.colr_varidx_delta_map.is_empty());
        assert!(matches!(
            subset_font(&font, &plan),
            Err(SubsetError::SubsetTableError(Colr::TAG))
        ));

        // 2. Non-empty store + empty DeltaSetIndexMap (map_count == 0) with
        // PaintVarSolid at varIndexBase = 0x0001_0000 (outer 1, inner 0):
        // must drop var_index_map and remap varIndexBase directly to 0.
        let colr_with_store = BeBuffer::new()
            .extend([1_u16, 0])
            .extend([0_u32, 0])
            .push(0_u16)
            .extend([34_u32, 0, 0, 53, 57])
            // BaseGlyphList (10 bytes, 34..44)
            .push(1_u32)
            .push(1_u16)
            .push(10_u32)
            // PaintVarSolid (format 3, 9 bytes, 44..53): palette 0, alpha 1.0, varIndexBase (1, 0)
            .push(3_u8)
            .push(0_u16)
            .push(0x4000_i16)
            .push(0x0001_0000_u32)
            // Empty DeltaSetIndexMap (format 0, map_count = 0, 4 bytes, 53..57)
            .extend([0_u8, 0])
            .push(0_u16)
            // ItemVariationStore at offset 57: 1 region, 2 subtables of 1 row each
            .push(1_u16)
            .push(16_u32)
            .push(2_u16)
            .extend([26_u32, 35])
            // VariationRegionList (10 bytes, store+16)
            .extend([1_u16, 1])
            .extend([0_i16, 0x4000, 0x4000])
            // ItemVariationData[0] (9 bytes, store+26): delta 10
            .extend([1_u16, 0, 1, 0])
            .push(10_u8)
            // ItemVariationData[1] (9 bytes, store+35): delta 20
            .extend([1_u16, 0, 1, 0])
            .push(20_u8)
            .to_vec();

        let mut builder = FontBuilder::new();
        builder.add_raw(Tag::new(b"maxp"), vec![0, 0, 0x50, 0, 0, 2]);
        builder.add_raw(Colr::TAG, colr_with_store);
        let bytes = builder.build();
        let font = FontRef::new(&bytes).unwrap();
        let plan = Plan::new(
            &IntSet::from([GlyphId::new(1)]),
            &IntSet::empty(),
            &font,
            SubsetFlags::default(),
            &IntSet::empty(),
            &IntSet::all(),
            &IntSet::all(),
            &IntSet::empty(),
            &IntSet::empty(),
        );
        assert!(plan.colr_new_deltaset_idx_varidx_map.is_empty());
        let out_bytes = subset_font(&font, &plan).unwrap();
        let out_colr = FontRef::new(&out_bytes).unwrap().colr().unwrap();
        assert!(out_colr.var_index_map().is_none());
        let bgl = out_colr.base_glyph_list().unwrap().unwrap();
        let paint = bgl.base_glyph_paint_records()[0]
            .paint(bgl.offset_data())
            .unwrap();
        let Paint::VarSolid(solid) = paint else {
            panic!("expected PaintVarSolid");
        };
        assert_eq!(solid.var_index_base(), 0);
        let store = out_colr.item_variation_store().unwrap().unwrap();
        assert_eq!(store.item_variation_data_count(), 1);
        let var_data = store.item_variation_data().get(0).unwrap().unwrap();
        assert_eq!(var_data.delta_set(0).collect::<Vec<_>>(), [20]);
    }
}
