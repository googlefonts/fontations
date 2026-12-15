//! Computing the closure over a set of glyphs
//!
//! This means taking a set of glyphs and updating it to include any other glyphs
//! reachable from those glyphs via substitution, recursively.

/// Charges `$cost` records to the budget of the closure `$ctx`, and returns
/// from the closure of the current table once the budget is spent.
macro_rules! spend {
    ($ctx:expr, $cost:expr) => {
        if !spend_budget(&mut $ctx.budget, $cost as u64) {
            return Ok(());
        }
    };
}

mod extended;

#[cfg(test)]
mod contextual_tests;

use font_types::GlyphId;

use crate::{
    collections::{FastHashMap, IntSet},
    limits::{MAX_LOOKUP_SUBTABLES, MAX_OPS_EXCEEDED},
    tables::layout::{ExtensionLookup, Subtables},
    FontRead, ReadError, Tag,
};

use super::{
    AlternateSubstFormat1, ChainedSequenceContext, ClassDef, ExtensionSubstFormat1,
    ExtensionSubtable, Gsub, Ligature, LigatureSet, LigatureSubstFormat1, MultipleSubstFormat1,
    ReverseChainSingleSubstFormat1, SequenceContext, SingleSubst, SingleSubstFormat1,
    SingleSubstFormat2, SubstitutionLookup, SubstitutionLookupList, SubstitutionSubtables,
};

#[cfg(feature = "std")]
use crate::tables::layout::{
    ContextFormat1, ContextFormat2, ContextFormat3, Intersect, LayoutLookupList, LookupClosure,
    LookupClosureCtx, SeqCache,
};

#[cfg(feature = "std")]
use crate::tables::layout::{charge_records, coverage_intersects};

// we put ClosureCtx in its own module to enforce visibility rules;
// specifically we don't want cur_glyphs to be reachable directly
mod ctx {
    use types::GlyphId;

    use crate::{
        collections::{FastHashMap, IntSet},
        tables::gsub::{SubstitutionLookup, SubstitutionLookupList, SubstitutionSubtables},
    };

    use super::GlyphClosure as _;
    use super::ReadError;
    use crate::{limits::MAX_OPS_EXCEEDED, tables::layout::Intersect};

    #[cfg(feature = "std")]
    use crate::limits::{MAX_LAYOUT_CLOSURE_OPS, MAX_LOOKUP_VISIT_COUNT, MAX_RECURSION_DEPTH};

    /// The most [`IntSet`] pages (512 glyph ids each, 80 bytes with its page
    /// map entry) the closure keeps to remember which glyphs each lookup was
    /// visited with: about 20 MB, or 2048 lookups visited with 65536 glyphs
    /// each.
    ///
    /// Past this, visits are no longer remembered. That only costs repeated
    /// visits, which [`MAX_LOOKUP_VISIT_COUNT`] and [`MAX_LAYOUT_CLOSURE_OPS`]
    /// bound.
    pub(super) const MAX_DONE_LOOKUPS_PAGES: usize = 1 << 18;

    #[derive(Default)]
    struct DoneLookup {
        /// `self.glyphs.len()` when this entry was last reset.
        glyph_count: u64,
        /// Whether this lookup was visited with all glyphs currently in
        /// `self.glyphs` (recorded without copying `self.glyphs`).
        all_closure: bool,
        /// Extra glyphs visited beyond `self.glyphs` when `all_closure` is set
        /// (pending outputs from a revisited sequence index), or all visited
        /// glyphs when `all_closure` is false.
        glyphs: IntSet<GlyphId>,
    }

    /// Charges `cost` records to `budget`; false once the budget is spent.
    ///
    /// A function of the budget alone, so that it can be charged while other
    /// fields of the context are borrowed.
    pub(super) fn spend_budget(budget: &mut i64, cost: u64) -> bool {
        *budget = budget.saturating_sub(i64::try_from(cost).unwrap_or(i64::MAX));
        *budget >= 0
    }

    /// Pending substitution outputs collected during one closure pass.
    ///
    /// Glyph ids at or past `num_glyphs` are dropped on insert so they never
    /// allocate pages in the set. When the font may contain glyphs beyond 16
    /// bits (`num_glyphs` is `None` or `> 65536`), outputs are buffered and
    /// merged in sorted batches so wide glyph ids in font order cannot trigger
    /// quadratic page-map shifts in [`IntSet`]. Standard 16-bit fonts insert
    /// directly into `set` (at most 128 pages).
    pub(super) struct OutputGlyphs {
        set: IntSet<GlyphId>,
        // Stored as raw `u32` so sorting reuses `slice::sort_unstable::<u32>`.
        pending: Vec<u32>,
        num_glyphs: Option<u32>,
    }

    impl OutputGlyphs {
        const MIN_BATCH_LEN: usize = 1 << 16;

        fn new(num_glyphs: Option<u32>) -> Self {
            Self {
                set: IntSet::empty(),
                pending: Vec::new(),
                num_glyphs,
            }
        }

        #[inline]
        fn use_direct(&self) -> bool {
            self.num_glyphs.is_some_and(|n| n <= 65_536)
        }

        fn flush_threshold(&self) -> usize {
            Self::MIN_BATCH_LEN
                .max(self.set.num_pages().saturating_mul(4))
                .min(1 << 20)
        }

        /// Flushes any buffered outputs into `self.set`. Returns the page-scan
        /// cost (64 per 64-byte page) when merging into a non-empty `self.set`
        /// so callers forcing early flushes can charge it against the closure
        /// budget.
        fn flush_pending(&mut self) -> u64 {
            if self.pending.is_empty() {
                return 0;
            }
            self.pending.sort_unstable();
            if self.set.is_empty() {
                self.set.extend(self.pending.drain(..).map(GlyphId::new));
                0
            } else {
                let batch: IntSet<GlyphId> = self.pending.drain(..).map(GlyphId::new).collect();
                self.set.union(&batch);
                self.set.num_pages() as u64 * 64
            }
        }

        #[inline]
        pub(super) fn insert(&mut self, gid: GlyphId) {
            let raw = gid.to_u32();
            if self.num_glyphs.is_some_and(|n| raw >= n) {
                return;
            }
            if self.use_direct() {
                self.set.insert(gid);
            } else {
                self.push_pending(raw);
            }
        }

        #[cold]
        #[inline(never)]
        fn push_pending(&mut self, raw: u32) {
            self.pending.push(raw);
            if self.pending.len() >= self.flush_threshold() {
                self.flush_pending();
            }
        }

        pub(super) fn extend(&mut self, iter: impl IntoIterator<Item = GlyphId>) {
            let iter = iter.into_iter();
            if let Some(n) = self.num_glyphs {
                if n <= 65_536 {
                    self.set.extend(iter.filter(|g| g.to_u32() < n));
                    return;
                }
            }
            self.extend_pending(iter);
        }

        #[cold]
        #[inline(never)]
        fn extend_pending(&mut self, iter: impl Iterator<Item = GlyphId>) {
            let num_glyphs = self.num_glyphs;
            for gid in iter {
                let raw = gid.to_u32();
                if num_glyphs.is_some_and(|n| raw >= n) {
                    continue;
                }
                self.pending.push(raw);
                if self.pending.len() >= self.flush_threshold() {
                    self.flush_pending();
                }
            }
        }

        fn is_empty(&self) -> bool {
            self.set.is_empty() && self.pending.is_empty()
        }

        pub(super) fn as_set(&mut self) -> &IntSet<GlyphId> {
            self.flush_pending();
            &self.set
        }

        fn clear(&mut self) {
            self.set.clear();
            self.pending.clear();
        }
    }

