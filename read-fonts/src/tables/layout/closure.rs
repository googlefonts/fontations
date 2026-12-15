//! Support Layout Closure

use types::{BigEndian, Compatible, GlyphId16, GlyphId24, Offset16, Uint24};

use super::{
    ArrayOfOffsets, ChainedClassSequenceRule, ChainedClassSequenceRuleSet,
    ChainedClassSequenceRuleSet2, ChainedSequenceContext, ChainedSequenceContextFormat1,
    ChainedSequenceContextFormat2, ChainedSequenceContextFormat3, ChainedSequenceContextFormat4,
    ChainedSequenceContextFormat5, ChainedSequenceRule, ChainedSequenceRule2,
    ChainedSequenceRuleSet, ChainedSequenceRuleSet2, ClassDef, ClassDefFormat1, ClassDefFormat2,
    ClassDefFormat3, ClassDefFormat4, ClassSequenceRule, ClassSequenceRuleSet,
    ClassSequenceRuleSet2, CoverageTable, ExtensionLookup, Feature, FeatureList, FeatureVariations,
    GlyphId, LangSys, ReadError, Script, ScriptList, SequenceContext, SequenceContextFormat1,
    SequenceContextFormat2, SequenceContextFormat3, SequenceContextFormat4, SequenceContextFormat5,
    SequenceContextFormat6, SequenceLookupRecord, SequenceRule, SequenceRule2, SequenceRuleSet,
    SequenceRuleSet2, Subtables, Tag,
};
use crate::{
    collections::IntSet,
    tables::{gpos::PositionLookupList, gsub::SubstitutionLookupList},
    FontRead, MinByteRange,
};

use crate::limits::{
    MAX_FEATURE_INDICES, MAX_LANGSYS, MAX_LOOKUP_SUBTABLES, MAX_LOOKUP_VISIT_COUNT,
    MAX_OPS_EXCEEDED, MAX_RECURSION_DEPTH, MAX_SCRIPTS,
};

/// Charges `table_bytes` against the bytes a walk of a table's offset graph
/// may still read.
///
/// Offsets may share or overlap their targets, so what a table reaches is not
/// bounded by its size. A target counts once for every offset that leads to
/// it, as it does when HarfBuzz sanitizes a layout table.
fn charge_ops(ops_left: &mut usize, table_bytes: &[u8]) -> Result<(), ReadError> {
    *ops_left = ops_left
        .checked_sub(table_bytes.len())
        .ok_or(MAX_OPS_EXCEEDED)?;
    Ok(())
}

/// Charges `count` records against what a walk of a table's offset graph may
/// still read, like [`charge_ops`].
pub(crate) fn charge_records(ops_left: &mut usize, count: usize) -> Result<(), ReadError> {
    *ops_left = ops_left.checked_sub(count).ok_or(MAX_OPS_EXCEEDED)?;
    Ok(())
}

/// Returns whether `coverage` intersects `glyphs`, charging the table and the
/// records or binary-search steps walked to `ops_left`.
///
/// A coverage table that doesn't intersect the glyphs is walked to its end,
/// and any number of subtables, or of offsets to one subtable, can lead to it.
#[inline(always)]
pub(crate) fn coverage_intersects(
    coverage: &CoverageTable,
    glyphs: &IntSet<GlyphId>,
    ops_left: &mut usize,
) -> Result<bool, ReadError> {
    charge_records(ops_left, 1 + coverage.intersects_cost(glyphs))?;
    Ok(coverage.intersects(glyphs))
}

struct CollectFeaturesContext<'a> {
    script_count: u16,
    langsys_count: u16,
    feature_index_count: u16,
    visited_script: IntSet<u32>,
    visited_langsys: IntSet<u32>,
    feature_indices: &'a mut IntSet<u16>,
    feature_indices_filter: IntSet<u16>,
    table_head: usize,
}

impl<'a> CollectFeaturesContext<'a> {
    pub(crate) fn new(
        features: &IntSet<Tag>,
        table_head: usize,
        feature_list: &'a FeatureList<'a>,
        feature_indices: &'a mut IntSet<u16>,
    ) -> Self {
        Self {
            script_count: 0,
            langsys_count: 0,
            feature_index_count: 0,
            visited_script: IntSet::empty(),
            visited_langsys: IntSet::empty(),
            feature_indices,
            feature_indices_filter: feature_list
                .feature_records()
                .iter()
                .enumerate()
                .filter(|(_i, record)| features.contains(record.feature_tag()))
                .map(|(idx, _)| idx as u16)
                .collect(),
            table_head,
        }
    }

    /// Return true if the script limit has been exceeded or the script is visited before
    pub(crate) fn script_visited(&mut self, s: &Script) -> bool {
        if self.script_count > MAX_SCRIPTS {
            return true;
        }

        self.script_count += 1;

        let delta = (s.offset_data().as_bytes().as_ptr() as usize - self.table_head) as u32;
        !self.visited_script.insert(delta)
    }

    /// Return true if the Langsys limit has been exceeded or the Langsys is visited before
    pub(crate) fn langsys_visited(&mut self, langsys: &LangSys) -> bool {
        if self.langsys_count > MAX_LANGSYS {
            return true;
        }

        self.langsys_count += 1;

        let delta = (langsys.offset_data().as_bytes().as_ptr() as usize - self.table_head) as u32;
        !self.visited_langsys.insert(delta)
    }

    /// Returns true if the feature limit has been exceeded
    pub(crate) fn feature_indices_limit_exceeded(&mut self, count: u16) -> bool {
        let (new_count, overflow) = self.feature_index_count.overflowing_add(count);
        if overflow {
            self.feature_index_count = MAX_FEATURE_INDICES;
            return true;
        }
        self.feature_index_count = new_count;
        new_count > MAX_FEATURE_INDICES
    }
}

impl ScriptList<'_> {
    /// Return a set of all feature indices underneath the specified scripts, languages and features
    pub(crate) fn collect_features(
        &self,
        layout_table_head: usize,
        feature_list: &FeatureList,
        scripts: &IntSet<Tag>,
        languages: &IntSet<Tag>,
        features: &IntSet<Tag>,
    ) -> Result<IntSet<u16>, ReadError> {
        let mut out = IntSet::empty();
        let mut c =
            CollectFeaturesContext::new(features, layout_table_head, feature_list, &mut out);
        let script_records = self.script_records();
        let font_data = self.offset_data();
        if scripts.is_inverted() {
            for record in script_records {
                let tag = record.script_tag();
                if !scripts.contains(tag) || record.script_offset().is_null() {
                    continue;
                }
                let script = record.script(font_data)?;
                script.collect_features(&mut c, languages)?;
            }
        } else {
            for idx in scripts.iter().filter_map(|tag| self.index_for_tag(tag)) {
                let record = script_records[idx as usize];
                if record.script_offset().is_null() {
                    continue;
                }
                let script = record.script(font_data)?;
                script.collect_features(&mut c, languages)?;
            }
        }
        Ok(out)
    }
}

impl Script<'_> {
    fn collect_features(
        &self,
        c: &mut CollectFeaturesContext,
        languages: &IntSet<Tag>,
    ) -> Result<(), ReadError> {
        if c.script_visited(self) {
            return Ok(());
        }

        let lang_sys_records = self.lang_sys_records();
        let font_data = self.offset_data();

        if let Some(default_lang_sys) = self.default_lang_sys().transpose()? {
            default_lang_sys.collect_features(c);
        }

        if languages.is_inverted() {
            for record in lang_sys_records {
                let tag = record.lang_sys_tag();
                if !languages.contains(tag) || record.lang_sys_offset().is_null() {
                    continue;
                }
                let lang_sys = record.lang_sys(font_data)?;
                lang_sys.collect_features(c);
            }
        } else {
            for idx in languages
                .iter()
                .filter_map(|tag| self.lang_sys_index_for_tag(tag))
            {
                let record = lang_sys_records[idx as usize];
                if record.lang_sys_offset().is_null() {
                    continue;
                }
                let lang_sys = record.lang_sys(font_data)?;
                lang_sys.collect_features(c);
            }
        }
        Ok(())
    }
}

impl LangSys<'_> {
    fn collect_features(&self, c: &mut CollectFeaturesContext) {
        if c.langsys_visited(self) {
            return;
        }

        if c.feature_indices_filter.is_empty() {
            return;
        }

        let required_feature_idx = self.required_feature_index();
        if required_feature_idx != 0xFFFF
            && !c.feature_indices_limit_exceeded(1)
            && c.feature_indices_filter.contains(required_feature_idx)
        {
            c.feature_indices.insert(required_feature_idx);
        }

        if c.feature_indices_limit_exceeded(self.feature_index_count()) {
            return;
        }

        for feature_index in self.feature_indices() {
            let idx = feature_index.get();
            if !c.feature_indices_filter.contains(idx) {
                continue;
            }
            c.feature_indices.insert(idx);
            c.feature_indices_filter.remove(idx);
        }
    }
}

impl Feature<'_> {
    pub(crate) fn collect_lookups(&self) -> Vec<u16> {
        self.lookup_list_indices()
            .iter()
            .map(|idx| idx.get())
            .collect()
    }
}

