//! computing closure for the colr table
use font_types::{FixedSize, GlyphId};

use crate::{
    collections::IntSet,
    limits::{max_ops, MAX_OPS_EXCEEDED},
    tables::variations::NO_VARIATION_INDEX,
    ReadError, ResolveOffset,
};

use super::{
    BaseGlyph, Clip, ClipBox, ClipBoxFormat2, ClipList, ColorLine, ColorStop, Colr, Layer, Paint,
    PaintColrGlyph, PaintColrLayers, PaintComposite, PaintGlyph, PaintGlyph2, PaintLinearGradient,
    PaintRadialGradient, PaintRotate, PaintRotateAroundCenter, PaintScale, PaintScaleAroundCenter,
    PaintScaleUniform, PaintScaleUniformAroundCenter, PaintSkew, PaintSkewAroundCenter, PaintSolid,
    PaintSweepGradient, PaintTransform, PaintTranslate, PaintVarLinearGradient,
    PaintVarRadialGradient, PaintVarRotate, PaintVarRotateAroundCenter, PaintVarScale,
    PaintVarScaleAroundCenter, PaintVarScaleUniform, PaintVarScaleUniformAroundCenter,
    PaintVarSkew, PaintVarSkewAroundCenter, PaintVarSolid, PaintVarSweepGradient,
    PaintVarTransform, PaintVarTranslate, VarAffine2x3, VarColorLine, VarColorStop,
};

impl Colr<'_> {
    //Collect the transitive closure of V0 palette indices needed for all of the input glyphs set
    //It's similar to closure glyphs but in a separate fn, because v1 closure might adds more v0 glyphs, so this fn needs to be called after v1 closure
    pub fn v0_closure_palette_indices(
        &self,
        glyph_set: &IntSet<GlyphId>,
        palette_indices: &mut IntSet<u16>,
    ) {
        self.v0_closure_layers(glyph_set, |layer| {
            palette_indices.insert(layer.palette_index());
        });
    }

    /// Collect the transitive closure of v1 glyphs, layer/palette indices and
    /// variation/delta set indices for COLRv1.
    ///
    /// Returns [`MAX_OPS_EXCEEDED`] if the color stops visited across gradients
    /// exceed the table's [`max_ops`] byte budget, matching HarfBuzz's `COLR`
    /// sanitizer limit.
    pub fn v1_closure(
        &self,
        glyph_set: &mut IntSet<GlyphId>,
        layer_indices: &mut IntSet<u32>,
        palette_indices: &mut IntSet<u16>,
        variation_indices: &mut IntSet<u32>,
    ) -> Result<(), ReadError> {
        if self.version() < 1 {
            return Ok(());
        }

        let mut c =
            Colrv1ClosureContext::new(layer_indices, palette_indices, variation_indices, self);
        if let Some(Ok(base_glyph_list)) = self.base_glyph_list() {
            let base_glyph_records = base_glyph_list.base_glyph_paint_records();
            let offset_data = base_glyph_list.offset_data();
            let num_records = base_glyph_records.len() as u32;
            let bit_storage = u32::BITS - num_records.leading_zeros();
            if glyph_set.is_inverted() || num_records <= glyph_set.len() as u32 * bit_storage {
                for record in base_glyph_records {
                    let gid = record.glyph_id();
                    if !glyph_set.contains(GlyphId::from(gid)) {
                        continue;
                    }
                    if let Ok(paint) = record.paint(offset_data) {
                        c.dispatch(&paint);
                        if c.ops_left == 0 {
                            break;
                        }
                    }
                }
            } else {
                for glyph_id in glyph_set.iter() {
                    let Ok(glyph_id) = glyph_id.try_into() else {
                        continue;
                    };
                    let record = match base_glyph_records
                        .binary_search_by(|rec| rec.glyph_id().cmp(&glyph_id))
                    {
                        Ok(idx) => &base_glyph_records[idx],
                        _ => continue,
                    };
                    if record.paint_offset().is_null() {
                        continue;
                    }
                    if let Ok(paint) = record.paint(offset_data) {
                        c.dispatch(&paint);
                        if c.ops_left == 0 {
                            break;
                        }
                    }
                }
            }
            if c.ops_left == 0 {
                return Err(MAX_OPS_EXCEEDED);
            }
            c.flush_glyphs();
            glyph_set.union(&c.glyph_set);
        }

        if let Some(Ok(clip_list)) = self.clip_list() {
            c.glyph_set.union(glyph_set);
            for clip_record in clip_list.clips() {
                clip_record.v1_closure(&mut c, &clip_list);
            }
        }
        c.flush_variation_indices();
        Ok(())
    }

    /// Collect the transitive closure of V0 glyphs needed for all of the input glyphs set
    pub fn v0_closure_glyphs(
        &self,
        glyph_set: &IntSet<GlyphId>,
        glyphset_colrv0: &mut IntSet<GlyphId>,
    ) {
        glyphset_colrv0.union(glyph_set);
        self.v0_closure_layers(glyph_set, |layer| {
            glyphset_colrv0.insert(GlyphId::from(layer.glyph_id()));
        });
    }

    /// Calls `f` once for each v0 layer used by the base glyphs in the input glyph set.
    ///
    /// Base glyph records can be repeated and can share layers, so the layer ranges are
    /// merged (and clipped to the layer array) before any layer is read. Otherwise the
    /// cost is records * layers, up to 65535 * 65535 for a hostile font.
    /// ref: <https://github.com/harfbuzz/harfbuzz/blob/c5dedbef338fd9300a38603b24a6137c397c70ec/src/OT/Color/COLR/COLR.hh#L2684-L2729>
    fn v0_closure_layers(&self, glyph_set: &IntSet<GlyphId>, mut f: impl FnMut(&Layer)) {
        let Some(Ok(records)) = self.base_glyph_records() else {
            return;
        };
        let Some(Ok(layers)) = self.layer_records() else {
            return;
        };
        let num_layers = layers.len() as u64;
        let Some(last_layer) = (layers.len() as u32).checked_sub(1) else {
            return;
        };
        let mut layer_indices = IntSet::<u32>::empty();
        let mut add_layer_range = |record: &BaseGlyph| -> bool {
            let start = record.first_layer_index() as u32;
            if let Some(end) = compute_inclusive_end(start, record.num_layers() as u32) {
                layer_indices.insert_range(start..=end.min(last_layer));
            }
            layer_indices.len() == num_layers
        };
        let num_records = records.len() as u32;
        let bit_storage = (u32::BITS - num_records.leading_zeros()) as u64;
        if glyph_set.is_inverted()
            || (num_records as u64) <= glyph_set.len().saturating_mul(bit_storage)
        {
            for record in records {
                if !glyph_set.contains(GlyphId::from(record.glyph_id())) {
                    continue;
                }
                if add_layer_range(record) {
                    break;
                }
            }
        } else {
            for glyph_id in glyph_set.iter() {
                let Ok(glyph_id) = glyph_id.try_into() else {
                    continue;
                };
                let record = match records.binary_search_by(|rec| rec.glyph_id().cmp(&glyph_id)) {
                    Ok(idx) => &records[idx],
                    _ => continue,
                };
                if add_layer_range(record) {
                    break;
                }
            }
        }
        for range in layer_indices.iter_ranges() {
            if let Some(slice) = layers.get(*range.start() as usize..=*range.end() as usize) {
                for layer in slice {
                    f(layer);
                }
            }
        }
    }
}