    pub(super) struct ClosureCtx<'a> {
        /// the current closure glyphs. This is updated as we go.
        pub(super) glyphs: &'a mut IntSet<GlyphId>,
        pub(super) active_glyphs_stack: Vec<IntSet<GlyphId>>,
        pub(super) output: OutputGlyphs,
        lookup_count: u16,
        nesting_level_left: usize,
        done_lookups_glyphs: FastHashMap<u16, DoneLookup>,
        /// The number of pages held by the sets in `done_lookups_glyphs`.
        done_lookups_pages: usize,
        /// What is left of [`MAX_LAYOUT_CLOSURE_OPS`]; negative once it is spent.
        ///
        /// The visit count does not bound the work: a visit can walk many times
        /// the size of the table through shared offsets, and every glyph added
        /// to the closure makes all lookups visitable again. The tables charge
        /// what they walk here, and once the budget is spent the closure stops,
        /// as it does at the visit limit.
        /// ref: <https://github.com/harfbuzz/harfbuzz/blob/70df3ff27/src/hb-ot-layout-gsubgpos.hh#L97-L103>
        pub(super) budget: i64,
        /// What is left of what HarfBuzz's sanitizer may read of the table,
        /// for what it charges a lookup beyond the bytes of its subtables; see
        /// [`Self::spend_sanitize_ops`].
        sanitize_ops_left: usize,
        /// The lookups that the closure has entered.
        entered_lookups: IntSet<u16>,
        /// Whether the closure is in a lookup that it entered for the first
        /// time.
        first_entry: bool,
    }

    impl<'a> ClosureCtx<'a> {
        /// `max_ops` is what HarfBuzz's sanitizer may read of the table, which
        /// is [`max_ops`](crate::limits::max_ops) of its length.
        pub(super) fn new(
            glyphs: &'a mut IntSet<GlyphId>,
            num_glyphs: Option<u32>,
            max_ops: usize,
        ) -> Self {
            Self {
                glyphs,
                active_glyphs_stack: Vec::new(),
                output: OutputGlyphs::new(num_glyphs),
                lookup_count: 0,
                nesting_level_left: MAX_RECURSION_DEPTH,
                done_lookups_glyphs: Default::default(),
                done_lookups_pages: 0,
                budget: MAX_LAYOUT_CLOSURE_OPS,
                sanitize_ops_left: max_ops,
                entered_lookups: IntSet::empty(),
                first_entry: false,
            }
        }

        /// Records that the closure enters the lookup at `lookup_index`, and
        /// returns what to hand to [`Self::leave_lookup`].
        pub(super) fn enter_lookup(&mut self, lookup_index: u16) -> bool {
            let first_entry = self.entered_lookups.insert(lookup_index);
            std::mem::replace(&mut self.first_entry, first_entry)
        }

        /// Records that the closure is back in the lookup, if any, that it was
        /// in when [`Self::enter_lookup`] returned `outer`.
        pub(super) fn leave_lookup(&mut self, outer: bool) {
            self.first_entry = outer;
        }

        /// Charges `ops` that HarfBuzz's sanitizer charges a subtable beyond its
        /// bytes; false once the budget is spent, which stops the closure.
        ///
        /// The closure budget is the same for every table, so it lets a table of
        /// a few hundred bytes add millions of glyphs to the closure, each of
        /// which costs a subsetter far more than the closure did. HarfBuzz
        /// rejects such a table when it sanitizes it, before any closure runs,
        /// against a budget that grows with the table. The sanitizer charges a
        /// lookup once, so this charges only the first time the closure enters a
        /// lookup, and never more than the sanitizer does.
        pub(super) fn spend_sanitize_ops(&mut self, ops: usize) -> bool {
            if !self.first_entry {
                return true;
            }
            match self.sanitize_ops_left.checked_sub(ops) {
                Some(ops_left) => {
                    self.sanitize_ops_left = ops_left;
                    true
                }
                None => {
                    self.sanitize_ops_left = 0;
                    self.budget = -1;
                    false
                }
            }
        }

        pub(super) fn lookup_limit_exceed(&self) -> bool {
            self.lookup_count > MAX_LOOKUP_VISIT_COUNT || self.budget_exceeded()
        }

        pub(super) fn can_recurse(&self) -> bool {
            self.nesting_level_left > 0
        }

        pub(super) fn budget_exceeded(&self) -> bool {
            self.budget < 0
        }

        /// Whether `table` intersects the glyphs of the closure, charging the
        /// budget for what that reads. Nothing intersects once it is spent.
        pub(super) fn intersects(&mut self, table: &impl Intersect) -> Result<bool, ReadError> {
            let mut ops_left = usize::try_from(self.budget).unwrap_or_default();
            let intersects = table.intersects(self.glyphs, &mut ops_left);
            if intersects == Err(MAX_OPS_EXCEEDED) {
                self.budget = -1;
                return Ok(false);
            }
            self.budget = i64::try_from(ops_left).unwrap_or(i64::MAX);
            intersects
        }

        pub(super) fn parent_active_glyphs(&self) -> &IntSet<GlyphId> {
            if self.active_glyphs_stack.is_empty() {
                return &*self.glyphs;
            }

            self.active_glyphs_stack.last().unwrap()
        }

        pub(super) fn push_cur_active_glyphs(&mut self, glyphs: IntSet<GlyphId>) {
            self.active_glyphs_stack.push(glyphs)
        }

        pub(super) fn pop_cur_done_glyphs(&mut self) {
            self.active_glyphs_stack.pop();
        }

        /// Resolves `lookup`'s subtables, charging extension lookups for the
        /// offset scan `SubstitutionLookup::subtables` performs. Returns `None`
        /// once the budget is spent.
        pub(super) fn lookup_subtables<'b>(
            &mut self,
            lookup: &SubstitutionLookup<'b>,
        ) -> Result<Option<SubstitutionSubtables<'b>>, ReadError> {
            if let SubstitutionLookup::Extension(ext) = lookup {
                if !spend_budget(&mut self.budget, u64::from(ext.sub_table_count())) {
                    return Ok(None);
                }
            }
            lookup.subtables().map(Some)
        }

        #[allow(clippy::too_many_arguments)]
        pub(super) fn recurse(
            &mut self,
            lookup_list: &SubstitutionLookupList,
            lookup: &SubstitutionLookup,
            lookup_index: u16,
            glyphs: IntSet<GlyphId>,
            seen_seq_indices: &mut IntSet<u16>,
            seq_idx: u16,
            end_idx: u16,
        ) -> Result<(), ReadError> {
            if self.nesting_level_left == 0 {
                return Ok(());
            }

            self.nesting_level_left -= 1;
            self.push_cur_active_glyphs(glyphs);

            if !self.should_visit_lookup(lookup_index) {
                self.nesting_level_left += 1;
                self.pop_cur_done_glyphs();
                return Ok(());
            }

            let Some(subtables) = self.lookup_subtables(lookup)? else {
                self.nesting_level_left += 1;
                self.pop_cur_done_glyphs();
                return Ok(());
            };
            if subtables.may_have_non_1to1()? {
                seen_seq_indices.insert_range(seq_idx..=end_idx);
            }
            let outer = self.enter_lookup(lookup_index);
            let ret = subtables.closure_glyphs(self, lookup_list, lookup_index);
            self.leave_lookup(outer);
            ret?;

            self.nesting_level_left += 1;
            self.pop_cur_done_glyphs();

            Ok(())
        }

        pub(super) fn reset_lookup_visit_count(&mut self) {
            self.lookup_count = 0;
        }

        pub(super) fn should_visit_lookup(&mut self, lookup_index: u16) -> bool {
            if self.lookup_limit_exceed() {
                return false;
            }
            self.lookup_count += 1;
            !self.is_lookup_done(lookup_index)
        }

        // Return true if we have visited this lookup with current set of glyphs
        pub(super) fn is_lookup_done(&mut self, lookup_index: u16) -> bool {
            let entry = self.done_lookups_glyphs.entry(lookup_index).or_default();

            if entry.glyph_count != self.glyphs.len() {
                entry.glyph_count = self.glyphs.len();
                entry.all_closure = false;
                // Free the pages instead of keeping them for reuse.
                self.done_lookups_pages -= entry.glyphs.num_pages();
                entry.glyphs = IntSet::empty();
            }

            let Some(cur_active_glyphs) = self.active_glyphs_stack.last() else {
                // Top-level visit with all glyphs of `self.glyphs`: record
                // that without copying `self.glyphs`.
                let done = entry.all_closure || self.glyphs.is_subset(&entry.glyphs);
                if !entry.all_closure {
                    self.done_lookups_pages -= entry.glyphs.num_pages();
                    entry.glyphs = IntSet::empty();
                    entry.all_closure = true;
                }
                return done;
            };

            if entry.all_closure {
                // Active glyphs are drawn from `self.glyphs`, plus `self.output`
                // when a contextual rule revisits a sequence index before flush.
                if self.output.is_empty() || cur_active_glyphs.is_subset(self.glyphs) {
                    return true;
                }
                let flush_cost = self.output.flush_pending();
                if flush_cost > 0 && !spend_budget(&mut self.budget, flush_cost) {
                    return true;
                }
                let output = self.output.as_set();
                let mut extra = if !cur_active_glyphs.is_inverted()
                    && cur_active_glyphs.num_pages() < output.num_pages()
                {
                    cur_active_glyphs.clone()
                } else {
                    let mut extra = output.clone();
                    extra.intersect(cur_active_glyphs);
                    extra
                };
                extra.subtract(self.glyphs);
                if extra.is_subset(&entry.glyphs) {
                    return true;
                }
                let covered_pages = entry.glyphs.num_pages();
                if self.done_lookups_pages.saturating_add(extra.num_pages())
                    > MAX_DONE_LOOKUPS_PAGES
                {
                    return false;
                }
                entry.glyphs.union(&extra);
                self.done_lookups_pages =
                    self.done_lookups_pages - covered_pages + entry.glyphs.num_pages();
                return false;
            }

            if cur_active_glyphs.is_subset(&entry.glyphs) {
                return true;
            }

            let covered_pages = entry.glyphs.num_pages();
            if self
                .done_lookups_pages
                .saturating_add(cur_active_glyphs.num_pages())
                > MAX_DONE_LOOKUPS_PAGES
            {
                // Too much is remembered already; this visit isn't.
                return false;
            }
            entry.glyphs.union(cur_active_glyphs);
            self.done_lookups_pages =
                self.done_lookups_pages - covered_pages + entry.glyphs.num_pages();
            false
        }

        #[cfg(test)]
        pub(super) fn done_lookups_pages(&self) -> usize {
            self.done_lookups_pages
        }

        pub(super) fn glyphs(&self) -> &IntSet<GlyphId> {
            self.glyphs
        }

        pub(super) fn add(&mut self, gid: GlyphId) {
            self.output.insert(gid);
        }

        /// The active glyphs of a lookup record that revisits a sequence index
        /// of a rule: the glyphs of the closure and its pending outputs, so
        /// that the record sees what the records before it substituted. None
        /// once the budget is spent.
        ///
        /// A record is counted once, but each one that revisits an index
        /// copies the whole glyph set before it recurses, also into a lookup
        /// that is done or past the nesting limit. So it is charged what it
        /// copies, as in HarfBuzz.
        /// ref: <https://github.com/harfbuzz/harfbuzz/blob/86b216cc9/src/hb-ot-layout-gsubgpos.hh#L2533-L2549>
        pub(super) fn active_glyphs_with_output(&mut self) -> Option<IntSet<GlyphId>> {
            let flush_cost = self.output.flush_pending();
            let output = self.output.as_set();
            let cost = flush_cost
                .saturating_add(self.glyphs.len())
                .saturating_add(2 * output.len());
            if !spend_budget(&mut self.budget, cost) {
                return None;
            }
            let mut active_glyphs = self.glyphs.clone();
            active_glyphs.union(output);
            Some(active_glyphs)
        }

        pub(super) fn flush(&mut self) {
            let output = self.output.as_set();
            self.glyphs.union(output);
            self.output.clear();
            self.active_glyphs_stack.clear();
        }
    }
    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn pending_outputs_are_filtered_without_flushing() {
            let mut glyphs = [GlyphId::new(1)].into_iter().collect();
            let mut ctx = ClosureCtx::new(&mut glyphs, Some(22), usize::MAX);
            ctx.output.extend([GlyphId::new(2), GlyphId::new(30)]);
            // Out-of-font glyph 30 is filtered on insert; the global set is left untouched.
            assert_eq!(
                ctx.output
                    .as_set()
                    .iter()
                    .map(GlyphId::to_u32)
                    .collect::<Vec<_>>(),
                [2]
            );
            assert_eq!(
                ctx.glyphs().iter().map(GlyphId::to_u32).collect::<Vec<_>>(),
                [1]
            );
        }

        #[test]
        fn output_glyphs_filters_out_of_font_and_merges_descending_batches() {
            let mut out = OutputGlyphs::new(Some(100));
            // Out-of-font wide glyphs are dropped immediately without allocating pages.
            for page in (1..=1000u32).rev() {
                out.insert(GlyphId::new(page * 512));
            }
            assert!(out.is_empty());
            assert_eq!(out.as_set().num_pages(), 0);

            // Descending in-font wide glyphs across multiple flush boundaries merge cleanly.
            let mut wide = OutputGlyphs::new(None);
            let total = OutputGlyphs::MIN_BATCH_LEN + 100;
            wide.extend((0..total as u32).rev().map(|i| GlyphId::new(i * 4)));
            let set = wide.as_set();
            assert_eq!(set.len(), total as u64);
            assert_eq!(set.first(), Some(GlyphId::new(0)));
            assert_eq!(set.last(), Some(GlyphId::new((total as u32 - 1) * 4)));
        }

        #[test]
        fn early_output_flush_charges_page_scan_cost() {
            let mut glyphs = IntSet::from([GlyphId::new(1)]);
            let mut ctx = ClosureCtx::new(&mut glyphs, None, usize::MAX);
            assert!(!ctx.is_lookup_done(0));

            for page in 1..=4u32 {
                ctx.add(GlyphId::new(page * 512));
            }
            assert_eq!(ctx.output.flush_pending(), 0);
            assert_eq!(ctx.output.flush_pending(), 0);

            // active_glyphs_with_output charges flush_cost (64 per page) plus copy/union cost.
            ctx.add(GlyphId::new(5 * 512));
            let before = ctx.budget;
            let active = ctx.active_glyphs_with_output().unwrap();
            assert_eq!(active.len(), 6);
            assert_eq!(before - ctx.budget, 5 * 64 + 1 + 2 * 5);

            ctx.add(GlyphId::new(6 * 512));
            ctx.budget = 100;
            assert!(ctx.active_glyphs_with_output().is_none());
            assert!(ctx.budget_exceeded());

            // is_lookup_done charges flush_cost (64 per page) on forced early flush.
            ctx.budget = MAX_LAYOUT_CLOSURE_OPS;
            ctx.add(GlyphId::new(7 * 512));
            ctx.push_cur_active_glyphs(IntSet::from([GlyphId::new(7 * 512)]));
            let before = ctx.budget;
            assert!(!ctx.is_lookup_done(0));
            assert_eq!(before - ctx.budget, 7 * 64);
            ctx.pop_cur_done_glyphs();

            ctx.budget = 100;
            ctx.add(GlyphId::new(8 * 512));
            ctx.push_cur_active_glyphs(IntSet::from([GlyphId::new(8 * 512)]));
            assert!(ctx.is_lookup_done(0));
            assert!(ctx.budget_exceeded());
            ctx.pop_cur_done_glyphs();
        }
    }
}

use ctx::{spend_budget, ClosureCtx};

/// A trait for tables which participate in closure
trait GlyphClosure {
    /// Update the set of glyphs with any glyphs reachable via substitution.
    fn closure_glyphs(
        &self,
        ctx: &mut ClosureCtx,
        lookup_list: &SubstitutionLookupList,
        lookup_index: u16,
    ) -> Result<(), ReadError>;

    fn may_have_non_1to1(&self) -> Result<bool, ReadError> {
        Ok(false)
    }
}

// Match HarfBuzz's allowance for script shaping stages.
const CLOSURE_MAX_STAGES: u8 = 16;
impl Gsub<'_> {
    /// Return the set of glyphs reachable from the input set via any substitution.
    /// ref: <https://github.com/harfbuzz/harfbuzz/blob/8d517f7e43f648cb804c46c47ae8009330fe4a47/src/hb-ot-layout.cc#L1616>
    ///
    /// Every glyph id produced by a substitution is added, even if it is not a
    /// glyph in the font. Use [`Self::closure_glyphs_with_num_glyphs`] to drop
    /// those, as harfbuzz does.
    ///
    /// The closure may walk at most [`MAX_LAYOUT_CLOSURE_OPS`] records. Beyond
    /// that it stops, as it does in harfbuzz, and returns [`MAX_OPS_EXCEEDED`];
    /// `glyphs` then holds the glyphs that were reached so far.
    ///
    /// [`MAX_LAYOUT_CLOSURE_OPS`]: crate::limits::MAX_LAYOUT_CLOSURE_OPS
    pub fn closure_glyphs(
        &self,
        lookups: &IntSet<u16>,
        glyphs: &mut IntSet<GlyphId>,
    ) -> Result<(), ReadError> {
        self.closure_glyphs_impl(lookups, glyphs, None)
    }

    /// Like [`Self::closure_glyphs`], but for a font with `num_glyphs` glyphs.
    ///
    /// Glyph ids at or past `num_glyphs` produced by a substitution are dropped
    /// before they join the closure, so they are never added to `glyphs` and
    /// can't make other lookups reachable. This matches harfbuzz.
    pub fn closure_glyphs_with_num_glyphs(
        &self,
        lookups: &IntSet<u16>,
        glyphs: &mut IntSet<GlyphId>,
        num_glyphs: u32,
    ) -> Result<(), ReadError> {
        self.closure_glyphs_impl(lookups, glyphs, Some(num_glyphs))
    }

    fn closure_glyphs_impl(
        &self,
        lookups: &IntSet<u16>,
        glyphs: &mut IntSet<GlyphId>,
        num_glyphs: Option<u32>,
    ) -> Result<(), ReadError> {
        if self.selected_lookup_list_offset()?.is_null() {
            return Ok(());
        }
        let lookup_list = self.lookup_list()?;
        let num_lookups = lookup_list.lookup_count();
        let lookup_offsets = lookup_list.lookups();

        // What HarfBuzz's sanitizer may read of the table.
        let max_ops = crate::limits::max_ops(self.offset_data().len());
        let mut ctx = ClosureCtx::new(glyphs, num_glyphs, max_ops);
        let mut iteration_count = 0;
        let mut glyphs_length;
        // Any number of offsets can lead to one lookup or subtable, so the
        // lookups that the closure starts from may have as many subtables as
        // HarfBuzz's sanitizer accepts in all the lookups of a table.
        let mut subtables_left = MAX_LOOKUP_SUBTABLES - 1;
        let mut visit_subtables = |lookup: &SubstitutionLookup, iteration_count: u8| {
            if iteration_count != 0 {
                return Ok(());
            }
            let subtable_count = lookup.of_unit_type().sub_table_count();
            charge_records(&mut subtables_left, usize::from(subtable_count))
        };
        loop {
            ctx.reset_lookup_visit_count();
            glyphs_length = ctx.glyphs().len();

            if lookups.is_inverted() {
                for i in 0..num_lookups {
                    if !lookups.contains(i) {
                        continue;
                    }
                    let lookup = match lookup_offsets.get(i as usize) {
                        Err(ReadError::NullOffset) => continue,
                        other => other,
                    }?;
                    visit_subtables(&lookup, iteration_count)?;
                    lookup.closure_glyphs(&mut ctx, &lookup_list, i)?;
                    ctx.flush();
                }
            } else {
                for i in lookups.iter() {
                    let lookup = match lookup_offsets.get(i as usize) {
                        Err(ReadError::NullOffset) | Err(ReadError::InvalidCollectionIndex(_)) => {
                            continue
                        }
                        other => other,
                    }?;
                    visit_subtables(&lookup, iteration_count)?;
                    lookup.closure_glyphs(&mut ctx, &lookup_list, i)?;
                    ctx.flush();
                }
            }
            if iteration_count > CLOSURE_MAX_STAGES
                || glyphs_length == ctx.glyphs().len()
                || ctx.budget_exceeded()
            {
                break;
            }
            iteration_count += 1;
        }
        if ctx.budget_exceeded() {
            return Err(MAX_OPS_EXCEEDED);
        }
        Ok(())
    }

    /// Return a set of lookups referenced by the specified features
    ///
    /// Pass `&IntSet::all()` to get the lookups referenced by all features.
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

    /// Update the set of lookup indices with all lookups reachable from specified glyph set and lookup_indices.
    ///
    /// The closure may read as much of the lookups as HarfBuzz's sanitizer may
    /// read of the whole table, and visit as many subtables. Beyond that it
    /// returns [`MAX_OPS_EXCEEDED`].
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

