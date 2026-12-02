//! Loads incremental font transfer <https://w3c.github.io/IFT/Overview.html> patch mappings.
//!
//! The IFT and IFTX tables encode mappings from subset definitions to URL's which host patches
//! that can be applied to the font to add support for the corresponding subset definition.

use std::cmp::Ordering;
use std::collections::hash_map;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::io::Cursor;
use std::io::Read;
use std::ops::RangeInclusive;
use std::sync::OnceLock;

use font_types::Fixed;
use font_types::Int24;
use font_types::Tag;
use smallvec::SmallVec;

use read_fonts::{
    collections::IntSet,
    tables::ift::{CompatibilityId, EntryData, EntryFormatFlags, IftPatchMap, IFTX_TAG, IFT_TAG},
    types::Uint24,
    FontData, FontRead, FontRef, ReadError, TableProvider,
};

use crate::short_string::ShortString;
use crate::url_templates;
use crate::url_templates::UrlTemplateError;

/// A decoded IFT patch mapping ("IFT" and/or "IFTX") for a single font.
///
/// ```
/// # use incremental_font_transfer::patchmap::{PatchMap, SubsetDefinition};
/// # use read_fonts::{FontRef, ReadError};
/// # fn example(
/// #     font: &FontRef,
/// #     subset_definition: &SubsetDefinition,
/// #     other_subset_definition: &SubsetDefinition,
/// # ) -> Result<(), ReadError> {
/// let patch_map = PatchMap::new(&font)?;
/// let patches = patch_map.intersecting_patches(&subset_definition)?;
/// let more_patches = patch_map.intersecting_patches(&other_subset_definition)?;
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Debug, Default)]
pub struct PatchMap {
    tables: [Option<IftTable>; 2],
}

/// Computes the union of many `IntSet<u32>`s using pairwise carry-merge reduction to avoid
/// O(N * pages) quadratic page scanning when merging hundreds of entries.
fn union_int_sets<'a>(sets: impl IntoIterator<Item = &'a IntSet<u32>>) -> IntSet<u32> {
    let mut stack: Vec<Option<IntSet<u32>>> = Vec::new();
    for set in sets {
        if set.is_empty() {
            continue;
        }
        let mut cur = set.clone();
        let mut level = 0;
        loop {
            if level == stack.len() {
                stack.push(Some(cur));
                break;
            }
            if let Some(mut existing) = stack[level].take() {
                existing.union(&cur);
                cur = existing;
                level += 1;
            } else {
                stack[level] = Some(cur);
                break;
            }
        }
    }
    let mut result = IntSet::empty();
    for part in stack.into_iter().flatten() {
        if result.is_empty() {
            result = part;
        } else {
            result.union(&part);
        }
    }
    result
}

/// Summary of codepoints present in a non-inverted `IntSet<u32>` for O(1) ASCII bitmask
/// filtering on borrowed [`SubsetQuery`] calls.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct CodepointSummary {
    ascii_mask: u128,
    has_non_ascii: bool,
}

impl CodepointSummary {
    fn from_int_set(set: &IntSet<u32>) -> Self {
        if set.is_empty() {
            return Self::default();
        }
        let mut ascii_mask = 0u128;
        for range in set.iter_ranges() {
            let start = *range.start();
            if start >= 128 {
                break;
            }
            let end = (*range.end()).min(127);
            let width = end - start + 1;
            let bits = if width == 128 {
                u128::MAX
            } else {
                ((1u128 << width) - 1) << start
            };
            ascii_mask |= bits;
        }
        let has_non_ascii = set.last().is_some_and(|cp| cp >= 128);
        Self {
            ascii_mask,
            has_non_ascii,
        }
    }
}

/// Partitioned pre-filter index for accelerating [`IftTable::has_intersecting_patches`] and
/// [`IftTable::has_intersecting_patches_for`].
///
/// Built lazily on the first `has_intersecting_patches` call so [`PatchMap::new`] incurs
/// zero extra decoding overhead.
#[derive(Clone, Debug, Default)]
struct IftTableIndex {
    has_unconditional_leaf: bool,

    // Non-ignored leaf entries with empty features, empty design space, and non-empty codepoints.
    // Exact equivalence: some entry matches iff query codepoints intersect `plain_cp_union`.
    plain_cp_summary: CodepointSummary,
    plain_cp_union: IntSet<u32>,

    // Non-ignored leaf entries with empty features, empty codepoints, and non-empty design space.
    // Exact equivalence: some entry matches iff query design space intersects `ds_only_union`.
    ds_only_union: SmallVec<[AxisRange; 1]>,

    // Non-ignored leaf entries with empty features, non-empty design space, and non-empty codepoints.
    ds_and_cp_summary: CodepointSummary,
    ds_and_cp_union: IntSet<u32>,
    ds_and_cp_indices: Vec<usize>,

    // Non-ignored leaf entries with non-empty features.
    feature_union: Vec<Tag>,
    feature_has_empty_cp: bool,
    feature_cp_summary: CodepointSummary,
    feature_cp_union: IntSet<u32>,
    feature_gated_indices: Vec<usize>,

    // Non-ignored parent entries (non-empty `child_indices`), bucketed by sound necessary
    // conditions derived bottom-up from the child DAG.
    parent_feature_union: Vec<Tag>,
    parent_feature_gated_indices: Vec<usize>,

    parent_cp_summary: CodepointSummary,
    parent_cp_union: IntSet<u32>,
    parent_cp_gated_indices: Vec<usize>,

    parent_ds_gated_indices: Vec<usize>,
    parent_unrestricted_indices: Vec<usize>,
}

enum CpNecessity {
    Unrestricted,
    EntryRef(usize),
    Owned(IntSet<u32>),
}

enum FeatNecessity {
    Unrestricted,
    Restricted(Vec<Tag>),
}

impl IftTableIndex {
    fn build(entries: &[Entry]) -> Self {
        let mut index = Self::default();
        let mut has_non_ignored_parents = false;
        let mut plain_cp_sets: Vec<&IntSet<u32>> = Vec::new();
        let mut ds_and_cp_sets: Vec<&IntSet<u32>> = Vec::new();
        let mut feature_cp_sets: Vec<&IntSet<u32>> = Vec::new();

        for (order, entry) in entries.iter().enumerate() {
            if entry.ignored {
                continue;
            }
            if !entry.child_indices.is_empty() {
                has_non_ignored_parents = true;
                continue;
            }

            let has_cp = !entry.subset_definition.codepoints.is_empty();
            let has_feat = !entry.subset_definition.feature_tags.is_empty();
            let has_ds = !entry.subset_definition.design_space.is_empty();

            if has_feat {
                match &entry.subset_definition.feature_tags.0 {
                    FeatureSetInner::Set(tags) => index.feature_union.extend_from_slice(tags),
                    FeatureSetInner::All => {
                        index.parent_unrestricted_indices.push(order);
                        continue;
                    }
                }
                if has_cp {
                    feature_cp_sets.push(&entry.subset_definition.codepoints);
                } else {
                    index.feature_has_empty_cp = true;
                }
                index.feature_gated_indices.push(order);
            } else if has_ds {
                if has_cp {
                    ds_and_cp_sets.push(&entry.subset_definition.codepoints);
                    index.ds_and_cp_indices.push(order);
                } else {
                    match &entry.subset_definition.design_space.0 {
                        DesignSpaceInner::Ranges(ranges) => {
                            index.ds_only_union.extend_from_slice(ranges);
                        }
                        DesignSpaceInner::All => {
                            index.parent_unrestricted_indices.push(order);
                        }
                    }
                }
            } else if has_cp {
                plain_cp_sets.push(&entry.subset_definition.codepoints);
            } else {
                index.has_unconditional_leaf = true;
            }
        }

        index.plain_cp_union = union_int_sets(plain_cp_sets);
        index.plain_cp_summary = CodepointSummary::from_int_set(&index.plain_cp_union);
        index.ds_and_cp_union = union_int_sets(ds_and_cp_sets);
        index.ds_and_cp_summary = CodepointSummary::from_int_set(&index.ds_and_cp_union);
        if !index.feature_has_empty_cp {
            index.feature_cp_union = union_int_sets(feature_cp_sets);
            index.feature_cp_summary = CodepointSummary::from_int_set(&index.feature_cp_union);
        }
        normalize_axis_ranges(&mut index.ds_only_union);
        index.feature_union.sort_unstable();
        index.feature_union.dedup();

        if has_non_ignored_parents {
            index.build_parent_buckets(entries);
        }

        index
    }

    fn build_parent_buckets(&mut self, entries: &[Entry]) {
        // Compute sound necessary conditions for every entry in topological order
        // (decode_entries enforces `child_index < order`).
        let mut cp_req: Vec<CpNecessity> = Vec::with_capacity(entries.len());
        let mut feat_req: Vec<FeatNecessity> = Vec::with_capacity(entries.len());
        let mut ds_unrestricted: Vec<bool> = Vec::with_capacity(entries.len());

        for (i, entry) in entries.iter().enumerate() {
            let self_cp = if entry.subset_definition.codepoints.is_empty() {
                CpNecessity::Unrestricted
            } else {
                CpNecessity::EntryRef(i)
            };
            let self_feat = match &entry.subset_definition.feature_tags.0 {
                FeatureSetInner::Set(tags) if !tags.is_empty() => {
                    FeatNecessity::Restricted(tags.to_vec())
                }
                _ => FeatNecessity::Unrestricted,
            };
            let self_ds_unrestricted = entry.subset_definition.design_space.is_empty();

            if entry.child_indices.is_empty() || !entry.child_indices.iter().all(|&c| c < i) {
                cp_req.push(self_cp);
                feat_req.push(self_feat);
                ds_unrestricted.push(self_ds_unrestricted);
                continue;
            }

            let children_cp = if !matches!(self_cp, CpNecessity::Unrestricted) {
                CpNecessity::Unrestricted
            } else if entry.conjunctive_child_match {
                let mut best: Option<usize> = None;
                for &c in &entry.child_indices {
                    if !matches!(cp_req[c], CpNecessity::Unrestricted) {
                        best = Some(c);
                        break;
                    }
                }
                match best {
                    None => CpNecessity::Unrestricted,
                    Some(c) => match &cp_req[c] {
                        CpNecessity::Unrestricted => CpNecessity::Unrestricted,
                        CpNecessity::EntryRef(idx) => CpNecessity::EntryRef(*idx),
                        CpNecessity::Owned(set) => CpNecessity::Owned(set.clone()),
                    },
                }
            } else if entry
                .child_indices
                .iter()
                .any(|&c| matches!(cp_req[c], CpNecessity::Unrestricted))
            {
                CpNecessity::Unrestricted
            } else {
                let set = union_int_sets(entry.child_indices.iter().map(|&c| match &cp_req[c] {
                    CpNecessity::EntryRef(idx) => &entries[*idx].subset_definition.codepoints,
                    CpNecessity::Owned(st) => st,
                    CpNecessity::Unrestricted => unreachable!(),
                }));
                CpNecessity::Owned(set)
            };

            let children_feat = if !matches!(self_feat, FeatNecessity::Unrestricted) {
                FeatNecessity::Unrestricted
            } else if entry.conjunctive_child_match {
                entry
                    .child_indices
                    .iter()
                    .find_map(|&c| match &feat_req[c] {
                        FeatNecessity::Restricted(tags) => {
                            Some(FeatNecessity::Restricted(tags.clone()))
                        }
                        FeatNecessity::Unrestricted => None,
                    })
                    .unwrap_or(FeatNecessity::Unrestricted)
            } else if entry
                .child_indices
                .iter()
                .any(|&c| matches!(feat_req[c], FeatNecessity::Unrestricted))
            {
                FeatNecessity::Unrestricted
            } else {
                let mut tags = Vec::new();
                for &c in &entry.child_indices {
                    if let FeatNecessity::Restricted(child_tags) = &feat_req[c] {
                        tags.extend_from_slice(child_tags);
                    }
                }
                tags.sort_unstable();
                tags.dedup();
                FeatNecessity::Restricted(tags)
            };

            let children_ds_unrestricted = if entry.conjunctive_child_match {
                entry.child_indices.iter().all(|&c| ds_unrestricted[c])
            } else {
                entry.child_indices.iter().any(|&c| ds_unrestricted[c])
            };

            let final_cp = match self_cp {
                CpNecessity::Unrestricted => children_cp,
                other => other,
            };
            let final_feat = match self_feat {
                FeatNecessity::Unrestricted => children_feat,
                other => other,
            };
            let final_ds_unrestricted = self_ds_unrestricted && children_ds_unrestricted;

            cp_req.push(final_cp);
            feat_req.push(final_feat);
            ds_unrestricted.push(final_ds_unrestricted);
        }

        let mut parent_cp_sets: Vec<&IntSet<u32>> = Vec::new();
        for (i, entry) in entries.iter().enumerate() {
            if entry.ignored || entry.child_indices.is_empty() {
                continue;
            }
            match &feat_req[i] {
                FeatNecessity::Restricted(tags) => {
                    self.parent_feature_union.extend_from_slice(tags);
                    self.parent_feature_gated_indices.push(i);
                }
                FeatNecessity::Unrestricted => match &cp_req[i] {
                    CpNecessity::EntryRef(idx) => {
                        parent_cp_sets.push(&entries[*idx].subset_definition.codepoints);
                        self.parent_cp_gated_indices.push(i);
                    }
                    CpNecessity::Owned(set) => {
                        parent_cp_sets.push(set);
                        self.parent_cp_gated_indices.push(i);
                    }
                    CpNecessity::Unrestricted => {
                        if !ds_unrestricted[i] {
                            self.parent_ds_gated_indices.push(i);
                        } else {
                            self.parent_unrestricted_indices.push(i);
                        }
                    }
                },
            }
        }

        self.parent_cp_union = union_int_sets(parent_cp_sets);
        self.parent_cp_summary = CodepointSummary::from_int_set(&self.parent_cp_union);
        self.parent_feature_union.sort_unstable();
        self.parent_feature_union.dedup();
    }
}

#[derive(Clone, Debug)]
struct IftTable {
    tag: IftTableTag,
    entries: Vec<Entry>,
    index: OnceLock<IftTableIndex>,
}

impl PatchMap {
    /// Decodes the IFT and IFTX patch mappings found in `font`.
    pub fn new(font: &FontRef) -> Result<PatchMap, ReadError> {
        Ok(PatchMap {
            tables: [
                font.data_for_tag(IFT_TAG)
                    .map(|data| IftTable::new(data, IftTableTag::Ift))
                    .transpose()?,
                font.data_for_tag(IFTX_TAG)
                    .map(|data| IftTable::new(data, IftTableTag::Iftx))
                    .transpose()?,
            ],
        })
    }

    /// Find the set of patches which intersect the specified subset definition.
    ///
    /// If you only need to check if there are any patches, use
    /// [`PatchMap::has_intersecting_patches`] for better performance.
    pub fn intersecting_patches(
        &self,
        subset_definition: &SubsetDefinition,
    ) -> Result<Vec<PatchMapEntry>, ReadError> {
        let mut result: Vec<PatchMapEntry> = vec![];

        for table in self.tables() {
            table.add_intersecting_patches(subset_definition, &mut result)?;
        }

        Ok(result)
    }

    /// Returns true if [`PatchMap::intersecting_patches`] will return any patches.
    ///
    /// ```
    /// # use incremental_font_transfer::patchmap::{PatchMap, SubsetDefinition};
    /// # use read_fonts::{FontRef, ReadError};
    /// # fn example(font: &FontRef, subset_definition: &SubsetDefinition) -> Result<(), ReadError> {
    /// let patch_map = PatchMap::new(&font)?;
    /// let patches = patch_map.intersecting_patches(&subset_definition)?;
    /// assert_eq!(
    ///     patch_map.has_intersecting_patches(&subset_definition),
    ///     !patches.is_empty()
    /// );
    /// # Ok(())
    /// # }
    /// ```
    pub fn has_intersecting_patches(&self, subset_definition: &SubsetDefinition) -> bool {
        let query = OwnedQuery(subset_definition);
        self.has_intersecting_patches_impl(&query)
    }

    /// Returns true if [`PatchMap::intersecting_patches`] will return any patches for the
    /// given borrowed [`SubsetQuery`].
    ///
    /// Unlike [`PatchMap::has_intersecting_patches`], this avoids constructing a
    /// [`SubsetDefinition`] and performs zero heap allocations on tables without large
    /// (>1024 entry) active child graphs.
    pub fn has_intersecting_patches_for(&self, query: &SubsetQuery<'_>) -> bool {
        let borrowed = BorrowedQuery::new(query);
        self.has_intersecting_patches_impl(&borrowed)
    }

    fn has_intersecting_patches_impl<Q: QueryView>(&self, query: &Q) -> bool {
        self.tables()
            .any(|table| table.has_intersecting_patches_impl(query))
    }

    /// Iterates over the mapping tables present in the font, "IFT" before "IFTX".
    fn tables(&self) -> impl Iterator<Item = &IftTable> {
        self.tables.iter().filter_map(Option::as_ref)
    }
}

/// A borrowed, zero-allocation subset query for [`PatchMap::has_intersecting_patches_for`]
/// and [`SafeSubsetCache::has_intersecting_patches_for`].
///
/// Input slices do not need to be sorted or deduplicated.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SubsetQuery<'a> {
    pub codepoints: &'a [u32],
    pub feature_tags: &'a [Tag],
    pub design_space: &'a [(Tag, Fixed)],
}

impl<'a> SubsetQuery<'a> {
    /// Creates a new borrowed subset query from slices of codepoints, feature tags, and
    /// axis coordinate points.
    pub const fn new(
        codepoints: &'a [u32],
        feature_tags: &'a [Tag],
        design_space: &'a [(Tag, Fixed)],
    ) -> Self {
        Self {
            codepoints,
            feature_tags,
            design_space,
        }
    }

    /// Creates a borrowed subset query containing only codepoints.
    pub const fn codepoints(codepoints: &'a [u32]) -> Self {
        Self {
            codepoints,
            feature_tags: &[],
            design_space: &[],
        }
    }
}

trait QueryView {
    fn intersects_codepoints_non_empty(&self, summary: CodepointSummary, set: &IntSet<u32>)
        -> bool;
    fn intersects_entry_codepoints(&self, entry: &Entry) -> bool;
    fn is_features_empty(&self) -> bool;
    fn is_features_all(&self) -> bool;
    fn intersects_sorted_features(&self, sorted_tags: &[Tag]) -> bool;
    fn is_design_space_empty(&self) -> bool;
    fn is_design_space_all(&self) -> bool;
    fn intersects_sorted_design_space(&self, sorted_ranges: &[AxisRange]) -> bool;
}