struct Colrv1ClosureContext<'a> {
    glyph_set: IntSet<GlyphId>,
    /// Buffered wide (> 16-bit) glyph IDs from `PaintGlyph2`, merged in sorted
    /// batches to avoid quadratic page-map shifts in [`IntSet`]. Stored as raw
    /// `u32` so sorting reuses `slice::sort_unstable::<u32>`.
    pending_glyphs: Vec<u32>,
    layer_indices: &'a mut IntSet<u32>,
    palette_indices: &'a mut IntSet<u16>,
    variation_indices: &'a mut IntSet<u32>,
    /// Buffered `(start, end)` variation index ranges, merged in sorted
    /// batches to avoid quadratic page-map shifts in [`IntSet`].
    pending_variation_indices: Vec<(u32, u32)>,
    colr: &'a Colr<'a>,
    nesting_level_left: u8,
    ops_left: usize,
    visited_paints: IntSet<u32>,
    colr_head: usize,
}

impl<'a> Colrv1ClosureContext<'a> {
    const MIN_BATCH_LEN: usize = 1 << 16;

    pub fn new(
        layer_indices: &'a mut IntSet<u32>,
        palette_indices: &'a mut IntSet<u16>,
        variation_indices: &'a mut IntSet<u32>,
        colr: &'a Colr,
    ) -> Self {
        let colr_data = colr.offset_data();
        let colr_head = colr_data.as_bytes().as_ptr() as usize;
        Self {
            glyph_set: IntSet::empty(),
            pending_glyphs: Vec::new(),
            layer_indices,
            palette_indices,
            variation_indices,
            pending_variation_indices: Vec::new(),
            colr,
            nesting_level_left: 64,
            ops_left: max_ops(colr_data.len()),
            visited_paints: IntSet::empty(),
            colr_head,
        }
    }

    fn dispatch(&mut self, paint: &Paint) {
        if self.nesting_level_left == 0 || self.ops_left == 0 {
            return;
        }

        if self.paint_visited(paint) {
            return;
        }
        self.nesting_level_left -= 1;
        paint.v1_closure(self);
        self.nesting_level_left += 1;
    }

    /// Charge `bytes` of color stop data against the walk budget, matching
    /// HarfBuzz's `COLR` sanitizer limit (`check_range` on `ColorLine::stops`).
    ///
    /// ref: <https://github.com/harfbuzz/harfbuzz/blob/4c4ae97002cc46fff10ff40d6b7e0d1d967200dd/src/OT/Color/COLR/COLR.hh#L622-L627>
    /// ref: <https://github.com/harfbuzz/harfbuzz/blob/4c4ae97002cc46fff10ff40d6b7e0d1d967200dd/src/hb-sanitize.hh#L272-L278>
    fn charge_ops(&mut self, bytes: usize) -> bool {
        match self.ops_left.checked_sub(bytes) {
            Some(rem) if rem > 0 => {
                self.ops_left = rem;
                true
            }
            _ => {
                self.ops_left = 0;
                false
            }
        }
    }

