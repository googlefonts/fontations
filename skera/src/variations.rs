//! impl Subset for OpenType font variations common tables.
use crate::FastHashMap;
use crate::{
    inc_bimap::IncBiMap,
    layout::OpsWalk,
    offset::SerializeSubset,
    serialize::{SerializeErrorFlags, Serializer},
    Plan, Serialize, SubsetTable,
};
use read_fonts::{
    collections::IntSet,
    tables::variations::{
        DeltaSetIndexMap, ItemVariationData, ItemVariationStore, VariationRegionList,
    },
    types::{BigEndian, F2Dot14, FixedSize, Offset32},
    MinByteRange,
};

impl<'a> SubsetTable<'a> for ItemVariationStore<'a> {
    type ArgsForSubset = (&'a [IncBiMap], bool);
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        args: Self::ArgsForSubset,
    ) -> Result<(), SerializeErrorFlags> {
        let (inner_maps, keep_empty) = args;
        if !keep_empty && inner_maps.is_empty() {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }
        s.embed(self.format())?;

        if self.variation_region_list_offset().is_null() {
            if keep_empty {
                // in case of null var_region_list, set vardata count = 0 and return
                s.embed(Offset32::new(0))?;
                s.embed(0_u16)?;
                return Ok(());
            } else {
                return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
            }
        }

        let var_region_list = self
            .variation_region_list()
            .map_err(|_| SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR)?;

        let var_data_array = self.item_variation_data();
        // Subsetting a subtable scans its region indexes for each retained row.
        // Any number of offsets can lead to one subtable, and the header of a
        // subtable can count rows and region indexes that it has no bytes for,
        // which read as deltas of zero, so the size of the store doesn't bound
        // the scans. HarfBuzz's sanitizer rejects a subtable without all its
        // bytes, and counts those bytes for every offset that leads to it; so
        // does this, for the subtables that have rows to retain, against what
        // the sanitizer may read from the store on.
        let mut walk = OpsWalk::new(self.offset_data());
        let mut region_indices = IntSet::empty();
        for (i, inner_map) in inner_maps.iter().enumerate() {
            if inner_map.len() == 0 {
                continue;
            }
            match var_data_array.get(i) {
                Some(Ok(var_data)) => {
                    // empty if the subtable doesn't have all its bytes
                    let bytes = var_data.min_table_bytes();
                    if bytes.is_empty() || !walk.charge(bytes.len()) {
                        return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
                    }
                    collect_region_refs(&var_data, inner_map, &mut region_indices);
                }
                None => continue,
                Some(Err(_e)) => {
                    return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
                }
            }
        }

        if region_indices.is_empty() && !keep_empty {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }

        // varRegionList
        let max_region_count = var_region_list.region_count();
        region_indices.remove_range(max_region_count..=u16::MAX);

        let mut region_map: IncBiMap = IncBiMap::with_capacity(region_indices.len() as usize);
        for region in region_indices.iter() {
            region_map.add(region as u32);
        }

        let region_list_offset_pos = s.embed(Offset32::new(0))?;
        Offset32::serialize_subset(
            &var_region_list,
            s,
            plan,
            &region_map,
            region_list_offset_pos,
        )?;

        serialize_var_data_offset_array(self, s, plan, inner_maps, &region_map, keep_empty)
    }
}

impl<'a> SubsetTable<'a> for VariationRegionList<'a> {
    type ArgsForSubset = &'a IncBiMap;
    type Output = ();

    fn subset(
        &self,
        _plan: &Plan,
        s: &mut Serializer,
        region_map: &IncBiMap,
    ) -> Result<(), SerializeErrorFlags> {
        // VariationRegionList.regionCount must be less than 32,768.
        // ref: <https://github.com/harfbuzz/harfbuzz/commit/a945625923036dc640158dc6828c2fd99eab384c>
        let Some(region_count) = u16::try_from(region_map.len())
            .ok()
            .filter(|&n| n <= 0x7FFF)
        else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_INT_OVERFLOW));
        };

        let axis_count = self.axis_count();
        s.embed(axis_count)?;
        s.embed(region_count)?;

        if region_count == 0 {
            return Ok(());
        }
        // Fixed size of a VariationRegion (at most 6 * 65,535 = 393,210 bytes).
        let var_region_size = 3 * u32::from(axis_count) * F2Dot14::RAW_BYTE_LEN as u32;
        let Some(subset_var_regions_size) = var_region_size.checked_mul(u32::from(region_count))
        else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_INT_OVERFLOW));
        };

        let var_region_size = var_region_size as usize;
        let var_regions_pos = s.allocate_size(subset_var_regions_size as usize, false)?;

        let src_region_count = self.region_count() as u32;
        let Some(src_var_regions_bytes) = self
            .offset_data()
            .as_bytes()
            .get(self.variation_regions_byte_range())
        else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
        };

        for r in 0..region_count {
            let Some(backward) = region_map.get_backward(r as u32) else {
                return Err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER);
            };
            if *backward >= src_region_count {
                return Err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER);
            }

            let src_pos = (*backward as usize) * var_region_size;
            let Some(src_bytes) = src_var_regions_bytes.get(src_pos..src_pos + var_region_size)
            else {
                return Err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER);
            };
            s.copy_assign_from_bytes(var_regions_pos + r as usize * var_region_size, src_bytes);
        }
        Ok(())
    }
}