struct OwnedQuery<'a>(&'a SubsetDefinition);

impl QueryView for OwnedQuery<'_> {
    #[inline(always)]
    fn intersects_codepoints_non_empty(
        &self,
        _summary: CodepointSummary,
        set: &IntSet<u32>,
    ) -> bool {
        set.intersects_set(&self.0.codepoints)
    }

    #[inline(always)]
    fn intersects_entry_codepoints(&self, entry: &Entry) -> bool {
        entry.subset_definition.codepoints.is_empty()
            || entry
                .subset_definition
                .codepoints
                .intersects_set(&self.0.codepoints)
    }

    #[inline(always)]
    fn is_features_empty(&self) -> bool {
        self.0.feature_tags.is_empty()
    }

    #[inline(always)]
    fn is_features_all(&self) -> bool {
        self.0.feature_tags.is_all()
    }

    #[inline(always)]
    fn intersects_sorted_features(&self, sorted_tags: &[Tag]) -> bool {
        self.0.feature_tags.intersects_sorted(sorted_tags)
    }

    #[inline(always)]
    fn is_design_space_empty(&self) -> bool {
        self.0.design_space.is_empty()
    }

    #[inline(always)]
    fn is_design_space_all(&self) -> bool {
        self.0.design_space.is_all()
    }

    #[inline(always)]
    fn intersects_sorted_design_space(&self, sorted_ranges: &[AxisRange]) -> bool {
        self.0.design_space.intersects_sorted(sorted_ranges)
    }
}

struct BorrowedQuery<'a> {
    query: &'a SubsetQuery<'a>,
    ascii_mask: u128,
    has_non_ascii: bool,
}

impl<'a> BorrowedQuery<'a> {
    #[inline]
    fn new(query: &'a SubsetQuery<'a>) -> Self {
        let mut words = [0u64; 2];
        let mut has_non_ascii = false;
        for &cp in query.codepoints {
            if cp < 128 {
                words[(cp >> 6) as usize] |= 1u64 << (cp & 63);
            } else {
                has_non_ascii = true;
            }
        }
        let ascii_mask = u128::from(words[0]) | (u128::from(words[1]) << 64);
        Self {
            query,
            ascii_mask,
            has_non_ascii,
        }
    }
}

impl QueryView for BorrowedQuery<'_> {
    #[inline(always)]
    fn intersects_codepoints_non_empty(
        &self,
        summary: CodepointSummary,
        set: &IntSet<u32>,
    ) -> bool {
        if (summary.ascii_mask & self.ascii_mask) != 0 {
            return true;
        }
        if !summary.has_non_ascii || !self.has_non_ascii {
            return false;
        }
        self.query
            .codepoints
            .iter()
            .any(|&cp| cp >= 128 && set.contains(cp))
    }

    #[inline(always)]
    fn intersects_entry_codepoints(&self, entry: &Entry) -> bool {
        let set = &entry.subset_definition.codepoints;
        set.is_empty() || self.query.codepoints.iter().any(|&cp| set.contains(cp))
    }

    #[inline(always)]
    fn is_features_empty(&self) -> bool {
        self.query.feature_tags.is_empty()
    }

    #[inline(always)]
    fn is_features_all(&self) -> bool {
        false
    }

    #[inline(always)]
    fn intersects_sorted_features(&self, sorted_tags: &[Tag]) -> bool {
        slice_intersects_sorted_tags(self.query.feature_tags, sorted_tags)
    }

    #[inline(always)]
    fn is_design_space_empty(&self) -> bool {
        self.query.design_space.is_empty()
    }

    #[inline(always)]
    fn is_design_space_all(&self) -> bool {
        false
    }

    #[inline(always)]
    fn intersects_sorted_design_space(&self, sorted_ranges: &[AxisRange]) -> bool {
        axis_ranges_intersect_points(sorted_ranges, self.query.design_space)
    }
}

/// A monotone cache that accelerates repeated [`PatchMap::has_intersecting_patches`]
/// and [`PatchMap::has_intersecting_patches_for`] queries that return `false`.
///
/// Because IFT patch map intersection (including conjunctive Format 2 child graphs) is
/// strictly monotone, once a superset `S` is verified to have no intersecting patches,
/// any subset `R ⊆ S` is guaranteed to also have no intersecting patches.
///
/// A `SafeSubsetCache` is tied to a single [`PatchMap`] instance. Call
/// [`SafeSubsetCache::clear`] (or create a new cache) whenever the font is patched and
/// a new [`PatchMap`] is constructed.
#[derive(Clone, Debug, Default)]
pub struct SafeSubsetCache {
    safe_subset: SubsetDefinition,
    safe_ascii_mask: u128,
    safe_has_non_ascii: bool,
    verified: bool,
}

impl SafeSubsetCache {
    /// Creates a new empty safe-subset cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// Clears all cached safe-subset state while retaining allocated capacity.
    ///
    /// Must be called whenever the associated [`PatchMap`] changes (e.g. after applying patches).
    pub fn clear(&mut self) {
        self.safe_subset.clear();
        self.safe_ascii_mask = 0;
        self.safe_has_non_ascii = false;
        self.verified = false;
    }

    /// Returns true if [`PatchMap::intersecting_patches`] will return any patches for
    /// `subset_definition`, using and updating the cached monotone safe superset.
    pub fn has_intersecting_patches(
        &mut self,
        patch_map: &PatchMap,
        subset_definition: &SubsetDefinition,
    ) -> bool {
        if self.verified && self.is_superset_of(subset_definition) {
            return false;
        }

        if !self.verified {
            if !patch_map.has_intersecting_patches(subset_definition) {
                self.safe_subset = subset_definition.clone();
                self.refresh_codepoint_summary();
                self.verified = true;
                return false;
            }
            return true;
        }

        // Verify the union `safe_subset ∪ subset_definition` before growing `safe_subset`,
        // preserving 100% soundness for conjunctive entries and cross-dimension conjunctions.
        let mut candidate = self.safe_subset.clone();
        candidate.union(subset_definition);
        if !patch_map.has_intersecting_patches(&candidate) {
            self.safe_subset = candidate;
            self.refresh_codepoint_summary();
            return false;
        }

        patch_map.has_intersecting_patches(subset_definition)
    }

    /// Returns true if [`PatchMap::intersecting_patches`] will return any patches for the
    /// borrowed `query`, using and updating the cached monotone safe superset with zero
    /// heap allocations on cache hits.
    pub fn has_intersecting_patches_for(
        &mut self,
        patch_map: &PatchMap,
        query: &SubsetQuery<'_>,
    ) -> bool {
        let borrowed = BorrowedQuery::new(query);
        if self.verified && self.is_superset_of_borrowed(&borrowed) {
            return false;
        }

        if !self.verified {
            if !patch_map.has_intersecting_patches_impl(&borrowed) {
                self.safe_subset.clear();
                self.safe_subset
                    .codepoints
                    .extend_unsorted(query.codepoints.iter().copied());
                self.safe_subset
                    .feature_tags
                    .extend(query.feature_tags.iter().copied());
                self.safe_subset
                    .design_space
                    .extend(query.design_space.iter().map(|&(t, v)| (t, v..=v)));
                self.safe_ascii_mask = borrowed.ascii_mask;
                self.safe_has_non_ascii = borrowed.has_non_ascii;
                self.verified = true;
                return false;
            }
            return true;
        }

        let mut candidate = self.safe_subset.clone();
        candidate
            .codepoints
            .extend_unsorted(query.codepoints.iter().copied());
        candidate
            .feature_tags
            .extend(query.feature_tags.iter().copied());
        candidate
            .design_space
            .extend(query.design_space.iter().map(|&(t, v)| (t, v..=v)));
        if !patch_map.has_intersecting_patches(&candidate) {
            self.safe_subset = candidate;
            if self.safe_subset.codepoints.is_inverted() {
                self.safe_ascii_mask = 0;
                self.safe_has_non_ascii = true;
            } else {
                self.safe_ascii_mask |= borrowed.ascii_mask;
                self.safe_has_non_ascii |= borrowed.has_non_ascii;
            }
            return false;
        }

        patch_map.has_intersecting_patches_impl(&borrowed)
    }

    fn refresh_codepoint_summary(&mut self) {
        if self.safe_subset.codepoints.is_inverted() {
            self.safe_ascii_mask = 0;
            self.safe_has_non_ascii = true;
        } else {
            let summary = CodepointSummary::from_int_set(&self.safe_subset.codepoints);
            self.safe_ascii_mask = summary.ascii_mask;
            self.safe_has_non_ascii = summary.has_non_ascii;
        }
    }

    fn is_superset_of(&self, subset_definition: &SubsetDefinition) -> bool {
        subset_definition
            .codepoints
            .is_subset(&self.safe_subset.codepoints)
            && subset_definition
                .feature_tags
                .is_subset(&self.safe_subset.feature_tags)
            && subset_definition
                .design_space
                .is_subset(&self.safe_subset.design_space)
    }

    fn is_superset_of_borrowed(&self, borrowed: &BorrowedQuery<'_>) -> bool {
        // 1. Codepoints
        if self.safe_subset.codepoints.is_inverted() {
            if borrowed
                .query
                .codepoints
                .iter()
                .any(|&cp| !self.safe_subset.codepoints.contains(cp))
            {
                return false;
            }
        } else {
            if (borrowed.ascii_mask & !self.safe_ascii_mask) != 0 {
                return false;
            }
            if borrowed.has_non_ascii
                && (!self.safe_has_non_ascii
                    || borrowed
                        .query
                        .codepoints
                        .iter()
                        .any(|&cp| cp >= 128 && !self.safe_subset.codepoints.contains(cp)))
            {
                return false;
            }
        }

        // 2. Features
        if !self
            .safe_subset
            .feature_tags
            .contains_all(borrowed.query.feature_tags)
        {
            return false;
        }

        // 3. Design space
        self.safe_subset
            .design_space
            .contains_all_points(borrowed.query.design_space)
    }
}

/// Find the set of patches which intersect the specified subset definition.
#[deprecated(
    since = "0.9.0",
    note = "Use PatchMap::new(font)?.intersecting_patches(subset_definition) instead."
)]
pub fn intersecting_patches(
    font: &FontRef,
    subset_definition: &SubsetDefinition,
) -> Result<Vec<PatchMapEntry>, ReadError> {
    PatchMap::new(font)?.intersecting_patches(subset_definition)
}

#[derive(Clone, Default)]
struct EntryCaches {
    // If the entry intersects or `None` if it has not been computing.
    intersects: Option<bool>,
    // The coverage for the intersection or `None` if there is no subset.
    coverage: Option<SubsetDefinition>,
}

struct EntryIntersectionCache<'a> {
    target_subset_definition: &'a SubsetDefinition,
    // The entries that we are inspecting.
    entries: &'a [Entry],
    // Storage for cached values for entries. Initialized to have the same length as `entries`.
    cache: Vec<EntryCaches>,
}

impl<'a> EntryIntersectionCache<'a> {
    fn new(
        entries: &'a [Entry],
        target_subset_definition: &'a SubsetDefinition,
    ) -> EntryIntersectionCache<'a> {
        EntryIntersectionCache {
            target_subset_definition,
            entries,
            cache: vec![EntryCaches::default(); entries.len()],
        }
    }

    /// Returns true if the target_subset_definition intersects the entry at index.
    ///
    /// # TODO
    ///
    /// Determine what to do when `index` is invalid. This should not happen in well-formed fonts,
    /// but `compute_intersection` may discover a child index that is out of bounds.
    fn intersects(&mut self, index: usize) -> bool {
        if let Some(EntryCaches {
            intersects: Some(result),
            ..
        }) = self.cache.get(index)
        {
            return *result;
        }

        let Some(entry) = self.entries.get(index) else {
            return false;
        };

        let result = self.compute_intersection(entry);
        if let Some(cache) = self.cache.get_mut(index) {
            cache.intersects = Some(result);
        }
        result
    }

    fn compute_intersection(&mut self, entry: &Entry) -> bool {
        // See: https://w3c.github.io/IFT/Overview.html#abstract-opdef-check-entry-intersection
        if !entry.intersects(self.target_subset_definition) {
            return false;
        }

        if entry.child_indices.is_empty() {
            return true;
        }

        if entry.conjunctive_child_match {
            self.all_children_intersect(entry)
        } else {
            self.some_children_intersect(entry)
        }
    }

    fn all_children_intersect(&mut self, entry: &Entry) -> bool {
        for child_index in entry.child_indices.iter() {
            if !self.intersects(*child_index) {
                return false;
            }
        }
        true
    }

    fn some_children_intersect(&mut self, entry: &Entry) -> bool {
        for child_index in entry.child_indices.iter() {
            if self.intersects(*child_index) {
                return true;
            }
        }
        false
    }

    /// Returns the intersection of target_subset_definition and the union of entry and all of its descendants.
    fn coverage_intersection(&mut self, index: usize) -> Result<&SubsetDefinition, ReadError> {
        Self::coverage_intersection_impl(
            self.entries,
            self.target_subset_definition,
            index,
            &mut self.cache,
        )
        .ok_or(ReadError::OutOfBounds)
    }

    /// Returns None if `index` is out of range.
    fn coverage_intersection_impl<'b>(
        entries: &[Entry],
        target_subset_definition: &SubsetDefinition,
        index: usize,
        cache: &'b mut [EntryCaches],
    ) -> Option<&'b SubsetDefinition> {
        if cache.get(index)?.coverage.is_some() {
            return cache[index].coverage.as_ref();
        }

        let entry = entries.get(index)?;

        let mut self_intersection = entry
            .subset_definition
            .intersection(target_subset_definition);
        for child_index in entry.child_indices.iter() {
            let subset = Self::coverage_intersection_impl(
                entries,
                target_subset_definition,
                *child_index,
                cache,
            )?;
            self_intersection.union(subset);
        }

        Some(cache.get_mut(index)?.coverage.insert(self_intersection))
    }
}

#[derive(Clone, Copy, Default)]
#[repr(u8)]
enum EntryIntersectionState {
    #[default]
    Unknown = 0,
    False = 1,
    True = 2,
}

/// Compact memoized intersection evaluator used by [`IftTable::has_intersecting_patches_impl`]
/// when entries reference child entries, avoiding per-entry `Option<SubsetDefinition>` storage.
struct EntryIntersectionBoolCache<'a, Q: QueryView> {
    query: &'a Q,
    entries: &'a [Entry],
    cache: &'a mut [EntryIntersectionState],
}

impl<'a, Q: QueryView> EntryIntersectionBoolCache<'a, Q> {
    #[inline(always)]
    fn intersects_entry(&mut self, index: usize, entry: &Entry) -> bool {
        match self.cache.get(index).copied() {
            Some(EntryIntersectionState::False) => return false,
            Some(EntryIntersectionState::True) => return true,
            Some(EntryIntersectionState::Unknown) | None => {}
        }

        // See: https://w3c.github.io/IFT/Overview.html#abstract-opdef-check-entry-intersection
        let result = if !entry.intersects_query(self.query) {
            false
        } else if entry.child_indices.is_empty() {
            true
        } else {
            self.children_intersect(entry)
        };

        if let Some(slot) = self.cache.get_mut(index) {
            *slot = if result {
                EntryIntersectionState::True
            } else {
                EntryIntersectionState::False
            };
        }
        result
    }

    fn intersects(&mut self, index: usize) -> bool {
        let Some(entry) = self.entries.get(index) else {
            return false;
        };
        self.intersects_entry(index, entry)
    }

    #[inline(never)]
    fn children_intersect(&mut self, entry: &Entry) -> bool {
        if entry.conjunctive_child_match {
            entry
                .child_indices
                .iter()
                .all(|&child_index| self.intersects(child_index))
        } else {
            entry
                .child_indices
                .iter()
                .any(|&child_index| self.intersects(child_index))
        }
    }
}

impl IftTable {
    fn new(data: FontData, tag: fn(CompatibilityId) -> IftTableTag) -> Result<IftTable, ReadError> {
        let map = IftPatchMap::read(data)?;
        match map.format() {
            2 => {}
            format => return Err(ReadError::InvalidFormat(format.into())),
        }
        let id = map.compatibility_id();
        let entries = Self::decode_entries(&map)?;
        Ok(Self::from_entries(tag(id), entries))
    }

    fn from_entries(tag: IftTableTag, entries: Vec<Entry>) -> Self {
        IftTable {
            tag,
            entries,
            index: OnceLock::new(),
        }
    }

    fn index(&self) -> &IftTableIndex {
        self.index
            .get_or_init(|| IftTableIndex::build(&self.entries))
    }

    fn has_intersecting_patches_impl<Q: QueryView>(&self, query: &Q) -> bool {
        let idx = self.index();
        if idx.has_unconditional_leaf {
            return true;
        }

        // 1. Plain codepoint leaves (exact equivalence)
        if !idx.plain_cp_union.is_empty()
            && query.intersects_codepoints_non_empty(idx.plain_cp_summary, &idx.plain_cp_union)
        {
            return true;
        }

        // 2. Design-space-only leaves (exact equivalence)
        if !idx.ds_only_union.is_empty() && query.intersects_sorted_design_space(&idx.ds_only_union)
        {
            return true;
        }

        // 3. Design-space + codepoints leaves
        if !idx.ds_and_cp_indices.is_empty()
            && !query.is_design_space_empty()
            && query.intersects_codepoints_non_empty(idx.ds_and_cp_summary, &idx.ds_and_cp_union)
        {
            for &order in &idx.ds_and_cp_indices {
                if self.entries[order].intersects_query(query) {
                    return true;
                }
            }
        }

        // 4. Feature-gated leaves
        if !idx.feature_gated_indices.is_empty()
            && query.intersects_sorted_features(&idx.feature_union)
            && (idx.feature_has_empty_cp
                || query
                    .intersects_codepoints_non_empty(idx.feature_cp_summary, &idx.feature_cp_union))
        {
            for &order in &idx.feature_gated_indices {
                if self.entries[order].intersects_query(query) {
                    return true;
                }
            }
        }

        // 5. Parent entries (with child indices), pre-filtered by bottom-up necessary conditions.
        let check_unrestricted = !idx.parent_unrestricted_indices.is_empty();
        let check_ds = !idx.parent_ds_gated_indices.is_empty() && !query.is_design_space_empty();
        let check_cp = !idx.parent_cp_gated_indices.is_empty()
            && query.intersects_codepoints_non_empty(idx.parent_cp_summary, &idx.parent_cp_union);
        let check_feat = !idx.parent_feature_gated_indices.is_empty()
            && query.intersects_sorted_features(&idx.parent_feature_union);

        if check_unrestricted || check_ds || check_cp || check_feat {
            return self.has_intersecting_parents(
                query,
                idx,
                check_unrestricted,
                check_ds,
                check_cp,
                check_feat,
            );
        }

        false
    }