    fn paint_visited(&mut self, paint: &Paint) -> bool {
        let offset = (paint.offset_data().as_bytes().as_ptr() as usize - self.colr_head) as u32;
        if self.visited_paints.contains(offset) {
            return true;
        }

        self.visited_paints.insert(offset);
        false
    }

    fn add_layer_index(&mut self, layer_index: u32) {
        self.layer_indices.insert(layer_index);
    }

    fn add_palette_index(&mut self, palette_index: u16) {
        self.palette_indices.insert(palette_index);
    }

    fn batch_threshold(num_pages: usize) -> usize {
        Self::MIN_BATCH_LEN
            .max(num_pages.saturating_mul(4))
            .min(1 << 20)
    }

    fn flush_variation_indices(&mut self) {
        if self.pending_variation_indices.is_empty() {
            return;
        }
        self.pending_variation_indices.sort_unstable();
        let mut batch = if self.variation_indices.is_empty() {
            None
        } else {
            Some(IntSet::empty())
        };
        let dest = batch.as_mut().unwrap_or(self.variation_indices);
        let mut iter = self.pending_variation_indices.drain(..);
        if let Some((mut cur_start, mut cur_end)) = iter.next() {
            for (start, end) in iter {
                if start <= cur_end.saturating_add(1) {
                    cur_end = cur_end.max(end);
                } else {
                    dest.insert_range(cur_start..=cur_end);
                    cur_start = start;
                    cur_end = end;
                }
            }
            dest.insert_range(cur_start..=cur_end);
        }
        if let Some(batch) = batch {
            self.variation_indices.union(&batch);
        }
    }

    fn flush_glyphs(&mut self) {
        if self.pending_glyphs.is_empty() {
            return;
        }
        self.pending_glyphs.sort_unstable();
        if self.glyph_set.is_empty() {
            self.glyph_set
                .extend(self.pending_glyphs.drain(..).map(GlyphId::new));
        } else {
            let batch: IntSet<GlyphId> = self.pending_glyphs.drain(..).map(GlyphId::new).collect();
            self.glyph_set.union(&batch);
        }
    }

    fn add_variation_indices(&mut self, var_index_base: u32, num_vars: u8) {
        if num_vars == 0 || var_index_base == NO_VARIATION_INDEX {
            return;
        }
        let Some(last_var_index) = compute_inclusive_end(var_index_base, num_vars as u32) else {
            return;
        };
        self.pending_variation_indices
            .push((var_index_base, last_var_index));
        if self.pending_variation_indices.len()
            >= Self::batch_threshold(self.variation_indices.num_pages())
        {
            self.flush_variation_indices();
        }
    }

    fn add_glyph_id(&mut self, gid: impl Into<GlyphId>) {
        let gid = gid.into();
        let raw = gid.to_u32();
        if raw <= u16::MAX as u32 {
            self.glyph_set.insert(gid);
        } else {
            self.pending_glyphs.push(raw);
            if self.pending_glyphs.len() >= Self::batch_threshold(self.glyph_set.num_pages()) {
                self.flush_glyphs();
            }
        }
    }
}

impl ColorStop {
    fn v1_closure(&self, c: &mut Colrv1ClosureContext) {
        c.add_palette_index(self.palette_index());
    }
}

impl VarColorStop {
    fn v1_closure(&self, c: &mut Colrv1ClosureContext) {
        c.add_palette_index(self.palette_index());
        c.add_variation_indices(self.var_index_base(), 2);
    }
}

impl ColorLine<'_> {
    fn v1_closure(&self, c: &mut Colrv1ClosureContext) {
        let stops = self.color_stops();
        if !c.charge_ops(stops.len().saturating_mul(ColorStop::RAW_BYTE_LEN)) {
            return;
        }
        for colorstop in stops {
            colorstop.v1_closure(c);
        }
    }
}

impl VarColorLine<'_> {
    fn v1_closure(&self, c: &mut Colrv1ClosureContext) {
        let stops = self.color_stops();
        if !c.charge_ops(stops.len().saturating_mul(VarColorStop::RAW_BYTE_LEN)) {
            return;
        }
        for var_colorstop in stops {
            var_colorstop.v1_closure(c);
        }
    }
}