fn serialize_var_data_offset_array(
    var_store: &ItemVariationStore,
    s: &mut Serializer,
    plan: &Plan,
    inner_maps: &[IncBiMap],
    region_map: &IncBiMap,
    keep_empty: bool,
) -> Result<(), SerializeErrorFlags> {
    let mut vardata_count = 0_u16;
    let count_pos = s.embed(vardata_count)?;

    let var_data_array = var_store.item_variation_data();
    for (i, inner_map) in inner_maps.iter().enumerate() {
        if inner_map.len() == 0 {
            continue;
        }
        match var_data_array.get(i) {
            Some(Ok(var_data)) => {
                let offset_pos = s.embed(0_u32)?;
                Offset32::serialize_subset(
                    &var_data,
                    s,
                    plan,
                    (inner_map, region_map),
                    offset_pos,
                )?;
                vardata_count += 1;
            }
            _ => {
                return Err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER);
            }
        }
    }

    if vardata_count == 0 {
        if !keep_empty {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        } else {
            return Ok(());
        }
    }
    s.copy_assign(count_pos, vardata_count);
    Ok(())
}

impl<'a> SubsetTable<'a> for ItemVariationData<'_> {
    type ArgsForSubset = (&'a IncBiMap, &'a IncBiMap);
    type Output = ();

    fn subset(
        &self,
        _plan: &Plan,
        s: &mut Serializer,
        args: (&IncBiMap, &IncBiMap),
    ) -> Result<(), SerializeErrorFlags> {
        let (inner_map, region_map) = args;
        // ref: <https://github.com/harfbuzz/harfbuzz/commit/91085cd9904aaba9b529f3e3ffaa6da4bcb7f89f>
        let Ok(new_item_count) = u16::try_from(inner_map.len()) else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_INT_OVERFLOW));
        };
        s.embed(new_item_count)?;

        // optimize word count
        let ri_count = self.region_index_count() as usize;

        #[derive(Clone, Copy, PartialEq)]
        enum DeltaSize {
            Zero,
            NonWord,
            Word,
        }

        let mut delta_sz = Vec::new();
        delta_sz.resize(ri_count, DeltaSize::Zero);
        // maps new index to old index
        let mut ri_map = vec![0; ri_count];

        let mut new_word_count: u16 = 0;

        let src_delta_bytes = self.delta_sets();
        let src_row_size = self.get_delta_row_len();

        let src_word_delta_count = self.word_delta_count();
        let src_word_count = (src_word_delta_count & 0x7FFF) as usize;
        let src_long_words = (src_word_delta_count & 0x8000) != 0;

        let mut has_long = false;
        if src_long_words {
            for r in 0..src_word_count {
                for item in inner_map.keys() {
                    let delta =
                        get_item_delta(self, *item as usize, r, src_row_size, src_delta_bytes);
                    if !(-32768..=32767).contains(&delta) {
                        has_long = true;
                        break;
                    }
                }
            }
        }

        let min_threshold = if has_long { -32768 } else { -128 };
        let max_threshold = if has_long { 32767 } else { 127 };

        for (r, delta_size) in delta_sz.iter_mut().enumerate() {
            let short_circuit = src_long_words == has_long && src_word_count <= r;
            for item in inner_map.keys() {
                let delta = get_item_delta(self, *item as usize, r, src_row_size, src_delta_bytes);
                if delta < min_threshold || delta > max_threshold {
                    *delta_size = DeltaSize::Word;
                    new_word_count += 1;
                    break;
                } else if delta != 0 {
                    *delta_size = DeltaSize::NonWord;
                    if short_circuit {
                        break;
                    }
                }
            }
        }

        // Bit 15 of wordDeltaCount is the LONG_WORDS flag, leaving 15 bits
        // (0..=0x7FFF) for the count. A LONG_WORDS subtable whose retained
        // deltas all fit in i16 can exceed 0x7FFF when downgraded to !has_long.
        if new_word_count > 0x7FFF {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_INT_OVERFLOW));
        }

        let mut word_index: u16 = 0;
        let mut non_word_index = new_word_count;
        let mut new_ri_count: u16 = 0;

        for (r, delta_type) in delta_sz.iter().enumerate() {
            if *delta_type == DeltaSize::Zero {
                continue;
            }

            if *delta_type == DeltaSize::Word {
                let new_r = word_index as usize;
                word_index += 1;
                ri_map[new_r] = r;
            } else {
                let new_r = non_word_index as usize;
                non_word_index += 1;
                ri_map[new_r] = r;
            }
            new_ri_count += 1;
        }

        let new_word_delta_count = if has_long {
            new_word_count | 0x8000
        } else {
            new_word_count
        };
        let new_row_size = ItemVariationData::delta_row_len(new_word_delta_count, new_ri_count);
        // Check in u32 so 32-bit targets cannot wrap the allocation size and
        // 64-bit targets fail fast instead of retrying OUT_OF_ROOM past u32::MAX.
        // ref: <https://github.com/harfbuzz/harfbuzz/commit/f3c6b3ab929fad6c653af8b70880c92492c8e681>
        let Some(new_delta_bytes_len) = u32::try_from(new_row_size)
            .ok()
            .and_then(|row_size| row_size.checked_mul(u32::from(new_item_count)))
        else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_INT_OVERFLOW));
        };
        s.embed(new_word_delta_count)?;
        s.embed(new_ri_count)?;

        let region_indices_pos = s.allocate_size(new_ri_count as usize * 2, false)?;
        let src_region_indices = self.region_indexes();
        for (idx, src_idx) in ri_map.iter().enumerate().take(new_ri_count as usize) {
            let Some(old_r) = src_region_indices.get(*src_idx) else {
                return Err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER);
            };

            let Some(region) = region_map.get(old_r.get() as u32) else {
                return Err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER);
            };
            s.copy_assign(region_indices_pos + idx * 2, *region as u16);
        }

        let delta_bytes_pos = s.allocate_size(new_delta_bytes_len as usize, false)?;
        for i in 0..new_item_count as usize {
            let Some(old_i) = inner_map.get_backward(i as u32) else {
                return Err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER);
            };

            let old_i = *old_i as usize;
            for (r, old_r) in ri_map.iter().enumerate().take(new_ri_count as usize) {
                set_item_delta(
                    s,
                    delta_bytes_pos,
                    i,
                    r,
                    get_item_delta(self, old_i, *old_r, src_row_size, src_delta_bytes),
                    new_row_size,
                    has_long,
                    new_word_count as usize,
                )?;
            }
        }

        Ok(())
    }
}