//ref: <https://github.com/harfbuzz/harfbuzz/blob/8d517f7e43f648cb804c46c47ae8009330fe4a47/src/OT/Layout/GSUB/SubstLookup.hh#L50>
impl GlyphClosure for SubstitutionLookup<'_> {
    fn closure_glyphs(
        &self,
        ctx: &mut ClosureCtx,
        lookup_list: &SubstitutionLookupList,
        lookup_index: u16,
    ) -> Result<(), ReadError> {
        if !ctx.should_visit_lookup(lookup_index) {
            return Ok(());
        }
        let Some(subtables) = ctx.lookup_subtables(self)? else {
            return Ok(());
        };
        let outer = ctx.enter_lookup(lookup_index);
        let ret = subtables.closure_glyphs(ctx, lookup_list, lookup_index);
        ctx.leave_lookup(outer);
        ret
    }

    fn may_have_non_1to1(&self) -> Result<bool, ReadError> {
        self.subtables()?.may_have_non_1to1()
    }
}

impl GlyphClosure for SubstitutionSubtables<'_> {
    fn closure_glyphs(
        &self,
        ctx: &mut ClosureCtx,
        lookup_list: &SubstitutionLookupList,
        lookup_index: u16,
    ) -> Result<(), ReadError> {
        match self {
            SubstitutionSubtables::Single(tables) => {
                tables.closure_glyphs(ctx, lookup_list, lookup_index)
            }
            SubstitutionSubtables::Multiple(tables) => {
                tables.closure_glyphs(ctx, lookup_list, lookup_index)
            }
            SubstitutionSubtables::Alternate(tables) => {
                tables.closure_glyphs(ctx, lookup_list, lookup_index)
            }
            SubstitutionSubtables::Ligature(tables) => {
                tables.closure_glyphs(ctx, lookup_list, lookup_index)
            }
            SubstitutionSubtables::Reverse(tables) => {
                tables.closure_glyphs(ctx, lookup_list, lookup_index)
            }
            SubstitutionSubtables::Contextual(tables) => {
                tables.closure_glyphs(ctx, lookup_list, lookup_index)
            }
            SubstitutionSubtables::ChainContextual(tables) => {
                tables.closure_glyphs(ctx, lookup_list, lookup_index)
            }
            SubstitutionSubtables::EmptyExtension => Ok(()),
        }
    }

    fn may_have_non_1to1(&self) -> Result<bool, ReadError> {
        match self {
            SubstitutionSubtables::Single(_) => Ok(false),
            SubstitutionSubtables::Multiple(_) => Ok(true),
            SubstitutionSubtables::Alternate(_) => Ok(false),
            SubstitutionSubtables::Ligature(_) => Ok(true),
            SubstitutionSubtables::Reverse(_) => Ok(false),
            SubstitutionSubtables::Contextual(_) => Ok(true),
            SubstitutionSubtables::ChainContextual(_) => Ok(true),
            SubstitutionSubtables::EmptyExtension => Ok(false),
        }
    }
}

impl<'a, T: FontRead<'a, Args = ()> + GlyphClosure + 'a, Ext: ExtensionLookup<'a, T> + 'a>
    GlyphClosure for Subtables<'a, T, Ext>
{
    fn closure_glyphs(
        &self,
        ctx: &mut ClosureCtx,
        lookup_list: &SubstitutionLookupList,
        lookup_index: u16,
    ) -> Result<(), ReadError> {
        for t in self.iter() {
            // Every visit of a subtable is charged, and the subtable charges
            // the records of its coverage table, which it walks at least once.
            // A null subtable is charged before it is skipped: its offset was
            // read, and so was the extension subtable if it is behind one.
            // ref: <https://github.com/harfbuzz/harfbuzz/blob/70df3ff27/src/hb-ot-layout-gsubgpos.hh#L73-L79>
            spend!(ctx, 1);
            let t = match t {
                Err(ReadError::NullOffset) => continue,
                other => other,
            }?;
            t.closure_glyphs(ctx, lookup_list, lookup_index)?;
        }
        Ok(())
    }
}

impl GlyphClosure for SingleSubst<'_> {
    fn closure_glyphs(
        &self,
        ctx: &mut ClosureCtx,
        lookup_list: &SubstitutionLookupList,
        lookup_index: u16,
    ) -> Result<(), ReadError> {
        match self {
            SingleSubst::Format1(t) => t.closure_glyphs(ctx, lookup_list, lookup_index),
            SingleSubst::Format2(t) => t.closure_glyphs(ctx, lookup_list, lookup_index),
            SingleSubst::Format3(t) => t.closure_glyphs(ctx, lookup_list, lookup_index),
            SingleSubst::Format4(t) => t.closure_glyphs(ctx, lookup_list, lookup_index),
        }
    }
}

// ref: <https://github.com/harfbuzz/harfbuzz/blob/8d517f7e43f648cb804c46c47ae8009330fe4a47/src/OT/Layout/GSUB/SingleSubstFormat1.hh#L48>
impl GlyphClosure for SingleSubstFormat1<'_> {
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
        let num_glyphs = coverage.population();
        // A range is intersected glyph by glyph, whatever its size in bytes.
        // HarfBuzz's sanitizer charges the table for half of them before any
        // closure runs, so each visit is charged the same here.
        // ref: <https://github.com/harfbuzz/harfbuzz/blob/136b04439/src/OT/Layout/GSUB/SingleSubstFormat1.hh#L126>
        spend!(ctx, coverage.record_count() + num_glyphs / 2);
        // The sanitizer's own charge, against its own budget.
        if !ctx.spend_sanitize_ops(num_glyphs / 2) {
            return Ok(());
        }
        let mask = u16::MAX;
        // ref: <https://github.com/harfbuzz/harfbuzz/blob/fbf5b2aa035d6cd9b796d74252045e2b7156ad02/src/OT/Layout/GSUB/SingleSubstFormat1.hh#L55>
        if num_glyphs >= mask as usize {
            return Ok(());
        }

        let intersection = coverage.intersect_set(ctx.parent_active_glyphs());
        if intersection.is_empty() {
            return Ok(());
        }

        // help fuzzer
        // ref: <https://github.com/harfbuzz/harfbuzz/blob/fbf5b2aa035d6cd9b796d74252045e2b7156ad02/src/OT/Layout/GSUB/SingleSubstFormat1.hh#L61>
        let d = self.delta_glyph_id() as i32;
        let mask = mask as i32;
        let min_before = intersection.first().unwrap().to_u32() as i32;
        let max_before = intersection.last().unwrap().to_u32() as i32;
        let min_after = (min_before + d) & mask;
        let max_after = (max_before + d) & mask;

        if intersection.len() == (max_before - min_before + 1) as u64
            && ((min_before <= min_after && min_after <= max_before)
                || (min_before <= max_after && max_after <= max_before))
        {
            return Ok(());
        }

        spend!(ctx, intersection.len());
        for g in intersection.iter() {
            let new_g = (g.to_u32() as i32 + d) & mask;
            ctx.add(GlyphId::from(new_g as u32));
        }
        Ok(())
    }
}

impl GlyphClosure for SingleSubstFormat2<'_> {
    fn closure_glyphs(
        &self,
        ctx: &mut ClosureCtx,
        _lookup_list: &SubstitutionLookupList,
        _lookup_index: u16,
    ) -> Result<(), ReadError> {
        if self.coverage_offset().is_null() || self.glyph_count() == 0 {
            return Ok(());
        }
        let coverage = self.coverage()?;
        spend!(ctx, coverage.record_count());
        let glyph_set = if let Some(glyph_set) = ctx.active_glyphs_stack.last() {
            glyph_set
        } else {
            &*ctx.glyphs
        };
        let subs_glyphs = self.substitute_glyph_ids();

        if self.glyph_count() as u64 > glyph_set.len() * coverage.cost() as u64 {
            spend!(ctx, glyph_set.len());
            ctx.output.extend(
                glyph_set
                    .iter()
                    .filter_map(|g| coverage.get(g))
                    .filter_map(|idx| {
                        subs_glyphs
                            .get(idx as usize)
                            .map(|new_g| GlyphId::from(new_g.get()))
                    }),
            );
        } else {
            spend!(ctx, subs_glyphs.len());
            ctx.output.extend(
                coverage
                    .iter()
                    .zip(subs_glyphs)
                    .filter(|&(g, _)| glyph_set.contains(g))
                    .map(|(_, &new_g)| GlyphId::from(new_g.get())),
            );
        }
        Ok(())
    }
}

impl GlyphClosure for MultipleSubstFormat1<'_> {
    fn closure_glyphs(
        &self,
        ctx: &mut ClosureCtx,
        _lookup_list: &SubstitutionLookupList,
        _lookup_index: u16,
    ) -> Result<(), ReadError> {
        if self.coverage_offset().is_null() || self.sequence_count() == 0 {
            return Ok(());
        }
        let coverage = self.coverage()?;
        spend!(ctx, coverage.record_count());
        let glyph_set = if let Some(glyph_set) = ctx.active_glyphs_stack.last() {
            glyph_set
        } else {
            &*ctx.glyphs
        };
        let sequences = self.sequences();
        // Each sequence that is reached is charged its glyphs.
        let budget = &mut ctx.budget;

        if self.sequence_count() as u64 > glyph_set.len() * coverage.cost() as u64 {
            if !spend_budget(budget, glyph_set.len()) {
                return Ok(());
            }
            ctx.output.extend(
                glyph_set
                    .iter()
                    .filter_map(|g| coverage.get(g))
                    .filter_map(|idx| sequences.get(idx as usize).ok())
                    .take_while(|seq| spend_budget(budget, seq.substitute_glyph_ids().len() as u64))
                    .flat_map(|seq| {
                        seq.substitute_glyph_ids()
                            .iter()
                            .map(|new_g| GlyphId::from(new_g.get()))
                    }),
            );
        } else {
            if !spend_budget(budget, self.sequence_count() as u64) {
                return Ok(());
            }
            ctx.output.extend(
                coverage
                    .iter()
                    .zip(sequences.iter_as_nullable())
                    .filter_map(|(g, seq)| {
                        glyph_set
                            .contains(g)
                            .then(|| seq.transpose().ok().flatten())
                            .flatten()
                    })
                    .take_while(|seq| spend_budget(budget, seq.substitute_glyph_ids().len() as u64))
                    .flat_map(|seq| {
                        seq.substitute_glyph_ids()
                            .iter()
                            .map(|new_g| GlyphId::from(new_g.get()))
                    }),
            );
        }
        Ok(())
    }
}

impl GlyphClosure for AlternateSubstFormat1<'_> {
    fn closure_glyphs(
        &self,
        ctx: &mut ClosureCtx,
        _lookup_list: &SubstitutionLookupList,
        _lookup_index: u16,
    ) -> Result<(), ReadError> {
        if self.coverage_offset().is_null() || self.alternate_set_count() == 0 {
            return Ok(());
        }
        let coverage = self.coverage()?;
        spend!(ctx, coverage.record_count());
        let glyph_set = if let Some(glyph_set) = ctx.active_glyphs_stack.last() {
            glyph_set
        } else {
            &*ctx.glyphs
        };
        let alts = self.alternate_sets();
        // Each alternate set that is reached is charged its glyphs.
        let budget = &mut ctx.budget;
        if self.alternate_set_count() as u64 > glyph_set.len() * coverage.cost() as u64 {
            if !spend_budget(budget, glyph_set.len()) {
                return Ok(());
            }
            ctx.output.extend(
                glyph_set
                    .iter()
                    .filter_map(|g| coverage.get(g))
                    .filter_map(|idx| alts.get(idx as usize).ok())
                    .take_while(|alt_set| {
                        spend_budget(budget, alt_set.alternate_glyph_ids().len() as u64)
                    })
                    .flat_map(|alt_set| {
                        alt_set
                            .alternate_glyph_ids()
                            .iter()
                            .map(|new_g| GlyphId::from(new_g.get()))
                    }),
            );
        } else {
            if !spend_budget(budget, self.alternate_set_count() as u64) {
                return Ok(());
            }
            ctx.output.extend(
                coverage
                    .iter()
                    .zip(alts.iter_as_nullable())
                    .filter_map(|(g, alt_set)| {
                        glyph_set
                            .contains(g)
                            .then(|| alt_set.transpose().ok().flatten())
                            .flatten()
                    })
                    .take_while(|alt_set| {
                        spend_budget(budget, alt_set.alternate_glyph_ids().len() as u64)
                    })
                    .flat_map(|alt_set| {
                        alt_set
                            .alternate_glyph_ids()
                            .iter()
                            .map(|new_g| GlyphId::from(new_g.get()))
                    }),
            );
        }
        Ok(())
    }
}