impl Paint<'_> {
    fn v1_closure(&self, c: &mut Colrv1ClosureContext) {
        match self {
            Self::ColrLayers(item) => item.v1_closure(c),
            Self::Solid(item) => item.v1_closure(c),
            Self::VarSolid(item) => item.v1_closure(c),
            Self::LinearGradient(item) => item.v1_closure(c),
            Self::VarLinearGradient(item) => item.v1_closure(c),
            Self::RadialGradient(item) => item.v1_closure(c),
            Self::VarRadialGradient(item) => item.v1_closure(c),
            Self::SweepGradient(item) => item.v1_closure(c),
            Self::VarSweepGradient(item) => item.v1_closure(c),
            Self::Glyph(item) => item.v1_closure(c),
            Self::Glyph2(item) => item.v1_closure(c),
            Self::ColrGlyph(item) => item.v1_closure(c),
            Self::Transform(item) => item.v1_closure(c),
            Self::VarTransform(item) => item.v1_closure(c),
            Self::Translate(item) => item.v1_closure(c),
            Self::VarTranslate(item) => item.v1_closure(c),
            Self::Scale(item) => item.v1_closure(c),
            Self::VarScale(item) => item.v1_closure(c),
            Self::ScaleAroundCenter(item) => item.v1_closure(c),
            Self::VarScaleAroundCenter(item) => item.v1_closure(c),
            Self::ScaleUniform(item) => item.v1_closure(c),
            Self::VarScaleUniform(item) => item.v1_closure(c),
            Self::ScaleUniformAroundCenter(item) => item.v1_closure(c),
            Self::VarScaleUniformAroundCenter(item) => item.v1_closure(c),
            Self::Rotate(item) => item.v1_closure(c),
            Self::VarRotate(item) => item.v1_closure(c),
            Self::RotateAroundCenter(item) => item.v1_closure(c),
            Self::VarRotateAroundCenter(item) => item.v1_closure(c),
            Self::Skew(item) => item.v1_closure(c),
            Self::VarSkew(item) => item.v1_closure(c),
            Self::SkewAroundCenter(item) => item.v1_closure(c),
            Self::VarSkewAroundCenter(item) => item.v1_closure(c),
            Self::Composite(item) => item.v1_closure(c),
        }
    }
}

impl PaintColrLayers<'_> {
    fn v1_closure(&self, c: &mut Colrv1ClosureContext) {
        let num_layers = self.num_layers();
        if num_layers == 0 {
            return;
        }

        let Some(Ok(layer_list)) = c.colr.layer_list() else {
            return;
        };

        let first_layer_index = self.first_layer_index();
        let Some(last_layer_index) = compute_inclusive_end(first_layer_index, num_layers as u32)
        else {
            return;
        };

        let offset_data = layer_list.offset_data();
        let paint_offsets = layer_list.paint_offsets();
        for layer_index in first_layer_index..=last_layer_index {
            if c.ops_left == 0 {
                break;
            }
            let Some(paint_offset) = paint_offsets.get(layer_index as usize) else {
                break;
            };
            if let Ok(paint) = paint_offset.get().resolve::<Paint>(offset_data) {
                c.add_layer_index(layer_index);
                c.dispatch(&paint);
            }
        }
    }
}

impl PaintSolid<'_> {
    fn v1_closure(&self, c: &mut Colrv1ClosureContext) {
        c.add_palette_index(self.palette_index());
    }
}

impl PaintVarSolid<'_> {
    fn v1_closure(&self, c: &mut Colrv1ClosureContext) {
        c.add_palette_index(self.palette_index());
        c.add_variation_indices(self.var_index_base(), 1);
    }
}

impl PaintLinearGradient<'_> {
    fn v1_closure(&self, c: &mut Colrv1ClosureContext) {
        if let Ok(colorline) = self.color_line() {
            colorline.v1_closure(c);
        }
    }
}

impl PaintVarLinearGradient<'_> {
    fn v1_closure(&self, c: &mut Colrv1ClosureContext) {
        if let Ok(var_colorline) = self.color_line() {
            var_colorline.v1_closure(c);
            c.add_variation_indices(self.var_index_base(), 6);
        }
    }
}

impl PaintRadialGradient<'_> {
    fn v1_closure(&self, c: &mut Colrv1ClosureContext) {
        if let Ok(colorline) = self.color_line() {
            colorline.v1_closure(c);
        }
    }
}

impl PaintVarRadialGradient<'_> {
    fn v1_closure(&self, c: &mut Colrv1ClosureContext) {
        if let Ok(var_colorline) = self.color_line() {
            var_colorline.v1_closure(c);
            c.add_variation_indices(self.var_index_base(), 6);
        }
    }
}

impl PaintSweepGradient<'_> {
    fn v1_closure(&self, c: &mut Colrv1ClosureContext) {
        if let Ok(colorline) = self.color_line() {
            colorline.v1_closure(c);
        }
    }
}

impl PaintVarSweepGradient<'_> {
    fn v1_closure(&self, c: &mut Colrv1ClosureContext) {
        if let Ok(var_colorline) = self.color_line() {
            var_colorline.v1_closure(c);
            c.add_variation_indices(self.var_index_base(), 4);
        }
    }
}

impl PaintGlyph<'_> {
    fn v1_closure(&self, c: &mut Colrv1ClosureContext) {
        if let Ok(paint) = self.paint() {
            c.add_glyph_id(self.glyph_id());
            c.dispatch(&paint);
        }
    }
}

impl PaintGlyph2<'_> {
    fn v1_closure(&self, c: &mut Colrv1ClosureContext) {
        if let Ok(paint) = self.paint() {
            c.add_glyph_id(self.glyph_id());
            c.dispatch(&paint);
        }
    }
}

impl PaintColrGlyph<'_> {
    fn v1_closure(&self, c: &mut Colrv1ClosureContext) {
        let glyph_id = self.glyph_id();
        let Some(Ok(list)) = c.colr.base_glyph_list() else {
            return;
        };
        let records = list.base_glyph_paint_records();
        let record = match records.binary_search_by(|rec| rec.glyph_id().cmp(&glyph_id)) {
            Ok(ix) => &records[ix],
            _ => return,
        };
        if let Ok(paint) = record.paint(list.offset_data()) {
            c.add_glyph_id(glyph_id);
            c.dispatch(&paint);
        }
    }
}