    #[inline(never)]
    fn has_intersecting_parents<Q: QueryView>(
        &self,
        query: &Q,
        idx: &IftTableIndex,
        check_unrestricted: bool,
        check_ds: bool,
        check_cp: bool,
        check_feat: bool,
    ) -> bool {
        let len = self.entries.len();
        if len <= 256 {
            let mut stack_cache = [EntryIntersectionState::Unknown; 256];
            self.has_intersecting_parents_with_cache(
                query,
                idx,
                &mut stack_cache[..len],
                check_unrestricted,
                check_ds,
                check_cp,
                check_feat,
            )
        } else if len <= 1024 {
            let mut stack_cache = [EntryIntersectionState::Unknown; 1024];
            self.has_intersecting_parents_with_cache(
                query,
                idx,
                &mut stack_cache[..len],
                check_unrestricted,
                check_ds,
                check_cp,
                check_feat,
            )
        } else {
            let mut heap_cache = vec![EntryIntersectionState::Unknown; len];
            self.has_intersecting_parents_with_cache(
                query,
                idx,
                &mut heap_cache,
                check_unrestricted,
                check_ds,
                check_cp,
                check_feat,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn has_intersecting_parents_with_cache<Q: QueryView>(
        &self,
        query: &Q,
        idx: &IftTableIndex,
        cache: &mut [EntryIntersectionState],
        check_unrestricted: bool,
        check_ds: bool,
        check_cp: bool,
        check_feat: bool,
    ) -> bool {
        let mut entry_intersection_cache = EntryIntersectionBoolCache {
            query,
            entries: &self.entries,
            cache,
        };
        let buckets: [(bool, &[usize]); 4] = [
            (check_unrestricted, &idx.parent_unrestricted_indices),
            (check_ds, &idx.parent_ds_gated_indices),
            (check_cp, &idx.parent_cp_gated_indices),
            (check_feat, &idx.parent_feature_gated_indices),
        ];
        for (active, indices) in buckets {
            if !active {
                continue;
            }
            for &order in indices {
                if entry_intersection_cache.intersects_entry(order, &self.entries[order]) {
                    return true;
                }
            }
        }
        false
    }

    fn add_intersecting_patches(
        &self,
        subset_definition: &SubsetDefinition,
        patches: &mut Vec<PatchMapEntry>,
    ) -> Result<(), ReadError> {
        let mut entry_intersection_cache =
            EntryIntersectionCache::new(&self.entries, subset_definition);

        let mut application_bit_indices: HashMap<PatchUrl, ApplicativeBitIndices> =
            Default::default();
        let new_patches_first_index = patches.len();

        for (order, e) in self.entries.iter().enumerate() {
            if e.ignored {
                continue;
            }

            if !entry_intersection_cache.intersects(order) {
                continue;
            }

            // for invalidating keyed patches we need to record information about
            // intersection size to use later for patch selection. Only the first
            // url in an entry needs to be updated because only the first url is
            // used for selection.
            let intersection_info = if e.format.is_invalidating() {
                let subset = entry_intersection_cache.coverage_intersection(order)?;
                IntersectionInfo::from_subset(subset, order)
            } else {
                // non-invalidating entries still require information on entry order so just record that.
                IntersectionInfo::from_order(order)
            };

            patches.push(e.url.clone().into_entry(
                e.preload_urls.to_vec(),
                self.tag.clone(),
                e.format,
                intersection_info,
            ));

            match application_bit_indices.entry(e.url.clone()) {
                hash_map::Entry::Occupied(mut occupied) => {
                    occupied.get_mut().insert(e.application_flag_bit_index);
                }
                hash_map::Entry::Vacant(vacant) => {
                    vacant.insert(ApplicativeBitIndices::one(e.application_flag_bit_index));
                }
            }
        }

        // In format 2 there may be non intersected entries that have urls
        // that are the same as other intersected entries. We need to record
        // the application bit indices for these
        //
        // So reloop through all decoded entries and collect the indices for
        // any which match an intersected entry.
        for e in self.entries.iter().filter(|e| !e.ignored) {
            if let Some(indices) = application_bit_indices.get_mut(&e.url) {
                indices.insert(e.application_flag_bit_index);
            }
        }

        // Lastly copy the aggregated application bit indices back into
        // the individual patch map entries.
        let new_patches = &mut patches[new_patches_first_index..];
        // We modify a application_bit_indices for each newly added patch. If the number of
        // application_bit_indices is the same as the number of new patches, then the mapping from patch
        // to application_bit_indices key is 1:1.
        let has_unique_patch_urls = application_bit_indices.len() == new_patches.len();
        for p in new_patches {
            if has_unique_patch_urls {
                p.application_bit_indices =
                    application_bit_indices.remove(&p.url).unwrap_or_default();
            } else {
                p.application_bit_indices = application_bit_indices
                    .get(&p.url)
                    .cloned()
                    .unwrap_or_default();
            }
        }

        Ok(())
    }

    fn decode_entries(map: &IftPatchMap) -> Result<Vec<Entry>, ReadError> {
        let url_template = map.url_template();
        let entries_data = map.entries()?.entry_data();
        let default_encoding = PatchFormat::from_format_number(map.default_patch_format())?;
        let mut entries_data = FontData::new(entries_data);
        let mut entry_start_byte = map.entries_offset().to_u32() as usize;

        let mut id_string_data = map
            .entry_id_string_data()
            .transpose()?
            .map(|table| table.id_data())
            .map(Cursor::new);

        let mut last_entry_id = if id_string_data.is_none() {
            PatchId::Numeric(0)
        } else {
            PatchId::String(vec![])
        };

        let entry_count = map.entry_count().to_u32();
        // Reserve the space required for most fonts. However, we cap at 100_00 to prevent a
        // malicious font from reserving u24::MAX entries (~3.625GiB) and limit it to at most
        // ~22MiB. 100,000 is more entries than a normal IFT font would need.
        let entries_cap = (entry_count as usize).min(100_000);
        let mut entries = Vec::<Entry>::with_capacity(entries_cap);
        for _ in 0..entry_count {
            let consumed_bytes;
            (entries_data, consumed_bytes) = EntryDecoder {
                data: entries_data,
                data_start_index: entry_start_byte,
                url_template,
                default_format: default_encoding,
                id_string_data: &mut id_string_data,
                last_entry_id: &mut last_entry_id,
                entries: &mut entries,
            }
            .decode_next()?;
            entry_start_byte += consumed_bytes;
        }

        Ok(entries)
    }
}

struct EntryDecoder<'a, 'b> {
    data: FontData<'a>,
    data_start_index: usize,
    url_template: &'a [u8],
    default_format: PatchFormat,
    id_string_data: &'b mut Option<Cursor<&'a [u8]>>,
    last_entry_id: &'b mut PatchId,
    entries: &'b mut Vec<Entry>,
}

impl<'a, 'b> EntryDecoder<'a, 'b> {
    fn decode_next(self) -> Result<(FontData<'a>, usize), ReadError> {
        let entry_data = EntryData::read(self.data)?;

        // Record the index of the bit which when set causes this entry to be ignored.
        // See: https://w3c.github.io/IFT/Overview.html#mapping-entry-formatflags
        let mut entry: Entry =
            Entry::base_entry(self.default_format, (self.data_start_index as u32 * 8) + 6);

        // Features
        if let Some(features) = entry_data.feature_tags() {
            entry
                .subset_definition
                .feature_tags
                .extend(features.iter().map(|t| t.get()));
        }

        // Copy indices
        if let (Some(child_indices), Some(match_mode)) = (
            entry_data.child_indices(),
            entry_data.match_mode_and_count(),
        ) {
            let max_index = self.entries.len();
            let it = child_indices.iter().map(|v| Into::<usize>::into(v.get()));
            for i in it.clone() {
                if i >= max_index {
                    return Err(ReadError::MalformedData(
                        "Child index must refer to only prior entries.",
                    ));
                }
            }
            entry.child_indices = it.collect();
            entry.conjunctive_child_match = match_mode.conjunctive_match();
        }

        // Design space
        if let Some(design_space_segments) = entry_data.design_space_segments() {
            let mut design_space = DesignSpace::empty();

            for dss in design_space_segments {
                if dss.start() > dss.end() {
                    return Err(ReadError::MalformedData(
                        "Design space segment start > end.",
                    ));
                }
                design_space.insert(dss.axis_tag(), dss.start()..=dss.end());
            }

            entry.subset_definition.design_space = design_space;
        }

        // Entry ID
        let (entry_deltas, trailing_data) = if self.id_string_data.is_some() {
            decode_entry_deltas::<true>(entry_data.format_flags(), entry_data.trailing_data())?
        } else {
            decode_entry_deltas::<false>(entry_data.format_flags(), entry_data.trailing_data())?
        };

        // Encoding
        let (patch_format, trailing_data) =
            decode_patch_format(entry_data.format_flags(), trailing_data)?;
        entry.format = patch_format.unwrap_or(self.default_format);

        // We now have info information to generate the associated urls.
        entry.populate_urls(
            self.url_template,
            entry_deltas,
            self.last_entry_id,
            self.id_string_data,
        )?;

        // Codepoints
        let (codepoints, trailing_data) =
            decode_codepoints(entry_data.format_flags(), trailing_data)?;
        if entry.subset_definition.codepoints.is_empty() {
            // as an optimization move the existing set instead of copying it in if possible.
            entry.subset_definition.codepoints = codepoints;
        } else {
            entry.subset_definition.codepoints.union(&codepoints);
        }

        // Ignored
        entry.ignored = entry_data
            .format_flags()
            .contains(EntryFormatFlags::IGNORED);

        self.entries.push(entry);

        let consumed_bytes = entry_data.trailing_data_byte_range().end - trailing_data.len();
        Ok((FontData::new(trailing_data), consumed_bytes))
    }
}

fn new_entry_id(
    delta_or_length: Option<i32>,
    last_id: &PatchId,
    id_string_data: &mut Option<Cursor<&[u8]>>,
) -> Result<PatchId, ReadError> {
    let Some(id_string_data) = id_string_data else {
        let last_entry_index = match last_id {
            PatchId::Numeric(index) => *index,
            PatchId::String(_) => return Err(ReadError::MalformedData("Unexpected string id.")),
        };

        return Ok(PatchId::Numeric(compute_new_entry_index(
            delta_or_length.unwrap_or_default(),
            last_entry_index,
        )?));
    };

    let Some(length) = delta_or_length else {
        // If no length was provided the spec says to copy the previous entries
        // id string.
        let last_id_string = match last_id {
            PatchId::String(id_string) => id_string.clone(),
            PatchId::Numeric(_) => return Err(ReadError::MalformedData("Unexpected numeric id.")),
        };
        return Ok(PatchId::String(last_id_string));
    };

    match length.cmp(&0) {
        Ordering::Equal => return Ok(PatchId::String(Default::default())),
        Ordering::Less => return Err(ReadError::MalformedData("Negative string length.")),
        Ordering::Greater => {}
    };

    let mut id_string: Vec<u8> = vec![0; length as usize];
    id_string_data
        .read_exact(id_string.as_mut_slice())
        .map_err(|_| ReadError::MalformedData("ID string is out of bounds."))?;
    Ok(PatchId::String(id_string))
}

fn compute_new_entry_index(delta: i32, last_entry_index: u32) -> Result<u32, ReadError> {
    let new_index = (last_entry_index as i64) + 1 + (delta as i64);

    if new_index.is_negative() {
        return Err(ReadError::MalformedData("Negative entry id encountered."));
    }

    u32::try_from(new_index).map_err(|_| {
        ReadError::MalformedData("Entry index exceeded maximum size (unsigned 32 bit).")
    })
}

fn decode_patch_format(
    flags: EntryFormatFlags,
    format_data: &[u8],
) -> Result<(Option<PatchFormat>, &[u8]), ReadError> {
    if !flags.contains(EntryFormatFlags::PATCH_FORMAT) {
        return Ok((None, format_data));
    }

    let format_byte = format_data.first().ok_or(ReadError::OutOfBounds)?;

    let patch_format = PatchFormat::from_format_number(*format_byte)?;

    Ok((Some(patch_format), &format_data[1..]))
}

fn decode_entry_deltas<const HAS_STRING_DATA: bool>(
    flags: EntryFormatFlags,
    mut delta_data: &[u8],
) -> Result<(Vec<i32>, &[u8]), ReadError> {
    if !flags.contains(EntryFormatFlags::ENTRY_ID_DELTA) {
        return Ok((vec![], delta_data));
    }

    let mut result: Vec<i32> = vec![];
    const WIDTH: usize = 3;
    loop {
        let (value, has_more) = decode_entry_delta::<HAS_STRING_DATA>(delta_data)?;
        result.push(value);
        delta_data = &delta_data[WIDTH..];

        if !has_more {
            break;
        }
    }

    Ok((result, delta_data))
}

fn decode_entry_delta<const HAS_STRING_DATA: bool>(
    delta_data: &[u8],
) -> Result<(i32, bool), ReadError> {
    if HAS_STRING_DATA {
        // For length values the most significant bit signals the presence of
        // another value. The remaining bits are the length value (unsigned).
        let val: Uint24 = FontData::new(delta_data).read_at(0)?;
        let val = val.to_u32();
        let has_more = (val & (1 << 23)) > 0;
        let val = val & !(1 << 23);
        Ok((val as i32, has_more))
    } else {
        // For delta values the least significant bit signals the presence of
        // another value. The delta is computed by dividing the entire value (signed)
        // by 2
        let val: Int24 = FontData::new(delta_data).read_at(0)?;
        let val: i32 = val.to_i32();
        let has_more = (val & 1) > 0;
        let val = val / 2;
        Ok((val, has_more))
    }
}

fn decode_codepoints(
    flags: EntryFormatFlags,
    codepoint_data: &[u8],
) -> Result<(IntSet<u32>, &[u8]), ReadError> {
    let format =
        flags.intersection(EntryFormatFlags::CODEPOINTS_BIT_1 | EntryFormatFlags::CODEPOINTS_BIT_2);

    if format.bits() == 0 {
        return Ok((IntSet::<u32>::empty(), codepoint_data));
    }

    // See: https://w3c.github.io/IFT/Overview.html#abstract-opdef-interpret-format-2-patch-map-entry
    // for interpretation of codepoint bit balues.
    let codepoint_data = FontData::new(codepoint_data);
    let (bias, skipped) = if format == EntryFormatFlags::CODEPOINTS_BIT_2 {
        (codepoint_data.read_at::<u16>(0)? as u32, 2)
    } else if format == (EntryFormatFlags::CODEPOINTS_BIT_1 | EntryFormatFlags::CODEPOINTS_BIT_2) {
        (codepoint_data.read_at::<Uint24>(0)?.to_u32(), 3)
    } else {
        (0, 0)
    };

    let Some(codepoint_data) = codepoint_data.split_off(skipped) else {
        return Err(ReadError::MalformedData("Codepoints data is too short."));
    };

    let (set, remaining_data) =
        IntSet::<u32>::from_sparse_bit_set_bounded(codepoint_data.as_bytes(), bias, 0x10FFFF)
            .map_err(|_| {
                ReadError::MalformedData("Failed to decode sparse bit set data stream.")
            })?;

    Ok((set, remaining_data))
}

/// Models the encoding type for a incremental font transfer patch.
/// See: <https://w3c.github.io/IFT/Overview.html#font-patch-formats-summary>
#[derive(Clone, Eq, PartialEq, Debug, Hash, Copy)]
pub enum PatchFormat {
    TableKeyed { fully_invalidating: bool },
    GlyphKeyed,
}

impl PatchFormat {
    fn is_invalidating(&self) -> bool {
        matches!(self, PatchFormat::TableKeyed { .. })
    }

    fn from_format_number(format: u8) -> Result<Self, ReadError> {
        // Based on https://w3c.github.io/IFT/Overview.html#font-patch-formats-summary
        match format {
            1 => Ok(Self::TableKeyed {
                fully_invalidating: true,
            }),
            2 => Ok(Self::TableKeyed {
                fully_invalidating: false,
            }),
            3 => Ok(Self::GlyphKeyed),
            _ => Err(ReadError::MalformedData("Invalid format number.")),
        }
    }
}

/// Id for a patch which will be subbed into a URL template. The spec allows integer or string IDs.
#[derive(Debug, Clone, Eq, PartialEq, Hash)]
pub enum PatchId {
    Numeric(u32),
    String(Vec<u8>), // TODO(garretrieger): Make this a reference?
}

/// List of possible IFT mapping table tags.
#[derive(PartialEq, Eq, Debug, Clone, Hash)]
pub(crate) enum IftTableTag {
    Ift(CompatibilityId),
    Iftx(CompatibilityId),
}

impl IftTableTag {
    pub(crate) fn font_compat_id(&self, font: &FontRef) -> Result<CompatibilityId, ReadError> {
        Ok(self.mapping_table(font)?.compatibility_id())
    }

    pub(crate) fn tag(&self) -> Tag {
        match self {
            Self::Ift(_) => IFT_TAG,
            Self::Iftx(_) => IFTX_TAG,
        }
    }

    fn mapping_table<'a>(&self, font: &'a FontRef) -> Result<IftPatchMap<'a>, ReadError> {
        font.expect_data_for_tag(self.tag())
            .and_then(FontRead::read)
    }

    pub(crate) fn expected_compat_id(&self) -> &CompatibilityId {
        match self {
            Self::Ift(cid) | Self::Iftx(cid) => cid,
        }
    }
}

/// Stores a collection of URLs associated with each patch mapping entry.
///
/// Each entry has a primary URL which is what is loaded and applied when the entry is selected.
/// Additionally each entry has an optional set of preload URL's which should be preloaded if the
/// entry is selected
#[derive(PartialEq, Eq, Debug, Clone)]
pub struct PatchMapEntry {
    pub(crate) url: PatchUrl,
    pub(crate) preload_urls: Vec<PatchUrl>,
    pub(crate) format: PatchFormat,
    pub(crate) source_table: IftTableTag,
    pub(crate) application_bit_indices: ApplicativeBitIndices,
    pub(crate) intersection_info: IntersectionInfo,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum ApplicativeBitIndices {
    #[default]
    Empty,
    One(u32),
    Many(Box<IntSet<u32>>),
}

impl ApplicativeBitIndices {
    /// Create an `ApplicativeBitIndices` will a single value.
    pub const fn one(val: u32) -> Self {
        Self::One(val)
    }