impl GlyphClosure for LigatureSubstFormat1<'_> {
    fn closure_glyphs(
        &self,
        ctx: &mut ClosureCtx,
        _lookup_list: &SubstitutionLookupList,
        _lookup_index: u16,
    ) -> Result<(), ReadError> {
        if self.coverage_offset().is_null() || self.ligature_set_count() == 0 {
            return Ok(());
        }
        let coverage = self.coverage()?;
        spend!(ctx, coverage.record_count());
        let ligs = self.ligature_sets();
        let glyph_set = if let Some(glyph_set) = ctx.active_glyphs_stack.last() {
            glyph_set
        } else {
            &*ctx.glyphs
        };

        // A ligature reads nothing through offsets, so `intersects` has nothing to
        // charge.
        let mut unlimited = usize::MAX;
        // Each ligature set that is reached is charged its ligatures, and each
        // of those its components.
        // Only the first ligature_set_count coverage indices have a set.
        let set_count = ligs.len();
        if set_count as u64 > glyph_set.len() {
            spend!(ctx, glyph_set.len());
            for idx in glyph_set
                .iter()
                .filter_map(|g| coverage.get(g))
                .map(|idx| idx as usize)
                .filter(|&idx| idx < set_count)
            {
                let lig_set = match ligs.get(idx) {
                    Err(ReadError::NullOffset) => continue,
                    other => other,
                }?;
                spend!(ctx, lig_set.ligatures().len());
                for lig in lig_set.ligatures().iter_as_nullable() {
                    let Some(lig) = lig.transpose()? else {
                        continue;
                    };
                    spend!(ctx, lig.component_count());
                    if lig.intersects(ctx.glyphs(), &mut unlimited)? {
                        ctx.output.insert(GlyphId::from(lig.ligature_glyph()));
                    }
                }
            }
        } else {
            spend!(ctx, set_count);
            for idx in coverage
                .iter()
                .take(set_count)
                .enumerate()
                .filter(|&(_idx, g)| glyph_set.contains(g))
                .map(|(idx, _)| idx)
            {
                let lig_set = match ligs.get(idx) {
                    Err(ReadError::NullOffset) => continue,
                    other => other,
                }?;
                spend!(ctx, lig_set.ligatures().len());
                for lig in lig_set.ligatures().iter_as_nullable() {
                    let Some(lig) = lig.transpose()? else {
                        continue;
                    };
                    spend!(ctx, lig.component_count());
                    if lig.intersects(ctx.glyphs(), &mut unlimited)? {
                        ctx.output.insert(GlyphId::from(lig.ligature_glyph()));
                    }
                }
            }
        }
        Ok(())
    }
}

impl GlyphClosure for ReverseChainSingleSubstFormat1<'_> {
    fn closure_glyphs(
        &self,
        ctx: &mut ClosureCtx,
        _lookup_list: &SubstitutionLookupList,
        _lookup_index: u16,
    ) -> Result<(), ReadError> {
        // The backtrack and lookahead coverages are charged as they are looked
        // at, which is all of them only if the subtable intersects the glyphs.
        if !ctx.intersects(self)? {
            return Ok(());
        }

        let coverage = self.coverage()?;
        spend!(
            ctx,
            coverage.record_count() + self.substitute_glyph_ids().len()
        );
        let sub_glyphs = self.substitute_glyph_ids();
        let glyph_set = if let Some(glyph_set) = ctx.active_glyphs_stack.last() {
            glyph_set
        } else {
            &*ctx.glyphs
        };

        if self.glyph_count() as u64 > glyph_set.len() {
            for i in glyph_set
                .iter()
                .filter_map(|g| coverage.get(g))
                .map(|idx| idx as usize)
            {
                let Some(g) = sub_glyphs.get(i) else {
                    continue;
                };
                ctx.output.insert(GlyphId::from(g.get()));
            }
        } else {
            // Only the first glyph_count coverage indices have a substitute.
            ctx.output.extend(
                coverage
                    .iter()
                    .zip(sub_glyphs)
                    .filter(|&(g, _)| glyph_set.contains(g))
                    .map(|(_, &g)| GlyphId::from(g.get())),
            );
        }

        Ok(())
    }
}

impl GlyphClosure for SequenceContext<'_> {
    fn closure_glyphs(
        &self,
        ctx: &mut ClosureCtx,
        lookup_list: &SubstitutionLookupList,
        lookup_index: u16,
    ) -> Result<(), ReadError> {
        match self {
            Self::Format1(table) => {
                ContextFormat1::Plain(table.clone()).closure_glyphs(ctx, lookup_list, lookup_index)
            }
            Self::Format2(table) => {
                ContextFormat2::Plain(table.clone()).closure_glyphs(ctx, lookup_list, lookup_index)
            }
            Self::Format5(table) => ContextFormat2::PlainWide(table.clone()).closure_glyphs(
                ctx,
                lookup_list,
                lookup_index,
            ),
            Self::Format3(table) => {
                ContextFormat3::Plain(table.clone()).closure_glyphs(ctx, lookup_list, lookup_index)
            }
            Self::Format4(table) => ContextFormat1::PlainWide(table.clone()).closure_glyphs(
                ctx,
                lookup_list,
                lookup_index,
            ),
            Self::Format6(table) => ContextFormat3::PlainWide(table.clone()).closure_glyphs(
                ctx,
                lookup_list,
                lookup_index,
            ),
        }
    }
}

impl GlyphClosure for ChainedSequenceContext<'_> {
    fn closure_glyphs(
        &self,
        ctx: &mut ClosureCtx,
        lookup_list: &SubstitutionLookupList,
        lookup_index: u16,
    ) -> Result<(), ReadError> {
        match self {
            Self::Format1(table) => {
                ContextFormat1::Chain(table.clone()).closure_glyphs(ctx, lookup_list, lookup_index)
            }
            Self::Format2(table) => {
                ContextFormat2::Chain(table.clone()).closure_glyphs(ctx, lookup_list, lookup_index)
            }
            Self::Format5(table) => ContextFormat2::ChainWide(table.clone()).closure_glyphs(
                ctx,
                lookup_list,
                lookup_index,
            ),
            Self::Format3(table) => {
                ContextFormat3::Chain(table.clone()).closure_glyphs(ctx, lookup_list, lookup_index)
            }
            Self::Format4(table) => ContextFormat1::ChainWide(table.clone()).closure_glyphs(
                ctx,
                lookup_list,
                lookup_index,
            ),
        }
    }
}

//https://github.com/fonttools/fonttools/blob/a6f59a4f8/Lib/fontTools/subset/__init__.py#L1182
impl GlyphClosure for ContextFormat1<'_> {
    fn closure_glyphs(
        &self,
        ctx: &mut ClosureCtx,
        lookup_list: &SubstitutionLookupList,
        _lookup_index: u16,
    ) -> Result<(), ReadError> {
        let Some(coverage) = self.coverage().transpose()? else {
            return Ok(());
        };
        spend!(ctx, coverage.record_count() + self.rule_set_count());

        let lookups = lookup_list.lookups();
        let mut seen_sequence_indices = IntSet::new();
        // A rule reads nothing through offsets, so `intersects` has nothing to
        // charge.
        let mut unlimited = usize::MAX;
        for (gid, rule_set) in coverage
            .iter()
            .zip(self.rule_sets())
            .filter_map(|(g, rule_set)| rule_set.map(|rs| (g, rs)))
        {
            if !ctx.parent_active_glyphs().contains(gid) {
                continue;
            }
            if ctx.lookup_limit_exceed() {
                return Ok(());
            }

            // Each rule set that is reached is charged its rules, and each of
            // those its glyphs and lookup records.
            let rule_set = rule_set?;
            spend!(ctx, rule_set.rule_count());
            for rule in rule_set.rules() {
                if ctx.lookup_limit_exceed() {
                    return Ok(());
                }
                let Some(rule) = rule.transpose()? else {
                    continue;
                };
                spend!(ctx, rule.record_count());
                if !rule.intersects(ctx.glyphs(), &mut unlimited)? {
                    continue;
                }

                let input_count = rule.input_count();
                // python calls this 'chaos'. Basically: if there are multiple
                // lookups applied at a single position they can interact, and
                // we can no longer trivially determine the state of the context
                // at that point. In this case we give up, and assume that the
                // second lookup is reachable by all glyphs.
                seen_sequence_indices.clear();

                for lookup_record in rule.lookup_records() {
                    if ctx.lookup_limit_exceed() || !ctx.can_recurse() {
                        break;
                    }
                    let lookup_index = lookup_record.lookup_list_index();
                    let lookup = match lookups.get(lookup_index as usize) {
                        Err(ReadError::NullOffset) | Err(ReadError::InvalidCollectionIndex(_)) => {
                            continue
                        }
                        other => other,
                    }?;

                    let sequence_idx = lookup_record.sequence_index();
                    if sequence_idx as usize >= input_count {
                        continue;
                    }

                    let active_glyphs = if !seen_sequence_indices.insert(sequence_idx) {
                        let Some(active_glyphs) = ctx.active_glyphs_with_output() else {
                            return Ok(());
                        };
                        active_glyphs
                    } else if sequence_idx == 0 {
                        IntSet::from([gid])
                    } else {
                        let Some(g) = rule.input_glyph(sequence_idx as usize - 1) else {
                            continue;
                        };
                        IntSet::from([g])
                    };

                    ctx.recurse(
                        lookup_list,
                        &lookup,
                        lookup_index,
                        active_glyphs,
                        &mut seen_sequence_indices,
                        sequence_idx,
                        input_count as u16,
                    )?;
                }
            }
        }
        Ok(())
    }
}

/// The glyphs of one glyph set in the classes of one class def.
///
/// Finding the glyphs of a class is a pass over the glyph set or the class
/// def, and a rule may have a lookup record at thousands of positions of
/// distinct classes, which would make the closure of a subtable quadratic in
/// the size of the font. So once a few classes are looked up, the glyphs of
/// all classes are found in one pass.
#[derive(Default)]
struct ClassGlyphsCache {
    classes: FastHashMap<u32, IntSet<GlyphId>>,
    all_classes: bool,
    passes: usize,
}

impl ClassGlyphsCache {
    /// The number of classes looked up one at a time before finding all.
    const MAX_CLASS_PASSES: usize = 16;

    /// Returns the glyphs of `glyphs` in `class` of `class_def`; `glyphs` and
    /// `class_def` must be the same at every call.
    fn get(
        &mut self,
        class_def: &ClassDef,
        glyphs: &IntSet<GlyphId>,
        class: u32,
    ) -> IntSet<GlyphId> {
        if let Some(cached_set) = self.classes.get(&class) {
            return cached_set.clone();
        }
        if self.all_classes {
            return IntSet::empty();
        }
        if self.classes.len() < Self::MAX_CLASS_PASSES {
            let out = class_def.intersected_class_glyphs(glyphs, class);
            self.classes.insert(class, out.clone());
            self.passes += 1;
            return out;
        }
        self.classes = class_def.glyphs_by_class(glyphs);
        self.all_classes = true;
        self.passes += 1;
        self.classes.get(&class).cloned().unwrap_or_default()
    }

    fn passes(&self) -> usize {
        self.passes
    }
}

