//! Optimize residual item stores using HarfBuzz's original encoding groups.
use crate::{FastHashMap, SubsetError};
use read_fonts::types::Tag;
#[cfg(test)]
use read_fonts::{tables::variations::ItemVariationStore as ReadStore, FontData, FontRead};
use std::{cmp::Reverse, collections::BinaryHeap, sync::Arc};
use write_fonts::tables::variations::{ItemVariationData, ItemVariationStore};

pub(super) type IndexMap = FastHashMap<u32, u32>;
fn error() -> SubsetError {
    SubsetError::SubsetTableError(Tag::new(b"GDEF"))
}

/// The high bit of wordDeltaCount selects LONG_WORDS; only wide columns
/// have a 15-bit count. A long representation can hold 65535 narrow columns.
struct DeltaEncoding {
    pub long_words: bool,
    pub word_count: usize,
}
impl DeltaEncoding {
    pub fn new(long_words: bool, word_count: usize) -> Option<Self> {
        if word_count <= 0x7fff {
            Some(Self {
                long_words,
                word_count,
            })
        } else if !long_words {
            Some(Self {
                long_words: true,
                word_count: 0,
            })
        } else {
            None
        }
    }
    pub fn word_delta_count(&self) -> u16 {
        self.word_count as u16 | if self.long_words { 0x8000 } else { 0 }
    }
    pub fn push_delta(&self, out: &mut Vec<u8>, column: usize, delta: i32) {
        match (self.long_words, column < self.word_count) {
            (true, true) => out.extend(delta.to_be_bytes()),
            (true, false) | (false, true) => out.extend((delta as i16).to_be_bytes()),
            (false, false) => out.push(delta as i8 as u8),
        }
    }
}

struct Encoding {
    chars: Vec<u8>,
    items: Vec<usize>,
    width: usize,
    overhead: usize,
}
impl Encoding {
    fn new(items: Vec<usize>, rows: &[Arc<[i32]>], columns: usize) -> Self {
        let mut chars = vec![0; columns];
        for &item in &items {
            for (width, &delta) in chars.iter_mut().zip(rows[item].iter()) {
                let size = if delta == 0 {
                    0
                } else if i8::try_from(delta).is_ok() {
                    1
                } else if i16::try_from(delta).is_ok() {
                    2
                } else {
                    4
                };
                *width = (*width).max(size);
            }
        }
        if chars.contains(&4) {
            for width in &mut chars {
                if *width == 1 {
                    *width = 2;
                }
            }
        }
        let (width, overhead) = Self::size(chars.iter().copied());
        Self {
            chars,
            items,
            width,
            overhead,
        }
    }
    fn width(&self) -> usize {
        self.width
    }
    // Bytes per row, and bytes for Offset32, the header and region indices.
    fn size(chars: impl Iterator<Item = u8>) -> (usize, usize) {
        let mut width = 0;
        let mut columns = 0;
        for size in chars {
            width += size as usize;
            columns += usize::from(size != 0);
        }
        (width, 10 + 2 * columns)
    }
    fn gain(&self, other: &Self) -> i64 {
        let additional = other.width as i64 - self.width as i64;
        if additional > 0 {
            if self.overhead as i64 <= additional * self.items.len() as i64 {
                return 0;
            }
        } else if other.overhead as i64 <= -additional * other.items.len() as i64 {
            return 0;
        }
        let long_columns = self
            .chars
            .iter()
            .zip(&other.chars)
            .filter(|&(&a, &b)| a.max(b) == 4)
            .count();
        // A merged group must remain encodable. Unlike 16-bit columns, excess
        // 32-bit columns cannot move to a wider representation's narrow tail.
        if DeltaEncoding::new(true, long_columns).is_none() {
            return 0;
        }
        let (width, overhead) =
            Self::size(self.chars.iter().zip(&other.chars).map(|(&a, &b)| a.max(b)));
        (self.overhead + other.overhead - overhead) as i64
            - ((width - self.width()) * self.items.len()) as i64
            - ((width - other.width()) * other.items.len()) as i64
    }
    fn merge(&mut self, other: Self) {
        self.items.extend(other.items);
        for (a, b) in self.chars.iter_mut().zip(other.chars) {
            *a = (*a).max(b);
        }
        (self.width, self.overhead) = Self::size(self.chars.iter().copied());
    }
}