    /// Insert `index` onto self.
    pub fn insert(&mut self, index: u32) {
        match self {
            Self::Empty => *self = Self::One(index),
            Self::One(val) => {
                if *val != index {
                    *self = Self::Many(Box::new(IntSet::from_iter([*val, index])))
                }
            }
            Self::Many(set) => {
                set.insert(index);
            }
        }
    }

    /// Iterate over all (ordered) indices.
    pub fn iter(&self) -> impl '_ + Iterator<Item = u32> {
        let (single, set): (Option<u32>, Option<&IntSet<u32>>) = match self {
            Self::Empty => (None, None),
            Self::One(val) => (Some(*val), None),
            Self::Many(set) => (None, Some(set)),
        };
        single
            .into_iter()
            .chain(set.into_iter().flat_map(|s| s.iter()))
    }
}

impl PatchMapEntry {
    pub fn url(&self) -> &PatchUrl {
        &self.url
    }

    pub fn format(&self) -> PatchFormat {
        self.format
    }

    pub(crate) fn expected_compat_id(&self) -> &CompatibilityId {
        self.source_table.expected_compat_id()
    }
}

/// An expanded PatchUrl string which identifies where a patch is located.
#[derive(Debug, Clone, Eq, PartialEq, Hash, PartialOrd, Ord)]
pub struct PatchUrl(ShortString);

impl PatchUrl {
    /// Creates a new `PatchUrl` from a URL string.
    pub fn new(url: &str) -> PatchUrl {
        PatchUrl(url.into())
    }

    /// Expands a URL template using the given patch ID.
    pub(crate) fn expand_template(
        template_string: &[u8],
        patch_id: &PatchId,
    ) -> Result<Self, UrlTemplateError> {
        let buffer = url_templates::expand_template(template_string, patch_id)?;
        Ok(Self(buffer))
    }

    /// Returns the URL as a string slice.
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    pub(crate) fn into_entry(
        self,
        preload_urls: Vec<PatchUrl>,
        source_table: IftTableTag,
        format: PatchFormat,
        intersection_info: IntersectionInfo,
    ) -> PatchMapEntry {
        PatchMapEntry {
            url: self,
            preload_urls,
            format,
            source_table,
            application_bit_indices: ApplicativeBitIndices::Empty, // these are populated later on
            intersection_info,
        }
    }
}

impl AsRef<str> for PatchUrl {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

/// Stores information on the intersection which lead to the selection of this patch.
///
/// Intersection details are used later on to choose a specific patch to apply next.
/// See: <https://w3c.github.io/IFT/Overview.html#invalidating-patch-selection>
#[derive(Debug, Clone, Eq, PartialEq, Hash, Default)]
pub(crate) struct IntersectionInfo {
    intersecting_codepoints: u64,
    intersecting_layout_tags: usize,
    intersecting_design_space: BTreeMap<Tag, Fixed>,
    entry_order: usize,
}

impl PartialOrd for IntersectionInfo {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for IntersectionInfo {
    fn cmp(&self, other: &Self) -> Ordering {
        // See: https://w3c.github.io/IFT/Overview.html#invalidating-patch-selection
        // for information on how these are ordered.
        match self
            .intersecting_codepoints
            .cmp(&other.intersecting_codepoints)
        {
            Ordering::Equal => {}
            ord => return ord,
        }
        match self
            .intersecting_layout_tags
            .cmp(&other.intersecting_layout_tags)
        {
            Ordering::Equal => {}
            ord => return ord,
        }
        match self
            .intersecting_design_space
            .cmp(&other.intersecting_design_space)
        {
            Ordering::Equal => {}
            ord => return ord,
        }

        // We select the largest intersection info, and the spec requires in ties that the lowest entry order
        // is selected. So reverse the ordering of comparing entry_order.
        self.entry_order.cmp(&other.entry_order).reverse()
    }
}

impl IntersectionInfo {
    fn from_subset(value: &SubsetDefinition, order: usize) -> Self {
        Self {
            intersecting_codepoints: value.codepoints.len(),
            intersecting_layout_tags: value.feature_tags.len(),
            intersecting_design_space: Self::design_space_size(&value.design_space),
            entry_order: order,
        }
    }

    fn from_order(entry_order: usize) -> Self {
        Self {
            entry_order,
            ..Default::default()
        }
    }

    fn design_space_size(value: &DesignSpace) -> BTreeMap<Tag, Fixed> {
        let mut totals: BTreeMap<Tag, Fixed> = BTreeMap::new();
        if let DesignSpaceInner::Ranges(ranges) = &value.0 {
            for r in ranges {
                let entry = totals.entry(r.tag).or_insert(Fixed::ZERO);
                *entry += r.end - r.start;
            }
        }
        totals
    }

    pub(crate) fn entry_order(&self) -> usize {
        self.entry_order
    }
}

#[inline]
fn sorted_tags_intersect(a: &[Tag], b: &[Tag]) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    let (small, large) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    if small.len() <= 4 && large.len() > 8 {
        return small.iter().any(|t| large.binary_search(t).is_ok());
    }
    let (mut i, mut j) = (0, 0);
    while i < small.len() && j < large.len() {
        match small[i].cmp(&large[j]) {
            Ordering::Equal => return true,
            Ordering::Less => i += 1,
            Ordering::Greater => j += 1,
        }
    }
    false
}

#[inline]
fn sorted_tags_is_subset(sub: &[Tag], sup: &[Tag]) -> bool {
    if sub.len() > sup.len() {
        return false;
    }
    if sub == sup {
        return true;
    }
    let (mut i, mut j) = (0, 0);
    while i < sub.len() {
        let target = sub[i];
        while j < sup.len() && sup[j] < target {
            j += 1;
        }
        if j >= sup.len() || sup[j] != target {
            return false;
        }
        i += 1;
        j += 1;
    }
    true
}

#[inline]
fn slice_intersects_sorted_tags(unsorted: &[Tag], sorted: &[Tag]) -> bool {
    if unsorted.is_empty() || sorted.is_empty() {
        return false;
    }
    if sorted.len() <= 8 {
        unsorted.iter().any(|t| sorted.contains(t))
    } else {
        unsorted.iter().any(|t| sorted.binary_search(t).is_ok())
    }
}

/// Stores a set of feature tags, or represents all features.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeatureSet(FeatureSetInner);

#[derive(Debug, Clone, PartialEq, Eq)]
enum FeatureSetInner {
    /// Sorted, deduplicated feature tags.
    Set(SmallVec<[Tag; 4]>),
    All,
}

impl Default for FeatureSet {
    fn default() -> Self {
        Self::empty()
    }
}

impl FeatureSet {
    /// Creates an empty feature set.
    pub fn empty() -> Self {
        Self(FeatureSetInner::Set(SmallVec::new()))
    }

    /// Creates a feature set representing all features.
    pub fn all() -> Self {
        Self(FeatureSetInner::All)
    }

    /// Returns true if this feature set represents all features.
    pub fn is_all(&self) -> bool {
        matches!(self.0, FeatureSetInner::All)
    }

    /// Returns true if this feature set contains no features.
    pub fn is_empty(&self) -> bool {
        match &self.0 {
            FeatureSetInner::All => false,
            FeatureSetInner::Set(set) => set.is_empty(),
        }
    }

    /// Returns the sorted slice of feature tags, or `None` if this set represents all features.
    pub fn as_slice(&self) -> Option<&[Tag]> {
        match &self.0 {
            FeatureSetInner::All => None,
            FeatureSetInner::Set(set) => Some(set.as_slice()),
        }
    }

    /// Returns true if `tag` is in this feature set.
    pub fn contains(&self, tag: Tag) -> bool {
        match &self.0 {
            FeatureSetInner::All => true,
            FeatureSetInner::Set(set) => set.binary_search(&tag).is_ok(),
        }
    }

    /// Clears all feature tags while retaining allocated capacity.
    pub fn clear(&mut self) {
        match &mut self.0 {
            FeatureSetInner::Set(set) => set.clear(),
            FeatureSetInner::All => self.0 = FeatureSetInner::Set(SmallVec::new()),
        }
    }

    fn len(&self) -> usize {
        match &self.0 {
            FeatureSetInner::All => usize::MAX,
            FeatureSetInner::Set(set) => set.len(),
        }
    }

    fn is_subset(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (_, FeatureSetInner::All) => true,
            (FeatureSetInner::All, FeatureSetInner::Set(_)) => false,
            (FeatureSetInner::Set(a), FeatureSetInner::Set(b)) => sorted_tags_is_subset(a, b),
        }
    }

    fn contains_all(&self, tags: &[Tag]) -> bool {
        if tags.is_empty() {
            return true;
        }
        match &self.0 {
            FeatureSetInner::All => true,
            FeatureSetInner::Set(set) => {
                let slice = set.as_slice();
                if slice.is_empty() {
                    return false;
                }
                if tags == slice {
                    return true;
                }
                // Adaptive single-pass scan for sorted inputs with binary-search fallback for
                // unsorted slices.
                let mut j = 0;
                let mut prev: Option<Tag> = None;
                for &tag in tags {
                    if prev.is_some_and(|p| tag < p) {
                        if slice.binary_search(&tag).is_err() {
                            return false;
                        }
                        continue;
                    }
                    prev = Some(tag);
                    while j < slice.len() && slice[j] < tag {
                        j += 1;
                    }
                    if j >= slice.len() || slice[j] != tag {
                        return false;
                    }
                }
                true
            }
        }
    }

    fn intersects_sorted(&self, sorted_tags: &[Tag]) -> bool {
        if sorted_tags.is_empty() {
            return false;
        }
        match &self.0 {
            FeatureSetInner::All => true,
            FeatureSetInner::Set(set) => sorted_tags_intersect(set, sorted_tags),
        }
    }

    /// Add tag to this feature set.
    ///
    /// Returns true if the tag was newly inserted.
    pub fn insert(&mut self, tag: Tag) -> bool {
        match &mut self.0 {
            FeatureSetInner::All => false,
            FeatureSetInner::Set(set) => {
                if set.last().is_none_or(|&last| last < tag) {
                    set.push(tag);
                    return true;
                }
                match set.binary_search(&tag) {
                    Ok(_) => false,
                    Err(pos) => {
                        set.insert(pos, tag);
                        true
                    }
                }
            }
        }
    }

    pub fn extend<It>(&mut self, tags: It)
    where
        It: IntoIterator<Item = Tag>,
    {
        match &mut self.0 {
            FeatureSetInner::All => {}
            FeatureSetInner::Set(set) => {
                let iter = tags.into_iter();
                let (lower, _) = iter.size_hint();
                set.reserve(lower);
                let mut sorted_strictly = true;
                let mut prev = set.last().copied();
                for tag in iter {
                    if let Some(p) = prev {
                        if tag <= p {
                            sorted_strictly = false;
                        }
                    }
                    prev = Some(tag);
                    set.push(tag);
                }
                if !sorted_strictly {
                    set.sort_unstable();
                    set.dedup();
                }
            }
        }
    }

    fn union(&mut self, other: &Self) {
        match &other.0 {
            FeatureSetInner::All => self.0 = FeatureSetInner::All,
            FeatureSetInner::Set(other_tags) => self.extend(other_tags.iter().copied()),
        }
    }

    fn intersection(&self, other: &Self) -> Self {
        match (&self.0, &other.0) {
            (FeatureSetInner::All, FeatureSetInner::All) => Self::all(),
            (FeatureSetInner::All, FeatureSetInner::Set(tags))
            | (FeatureSetInner::Set(tags), FeatureSetInner::All) => {
                Self(FeatureSetInner::Set(tags.clone()))
            }
            (FeatureSetInner::Set(a), FeatureSetInner::Set(b)) => {
                let mut out = SmallVec::new();
                let (mut i, mut j) = (0, 0);
                while i < a.len() && j < b.len() {
                    match a[i].cmp(&b[j]) {
                        Ordering::Equal => {
                            out.push(a[i]);
                            i += 1;
                            j += 1;
                        }
                        Ordering::Less => i += 1,
                        Ordering::Greater => j += 1,
                    }
                }
                Self(FeatureSetInner::Set(out))
            }
        }
    }
}

impl Extend<Tag> for FeatureSet {
    fn extend<T: IntoIterator<Item = Tag>>(&mut self, iter: T) {
        FeatureSet::extend(self, iter);
    }
}

impl FromIterator<Tag> for FeatureSet {
    fn from_iter<T: IntoIterator<Item = Tag>>(iter: T) -> Self {
        let mut set = Self::empty();
        set.extend(iter);
        set
    }
}

impl<const N: usize> From<[Tag; N]> for FeatureSet {
    fn from(tags: [Tag; N]) -> Self {
        tags.into_iter().collect()
    }
}

/// A closed interval `[start, end]` along a single variation axis.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct AxisRange {
    tag: Tag,
    start: Fixed,
    end: Fixed,
}

#[inline]
fn ranges_overlap_or_adjacent(a_start: Fixed, a_end: Fixed, b_start: Fixed, b_end: Fixed) -> bool {
    (a_start <= b_end && b_start <= a_end)
        || a_end.checked_add(Fixed::EPSILON) == Some(b_start)
        || b_end.checked_add(Fixed::EPSILON) == Some(a_start)
}

fn insert_axis_range(ranges: &mut SmallVec<[AxisRange; 1]>, tag: Tag, start: Fixed, end: Fixed) {
    if end < start {
        return;
    }

    // Fast path: appending strictly after the last range (common when inserting axes in order).
    if let Some(last) = ranges.last_mut() {
        if last.tag < tag {
            ranges.push(AxisRange { tag, start, end });
            return;
        }
        if last.tag == tag {
            if last.end < start && last.end.checked_add(Fixed::EPSILON) != Some(start) {
                ranges.push(AxisRange { tag, start, end });
                return;
            }
            if last.start <= start && ranges_overlap_or_adjacent(last.start, last.end, start, end) {
                last.end = last.end.max(end);
                return;
            }
        }
    } else {
        ranges.push(AxisRange { tag, start, end });
        return;
    }

    let pos = ranges.partition_point(|r| (r.tag, r.start) < (tag, start));
    let mut new_start = start;
    let mut new_end = end;

    // Check if the preceding range on the same tag overlaps or is adjacent.
    let merge_start = if pos > 0
        && ranges[pos - 1].tag == tag
        && ranges_overlap_or_adjacent(
            ranges[pos - 1].start,
            ranges[pos - 1].end,
            new_start,
            new_end,
        ) {
        new_start = new_start.min(ranges[pos - 1].start);
        new_end = new_end.max(ranges[pos - 1].end);
        pos - 1
    } else {
        pos
    };

    // Absorb any following ranges on the same tag that overlap or are adjacent.
    let mut merge_end = pos;
    while merge_end < ranges.len()
        && ranges[merge_end].tag == tag
        && ranges_overlap_or_adjacent(
            new_start,
            new_end,
            ranges[merge_end].start,
            ranges[merge_end].end,
        )
    {
        new_start = new_start.min(ranges[merge_end].start);
        new_end = new_end.max(ranges[merge_end].end);
        merge_end += 1;
    }

    let merged = AxisRange {
        tag,
        start: new_start,
        end: new_end,
    };
    if merge_start == merge_end {
        ranges.insert(merge_start, merged);
    } else {
        ranges[merge_start] = merged;
        if merge_end > merge_start + 1 {
            ranges.drain((merge_start + 1)..merge_end);
        }
    }
}

fn normalize_axis_ranges(ranges: &mut SmallVec<[AxisRange; 1]>) {
    if ranges.len() <= 1 {
        return;
    }
    ranges.sort_unstable_by_key(|r| (r.tag, r.start));
    let mut write = 0;
    for read in 1..ranges.len() {
        let next = ranges[read];
        let cur = &mut ranges[write];
        if cur.tag == next.tag
            && ranges_overlap_or_adjacent(cur.start, cur.end, next.start, next.end)
        {
            cur.end = cur.end.max(next.end);
        } else {
            write += 1;
            ranges[write] = next;
        }
    }
    ranges.truncate(write + 1);
}

#[inline]
fn axis_ranges_intersect(a: &[AxisRange], b: &[AxisRange]) -> bool {
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        let ra = a[i];
        let rb = b[j];
        match ra.tag.cmp(&rb.tag) {
            Ordering::Less => i += 1,
            Ordering::Greater => j += 1,
            Ordering::Equal => {
                if ra.start <= rb.end && rb.start <= ra.end {
                    return true;
                }
                if ra.end <= rb.end {
                    i += 1;
                } else {
                    j += 1;
                }
            }
        }
    }
    false
}

fn axis_ranges_intersection(a: &[AxisRange], b: &[AxisRange]) -> SmallVec<[AxisRange; 1]> {
    let mut result = SmallVec::new();
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        let ra = a[i];
        let rb = b[j];
        match ra.tag.cmp(&rb.tag) {
            Ordering::Less => i += 1,
            Ordering::Greater => j += 1,
            Ordering::Equal => {
                if ra.start <= rb.end && rb.start <= ra.end {
                    result.push(AxisRange {
                        tag: ra.tag,
                        start: ra.start.max(rb.start),
                        end: ra.end.min(rb.end),
                    });
                }
                if ra.end <= rb.end {
                    i += 1;
                }
                if ra.end >= rb.end {
                    j += 1;
                }
            }
        }
    }
    result
}

#[inline]
fn axis_ranges_is_subset(sub: &[AxisRange], sup: &[AxisRange]) -> bool {
    if sub == sup {
        return true;
    }
    let (mut i, mut j) = (0, 0);
    while i < sub.len() {
        let rs = sub[i];
        while j < sup.len()
            && (sup[j].tag < rs.tag || (sup[j].tag == rs.tag && sup[j].end < rs.start))
        {
            j += 1;
        }
        if j >= sup.len() || sup[j].tag != rs.tag || sup[j].start > rs.start || sup[j].end < rs.end
        {
            return false;
        }
        i += 1;
    }
    true
}

#[inline]
fn axis_ranges_contain_point(ranges: &[AxisRange], tag: Tag, value: Fixed) -> bool {
    if ranges.len() <= 8 {
        return ranges
            .iter()
            .any(|r| r.tag == tag && r.start <= value && value <= r.end);
    }
    let start = ranges.partition_point(|r| r.tag < tag);
    for r in &ranges[start..] {
        if r.tag != tag || r.start > value {
            break;
        }
        if value <= r.end {
            return true;
        }
    }
    false
}