impl FeatureList<'_> {
    /// `ops_left` is what is left of the [`max_ops`](crate::limits::max_ops)
    /// of the GSUB or GPOS table this list belongs to.
    pub(crate) fn collect_lookups(
        &self,
        feature_indices: &IntSet<u16>,
        ops_left: &mut usize,
    ) -> Result<IntSet<u16>, ReadError> {
        let features_records = self.feature_records();
        let num_features = self.feature_count();
        let font_data = self.offset_data();
        let mut lookup_idxes = IntSet::empty();

        if feature_indices.is_inverted() {
            for feature_rec in (0..num_features).filter_map(|i| {
                feature_indices
                    .contains(i)
                    .then(|| features_records.get(i as usize))
                    .flatten()
            }) {
                if feature_rec.feature_offset().is_null() {
                    continue;
                }
                let feature = feature_rec.feature(font_data)?;
                charge_ops(ops_left, feature.min_table_bytes())?;
                lookup_idxes.extend_unsorted(feature.collect_lookups());
            }
        } else {
            for feature_rec in feature_indices
                .iter()
                .filter_map(|i| features_records.get(i as usize))
            {
                if feature_rec.feature_offset().is_null() {
                    continue;
                }
                let feature = feature_rec.feature(font_data)?;
                charge_ops(ops_left, feature.min_table_bytes())?;
                lookup_idxes.extend_unsorted(feature.collect_lookups());
            }
        }
        Ok(lookup_idxes)
    }
}

impl FeatureVariations<'_> {
    /// `ops_left` is what is left of the [`max_ops`](crate::limits::max_ops)
    /// of the GSUB or GPOS table this table belongs to.
    pub(crate) fn collect_lookups(
        &self,
        feature_indices: &IntSet<u16>,
        ops_left: &mut usize,
    ) -> Result<IntSet<u16>, ReadError> {
        let mut out = IntSet::empty();
        if u64::from(self.feature_variation_record_count()) * 8
            > self.offset_data().len().saturating_sub(8) as u64
        {
            return Err(ReadError::OutOfBounds);
        }

        for variation_rec in self.feature_variation_records() {
            let Some(subs) = variation_rec
                .feature_table_substitution(self.offset_data())
                .transpose()?
            else {
                continue;
            };
            charge_ops(ops_left, subs.min_table_bytes())?;

            for sub_record in subs
                .substitutions()
                .iter()
                .filter(|sub_rec| feature_indices.contains(sub_rec.feature_index()))
            {
                if sub_record.alternate_feature_offset().is_null() {
                    continue;
                }
                let sub_f = sub_record.alternate_feature(subs.offset_data())?;
                charge_ops(ops_left, sub_f.min_table_bytes())?;
                out.extend_unsorted(sub_f.lookup_list_indices().iter().map(|i| i.get()));
            }
        }
        if self.version().compatible((1, 1)) {
            let records = self
                .lookup_variation_records()
                .ok_or(ReadError::OutOfBounds)?;
            for record in records
                .iter()
                .filter(|rec| feature_indices.contains(rec.feature_index()))
            {
                if record.feature_lookups_offset().is_null() {
                    continue;
                }
                let lookups = record.feature_lookups(self.offset_data())?;
                if u64::from(lookups.lookup_condition_count()) * 8
                    > lookups.offset_data().len().saturating_sub(10) as u64
                {
                    return Err(ReadError::OutOfBounds);
                }
                charge_ops(ops_left, lookups.min_table_bytes())?;
                for record in lookups.lookup_condition_records() {
                    if record.lookup_index_list_offset().is_null() {
                        continue;
                    }
                    let indices = record.lookup_index_list(lookups.offset_data())?;
                    if indices.min_table_bytes().is_empty() {
                        return Err(ReadError::OutOfBounds);
                    }
                    charge_ops(ops_left, indices.min_table_bytes())?;
                    // Closure includes every design-space branch; do not evaluate conditions.
                    out.extend_unsorted(indices.lookup_indices().iter().map(|i| i.get()));
                }
            }
        }
        Ok(out)
    }
}

pub(crate) enum LayoutLookupList<'a> {
    Gsub(&'a SubstitutionLookupList<'a>),
    Gpos(&'a PositionLookupList<'a>),
}

pub(crate) struct LookupClosureCtx<'a> {
    visited_lookups: IntSet<u16>,
    inactive_lookups: IntSet<u16>,
    glyph_set: &'a IntSet<GlyphId>,
    lookup_count: u16,
    nesting_level_left: usize,
    lookup_list: &'a LayoutLookupList<'a>,
    /// What the closure may still read. The lookup visit count doesn't bound
    /// that: any number of offsets can lead to one subtable, rule or ligature,
    /// which is read again for each of them.
    ops_left: usize,
    /// How many more subtables the lookups that are visited may have.
    subtables_left: usize,
}

impl<'a> LookupClosureCtx<'a> {
    /// A closure that may read `max_ops` records, which is
    /// [`max_ops`](crate::limits::max_ops) of the table the lookups are in.
    pub(crate) fn new(
        glyph_set: &'a IntSet<GlyphId>,
        lookup_list: &'a LayoutLookupList,
        max_ops: usize,
    ) -> Self {
        Self {
            visited_lookups: IntSet::empty(),
            inactive_lookups: IntSet::empty(),
            glyph_set,
            lookup_count: 0,
            nesting_level_left: MAX_RECURSION_DEPTH,
            lookup_list,
            ops_left: max_ops,
            subtables_left: MAX_LOOKUP_SUBTABLES - 1,
        }
    }

    /// Charges `count` records that are about to be read.
    pub(crate) fn charge(&mut self, count: usize) -> Result<(), ReadError> {
        charge_records(&mut self.ops_left, count)
    }

    /// Counts the subtables of a lookup that is about to be visited.
    pub(crate) fn visit_subtables(&mut self, count: usize) -> Result<(), ReadError> {
        charge_records(&mut self.subtables_left, count)
    }

    /// Whether `table` intersects the glyphs, charging what that reads.
    pub(crate) fn intersects(&mut self, table: &impl Intersect) -> Result<bool, ReadError> {
        table.intersects(self.glyph_set, &mut self.ops_left)
    }

    pub(crate) fn visited_lookups(&self) -> &IntSet<u16> {
        &self.visited_lookups
    }

    pub(crate) fn inactive_lookups(&self) -> &IntSet<u16> {
        &self.inactive_lookups
    }

    pub(crate) fn glyphs(&self) -> &IntSet<GlyphId> {
        self.glyph_set
    }

    pub(crate) fn set_lookup_inactive(&mut self, lookup_index: u16) {
        self.inactive_lookups.insert(lookup_index);
    }

    pub(crate) fn lookup_limit_exceed(&self) -> bool {
        self.lookup_count > MAX_LOOKUP_VISIT_COUNT
    }

    // return false if lookup limit exceeded or lookup visited,and visited set is not modified
    // Otherwise return true and insert lookup index into the visited set
    pub(crate) fn should_visit_lookup(&mut self, lookup_index: u16) -> bool {
        if self.lookup_count > MAX_LOOKUP_VISIT_COUNT {
            return false;
        }
        self.lookup_count += 1;
        self.visited_lookups.insert(lookup_index)
    }

    pub(crate) fn recurse(&mut self, lookup_index: u16) -> Result<(), ReadError> {
        if self.nesting_level_left == 0 {
            return Ok(());
        }

        if self.lookup_limit_exceed() || self.visited_lookups.contains(lookup_index) {
            return Ok(());
        }

        self.nesting_level_left -= 1;
        match self.lookup_list {
            LayoutLookupList::Gpos(lookuplist) => {
                match lookuplist.lookups().get(lookup_index as usize) {
                    Err(ReadError::NullOffset) | Err(ReadError::InvalidCollectionIndex(_)) => (),
                    lookup => lookup?.closure_lookups(self, lookup_index)?,
                }
            }
            LayoutLookupList::Gsub(lookuplist) => {
                match lookuplist.lookups().get(lookup_index as usize) {
                    Err(ReadError::NullOffset) | Err(ReadError::InvalidCollectionIndex(_)) => (),
                    lookup => lookup?.closure_lookups(self, lookup_index)?,
                }
            }
        }
        self.nesting_level_left += 1;
        Ok(())
    }
}

/// Compute the transitive closure of lookups
pub(crate) trait LookupClosure {
    fn closure_lookups(&self, _c: &mut LookupClosureCtx, _arg: u16) -> Result<(), ReadError> {
        Ok(())
    }
}

pub trait Intersect {
    /// Returns whether this table intersects `glyph_set`, for a walk of a
    /// table's offset graph that may read `ops_left` more records.
    ///
    /// A table charges what it reads, and returns [`MAX_OPS_EXCEEDED`] once
    /// that is more than `ops_left`: any number of offsets can lead to one
    /// target, so the size of the table doesn't bound what this reads. That
    /// includes its own coverage table and class definitions, which are
    /// walked to their end if they don't intersect the glyphs.
    ///
    /// A caller without a budget passes `&mut usize::MAX`.
    fn intersects(
        &self,
        glyph_set: &IntSet<GlyphId>,
        ops_left: &mut usize,
    ) -> Result<bool, ReadError>;
}

impl Intersect for ClassDef<'_> {
    fn intersects(
        &self,
        glyph_set: &IntSet<GlyphId>,
        ops_left: &mut usize,
    ) -> Result<bool, ReadError> {
        match self {
            ClassDef::Format1(table) => table.intersects(glyph_set, ops_left),
            ClassDef::Format2(table) => table.intersects(glyph_set, ops_left),
            ClassDef::Format3(table) => table.intersects(glyph_set, ops_left),
            ClassDef::Format4(table) => table.intersects(glyph_set, ops_left),
        }
    }
}