/// Deduplicate rows, retain their source groups, greedily merge profitable
/// encodings, and sort rows before assigning final VariationIndex values.
pub(super) fn optimize(
    source: ItemVariationStore,
) -> Result<(ItemVariationStore, IndexMap), SubsetError> {
    let columns = source.variation_region_list.variation_regions.len();
    let mut identity = IndexMap::default();
    let mut count = 0usize;
    for (outer, data) in source.item_variation_data.iter().enumerate() {
        let Some(data) = data.as_ref() else { continue };

        count += data.item_count as usize;
        for inner in 0..data.item_count {
            let index = ((outer as u32) << 16) | inner as u32;
            identity.insert(index, index);
        }
    }
    // Keep the original encoding if a dense matrix or its merge queue would
    // be disproportionate. References remain valid without optimization.
    if count.saturating_mul(columns) > 4_000_000 || source.item_variation_data.len() > 2048 {
        return Ok((source, identity));
    }
    let mut rows: Vec<Arc<[i32]>> = Vec::new();
    let mut unique = FastHashMap::default();
    let mut front = FastHashMap::default();
    let mut encodings = Vec::new();
    for (outer, data) in source.item_variation_data.iter().enumerate() {
        let Some(data) = data.as_ref() else { continue };

        let mut items = Vec::new();
        for inner in 0..data.item_count {
            let old_index = ((outer as u32) << 16) | inner as u32;
            let mut row = vec![0i64; columns];
            let wide = usize::from(data.word_delta_count & 0x7fff);
            let long = data.word_delta_count & 0x8000 != 0;
            let narrow = if long { 2 } else { 1 };
            let large = narrow * 2;
            if wide > data.region_indexes.len() {
                return Err(error());
            }
            let row_size = wide * large + (data.region_indexes.len() - wide) * narrow;
            let mut pos = usize::from(inner) * row_size;
            for (i, &region) in data.region_indexes.iter().enumerate() {
                let width = if i < wide { large } else { narrow };
                let bytes = data.delta_sets.get(pos..pos + width).ok_or_else(error)?;
                pos += width;
                let delta = match width {
                    1 => i32::from(bytes[0] as i8),
                    2 => i32::from(i16::from_be_bytes(bytes.try_into().unwrap())),
                    _ => i32::from_be_bytes(bytes.try_into().unwrap()),
                };
                *row.get_mut(usize::from(region)).ok_or_else(error)? += i64::from(delta);
            }
            let Ok(row) = row
                .into_iter()
                .map(i32::try_from)
                .collect::<Result<Vec<_>, _>>()
            else {
                // Repeated region columns can represent wider sums. Preserve
                // that valid encoding rather than narrowing its coefficients.
                return Ok((source, identity));
            };
            if row.iter().all(|&d| d == 0) {
                front.insert(old_index, None);
                continue;
            }
            let row: Arc<[i32]> = row.into();
            let item = if let Some(&item) = unique.get(&row) {
                item
            } else {
                let item = rows.len();
                unique.insert(row.clone(), item);
                rows.push(row);
                items.push(item);
                item
            };
            front.insert(old_index, Some(item));
        }
        if !items.is_empty() {
            encodings.push(Encoding::new(items, &rows, columns));
        }
    }
    // Bound the pairwise column scans separately from the row matrix. Many
    // sparse groups can have a small matrix but an expensive merge search.
    // Count after deduplication so duplicate groups can still be optimized.
    let pairs = encodings
        .len()
        .saturating_mul(encodings.len().saturating_sub(1))
        / 2;
    if pairs.saturating_mul(columns) > 4_000_000 {
        return Ok((source, identity));
    }
    // HarfBuzz's array comparison reverses its arguments; the encoding
    // comparator reverses them again, giving lexicographic column widths.
    encodings.sort_by(|a, b| {
        a.width()
            .cmp(&b.width())
            .then_with(|| a.chars.cmp(&b.chars))
    });
    let mut encodings: Vec<_> = encodings.into_iter().map(Some).collect();
    let mut queue = BinaryHeap::new();
    for i in 0..encodings.len() {
        for j in i + 1..encodings.len() {
            let gain = encodings[i]
                .as_ref()
                .unwrap()
                .gain(encodings[j].as_ref().unwrap());
            if gain > 0 {
                queue.push(Reverse((-gain, i, j)));
            }
        }
    }
    while let Some(Reverse((_, i, j))) = queue.pop() {
        if encodings[i].is_none() || encodings[j].is_none() {
            continue;
        }
        let mut merged = encodings[i].take().unwrap();
        merged.merge(encodings[j].take().unwrap());
        // Identical encodings share their overhead without another merge.
        for encoding in &mut encodings {
            if encoding.as_ref().is_some_and(|e| e.chars == merged.chars) {
                merged.items.extend(encoding.take().unwrap().items);
            }
        }
        let next = encodings.len();
        for (index, encoding) in encodings.iter().enumerate() {
            if let Some(encoding) = encoding {
                let gain = merged.gain(encoding);
                if gain > 0 {
                    queue.push(Reverse((-gain, index, next)));
                }
            }
        }
        encodings.push(Some(merged));
    }
    let mut used = vec![false; columns];
    for row in &rows {
        for (used, &delta) in used.iter_mut().zip(row.iter()) {
            *used |= delta != 0;
        }
    }
    let mut region_map = vec![0u16; columns];
    let mut result = ItemVariationStore::default();
    result.variation_region_list.axis_count = source.variation_region_list.axis_count;
    for (index, region) in source
        .variation_region_list
        .variation_regions
        .iter()
        .enumerate()
    {
        if used[index] {
            region_map[index] = result.variation_region_list.variation_regions.len() as u16;
            result
                .variation_region_list
                .variation_regions
                .push(region.clone());
        }
    }
    let mut back = vec![u32::MAX; rows.len()];
    let long_words = rows
        .iter()
        .any(|r| r.iter().any(|&d| i16::try_from(d).is_err()));
    for mut encoding in encodings.into_iter().flatten() {
        encoding.items.sort_by(|&a, &b| rows[a].cmp(&rows[b]));
        for items in encoding.items.chunks(u16::MAX as usize) {
            let outer = result.item_variation_data.len();
            if outer >= u16::MAX as usize {
                return Err(error());
            }
            let mut active: Vec<_> = encoding
                .chars
                .iter()
                .enumerate()
                .filter(|&(_, &c)| c != 0)
                .map(|(i, &c)| (i, c))
                .collect();
            active.sort_by(|&(a, ca), &(b, cb)| cb.cmp(&ca).then(a.cmp(&b)));
            let word_count = active
                .iter()
                .filter(|&&(_, c)| c > if long_words { 2 } else { 1 })
                .count();
            let delta_encoding = DeltaEncoding::new(long_words, word_count).ok_or_else(error)?;
            let mut deltas = Vec::new();
            for (inner, &item) in items.iter().enumerate() {
                back[item] = ((outer as u32) << 16) | inner as u32;
                for (position, &(column, _)) in active.iter().enumerate() {
                    delta_encoding.push_delta(&mut deltas, position, rows[item][column]);
                }
            }
            result.item_variation_data.push(
                Some(ItemVariationData {
                    item_count: items.len() as u16,
                    word_delta_count: delta_encoding.word_delta_count(),
                    region_indexes: active
                        .iter()
                        .map(|&(column, _)| region_map[column])
                        .collect(),
                    delta_sets: deltas,
                })
                .into(),
            );
        }
    }
    let map = front
        .into_iter()
        .map(|(old, item)| (old, item.map_or(u32::MAX, |i| back[i])))
        .collect();
    Ok((result, map))
}