#[inline]
fn axis_ranges_intersect_points(ranges: &[AxisRange], points: &[(Tag, Fixed)]) -> bool {
    if ranges.is_empty() || points.is_empty() {
        return false;
    }
    points
        .iter()
        .any(|&(tag, value)| axis_ranges_contain_point(ranges, tag, value))
}

/// Stores a collection of ranges across zero or more variation axes, or represents all design space.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesignSpace(DesignSpaceInner);

#[derive(Debug, Clone, PartialEq, Eq)]
enum DesignSpaceInner {
    /// Sorted by `(tag, start)` with overlapping and adjacent ranges for the same tag merged.
    Ranges(SmallVec<[AxisRange; 1]>),
    All,
}

impl Default for DesignSpace {
    fn default() -> Self {
        Self::empty()
    }
}

impl DesignSpace {
    /// Creates an empty design space.
    pub fn empty() -> Self {
        Self(DesignSpaceInner::Ranges(SmallVec::new()))
    }

    /// Creates a design space representing all variation axis values.
    pub fn all() -> Self {
        Self(DesignSpaceInner::All)
    }

    /// Returns true if this design space represents all axes and values.
    pub fn is_all(&self) -> bool {
        matches!(self.0, DesignSpaceInner::All)
    }

    /// Returns true if this design space contains no axis ranges.
    pub fn is_empty(&self) -> bool {
        match &self.0 {
            DesignSpaceInner::All => false,
            DesignSpaceInner::Ranges(ranges) => ranges.is_empty(),
        }
    }

    /// Inserts an inclusive range for `tag`, merging overlapping and adjacent ranges.
    ///
    /// Malformed ranges where `start > end` are ignored.
    pub fn insert(&mut self, tag: Tag, range: RangeInclusive<Fixed>) {
        if let DesignSpaceInner::Ranges(ranges) = &mut self.0 {
            insert_axis_range(ranges, tag, *range.start(), *range.end());
        }
    }

    /// Inserts a single point coordinate `value..=value` for `tag`.
    pub fn insert_point(&mut self, tag: Tag, value: Fixed) {
        self.insert(tag, value..=value);
    }

    /// Extends this design space with `(tag, range)` pairs, merging overlapping and adjacent ranges.
    pub fn extend<It>(&mut self, iter: It)
    where
        It: IntoIterator<Item = (Tag, RangeInclusive<Fixed>)>,
    {
        if let DesignSpaceInner::Ranges(ranges) = &mut self.0 {
            for (tag, range) in iter {
                insert_axis_range(ranges, tag, *range.start(), *range.end());
            }
        }
    }

    /// Clears all axis ranges while retaining allocated capacity.
    pub fn clear(&mut self) {
        match &mut self.0 {
            DesignSpaceInner::Ranges(ranges) => ranges.clear(),
            DesignSpaceInner::All => self.0 = DesignSpaceInner::Ranges(SmallVec::new()),
        }
    }

    /// Iterates over the contained `(tag, range)` pairs in sorted order, or returns `None`
    /// if this design space represents all axes and values.
    pub fn iter(&self) -> Option<impl Iterator<Item = (Tag, RangeInclusive<Fixed>)> + '_> {
        match &self.0 {
            DesignSpaceInner::All => None,
            DesignSpaceInner::Ranges(ranges) => {
                Some(ranges.iter().map(|r| (r.tag, r.start..=r.end)))
            }
        }
    }

    fn is_subset(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (_, DesignSpaceInner::All) => true,
            (DesignSpaceInner::All, DesignSpaceInner::Ranges(_)) => false,
            (DesignSpaceInner::Ranges(a), DesignSpaceInner::Ranges(b)) => {
                axis_ranges_is_subset(a, b)
            }
        }
    }

    fn contains_all_points(&self, points: &[(Tag, Fixed)]) -> bool {
        if points.is_empty() {
            return true;
        }
        match &self.0 {
            DesignSpaceInner::All => true,
            DesignSpaceInner::Ranges(ranges) => {
                !ranges.is_empty()
                    && points
                        .iter()
                        .all(|&(tag, value)| axis_ranges_contain_point(ranges, tag, value))
            }
        }
    }

    fn intersects_sorted(&self, sorted_ranges: &[AxisRange]) -> bool {
        if sorted_ranges.is_empty() {
            return false;
        }
        match &self.0 {
            DesignSpaceInner::All => true,
            DesignSpaceInner::Ranges(ranges) => axis_ranges_intersect(ranges, sorted_ranges),
        }
    }

    fn union(&mut self, other: &Self) {
        match (&mut self.0, &other.0) {
            (DesignSpaceInner::All, _) => {}
            (_, DesignSpaceInner::All) => self.0 = DesignSpaceInner::All,
            (DesignSpaceInner::Ranges(a), DesignSpaceInner::Ranges(b)) => {
                if !b.is_empty() {
                    a.extend_from_slice(b);
                    normalize_axis_ranges(a);
                }
            }
        }
    }

    fn intersection(&self, other: &Self) -> Self {
        match (&self.0, &other.0) {
            (DesignSpaceInner::All, DesignSpaceInner::All) => Self::all(),
            (DesignSpaceInner::All, DesignSpaceInner::Ranges(ranges))
            | (DesignSpaceInner::Ranges(ranges), DesignSpaceInner::All) => {
                Self(DesignSpaceInner::Ranges(ranges.clone()))
            }
            (DesignSpaceInner::Ranges(a), DesignSpaceInner::Ranges(b)) => {
                Self(DesignSpaceInner::Ranges(axis_ranges_intersection(a, b)))
            }
        }
    }
}

impl Extend<(Tag, RangeInclusive<Fixed>)> for DesignSpace {
    fn extend<T: IntoIterator<Item = (Tag, RangeInclusive<Fixed>)>>(&mut self, iter: T) {
        DesignSpace::extend(self, iter);
    }
}

impl FromIterator<(Tag, RangeInclusive<Fixed>)> for DesignSpace {
    fn from_iter<T: IntoIterator<Item = (Tag, RangeInclusive<Fixed>)>>(iter: T) -> Self {
        let mut ds = Self::empty();
        ds.extend(iter);
        ds
    }
}

/// Stores a description of a font subset over codepoints, feature tags, and design space.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SubsetDefinition {
    pub codepoints: IntSet<u32>,
    pub feature_tags: FeatureSet,
    pub design_space: DesignSpace,
}

impl SubsetDefinition {
    pub fn new(
        codepoints: IntSet<u32>,
        feature_tags: FeatureSet,
        design_space: DesignSpace,
    ) -> SubsetDefinition {
        SubsetDefinition {
            codepoints,
            feature_tags,
            design_space,
        }
    }

    pub fn codepoints(codepoints: IntSet<u32>) -> SubsetDefinition {
        SubsetDefinition {
            codepoints,
            feature_tags: FeatureSet::empty(),
            design_space: DesignSpace::empty(),
        }
    }

    /// Returns a SubsetDefinition which includes all things.
    pub fn all() -> SubsetDefinition {
        SubsetDefinition {
            codepoints: IntSet::all(),
            feature_tags: FeatureSet::all(),
            design_space: DesignSpace::all(),
        }
    }

    /// Clears codepoints, feature tags, and design space while retaining allocated capacity.
    pub fn clear(&mut self) {
        self.codepoints.clear();
        self.feature_tags.clear();
        self.design_space.clear();
    }

    pub fn union(&mut self, other: &SubsetDefinition) {
        self.codepoints.union(&other.codepoints);
        self.feature_tags.union(&other.feature_tags);
        self.design_space.union(&other.design_space);
    }

    fn intersection(&self, other: &Self) -> Self {
        let mut codepoints = self.codepoints.clone();
        codepoints.intersect(&other.codepoints);
        let feature_tags = self.feature_tags.intersection(&other.feature_tags);
        let design_space = self.design_space.intersection(&other.design_space);
        SubsetDefinition {
            codepoints,
            feature_tags,
            design_space,
        }
    }
}

/// Stores a materialized version of an IFT patchmap entry.
///
/// See: <https://w3c.github.io/IFT/Overview.html#patch-map-dfn>
#[derive(Debug, Clone, PartialEq)]
struct Entry {
    // Key
    subset_definition: SubsetDefinition,
    child_indices: Vec<usize>,
    conjunctive_child_match: bool,
    ignored: bool,

    // Value
    url: PatchUrl,
    preload_urls: Vec<PatchUrl>,
    format: PatchFormat,
    application_flag_bit_index: u32,
}

impl Entry {
    fn base_entry(default_format: PatchFormat, application_flag_bit_index: u32) -> Self {
        Entry {
            subset_definition: Default::default(),
            child_indices: vec![],
            conjunctive_child_match: false,
            ignored: false,
            url: PatchUrl::new(""),
            preload_urls: vec![],
            format: default_format,
            application_flag_bit_index,
        }
    }

    fn intersects(&self, subset_definition: &SubsetDefinition) -> bool {
        self.intersects_query(&OwnedQuery(subset_definition))
    }

    fn intersects_query<Q: QueryView>(&self, query: &Q) -> bool {
        // Intersection defined here: https://w3c.github.io/IFT/Overview.html#abstract-opdef-check-entry-intersection
        if !query.intersects_entry_codepoints(self) {
            return false;
        }

        let features_intersects = match &self.subset_definition.feature_tags.0 {
            FeatureSetInner::All => !query.is_features_empty(),
            FeatureSetInner::Set(set) => {
                set.is_empty() || query.is_features_all() || query.intersects_sorted_features(set)
            }
        };
        if !features_intersects {
            return false;
        }

        match &self.subset_definition.design_space.0 {
            DesignSpaceInner::All => !query.is_design_space_empty(),
            DesignSpaceInner::Ranges(entry_ranges) => {
                entry_ranges.is_empty()
                    || query.is_design_space_all()
                    || query.intersects_sorted_design_space(entry_ranges)
            }
        }
    }