impl Intersect for ClassDefFormat1<'_> {
    fn intersects(
        &self,
        glyph_set: &IntSet<GlyphId>,
        ops_left: &mut usize,
    ) -> Result<bool, ReadError> {
        let class_values = self.class_value_array();
        charge_records(ops_left, 1 + class_values.len())?;
        if class_values.is_empty() || glyph_set.is_empty() {
            return Ok(false);
        }

        let start = self.start_glyph_id().to_u32();
        let end = start + class_values.len() as u32;

        let mut start_glyph = GlyphId::from(start);
        if glyph_set.contains(start_glyph) && class_values[0] != 0 {
            return Ok(true);
        }

        while let Some(g) = glyph_set.next_after(start_glyph) {
            let g = g.to_u32();
            if g >= end {
                break;
            }
            let Some(class) = class_values.get((g - start) as usize) else {
                break;
            };
            if class.get() != 0 {
                return Ok(true);
            }
            start_glyph = GlyphId::from(g);
        }
        Ok(false)
    }
}

impl Intersect for ClassDefFormat2<'_> {
    fn intersects(
        &self,
        glyph_set: &IntSet<GlyphId>,
        ops_left: &mut usize,
    ) -> Result<bool, ReadError> {
        let records = self.class_range_records();
        let num_ranges = records.len();
        charge_records(ops_left, 1 + num_ranges)?;
        if records.is_empty() {
            return Ok(false);
        }
        let num_bits = 16 - (num_ranges as u16).leading_zeros();
        if num_ranges as u64 > glyph_set.len() * num_bits as u64 {
            for g in glyph_set.iter() {
                if self.get(g) != 0 {
                    return Ok(true);
                }
            }
        } else {
            for record in records {
                let first = GlyphId::from(record.start_glyph_id());
                let last = GlyphId::from(record.end_glyph_id());
                if record.class() != 0 && glyph_set.intersects_range(first..=last) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

impl Intersect for ClassDefFormat3<'_> {
    fn intersects(
        &self,
        glyph_set: &IntSet<GlyphId>,
        ops_left: &mut usize,
    ) -> Result<bool, ReadError> {
        let class_values = self.class_value_array();
        charge_records(ops_left, 1 + class_values.len())?;
        if class_values.is_empty() || glyph_set.is_empty() {
            return Ok(false);
        }

        let start = self.start_glyph_id().to_u32();
        let end = start
            .saturating_add(class_values.len() as u32)
            .min(Uint24::MAX.to_u32() + 1);

        let mut start_glyph = GlyphId::from(start);
        if glyph_set.contains(start_glyph) && class_values[0].get().to_u32() != 0 {
            return Ok(true);
        }

        while let Some(g) = glyph_set.next_after(start_glyph) {
            let g = g.to_u32();
            if g >= end {
                break;
            }
            let Some(class) = class_values.get((g - start) as usize) else {
                break;
            };
            if class.get().to_u32() != 0 {
                return Ok(true);
            }
            start_glyph = GlyphId::from(g);
        }
        Ok(false)
    }
}

impl Intersect for ClassDefFormat4<'_> {
    fn intersects(
        &self,
        glyph_set: &IntSet<GlyphId>,
        ops_left: &mut usize,
    ) -> Result<bool, ReadError> {
        let records = self.class_range_records();
        let num_ranges = records.len();
        charge_records(ops_left, 1 + num_ranges)?;
        if records.is_empty() {
            return Ok(false);
        }
        let num_bits = 32 - (num_ranges as u32).leading_zeros();
        if num_ranges as u64 > glyph_set.len() * num_bits as u64 {
            for g in glyph_set.iter() {
                if self.get(g) != 0 {
                    return Ok(true);
                }
            }
        } else {
            for record in records {
                let first = GlyphId::from(record.start_glyph_id());
                let last = GlyphId::from(record.end_glyph_id());
                if record.class() != 0 && glyph_set.intersects_range(first..=last) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

impl<'a, T, Ext> LookupClosure for Subtables<'a, T, Ext>
where
    T: LookupClosure + Intersect + FontRead<'a, Args = ()> + 'a,
    Ext: ExtensionLookup<'a, T> + 'a,
{
    /// Runs lookup closure on the subtables that intersect the glyph set, and
    /// marks the lookup at `lookup_index` inactive if none of them do.
    ///
    /// This checks each subtable only once, instead of running a separate
    /// `intersects` pass over the lookup first. A subtable that doesn't
    /// intersect the glyph set recurses into no lookups, so skipping it
    /// changes nothing.
    fn closure_lookups(
        &self,
        c: &mut LookupClosureCtx,
        lookup_index: u16,
    ) -> Result<(), ReadError> {
        let mut intersects = false;
        for t in self.iter().filter_map(|table| match table {
            Err(ReadError::NullOffset) => None,
            other => Some(other),
        }) {
            let t = t?;
            if c.intersects(&t)? {
                intersects = true;
                t.closure_lookups(c, lookup_index)?;
            }
        }
        if !intersects {
            c.set_lookup_inactive(lookup_index);
        }
        Ok(())
    }
}

impl<'a, T> Intersect for ArrayOfOffsets<'a, T, Offset16>
where
    T: Intersect + FontRead<'a, Args = ()> + 'a,
{
    fn intersects(
        &self,
        glyph_set: &IntSet<GlyphId>,
        ops_left: &mut usize,
    ) -> Result<bool, ReadError> {
        for t in self.iter().filter_map(|table| match table {
            Err(ReadError::NullOffset) => None,
            other => Some(other),
        }) {
            if t?.intersects(glyph_set, ops_left)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

// these are basically the same; but we need to jump through some hoops
// to get the fields to line up
pub(crate) enum ContextFormat1<'a> {
    Plain(SequenceContextFormat1<'a>),
    Chain(ChainedSequenceContextFormat1<'a>),
    PlainWide(SequenceContextFormat4<'a>),
    ChainWide(ChainedSequenceContextFormat4<'a>),
}

pub(crate) enum Format1RuleSet<'a> {
    Plain(SequenceRuleSet<'a>),
    Chain(ChainedSequenceRuleSet<'a>),
    PlainWide(SequenceRuleSet2<'a>),
    ChainWide(ChainedSequenceRuleSet2<'a>),
}

pub(crate) enum Format1Rule<'a> {
    Plain(SequenceRule<'a>),
    Chain(ChainedSequenceRule<'a>),
    PlainWide(SequenceRule2<'a>),
    ChainWide(ChainedSequenceRule2<'a>),
}

impl<'a> ContextFormat1<'a> {
    pub(crate) fn coverage(&self) -> Option<Result<CoverageTable<'_>, ReadError>> {
        match self {
            ContextFormat1::Plain(table) if !table.coverage_offset().is_null() => {
                Some(table.coverage())
            }
            ContextFormat1::Chain(table) if !table.coverage_offset().is_null() => {
                Some(table.coverage())
            }
            ContextFormat1::PlainWide(table) if !table.coverage_offset().is_null() => {
                Some(table.coverage())
            }
            ContextFormat1::ChainWide(table) if !table.coverage_offset().is_null() => {
                Some(table.coverage())
            }
            _ => None,
        }
    }

    pub(crate) fn rule_set_count(&self) -> usize {
        match self {
            Self::Plain(table) => table.seq_rule_sets().len(),
            Self::Chain(table) => table.chained_seq_rule_sets().len(),
            Self::PlainWide(table) => table.seq_rule_sets().len(),
            Self::ChainWide(table) => table.chained_seq_rule_sets().len(),
        }
    }

    pub(crate) fn rule_sets(
        &self,
    ) -> impl Iterator<Item = Option<Result<Format1RuleSet<'a>, ReadError>>> + '_ {
        let count = self.rule_set_count();
        (0..count).map(move |index| match self {
            Self::Plain(table) => table
                .seq_rule_sets()
                .get(index)
                .map(|rs| rs.map(Format1RuleSet::Plain)),
            Self::Chain(table) => table
                .chained_seq_rule_sets()
                .get(index)
                .map(|rs| rs.map(Format1RuleSet::Chain)),
            Self::PlainWide(table) => table
                .seq_rule_sets()
                .get(index)
                .map(|rs| rs.map(Format1RuleSet::PlainWide)),
            Self::ChainWide(table) => table
                .chained_seq_rule_sets()
                .get(index)
                .map(|rs| rs.map(Format1RuleSet::ChainWide)),
        })
    }
}

impl<'a> Format1RuleSet<'a> {
    pub(crate) fn rule_count(&self) -> usize {
        match self {
            Self::Plain(table) => table.seq_rules().len(),
            Self::Chain(table) => table.chained_seq_rules().len(),
            Self::PlainWide(table) => table.seq_rules().len(),
            Self::ChainWide(table) => table.chained_seq_rules().len(),
        }
    }

    pub(crate) fn rules(
        &self,
    ) -> impl Iterator<Item = Option<Result<Format1Rule<'a>, ReadError>>> + '_ {
        let count = self.rule_count();
        (0..count).map(move |index| {
            let rule = match self {
                Self::Plain(table) => table.seq_rules().get(index).map(Format1Rule::Plain),
                Self::Chain(table) => table.chained_seq_rules().get(index).map(Format1Rule::Chain),
                Self::PlainWide(table) => table.seq_rules().get(index).map(Format1Rule::PlainWide),
                Self::ChainWide(table) => table
                    .chained_seq_rules()
                    .get(index)
                    .map(Format1Rule::ChainWide),
            };
            match rule {
                Err(ReadError::NullOffset) => None,
                other => Some(other),
            }
        })
    }
}

impl Format1Rule<'_> {
    pub(crate) fn input_count(&self) -> usize {
        match self {
            Self::Plain(table) => table.input_sequence().len() + 1,
            Self::Chain(table) => table.input_sequence().len() + 1,
            Self::PlainWide(table) => table.input_sequence().len() + 1,
            Self::ChainWide(table) => table.input_sequence().len() + 1,
        }
    }

    pub(crate) fn input_glyph(&self, index: usize) -> Option<GlyphId> {
        match self {
            Self::Plain(table) => table.input_sequence().get(index).map(|g| g.get().into()),
            Self::Chain(table) => table.input_sequence().get(index).map(|g| g.get().into()),
            Self::PlainWide(table) => table.input_sequence().get(index).map(|g| g.get().into()),
            Self::ChainWide(table) => table.input_sequence().get(index).map(|g| g.get().into()),
        }
    }

    pub(crate) fn lookup_records(&self) -> &[SequenceLookupRecord] {
        match self {
            Self::Plain(table) => table.seq_lookup_records(),
            Self::Chain(table) => table.seq_lookup_records(),
            Self::PlainWide(table) => table.seq_lookup_records(),
            Self::ChainWide(table) => table.seq_lookup_records(),
        }
    }

    /// The number of glyphs and lookup records in this rule, which is what
    /// walking it costs.
    pub(crate) fn record_count(&self) -> usize {
        let context = match self {
            Self::Chain(table) => {
                table.backtrack_sequence().len() + table.lookahead_sequence().len()
            }
            Self::ChainWide(table) => {
                table.backtrack_sequence().len() + table.lookahead_sequence().len()
            }
            Self::Plain(_) | Self::PlainWide(_) => 0,
        };
        context + self.input_count() + self.lookup_records().len()
    }
}

impl Intersect for &[BigEndian<GlyphId16>] {
    fn intersects(
        &self,
        glyph_set: &IntSet<GlyphId>,
        _ops_left: &mut usize,
    ) -> Result<bool, ReadError> {
        Ok(self
            .iter()
            .all(|g| glyph_set.contains(GlyphId::from(g.get()))))
    }
}

impl Intersect for &[BigEndian<GlyphId24>] {
    fn intersects(
        &self,
        glyph_set: &IntSet<GlyphId>,
        _ops_left: &mut usize,
    ) -> Result<bool, ReadError> {
        Ok(self
            .iter()
            .all(|g| glyph_set.contains(GlyphId::from(g.get()))))
    }
}

impl Intersect for Format1Rule<'_> {
    fn intersects(
        &self,
        glyph_set: &IntSet<GlyphId>,
        ops_left: &mut usize,
    ) -> Result<bool, ReadError> {
        match self {
            Self::Plain(table) => table.input_sequence().intersects(glyph_set, ops_left),
            Self::Chain(table) => Ok(table.backtrack_sequence().intersects(glyph_set, ops_left)?
                && table.input_sequence().intersects(glyph_set, ops_left)?
                && table.lookahead_sequence().intersects(glyph_set, ops_left)?),
            Self::PlainWide(table) => table.input_sequence().intersects(glyph_set, ops_left),
            Self::ChainWide(table) => {
                Ok(table.backtrack_sequence().intersects(glyph_set, ops_left)?
                    && table.input_sequence().intersects(glyph_set, ops_left)?
                    && table.lookahead_sequence().intersects(glyph_set, ops_left)?)
            }
        }
    }
}

impl LookupClosure for Format1Rule<'_> {
    fn closure_lookups(&self, c: &mut LookupClosureCtx, _arg: u16) -> Result<(), ReadError> {
        c.charge(self.record_count())?;
        if c.lookup_limit_exceed() || !c.intersects(self)? {
            return Ok(());
        }

        for lookup_record in self.lookup_records() {
            let index = lookup_record.lookup_list_index();
            c.recurse(index)?;
        }
        Ok(())
    }
}

pub(crate) enum ContextFormat2<'a> {
    Plain(SequenceContextFormat2<'a>),
    Chain(ChainedSequenceContextFormat2<'a>),
    PlainWide(SequenceContextFormat5<'a>),
    ChainWide(ChainedSequenceContextFormat5<'a>),
}

pub(crate) enum Format2RuleSet<'a> {
    Plain(ClassSequenceRuleSet<'a>),
    Chain(ChainedClassSequenceRuleSet<'a>),
    PlainWide(ClassSequenceRuleSet2<'a>),
    ChainWide(ChainedClassSequenceRuleSet2<'a>),
}

pub(crate) enum Format2Rule<'a> {
    Plain(ClassSequenceRule<'a>),
    Chain(ChainedClassSequenceRule<'a>),
}

/// Per-ClassDef cache of intersected classes for one context subtable visit.
///
/// Each ClassDef is walked at most once on first query via
/// [`ClassDef::intersect_classes`], so checking rules with many distinct
/// classes does not rescan the ClassDef per class.
/// ref: <https://github.com/harfbuzz/harfbuzz/blob/8b0e9da51ff50fc9bb632121ac0004f73a6a3eea/src/hb-ot-layout-gsubgpos.hh#L1659-L1664>
#[derive(Default)]
pub(crate) struct SeqCache {
    input: Option<IntSet<u32>>,
    backtrack: Option<IntSet<u32>>,
    lookahead: Option<IntSet<u32>>,
}

impl<'a> ContextFormat2<'a> {
    pub(crate) fn coverage(&self) -> Option<Result<CoverageTable<'_>, ReadError>> {
        match self {
            ContextFormat2::Plain(table) if !table.coverage_offset().is_null() => {
                Some(table.coverage())
            }
            ContextFormat2::Chain(table) if !table.coverage_offset().is_null() => {
                Some(table.coverage())
            }
            Self::PlainWide(table) if !table.coverage_offset().is_null() => Some(table.coverage()),
            Self::ChainWide(table) if !table.coverage_offset().is_null() => Some(table.coverage()),
            _ => None,
        }
    }

    pub(crate) fn input_class_def(&self) -> Option<Result<ClassDef<'_>, ReadError>> {
        match self {
            ContextFormat2::Plain(table_ref) if !table_ref.class_def_offset().is_null() => {
                Some(table_ref.class_def())
            }
            ContextFormat2::Chain(table_ref) if !table_ref.input_class_def_offset().is_null() => {
                Some(table_ref.input_class_def())
            }
            Self::PlainWide(table) if !table.class_def_offset().is_null() => {
                Some(table.class_def())
            }
            Self::ChainWide(table) if !table.input_class_def_offset().is_null() => {
                Some(table.input_class_def())
            }
            _ => None,
        }
    }

    pub(crate) fn backtrack_class_def(&self) -> Option<Result<ClassDef<'_>, ReadError>> {
        match self {
            Self::Chain(table) if !table.backtrack_class_def_offset().is_null() => {
                Some(table.backtrack_class_def())
            }
            Self::ChainWide(table) if !table.backtrack_class_def_offset().is_null() => {
                Some(table.backtrack_class_def())
            }
            _ => None,
        }
    }

    pub(crate) fn lookahead_class_def(&self) -> Option<Result<ClassDef<'_>, ReadError>> {
        match self {
            Self::Chain(table) if !table.lookahead_class_def_offset().is_null() => {
                Some(table.lookahead_class_def())
            }
            Self::ChainWide(table) if !table.lookahead_class_def_offset().is_null() => {
                Some(table.lookahead_class_def())
            }
            _ => None,
        }
    }

    pub(crate) fn rule_set_count(&self) -> usize {
        match self {
            Self::Plain(table) => table.class_seq_rule_sets().len(),
            Self::Chain(table) => table.chained_class_seq_rule_sets().len(),
            Self::PlainWide(table) => table.class_seq_rule_sets().len(),
            Self::ChainWide(table) => table.chained_class_seq_rule_sets().len(),
        }
    }

    pub(crate) fn rule_sets(
        &self,
    ) -> impl Iterator<Item = Option<Result<Format2RuleSet<'a>, ReadError>>> + '_ {
        let count = self.rule_set_count();
        (0..count).map(move |index| match self {
            Self::Plain(table) => table
                .class_seq_rule_sets()
                .get(index)
                .map(|rs| rs.map(Format2RuleSet::Plain)),
            Self::Chain(table) => table
                .chained_class_seq_rule_sets()
                .get(index)
                .map(|rs| rs.map(Format2RuleSet::Chain)),
            Self::PlainWide(table) => table
                .class_seq_rule_sets()
                .get(index)
                .map(|rs| rs.map(Format2RuleSet::PlainWide)),
            Self::ChainWide(table) => table
                .chained_class_seq_rule_sets()
                .get(index)
                .map(|rs| rs.map(Format2RuleSet::ChainWide)),
        })
    }
}

impl<'a> Format2RuleSet<'a> {
    pub(crate) fn rule_count(&self) -> usize {
        match self {
            Self::Plain(table) => table.class_seq_rules().len(),
            Self::Chain(table) => table.chained_class_seq_rules().len(),
            Self::PlainWide(table) => table.class_seq_rules().len(),
            Self::ChainWide(table) => table.chained_class_seq_rules().len(),
        }
    }

    pub(crate) fn rules(
        &self,
    ) -> impl Iterator<Item = Option<Result<Format2Rule<'a>, ReadError>>> + '_ {
        let count = self.rule_count();
        (0..count).map(move |index| {
            let rule = match self {
                Self::Plain(table) => table.class_seq_rules().get(index).map(Format2Rule::Plain),
                Self::Chain(table) => table
                    .chained_class_seq_rules()
                    .get(index)
                    .map(Format2Rule::Chain),
                Self::PlainWide(table) => {
                    table.class_seq_rules().get(index).map(Format2Rule::Plain)
                }
                Self::ChainWide(table) => table
                    .chained_class_seq_rules()
                    .get(index)
                    .map(Format2Rule::Chain),
            };
            match rule {
                Err(ReadError::NullOffset) => None,
                other => Some(other),
            }
        })
    }
}

impl Format2Rule<'_> {
    pub(crate) fn input_sequence(&self) -> &[BigEndian<u16>] {
        match self {
            Self::Plain(table) => table.input_sequence(),
            Self::Chain(table) => table.input_sequence(),
        }
    }

    pub(crate) fn lookup_records(&self) -> &[SequenceLookupRecord] {
        match self {
            Self::Plain(table) => table.seq_lookup_records(),
            Self::Chain(table) => table.seq_lookup_records(),
        }
    }

    /// Returns whether the classes of this rule intersect `glyphs`, and how
    /// many records the check read (class values in the rule plus any ClassDef
    /// scanned for the first time in `seq_cache`). The check stops at the first
    /// sequence that doesn't intersect, and reads none of the lookup records.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn intersects(
        &self,
        glyphs: &IntSet<GlyphId>,
        input_class_def: &ClassDef,
        backtrack_class_def: Option<&ClassDef>,
        lookahead_class_def: Option<&ClassDef>,
        seq_cache: &mut SeqCache,
    ) -> (bool, usize) {
        match self {
            Self::Plain(table) => table.intersects(glyphs, input_class_def, &mut seq_cache.input),
            Self::Chain(table) => table.intersects(
                glyphs,
                input_class_def,
                backtrack_class_def,
                lookahead_class_def,
                seq_cache,
            ),
        }
    }
}

fn intersects_class(
    class_def: &ClassDef,
    glyphs: &IntSet<GlyphId>,
    class: u16,
    cache: &mut Option<IntSet<u32>>,
    records_read: &mut usize,
) -> bool {
    cache
        .get_or_insert_with(|| {
            *records_read += class_def.record_count();
            class_def.intersect_classes(glyphs)
        })
        .contains(u32::from(class))
}

impl ClassSequenceRule<'_> {
    fn intersects(
        &self,
        glyphs: &IntSet<GlyphId>,
        input_class_def: &ClassDef,
        cache: &mut Option<IntSet<u32>>,
    ) -> (bool, usize) {
        let input = self.input_sequence();
        let mut read = input.len();
        let intersects = input
            .iter()
            .all(|c| intersects_class(input_class_def, glyphs, c.get(), cache, &mut read));
        (intersects, read)
    }
}

impl ChainedClassSequenceRule<'_> {
    #[allow(clippy::too_many_arguments)]
    fn intersects(
        &self,
        glyphs: &IntSet<GlyphId>,
        input_class_def: &ClassDef,
        backtrack_class_def: Option<&ClassDef>,
        lookahead_class_def: Option<&ClassDef>,
        seq_cache: &mut SeqCache,
    ) -> (bool, usize) {
        let input = self.input_sequence();
        let mut read = input.len();
        if !input.iter().all(|c| {
            intersects_class(
                input_class_def,
                glyphs,
                c.get(),
                &mut seq_cache.input,
                &mut read,
            )
        }) {
            return (false, read);
        }

        if let Some(backtrack_class_def) = backtrack_class_def {
            let backtrack = self.backtrack_sequence();
            read += backtrack.len();
            if !backtrack.iter().all(|c| {
                intersects_class(
                    backtrack_class_def,
                    glyphs,
                    c.get(),
                    &mut seq_cache.backtrack,
                    &mut read,
                )
            }) {
                return (false, read);
            }
        } else if self.backtrack_glyph_count() != 0 {
            return (false, read);
        }

        if let Some(lookahead_class_def) = lookahead_class_def {
            let lookahead = self.lookahead_sequence();
            read += lookahead.len();
            if !lookahead.iter().all(|c| {
                intersects_class(
                    lookahead_class_def,
                    glyphs,
                    c.get(),
                    &mut seq_cache.lookahead,
                    &mut read,
                )
            }) {
                return (false, read);
            }
        } else if self.lookahead_glyph_count() != 0 {
            return (false, read);
        }
        (true, read)
    }
}

pub(crate) enum ContextFormat3<'a> {
    Plain(SequenceContextFormat3<'a>),
    Chain(ChainedSequenceContextFormat3<'a>),
    PlainWide(SequenceContextFormat6<'a>),
}

impl ContextFormat3<'_> {
    pub(crate) fn input_count(&self) -> usize {
        match self {
            Self::Plain(table) => table.coverages().len(),
            Self::Chain(table) => table.input_coverages().len(),
            Self::PlainWide(table) => table.coverages().len(),
        }
    }

    pub(crate) fn coverage(&self, index: usize) -> Result<CoverageTable<'_>, ReadError> {
        match self {
            Self::Plain(table) => table.coverages().get(index),
            Self::Chain(table) => table.input_coverages().get(index),
            Self::PlainWide(table) => table.coverages().get(index),
        }
    }

    pub(crate) fn lookup_records(&self) -> &[SequenceLookupRecord] {
        match self {
            ContextFormat3::Plain(table) => table.seq_lookup_records(),
            ContextFormat3::Chain(table) => table.seq_lookup_records(),
            ContextFormat3::PlainWide(table) => table.seq_lookup_records(),
        }
    }

    /// Returns whether every coverage table of this subtable intersects
    /// `glyphs`, charging the coverage tables that are looked at.
    #[inline(always)]
    fn matches_glyphs(
        &self,
        glyphs: &IntSet<GlyphId>,
        ops_left: &mut usize,
    ) -> Result<bool, ReadError> {
        match self {
            Self::Plain(table) => {
                all_coverages_intersect(table.coverages().iter(), glyphs, ops_left)
            }
            Self::PlainWide(table) => {
                all_coverages_intersect(table.coverages().iter(), glyphs, ops_left)
            }
            Self::Chain(table) => Ok(all_coverages_intersect(
                table.input_coverages().iter(),
                glyphs,
                ops_left,
            )? && all_coverages_intersect(
                table.backtrack_coverages().iter(),
                glyphs,
                ops_left,
            )? && all_coverages_intersect(
                table.lookahead_coverages().iter(),
                glyphs,
                ops_left,
            )?),
        }
    }
}

/// Returns true if every coverage table intersects `glyphs`, charging each
/// one that is looked at to `ops_left`.
///
/// A null offset counts as a coverage that doesn't intersect.
#[inline(always)]
fn all_coverages_intersect<'a>(
    coverages: impl Iterator<Item = Result<CoverageTable<'a>, ReadError>>,
    glyphs: &IntSet<GlyphId>,
    ops_left: &mut usize,
) -> Result<bool, ReadError> {
    for coverage in coverages {
        let coverage = match coverage {
            Err(ReadError::NullOffset) => return Ok(false),
            other => other?,
        };
        if !coverage_intersects(&coverage, glyphs, ops_left)? {
            return Ok(false);
        }
    }
    Ok(true)
}

impl Intersect for ContextFormat1<'_> {
    fn intersects(
        &self,
        glyph_set: &IntSet<GlyphId>,
        ops_left: &mut usize,
    ) -> Result<bool, ReadError> {
        let Some(coverage) = self.coverage().transpose()? else {
            return Ok(false);
        };
        charge_records(ops_left, coverage.record_count() + self.rule_set_count())?;
        for rule_set in coverage
            .iter()
            .zip(self.rule_sets())
            .filter_map(|(g, rule_set)| rule_set.filter(|_| glyph_set.contains(g)))
        {
            let rule_set = rule_set?;
            charge_records(ops_left, 1 + rule_set.rule_count())?;
            for rule in rule_set.rules() {
                let Some(rule) = rule.transpose()? else {
                    continue;
                };
                charge_records(ops_left, rule.record_count())?;
                if rule.intersects(glyph_set, ops_left)? {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

impl LookupClosure for ContextFormat1<'_> {
    fn closure_lookups(&self, c: &mut LookupClosureCtx, arg: u16) -> Result<(), ReadError> {
        let Some(coverage) = self.coverage().transpose()? else {
            return Ok(());
        };

        c.charge(coverage.record_count() + self.rule_set_count())?;
        for (g, rule_set) in coverage
            .iter()
            .zip(self.rule_sets())
            .filter_map(|(g, rule_set)| rule_set.map(|rs| (g, rs)))
        {
            if !c.glyphs().contains(g) {
                continue;
            }
            if c.lookup_limit_exceed() {
                return Ok(());
            }
            let rule_set = rule_set?;
            c.charge(1 + rule_set.rule_count())?;
            for rule in rule_set.rules() {
                let Some(rule) = rule.transpose()? else {
                    continue;
                };
                rule.closure_lookups(c, arg)?;
            }
        }

        Ok(())
    }
}

impl Intersect for ContextFormat2<'_> {
    fn intersects(
        &self,
        glyph_set: &IntSet<GlyphId>,
        ops_left: &mut usize,
    ) -> Result<bool, ReadError> {
        let Some(coverage) = self.coverage().transpose()? else {
            return Ok(false);
        };
        charge_records(ops_left, 1 + coverage.intersects_cost(glyph_set))?;
        if self.rule_set_count() == 0 || !coverage.intersects(glyph_set) {
            return Ok(false);
        }

        let Some(input_class_def) = self.input_class_def().transpose()? else {
            return Ok(false);
        };

        let backtrack_class_def = self.backtrack_class_def().transpose()?;
        let lookahead_class_def = self.lookahead_class_def().transpose()?;
        charge_records(
            ops_left,
            coverage.record_count() + input_class_def.record_count() + self.rule_set_count(),
        )?;

        let retained_coverage_glyphs = coverage.intersect_set(glyph_set);
        // Charge 1 op per copied 64-byte page (not 64): `ops_left` is
        // `max_ops(table_len)` (minimum `MAX_OPS_MIN` = 16,384) and
        // `Subtables::closure_lookups` calls `intersects` and `closure_lookups`
        // back-to-back, so a tiny valid 16-bit table (128 pages) would exceed
        // its budget at 64 ops/page.
        charge_records(ops_left, retained_coverage_glyphs.num_pages())?;
        let primary_classes = input_class_def.intersect_classes(&retained_coverage_glyphs);
        let mut seq_cache = SeqCache::default();
        for rule_set in self.rule_sets().enumerate().filter_map(|(c, rule_set)| {
            primary_classes
                .contains(c as u32)
                .then_some(rule_set)
                .flatten()
        }) {
            let rule_set = rule_set?;
            charge_records(ops_left, 1 + rule_set.rule_count())?;
            for rule in rule_set.rules() {
                let Some(rule) = rule.transpose()? else {
                    continue;
                };
                let (intersects, records_read) = rule.intersects(
                    glyph_set,
                    &input_class_def,
                    backtrack_class_def.as_ref(),
                    lookahead_class_def.as_ref(),
                    &mut seq_cache,
                );
                charge_records(ops_left, 1 + records_read)?;
                if intersects {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

impl LookupClosure for ContextFormat2<'_> {
    fn closure_lookups(&self, c: &mut LookupClosureCtx, _arg: u16) -> Result<(), ReadError> {
        let Some(coverage) = self.coverage().transpose()? else {
            return Ok(());
        };
        c.charge(1 + coverage.intersects_cost(c.glyphs()))?;
        if self.rule_set_count() == 0 || !coverage.intersects(c.glyphs()) {
            return Ok(());
        }

        let Some(input_class_def) = self.input_class_def().transpose()? else {
            return Ok(());
        };

        let backtrack_class_def = self.backtrack_class_def().transpose()?;
        let lookahead_class_def = self.lookahead_class_def().transpose()?;
        c.charge(coverage.record_count() + input_class_def.record_count() + self.rule_set_count())?;

        let retained_coverage_glyphs = coverage.intersect_set(c.glyphs());
        c.charge(retained_coverage_glyphs.num_pages())?;

        let primary_classes = input_class_def.intersect_classes(&retained_coverage_glyphs);
        let mut seq_cache = SeqCache::default();
        for rule_set in self.rule_sets().enumerate().filter_map(|(c, rule_set)| {
            primary_classes
                .contains(c as u32)
                .then_some(rule_set)
                .flatten()
        }) {
            if c.lookup_limit_exceed() {
                return Ok(());
            }

            let rule_set = rule_set?;
            c.charge(1 + rule_set.rule_count())?;
            for rule in rule_set.rules() {
                if c.lookup_limit_exceed() {
                    return Ok(());
                }
                let Some(rule) = rule.transpose()? else {
                    continue;
                };

                let (intersects, records_read) = rule.intersects(
                    c.glyphs(),
                    &input_class_def,
                    backtrack_class_def.as_ref(),
                    lookahead_class_def.as_ref(),
                    &mut seq_cache,
                );
                c.charge(1 + records_read)?;
                if !intersects {
                    continue;
                }

                let lookup_records = rule.lookup_records();
                c.charge(lookup_records.len())?;
                for lookup_record in lookup_records {
                    let index = lookup_record.lookup_list_index();
                    c.recurse(index)?;
                }
            }
        }
        Ok(())
    }
}

impl Intersect for ContextFormat3<'_> {
    #[inline(always)]
    fn intersects(
        &self,
        glyph_set: &IntSet<GlyphId>,
        ops_left: &mut usize,
    ) -> Result<bool, ReadError> {
        self.matches_glyphs(glyph_set, ops_left)
    }
}

impl LookupClosure for ContextFormat3<'_> {
    fn closure_lookups(&self, c: &mut LookupClosureCtx, _arg: u16) -> Result<(), ReadError> {
        if !c.intersects(self)? {
            return Ok(());
        }

        c.charge(self.lookup_records().len())?;
        for lookup_record in self.lookup_records() {
            let index = lookup_record.lookup_list_index();
            c.recurse(index)?;
        }

        Ok(())
    }
}

impl Intersect for SequenceContext<'_> {
    #[inline]
    fn intersects(
        &self,
        glyph_set: &IntSet<GlyphId>,
        ops_left: &mut usize,
    ) -> Result<bool, ReadError> {
        match self {
            Self::Format1(table) => {
                ContextFormat1::Plain(table.clone()).intersects(glyph_set, ops_left)
            }
            Self::Format2(table) => {
                ContextFormat2::Plain(table.clone()).intersects(glyph_set, ops_left)
            }
            Self::Format5(table) => {
                ContextFormat2::PlainWide(table.clone()).intersects(glyph_set, ops_left)
            }
            Self::Format3(table) => {
                ContextFormat3::Plain(table.clone()).intersects(glyph_set, ops_left)
            }
            Self::Format4(table) => {
                ContextFormat1::PlainWide(table.clone()).intersects(glyph_set, ops_left)
            }
            Self::Format6(table) => {
                ContextFormat3::PlainWide(table.clone()).intersects(glyph_set, ops_left)
            }
        }
    }
}

impl LookupClosure for SequenceContext<'_> {
    fn closure_lookups(&self, c: &mut LookupClosureCtx, arg: u16) -> Result<(), ReadError> {
        match self {
            Self::Format1(table) => ContextFormat1::Plain(table.clone()).closure_lookups(c, arg),
            Self::Format2(table) => ContextFormat2::Plain(table.clone()).closure_lookups(c, arg),
            Self::Format5(table) => {
                ContextFormat2::PlainWide(table.clone()).closure_lookups(c, arg)
            }
            Self::Format3(table) => ContextFormat3::Plain(table.clone()).closure_lookups(c, arg),
            Self::Format4(table) => {
                ContextFormat1::PlainWide(table.clone()).closure_lookups(c, arg)
            }
            Self::Format6(table) => {
                ContextFormat3::PlainWide(table.clone()).closure_lookups(c, arg)
            }
        }
    }
}

impl Intersect for ChainedSequenceContext<'_> {
    #[inline(always)]
    fn intersects(
        &self,
        glyph_set: &IntSet<GlyphId>,
        ops_left: &mut usize,
    ) -> Result<bool, ReadError> {
        match self {
            Self::Format1(table) => {
                ContextFormat1::Chain(table.clone()).intersects(glyph_set, ops_left)
            }
            Self::Format2(table) => {
                ContextFormat2::Chain(table.clone()).intersects(glyph_set, ops_left)
            }
            Self::Format5(table) => {
                ContextFormat2::ChainWide(table.clone()).intersects(glyph_set, ops_left)
            }
            Self::Format3(table) => {
                ContextFormat3::Chain(table.clone()).intersects(glyph_set, ops_left)
            }
            Self::Format4(table) => {
                ContextFormat1::ChainWide(table.clone()).intersects(glyph_set, ops_left)
            }
        }
    }
}

impl LookupClosure for ChainedSequenceContext<'_> {
    fn closure_lookups(&self, c: &mut LookupClosureCtx, arg: u16) -> Result<(), ReadError> {
        match self {
            Self::Format1(table) => ContextFormat1::Chain(table.clone()).closure_lookups(c, arg),
            Self::Format2(table) => ContextFormat2::Chain(table.clone()).closure_lookups(c, arg),
            Self::Format5(table) => {
                ContextFormat2::ChainWide(table.clone()).closure_lookups(c, arg)
            }
            Self::Format3(table) => ContextFormat3::Chain(table.clone()).closure_lookups(c, arg),
            Self::Format4(table) => {
                ContextFormat1::ChainWide(table.clone()).closure_lookups(c, arg)
            }
        }
    }
}

#[cfg(test)]
mod lookup_variations_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{limits::max_ops, tables::gsub::Gsub, FontData};
    use font_test_data::bebuffer::BeBuffer;

    #[test]
    fn classdef_format1_short_read_no_panic() {
        // glyph_count is 5, but only one class value is present.
        let classdef = ClassDefFormat1::read(FontData::new(&[0, 1, 0, 10, 0, 5, 0, 1])).unwrap();
        let glyphs: IntSet<GlyphId> = [GlyphId::new(14)].into_iter().collect();
        let mut unlimited = usize::MAX;

        assert!(!classdef.intersects(&glyphs, &mut unlimited).unwrap());
    }

    #[test]
    fn classdef_format2_does_not_alias_wide_glyphs() {
        let bytes = [
            0, 2, 0, 3, 0, 1, 0, 1, 0, 1, 0, 2, 0, 2, 0, 1, 0, 3, 0, 3, 0, 1,
        ];
        let classdef = ClassDefFormat2::read(FontData::new(&bytes)).unwrap();
        let glyphs: IntSet<GlyphId> = [GlyphId::new(65537)].into_iter().collect();
        let mut unlimited = usize::MAX;
        assert!(!classdef.intersects(&glyphs, &mut unlimited).unwrap());
        assert!(!ClassDef::Format2(classdef)
            .intersects(&glyphs, &mut unlimited)
            .unwrap());
    }

    // Two tables, each the target of `count` offsets: a FeatureTableSubstitution and its
    // alternate Feature, or else a FeatureLookups and its LookupIndexList.
    fn feature_variations_with_shared_tables(count: u16, lookup_variations: bool) -> Vec<u8> {
        let n = u32::from(count);
        let mut buf = BeBuffer::new();
        if lookup_variations {
            buf = buf.extend([1u16, 1]).extend([0, n]);
            for _ in 0..n {
                buf = buf.push(0u16).push(12 + 6 * n);
            }
            buf = buf.extend([1u16, 0, 0]).push(n);
            for _ in 0..n {
                buf = buf.extend([0, 10 + 8 * n]);
            }
        } else {
            buf = buf.extend([1u16, 0]).push(n);
            for _ in 0..n {
                buf = buf.extend([0, 8 + 8 * n]);
            }
            buf = buf.extend([1u16, 0, count]);
            for _ in 0..n {
                buf = buf.push(0u16).push(6 + 6 * n);
            }
            buf = buf.push(0u16);
        }
        buf.push(count).extend(0..count).to_vec()
    }

    #[test]
    fn feature_variations_collect_lookups_is_bounded_by_table_size() {
        for lookup_variations in [false, true] {
            let bytes = feature_variations_with_shared_tables(4, lookup_variations);
            let table = FeatureVariations::read(FontData::new(&bytes)).unwrap();
            let mut ops_left = max_ops(bytes.len());
            let lookups = table
                .collect_lookups(&IntSet::all(), &mut ops_left)
                .unwrap();
            assert!(lookups.iter().eq(0..4));

            // 200 * 200 reads of a ~400 byte table: far more than the table's budget
            let bytes = feature_variations_with_shared_tables(200, lookup_variations);
            let table = FeatureVariations::read(FontData::new(&bytes)).unwrap();
            let mut ops_left = max_ops(bytes.len());
            assert_eq!(
                table.collect_lookups(&IntSet::all(), &mut ops_left),
                Err(MAX_OPS_EXCEEDED)
            );
        }
    }

    // A FeatureList whose `count` records all point at one Feature listing lookups `0..400`
    fn feature_list_with_shared_feature(count: u16) -> Vec<u8> {
        let mut buf = BeBuffer::new().push(count);
        for _ in 0..count {
            buf = buf.push(Tag::new(b"liga")).push(2 + 6 * count);
        }
        buf.extend([0u16, 400]).extend(0..400u16).to_vec()
    }

    #[test]
    fn feature_list_collect_lookups_is_bounded_by_table_size() {
        let bytes = feature_list_with_shared_feature(4);
        let list = FeatureList::read(FontData::new(&bytes)).unwrap();
        for features in [IntSet::all(), (0..4).collect()] {
            let mut ops_left = max_ops(bytes.len());
            let lookups = list.collect_lookups(&features, &mut ops_left).unwrap();
            assert!(lookups.iter().eq(0..400));
        }

        // 400 reads of an 804 byte Feature exceed the budget of a 3206 byte list
        let bytes = feature_list_with_shared_feature(400);
        let list = FeatureList::read(FontData::new(&bytes)).unwrap();
        for features in [IntSet::all(), (0..400).collect()] {
            let mut ops_left = max_ops(bytes.len());
            assert_eq!(
                list.collect_lookups(&features, &mut ops_left),
                Err(MAX_OPS_EXCEEDED)
            );
        }
    }

    // The budget comes from the whole GSUB table, as in HarfBuzz's sanitizer, not from the
    // bytes between the FeatureList and the end of the table.
    #[test]
    fn gsub_collect_lookups_is_bounded_by_the_whole_table() {
        // a GSUB header and `padding` bytes, then the 3206 byte FeatureList
        let gsub = |padding: u16| {
            let mut bytes = BeBuffer::new()
                .extend([1u16, 0, 0, 10 + padding, 0])
                .to_vec();
            bytes.resize(10 + usize::from(padding), 0);
            bytes.extend(feature_list_with_shared_feature(400));
            bytes
        };
        // 400 reads of the 804 byte Feature are within 64 times 5216 bytes
        let bytes = gsub(2000);
        let table = Gsub::read(FontData::new(&bytes)).unwrap();
        let lookups = table.collect_lookups(&IntSet::all()).unwrap();
        assert!(lookups.iter().eq(0..400));

        // but not within 64 times 3216 bytes
        let bytes = gsub(0);
        let table = Gsub::read(FontData::new(&bytes)).unwrap();
        assert_eq!(table.collect_lookups(&IntSet::all()), Err(MAX_OPS_EXCEEDED));
    }

    #[test]
    fn intersects_class_finds_all_classes_in_one_pass() {
        // ClassDefFormat1 & ClassDefFormat2 over glyphs 0..2n: the first n are
        // class 1, the next n have classes 2..=n+1, plus an explicit class-0
        // range in Format2 to verify class 0 in both branches of
        // `intersect_range_classes`.
        let n = 200u16;
        let format1 = BeBuffer::new()
            .extend([1u16, 0, 2 * n])
            .extend(std::iter::repeat_n(1u16, n as usize))
            .extend(2..n + 2);
        let mut format2 = BeBuffer::new().extend([2u16, n + 1, 0, n - 1, 1]);
        for i in 0..n {
            format2 = format2.extend([n + i, n + i, i + 2]);
        }

        // Large glyph set (walks ranges) and 1-glyph set (walks glyphs via get).
        let mut many_glyphs: IntSet<GlyphId> = (0..=2 * n as u32).map(GlyphId::new).collect();
        many_glyphs.remove(GlyphId::new(2 * n as u32 - 1));
        let single_glyph = IntSet::from([GlyphId::new(n as u32)]);

        for bytes in [&format1, &format2] {
            let class_def = ClassDef::read(FontData::new(bytes)).unwrap();
            for glyphs in [&many_glyphs, &single_glyph] {
                let mut cache = None;
                let mut records_read = 0;
                for class in 0..n + 4 {
                    let before = records_read;
                    assert_eq!(
                        intersects_class(&class_def, glyphs, class, &mut cache, &mut records_read),
                        class_def.intersects_class_glyphs(glyphs, class.into()),
                        "class {class}"
                    );
                    if class == 0 {
                        assert_eq!(records_read, class_def.record_count());
                    } else {
                        assert_eq!(records_read, before);
                    }
                }
            }
        }

        // Format2 with an explicit class-0 range queried by a 1-glyph set
        // (takes the `num_ranges > glyphs.len() * cost` branch).
        let mut explicit_zero = BeBuffer::new().extend([2u16, 51, 0, 0, 0]);
        for i in 1..=50u16 {
            explicit_zero = explicit_zero.extend([i, i, i]);
        }
        let class_def = ClassDef::read(FontData::new(&explicit_zero)).unwrap();
        let g0 = IntSet::from([GlyphId::new(0)]);
        assert!(class_def.intersect_classes(&g0).contains(0));
        assert_eq!(
            class_def.intersect_classes(&g0).contains(0),
            class_def.intersects_class_glyphs(&g0, 0)
        );
    }

    /// A GSUB lookup list with one SequenceContextFormat1 or 2 lookup over
    /// glyphs 0..n, whose n rule set offsets name one rule set of n rule
    /// offsets to one rule of n + 1 glyphs (format 1) or classes (format 2,
    /// glyph i being class i): 1, n - 1 times, then `last`.
    fn shared_rule_context_lookup_list(format: u16, n: u16, last: u16) -> Vec<u8> {
        let mut buf = BeBuffer::new().extend([1u16, 4, 5, 0, 1, 8]);
        if format == 1 {
            let coverage_offset = 6 + 2 * n;
            buf = buf.extend([1u16, coverage_offset, n]);
            for _ in 0..n {
                buf = buf.push(coverage_offset + 10);
            }
            buf = buf.extend([2u16, 1, 0, n - 1, 0]);
        } else {
            let coverage_offset = 8 + 2 * n;
            buf = buf.extend([2u16, coverage_offset, coverage_offset + 10, n]);
            for _ in 0..n {
                buf = buf.push(coverage_offset + 16 + 2 * n);
            }
            buf = buf
                .extend([2u16, 1, 0, n - 1, 0])
                .extend([1u16, 0, n])
                .extend(0..n);
        }
        buf = buf.push(n);
        for _ in 0..n {
            buf = buf.push(2 + 2 * n);
        }
        buf.extend([n + 1, 0])
            .extend(std::iter::repeat_n(1u16, n as usize - 1))
            .push(last)
            .to_vec()
    }

    #[test]
    fn lookup_closure_charges_shared_rules() {
        let closure = |format, n: u16, last| {
            let glyphs: IntSet<GlyphId> = (0..n as u32).map(GlyphId::new).collect();
            let bytes = shared_rule_context_lookup_list(format, n, last);
            let list = super::super::LookupList::read(FontData::new(&bytes));
            let list = SubstitutionLookupList::from(list.unwrap());
            let lookup_list = LayoutLookupList::Gsub(&list);
            let mut c = LookupClosureCtx::new(&glyphs, &lookup_list, max_ops(bytes.len()));
            let lookup = list.lookups().get(0).unwrap();
            let res = lookup.closure_lookups(&mut c, 0);
            (res, !c.inactive_lookups().contains(0))
        };
        for format in [1, 2] {
            // Checking 8 x 8 rules of 9 fits: the lookup is kept unless the
            // rule's last glyph or class isn't in the glyph set.
            assert_eq!(closure(format, 8, 1), (Ok(()), true), "format {format}");
            assert_eq!(closure(format, 8, 8), (Ok(()), false), "format {format}");
            // 200 x 200 rules of 201 exceed the budget, both when the rule
            // intersects (in the closure) and when it doesn't (in the
            // intersection check).
            assert_eq!(
                closure(format, 200, 1).0,
                Err(MAX_OPS_EXCEEDED),
                "format {format}"
            );
            assert_eq!(
                closure(format, 200, 200).0,
                Err(MAX_OPS_EXCEEDED),
                "format {format}"
            );
        }
    }

    /// A coverage table, class definition, or ContextFormat3 first coverage
    /// without a glyph of the set is still walked, so looking at it charges
    /// `ops_left`.
    #[test]
    fn coverage_and_classdef_walks_are_charged() {
        let glyphs: IntSet<GlyphId> = [GlyphId::new(9)].into_iter().collect();

        // Format1 coverage of glyphs 1 and 2 (record_count = 2, cost = 2)
        let coverage = CoverageTable::read(FontData::new(&[0, 1, 0, 2, 0, 1, 0, 2])).unwrap();
        let mut ops_left = 3;
        assert_eq!(
            coverage_intersects(&coverage, &glyphs, &mut ops_left),
            Ok(false)
        );
        assert_eq!(ops_left, 0);
        assert_eq!(
            coverage_intersects(&coverage, &glyphs, &mut ops_left),
            Err(MAX_OPS_EXCEEDED)
        );

        // ClassDefFormat1..=4: glyphs 1 and 2 in class 1
        let cd1_bytes = [0, 1, 0, 1, 0, 2, 0, 1, 0, 1];
        let cd2_bytes = [0, 2, 0, 1, 0, 1, 0, 2, 0, 1];
        let cd3_bytes = [0, 3, 0, 0, 1, 0, 0, 2, 0, 0, 1, 0, 0, 1];
        let cd4_bytes = [0, 4, 0, 0, 1, 0, 0, 1, 0, 0, 2, 0, 1];
        let hit_glyphs: IntSet<GlyphId> = [GlyphId::new(2)].into_iter().collect();
        for bytes in [
            &cd1_bytes[..],
            &cd2_bytes[..],
            &cd3_bytes[..],
            &cd4_bytes[..],
        ] {
            let classdef = ClassDef::read(FontData::new(bytes)).unwrap();
            let mut ops_left = classdef.record_count() + 1;
            assert_eq!(classdef.intersects(&glyphs, &mut ops_left), Ok(false));
            assert_eq!(ops_left, 0);
            assert_eq!(
                classdef.intersects(&glyphs, &mut ops_left),
                Err(MAX_OPS_EXCEEDED)
            );
            let mut ops_left = classdef.record_count() + 1;
            assert_eq!(classdef.intersects(&hit_glyphs, &mut ops_left), Ok(true));
            assert_eq!(ops_left, 0);
        }
        let cd1 = ClassDefFormat1::read(FontData::new(&cd1_bytes)).unwrap();
        let mut ops_left = 2;
        assert_eq!(
            cd1.intersects(&glyphs, &mut ops_left),
            Err(MAX_OPS_EXCEEDED)
        );
        let cd2 = ClassDefFormat2::read(FontData::new(&cd2_bytes)).unwrap();
        let mut ops_left = 1;
        assert_eq!(
            cd2.intersects(&glyphs, &mut ops_left),
            Err(MAX_OPS_EXCEEDED)
        );
        let cd3 = ClassDefFormat3::read(FontData::new(&cd3_bytes)).unwrap();
        let mut ops_left = 2;
        assert_eq!(
            cd3.intersects(&glyphs, &mut ops_left),
            Err(MAX_OPS_EXCEEDED)
        );
        let cd4 = ClassDefFormat4::read(FontData::new(&cd4_bytes)).unwrap();
        let mut ops_left = 1;
        assert_eq!(
            cd4.intersects(&glyphs, &mut ops_left),
            Err(MAX_OPS_EXCEEDED)
        );

        // ClassDefFormat4 binary-search path (num_ranges > glyph_set.len() * num_bits)
        let mut cd4_many = BeBuffer::new().push(4u16).push(Uint24::new(8));
        for i in 0u32..8 {
            cd4_many = cd4_many
                .push(GlyphId24::new(i * 10 + 1))
                .push(GlyphId24::new(i * 10 + 2))
                .push(if i == 0 { 0u16 } else { 1u16 });
        }
        let cd4_many = ClassDefFormat4::read(FontData::new(&cd4_many)).unwrap();
        let mut ops_left = 9;
        assert_eq!(
            cd4_many.intersects(&[GlyphId::new(1)].into_iter().collect(), &mut ops_left),
            Ok(false)
        );
        assert_eq!(ops_left, 0);
        let mut ops_left = 9;
        assert_eq!(
            cd4_many.intersects(&[GlyphId::new(72)].into_iter().collect(), &mut ops_left),
            Ok(true)
        );
        assert_eq!(ops_left, 0);

        // SequenceContextFormat3 with one unmatched coverage charges it
        let ctx3_bytes = BeBuffer::new()
            .extend([3u16, 1, 0, 8])
            .extend([1u16, 2, 1, 2]);
        let ctx3 = SequenceContextFormat3::read(FontData::new(&ctx3_bytes)).unwrap();
        let ctx3 = ContextFormat3::Plain(ctx3);
        let mut ops_left = 3;
        assert_eq!(ctx3.intersects(&glyphs, &mut ops_left), Ok(false));
        assert_eq!(ops_left, 0);
        assert_eq!(
            ctx3.intersects(&glyphs, &mut ops_left),
            Err(MAX_OPS_EXCEEDED)
        );
    }

    #[test]
    fn context_format2_skips_zero_rule_sets_and_charges_coverage_pages() {
        let build = |rule_set_offsets: &[u16]| {
            let cov_off = 8 + 2 * rule_set_offsets.len() as u16;
            let cd_off = cov_off + 10;
            BeBuffer::new()
                .extend([2u16, cov_off, cd_off, rule_set_offsets.len() as u16])
                .extend(rule_set_offsets.iter().copied())
                // CoverageFormat2: single range 0..=65535 (128 pages)
                .extend([2u16, 1, 0, u16::MAX, 0])
                // ClassDefFormat1: empty (all glyphs class 0)
                .extend([1u16, 0, 0])
                .to_vec()
        };

        let mut glyphs = IntSet::empty();
        glyphs.insert_range(GlyphId::new(0)..=GlyphId::new(u32::from(u16::MAX)));
        assert_eq!(glyphs.num_pages(), 128);

        let list = super::super::LookupList::read(FontData::new(&[0, 0])).unwrap();
        let list = SubstitutionLookupList::from(list);
        let lookup_list = LayoutLookupList::Gsub(&list);

        // Zero rule sets return before copying coverage pages.
        let empty = build(&[]);
        let table = SequenceContextFormat2::read(FontData::new(&empty)).unwrap();
        let ctx2 = ContextFormat2::Plain(table);
        let mut ops_left = crate::limits::MAX_OPS_MIN;
        assert_eq!(ctx2.intersects(&glyphs, &mut ops_left), Ok(false));
        assert!(crate::limits::MAX_OPS_MIN - ops_left < 16);

        let mut c = LookupClosureCtx::new(&glyphs, &lookup_list, crate::limits::MAX_OPS_MIN);
        assert_eq!(ctx2.closure_lookups(&mut c, 0), Ok(()));
        assert!(crate::limits::MAX_OPS_MIN - c.ops_left < 16);

        // Non-zero rule sets (even a single null rule set) charge 1 op per copied
        // page, fitting back-to-back intersects + closure_lookups for 128 pages
        // inside MAX_OPS_MIN.
        let bytes = build(&[0]);
        let table = SequenceContextFormat2::read(FontData::new(&bytes)).unwrap();
        let ctx2 = ContextFormat2::Plain(table);

        let mut ops_left = crate::limits::MAX_OPS_MIN;
        assert_eq!(ctx2.intersects(&glyphs, &mut ops_left), Ok(false));
        let spent = crate::limits::MAX_OPS_MIN - ops_left;
        assert!(
            (128..128 * 64).contains(&spent),
            "unexpected spent: {spent}"
        );

        let mut tight = 100;
        assert_eq!(ctx2.intersects(&glyphs, &mut tight), Err(MAX_OPS_EXCEEDED));

        let mut c = LookupClosureCtx::new(&glyphs, &lookup_list, crate::limits::MAX_OPS_MIN);
        assert_eq!(c.intersects(&ctx2), Ok(false));
        assert_eq!(ctx2.closure_lookups(&mut c, 0), Ok(()));
        let total_spent = crate::limits::MAX_OPS_MIN - c.ops_left;
        assert!(total_spent >= 256, "unexpected total_spent: {total_spent}");

        let mut c_tight = LookupClosureCtx::new(&glyphs, &lookup_list, 100);
        assert_eq!(ctx2.closure_lookups(&mut c_tight, 0), Err(MAX_OPS_EXCEEDED));
    }
}