#[cfg(test)]
mod tests {
    use super::*;
    use read_fonts::{tables::variations::DeltaSetIndex, types::F2Dot14};
    use write_fonts::tables::variations::{
        RegionAxisCoordinates, VariationRegion, VariationRegionList,
    };

    /// Repeated region indexes let rebased sums exceed a single LONG_WORD delta.
    fn encode_rows(indices: &[u16], rows: &[Vec<f64>]) -> Result<ItemVariationData, SubsetError> {
        let mut copies = vec![1usize; indices.len()];
        for row in rows {
            if row.len() != indices.len() {
                return Err(error());
            }
            for (copies, &value) in copies.iter_mut().zip(row) {
                let value = (value + 0.5).floor();
                if !value.is_finite() || value.abs() > (1u64 << 48) as f64 {
                    return Err(error());
                }
                let limit = if value < 0. {
                    -(i32::MIN as f64)
                } else {
                    i32::MAX as f64
                };
                *copies = (*copies).max((value.abs() / limit).ceil() as usize);
            }
        }
        let count = copies.iter().try_fold(0usize, |count, &n| {
            let count = count.checked_add(n).ok_or_else(error)?;
            if count > u16::MAX as usize {
                Err(error())
            } else {
                Ok(count)
            }
        })?;
        let item_count = u16::try_from(rows.len()).map_err(|_| error())?;
        let mut split_rows = Vec::with_capacity(rows.len());
        let mut long_words = false;
        for row in rows {
            let mut split = Vec::with_capacity(count);
            for (&value, &copies) in row.iter().zip(&copies) {
                let mut value = (value + 0.5).floor() as i64;
                for _ in 0..copies {
                    let part = value.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
                    long_words |= i16::try_from(part).is_err();
                    split.push(part);
                    value -= part as i64;
                }
            }
            split_rows.push(split);
        }
        let wide: Vec<_> = (0..count)
            .map(|i| {
                split_rows.iter().any(|row| {
                    if long_words {
                        i16::try_from(row[i]).is_err()
                    } else {
                        i8::try_from(row[i]).is_err()
                    }
                })
            })
            .collect();
        let word_count = wide.iter().filter(|&&wide| wide).count();
        let encoding = DeltaEncoding::new(long_words, word_count).ok_or_else(error)?;
        let mut order: Vec<_> = (0..count).collect();
        order.sort_by_key(|&i| (!wide[i], i));
        let indices: Vec<_> = indices
            .iter()
            .zip(copies)
            .flat_map(|(&i, n)| std::iter::repeat_n(i, n))
            .collect();
        let mut delta_sets = Vec::new();
        for row in &split_rows {
            for (column, &i) in order.iter().enumerate() {
                encoding.push_delta(&mut delta_sets, column, row[i]);
            }
        }
        Ok(ItemVariationData {
            item_count,
            word_delta_count: encoding.word_delta_count(),
            region_indexes: order.iter().map(|&i| indices[i]).collect(),
            delta_sets,
        })
    }