    fn populate_urls(
        &mut self,
        url_template: &[u8],
        deltas: Vec<i32>,
        last_id: &mut PatchId,
        id_string_data: &mut Option<Cursor<&[u8]>>,
    ) -> Result<(), ReadError> {
        let (first_delta, preload_deltas): (Option<i32>, &[i32]) = match deltas.as_slice() {
            [] => (None, &[]),
            [first, rest @ ..] => (Some(*first), rest),
        };
        *last_id = new_entry_id(first_delta, last_id, id_string_data)?;
        self.url = PatchUrl::expand_template(url_template, last_id).map_err(|_| {
            ReadError::MalformedData("Failed to expand url template in format 2 table.")
        })?;

        self.preload_urls.reserve(preload_deltas.len());
        for delta in preload_deltas {
            *last_id = new_entry_id(Some(*delta), last_id, id_string_data)?;
            let url = PatchUrl::expand_template(url_template, last_id).map_err(|_| {
                ReadError::MalformedData("Failed to expand url template in format 2 table.")
            })?;
            self.preload_urls.push(url);
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::str::FromStr;

    use super::*;
    use font_test_data as test_data;
    use font_test_data::ift::{
        child_indices, codepoints_only, custom_ids, features_and_design_space, string_ids,
        string_ids_with_preloads, table_keyed_with_preload_urls, ABSOLUTE_URL_TEMPLATE,
        RELATIVE_URL_TEMPLATE,
    };
    use read_fonts::collections::RangeSet;
    use read_fonts::tables::ift::{IFTX_TAG, IFT_TAG};
    use read_fonts::types::Int24;
    use read_fonts::FontRef;
    use write_fonts::FontBuilder;

    impl DesignSpace {
        fn from<const N: usize>(design_space: [(Tag, RangeSet<Fixed>); N]) -> DesignSpace {
            let mut ds = DesignSpace::empty();
            for (tag, ranges) in design_space {
                for r in ranges.iter() {
                    ds.insert(tag, r);
                }
            }
            ds
        }
    }

    impl IntersectionInfo {
        pub(crate) fn new(codepoints: u64, features: usize, order: usize) -> Self {
            IntersectionInfo {
                intersecting_codepoints: codepoints,
                intersecting_layout_tags: features,
                intersecting_design_space: Default::default(),
                entry_order: order,
            }
        }

        pub(crate) fn from_design_space<const N: usize>(
            codepoints: u64,
            features: usize,
            design_space: [(Tag, Fixed); N],
            order: usize,
        ) -> Self {
            IntersectionInfo {
                intersecting_codepoints: codepoints,
                intersecting_layout_tags: features,
                intersecting_design_space: BTreeMap::from(design_space),
                entry_order: order,
            }
        }
    }

    fn compat_id() -> CompatibilityId {
        CompatibilityId::from_u32s([1, 2, 3, 4])
    }

    fn create_ift_font(font: FontRef, ift: Option<&[u8]>, iftx: Option<&[u8]>) -> Vec<u8> {
        let mut builder = FontBuilder::default();

        if let Some(bytes) = ift {
            builder.add_raw(IFT_TAG, bytes);
        }

        if let Some(bytes) = iftx {
            builder.add_raw(IFTX_TAG, bytes);
        }

        builder.copy_missing_tables(font);
        builder.build()
    }

    // Format 1 tests:
    // TODO(garretrieger): test w/ multi codepoints mapping to the same glyph.
    // TODO(garretrieger): test w/ IFT + IFTX both populated tables.
    // TODO(garretrieger): test which has entry that has empty codepoint array.
    // TODO(garretrieger): test with format 1 that has max entry = 0.
    // TODO(garretrieger): font with no maxp.
    // TODO(garretrieger): font with MAXP and maxp.
    // TODO(garretrieger): test for design space union of SubsetDefinition.
    // TODO(garretrieger): fuzzer to check consistency vs intersecting "*" subset def.

    #[derive(Clone)]
    struct ExpectedEntry {
        indices: Vec<u32>,
        application_bit_index: IntSet<u32>,
        order: usize,
    }

    fn set(value: u32) -> IntSet<u32> {
        let mut set = IntSet::<u32>::empty();
        set.insert(value);
        set
    }

    fn f2(index: u32, entry_start: usize, order: usize) -> ExpectedEntry {
        ExpectedEntry {
            indices: vec![index],
            application_bit_index: set(entry_start as u32 * 8 + 6),
            order,
        }
    }

    fn f2p(indices: Vec<u32>, entry_start: usize, order: usize) -> ExpectedEntry {
        ExpectedEntry {
            indices,
            application_bit_index: set(entry_start as u32 * 8 + 6),
            order,
        }
    }

    fn test_intersection<const M: usize, const N: usize, const O: usize>(
        font: &FontRef,
        codepoints: [u32; M],
        tags: [Tag; N],
        expected_entries: [ExpectedEntry; O],
    ) {
        test_design_space_intersection(
            font,
            codepoints,
            FeatureSet::from(tags),
            Default::default(),
            expected_entries,
        )
    }

    fn test_design_space_intersection<const M: usize, const P: usize>(
        font: &FontRef,
        codepoints: [u32; M],
        tags: FeatureSet,
        design_space: DesignSpace,
        expected_entries: [ExpectedEntry; P],
    ) {
        let patch_map = PatchMap::new(font).unwrap();
        let subset = SubsetDefinition::new(IntSet::from(codepoints), tags, design_space);
        let patches = patch_map.intersecting_patches(&subset).unwrap();
        assert_eq!(
            patch_map.has_intersecting_patches(&subset),
            !patches.is_empty(),
            "has_intersecting_patches disagrees with intersecting_patches for {subset:?}"
        );
        // Also verify borrowed SubsetQuery whenever features aren't All and design_space is point-only.
        if let (Some(feat_slice), Some(ds_iter)) =
            (subset.feature_tags.as_slice(), subset.design_space.iter())
        {
            let ds_ranges: Vec<_> = ds_iter.collect();
            if ds_ranges.iter().all(|(_, r)| r.start() == r.end()) {
                let ds_points: Vec<(Tag, Fixed)> =
                    ds_ranges.iter().map(|(t, r)| (*t, *r.start())).collect();
                let query = SubsetQuery::new(&codepoints, feat_slice, &ds_points);
                assert_eq!(
                    patch_map.has_intersecting_patches_for(&query),
                    !patches.is_empty(),
                    "has_intersecting_patches_for disagrees with intersecting_patches for {query:?}"
                );
            }
        }

        let expected: Vec<_> = expected_entries
            .iter()
            .map(
                |ExpectedEntry {
                     indices,
                     application_bit_index,
                     order,
                 }| {
                    let mut it = indices.iter().map(|i| {
                        PatchUrl::expand_template(RELATIVE_URL_TEMPLATE, &PatchId::Numeric(*i))
                            .unwrap()
                    });

                    let mut e = it.next().unwrap().into_entry(
                        it.collect(),
                        IftTableTag::Ift(compat_id()),
                        PatchFormat::GlyphKeyed,
                        IntersectionInfo::from_order(*order),
                    );
                    for val in application_bit_index.iter() {
                        e.application_bit_indices.insert(val);
                    }
                    e
                },
            )
            .collect();

        assert_eq!(patches, expected);
    }

    fn test_intersection_with_all<const M: usize, const N: usize>(
        font: &FontRef,
        tags: [Tag; M],
        expected_entries: [ExpectedEntry; N],
    ) {
        test_intersection_with_all_and_template(font, tags, RELATIVE_URL_TEMPLATE, expected_entries)
    }

    fn test_intersection_with_all_and_template<const M: usize, const N: usize>(
        font: &FontRef,
        tags: [Tag; M],
        url_template: &[u8],
        expected_entries: [ExpectedEntry; N],
    ) {
        let patch_map = PatchMap::new(font).unwrap();
        let subset = SubsetDefinition::new(
            IntSet::<u32>::all(),
            FeatureSet::from(tags),
            Default::default(),
        );
        let patches = patch_map.intersecting_patches(&subset).unwrap();
        assert_eq!(
            patch_map.has_intersecting_patches(&subset),
            !patches.is_empty(),
            "has_intersecting_patches disagrees with intersecting_patches for {subset:?}"
        );

        let expected: Vec<_> = expected_entries
            .iter()
            .map(
                |ExpectedEntry {
                     indices,
                     application_bit_index,
                     order,
                 }| {
                    let mut it = indices.iter().map(|i| {
                        PatchUrl::expand_template(url_template, &PatchId::Numeric(*i)).unwrap()
                    });
                    let mut e = it.next().unwrap().into_entry(
                        it.collect(),
                        IftTableTag::Ift(compat_id()),
                        PatchFormat::GlyphKeyed,
                        IntersectionInfo::from_order(*order),
                    );
                    for val in application_bit_index.iter() {
                        e.application_bit_indices.insert(val);
                    }
                    e
                },
            )
            .collect();

        assert_eq!(expected, patches);
    }

    fn check_url_template_substitution(template: &[u8], value: u32, expected: &str) {
        assert_eq!(
            PatchUrl::expand_template(template, &PatchId::Numeric(value))
                .unwrap()
                .as_ref(),
            expected,
        );
    }

    fn check_string_url_template_substitution(template: &[u8], value: &str, expected: &str) {
        assert_eq!(
            PatchUrl::expand_template(template, &PatchId::String(Vec::from(value.as_bytes())))
                .unwrap()
                .as_ref(),
            expected,
        );
    }

    #[test]
    fn url_template_substitution() {
        // These test cases are used in other tests.

        let foo_bar_id = ABSOLUTE_URL_TEMPLATE;
        let foo_bar_d1_d2_id = b"\x0a//foo.bar/\x81\x01/\x82\x01/\x80";
        let foo_bar_d1_d2_d3_id = b"\x0a//foo.bar/\x81\x01/\x82\x01/\x83\x01/\x80";
        let foo_bar_id64 = b"\x0a//foo.bar/\x85";

        check_url_template_substitution(foo_bar_id, 1, "//foo.bar/04");
        check_url_template_substitution(foo_bar_id, 2, "//foo.bar/08");
        check_url_template_substitution(foo_bar_id, 3, "//foo.bar/0C");
        check_url_template_substitution(foo_bar_id, 4, "//foo.bar/0G");
        check_url_template_substitution(foo_bar_id, 5, "//foo.bar/0K");

        // These test cases are from specification:
        // https://w3c.github.io/IFT/Overview.html#url-templates
        check_url_template_substitution(foo_bar_id, 0, "//foo.bar/00");
        check_url_template_substitution(foo_bar_id, 123, "//foo.bar/FC");
        check_url_template_substitution(foo_bar_d1_d2_id, 478, "//foo.bar/0/F/07F0");
        check_url_template_substitution(foo_bar_d1_d2_d3_id, 123, "//foo.bar/C/F/_/FC");

        check_string_url_template_substitution(foo_bar_d1_d2_d3_id, "baz", "//foo.bar/K/N/G/C9GNK");
        check_string_url_template_substitution(foo_bar_d1_d2_d3_id, "z", "//foo.bar/8/F/_/F8");
        check_string_url_template_substitution(
            foo_bar_d1_d2_d3_id,
            "àbc",
            "//foo.bar/O/O/4/OEG64OO",
        );

        check_url_template_substitution(foo_bar_id64, 0, "//foo.bar/AA%3D%3D");
        check_url_template_substitution(foo_bar_id64, 14_000_000, "//foo.bar/1Z-A");
        check_url_template_substitution(foo_bar_id64, 17_000_000, "//foo.bar/AQNmQA%3D%3D");

        check_string_url_template_substitution(foo_bar_id64, "àbc", "//foo.bar/w6BiYw%3D%3D");
    }

    #[test]
    fn rejects_invalid_format() {
        let mut bad_format = codepoints_only();
        bad_format.write_at("format", 3u8);

        let font_bytes = create_ift_font(
            FontRef::new(test_data::ift::IFT_BASE).unwrap(),
            Some(&bad_format),
            Some(&codepoints_only()),
        );
        let font = FontRef::new(&font_bytes).unwrap();
        assert_eq!(
            PatchMap::new(&font).unwrap_err(),
            ReadError::InvalidFormat(3)
        );
    }

    fn patch_with_intersection(
        applied_entries_start: usize,
        index: u32,
        intersection_info: IntersectionInfo,
    ) -> PatchMapEntry {
        let url =
            PatchUrl::expand_template(RELATIVE_URL_TEMPLATE, &PatchId::Numeric(index)).unwrap();
        let mut e = url.into_entry(
            vec![],
            IftTableTag::Ift(compat_id()),
            PatchFormat::TableKeyed {
                fully_invalidating: true,
            },
            intersection_info,
        );
        e.application_bit_indices
            .insert(applied_entries_start as u32 + index);
        e
    }

    #[test]
    fn patch_map_codepoints_only() {
        let font_bytes = create_ift_font(
            FontRef::new(test_data::ift::IFT_BASE).unwrap(),
            Some(&codepoints_only()),
            None,
        );
        let font = FontRef::new(&font_bytes).unwrap();

        let e1 = f2(1, codepoints_only().offset_for("entries[0]"), 0);
        let e3 = f2(3, codepoints_only().offset_for("entries[2]"), 2);
        let e4 = f2(4, codepoints_only().offset_for("entries[3]"), 3);
        test_intersection(&font, [], [], []);
        test_intersection(&font, [0x02], [], [e1.clone()]);
        test_intersection(&font, [0x15], [], [e3.clone()]);
        test_intersection(&font, [0x07], [], [e1.clone(), e3.clone()]);
        test_intersection(&font, [80_007], [], [e4.clone()]);

        test_intersection_with_all(&font, [], [e1.clone(), e3.clone(), e4.clone()]);
    }

    #[test]
    fn patch_map_features_and_design_space() {
        let font_bytes = create_ift_font(
            FontRef::new(test_data::ift::IFT_BASE).unwrap(),
            Some(&features_and_design_space()),
            None,
        );
        let font = FontRef::new(&font_bytes).unwrap();

        let e1 = f2(1, features_and_design_space().offset_for("entries[0]"), 0);
        let e2 = f2(2, features_and_design_space().offset_for("entries[1]"), 1);
        let e3 = f2(3, features_and_design_space().offset_for("entries[2]"), 2);

        test_intersection(&font, [], [], []);
        test_intersection(&font, [0x02], [], []);
        test_intersection(&font, [0x50], [Tag::new(b"rlig")], []);
        test_intersection(&font, [0x02], [Tag::new(b"rlig")], [e2.clone()]);

        test_design_space_intersection(
            &font,
            [0x02],
            FeatureSet::from([Tag::new(b"rlig")]),
            DesignSpace::from([(
                Tag::new(b"wdth"),
                [Fixed::from_f64(0.7)..=Fixed::from_f64(0.8)]
                    .into_iter()
                    .collect(),
            )]),
            [e2],
        );

        test_design_space_intersection(
            &font,
            [0x05],
            FeatureSet::from([Tag::new(b"smcp")]),
            DesignSpace::from([(
                Tag::new(b"wdth"),
                [Fixed::from_f64(0.7)..=Fixed::from_f64(0.8)]
                    .into_iter()
                    .collect(),
            )]),
            [e1.clone()],
        );
        test_design_space_intersection(
            &font,
            [0x05],
            FeatureSet::from([Tag::new(b"smcp")]),
            DesignSpace::from([(
                Tag::new(b"wdth"),
                [Fixed::from_f64(0.2)..=Fixed::from_f64(0.3)]
                    .into_iter()
                    .collect(),
            )]),
            [e3.clone()],
        );
        test_design_space_intersection(
            &font,
            [0x55],
            FeatureSet::from([Tag::new(b"smcp")]),
            DesignSpace::from([(
                Tag::new(b"wdth"),
                [Fixed::from_f64(0.2)..=Fixed::from_f64(0.3)]
                    .into_iter()
                    .collect(),
            )]),
            [],
        );
        test_design_space_intersection(
            &font,
            [0x05],
            FeatureSet::from([Tag::new(b"smcp")]),
            DesignSpace::from([(
                Tag::new(b"wdth"),
                [Fixed::from_f64(1.2)..=Fixed::from_f64(1.3)]
                    .into_iter()
                    .collect(),
            )]),
            [],
        );

        test_design_space_intersection(
            &font,
            [0x05],
            FeatureSet::from([Tag::new(b"smcp")]),
            DesignSpace::from([(
                Tag::new(b"wdth"),
                [
                    Fixed::from_f64(0.2)..=Fixed::from_f64(0.3),
                    Fixed::from_f64(0.7)..=Fixed::from_f64(0.8),
                ]
                .into_iter()
                .collect(),
            )]),
            [e1.clone(), e3.clone()],
        );
        test_design_space_intersection(
            &font,
            [0x05],
            FeatureSet::from([Tag::new(b"smcp")]),
            DesignSpace::from([(
                Tag::new(b"wdth"),
                [Fixed::from_f64(2.2)..=Fixed::from_f64(2.3)]
                    .into_iter()
                    .collect(),
            )]),
            [e3.clone()],
        );
        test_design_space_intersection(
            &font,
            [0x05],
            FeatureSet::from([Tag::new(b"smcp")]),
            DesignSpace::from([(
                Tag::new(b"wdth"),
                [
                    Fixed::from_f64(2.2)..=Fixed::from_f64(2.3),
                    Fixed::from_f64(1.2)..=Fixed::from_f64(1.3),
                ]
                .into_iter()
                .collect(),
            )]),
            [e3],
        );
    }

    #[test]
    fn patch_map_all_features() {
        let font_bytes = create_ift_font(
            FontRef::new(test_data::ift::IFT_BASE).unwrap(),
            Some(&features_and_design_space()),
            None,
        );
        let font = FontRef::new(&font_bytes).unwrap();

        let e1 = f2(1, features_and_design_space().offset_for("entries[0]"), 0);
        let e2 = f2(2, features_and_design_space().offset_for("entries[1]"), 1);
        let e3 = f2(3, features_and_design_space().offset_for("entries[2]"), 2);

        test_design_space_intersection(
            &font,
            [0x06],
            FeatureSet::all(),
            DesignSpace::from([(
                Tag::new(b"wdth"),
                [Fixed::from_f64(0.7)..=Fixed::from_f64(2.2)]
                    .into_iter()
                    .collect(),
            )]),
            [e1, e2, e3],
        );
    }

    #[test]
    fn patch_map_all_design_space() {
        let font_bytes = create_ift_font(
            FontRef::new(test_data::ift::IFT_BASE).unwrap(),
            Some(&features_and_design_space()),
            None,
        );
        let font = FontRef::new(&font_bytes).unwrap();

        let e1 = f2(1, features_and_design_space().offset_for("entries[0]"), 0);
        let e2 = f2(2, features_and_design_space().offset_for("entries[1]"), 1);
        let e3 = f2(3, features_and_design_space().offset_for("entries[2]"), 2);

        test_design_space_intersection(
            &font,
            [0x05],
            FeatureSet::from([Tag::new(b"smcp")]),
            DesignSpace::all(),
            [e1.clone(), e3.clone()],
        );

        test_design_space_intersection(
            &font,
            [0x05],
            FeatureSet::all(),
            DesignSpace::all(),
            [e1, e2, e3],
        );
    }

    #[test]
    fn patch_map_with_duplicate_urls() {
        // The mapping is set up to contain multiple entries that have the same url.
        // Checks that application bit indices get correctly recorded.
        let mut buffer = codepoints_only();
        buffer.write_at("entry_count", Uint24::new(5));
        let buffer = buffer
            .push(0b00010100u8) // DELTA | CODEPOINT 1
            .push(Int24::new(-8)) // entry delta -4
            .extend([0b00001101, 0b00000011, 0b00110001u8]); // {0..17}

        let font_bytes = create_ift_font(
            FontRef::new(test_data::ift::IFT_BASE).unwrap(),
            Some(&buffer),
            None,
        );
        let font = FontRef::new(&font_bytes).unwrap();

        let mut e1 = f2(1, buffer.offset_for("entries[0]"), 0);
        let mut e5 = f2(1, buffer.offset_for("entries[3]") + 7, 4);

        e1.application_bit_index.union(&e5.application_bit_index);
        e5.application_bit_index.union(&e1.application_bit_index);

        test_intersection(&font, [], [], []);
        test_intersection(&font, [0x02], [], [e1, e5]);
    }

    #[test]
    fn patch_map_with_non_intersecting_duplicate_url() {
        let mut buffer = codepoints_only();
        buffer.write_at("entry_count", Uint24::new(5));
        let buffer = buffer
            .push(0b00100100u8) // DELTA | CODEPOINT 2
            .push(Int24::new(-8)) // entry delta -4, reusing entry 1's URL
            .push(30u16) // bias
            .extend([0b00001101, 0b00000011, 0b00110001u8]); // {30..47}

        let font_bytes = create_ift_font(
            FontRef::new(test_data::ift::IFT_BASE).unwrap(),
            Some(&buffer),
            None,
        );
        let font = FontRef::new(&font_bytes).unwrap();

        let mut e1 = f2(1, buffer.offset_for("entries[0]"), 0);
        let mut e5 = f2(1, buffer.offset_for("entries[3]") + 7, 4);
        e1.application_bit_index.union(&e5.application_bit_index);
        e5.application_bit_index.union(&e1.application_bit_index);

        // Only one entry intersects in each case, but both application bits
        // must survive moving the aggregated set into the unique output patch.
        test_intersection(&font, [2], [], [e1]);
        test_intersection(&font, [32], [], [e5]);
    }

    #[test]
    fn patch_map_intersection_info() {
        let mut map = features_and_design_space();
        map.write_at("patch_format", 1u8);

        let font_bytes = create_ift_font(
            FontRef::new(test_data::ift::IFT_BASE).unwrap(),
            Some(&map),
            None,
        );
        let font = FontRef::new(&font_bytes).unwrap();

        // Case 1
        let patches = PatchMap::new(&font)
            .unwrap()
            .intersecting_patches(&SubsetDefinition::new(
                IntSet::from([10, 15, 22]),
                FeatureSet::from([Tag::new(b"rlig"), Tag::new(b"liga")]),
                Default::default(),
            ))
            .unwrap();
        assert_eq!(
            patches,
            vec![patch_with_intersection(
                map.offset_for("entries[1]") * 8 + 4,
                2,
                IntersectionInfo::new(2, 1, 1),
            ),]
        );

        // Case 2
        let patches = PatchMap::new(&font)
            .unwrap()
            .intersecting_patches(&SubsetDefinition::new(
                IntSet::from([10, 15, 22]),
                FeatureSet::from([Tag::new(b"rlig"), Tag::new(b"liga"), Tag::new(b"smcp")]),
                DesignSpace::from([(
                    Tag::new(b"wght"),
                    [Fixed::from_i32(505)..=Fixed::from_i32(800)]
                        .into_iter()
                        .collect(),
                )]),
            ))
            .unwrap();
        assert_eq!(
            patches,
            vec![
                patch_with_intersection(
                    map.offset_for("entries[1]") * 8 + 4,
                    2,
                    IntersectionInfo::new(2, 1, 1),
                ),
                patch_with_intersection(
                    map.offset_for("entries[2]") * 8 + 3,
                    3,
                    IntersectionInfo::from_design_space(
                        3,
                        1,
                        [(Tag::new(b"wght"), Fixed::from_i32(195))],
                        2
                    ),
                ),
            ]
        );
    }

    #[test]
    fn patch_map_invalid_child_indices() {
        let mut builder = child_indices();
        builder.write_at("entries[6]_child", Uint24::new(6));

        let font_bytes = create_ift_font(
            FontRef::new(test_data::ift::IFT_BASE).unwrap(),
            Some(&builder),
            None,
        );
        let font = FontRef::new(&font_bytes).unwrap();

        assert_eq!(
            PatchMap::new(&font).unwrap_err(),
            ReadError::MalformedData("Child index must refer to only prior entries.")
        );
    }

    #[test]
    fn patch_map_disjunctive_child_indices() {
        let font_bytes = create_ift_font(
            FontRef::new(test_data::ift::IFT_BASE).unwrap(),
            Some(&child_indices()),
            None,
        );
        let font = FontRef::new(&font_bytes).unwrap();

        let e3 = f2(3, child_indices().offset_for("entries[2]"), 2);
        let e5 = f2(5, child_indices().offset_for("entries[4]"), 4);
        let e6 = f2(6, child_indices().offset_for("entries[5]"), 5);
        let e7 = f2(7, child_indices().offset_for("entries[6]"), 6);
        let e8 = f2(8, child_indices().offset_for("entries[7]"), 7);
        let e9 = f2(9, child_indices().offset_for("entries[8]"), 8);
        test_intersection(&font, [], [], []);
        test_intersection(&font, [0x05], [], [e5.clone(), e7.clone(), e8.clone()]);
        test_intersection(&font, [0x65], [], []);
        test_intersection(
            &font,
            [0x05, 0x65],
            [],
            [e5.clone(), e7.clone(), e8.clone(), e9],
        );

        test_design_space_intersection(
            &font,
            [],
            FeatureSet::from([Tag::new(b"rlig")]),
            DesignSpace::from([(
                Tag::new(b"wght"),
                [Fixed::from_i32(500)..=Fixed::from_i32(500)]
                    .into_iter()
                    .collect(),
            )]),
            [e3.clone(), e6.clone(), e7.clone(), e8.clone()],
        );

        test_design_space_intersection(
            &font,
            [0x05],
            FeatureSet::from([Tag::new(b"rlig")]),
            DesignSpace::from([(
                Tag::new(b"wght"),
                [Fixed::from_i32(500)..=Fixed::from_i32(500)]
                    .into_iter()
                    .collect(),
            )]),
            [e3, e5, e6, e7, e8],
        );
    }

    #[test]
    fn patch_map_conjunctive_child_indices() {
        let mut builder = child_indices();
        builder.write_at("entries[6]_child_count", 0b10000000u8 | 4u8);

        let font_bytes = create_ift_font(
            FontRef::new(test_data::ift::IFT_BASE).unwrap(),
            Some(&builder),
            None,
        );
        let font = FontRef::new(&font_bytes).unwrap();

        let e2 = f2(2, child_indices().offset_for("entries[1]"), 1);
        let e3 = f2(3, child_indices().offset_for("entries[2]"), 2);
        let e4 = f2(4, child_indices().offset_for("entries[3]"), 3);
        let e5 = f2(5, child_indices().offset_for("entries[4]"), 4);
        let e6 = f2(6, child_indices().offset_for("entries[5]"), 5);
        let e7 = f2(7, child_indices().offset_for("entries[6]"), 6);
        let e8 = f2(8, child_indices().offset_for("entries[7]"), 7);
        test_intersection(&font, [0x05], [], [e5.clone(), e8.clone()]);
        test_design_space_intersection(
            &font,
            [0x05, 51],
            FeatureSet::from([Tag::new(b"liga"), Tag::new(b"rlig")]),
            DesignSpace::from([(
                Tag::new(b"wght"),
                [
                    Fixed::from_i32(75)..=Fixed::from_i32(75),
                    Fixed::from_i32(500)..=Fixed::from_i32(500),
                ]
                .into_iter()
                .collect(),
            )]),
            [e2, e3, e4, e5, e6, e7, e8],
        );
    }

    #[test]
    fn patch_map_conjunctive_child_indices_intersection_info() {
        let mut builder = child_indices();
        builder.write_at("entries[6]_child_count", 0b10000000u8 | 4u8);
        builder.write_at("encoding", 1u8);

        let font_bytes = create_ift_font(
            FontRef::new(test_data::ift::IFT_BASE).unwrap(),
            Some(&builder),
            None,
        );
        let font = FontRef::new(&font_bytes).unwrap();

        let patches = PatchMap::new(&font)
            .unwrap()
            .intersecting_patches(&SubsetDefinition::new(
                IntSet::from([6, 51, 22]),
                FeatureSet::from([Tag::new(b"rlig"), Tag::new(b"liga")]),
                DesignSpace::from([(
                    Tag::new(b"wght"),
                    [Fixed::from_i32(75)..=Fixed::from_i32(300)]
                        .into_iter()
                        .collect(),
                )]),
            ))
            .unwrap();

        let e = patches
            .into_iter()
            .find(|p| p.url().as_str() == "foo/0S")
            .unwrap();

        let mut expected_info = IntersectionInfo::new(3, 2, 6);
        expected_info
            .intersecting_design_space
            .insert(Tag::new(b"wght"), Fixed::from_i32(125)); // [75..100] + [200..300]

        assert_eq!(
            e,
            patch_with_intersection(
                builder.offset_for("entries[6]") * 8 + 6 - 7,
                7,
                expected_info,
            ),
        );
    }

    #[test]
    fn patch_map_custom_ids() {
        let font_bytes = create_ift_font(
            FontRef::new(test_data::ift::IFT_BASE).unwrap(),
            Some(&custom_ids()),
            None,
        );
        let font = FontRef::new(&font_bytes).unwrap();

        let e0 = f2(0, custom_ids().offset_for("entries[0]"), 0);
        let e6 = f2(6, custom_ids().offset_for("entries[1]"), 1);
        let e15 = f2(15, custom_ids().offset_for("entries[3]"), 3);

        test_intersection_with_all(&font, [], [e0, e6, e15]);
    }

    #[test]
    fn patch_map_custom_preload_ids() {
        let font_bytes = create_ift_font(
            FontRef::new(test_data::ift::IFT_BASE).unwrap(),
            Some(&table_keyed_with_preload_urls()),
            None,
        );
        let font = FontRef::new(&font_bytes).unwrap();

        let e0 = f2(
            1,
            table_keyed_with_preload_urls().offset_for("entries[0]"),
            0,
        );
        let e1 = f2p(
            vec![9, 10, 6],
            table_keyed_with_preload_urls().offset_for("entries[1]"),
            1,
        );
        let e2 = f2p(
            vec![2, 3],
            table_keyed_with_preload_urls().offset_for("entries[2]"),
            2,
        );
        let e3 = f2(
            4,
            table_keyed_with_preload_urls().offset_for("entries[3]"),
            3,
        );

        test_intersection_with_all(&font, [], [e0, e1, e2, e3]);
    }

    #[test]
    fn patch_map_custom_encoding() {
        let mut data = custom_ids();
        data.write_at("entry[4] encoding", 1u8); // Tabled Keyed Full Invalidation.

        let font_bytes = create_ift_font(
            FontRef::new(test_data::ift::IFT_BASE).unwrap(),
            Some(&data),
            None,
        );
        let font = FontRef::new(&font_bytes).unwrap();

        let patches = PatchMap::new(&font)
            .unwrap()
            .intersecting_patches(&SubsetDefinition::new(
                IntSet::all(),
                FeatureSet::from([]),
                Default::default(),
            ))
            .unwrap();

        let encodings: Vec<PatchFormat> = patches.into_iter().map(|e| e.format).collect();
        assert_eq!(
            encodings,
            vec![
                PatchFormat::GlyphKeyed,
                PatchFormat::GlyphKeyed,
                PatchFormat::TableKeyed {
                    fully_invalidating: true,
                },
            ]
        );
    }

    #[test]
    fn patch_map_id_strings() {
        let font_bytes = create_ift_font(
            FontRef::new(test_data::ift::IFT_BASE).unwrap(),
            Some(&string_ids()),
            None,
        );
        let font = FontRef::new(&font_bytes).unwrap();

        let patches = PatchMap::new(&font)
            .unwrap()
            .intersecting_patches(&SubsetDefinition::new(
                IntSet::all(),
                FeatureSet::from([]),
                Default::default(),
            ))
            .unwrap();

        let urls: Vec<PatchUrl> = patches.into_iter().map(|e| e.url).collect();
        let expected_urls: Vec<_> = ["", "abc", "defg", "defg", "hij", ""]
            .iter()
            .map(|id| PatchId::String(Vec::from(id.as_bytes())))
            .map(|id| PatchUrl::expand_template(RELATIVE_URL_TEMPLATE, &id).unwrap())
            .collect();
        assert_eq!(urls, expected_urls);
    }

    #[test]
    fn patch_map_id_strings_with_preloads() {
        let font_bytes = create_ift_font(
            FontRef::new(test_data::ift::IFT_BASE).unwrap(),
            Some(&string_ids_with_preloads()),
            None,
        );
        let font = FontRef::new(&font_bytes).unwrap();

        let patches = PatchMap::new(&font)
            .unwrap()
            .intersecting_patches(&SubsetDefinition::new(
                IntSet::all(),
                FeatureSet::from([]),
                Default::default(),
            ))
            .unwrap();

        let urls: Vec<Vec<PatchUrl>> = patches
            .into_iter()
            .map(|e| {
                let mut ids = vec![e.url];
                ids.extend(e.preload_urls.clone());
                ids
            })
            .collect();

        let expected_urls = vec![
            vec![""],
            vec!["abc", "", "defg"],
            vec!["defg"],
            vec!["hij"],
            vec![""],
        ];
        let expected_urls = expected_urls
            .into_iter()
            .map(|group| {
                group
                    .iter()
                    .map(|id| PatchId::String(Vec::from(id.as_bytes())))
                    .map(|id| PatchUrl::expand_template(RELATIVE_URL_TEMPLATE, &id).unwrap())
                    .collect::<Vec<PatchUrl>>()
            })
            .collect::<Vec<Vec<PatchUrl>>>();

        assert_eq!(urls, expected_urls);
    }

    #[test]
    fn patch_map_id_strings_too_short() {
        let mut data = string_ids();
        data.write_at("entry[4] id length", Uint24::new(4));

        let font_bytes = create_ift_font(
            FontRef::new(test_data::ift::IFT_BASE).unwrap(),
            Some(&data),
            None,
        );
        let font = FontRef::new(&font_bytes).unwrap();

        assert!(PatchMap::new(&font).is_err());
    }

    #[test]
    fn patch_map_invalid_design_space() {
        let mut data = features_and_design_space();
        data.write_at("wdth start", 0x20000u32);

        let font_bytes = create_ift_font(
            FontRef::new(test_data::ift::IFT_BASE).unwrap(),
            Some(&data),
            None,
        );
        let font = FontRef::new(&font_bytes).unwrap();

        assert!(PatchMap::new(&font).is_err());
    }

    #[test]
    fn patch_map_invalid_sparse_bit_set() {
        let data = codepoints_only();
        let font_bytes = create_ift_font(
            FontRef::new(test_data::ift::IFT_BASE).unwrap(),
            Some(&data[..(data.len() - 1)]),
            None,
        );
        let font = FontRef::new(&font_bytes).unwrap();

        assert!(PatchMap::new(&font).is_err());
    }

    #[test]
    fn patch_map_negative_entry_id() {
        let mut data = custom_ids();
        data.write_at("entries[1].id_delta", Int24::new(-4));

        let font_bytes = create_ift_font(
            FontRef::new(test_data::ift::IFT_BASE).unwrap(),
            Some(&data),
            None,
        );
        let font = FontRef::new(&font_bytes).unwrap();

        assert!(PatchMap::new(&font).is_err());
    }

    #[test]
    fn patch_map_negative_entry_id_on_ignored() {
        let mut data = custom_ids();
        data.write_at("id delta - ignored entry", Int24::new(-20));

        let font_bytes = create_ift_font(
            FontRef::new(test_data::ift::IFT_BASE).unwrap(),
            Some(&data),
            None,
        );
        let font = FontRef::new(&font_bytes).unwrap();

        assert!(PatchMap::new(&font).is_err());
    }

    #[test]
    fn patch_map_entry_id_overflow() {
        let count = 1023;
        let mut data = custom_ids();
        data.write_at("entry_count", Uint24::new(count + 5));

        for _ in 0..count {
            data = data
                .push(0b01000100u8) // format = ID_DELTA | IGNORED
                .push(Int24::new(0x7FFFFE)); // delta = max(i24) / 2
        }

        // at this point the second last entry id is:
        // 15 +                   # last entry id from the first 4 entries
        // count * (7FFFFE/2 + 1) # sum of added deltas
        //
        // So the max delta without overflow on the last entry is:
        //
        // u32::MAX - second last entry id - 1
        //
        // The -1 is needed because the last entry implicitly includes a + 1
        let max_delta_without_overflow =
            (u32::MAX - ((15 + count * ((0x7FFFFE / 2) + 1)) + 1)) as i32;
        data = data
            .push(0b01000100u8) // format = ID_DELTA | IGNORED
            .push_with_tag(Int24::new(max_delta_without_overflow * 2), "last delta"); // delta

        // Check one less than max doesn't overflow
        let font_bytes = create_ift_font(
            FontRef::new(test_data::ift::IFT_BASE).unwrap(),
            Some(&data),
            None,
        );
        let font = FontRef::new(&font_bytes).unwrap();

        assert!(PatchMap::new(&font).is_ok());

        // Check one more does overflow
        data.write_at("last delta", Int24::new(max_delta_without_overflow + 2));

        let font_bytes = create_ift_font(
            FontRef::new(test_data::ift::IFT_BASE).unwrap(),
            Some(&data),
            None,
        );
        let font = FontRef::new(&font_bytes).unwrap();

        assert!(PatchMap::new(&font).is_err());
    }

    #[test]
    fn intersection_info_ordering() {
        // these are in the correct order
        let v1 = IntersectionInfo::new(5, 9, 1);
        let v2 = IntersectionInfo::new(5, 10, 2);
        let v3 = IntersectionInfo::new(5, 10, 1);
        let v4 = IntersectionInfo::new(6, 1, 10);
        let v5 = IntersectionInfo::new(6, 1, 9);

        assert_eq!(v1.cmp(&v1), Ordering::Equal);

        assert_eq!(v1.cmp(&v2), Ordering::Less);
        assert_eq!(v2.cmp(&v1), Ordering::Greater);

        assert_eq!(v2.cmp(&v3), Ordering::Less);
        assert_eq!(v3.cmp(&v2), Ordering::Greater);

        assert_eq!(v3.cmp(&v4), Ordering::Less);
        assert_eq!(v4.cmp(&v3), Ordering::Greater);

        assert_eq!(v4.cmp(&v5), Ordering::Less);
        assert_eq!(v5.cmp(&v4), Ordering::Greater);

        assert_eq!(v3.cmp(&v5), Ordering::Less);
        assert_eq!(v5.cmp(&v3), Ordering::Greater);
    }

    #[test]
    fn intersection_info_ordering_with_design_space() {
        let aaaa = Tag::new(b"aaaa");
        let bbbb = Tag::new(b"bbbb");

        // these are in the correct order
        let v1 = IntersectionInfo::from_design_space(1, 0, [(aaaa, 4i32.into())], 0);
        let v2 = IntersectionInfo::from_design_space(
            1,
            0,
            [(aaaa, 5i32.into()), (bbbb, 2i32.into())],
            0,
        );
        let v3 = IntersectionInfo::from_design_space(1, 0, [(aaaa, 6i32.into())], 0);
        let v4 = IntersectionInfo::from_design_space(
            1,
            0,
            [(aaaa, 6i32.into()), (bbbb, 2i32.into())],
            0,
        );
        let v5 = IntersectionInfo::from_design_space(1, 0, [(bbbb, 1i32.into())], 0);
        let v6 = IntersectionInfo::from_design_space(2, 0, [(aaaa, 1i32.into())], 0);

        assert_eq!(v1.cmp(&v1), Ordering::Equal);

        assert_eq!(v1.cmp(&v2), Ordering::Less);
        assert_eq!(v2.cmp(&v1), Ordering::Greater);

        assert_eq!(v2.cmp(&v3), Ordering::Less);
        assert_eq!(v3.cmp(&v2), Ordering::Greater);

        assert_eq!(v3.cmp(&v4), Ordering::Less);
        assert_eq!(v4.cmp(&v3), Ordering::Greater);

        assert_eq!(v4.cmp(&v5), Ordering::Less);
        assert_eq!(v5.cmp(&v4), Ordering::Greater);

        assert_eq!(v5.cmp(&v6), Ordering::Less);
        assert_eq!(v6.cmp(&v5), Ordering::Greater);

        assert_eq!(v3.cmp(&v5), Ordering::Less);
        assert_eq!(v5.cmp(&v3), Ordering::Greater);
    }

    #[test]
    fn entry_design_codepoints_intersection() {
        let url = PatchUrl::expand_template(RELATIVE_URL_TEMPLATE, &PatchId::Numeric(0)).unwrap();

        let s1 = SubsetDefinition::codepoints([3, 5, 7].into_iter().collect());
        let s2 = SubsetDefinition::codepoints([13, 15, 17].into_iter().collect());
        let s3 = SubsetDefinition::codepoints([7, 13].into_iter().collect());

        let e1 = Entry {
            subset_definition: s1.clone(),
            child_indices: Default::default(),
            conjunctive_child_match: Default::default(),
            ignored: false,

            url: url.clone(),
            preload_urls: vec![],
            format: PatchFormat::GlyphKeyed,
            application_flag_bit_index: 0,
        };
        let e2 = Entry {
            subset_definition: Default::default(),
            child_indices: Default::default(),
            conjunctive_child_match: Default::default(),
            ignored: false,

            url: url.clone(),
            preload_urls: vec![],
            format: PatchFormat::GlyphKeyed,
            application_flag_bit_index: 0,
        };

        assert!(e1.intersects(&s1));
        assert_eq!(s1.intersection(&s1), s1);

        assert!(!e1.intersects(&s2));
        assert_eq!(s1.intersection(&s2), Default::default());

        assert!(e1.intersects(&s3));
        assert_eq!(
            s1.intersection(&s3),
            SubsetDefinition::codepoints([7].into_iter().collect())
        );

        assert!(e2.intersects(&s1));
        assert_eq!(
            SubsetDefinition::default().intersection(&s1),
            Default::default()
        );
    }

    #[test]
    fn entry_design_space_intersection() {
        let url = PatchUrl::expand_template(RELATIVE_URL_TEMPLATE, &PatchId::Numeric(0)).unwrap();

        let s1 = SubsetDefinition::new(
            Default::default(),
            Default::default(),
            DesignSpace::from([
                (
                    Tag::new(b"aaaa"),
                    [Fixed::from_i32(100)..=Fixed::from_i32(200)]
                        .into_iter()
                        .collect(),
                ),
                (
                    Tag::new(b"bbbb"),
                    [
                        Fixed::from_i32(300)..=Fixed::from_i32(600),
                        Fixed::from_i32(700)..=Fixed::from_i32(900),
                    ]
                    .into_iter()
                    .collect(),
                ),
            ]),
        );
        let s2 = SubsetDefinition::new(
            Default::default(),
            Default::default(),
            DesignSpace::from([
                (
                    Tag::new(b"bbbb"),
                    [Fixed::from_i32(100)..=Fixed::from_i32(200)]
                        .into_iter()
                        .collect(),
                ),
                (
                    Tag::new(b"cccc"),
                    [Fixed::from_i32(300)..=Fixed::from_i32(600)]
                        .into_iter()
                        .collect(),
                ),
            ]),
        );
        let s3 = SubsetDefinition::new(
            Default::default(),
            Default::default(),
            DesignSpace::from([
                (
                    Tag::new(b"bbbb"),
                    [Fixed::from_i32(500)..=Fixed::from_i32(800)]
                        .into_iter()
                        .collect(),
                ),
                (
                    Tag::new(b"cccc"),
                    [Fixed::from_i32(300)..=Fixed::from_i32(600)]
                        .into_iter()
                        .collect(),
                ),
            ]),
        );
        let s4 = SubsetDefinition::new(
            Default::default(),
            Default::default(),
            DesignSpace::from([(
                Tag::new(b"bbbb"),
                [
                    Fixed::from_i32(500)..=Fixed::from_i32(600),
                    Fixed::from_i32(700)..=Fixed::from_i32(800),
                ]
                .into_iter()
                .collect(),
            )]),
        );

        let e1 = Entry {
            subset_definition: s1.clone(),
            child_indices: Default::default(),
            conjunctive_child_match: Default::default(),
            ignored: false,

            url: url.clone(),
            preload_urls: vec![],
            format: PatchFormat::GlyphKeyed,
            application_flag_bit_index: 0,
        };

        let e2 = Entry {
            subset_definition: Default::default(),
            child_indices: Default::default(),
            conjunctive_child_match: Default::default(),
            ignored: false,

            url: url.clone(),
            preload_urls: vec![],
            format: PatchFormat::GlyphKeyed,
            application_flag_bit_index: 0,
        };

        assert!(e1.intersects(&s1));
        assert_eq!(s1.intersection(&s1), s1.clone());

        assert!(!e1.intersects(&s2));
        assert_eq!(s1.intersection(&s2), Default::default());

        assert!(e1.intersects(&s3));
        assert_eq!(s1.intersection(&s3), s4.clone());

        assert!(e2.intersects(&s1));
        assert_eq!(
            SubsetDefinition::default().intersection(&s1),
            SubsetDefinition::default()
        );
    }

    #[test]
    fn feature_set_extend_insert() {
        let mut features: FeatureSet = Default::default();

        let foo = Tag::from_str("fooo").unwrap();
        let bar = Tag::from_str("baar").unwrap();
        let baz = Tag::from_str("baaz").unwrap();

        features.extend([foo, bar]);
        features.insert(baz);
        features.insert(foo);

        assert_eq!(features, FeatureSet::from([foo, bar, baz]));
        assert_eq!(features.as_slice(), Some([bar, baz, foo].as_slice()));

        let mut features: FeatureSet = FeatureSet::all();

        features.extend([foo, bar]);
        features.insert(baz);
        features.insert(foo);

        assert_eq!(features, FeatureSet::all());
        assert!(features.is_all());
    }

    #[test]
    fn applicative_bit_indices_are_ordered() {
        let ints = [50, 10, 30, 10, 50];
        let int_subsets = (0..ints.len())
            .flat_map(|start| (start..ints.len()).map(move |end| (start, end)))
            .map(|(start, end)| &ints[start..end]);
        for ints in int_subsets {
            let expected: Vec<u32> = BTreeSet::from_iter(ints.iter().copied())
                .into_iter()
                .collect();
            let mut indices = ApplicativeBitIndices::Empty;
            for int in ints {
                indices.insert(*int);
            }
            assert_eq!(
                indices.iter().collect::<Vec<u32>>(),
                expected,
                "ApplicativeBitIndices did not produce sorted ints."
            );
        }
    }

    #[test]
    fn has_intersecting_patches_with_many_entries_and_children() {
        let url = PatchUrl::new("patch");
        // Test both the 257..=1024 inline tier and the >1024 heap fallback tier.
        for total_entries in [300usize, 1100usize] {
            let mut entries = Vec::with_capacity(total_entries);
            let leaf_count = total_entries - 2;
            for i in 0..leaf_count {
                entries.push(Entry {
                    subset_definition: SubsetDefinition::codepoints(IntSet::from(
                        [1000 + i as u32],
                    )),
                    child_indices: vec![],
                    conjunctive_child_match: false,
                    ignored: true,
                    url: url.clone(),
                    preload_urls: vec![],
                    format: PatchFormat::GlyphKeyed,
                    application_flag_bit_index: i as u32,
                });
            }
            let c1 = 10usize;
            let c2 = leaf_count - 10;
            let c3 = leaf_count - 5;
            // Conjunctive parent requiring c1 AND c2
            entries.push(Entry {
                subset_definition: SubsetDefinition::default(),
                child_indices: vec![c1, c2],
                conjunctive_child_match: true,
                ignored: false,
                url: url.clone(),
                preload_urls: vec![],
                format: PatchFormat::GlyphKeyed,
                application_flag_bit_index: leaf_count as u32,
            });
            // Disjunctive parent referencing conjunctive parent OR c3
            entries.push(Entry {
                subset_definition: SubsetDefinition::default(),
                child_indices: vec![leaf_count, c3],
                conjunctive_child_match: false,
                ignored: false,
                url: url.clone(),
                preload_urls: vec![],
                format: PatchFormat::GlyphKeyed,
                application_flag_bit_index: (leaf_count + 1) as u32,
            });

            let table = IftTable::from_entries(IftTableTag::Ift(compat_id()), entries);
            let patch_map = PatchMap {
                tables: [Some(table), None],
            };

            let cp1 = 1000 + c1 as u32;
            let cp2 = 1000 + c2 as u32;
            let cp3 = 1000 + c3 as u32;
            for cps in [
                vec![],
                vec![cp1],
                vec![cp2],
                vec![cp1, cp2],
                vec![cp3],
                vec![9999],
            ] {
                let subset = SubsetDefinition::codepoints(IntSet::from_iter(cps));
                let patches = patch_map.intersecting_patches(&subset).unwrap();
                assert_eq!(
                    patch_map.has_intersecting_patches(&subset),
                    !patches.is_empty(),
                    "disagreement for {subset:?} (total_entries={total_entries})"
                );
            }
            assert!(!patch_map
                .has_intersecting_patches(&SubsetDefinition::codepoints(IntSet::from([cp1]))));
            assert!(patch_map
                .has_intersecting_patches(&SubsetDefinition::codepoints(IntSet::from([cp1, cp2]))));
            assert!(patch_map
                .has_intersecting_patches(&SubsetDefinition::codepoints(IntSet::from([cp3]))));
        }
    }

    fn make_test_entry(
        subset_definition: SubsetDefinition,
        child_indices: Vec<usize>,
        conjunctive_child_match: bool,
        ignored: bool,
        bit_index: u32,
    ) -> Entry {
        Entry {
            subset_definition,
            child_indices,
            conjunctive_child_match,
            ignored,
            url: PatchUrl::new("patch"),
            preload_urls: vec![],
            format: PatchFormat::GlyphKeyed,
            application_flag_bit_index: bit_index,
        }
    }

    #[test]
    fn partitioned_index_matches_intersecting_patches_all_buckets() {
        let wght = Tag::new(b"wght");
        let smcp = Tag::new(b"smcp");
        let liga = Tag::new(b"liga");

        let entries = vec![
            // 0: plain_cp (non-ASCII Cyrillic)
            make_test_entry(
                SubsetDefinition::codepoints(IntSet::from([0x0410, 0x0411])),
                vec![],
                false,
                false,
                0,
            ),
            // 1: ds_and_cp (wght 100..=400 + non-Latin Greek) - tests the Roboto nuance
            make_test_entry(
                SubsetDefinition::new(
                    IntSet::from([0x0391]),
                    Default::default(),
                    DesignSpace::from([(
                        wght,
                        [Fixed::from_i32(100)..=Fixed::from_i32(400)]
                            .into_iter()
                            .collect(),
                    )]),
                ),
                vec![],
                false,
                false,
                1,
            ),
            // 2: ds_only (wght 500..=900)
            make_test_entry(
                SubsetDefinition::new(
                    IntSet::empty(),
                    Default::default(),
                    DesignSpace::from([(
                        wght,
                        [Fixed::from_i32(500)..=Fixed::from_i32(900)]
                            .into_iter()
                            .collect(),
                    )]),
                ),
                vec![],
                false,
                false,
                2,
            ),
            // 3: feature_gated (smcp + Basic Latin 'A')
            make_test_entry(
                SubsetDefinition::new(
                    IntSet::from([b'A' as u32]),
                    FeatureSet::from([smcp]),
                    Default::default(),
                ),
                vec![],
                false,
                false,
                3,
            ),
            // 4: ignored child leaf for parent test ('Z')
            make_test_entry(
                SubsetDefinition::codepoints(IntSet::from([b'Z' as u32])),
                vec![],
                false,
                true,
                4,
            ),
            // 5: ignored child leaf with feature liga
            make_test_entry(
                SubsetDefinition::new(
                    IntSet::empty(),
                    FeatureSet::from([liga]),
                    Default::default(),
                ),
                vec![],
                false,
                true,
                5,
            ),
            // 6: conjunctive parent requiring 'Z' AND liga
            make_test_entry(SubsetDefinition::default(), vec![4, 5], true, false, 6),
        ];

        let patch_map = PatchMap {
            tables: [
                Some(IftTable::from_entries(
                    IftTableTag::Ift(compat_id()),
                    entries,
                )),
                None,
            ],
        };

        let ds_400 = DesignSpace::from([(
            wght,
            [Fixed::from_i32(400)..=Fixed::from_i32(400)]
                .into_iter()
                .collect(),
        )]);
        let ds_700 = DesignSpace::from([(
            wght,
            [Fixed::from_i32(700)..=Fixed::from_i32(700)]
                .into_iter()
                .collect(),
        )]);

        let test_cases = [
            // Ready hit: Basic Latin 'A' + default feature liga + wght=400 -> false!
            (
                SubsetDefinition::new(
                    IntSet::from([b'A' as u32, b'B' as u32]),
                    FeatureSet::from([liga]),
                    ds_400.clone(),
                ),
                false,
            ),
            // Plain cp match (Cyrillic)
            (SubsetDefinition::codepoints(IntSet::from([0x0410])), true),
            // ds_and_cp: Greek without design space -> false
            (SubsetDefinition::codepoints(IntSet::from([0x0391])), false),
            // ds_and_cp: Greek with wght=400 -> true
            (
                SubsetDefinition::new(IntSet::from([0x0391]), Default::default(), ds_400.clone()),
                true,
            ),
            // ds_only: Basic Latin with wght=700 -> true
            (
                SubsetDefinition::new(IntSet::from([b'A' as u32]), Default::default(), ds_700),
                true,
            ),
            // feature_gated: 'A' + smcp -> true
            (
                SubsetDefinition::new(
                    IntSet::from([b'A' as u32]),
                    FeatureSet::from([smcp]),
                    ds_400.clone(),
                ),
                true,
            ),
            // feature_gated: 'B' + smcp -> false
            (
                SubsetDefinition::new(
                    IntSet::from([b'B' as u32]),
                    FeatureSet::from([smcp]),
                    ds_400.clone(),
                ),
                false,
            ),
            // conjunctive parent: 'Z' alone -> false
            (
                SubsetDefinition::codepoints(IntSet::from([b'Z' as u32])),
                false,
            ),
            // conjunctive parent: 'Z' + liga -> true
            (
                SubsetDefinition::new(
                    IntSet::from([b'Z' as u32]),
                    FeatureSet::from([liga]),
                    Default::default(),
                ),
                true,
            ),
            // Inverted codepoints (all) + empty features/ds -> true (matches plain_cp)
            (SubsetDefinition::codepoints(IntSet::all()), true),
            // All
            (SubsetDefinition::all(), true),
        ];

        for (subset, expected) in test_cases {
            let patches = patch_map.intersecting_patches(&subset).unwrap();
            assert_eq!(
                !patches.is_empty(),
                expected,
                "intersecting_patches unexpected for {subset:?}"
            );
            assert_eq!(
                patch_map.has_intersecting_patches(&subset),
                expected,
                "has_intersecting_patches unexpected for {subset:?}"
            );
        }
    }

    #[test]
    fn safe_subset_cache_sound_for_conjunctive_and_unconditional_entries() {
        let smcp = Tag::new(b"smcp");
        let entries = vec![
            // 0: cross-dimension conjunction: 'A' + smcp
            make_test_entry(
                SubsetDefinition::new(
                    IntSet::from([b'A' as u32]),
                    FeatureSet::from([smcp]),
                    Default::default(),
                ),
                vec![],
                false,
                false,
                0,
            ),
            // 1, 2: ignored leaves for conjunctive child graph ('X' AND 'Y')
            make_test_entry(
                SubsetDefinition::codepoints(IntSet::from([b'X' as u32])),
                vec![],
                false,
                true,
                1,
            ),
            make_test_entry(
                SubsetDefinition::codepoints(IntSet::from([b'Y' as u32])),
                vec![],
                false,
                true,
                2,
            ),
            // 3: conjunctive parent requiring 'X' AND 'Y'
            make_test_entry(SubsetDefinition::default(), vec![1, 2], true, false, 3),
        ];
        let patch_map = PatchMap {
            tables: [
                Some(IftTable::from_entries(
                    IftTableTag::Ift(compat_id()),
                    entries,
                )),
                None,
            ],
        };
        let mut cache = SafeSubsetCache::new();

        // 'A' without smcp is safe
        let q_a = SubsetDefinition::codepoints(IntSet::from([b'A' as u32]));
        assert!(!cache.has_intersecting_patches(&patch_map, &q_a));
        // Repeated query hits cache
        assert!(!cache.has_intersecting_patches(&patch_map, &q_a));

        // 'B' with smcp is safe on its own, but union with 'A' would trigger entry 0!
        // Cache must return false for 'B'+smcp AND must NOT poison safe_subset.
        let q_b_smcp = SubsetDefinition::new(
            IntSet::from([b'B' as u32]),
            FeatureSet::from([smcp]),
            Default::default(),
        );
        assert!(!cache.has_intersecting_patches(&patch_map, &q_b_smcp));

        // Now 'A' + smcp MUST return true!
        let q_a_smcp = SubsetDefinition::new(
            IntSet::from([b'A' as u32]),
            FeatureSet::from([smcp]),
            Default::default(),
        );
        assert!(cache.has_intersecting_patches(&patch_map, &q_a_smcp));

        // Conjunctive child graph: 'X' safe, 'Y' safe, 'X'+'Y' must return true!
        let q_x = SubsetDefinition::codepoints(IntSet::from([b'X' as u32]));
        let q_y = SubsetDefinition::codepoints(IntSet::from([b'Y' as u32]));
        let q_xy = SubsetDefinition::codepoints(IntSet::from([b'X' as u32, b'Y' as u32]));
        assert!(!cache.has_intersecting_patches(&patch_map, &q_x));
        assert!(!cache.has_intersecting_patches(&patch_map, &q_y));
        assert!(cache.has_intersecting_patches(&patch_map, &q_xy));

        // Unconditional entry must return true even on an empty first query!
        let unconditional_map = PatchMap {
            tables: [
                Some(IftTable::from_entries(
                    IftTableTag::Ift(compat_id()),
                    vec![make_test_entry(
                        SubsetDefinition::default(),
                        vec![],
                        false,
                        false,
                        0,
                    )],
                )),
                None,
            ],
        };
        cache.clear();
        assert!(cache.has_intersecting_patches(&unconditional_map, &SubsetDefinition::default()));
    }

    #[test]
    fn subset_definition_clear_and_design_space_merging() {
        let wght = Tag::new(b"wght");
        let wdth = Tag::new(b"wdth");
        let mut ds = DesignSpace::empty();
        // Out-of-order, overlapping, adjacent, and malformed ranges
        ds.insert(wght, Fixed::from_i32(400)..=Fixed::from_i32(500));
        ds.insert(wght, Fixed::from_i32(600)..=Fixed::from_i32(700));
        ds.insert(wght, Fixed::from_i32(500)..=Fixed::from_i32(600));
        // Adjacent via Fixed::EPSILON
        ds.insert(
            wght,
            (Fixed::from_i32(700) + Fixed::EPSILON)..=Fixed::from_i32(800),
        );
        // Malformed range ignored
        ds.insert(wght, Fixed::from_i32(900)..=Fixed::from_i32(850));
        ds.insert_point(wdth, Fixed::from_i32(100));

        let ranges: Vec<_> = ds.iter().unwrap().collect();
        assert_eq!(
            ranges,
            vec![
                (wdth, Fixed::from_i32(100)..=Fixed::from_i32(100)),
                (wght, Fixed::from_i32(400)..=Fixed::from_i32(800)),
            ]
        );

        let mut subset = SubsetDefinition::all();
        assert!(subset.feature_tags.is_all());
        assert!(subset.design_space.is_all());
        subset.clear();
        assert!(subset.codepoints.is_empty());
        assert!(subset.feature_tags.is_empty());
        assert!(!subset.feature_tags.is_all());
        assert!(subset.design_space.is_empty());
        assert!(!subset.design_space.is_all());

        subset.codepoints.insert(b'a' as u32);
        subset.feature_tags.insert(Tag::new(b"liga"));
        subset.design_space.insert_point(wght, Fixed::from_i32(400));
        assert!(subset.feature_tags.contains(Tag::new(b"liga")));
        subset.clear();
        assert_eq!(subset, SubsetDefinition::default());
    }

    #[test]
    fn borrowed_query_and_safe_cache_for_match_owned_api() {
        let wght = Tag::new(b"wght");
        let smcp = Tag::new(b"smcp");
        let liga = Tag::new(b"liga");

        let entries = vec![
            make_test_entry(
                SubsetDefinition::codepoints(IntSet::from([0x0410, 0x0411])),
                vec![],
                false,
                false,
                0,
            ),
            make_test_entry(
                SubsetDefinition::new(
                    IntSet::from([0x0391]),
                    Default::default(),
                    DesignSpace::from_iter([(wght, Fixed::from_i32(100)..=Fixed::from_i32(400))]),
                ),
                vec![],
                false,
                false,
                1,
            ),
            make_test_entry(
                SubsetDefinition::new(
                    IntSet::from([b'A' as u32]),
                    FeatureSet::from([smcp]),
                    Default::default(),
                ),
                vec![],
                false,
                false,
                2,
            ),
            make_test_entry(
                SubsetDefinition::codepoints(IntSet::from([b'X' as u32])),
                vec![],
                false,
                true,
                3,
            ),
            make_test_entry(
                SubsetDefinition::codepoints(IntSet::from([b'Y' as u32])),
                vec![],
                false,
                true,
                4,
            ),
            make_test_entry(SubsetDefinition::default(), vec![3, 4], true, false, 5),
        ];

        let patch_map = PatchMap {
            tables: [
                Some(IftTable::from_entries(
                    IftTableTag::Ift(compat_id()),
                    entries,
                )),
                None,
            ],
        };
        let mut cache = SafeSubsetCache::new();

        // Unsorted slices on ready hit
        let latin_feats = [liga, Tag::new(b"kern")];
        let latin_ds = [(wght, Fixed::from_i32(400))];
        let q_latin = SubsetQuery::new(
            &[b'c' as u32, b'a' as u32, b'A' as u32],
            &latin_feats,
            &latin_ds,
        );
        assert!(!patch_map.has_intersecting_patches_for(&q_latin));
        assert!(!cache.has_intersecting_patches_for(&patch_map, &q_latin));
        // Second call hits cache with zero allocations
        assert!(!cache.has_intersecting_patches_for(&patch_map, &q_latin));

        // Cross-dimension conjunction: 'B' + smcp is safe, must not poison 'A' + smcp
        let smcp_feats = [smcp];
        let q_b_smcp = SubsetQuery::new(&[b'B' as u32], &smcp_feats, &[]);
        assert!(!cache.has_intersecting_patches_for(&patch_map, &q_b_smcp));
        let q_a_smcp = SubsetQuery::new(&[b'A' as u32], &smcp_feats, &[]);
        assert!(patch_map.has_intersecting_patches_for(&q_a_smcp));
        assert!(cache.has_intersecting_patches_for(&patch_map, &q_a_smcp));

        // Non-ASCII plain_cp match
        let q_cyrillic = SubsetQuery::codepoints(&[b'a' as u32, 0x0410]);
        assert!(patch_map.has_intersecting_patches_for(&q_cyrillic));
        assert!(cache.has_intersecting_patches_for(&patch_map, &q_cyrillic));

        // ds_and_cp: Greek without wght -> false; Greek with wght=400 -> true
        assert!(!patch_map.has_intersecting_patches_for(&SubsetQuery::codepoints(&[0x0391])));
        assert!(patch_map.has_intersecting_patches_for(&SubsetQuery::new(
            &[0x0391],
            &[],
            &[(wght, Fixed::from_i32(400))]
        )));

        // Conjunctive child graph: 'X' safe, 'Y' safe, 'X'+'Y' triggers parent
        assert!(!cache
            .has_intersecting_patches_for(&patch_map, &SubsetQuery::codepoints(&[b'X' as u32])));
        assert!(!cache
            .has_intersecting_patches_for(&patch_map, &SubsetQuery::codepoints(&[b'Y' as u32])));
        assert!(cache.has_intersecting_patches_for(
            &patch_map,
            &SubsetQuery::codepoints(&[b'Y' as u32, b'X' as u32])
        ));
    }
}