//https://github.com/fonttools/fonttools/blob/a6f59a4f87a0111/Lib/fontTools/subset/__init__.py#L1215
impl GlyphClosure for ContextFormat2<'_> {
    fn closure_glyphs(
        &self,
        ctx: &mut ClosureCtx,
        lookup_list: &SubstitutionLookupList,
        _lookup_index: u16,
    ) -> Result<(), ReadError> {
        let Some(coverage) = self.coverage().transpose()? else {
            return Ok(());
        };

        let Some(input_class_def) = self.input_class_def().transpose()? else {
            return Ok(());
        };

        spend!(ctx, coverage.record_count());
        if self.rule_set_count() == 0 || !coverage.intersects(ctx.parent_active_glyphs()) {
            return Ok(());
        }
        // The rule sets are walked once, and so is the class definition to find
        // the classes of the covered glyphs.
        spend!(ctx, self.rule_set_count() + input_class_def.record_count());
        let cov_active_glyphs = coverage.intersect_set(ctx.parent_active_glyphs());
        spend!(ctx, cov_active_glyphs.num_pages() as u64 * 64);
        let backtrack_class_def = self.backtrack_class_def().transpose()?;
        let lookahead_class_def = self.lookahead_class_def().transpose()?;

        let primary_classes = input_class_def.intersect_classes(&cov_active_glyphs);
        let lookups = lookup_list.lookups();
        let mut seen_sequence_indices = IntSet::new();

        // Position 0 takes its glyphs from the active glyphs, the others from
        // the closure, so each has a cache of its own.
        let mut first_class_glyphs = ClassGlyphsCache::default();
        let mut class_glyphs = ClassGlyphsCache::default();
        let mut seq_cache = SeqCache::default();
        // Each cache walks `input_class_def` once per pass (at most
        // `MAX_CLASS_PASSES + 1` passes); `seq_cache` walks each ClassDef at
        // most once and includes its record count in `records_read`.
        let input_class_records = input_class_def.record_count();
        let mut passes_charged = 0;
        for (i, rule_set) in self
            .rule_sets()
            .enumerate()
            .filter_map(|(class, rs)| rs.map(|rs| (class as u32, rs)))
            .filter(|&(class, _)| primary_classes.contains(class))
        {
            if ctx.lookup_limit_exceed() {
                return Ok(());
            }

            // Each rule set that is reached is charged its rules, each of those
            // the records its check reads, and a rule that matches its lookup
            // records.
            let rule_set = rule_set?;
            spend!(ctx, rule_set.rule_count());
            for rule in rule_set.rules() {
                if ctx.lookup_limit_exceed() {
                    return Ok(());
                }
                let Some(rule) = rule.transpose()? else {
                    continue;
                };
                let (intersects, records_read) = rule.intersects(
                    ctx.glyphs(),
                    &input_class_def,
                    backtrack_class_def.as_ref(),
                    lookahead_class_def.as_ref(),
                    &mut seq_cache,
                );
                let passes = first_class_glyphs.passes() + class_glyphs.passes();
                spend!(
                    ctx,
                    1 + records_read
                        + (passes - passes_charged).saturating_mul(input_class_records)
                );
                passes_charged = passes;
                if !intersects {
                    continue;
                }

                let input_seq = rule.input_sequence();
                let input_count = input_seq.len() + 1;
                let lookup_records = rule.lookup_records();
                spend!(ctx, lookup_records.len());

                seen_sequence_indices.clear();
                for lookup_record in lookup_records {
                    if ctx.lookup_limit_exceed() || !ctx.can_recurse() {
                        break;
                    }
                    let lookup_index = lookup_record.lookup_list_index();
                    let lookup = match lookups.get(lookup_index as usize) {
                        Err(ReadError::NullOffset) | Err(ReadError::InvalidCollectionIndex(_)) => {
                            continue
                        }
                        other => other,
                    }?;
                    let sequence_idx = lookup_record.sequence_index();
                    if sequence_idx as usize >= input_count {
                        continue;
                    }

                    let active_glyphs = if !seen_sequence_indices.insert(sequence_idx) {
                        let Some(active_glyphs) = ctx.active_glyphs_with_output() else {
                            return Ok(());
                        };
                        active_glyphs
                    } else if sequence_idx == 0 {
                        let glyphs =
                            first_class_glyphs.get(&input_class_def, ctx.parent_active_glyphs(), i);
                        spend!(ctx, glyphs.num_pages() as u64 * 64);
                        glyphs
                    } else {
                        let c = input_seq[sequence_idx as usize - 1].get();
                        let glyphs = class_glyphs.get(&input_class_def, ctx.glyphs(), u32::from(c));
                        spend!(ctx, glyphs.num_pages() as u64 * 64);
                        glyphs
                    };

                    ctx.recurse(
                        lookup_list,
                        &lookup,
                        lookup_index,
                        active_glyphs,
                        &mut seen_sequence_indices,
                        sequence_idx,
                        input_count as u16,
                    )?;
                }
            }
        }
        let passes = first_class_glyphs.passes() + class_glyphs.passes();
        spend!(
            ctx,
            (passes - passes_charged).saturating_mul(input_class_records)
        );
        Ok(())
    }
}

impl GlyphClosure for ContextFormat3<'_> {
    fn closure_glyphs(
        &self,
        ctx: &mut ClosureCtx,
        lookup_list: &SubstitutionLookupList,
        _lookup_index: u16,
    ) -> Result<(), ReadError> {
        // The coverages are charged as they are looked at, which is all of
        // them only if the subtable intersects the glyphs. Each lookup record
        // is walked once, and any coverage intersected for a record is charged
        // along with the pages copied into its active glyph set.
        if !ctx.intersects(self)? {
            return Ok(());
        }
        spend!(ctx, self.lookup_records().len());

        let mut seen_sequence_indices = IntSet::new();
        let input_count = self.input_count();
        let lookups = lookup_list.lookups();
        for record in self.lookup_records() {
            if ctx.lookup_limit_exceed() || !ctx.can_recurse() {
                break;
            }
            let lookup_index = record.lookup_list_index();
            let lookup = match lookups.get(lookup_index as usize) {
                Err(ReadError::NullOffset) | Err(ReadError::InvalidCollectionIndex(_)) => continue,
                other => other,
            }?;

            let seq_idx = record.sequence_index();
            if seq_idx as usize >= input_count {
                continue;
            }

            let active_glyphs = if !seen_sequence_indices.insert(seq_idx) {
                let Some(active_glyphs) = ctx.active_glyphs_with_output() else {
                    return Ok(());
                };
                active_glyphs
            } else if seq_idx == 0 {
                let cov = self.coverage(0)?;
                let glyphs = cov.intersect_set(ctx.parent_active_glyphs());
                spend!(
                    ctx,
                    cov.record_count() as u64 + glyphs.num_pages() as u64 * 64
                );
                glyphs
            } else {
                let cov = self.coverage(seq_idx as usize)?;
                let glyphs = cov.intersect_set(ctx.glyphs());
                spend!(
                    ctx,
                    cov.record_count() as u64 + glyphs.num_pages() as u64 * 64
                );
                glyphs
            };

            ctx.recurse(
                lookup_list,
                &lookup,
                lookup_index,
                active_glyphs,
                &mut seen_sequence_indices,
                seq_idx,
                // Coverage arrays already include the first input glyph.
                input_count as u16,
            )?;
        }
        Ok(())
    }
}

impl SubstitutionLookupList<'_> {
    /// Update the set of lookup indices with all lookups reachable from the
    /// specified glyph set and lookup indices.
    ///
    /// The closure may read `max_ops` records of the lookups, which should be
    /// [`max_ops`](crate::limits::max_ops) of the table the lookups are in.
    /// Beyond that it returns
    /// [`MAX_OPS_EXCEEDED`].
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
        let lookup_list = LayoutLookupList::Gsub(self);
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

impl LookupClosure for SubstitutionLookup<'_> {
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
            SubstitutionSubtables::Contextual(_) | SubstitutionSubtables::ChainContextual(_)
        ) {
            return subtables.closure_lookups(c, lookup_index);
        }

        if !c.intersects(self)? {
            c.set_lookup_inactive(lookup_index);
        }
        Ok(())
    }
}

impl Intersect for SubstitutionLookup<'_> {
    fn intersects(
        &self,
        glyph_set: &IntSet<GlyphId>,
        ops_left: &mut usize,
    ) -> Result<bool, ReadError> {
        match self {
            SubstitutionLookup::Single(inner) => inner.subtables().intersects(glyph_set, ops_left),
            SubstitutionLookup::Multiple(inner) => {
                inner.subtables().intersects(glyph_set, ops_left)
            }
            SubstitutionLookup::Alternate(inner) => {
                inner.subtables().intersects(glyph_set, ops_left)
            }
            SubstitutionLookup::Ligature(inner) => {
                inner.subtables().intersects(glyph_set, ops_left)
            }
            SubstitutionLookup::Contextual(inner) => {
                inner.subtables().intersects(glyph_set, ops_left)
            }
            SubstitutionLookup::ChainContextual(inner) => {
                inner.subtables().intersects(glyph_set, ops_left)
            }
            SubstitutionLookup::Extension(inner) => {
                inner.subtables().intersects(glyph_set, ops_left)
            }
            SubstitutionLookup::Reverse(inner) => inner.subtables().intersects(glyph_set, ops_left),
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
            ExtensionSubtable::Multiple(inner) => inner.intersects(glyph_set, ops_left),
            ExtensionSubtable::Alternate(inner) => inner.intersects(glyph_set, ops_left),
            ExtensionSubtable::Ligature(inner) => inner.intersects(glyph_set, ops_left),
            ExtensionSubtable::Contextual(inner) => inner.intersects(glyph_set, ops_left),
            ExtensionSubtable::ChainContextual(inner) => inner.intersects(glyph_set, ops_left),
            ExtensionSubtable::Reverse(inner) => inner.intersects(glyph_set, ops_left),
        }
    }
}

impl<'a, T> Intersect for ExtensionSubstFormat1<'a, T>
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

impl LookupClosure for SubstitutionSubtables<'_> {
    fn closure_lookups(&self, c: &mut LookupClosureCtx, arg: u16) -> Result<(), ReadError> {
        match self {
            SubstitutionSubtables::ChainContextual(subtables) => subtables.closure_lookups(c, arg),
            SubstitutionSubtables::Contextual(subtables) => subtables.closure_lookups(c, arg),
            _ => Ok(()),
        }
    }
}

impl Intersect for SingleSubst<'_> {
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

impl Intersect for SingleSubstFormat1<'_> {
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

impl Intersect for SingleSubstFormat2<'_> {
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

impl Intersect for MultipleSubstFormat1<'_> {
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

impl Intersect for AlternateSubstFormat1<'_> {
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