    fn source(groups: &[Vec<Vec<f64>>]) -> ItemVariationStore {
        ItemVariationStore::new(
            VariationRegionList::new(
                1,
                [-1f64, 0.5, 1.]
                    .map(|peak| {
                        VariationRegion::new(vec![RegionAxisCoordinates::new(
                            F2Dot14::from_f64(peak.min(0.)),
                            F2Dot14::from_f64(peak),
                            F2Dot14::from_f64(peak.max(0.)),
                        )])
                    })
                    .to_vec(),
            ),
            groups
                .iter()
                .map(|rows| Some(encode_rows(&[0, 1, 2], rows).unwrap()))
                .collect(),
        )
    }

    fn check_deltas(original: &ItemVariationStore, optimized: &ItemVariationStore, map: &IndexMap) {
        let original = write_fonts::dump_table(original).unwrap();
        let optimized = write_fonts::dump_table(optimized).unwrap();
        let original = ReadStore::read(FontData::new(&original)).unwrap();
        let optimized = ReadStore::read(FontData::new(&optimized)).unwrap();
        for coord in [-1., -0.5, 0., 0.25, 0.5, 0.75, 1.] {
            let coords = [F2Dot14::from_f64(coord)];
            for (&old, &new) in map {
                let index = |v| DeltaSetIndex {
                    outer: (v >> 16) as u16,
                    inner: v as u16,
                };
                assert_eq!(
                    original.compute_delta_f64(index(old), &coords),
                    optimized.compute_delta_f64(index(new), &coords),
                    "coord={coord} old={old} new={new}",
                );
            }
        }
    }

    #[test]
    fn original_groups_merge_duplicate_rows_share_indices_and_unused_regions_disappear() {
        let original = source(&[
            vec![vec![128., 0., 0.], vec![128., 0., 0.], vec![0., 0., 0.]],
            vec![vec![0., 1., 0.], vec![128., 0., 0.], vec![0., -128., 0.]],
        ]);
        let (optimized, map) = optimize(original.clone()).unwrap();
        assert_eq!(optimized.item_variation_data.len(), 1);
        assert_eq!(
            optimized.item_variation_data[0]
                .as_ref()
                .unwrap()
                .item_count,
            3
        );
        assert_eq!(optimized.variation_region_list.variation_regions.len(), 2);
        assert_eq!(map[&0], map[&1]);
        assert_eq!(map[&0], map[&(1 << 16 | 1)]);
        assert_eq!(map[&2], u32::MAX);
        assert_eq!(map[&(1 << 16 | 2)], 0);
        assert_eq!(map[&(1 << 16)], 1);
        assert_eq!(map[&0], 2);
        check_deltas(&original, &optimized, &map);
    }