impl PaintTransform<'_> {
    fn v1_closure(&self, c: &mut Colrv1ClosureContext) {
        if let Ok(paint) = self.paint() {
            c.dispatch(&paint);
        }
    }
}

impl VarAffine2x3<'_> {
    fn v1_closure(&self, c: &mut Colrv1ClosureContext) {
        c.add_variation_indices(self.var_index_base(), 6);
    }
}

impl PaintVarTransform<'_> {
    fn v1_closure(&self, c: &mut Colrv1ClosureContext) {
        if let Ok(paint) = self.paint() {
            if let Ok(affine2x3) = self.transform() {
                c.dispatch(&paint);
                affine2x3.v1_closure(c);
            }
        }
    }
}

impl PaintTranslate<'_> {
    fn v1_closure(&self, c: &mut Colrv1ClosureContext) {
        if let Ok(paint) = self.paint() {
            c.dispatch(&paint);
        }
    }
}

impl PaintVarTranslate<'_> {
    fn v1_closure(&self, c: &mut Colrv1ClosureContext) {
        if let Ok(paint) = self.paint() {
            c.dispatch(&paint);
            c.add_variation_indices(self.var_index_base(), 2);
        }
    }
}

impl PaintScale<'_> {
    fn v1_closure(&self, c: &mut Colrv1ClosureContext) {
        if let Ok(paint) = self.paint() {
            c.dispatch(&paint);
        }
    }
}

impl PaintVarScale<'_> {
    fn v1_closure(&self, c: &mut Colrv1ClosureContext) {
        if let Ok(paint) = self.paint() {
            c.dispatch(&paint);
            c.add_variation_indices(self.var_index_base(), 2);
        }
    }
}

impl PaintScaleAroundCenter<'_> {
    fn v1_closure(&self, c: &mut Colrv1ClosureContext) {
        if let Ok(paint) = self.paint() {
            c.dispatch(&paint);
        }
    }
}

impl PaintVarScaleAroundCenter<'_> {
    fn v1_closure(&self, c: &mut Colrv1ClosureContext) {
        if let Ok(paint) = self.paint() {
            c.dispatch(&paint);
            c.add_variation_indices(self.var_index_base(), 4);
        }
    }
}

impl PaintScaleUniform<'_> {
    fn v1_closure(&self, c: &mut Colrv1ClosureContext) {
        if let Ok(paint) = self.paint() {
            c.dispatch(&paint);
        }
    }
}

impl PaintVarScaleUniform<'_> {
    fn v1_closure(&self, c: &mut Colrv1ClosureContext) {
        if let Ok(paint) = self.paint() {
            c.dispatch(&paint);
            c.add_variation_indices(self.var_index_base(), 1);
        }
    }
}

impl PaintScaleUniformAroundCenter<'_> {
    fn v1_closure(&self, c: &mut Colrv1ClosureContext) {
        if let Ok(paint) = self.paint() {
            c.dispatch(&paint);
        }
    }
}

impl PaintVarScaleUniformAroundCenter<'_> {
    fn v1_closure(&self, c: &mut Colrv1ClosureContext) {
        if let Ok(paint) = self.paint() {
            c.dispatch(&paint);
            c.add_variation_indices(self.var_index_base(), 3);
        }
    }
}

impl PaintRotate<'_> {
    fn v1_closure(&self, c: &mut Colrv1ClosureContext) {
        if let Ok(paint) = self.paint() {
            c.dispatch(&paint);
        }
    }
}

impl PaintVarRotate<'_> {
    fn v1_closure(&self, c: &mut Colrv1ClosureContext) {
        if let Ok(paint) = self.paint() {
            c.dispatch(&paint);
            c.add_variation_indices(self.var_index_base(), 1);
        }
    }
}

impl PaintRotateAroundCenter<'_> {
    fn v1_closure(&self, c: &mut Colrv1ClosureContext) {
        if let Ok(paint) = self.paint() {
            c.dispatch(&paint);
        }
    }
}

impl PaintVarRotateAroundCenter<'_> {
    fn v1_closure(&self, c: &mut Colrv1ClosureContext) {
        if let Ok(paint) = self.paint() {
            c.dispatch(&paint);
            c.add_variation_indices(self.var_index_base(), 3);
        }
    }
}

impl PaintSkew<'_> {
    fn v1_closure(&self, c: &mut Colrv1ClosureContext) {
        if let Ok(paint) = self.paint() {
            c.dispatch(&paint);
        }
    }
}

impl PaintVarSkew<'_> {
    fn v1_closure(&self, c: &mut Colrv1ClosureContext) {
        if let Ok(paint) = self.paint() {
            c.dispatch(&paint);
            c.add_variation_indices(self.var_index_base(), 2);
        }
    }
}

impl PaintSkewAroundCenter<'_> {
    fn v1_closure(&self, c: &mut Colrv1ClosureContext) {
        if let Ok(paint) = self.paint() {
            c.dispatch(&paint);
        }
    }
}

impl PaintVarSkewAroundCenter<'_> {
    fn v1_closure(&self, c: &mut Colrv1ClosureContext) {
        if let Ok(paint) = self.paint() {
            c.dispatch(&paint);
            c.add_variation_indices(self.var_index_base(), 4);
        }
    }
}

