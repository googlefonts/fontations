//! Lightweight IFT patch intersection checking.

use read_fonts::{FontRef, ReadError};

use crate::patchmap::{
    entry_subset_intersects, ChildMatchMode, Entry, IftTable, PatchMap, SubsetDefinition,
};

/// Checks whether an IFT-encoded font has any patches intersecting a [`SubsetDefinition`].
#[derive(Clone, Debug, Default)]
pub struct PatchIntersectionChecker {
    tables: [Vec<IntersectionEntry>; 2],
}

impl PatchIntersectionChecker {
    /// Decodes the IFT and IFTX patch mappings found in `font`.
    pub fn new(font: &FontRef) -> Result<Self, ReadError> {
        Ok(PatchMap::new(font)?.into())
    }

    /// Returns `true` if [`PatchMap::intersecting_patches`] would return any patches for
    /// `subset_definition`.
    pub fn has_intersecting_patches(&self, subset_definition: &SubsetDefinition) -> bool {
        self.tables
            .iter()
            .any(|entries| has_intersecting_entries(entries, subset_definition))
    }
}

impl From<PatchMap> for PatchIntersectionChecker {
    fn from(patch_map: PatchMap) -> Self {
        fn entries_from_table(table: Option<IftTable>) -> Vec<IntersectionEntry> {
            table
                .map(|t| t.entries.into_iter().map(IntersectionEntry::from).collect())
                .unwrap_or_default()
        }

        Self {
            tables: patch_map.tables.map(entries_from_table),
        }
    }
}

fn has_intersecting_entries(
    entries: &[IntersectionEntry],
    subset_definition: &SubsetDefinition,
) -> bool {
    let mut cache = IntersectionCache::new(entries, subset_definition);
    entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| !entry.ignored)
        .any(|(order, _)| cache.intersects(order))
}

#[derive(Clone, Debug)]
struct IntersectionEntry {
    subset_definition: SubsetDefinition,
    child_indices: Vec<usize>,
    child_match_mode: ChildMatchMode,
    ignored: bool,
}

struct IntersectionCache<'a> {
    target_subset_definition: &'a SubsetDefinition,
    entries: &'a [IntersectionEntry],
    intersects: Vec<Option<bool>>,
}

impl<'a> IntersectionCache<'a> {
    fn new(
        entries: &'a [IntersectionEntry],
        target_subset_definition: &'a SubsetDefinition,
    ) -> Self {
        Self {
            target_subset_definition,
            entries,
            intersects: vec![None; entries.len()],
        }
    }

    fn intersects(&mut self, index: usize) -> bool {
        if let Some(&Some(result)) = self.intersects.get(index) {
            return result;
        }

        let Some(entry) = self.entries.get(index) else {
            return false;
        };

        let result = self.compute_intersection(entry);
        if let Some(slot) = self.intersects.get_mut(index) {
            *slot = Some(result);
        }
        result
    }

    fn compute_intersection(&mut self, entry: &IntersectionEntry) -> bool {
        if !entry.intersects(self.target_subset_definition) {
            return false;
        }

        if entry.child_indices.is_empty() {
            return true;
        }

        match entry.child_match_mode {
            ChildMatchMode::Conjunctive => self.all_children_intersect(entry),
            ChildMatchMode::Disjunctive => self.some_children_intersect(entry),
        }
    }

    fn all_children_intersect(&mut self, entry: &IntersectionEntry) -> bool {
        for child_index in entry.child_indices.iter() {
            // RECURSION_BOUNDED: child_indices depth is bounded by MAX_RECURSION_DEPTH during PatchMap::new.
            if !self.intersects(*child_index) {
                return false;
            }
        }
        true
    }

    fn some_children_intersect(&mut self, entry: &IntersectionEntry) -> bool {
        for child_index in entry.child_indices.iter() {
            // RECURSION_BOUNDED: child_indices depth is bounded by MAX_RECURSION_DEPTH during PatchMap::new.
            if self.intersects(*child_index) {
                return true;
            }
        }
        false
    }
}

impl From<Entry> for IntersectionEntry {
    fn from(entry: Entry) -> Self {
        Self {
            subset_definition: entry.subset_definition,
            child_indices: entry.child_indices,
            child_match_mode: entry.child_match_mode,
            ignored: entry.ignored,
        }
    }
}

impl IntersectionEntry {
    fn intersects(&self, subset_definition: &SubsetDefinition) -> bool {
        entry_subset_intersects(&self.subset_definition, subset_definition)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use font_test_data as test_data;
    use font_test_data::ift::child_indices;
    use font_types::Uint24;
    use read_fonts::tables::ift::{IFTX_TAG, IFT_TAG};
    use read_fonts::FontRef;
    use write_fonts::FontBuilder;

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

    #[test]
    fn default_has_no_intersecting_patches() {
        assert!(
            !PatchIntersectionChecker::default().has_intersecting_patches(&SubsetDefinition::all())
        );
    }

    #[test]
    fn new_propagates_malformed_table_error() {
        let mut builder = child_indices();
        builder.write_at("entries[6]_child", Uint24::new(6));

        let font_bytes = create_ift_font(
            FontRef::new(test_data::ift::IFT_BASE).unwrap(),
            Some(&builder),
            None,
        );
        let font = FontRef::new(&font_bytes).unwrap();

        assert_eq!(
            PatchIntersectionChecker::new(&font).unwrap_err(),
            ReadError::MalformedData("Child index must refer to only prior entries.")
        );
    }
}