    #[test]
    fn equal_width_groups_follow_harfbuzz_column_order() {
        // These groups are large enough that sharing their headers costs more
        // than it saves. Their equal widths exercise the encoding tie-break.
        let groups: Vec<_> = (0..3)
            .map(|column| {
                (1..=30)
                    .map(|delta| {
                        let mut row = vec![0.; 3];
                        row[column] = delta as f64;
                        row
                    })
                    .collect()
            })
            .collect();
        let original = source(&groups);
        let (optimized, map) = optimize(original.clone()).unwrap();
        assert_eq!(optimized.item_variation_data.len(), 3);
        assert_eq!(map[&0], 2 << 16);
        assert_eq!(map[&(1 << 16)], 1 << 16);
        assert_eq!(map[&(2 << 16)], 0);
        check_deltas(&original, &optimized, &map);
    }

    #[test]
    fn signed_widths_long_words_and_repeated_columns_preserve_values() {
        let rows = [-32769., -32768., -129., -128., 127., 128., 32767., 32768.]
            .map(|delta| vec![delta, 1., -1.])
            .to_vec();
        let original = source(&[rows]);
        let (optimized, map) = optimize(original.clone()).unwrap();
        assert!(
            optimized.item_variation_data[0]
                .as_ref()
                .unwrap()
                .word_delta_count
                & 0x8000
                != 0
        );
        check_deltas(&original, &optimized, &map);

        let original = source(&[vec![vec![i32::MAX as f64 + 1., 0., 0.]]]);
        let (optimized, map) = optimize(original.clone()).unwrap();
        assert_eq!(optimized, original);
        assert_eq!(map[&0], 0);
        check_deltas(&original, &optimized, &map);
    }

    #[test]
    fn zero_rows_leave_an_empty_store_and_no_variation_indices() {
        let original = source(&[vec![vec![0., 0., 0.]; 4]]);
        let (optimized, map) = optimize(original.clone()).unwrap();
        assert!(optimized.item_variation_data.is_empty());
        assert!(optimized.variation_region_list.variation_regions.is_empty());
        assert!(map.values().all(|&v| v == u32::MAX));
        check_deltas(&original, &optimized, &map);
    }

    #[test]
    fn merged_encodings_split_before_the_inner_index_limit() {
        let group = |start, end| (start..end).map(|v| vec![v as f64, 0., 0.]).collect();
        let original = source(&[group(1, 65536), group(65536, 65538)]);
        let (optimized, map) = optimize(original).unwrap();
        assert_eq!(optimized.item_variation_data.len(), 2);
        assert_eq!(
            optimized.item_variation_data[0]
                .as_ref()
                .unwrap()
                .item_count,
            u16::MAX
        );
        assert_eq!(
            optimized.item_variation_data[1]
                .as_ref()
                .unwrap()
                .item_count,
            2
        );
        assert_eq!(map[&0], 0);
        assert_eq!(map[&(1 << 16)], 1 << 16);
        assert_eq!(map[&(1 << 16 | 1)], 1 << 16 | 1);
    }
}

#[cfg(test)]
mod budget_tests {
    use super::*;
    use write_fonts::{tables::variations::*, types::F2Dot14};

    fn sparse_store(duplicates: bool) -> ItemVariationStore {
        let axis = RegionAxisCoordinates::new(F2Dot14::ZERO, F2Dot14::ONE, F2Dot14::ONE);
        ItemVariationStore::new(
            VariationRegionList::new(1, vec![VariationRegion::new(vec![axis]); 256]),
            (0..256)
                .map(|i| {
                    Some(ItemVariationData {
                        item_count: 1,
                        word_delta_count: 0,
                        region_indexes: vec![if duplicates { 0 } else { i }],
                        delta_sets: vec![1],
                    })
                })
                .collect(),
        )
    }

    #[test]
    fn expensive_merge_search_preserves_the_source_but_deduplication_still_runs() {
        let original = sparse_store(false);
        let (result, map) = optimize(original.clone()).unwrap();
        assert!(
            result == original,
            "over-budget optimization must preserve its input"
        );
        assert_eq!(map.len(), 256);
        assert!(map.iter().all(|(old, new)| old == new));

        // The same number of source groups can be cheap after deduplication.
        let (result, map) = optimize(sparse_store(true)).unwrap();
        assert_eq!(result.item_variation_data.len(), 1);
        assert_eq!(result.variation_region_list.variation_regions.len(), 1);
        assert!(map.values().all(|&index| index == 0));
    }
}