impl Intersect for LigatureSubstFormat1<'_> {
    fn intersects(
        &self,
        glyph_set: &IntSet<GlyphId>,
        ops_left: &mut usize,
    ) -> Result<bool, ReadError> {
        if self.coverage_offset().is_null() {
            return Ok(false);
        }
        let coverage = self.coverage()?;
        let lig_sets = self.ligature_sets();
        charge_records(ops_left, coverage.record_count() + lig_sets.len())?;
        for lig_set in coverage
            .iter()
            .zip(lig_sets.iter_as_nullable())
            .filter_map(|(g, lig_set)| glyph_set.contains(g).then_some(lig_set))
        {
            let Some(lig_set) = lig_set.transpose()? else {
                continue;
            };
            if lig_set.intersects(glyph_set, ops_left)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

impl Intersect for LigatureSet<'_> {
    fn intersects(
        &self,
        glyph_set: &IntSet<GlyphId>,
        ops_left: &mut usize,
    ) -> Result<bool, ReadError> {
        let ligs = self.ligatures();
        charge_records(ops_left, 1 + ligs.len())?;
        for lig in ligs.iter_as_nullable().flatten() {
            let lig = lig?;
            charge_records(ops_left, lig.component_glyph_ids().len())?;
            if lig.intersects(glyph_set, ops_left)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

impl Intersect for Ligature<'_> {
    fn intersects(
        &self,
        glyph_set: &IntSet<GlyphId>,
        _ops_left: &mut usize,
    ) -> Result<bool, ReadError> {
        let ret = self
            .component_glyph_ids()
            .iter()
            .all(|g| glyph_set.contains(GlyphId::from(g.get())));
        Ok(ret)
    }
}

impl Intersect for ReverseChainSingleSubstFormat1<'_> {
    fn intersects(
        &self,
        glyph_set: &IntSet<GlyphId>,
        ops_left: &mut usize,
    ) -> Result<bool, ReadError> {
        if self.coverage_offset().is_null() {
            return Ok(false);
        }
        if !coverage_intersects(&self.coverage()?, glyph_set, ops_left)? {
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
            if !coverage_intersects(&coverage, glyph_set, ops_left)? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

impl GlyphClosure for super::MultipleSubst<'_> {
    fn closure_glyphs(
        &self,
        ctx: &mut ClosureCtx,
        lookup_list: &SubstitutionLookupList,
        lookup_index: u16,
    ) -> Result<(), ReadError> {
        match self {
            Self::Format1(table) => table.closure_glyphs(ctx, lookup_list, lookup_index),
            Self::Format2(table) => table.closure_glyphs(ctx, lookup_list, lookup_index),
        }
    }
}
impl Intersect for super::MultipleSubst<'_> {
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

impl GlyphClosure for super::AlternateSubst<'_> {
    fn closure_glyphs(
        &self,
        ctx: &mut ClosureCtx,
        lookup_list: &SubstitutionLookupList,
        lookup_index: u16,
    ) -> Result<(), ReadError> {
        match self {
            Self::Format1(table) => table.closure_glyphs(ctx, lookup_list, lookup_index),
            Self::Format2(table) => table.closure_glyphs(ctx, lookup_list, lookup_index),
        }
    }
}
impl Intersect for super::AlternateSubst<'_> {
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

impl GlyphClosure for super::LigatureSubst<'_> {
    fn closure_glyphs(
        &self,
        ctx: &mut ClosureCtx,
        lookup_list: &SubstitutionLookupList,
        lookup_index: u16,
    ) -> Result<(), ReadError> {
        match self {
            Self::Format1(table) => table.closure_glyphs(ctx, lookup_list, lookup_index),
            Self::Format2(table) => table.closure_glyphs(ctx, lookup_list, lookup_index),
        }
    }
}
impl Intersect for super::LigatureSubst<'_> {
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

impl GlyphClosure for super::ReverseChainSingleSubst<'_> {
    fn closure_glyphs(
        &self,
        ctx: &mut ClosureCtx,
        lookup_list: &SubstitutionLookupList,
        lookup_index: u16,
    ) -> Result<(), ReadError> {
        match self {
            Self::Format1(table) => table.closure_glyphs(ctx, lookup_list, lookup_index),
            Self::Format2(table) => table.closure_glyphs(ctx, lookup_list, lookup_index),
        }
    }
}
impl Intersect for super::ReverseChainSingleSubst<'_> {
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
    use std::collections::{HashMap, HashSet};

    use crate::{FontRef, TableProvider};

    use super::*;
    use font_test_data::bebuffer::BeBuffer;
    use font_test_data::closure as test_data;

    struct GlyphMap {
        to_gid: HashMap<&'static str, GlyphId>,
        from_gid: HashMap<GlyphId, &'static str>,
    }

    impl GlyphMap {
        fn new(raw_order: &'static str) -> GlyphMap {
            let to_gid: HashMap<_, _> = raw_order
                .split('\n')
                .map(|line| line.trim())
                .filter(|line| !(line.starts_with('#') || line.is_empty()))
                .enumerate()
                .map(|(gid, name)| (name, GlyphId::new(gid.try_into().unwrap())))
                .collect();
            let from_gid = to_gid.iter().map(|(name, gid)| (*gid, *name)).collect();
            GlyphMap { from_gid, to_gid }
        }

        fn get_gid(&self, name: &str) -> Option<GlyphId> {
            self.to_gid.get(name).copied()
        }

        fn get_name(&self, gid: GlyphId) -> Option<&str> {
            self.from_gid.get(&gid).copied()
        }
    }

    fn get_gsub(test_data: &'static [u8]) -> Gsub<'static> {
        let font = FontRef::new(test_data).unwrap();
        font.gsub().unwrap()
    }

    fn compute_closure(gsub: &Gsub, glyph_map: &GlyphMap, input: &[&str]) -> IntSet<GlyphId> {
        let lookup_indices = gsub.collect_lookups(&IntSet::all()).unwrap();
        let mut input_glyphs = input
            .iter()
            .map(|name| glyph_map.get_gid(name).unwrap())
            .collect();
        gsub.closure_glyphs(&lookup_indices, &mut input_glyphs)
            .unwrap();
        input_glyphs
    }

    /// assert a set of glyph ids matches a slice of names
    macro_rules! assert_closure_result {
        ($glyph_map:expr, $result:expr, $expected:expr) => {
            let result = $result
                .iter()
                .map(|gid| $glyph_map.get_name(gid).unwrap())
                .collect::<HashSet<_>>();
            let expected = $expected.iter().copied().collect::<HashSet<_>>();
            if expected != result {
                let in_output = result.difference(&expected).collect::<Vec<_>>();
                let in_expected = expected.difference(&result).collect::<Vec<_>>();
                let mut msg = format!("Closure output does not match\n");
                if !in_expected.is_empty() {
                    msg.push_str(format!("missing {in_expected:?}\n").as_str());
                }
                if !in_output.is_empty() {
                    msg.push_str(format!("unexpected {in_output:?}").as_str());
                }
                panic!("{msg}")
            }
        };
    }

    #[test]
    fn smoke_test() {
        // tests various lookup types.
        // test input is font-test-data/test_data/fea/simple_closure.fea
        let gsub = get_gsub(test_data::SIMPLE);
        let glyph_map = GlyphMap::new(test_data::SIMPLE_GLYPHS);
        let result = compute_closure(&gsub, &glyph_map, &["a"]);

        assert_closure_result!(
            glyph_map,
            result,
            &["a", "A", "b", "c", "d", "a_a", "a.1", "a.2", "a.3"]
        );
    }

    #[test]
    fn recursive() {
        // a scenario in which one substitution adds glyphs that trigger additional
        // substitutions.
        //
        // test input is font-test-data/test_data/fea/recursive_closure.fea
        let gsub = get_gsub(test_data::RECURSIVE);
        let glyph_map = GlyphMap::new(test_data::RECURSIVE_GLYPHS);
        let result = compute_closure(&gsub, &glyph_map, &["a"]);
        assert_closure_result!(glyph_map, result, &["a", "b", "c", "d"]);
    }

    #[test]
    fn closure_drops_glyphs_outside_the_font() {
        // Lookups map a -> b, b -> c and c -> d. With only 'a' and 'b' in the
        // font, 'c' must be dropped when the closure is flushed, so it can't
        // make c -> d reachable either.
        let gsub = get_gsub(test_data::RECURSIVE);
        let glyph_map = GlyphMap::new(test_data::RECURSIVE_GLYPHS);
        let lookups = gsub.collect_lookups(&IntSet::all()).unwrap();
        let mut glyphs: IntSet<GlyphId> = [glyph_map.get_gid("a").unwrap()].into_iter().collect();
        let num_glyphs = glyph_map.get_gid("c").unwrap().to_u32();
        gsub.closure_glyphs_with_num_glyphs(&lookups, &mut glyphs, num_glyphs)
            .unwrap();
        assert_closure_result!(glyph_map, glyphs, &["a", "b"]);
    }

    #[test]
    fn contextual_lookups_nop() {
        let gsub = get_gsub(test_data::CONTEXTUAL);
        let glyph_map = GlyphMap::new(test_data::CONTEXTUAL_GLYPHS);

        // these match the lookups but not the context
        let nop = compute_closure(&gsub, &glyph_map, &["three", "four", "e", "f"]);
        assert_closure_result!(glyph_map, nop, &["three", "four", "e", "f"]);
    }

    #[test]
    fn contextual_lookups_chained_f1() {
        let gsub = get_gsub(test_data::CONTEXTUAL);
        let glyph_map = GlyphMap::new(test_data::CONTEXTUAL_GLYPHS);
        let gsub6f1 = compute_closure(
            &gsub,
            &glyph_map,
            &["one", "two", "three", "four", "five", "six", "seven"],
        );
        assert_closure_result!(
            glyph_map,
            gsub6f1,
            &["one", "two", "three", "four", "five", "six", "seven", "X", "Y"]
        );
    }

    #[test]
    fn contextual_lookups_chained_f3() {
        let gsub = get_gsub(test_data::CONTEXTUAL);
        let glyph_map = GlyphMap::new(test_data::CONTEXTUAL_GLYPHS);
        let gsub6f3 = compute_closure(&gsub, &glyph_map, &["space", "e"]);
        assert_closure_result!(glyph_map, gsub6f3, &["space", "e", "e.2"]);

        let gsub5f3 = compute_closure(&gsub, &glyph_map, &["f", "g"]);
        assert_closure_result!(glyph_map, gsub5f3, &["f", "g", "f.2"]);
    }

    #[test]
    fn contextual_plain_f1() {
        let gsub = get_gsub(test_data::CONTEXTUAL);
        let glyph_map = GlyphMap::new(test_data::CONTEXTUAL_GLYPHS);
        let gsub5f1 = compute_closure(&gsub, &glyph_map, &["a", "b"]);
        assert_closure_result!(glyph_map, gsub5f1, &["a", "b", "a_b"]);
    }

    #[test]
    fn contextual_plain_f3() {
        let gsub = get_gsub(test_data::CONTEXTUAL);
        let glyph_map = GlyphMap::new(test_data::CONTEXTUAL_GLYPHS);
        let gsub5f3 = compute_closure(&gsub, &glyph_map, &["f", "g"]);
        assert_closure_result!(glyph_map, gsub5f3, &["f", "g", "f.2"]);
    }

    #[test]
    fn recursive_context() {
        let gsub = get_gsub(test_data::RECURSIVE_CONTEXTUAL);
        let glyph_map = GlyphMap::new(test_data::RECURSIVE_CONTEXTUAL_GLYPHS);

        let nop = compute_closure(&gsub, &glyph_map, &["b", "B"]);
        assert_closure_result!(glyph_map, nop, &["b", "B"]);

        let full = compute_closure(&gsub, &glyph_map, &["a", "b", "c"]);
        assert_closure_result!(glyph_map, full, &["a", "b", "c", "B", "B.2", "B.3"]);

        let intermediate = compute_closure(&gsub, &glyph_map, &["a", "B.2"]);
        assert_closure_result!(glyph_map, intermediate, &["a", "B.2", "B.3"]);
    }

    #[test]
    fn feature_variations() {
        let gsub = get_gsub(test_data::VARIATIONS_CLOSURE);
        let glyph_map = GlyphMap::new(test_data::VARIATIONS_GLYPHS);

        let input = compute_closure(&gsub, &glyph_map, &["a"]);
        assert_closure_result!(glyph_map, input, &["a", "b", "c"]);
    }

    #[test]
    fn chain_context_format3() {
        let gsub = get_gsub(test_data::CHAIN_CONTEXT_FORMAT3_BITS);
        let glyph_map = GlyphMap::new(test_data::CHAIN_CONTEXT_FORMAT3_BITS_GLYPHS);

        let nop = compute_closure(&gsub, &glyph_map, &["c", "z"]);
        assert_closure_result!(glyph_map, nop, &["c", "z"]);

        let full = compute_closure(&gsub, &glyph_map, &["a", "b", "c", "z"]);
        assert_closure_result!(glyph_map, full, &["a", "b", "c", "z", "A", "B"]);
    }

    #[test]
    fn closure_ignore_unreachable_glyphs() {
        let font = FontRef::new(font_test_data::closure::CONTEXT_ONLY_REACHABLE).unwrap();
        let gsub = font.gsub().unwrap();
        let glyph_map = GlyphMap::new(test_data::CONTEXT_ONLY_REACHABLE_GLYPHS);
        let result = compute_closure(&gsub, &glyph_map, &["a", "b", "c", "d", "e", "f", "period"]);
        assert_closure_result!(
            glyph_map,
            result,
            &["a", "b", "c", "d", "e", "f", "period", "A", "B", "C"]
        );
    }

    #[test]
    fn cyclical_context() {
        let gsub = get_gsub(test_data::CYCLIC_CONTEXTUAL);
        let glyph_map = GlyphMap::new(test_data::RECURSIVE_CONTEXTUAL_GLYPHS);
        // we mostly care that this terminates
        let nop = compute_closure(&gsub, &glyph_map, &["a", "b", "c"]);
        assert_closure_result!(glyph_map, nop, &["a", "b", "c"]);
    }

    #[test]
    fn collect_all_features() {
        let font = FontRef::new(font_test_data::closure::CONTEXTUAL).unwrap();
        let gsub = font.gsub().unwrap();
        let ret = gsub
            .collect_features(&IntSet::all(), &IntSet::all(), &IntSet::all())
            .unwrap();
        assert_eq!(ret.len(), 2);
        assert!(ret.contains(0));
        assert!(ret.contains(1));
    }

    #[test]
    fn collect_all_features_with_feature_filter() {
        let font = FontRef::new(font_test_data::closure::CONTEXTUAL).unwrap();
        let gsub = font.gsub().unwrap();

        let mut feature_tags = IntSet::empty();
        feature_tags.insert(Tag::new(b"SUB5"));

        let ret = gsub
            .collect_features(&IntSet::all(), &IntSet::all(), &feature_tags)
            .unwrap();
        assert_eq!(ret.len(), 1);
        assert!(ret.contains(0));
    }

    #[test]
    fn collect_all_features_with_script_filter() {
        let font = FontRef::new(font_test_data::closure::CONTEXTUAL).unwrap();
        let gsub = font.gsub().unwrap();

        let mut script_tags = IntSet::empty();
        script_tags.insert(Tag::new(b"LATN"));

        let ret = gsub
            .collect_features(&script_tags, &IntSet::all(), &IntSet::all())
            .unwrap();
        assert!(ret.is_empty());
    }

    /// GSUB with features 'aaaa', 'bbbb', 'cccc' and one 'latn' script with
    /// two LangSys: the first has `count` feature indices all pointing to
    /// feature 0, the second points to feature 1.
    fn gsub_with_many_feature_indices(count: u16) -> BeBuffer {
        let langsys1_len = 6 + 2 * count;
        let script_len = 4 + 2 * 6 + langsys1_len + 8;
        let script_list_len = 2 + 6 + script_len;
        let feature_list_off = 10 + script_list_len;
        let lookup_list_off = feature_list_off + 2 + 3 * 6 + 4;

        BeBuffer::new()
            // header: version 1.0, scriptList, featureList, lookupList offsets
            .extend([1u16, 0, 10, feature_list_off, lookup_list_off])
            // ScriptList: 1 record
            .push(1u16)
            .push(Tag::new(b"latn"))
            .push(8u16)
            // Script: no default LangSys, 2 LangSys records
            .extend([0u16, 2])
            .push(Tag::new(b"AAAA"))
            .push(16u16)
            .push(Tag::new(b"BBBB"))
            .push(16u16 + langsys1_len)
            // LangSys 1: `count` feature indices, all 0
            .extend([0u16, 0xFFFF, count])
            .extend(std::iter::repeat_n(0u16, count as usize))
            // LangSys 2: feature index 1
            .extend([0u16, 0xFFFF, 1, 1])
            // FeatureList: 3 records sharing one empty Feature table
            .push(3u16)
            .push(Tag::new(b"aaaa"))
            .push(20u16)
            .push(Tag::new(b"bbbb"))
            .push(20u16)
            .push(Tag::new(b"cccc"))
            .push(20u16)
            .extend([0u16, 0])
            // LookupList: no lookups
            .push(0u16)
    }

    /// LangSys past the feature index limit (8000, same as harfbuzz's
    /// HB_MAX_FEATURE_INDICES) are skipped.
    #[test]
    fn collect_all_features_feature_index_limit() {
        use crate::{FontData, FontRead};

        let data = gsub_with_many_feature_indices(1600);
        let gsub = Gsub::read(FontData::new(&data)).unwrap();
        let ret = gsub
            .collect_features(&IntSet::all(), &IntSet::all(), &IntSet::all())
            .unwrap();
        assert_eq!(ret.iter().collect::<Vec<_>>(), [0, 1]);

        let data = gsub_with_many_feature_indices(8001);
        let gsub = Gsub::read(FontData::new(&data)).unwrap();
        let ret = gsub
            .collect_features(&IntSet::all(), &IntSet::all(), &IntSet::all())
            .unwrap();
        assert!(ret.is_empty());
    }

    /// GSUB with one lookup whose `subtables` subtable offsets all point to
    /// one SingleSubstFormat2, which maps each of the glyphs `1..=glyphs` to
    /// glyph `glyphs + 1`.
    fn gsub_with_shared_subtable(subtables: u16, glyphs: u16) -> BeBuffer {
        let subtable_len = 6 + 2 * glyphs;
        BeBuffer::new()
            // header: version 1.0, no scripts or features, lookupList offset
            .extend([1u16, 0, 0, 0, 10])
            // LookupList: 1 lookup
            .extend([1u16, 4])
            // Lookup: type 1, no flags, `subtables` offsets to the subtable
            .extend([1u16, 0, subtables])
            .extend(std::iter::repeat_n(6 + 2 * subtables, subtables as usize))
            // SingleSubstFormat2, its coverage follows it
            .extend([2u16, subtable_len, glyphs])
            .extend(std::iter::repeat_n(glyphs + 1, glyphs as usize))
            // Coverage format 1
            .extend([1u16, glyphs])
            .extend(1..=glyphs)
    }

    /// Each visit of the shared subtable is charged the records of its
    /// coverage, so the closure stops once the visits have walked more than
    /// [`MAX_LAYOUT_CLOSURE_OPS`](crate::limits::MAX_LAYOUT_CLOSURE_OPS). It
    /// doesn't start from lookups with
    /// [`MAX_LOOKUP_SUBTABLES`](crate::limits::MAX_LOOKUP_SUBTABLES) subtables.
    #[test]
    fn closure_glyphs_budget() {
        use crate::{FontData, FontRead};

        let closure = |subtables: u16, glyphs: u16| {
            let data = gsub_with_shared_subtable(subtables, glyphs);
            let gsub = Gsub::read(FontData::new(&data)).unwrap();
            let mut glyphs = IntSet::from([GlyphId::new(1)]);
            let ret = gsub.closure_glyphs(&IntSet::all(), &mut glyphs);
            (ret, glyphs)
        };

        // 100 visits of 100 records
        let (ret, glyphs) = closure(100, 100);
        assert_eq!(ret, Ok(()));
        assert_eq!(glyphs, IntSet::from([GlyphId::new(1), GlyphId::new(101)]));

        // 16000 visits of 32000 records
        let (ret, _) = closure(16000, 32000);
        assert_eq!(ret, Err(MAX_OPS_EXCEEDED));

        // one subtable too many, whatever its size
        assert_eq!(closure(16383, 1).0, Ok(()));
        assert_eq!(closure(16384, 1).0, Err(MAX_OPS_EXCEEDED));
    }

    /// GSUB with one lookup of one SingleSubstFormat1 that adds 1 to each of
    /// the glyphs `1..=glyphs`, which its coverage holds as one range.
    fn gsub_with_single_subst_range(glyphs: u16) -> BeBuffer {
        BeBuffer::new()
            // header: version 1.0, no scripts or features, lookupList offset
            .extend([1u16, 0, 0, 0, 10])
            // LookupList: 1 lookup
            .extend([1u16, 4])
            // Lookup: type 1, no flags, one subtable that follows it
            .extend([1u16, 0, 1, 8])
            // SingleSubstFormat1: its coverage follows it, delta 1
            .extend([1u16, 6, 1])
            // Coverage format 2: one range
            .extend([2u16, 1, 1, glyphs, 0])
    }

    /// A SingleSubstFormat1 is charged half the glyphs it covers against what
    /// HarfBuzz's sanitizer may read of the table, the first time the closure
    /// enters its lookup.
    #[test]
    fn closure_glyphs_charges_sanitizer_once_for_each_lookup() {
        use crate::{FontData, FontRead};

        let closure = |covered: u16| {
            let data = gsub_with_single_subst_range(covered);
            let gsub = Gsub::read(FontData::new(&data)).unwrap();
            let mut glyphs = IntSet::from([GlyphId::new(1)]);
            let ret = gsub.closure_glyphs(&IntSet::all(), &mut glyphs);
            (ret, glyphs)
        };

        // The closure enters the lookup twice, as the first pass adds glyph 2.
        // 10000 glyphs are within the 16384 of a table this small once, but
        // not twice.
        let (ret, glyphs) = closure(20000);
        assert_eq!(ret, Ok(()));
        assert_eq!(glyphs, IntSet::from([GlyphId::new(1), GlyphId::new(2)]));

        // 20000 glyphs are not
        let (ret, glyphs) = closure(40000);
        assert_eq!(ret, Err(MAX_OPS_EXCEEDED));
        assert_eq!(glyphs, IntSet::from([GlyphId::new(1)]));
    }

    /// GSUB with 24 lookups, each a SingleSubstFormat3 that adds 2^i to each
    /// of the glyphs `0..2^i`: the closure of glyph 0 is every glyph id of 24
    /// bits.
    fn gsub_that_doubles_the_closure() -> Vec<u8> {
        fn u24(value: u32) -> [u8; 3] {
            let [_, a, b, c] = value.to_be_bytes();
            [a, b, c]
        }
        const LOOKUPS: u16 = 24;
        const LOOKUP_LEN: u16 = 8 + 9 + 14;
        // header: version 1.0, no scripts or features, lookupList offset
        let mut data = BeBuffer::new()
            .extend([1u16, 0, 0, 0, 10])
            // LookupList
            .push(LOOKUPS)
            .extend((0..LOOKUPS).map(|i| 2 + 2 * LOOKUPS + i * LOOKUP_LEN))
            .to_vec();
        for i in 0..LOOKUPS {
            // Lookup: type 1, no flags, one subtable that follows it
            data.extend([0, 1, 0, 0, 0, 1, 0, 8]);
            // SingleSubstFormat3: its coverage follows it, delta 2^i
            data.extend([0, 3, 0, 0, 0, 9]);
            data.extend(u24(1 << i));
            // Coverage format 4: the range 0..2^i
            data.extend([0, 4]);
            data.extend(u24(1));
            data.extend(u24(0));
            data.extend(u24((1 << i) - 1));
            data.extend(u24(0));
        }
        data
    }

    /// The closure budget allows the 804 bytes of this table to add 2^24
    /// glyphs to the closure. What HarfBuzz's sanitizer may read of the table
    /// doesn't.
    #[test]
    fn closure_glyphs_sanitizer_budget_bounds_the_closure() {
        use crate::{FontData, FontRead};

        let data = gsub_that_doubles_the_closure();
        let gsub = Gsub::read(FontData::new(&data)).unwrap();
        let mut glyphs = IntSet::from([GlyphId::new(0)]);
        let ret = gsub.closure_glyphs_with_num_glyphs(&IntSet::all(), &mut glyphs, 0xFFFFFF);
        assert_eq!(ret, Err(MAX_OPS_EXCEEDED));
        // lookup 16 would be charged 2^15 glyphs, after the 2^15 - 1 of the
        // lookups before it, which is more than 64 times 804
        assert_eq!(glyphs.len(), 1 << 16);
    }

    /// GSUB with a contextual lookup whose `records` lookup records all apply
    /// lookup 1, a single substitution of no glyphs, at the one input glyph,
    /// which may be any of the glyphs `0..=65535`.
    fn gsub_with_repeated_sequence_index(records: u16) -> BeBuffer {
        let lookup1 = 32 + 4 * records;
        BeBuffer::new()
            // header: version 1.0, no scripts or features, lookupList offset
            .extend([1u16, 0, 0, 0, 10])
            // LookupList: 2 lookups
            .extend([2u16, 6, lookup1])
            // Lookup 0: type 5, no flags, one subtable that follows it
            .extend([5u16, 0, 1, 8])
            // SequenceContextFormat3: one input glyph, its coverage follows
            // the lookup records
            .extend([3u16, 1, records, 8 + 4 * records])
            .extend(std::iter::repeat_n([0u16, 1], records as usize).flatten())
            // Coverage format 2: glyphs 0..=65535
            .extend([2u16, 1, 0, u16::MAX, 0])
            // Lookup 1: type 1, no flags, one subtable that follows it
            .extend([1u16, 0, 1, 8])
            // SingleSubstFormat1 of an empty coverage, which follows it
            .extend([1u16, 6, 0])
            .extend([1u16, 0])
    }

    /// Each lookup record after the first copies all the glyphs of the closure
    /// into its active glyphs, and is charged that.
    #[test]
    fn closure_glyphs_budget_charges_revisited_sequence_indices() {
        use crate::{FontData, FontRead};

        let closure = |records: u16| {
            let data = gsub_with_repeated_sequence_index(records);
            let gsub = Gsub::read(FontData::new(&data)).unwrap();
            let mut glyphs = (0..=u16::MAX).map(GlyphId::from).collect();
            gsub.closure_glyphs(&IntSet::all(), &mut glyphs)
        };

        // 999 copies of 65536 glyphs
        assert_eq!(closure(1000), Ok(()));
        // 4999 copies are more than the 2^28 records of the budget
        assert_eq!(closure(5000), Err(MAX_OPS_EXCEEDED));
    }

    /// GSUB with one ligature lookup whose `count` subtable offsets all point
    /// to one LigatureSubstFormat1: glyph 1 starts 1000 ligatures, which are
    /// all the same one, with glyph 9 as its second component.
    fn gsub_with_shared_ligature_subtable(count: u16) -> BeBuffer {
        let ligatures = 1000u16;
        BeBuffer::new()
            // header: version 1.0, no scripts or features, lookupList offset
            .extend([1u16, 0, 0, 0, 10])
            // LookupList: 1 lookup
            .extend([1u16, 4])
            // Lookup: type 4, no flags, `count` offsets to the subtable
            .extend([4u16, 0, count])
            .extend(std::iter::repeat_n(6 + 2 * count, count as usize))
            // LigatureSubstFormat1: the coverage follows the ligature
            .extend([1u16, 16 + 2 * ligatures, 1, 8])
            // LigatureSet: offsets to the Ligature that follows it
            .push(ligatures)
            .extend(std::iter::repeat_n(2 + 2 * ligatures, ligatures as usize))
            // Ligature: glyph 5 for 2 components, the second is glyph 9
            .extend([5u16, 2, 9])
            // Coverage format 1: glyph 1
            .extend([1u16, 1, 1])
    }

    /// Without glyph 9 no ligature intersects the glyphs, so each visit of the
    /// shared subtable reads all the ligatures. The closure stops once the
    /// visits have read more than [`max_ops`](crate::limits::max_ops) allows.
    #[test]
    fn closure_lookups_budget() {
        use crate::{FontData, FontRead};

        let closure = |count: u16| {
            let data = gsub_with_shared_ligature_subtable(count);
            let gsub = Gsub::read(FontData::new(&data)).unwrap();
            let glyphs = IntSet::from([GlyphId::new(1)]);
            let mut lookups = IntSet::from([0u16]);
            gsub.closure_lookups(&glyphs, &mut lookups)
                .map(|()| lookups)
        };

        // 50 visits of 2002 records are within 64 times the 2142 bytes of the
        // table, and the lookup that doesn't intersect the glyphs is dropped
        assert_eq!(closure(50), Ok(IntSet::empty()));
        // 100 visits are not within 64 times 2242 bytes
        assert_eq!(closure(100), Err(MAX_OPS_EXCEEDED));
    }

    /// The closure remembers which glyphs each lookup was visited with without
    /// copying the closure, and in a bounded number of pages, while still
    /// revisiting a top-level lookup when pending outputs extend active glyphs.
    #[test]
    fn closure_done_lookups_memory_is_bounded() {
        // a lookup list of `count` empty lookups
        let count = 3000u16;
        let mut list = BeBuffer::new().push(count);
        for i in 0..count {
            list = list.push(2 + 2 * count + 6 * i);
        }
        for _ in 0..count {
            list = list.extend([1u16, 0, 0]);
        }
        let bytes = list.to_vec();
        let list = crate::tables::layout::LookupList::read(crate::FontData::new(&bytes));
        let list = SubstitutionLookupList::from(list.unwrap());
        let lookups = list.lookups();
        let all_glyphs: IntSet<GlyphId> = (0..65536u32).map(GlyphId::new).collect();

        // Visits with all glyphs of the closure keep no pages...
        let mut glyphs = all_glyphs.clone();
        let mut ctx = ClosureCtx::new(&mut glyphs, None, bytes.len());
        for i in 0..count {
            let lookup = lookups.get(i as usize).unwrap();
            lookup.closure_glyphs(&mut ctx, &list, i).unwrap();
        }
        assert_eq!(ctx.done_lookups_pages(), 0);
        // ...and cover any later nested visit drawn from the closure...
        ctx.push_cur_active_glyphs(IntSet::from([GlyphId::new(5)]));
        assert!(ctx.is_lookup_done(0));
        ctx.pop_cur_done_glyphs();

        // ...but do not suppress a revisit that includes a pending output glyph
        // added before flush (while `ctx.glyphs().len()` has not changed).
        let pending = GlyphId::new(65536);
        ctx.add(pending);
        let active = ctx.active_glyphs_with_output().unwrap();
        ctx.push_cur_active_glyphs(active.clone());
        assert!(!ctx.is_lookup_done(0));
        // Only the pending-output delta page is stored, not the full closure.
        assert_eq!(ctx.done_lookups_pages(), 1);
        // A second revisit with the same pending output is deduplicated.
        assert!(ctx.is_lookup_done(0));
        ctx.pop_cur_done_glyphs();

        // When `output` spans more pages than `cur_active_glyphs`, only the
        // active set is cloned and recorded.
        for page in 1..8u32 {
            ctx.add(GlyphId::new(65536 + page * 512));
        }
        let pending2 = GlyphId::new(65536 + 512);
        ctx.push_cur_active_glyphs(IntSet::from([pending2]));
        assert!(!ctx.is_lookup_done(1));
        assert_eq!(ctx.done_lookups_pages(), 2);
        assert!(ctx.is_lookup_done(1));
        ctx.pop_cur_done_glyphs();
        // A mix of already-closed and already-visited pending glyphs is also done.
        ctx.push_cur_active_glyphs(IntSet::from([GlyphId::new(5), pending2]));
        assert!(ctx.is_lookup_done(1));
        ctx.pop_cur_done_glyphs();

        // Flushing grows `glyphs`, and the next visits free the stale pages.
        ctx.flush();
        assert!(!ctx.is_lookup_done(0));
        assert!(!ctx.is_lookup_done(1));
        assert_eq!(ctx.done_lookups_pages(), 0);

        // Visits with sets of their own are remembered up to a limit.
        let mut glyphs = all_glyphs.clone();
        let mut ctx = ClosureCtx::new(&mut glyphs, None, bytes.len());
        for i in 0..count {
            ctx.push_cur_active_glyphs(all_glyphs.clone());
            assert!(!ctx.is_lookup_done(i));
            ctx.pop_cur_done_glyphs();
        }
        assert!(ctx.done_lookups_pages() > 0);
        assert!(ctx.done_lookups_pages() <= ctx::MAX_DONE_LOOKUPS_PAGES);
        ctx.push_cur_active_glyphs(all_glyphs.clone());
        assert!(ctx.is_lookup_done(0));
    }

    /// ContextFormat3 charges its lookup records even when none of them recurse
    /// (for instance, out-of-range sequence indices), matching HarfBuzz.
    #[test]
    fn closure_glyphs_charges_context_format3_lookup_records() {
        use crate::{FontData, FontRead};

        let records = 10_000u16;
        let cov_off = 8 + 4 * records;
        let list_bytes = BeBuffer::new()
            // LookupList: 1 lookup
            .extend([1u16, 4])
            // Lookup 0: type 5, no flags, 1 subtable
            .extend([5u16, 0, 1, 8])
            // SequenceContextFormat3: 1 input glyph, `records` lookup records
            // with out-of-range sequenceIndex = 99
            .extend([3u16, 1, records, cov_off])
            .extend(std::iter::repeat_n([99u16, 0], records as usize).flatten())
            // CoverageFormat1: glyph 0
            .extend([1u16, 1, 0])
            .to_vec();
        let list = SubstitutionLookupList::from(
            crate::tables::layout::LookupList::read(FontData::new(&list_bytes)).unwrap(),
        );
        let mut glyphs = IntSet::from([GlyphId::new(0)]);
        let mut ctx = ClosureCtx::new(&mut glyphs, None, list_bytes.len());
        let before = ctx.budget;
        list.lookups()
            .get(0)
            .unwrap()
            .closure_glyphs(&mut ctx, &list, 0)
            .unwrap();
        let spent = before - ctx.budget;
        assert!(
            spent >= records as i64,
            "expected at least {records} ops charged, got {spent}"
        );
    }

    /// Null subtables and all-null extension lookups must be charged both when
    /// visited directly and when reached recursively through a context lookup.
    #[test]
    fn closure_glyphs_charges_null_subtables() {
        use crate::{limits::MAX_LAYOUT_CLOSURE_OPS, FontData, FontRead};

        let count = 1000u16;
        // Target lookup shapes:
        // 1. Plain lookup (type 1) with `count` null subtable offsets.
        let plain_nulls = BeBuffer::new()
            .extend([1u16, 0, count])
            .extend(std::iter::repeat_n(0u16, count as usize))
            .to_vec();
        // 2. Extension lookup (type 7) with `count` offsets to an
        //    ExtensionSubstFormat1 whose extensionOffset is null.
        let null_extensions = BeBuffer::new()
            .extend([7u16, 0, count])
            .extend(std::iter::repeat_n(6 + 2 * count, count as usize))
            .extend([1u16, 1])
            .push(0u32)
            .to_vec();
        // 3. Extension lookup (type 7) whose `count` subtable offsets are all
        //    null (EmptyExtension path).
        let all_null_extensions = BeBuffer::new()
            .extend([7u16, 0, count])
            .extend(std::iter::repeat_n(0u16, count as usize))
            .to_vec();

        // Lookup 0: SequenceContextFormat3 matching glyph 1 and recursing into lookup 1.
        let context_lookup = BeBuffer::new()
            .extend([5u16, 0, 1, 8])
            // SequenceContextFormat3: 1 glyph, 1 record (seq=0, lookup=1), coverage at 12
            .extend([3u16, 1, 1, 12, 0, 1])
            // CoverageFormat1: glyph 1
            .extend([1u16, 1, 1])
            .to_vec();

        for (label, target) in [
            ("plain_nulls", &plain_nulls),
            ("null_extensions", &null_extensions),
            ("all_null_extensions", &all_null_extensions),
        ] {
            // LookupList with [context_lookup, target]
            let off0 = 6u16;
            let off1 = off0 + context_lookup.len() as u16;
            let list_bytes = BeBuffer::new()
                .extend([2u16, off0, off1])
                .extend(context_lookup.iter().copied())
                .extend(target.iter().copied())
                .to_vec();
            let list = SubstitutionLookupList::from(
                crate::tables::layout::LookupList::read(FontData::new(&list_bytes)).unwrap(),
            );

            // Direct visit of target lookup (index 1)
            let mut glyphs = IntSet::from([GlyphId::new(1)]);
            let mut ctx = ClosureCtx::new(&mut glyphs, None, list_bytes.len());
            list.lookups()
                .get(1)
                .unwrap()
                .closure_glyphs(&mut ctx, &list, 1)
                .unwrap();
            let direct_cost = MAX_LAYOUT_CLOSURE_OPS - ctx.budget;
            assert!(
                direct_cost >= i64::from(count),
                "{label}: expected direct cost >= {count}, got {direct_cost}"
            );

            // Recursive visit through context lookup (index 0 -> index 1)
            let mut glyphs = IntSet::from([GlyphId::new(1)]);
            let mut ctx = ClosureCtx::new(&mut glyphs, None, list_bytes.len());
            list.lookups()
                .get(0)
                .unwrap()
                .closure_glyphs(&mut ctx, &list, 0)
                .unwrap();
            let recursive_cost = MAX_LAYOUT_CLOSURE_OPS - ctx.budget;
            assert!(
                recursive_cost >= i64::from(count),
                "{label}: expected recursive cost >= {count}, got {recursive_cost}"
            );
            assert!(ctx.active_glyphs_stack.is_empty());

            // Exhausting budget during recursive visit marks budget exceeded
            // and leaves the active-glyphs stack balanced.
            let mut glyphs = IntSet::from([GlyphId::new(1)]);
            let mut ctx = ClosureCtx::new(&mut glyphs, None, list_bytes.len());
            ctx.budget = i64::from(count) - 1;
            list.lookups()
                .get(0)
                .unwrap()
                .closure_glyphs(&mut ctx, &list, 0)
                .unwrap();
            assert!(ctx.budget_exceeded(), "{label}: expected budget exceeded");
            assert!(ctx.active_glyphs_stack.is_empty());
        }
    }

    /// Without a covered glyph in the glyph set, each visit of a shared
    /// subtable walks its coverage table to the end. The lookup closure charges
    /// that walk and stops once it exceeds `max_ops`.
    #[test]
    fn closure_lookups_coverage_budget() {
        use crate::{FontData, FontRead};

        let closure = |subtables: u16| {
            let data = gsub_with_shared_subtable(subtables, 1000);
            let gsub = Gsub::read(FontData::new(&data)).unwrap();
            let glyphs: IntSet<GlyphId> = (2000..3000).map(GlyphId::new).collect();
            let mut lookups = IntSet::from([0u16]);
            gsub.closure_lookups(&glyphs, &mut lookups)
                .map(|()| lookups)
        };

        // 50 visits of 1000 records are within 64 times the table length,
        // and the non-intersecting lookup is dropped.
        assert_eq!(closure(50), Ok(IntSet::empty()));
        // 400 visits exceed `max_ops`.
        assert_eq!(closure(400), Err(MAX_OPS_EXCEEDED));
    }

    /// GSUB glyph closure charges an unmatched first coverage in
    /// ContextFormat3, and charges the bitpages copied by ContextFormat2's
    /// coverage intersection.
    #[test]
    fn closure_glyphs_charges_unmatched_context3_and_active_glyph_copies() {
        use crate::{limits::MAX_LAYOUT_CLOSURE_OPS, FontData, FontRead};

        // 1. SequenceContextFormat3 with an unmatched 500-range first coverage
        let ranges = 500u16;
        let mut sc3 = BeBuffer::new()
            .extend([1u16, 4])
            .extend([5u16, 0, 1, 8])
            .extend([3u16, 1, 0, 8])
            .extend([2u16, ranges]);
        for i in 0..ranges {
            sc3 = sc3.extend([2000 + i, 2000 + i, i]);
        }
        let sc3_bytes = sc3.to_vec();
        let list = SubstitutionLookupList::from(
            crate::tables::layout::LookupList::read(FontData::new(&sc3_bytes)).unwrap(),
        );
        let mut glyphs: IntSet<GlyphId> = (0..1000).map(GlyphId::new).collect();
        let mut ctx = ClosureCtx::new(&mut glyphs, None, sc3_bytes.len());
        list.lookups()
            .get(0)
            .unwrap()
            .closure_glyphs(&mut ctx, &list, 0)
            .unwrap();
        let spent = MAX_LAYOUT_CLOSURE_OPS - ctx.budget;
        assert!(
            spent >= i64::from(ranges),
            "expected at least {ranges} ops charged for unmatched ContextFormat3, got {spent}"
        );

        // 2. SequenceContextFormat2 with 1 range covering 8192 glyphs (16 pages)
        //    and 1 null rule set must charge the copied pages, not just 1 record.
        let sc2_bytes = BeBuffer::new()
            .extend([1u16, 4])
            .extend([5u16, 0, 1, 8])
            // SequenceContextFormat2: coverage at 10, classDef at 20, 1 null rule set
            .extend([2u16, 10, 20, 1, 0])
            // CoverageFormat2: 1 range 0..=8191
            .extend([2u16, 1, 0, 8191, 0])
            // ClassDefFormat1: empty
            .extend([1u16, 0, 0])
            .to_vec();
        let list = SubstitutionLookupList::from(
            crate::tables::layout::LookupList::read(FontData::new(&sc2_bytes)).unwrap(),
        );
        let mut glyphs = IntSet::empty();
        glyphs.insert_range(GlyphId::new(0)..=GlyphId::new(8191));
        let pages = glyphs.num_pages() as i64;
        let mut ctx = ClosureCtx::new(&mut glyphs, None, sc2_bytes.len());
        list.lookups()
            .get(0)
            .unwrap()
            .closure_glyphs(&mut ctx, &list, 0)
            .unwrap();
        let spent = MAX_LAYOUT_CLOSURE_OPS - ctx.budget;
        assert!(
            spent >= pages * 64,
            "expected at least {} ops charged for {pages} pages, got {spent}",
            pages * 64
        );
    }

    /// After a few classes, the glyphs of all classes are found in one pass,
    /// and they are the same as looked up class by class regardless of query order.
    #[test]
    fn class_glyphs_cache_finds_all_classes_in_one_pass() {
        // A ClassDefFormat1 over glyphs 1..=2n: glyph 1 is class 1, glyph 2 is
        // explicitly class 0, 3..=n are class 1, and n+1..=2n have classes
        // 2..=n+1; then a ClassDefFormat2 of the same.
        let n = 200u16;
        let format1 = BeBuffer::new()
            .extend([1u16, 1, 2 * n, 1, 0])
            .extend(std::iter::repeat_n(1u16, n as usize - 2))
            .extend(2..n + 2);
        let mut format2 = BeBuffer::new().extend([2u16, n + 3, 1, 1, 1, 2, 2, 0, 3, n, 1]);
        for i in 0..n {
            format2 = format2.extend([n + 1 + i, n + 1 + i, i + 2]);
        }
        // every glyph but the one of class n + 1, plus glyphs before and after
        // the class def; then a few glyphs, which are walked instead of the
        // class def
        let mut many: IntSet<GlyphId> = (0..2 * n as u32 + 8).map(GlyphId::new).collect();
        many.remove(GlyphId::new(2 * n as u32));
        let few: IntSet<GlyphId> = [0, 2, 5, n as u32 + 1, n as u32 + 7, 3 * n as u32]
            .map(GlyphId::new)
            .into_iter()
            .collect();
        for bytes in [format1, format2] {
            let class_def = ClassDef::read(crate::FontData::new(&bytes)).unwrap();
            for glyphs in [&many, &few] {
                for classes in [
                    (0..n as u32 + 4).collect::<Vec<_>>(),
                    (0..n as u32 + 4).rev().collect(),
                ] {
                    let mut cache = ClassGlyphsCache::default();
                    for class in classes {
                        let expected: IntSet<GlyphId> = glyphs
                            .iter()
                            .filter(|&g| class_def.get(g) == class)
                            .collect();
                        assert_eq!(
                            cache.get(&class_def, glyphs, class),
                            expected,
                            "class {class}"
                        );
                        assert_eq!(
                            class_def.intersected_class_glyphs(glyphs, class),
                            expected,
                            "class {class}"
                        );
                    }
                    assert!(cache.all_classes);
                    assert_eq!(cache.passes(), ClassGlyphsCache::MAX_CLASS_PASSES + 1);
                }
            }
        }
    }
}