fn get_item_delta(
    var_data: &ItemVariationData,
    item: usize,
    region: usize,
    row_size: usize,
    delta_bytes: &[u8],
) -> i32 {
    if item >= var_data.item_count() as usize || region >= var_data.region_index_count() as usize {
        return 0;
    }

    // Slice the row first after a checked multiply so neither `item * row_size`
    // nor `row_offset + col_offset` can wrap on 32-bit targets.
    // ref: <https://github.com/harfbuzz/harfbuzz/commit/f3c6b3ab929fad6c653af8b70880c92492c8e681>
    let Some(row) = item
        .checked_mul(row_size)
        .and_then(|p| delta_bytes.get(p..))
    else {
        return 0;
    };
    let word_delta_count = var_data.word_delta_count();
    let word_count = (word_delta_count & 0x7FFF) as usize;
    let is_long = word_delta_count & 0x8000 != 0;

    // direct port from Harfbuzz: <https://github.com/harfbuzz/harfbuzz/blob/22fbc7568828b9acfd116be44b2d77d56d2d448b/src/hb-ot-layout-common.hh#L3061>
    // ignore the lint here
    #[allow(clippy::collapsible_else_if)]
    if is_long {
        if region < word_count {
            let pos = region * 4;
            let Some(delta_bytes) = row.get(pos..pos + 4) else {
                return 0;
            };
            BigEndian::<i32>::from_slice(delta_bytes).unwrap().get()
        } else {
            let pos = 4 * word_count + 2 * (region - word_count);
            let Some(delta_bytes) = row.get(pos..pos + 2) else {
                return 0;
            };
            BigEndian::<i16>::from_slice(delta_bytes).unwrap().get() as i32
        }
    } else {
        if region < word_count {
            let pos = region * 2;
            let Some(delta_bytes) = row.get(pos..pos + 2) else {
                return 0;
            };
            BigEndian::<i16>::from_slice(delta_bytes).unwrap().get() as i32
        } else {
            let pos = 2 * word_count + (region - word_count);
            let Some(delta_bytes) = row.get(pos..pos + 1) else {
                return 0;
            };
            BigEndian::<i8>::from_slice(delta_bytes).unwrap().get() as i32
        }
    }
}

// direct port from Harfbuzz: <https://github.com/harfbuzz/harfbuzz/blob/22fbc7568828b9acfd116be44b2d77d56d2d448b/src/hb-ot-layout-common.hh#L3090>
// ignore the lint here
#[allow(clippy::too_many_arguments)]
fn set_item_delta(
    s: &mut Serializer,
    pos: usize,
    item: usize,
    region: usize,
    delta: i32,
    row_size: usize,
    has_long: bool,
    word_count: usize,
) -> Result<(), SerializeErrorFlags> {
    let (col, width) = if has_long {
        if region < word_count {
            (region.checked_mul(4), 4)
        } else {
            (
                word_count
                    .checked_mul(4)
                    .and_then(|w| w.checked_add((region - word_count).checked_mul(2)?)),
                2,
            )
        }
    } else if region < word_count {
        (region.checked_mul(2), 2)
    } else {
        (
            word_count
                .checked_mul(2)
                .and_then(|w| w.checked_add(region - word_count)),
            1,
        )
    };
    let Some(delta_pos) = item
        .checked_mul(row_size)
        .and_then(|offset| pos.checked_add(offset))
        .and_then(|p| p.checked_add(col?))
        .filter(|&p| p.checked_add(width).is_some())
    else {
        return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_INT_OVERFLOW));
    };
    match width {
        4 => s.copy_assign(delta_pos, delta),
        2 => {
            let Ok(delta) = i16::try_from(delta) else {
                return Err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER);
            };
            s.copy_assign(delta_pos, delta);
        }
        _ => {
            let Ok(delta) = i8::try_from(delta) else {
                return Err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER);
            };
            s.copy_assign(delta_pos, delta);
        }
    }
    Ok(())
}

fn collect_region_refs(
    var_data: &ItemVariationData,
    inner_map: &IncBiMap,
    region_indices: &mut IntSet<u16>,
) {
    if inner_map.len() == 0 {
        return;
    }
    let delta_bytes = var_data.delta_sets();
    let row_size = var_data.get_delta_row_len();

    let regions = var_data.region_indexes();
    for (i, region) in regions.iter().enumerate() {
        let region = region.get();
        if region_indices.contains(region) {
            continue;
        }

        for item in inner_map.keys() {
            if get_item_delta(var_data, *item as usize, i, row_size, delta_bytes) != 0 {
                region_indices.insert(region);
                break;
            }
        }
    }
}

pub(crate) struct DeltaSetIndexMapSerializePlan<'a> {
    outer_bit_count: u8,
    inner_bit_count: u8,
    output_map: &'a FastHashMap<u32, u32>,
    map_count: u32,
}

impl<'a> DeltaSetIndexMapSerializePlan<'a> {
    pub(crate) fn new(
        outer_bit_count: u8,
        inner_bit_count: u8,
        output_map: &'a FastHashMap<u32, u32>,
        map_count: u32,
    ) -> Self {
        Self {
            outer_bit_count,
            inner_bit_count,
            output_map,
            map_count,
        }
    }