impl PaintComposite<'_> {
    fn v1_closure(&self, c: &mut Colrv1ClosureContext) {
        if let Ok(source_paint) = self.source_paint() {
            c.dispatch(&source_paint);
        }

        if let Ok(backdrop_paint) = self.backdrop_paint() {
            c.dispatch(&backdrop_paint);
        }
    }
}

impl Clip {
    fn v1_closure(&self, c: &mut Colrv1ClosureContext, clip_list: &ClipList) {
        let Ok(clip_box) = self.clip_box(clip_list.offset_data()) else {
            return;
        };
        let start_id = GlyphId::from(self.start_glyph_id());
        let end_id = GlyphId::from(self.end_glyph_id());
        if c.glyph_set.intersects_range(start_id..=end_id) {
            clip_box.v1_closure(c);
        }
    }
}

impl ClipBox<'_> {
    fn v1_closure(&self, c: &mut Colrv1ClosureContext) {
        if let Self::Format2(item) = self {
            item.v1_closure(c)
        }
    }
}

impl ClipBoxFormat2<'_> {
    fn v1_closure(&self, c: &mut Colrv1ClosureContext) {
        c.add_variation_indices(self.var_index_base(), 4);
    }
}

/// Helper to compute the inclusive end of a range given a start and length,
/// returning None if len == 0 or the computation would overflow.
fn compute_inclusive_end(start: u32, len: u32) -> Option<u32> {
    if len == 0 {
        return None;
    }
    start.checked_add(len).and_then(|v| v.checked_sub(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FontData, FontRead, FontRef, GlyphId, TableProvider};

    #[test]
    fn paint_glyph2_closure_keeps_wide_outline_and_child_palette() {
        let data = font_test_data::colr::paint_glyph2_colr();
        let colr = Colr::read(FontData::new(&data)).unwrap();
        let mut glyphs = IntSet::empty();
        glyphs.insert(GlyphId::new(42));
        let mut layers = IntSet::empty();
        let mut palettes = IntSet::empty();
        let mut variations = IntSet::empty();
        colr.v1_closure(&mut glyphs, &mut layers, &mut palettes, &mut variations)
            .unwrap();
        assert_eq!(
            glyphs.iter().collect::<Vec<_>>(),
            [GlyphId::new(42), GlyphId::new(0x123456)]
        );
        assert_eq!(palettes.iter().collect::<Vec<_>>(), [7]);
        assert!(layers.is_empty());
        assert!(variations.is_empty());
    }

    #[test]
    fn test_colr_v0_closure() {
        let font = FontRef::new(font_test_data::COLRV0V1_VARIABLE).unwrap();
        let colr = font.colr().unwrap();

        let mut input_glyph_set = IntSet::empty();
        input_glyph_set.insert(GlyphId::new(168));

        let mut glyph_set_colred = IntSet::empty();

        colr.v0_closure_glyphs(&input_glyph_set, &mut glyph_set_colred);
        assert_eq!(glyph_set_colred.len(), 9);
        assert!(glyph_set_colred.contains(GlyphId::new(5)));
        assert!(glyph_set_colred.contains(GlyphId::new(168)));
        assert!(glyph_set_colred.contains(GlyphId::new(170)));
        assert!(glyph_set_colred.contains(GlyphId::new(171)));
        assert!(glyph_set_colred.contains(GlyphId::new(172)));
        assert!(glyph_set_colred.contains(GlyphId::new(173)));
        assert!(glyph_set_colred.contains(GlyphId::new(174)));
        assert!(glyph_set_colred.contains(GlyphId::new(175)));
        assert!(glyph_set_colred.contains(GlyphId::new(176)));

        let mut palette_indices = IntSet::empty();
        colr.v0_closure_palette_indices(&glyph_set_colred, &mut palette_indices);
        assert_eq!(palette_indices.len(), 8);
        assert!(palette_indices.contains(0));
        assert!(palette_indices.contains(1));
        assert!(palette_indices.contains(2));
        assert!(palette_indices.contains(3));
        assert!(palette_indices.contains(4));
        assert!(palette_indices.contains(5));
        assert!(palette_indices.contains(6));
        assert!(palette_indices.contains(10));
    }

    #[test]
    fn test_colr_v0_closure_shared_layers() {
        // 100 records for glyph 1 that each claim 0xFFFF layers from index 0, 1 record
        // for glyph 9 that only has out of bounds layers, and 3 layers.
        let mut data = vec![0, 0, 0, 101, 0, 0, 0, 14, 0, 0, 2, 108, 0, 3];
        data.extend([0, 1, 0, 0, 0xFF, 0xFF].repeat(100));
        data.extend([0, 9, 0xFF, 0xFF, 0xFF, 0xFF]);
        data.extend([0, 2, 0, 5, 0, 3, 0, 6, 0, 4, 0, 7]);
        let colr = Colr::read(FontData::new(&data)).unwrap();
        let input_glyph_set = IntSet::from([GlyphId::new(1), GlyphId::new(9)]);

        // 101 records > 2 glyphs * 7 bits does the binary search, the inverted set the scan.
        for glyph_set in [input_glyph_set.clone(), IntSet::all()] {
            let mut num_layers_read = 0;
            colr.v0_closure_layers(&glyph_set, |_| num_layers_read += 1);
            assert_eq!(num_layers_read, 3);

            let mut palette_indices = IntSet::empty();
            colr.v0_closure_palette_indices(&glyph_set, &mut palette_indices);
            assert_eq!(palette_indices.iter().collect::<Vec<_>>(), [5, 6, 7]);
        }

        let mut glyph_set_colred = IntSet::empty();
        colr.v0_closure_glyphs(&input_glyph_set, &mut glyph_set_colred);
        assert_eq!(
            glyph_set_colred.iter().collect::<Vec<_>>(),
            [1, 2, 3, 4, 9].map(GlyphId::new)
        );
    }

    #[test]
    fn test_colr_v0_closure_not_found() {
        let font = FontRef::new(font_test_data::COLRV0V1_VARIABLE).unwrap();
        let colr = font.colr().unwrap();

        let mut input_glyph_set = IntSet::empty();
        input_glyph_set.insert(GlyphId::new(8));

        let mut glyph_set_colred = IntSet::empty();

        colr.v0_closure_glyphs(&input_glyph_set, &mut glyph_set_colred);
        assert_eq!(glyph_set_colred.len(), 1);
        assert!(glyph_set_colred.contains(GlyphId::new(8)));
    }

    #[test]
    fn test_colr_v1_closure_no_var() {
        let font = FontRef::new(font_test_data::COLRV0V1_VARIABLE).unwrap();
        let colr = font.colr().unwrap();

        let mut glyph_set = IntSet::empty();
        glyph_set.insert(GlyphId::new(220));
        glyph_set.insert(GlyphId::new(120));

        let mut layer_indices = IntSet::empty();
        let mut palette_indices = IntSet::empty();
        let mut variation_indices = IntSet::empty();

        colr.v1_closure(
            &mut glyph_set,
            &mut layer_indices,
            &mut palette_indices,
            &mut variation_indices,
        )
        .unwrap();

        assert_eq!(glyph_set.len(), 6);
        assert!(glyph_set.contains(GlyphId::new(6)));
        assert!(glyph_set.contains(GlyphId::new(7)));
        assert!(glyph_set.contains(GlyphId::new(220)));
        assert!(glyph_set.contains(GlyphId::new(3)));
        assert!(glyph_set.contains(GlyphId::new(2)));
        assert!(glyph_set.contains(GlyphId::new(120)));

        assert_eq!(palette_indices.len(), 5);
        assert!(palette_indices.contains(0));
        assert!(palette_indices.contains(4));
        assert!(palette_indices.contains(10));
        assert!(palette_indices.contains(11));
        assert!(palette_indices.contains(12));

        assert_eq!(layer_indices.len(), 2);
        assert!(layer_indices.contains(0));
        assert!(layer_indices.contains(1));

        assert!(variation_indices.is_empty());
    }

    #[test]
    fn test_colr_v1_closure_w_var() {
        let font = FontRef::new(font_test_data::COLRV0V1_VARIABLE).unwrap();
        let colr = font.colr().unwrap();

        let mut glyph_set = IntSet::empty();
        glyph_set.insert(GlyphId::new(109));

        let mut layer_indices = IntSet::empty();
        let mut palette_indices = IntSet::empty();
        let mut variation_indices = IntSet::empty();

        colr.v1_closure(
            &mut glyph_set,
            &mut layer_indices,
            &mut palette_indices,
            &mut variation_indices,
        )
        .unwrap();

        assert_eq!(glyph_set.len(), 2);
        assert!(glyph_set.contains(GlyphId::new(3)));
        assert!(glyph_set.contains(GlyphId::new(109)));

        assert_eq!(palette_indices.len(), 2);
        assert!(palette_indices.contains(1));
        assert!(palette_indices.contains(4));

        assert!(layer_indices.is_empty());

        assert_eq!(variation_indices.len(), 6);
        assert!(variation_indices.contains(51));
        assert!(variation_indices.contains(52));
        assert!(variation_indices.contains(53));
        assert!(variation_indices.contains(54));
        assert!(variation_indices.contains(55));
        assert!(variation_indices.contains(56));
    }

    #[test]
    fn test_colr_v1_closure_color_stops_budget() {
        use font_test_data::bebuffer::BeBuffer;
        use font_types::Uint24;

        fn build_shared_gradient_colr(num_grads: u8, num_stops: u16, var: bool) -> Vec<u8> {
            let num_layers = num_grads as u32 + 1;
            let grad_size: u32 = if var { 16 } else { 12 };
            let paints_off = 4 + 4 * num_layers;
            let sentinel_off = paints_off + num_grads as u32 * grad_size;
            let color_line_off = sentinel_off + 5;

            let mut buf = BeBuffer::new()
                // header: version 1, no v0 records, BaseGlyphList at 34, LayerList at 50
                .extend([1u16, 0])
                .extend([0u32, 0])
                .push(0u16)
                .extend([34u32, 50, 0, 0, 0])
                // BaseGlyphList: glyph 1 -> PaintColrLayers of all layers
                .push(1u32)
                .push(1u16)
                .push(10u32)
                .extend([1u8, num_layers as u8])
                .push(0u32)
                // LayerList offsets
                .push(num_layers);
            for i in 0..num_grads as u32 {
                buf = buf.push(paints_off + i * grad_size);
            }
            buf = buf.push(sentinel_off);
            for i in 0..num_grads as u32 {
                let rel_off = color_line_off - (paints_off + i * grad_size);
                buf = buf
                    .push(if var { 9u8 } else { 8u8 })
                    .push(Uint24::new(rel_off))
                    .extend([0i16; 4]);
                if var {
                    buf = buf.push(NO_VARIATION_INDEX);
                }
            }
            // Sentinel PaintSolid (palette 99) after all gradients
            buf = buf.push(2u8).push(99u16).push(0i16);
            // Shared ColorLine / VarColorLine
            buf = buf.push(0u8).push(num_stops);
            for _ in 0..num_stops {
                buf = buf.extend([0u16, 5, 0]);
                if var {
                    buf = buf.push(100u32);
                }
            }
            buf.to_vec()
        }

        for var in [false, true] {
            // Within budget: all gradients and the trailing sentinel PaintSolid are visited.
            let within = build_shared_gradient_colr(10, 100, var);
            let colr = Colr::read(FontData::new(&within)).unwrap();
            let mut glyphs = IntSet::from([GlyphId::new(1)]);
            let mut layers = IntSet::empty();
            let mut palettes = IntSet::empty();
            let mut variations = IntSet::empty();
            assert_eq!(
                colr.v1_closure(&mut glyphs, &mut layers, &mut palettes, &mut variations),
                Ok(())
            );
            assert_eq!(layers.len(), 11);
            assert!(palettes.contains(5));
            assert!(palettes.contains(99));
            if var {
                assert!(variations.contains(100));
                assert!(variations.contains(101));
            }

            // Over budget: stops early and returns MAX_OPS_EXCEEDED.
            let over = build_shared_gradient_colr(200, 2000, var);
            let stop_bytes = if var {
                VarColorStop::RAW_BYTE_LEN
            } else {
                ColorStop::RAW_BYTE_LEN
            };
            assert!(200 * 2000 * stop_bytes > max_ops(over.len()));
            let colr = Colr::read(FontData::new(&over)).unwrap();
            let mut glyphs = IntSet::from([GlyphId::new(1)]);
            let mut layers = IntSet::empty();
            let mut palettes = IntSet::empty();
            let mut variations = IntSet::empty();
            assert_eq!(
                colr.v1_closure(&mut glyphs, &mut layers, &mut palettes, &mut variations),
                Err(MAX_OPS_EXCEEDED)
            );
            assert!(palettes.contains(5));
            assert!(!palettes.contains(99));
            assert!(layers.len() < 201);
        }
    }

    #[test]
    fn test_compute_inclusive_end() {
        assert_eq!(compute_inclusive_end(0, 0), None);
        assert_eq!(compute_inclusive_end(0, 1), Some(0));
        assert_eq!(compute_inclusive_end(0, 2), Some(1));
        assert_eq!(compute_inclusive_end(1, 1), Some(1));
        assert_eq!(compute_inclusive_end(1, 2), Some(2));
        assert_eq!(compute_inclusive_end(u32::MAX, 0), None);
        assert_eq!(compute_inclusive_end(u32::MAX, 1), None);
        assert_eq!(compute_inclusive_end(u32::MAX - 1, 1), Some(u32::MAX - 1));
        assert_eq!(compute_inclusive_end(u32::MAX - 1, 3), None);
    }

    #[test]
    fn v1_closure_merges_unsorted_variation_indices_and_wide_glyphs() {
        let data = font_test_data::colr::paint_glyph2_colr();
        let colr = Colr::read(FontData::new(&data)).unwrap();
        let mut layers = IntSet::empty();
        let mut palettes = IntSet::empty();
        let mut variations = IntSet::from([500u32]);
        let mut ctx = Colrv1ClosureContext::new(&mut layers, &mut palettes, &mut variations, &colr);

        // Descending, adjacent, and overlapping ranges across distant pages.
        ctx.add_variation_indices(0x0020_0000, 4);
        ctx.add_variation_indices(0x0010_0002, 4);
        ctx.add_variation_indices(0x0010_0000, 3);
        ctx.add_variation_indices(10, 2);
        ctx.add_variation_indices(12, 2);
        ctx.add_variation_indices(NO_VARIATION_INDEX, 2);
        ctx.flush_variation_indices();

        // Mix of 16-bit and descending 24-bit PaintGlyph2 glyph IDs.
        ctx.add_glyph_id(GlyphId::new(5));
        ctx.add_glyph_id(GlyphId::new(0x0020_0000));
        ctx.add_glyph_id(GlyphId::new(0x0010_0000));
        ctx.flush_glyphs();

        assert_eq!(
            ctx.glyph_set
                .iter()
                .map(GlyphId::to_u32)
                .collect::<Vec<_>>(),
            [5, 0x0010_0000, 0x0020_0000]
        );
        let expected: Vec<u32> = [10, 11, 12, 13, 500]
            .into_iter()
            .chain(0x0010_0000..=0x0010_0005)
            .chain(0x0020_0000..=0x0020_0003)
            .collect();
        assert_eq!(variations.iter().collect::<Vec<_>>(), expected);
    }
}