    pub(crate) fn width(&self) -> u8 {
        (self.outer_bit_count + self.inner_bit_count).div_ceil(8)
    }

    pub(crate) fn inner_bit_count(&self) -> u8 {
        self.inner_bit_count
    }

    pub(crate) fn output_map(&self) -> &'a FastHashMap<u32, u32> {
        self.output_map
    }

    pub(crate) fn map_count(&self) -> u32 {
        self.map_count
    }
}

impl<'a> Serialize<'a> for DeltaSetIndexMap<'a> {
    type Args = &'a DeltaSetIndexMapSerializePlan<'a>;
    fn serialize(
        s: &mut Serializer,
        index_map_subset_plan: Self::Args,
    ) -> Result<(), SerializeErrorFlags> {
        let output_map = index_map_subset_plan.output_map();
        let width = index_map_subset_plan.width();
        let inner_bit_count = index_map_subset_plan.inner_bit_count();

        let map_count = index_map_subset_plan.map_count();
        // sanity check
        if map_count > 0 && (((inner_bit_count - 1) & (!0xF)) != 0 || (((width - 1) & (!0x3)) != 0))
        {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER);
        }

        // Check in u32 so 32-bit targets cannot wrap the allocation size and
        // 64-bit targets fail fast instead of retrying OUT_OF_ROOM past u32::MAX.
        // ref: <https://github.com/harfbuzz/harfbuzz/commit/f3c6b3ab929fad6c653af8b70880c92492c8e681>
        let Some(num_data_bytes) = u32::from(width).checked_mul(map_count) else {
            return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_INT_OVERFLOW));
        };

        let format: u8 = if map_count <= 0xFFFF { 0 } else { 1 };
        s.embed(format)?;

        let entry_format = ((width - 1) << 4) | (inner_bit_count - 1);
        s.embed(entry_format)?;

        if format == 0 {
            s.embed(map_count as u16)?;
        } else {
            s.embed(map_count)?;
        }

        let mapdata_pos = s.allocate_size(num_data_bytes as usize, true)?;

        let be_byte_index_start = 4 - width as usize;
        for i in 0..map_count {
            let Some(v) = output_map.get(&i) else {
                continue;
            };
            if *v == 0 {
                continue;
            }

            let outer = v >> 16;
            let inner = v & 0xFFFF;
            let u = (outer << inner_bit_count) | inner;
            let data_bytes = u.to_be_bytes();
            let data_pos = mapdata_pos + (i as usize) * width as usize;
            s.copy_assign_from_bytes(data_pos, data_bytes.get(be_byte_index_start..4).unwrap());
        }

        Ok(())
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use font_test_data::bebuffer::BeBuffer;
    use skrifa::raw::{FontData, FontRead};

    // An ItemVariationStore with one region, whose `count` ItemVariationData
    // offsets all lead to `var_data`.
    fn store_with_shared_var_data(count: u16, var_data: &[u8]) -> Vec<u8> {
        let region_list_offset = 8 + 4 * u32::from(count);
        let var_data_offset = region_list_offset + 10;
        let mut buf = BeBuffer::new()
            .push(1_u16)
            .push(region_list_offset)
            .push(count);
        for _ in 0..count {
            buf = buf.push(var_data_offset);
        }
        let mut bytes = buf
            .extend([1_u16, 1])
            .extend([0_i16, 0x4000, 0x4000])
            .to_vec();
        bytes.extend_from_slice(var_data);
        bytes
    }

    fn subset_store(
        bytes: &[u8],
        inner_maps: &[IncBiMap],
        keep_empty: bool,
    ) -> Result<Vec<u8>, SerializeErrorFlags> {
        let store = ItemVariationStore::read(FontData::new(bytes)).unwrap();
        let mut s = Serializer::new(64 * 1024).unwrap();
        s.start_serialize().unwrap();
        store.subset(&Plan::default(), &mut s, (inner_maps, keep_empty))?;
        s.end_serialize();
        assert!(!s.in_error());
        Ok(s.copy_bytes())
    }

    #[test]
    fn shared_var_data_counts_once_for_each_offset() {
        // 1000 region indexes, one row whose delta for the first is 1: 3006
        // bytes
        let mut var_data = BeBuffer::new().extend([1_u16, 0, 1000]).to_vec();
        var_data.resize(var_data.len() + 2 * 1000, 0);
        var_data.push(1);
        var_data.resize(var_data.len() + 999, 0);
        let subset = |count: u16| {
            let bytes = store_with_shared_var_data(count, &var_data);
            let inner_maps: Vec<IncBiMap> = (0..count).map(|_| [0].into_iter().collect()).collect();
            subset_store(&bytes, &inner_maps, false)
        };

        // 60 offsets count 180360 bytes, within 64 times the 3264 of the store
        let out = subset(60).unwrap();
        let store = ItemVariationStore::read(FontData::new(&out)).unwrap();
        let var_data_offsets = store.item_variation_data();
        assert_eq!(var_data_offsets.len(), 60);
        // the serializer shares what is the same
        assert_eq!(out.len(), 8 + 4 * 60 + 10 + 9);
        let var_data = var_data_offsets.get(59).unwrap().unwrap();
        assert_eq!(var_data.region_index_count(), 1);
        assert_eq!(var_data.delta_sets(), [1]);

        // 100 offsets count 300600 bytes, more than 64 times 3424
        assert_eq!(
            subset(100),
            Err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR)
        );
    }

    #[test]
    fn var_data_without_all_its_bytes_is_rejected() {
        // A header-only subtable: 40000 rows of 40000 region indexes, none of
        // them in the store.
        let var_data = BeBuffer::new().extend([40000_u16, 0, 40000]).to_vec();
        let bytes = store_with_shared_var_data(1, &var_data);
        let inner_maps = [(0..400).collect::<IncBiMap>()];
        assert_eq!(
            subset_store(&bytes, &inner_maps, true),
            Err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR)
        );

        // Two rows of one region index, the second of which is missing.
        let var_data = BeBuffer::new().extend([2_u16, 0, 1, 0]).push(5_u8).to_vec();
        let bytes = store_with_shared_var_data(1, &var_data);
        let inner_maps = [(0..2).collect::<IncBiMap>()];
        assert_eq!(
            subset_store(&bytes, &inner_maps, true),
            Err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR)
        );
        // with the row, the subtable is subset
        let var_data = BeBuffer::new()
            .extend([2_u16, 0, 1, 0])
            .extend([5_u8, 6])
            .to_vec();
        let bytes = store_with_shared_var_data(1, &var_data);
        let out = subset_store(&bytes, &inner_maps, true).unwrap();
        let store = ItemVariationStore::read(FontData::new(&out)).unwrap();
        let var_data = store.item_variation_data().get(0).unwrap().unwrap();
        assert_eq!(var_data.delta_sets(), [5, 6]);
    }
    #[test]
    fn test_subset_item_varstore() {
        use crate::DEFAULT_LAYOUT_FEATURES;
        let raw_bytes: [u8; 471] = [
            0x00, 0x01, 0x00, 0x00, 0x00, 0x18, 0x00, 0x04, 0x00, 0x00, 0x00, 0x58, 0x00, 0x00,
            0x00, 0x6f, 0x00, 0x00, 0x00, 0x92, 0x00, 0x00, 0x01, 0xbc, 0x00, 0x02, 0x00, 0x05,
            0xc0, 0x00, 0xc0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x40, 0x00, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x40, 0x00, 0x40, 0x00, 0xc0, 0x00, 0xc0, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x40, 0x00, 0x40, 0x00, 0x00, 0x00, 0x40, 0x00, 0x40, 0x00, 0x00, 0x00,
            0x40, 0x00, 0x40, 0x00, 0x00, 0x0f, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0xd8, 0xdd,
            0xe2, 0xec, 0xf1, 0xf6, 0xfb, 0x05, 0x0a, 0x0f, 0x14, 0x1e, 0x28, 0x32, 0x3c, 0x00,
            0x1b, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x8d, 0xa1, 0xb5, 0xba, 0xbf, 0xc4, 0xce,
            0xd8, 0xdd, 0xe2, 0xe7, 0xec, 0xf1, 0xf6, 0xfb, 0x05, 0x0a, 0x0f, 0x14, 0x19, 0x1e,
            0x28, 0x2d, 0x32, 0x3c, 0x46, 0x64, 0x00, 0x90, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00,
            0x00, 0x01, 0xba, 0xa1, 0xba, 0x14, 0xba, 0x32, 0xc4, 0xc4, 0xc4, 0xd8, 0xc4, 0xe2,
            0xc4, 0x0a, 0xc4, 0x28, 0xce, 0xba, 0xce, 0xc4, 0xce, 0xd8, 0xce, 0xe2, 0xce, 0xec,
            0xce, 0x28, 0xce, 0x32, 0xd8, 0x92, 0xd8, 0x9c, 0xd8, 0xbf, 0xd8, 0xce, 0xd8, 0xd8,
            0xd8, 0xe2, 0xd8, 0xe7, 0xd8, 0xec, 0xd8, 0xf6, 0xd8, 0x1e, 0xe2, 0xc4, 0xe2, 0xce,
            0xe2, 0xd8, 0xe2, 0xe2, 0xe2, 0xe7, 0xe2, 0xec, 0xe2, 0xf1, 0xe2, 0xf6, 0xe2, 0x0a,
            0xe2, 0x14, 0xe2, 0x28, 0xe2, 0x32, 0xe2, 0x46, 0xec, 0xba, 0xec, 0xc4, 0xec, 0xce,
            0xec, 0xd8, 0xec, 0xdd, 0xec, 0xe2, 0xec, 0xec, 0xec, 0xf1, 0xec, 0xf6, 0xec, 0xfb,
            0xec, 0x05, 0xec, 0x0a, 0xec, 0x14, 0xec, 0x1e, 0xec, 0x28, 0xec, 0x32, 0xec, 0x50,
            0xf1, 0xd3, 0xf1, 0xf6, 0xf1, 0xfb, 0xf6, 0xc4, 0xf6, 0xce, 0xf6, 0xd8, 0xf6, 0xe2,
            0xf6, 0xe7, 0xf6, 0xec, 0xf6, 0xf1, 0xf6, 0xf6, 0xf6, 0xfb, 0xf6, 0x05, 0xf6, 0x0a,
            0xf6, 0x14, 0xf6, 0x19, 0xf6, 0x1e, 0xf6, 0x28, 0xf6, 0x32, 0xf6, 0x3c, 0xf6, 0x50,
            0xfb, 0xec, 0xfb, 0xf6, 0xfb, 0x05, 0xfb, 0x0a, 0xfb, 0x14, 0xfb, 0x19, 0xfb, 0x2d,
            0xfb, 0x37, 0x05, 0xe7, 0x05, 0xec, 0x05, 0xf1, 0x05, 0xf6, 0x05, 0xfb, 0x05, 0x05,
            0x05, 0x0a, 0x0a, 0xc9, 0x0a, 0xce, 0x0a, 0xd3, 0x0a, 0xd8, 0x0a, 0xe2, 0x0a, 0xec,
            0x0a, 0xf1, 0x0a, 0xf6, 0x0a, 0xfb, 0x0a, 0x05, 0x0a, 0x0a, 0x0a, 0x0f, 0x0a, 0x14,
            0x0a, 0x1e, 0x0a, 0x28, 0x0a, 0x32, 0x0a, 0x3c, 0x0a, 0x46, 0x0a, 0x50, 0x0f, 0xfb,
            0x0f, 0x05, 0x0f, 0x0a, 0x0f, 0x0f, 0x14, 0xc4, 0x14, 0xce, 0x14, 0xd8, 0x14, 0xe2,
            0x14, 0xec, 0x14, 0xf6, 0x14, 0x0a, 0x14, 0x0f, 0x14, 0x14, 0x14, 0x1e, 0x14, 0x28,
            0x14, 0x32, 0x14, 0x3c, 0x14, 0x46, 0x1e, 0xec, 0x1e, 0xf6, 0x1e, 0xfb, 0x1e, 0x0a,
            0x1e, 0x14, 0x1e, 0x1e, 0x1e, 0x28, 0x1e, 0x32, 0x1e, 0x3c, 0x28, 0xe2, 0x28, 0x0a,
            0x28, 0x14, 0x28, 0x1e, 0x28, 0x28, 0x28, 0x32, 0x32, 0x14, 0x00, 0x05, 0x00, 0x00,
            0x00, 0x03, 0x00, 0x00, 0x00, 0x01, 0x00, 0x03, 0xe2, 0xf6, 0x1e, 0xe2, 0x00, 0x1e,
            0xec, 0x00, 0x14, 0x00, 0x1e, 0x1e, 0x14, 0x1e, 0x0a,
        ];

        let item_varstore = ItemVariationStore::read(FontData::new(&raw_bytes)).unwrap();

        let mut plan = Plan::default();
        // create inner maps
        let mut bimap = IncBiMap::with_capacity(1);
        bimap.add(10);
        plan.base_varstore_inner_maps.push(bimap);

        let mut bimap = IncBiMap::with_capacity(4);
        bimap.add(13);
        bimap.add(16);
        bimap.add(17);
        bimap.add(18);
        plan.base_varstore_inner_maps.push(bimap);

        let mut bimap = IncBiMap::with_capacity(3);
        bimap.add(100);
        bimap.add(101);
        bimap.add(122);
        plan.base_varstore_inner_maps.push(bimap);

        let bimap = IncBiMap::default();
        plan.base_varstore_inner_maps.push(bimap);

        //layout_scripts
        plan.layout_scripts.invert();

        //layout_features
        plan.layout_features
            .extend(DEFAULT_LAYOUT_FEATURES.iter().copied());

        let mut s = Serializer::new(1024).unwrap();
        assert_eq!(s.start_serialize(), Ok(()));
        let ret = item_varstore.subset(&plan, &mut s, (&plan.base_varstore_inner_maps, false));
        assert_eq!(ret, Ok(()));
        assert!(!s.in_error());
        s.end_serialize();

        let subsetted_data = s.copy_bytes();
        let expected_bytes: [u8; 85] = [
            0x00, 0x01, 0x00, 0x00, 0x00, 0x39, 0x00, 0x03, 0x00, 0x00, 0x00, 0x30, 0x00, 0x00,
            0x00, 0x24, 0x00, 0x00, 0x00, 0x14, 0x00, 0x03, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00,
            0x00, 0x01, 0x0a, 0x05, 0x0a, 0x0a, 0x14, 0x14, 0x00, 0x04, 0x00, 0x00, 0x00, 0x01,
            0x00, 0x01, 0xf6, 0x0a, 0x0f, 0x14, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00,
            0x14, 0x00, 0x02, 0x00, 0x02, 0xc0, 0x00, 0xc0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x40, 0x00, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00,
        ];

        assert_eq!(subsetted_data, expected_bytes);
    }

    #[test]
    fn rejects_var_region_list_count_above_max() {
        // ref: <https://github.com/harfbuzz/harfbuzz/commit/a945625923036dc640158dc6828c2fd99eab384c>
        let plan = Plan::default();
        let region_map: IncBiMap = (0..0x7FFF_u32).collect();
        let bytes = BeBuffer::new().extend([0_u16, 0x7FFF]).to_vec();
        let region_list = VariationRegionList::read(FontData::new(&bytes)).unwrap();

        let mut s = Serializer::new(16).unwrap();
        s.start_serialize().unwrap();
        assert_eq!(region_list.subset(&plan, &mut s, &region_map), Ok(()));
        assert!(!s.in_error());
        s.end_serialize();
        let out = s.copy_bytes();
        let subset = VariationRegionList::read(FontData::new(&out)).unwrap();
        assert_eq!(subset.region_count(), 0x7FFF);

        let bytes = BeBuffer::new().extend([0_u16, 0x8000]).to_vec();
        let region_list = VariationRegionList::read(FontData::new(&bytes)).unwrap();
        let mut region_map = region_map;
        region_map.add(0x7FFF);
        let mut s = Serializer::new(16).unwrap();
        s.start_serialize().unwrap();
        assert_eq!(
            region_list.subset(&plan, &mut s, &region_map),
            Err(SerializeErrorFlags::SERIALIZE_ERROR_INT_OVERFLOW)
        );
        assert_eq!(s.error(), SerializeErrorFlags::SERIALIZE_ERROR_INT_OVERFLOW);

        // Also ensure counts above u16::MAX do not truncate into range.
        region_map.extend(0x8000..=u16::MAX as u32);
        let mut s = Serializer::new(16).unwrap();
        s.start_serialize().unwrap();
        assert_eq!(
            region_list.subset(&plan, &mut s, &region_map),
            Err(SerializeErrorFlags::SERIALIZE_ERROR_INT_OVERFLOW)
        );
        assert_eq!(s.error(), SerializeErrorFlags::SERIALIZE_ERROR_INT_OVERFLOW);
    }

    #[test]
    fn rejects_var_region_list_byte_size_overflow() {
        // ref: <https://github.com/harfbuzz/harfbuzz/commit/a945625923036dc640158dc6828c2fd99eab384c>
        // 65,535 * 6 = 393,210 bytes per region:
        // 10,922 * 393,210 = 4,294,639,620 <= u32::MAX (hits OUT_OF_ROOM)
        // 10,923 * 393,210 = 4,295,032,830 > u32::MAX (hits INT_OVERFLOW)
        let plan = Plan::default();
        let bytes = BeBuffer::new().extend([u16::MAX, 10_923]).to_vec();
        let region_list = VariationRegionList::read(FontData::new(&bytes)).unwrap();
        let mut region_map: IncBiMap = (0..10_922_u32).collect();

        let mut s = Serializer::new(16).unwrap();
        s.start_serialize().unwrap();
        assert_eq!(
            region_list.subset(&plan, &mut s, &region_map),
            Err(SerializeErrorFlags::SERIALIZE_ERROR_OUT_OF_ROOM)
        );
        assert_eq!(s.error(), SerializeErrorFlags::SERIALIZE_ERROR_OUT_OF_ROOM);

        region_map.add(10_922);
        let mut s = Serializer::new(16).unwrap();
        s.start_serialize().unwrap();
        assert_eq!(
            region_list.subset(&plan, &mut s, &region_map),
            Err(SerializeErrorFlags::SERIALIZE_ERROR_INT_OVERFLOW)
        );
        assert_eq!(s.error(), SerializeErrorFlags::SERIALIZE_ERROR_INT_OVERFLOW);
    }

    #[test]
    fn rejects_var_data_item_count_overflow() {
        // ref: <https://github.com/harfbuzz/harfbuzz/commit/91085cd9904aaba9b529f3e3ffaa6da4bcb7f89f>
        let plan = Plan::default();
        let bytes = BeBuffer::new().extend([0_u16, 0, 0]).to_vec();
        let var_data = ItemVariationData::read(FontData::new(&bytes)).unwrap();
        let region_map = IncBiMap::default();
        let mut inner_map: IncBiMap = (0..u16::MAX as u32).collect();

        let mut s = Serializer::new(16).unwrap();
        s.start_serialize().unwrap();
        assert_eq!(
            var_data.subset(&plan, &mut s, (&inner_map, &region_map)),
            Ok(())
        );
        assert!(!s.in_error());
        s.end_serialize();
        let out = s.copy_bytes();
        let subset = ItemVariationData::read(FontData::new(&out)).unwrap();
        assert_eq!(subset.item_count(), u16::MAX);

        inner_map.add(u16::MAX as u32);
        let mut s = Serializer::new(16).unwrap();
        s.start_serialize().unwrap();
        assert_eq!(
            var_data.subset(&plan, &mut s, (&inner_map, &region_map)),
            Err(SerializeErrorFlags::SERIALIZE_ERROR_INT_OVERFLOW)
        );
        assert_eq!(s.error(), SerializeErrorFlags::SERIALIZE_ERROR_INT_OVERFLOW);
    }

    #[test]
    fn rejects_var_data_delta_bytes_overflow() {
        // ref: <https://github.com/harfbuzz/harfbuzz/commit/f3c6b3ab929fad6c653af8b70880c92492c8e681>
        // 32,767 long (i32) regions = 131,068 bytes per row:
        // 32,769 * 131,068 = 4,294,967,292 <= u32::MAX (hits OUT_OF_ROOM)
        // 32,770 * 131,068 = 4,295,098,360 > u32::MAX (hits INT_OVERFLOW)
        let plan = Plan::default();
        let region_count = 0x7FFF_usize;
        let bytes = BeBuffer::new()
            .extend([1_u16, 0xFFFF, region_count as u16])
            .extend(std::iter::repeat_n(0_u16, region_count))
            .extend(std::iter::repeat_n(65_536_i32, region_count))
            .to_vec();
        let var_data = ItemVariationData::read(FontData::new(&bytes)).unwrap();
        let mut region_map = IncBiMap::default();
        region_map.add(0);
        let mut inner_map: IncBiMap = (0..32_769_u32).collect();

        // Large enough for the 6-byte header + 65,534-byte region index array.
        let mut s = Serializer::new(65_600).unwrap();
        s.start_serialize().unwrap();
        assert_eq!(
            var_data.subset(&plan, &mut s, (&inner_map, &region_map)),
            Err(SerializeErrorFlags::SERIALIZE_ERROR_OUT_OF_ROOM)
        );
        assert_eq!(s.error(), SerializeErrorFlags::SERIALIZE_ERROR_OUT_OF_ROOM);

        inner_map.add(32_769);
        for buf_size in [65_600, 2] {
            let mut s = Serializer::new(buf_size).unwrap();
            s.start_serialize().unwrap();
            assert_eq!(
                var_data.subset(&plan, &mut s, (&inner_map, &region_map)),
                Err(SerializeErrorFlags::SERIALIZE_ERROR_INT_OVERFLOW)
            );
            assert_eq!(s.error(), SerializeErrorFlags::SERIALIZE_ERROR_INT_OVERFLOW);
        }
    }

    #[test]
    fn item_delta_helpers_handle_offset_overflow() {
        // ref: <https://github.com/harfbuzz/harfbuzz/commit/f3c6b3ab929fad6c653af8b70880c92492c8e681>
        let bytes = BeBuffer::new().extend([4_u16, 0, 3]).to_vec();
        let var_data = ItemVariationData::read(FontData::new(&bytes)).unwrap();
        let delta_bytes = [7_u8, 8, 9, 10];
        // 2 * (usize::MAX / 2 + 1) wraps to 0 without checked_mul.
        assert_eq!(
            get_item_delta(&var_data, 2, 0, usize::MAX / 2 + 1, &delta_bytes),
            0
        );
        // 1 * (usize::MAX - 1) + 2 wraps to 0 without slicing the row first.
        assert_eq!(
            get_item_delta(&var_data, 1, 2, usize::MAX - 1, &delta_bytes),
            0
        );

        for (pos, item, region, row_size, has_long, word_count) in [
            (0, 2, 0, usize::MAX / 2 + 1, false, 0),
            (usize::MAX - 1, 0, 0, 4, true, 1),
            (usize::MAX - 1, 0, 1, 4, true, 0),
        ] {
            let mut s = Serializer::new(16).unwrap();
            s.start_serialize().unwrap();
            assert_eq!(
                set_item_delta(&mut s, pos, item, region, 7, row_size, has_long, word_count),
                Err(SerializeErrorFlags::SERIALIZE_ERROR_INT_OVERFLOW)
            );
            assert_eq!(s.error(), SerializeErrorFlags::SERIALIZE_ERROR_INT_OVERFLOW);
        }
    }

    #[test]
    fn rejects_delta_set_index_map_byte_size_overflow() {
        // ref: <https://github.com/harfbuzz/harfbuzz/commit/f3c6b3ab929fad6c653af8b70880c92492c8e681>
        let output_map = FastHashMap::default();
        // width = 4: 4 * (u32::MAX / 4) = 4,294,967,292 <= u32::MAX.
        let max_count = u32::MAX / 4;
        let index_plan = DeltaSetIndexMapSerializePlan::new(16, 16, &output_map, max_count);
        let mut s = Serializer::new(16).unwrap();
        s.start_serialize().unwrap();
        assert_eq!(
            DeltaSetIndexMap::serialize(&mut s, &index_plan),
            Err(SerializeErrorFlags::SERIALIZE_ERROR_OUT_OF_ROOM)
        );
        assert_eq!(s.error(), SerializeErrorFlags::SERIALIZE_ERROR_OUT_OF_ROOM);

        // 4 * (u32::MAX / 4 + 1) = 4,294,967,296 > u32::MAX.
        let overflow_plan = DeltaSetIndexMapSerializePlan::new(16, 16, &output_map, max_count + 1);
        for buf_size in [16, 2] {
            let mut s = Serializer::new(buf_size).unwrap();
            s.start_serialize().unwrap();
            assert_eq!(
                DeltaSetIndexMap::serialize(&mut s, &overflow_plan),
                Err(SerializeErrorFlags::SERIALIZE_ERROR_INT_OVERFLOW)
            );
            assert_eq!(s.error(), SerializeErrorFlags::SERIALIZE_ERROR_INT_OVERFLOW);
        }
    }

    #[test]
    fn rejects_var_data_word_count_above_max_on_long_downgrade() {
        let plan = Plan::default();
        let mut region_map = IncBiMap::default();
        region_map.add(0);
        let mut inner_map = IncBiMap::default();
        inner_map.add(0);

        let make_var_data = |region_count: usize| {
            // LONG_WORDS set with 0 i32 columns, so all `region_count` columns are i16.
            BeBuffer::new()
                .extend([1_u16, 0x8000, region_count as u16])
                .extend(std::iter::repeat_n(0_u16, region_count))
                .extend(std::iter::repeat_n(200_i16, region_count))
                .to_vec()
        };

        // 0x7FFF columns outside i8 fit in the 15-bit count after downgrading.
        let ok_bytes = make_var_data(0x7FFF);
        let ok_var_data = ItemVariationData::read(FontData::new(&ok_bytes)).unwrap();
        let mut s = Serializer::new(256 * 1024).unwrap();
        s.start_serialize().unwrap();
        assert_eq!(
            ok_var_data.subset(&plan, &mut s, (&inner_map, &region_map)),
            Ok(())
        );
        assert!(!s.in_error());
        s.end_serialize();
        let out = s.copy_bytes();
        let subset = ItemVariationData::read(FontData::new(&out)).unwrap();
        assert_eq!(subset.word_delta_count(), 0x7FFF);
        assert_eq!(subset.region_index_count(), 0x7FFF);
        assert_eq!(
            get_item_delta(
                &subset,
                0,
                0,
                subset.get_delta_row_len(),
                subset.delta_sets()
            ),
            200
        );
        assert_eq!(
            get_item_delta(
                &subset,
                0,
                0x7FFE,
                subset.get_delta_row_len(),
                subset.delta_sets()
            ),
            200
        );

        // 0x8000 columns outside i8 would collide with bit 15 (LONG_WORDS).
        let overflow_bytes = make_var_data(0x8000);
        let overflow_var_data = ItemVariationData::read(FontData::new(&overflow_bytes)).unwrap();
        for buf_size in [256 * 1024, 2] {
            let mut s = Serializer::new(buf_size).unwrap();
            s.start_serialize().unwrap();
            assert_eq!(
                overflow_var_data.subset(&plan, &mut s, (&inner_map, &region_map)),
                Err(SerializeErrorFlags::SERIALIZE_ERROR_INT_OVERFLOW)
            );
            assert_eq!(s.error(), SerializeErrorFlags::SERIALIZE_ERROR_INT_OVERFLOW);
        }
    }
}
