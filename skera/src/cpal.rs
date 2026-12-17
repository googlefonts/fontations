//! impl subset() for CPAL table

use crate::FastHashMap;
use crate::{
    offset::{SerializeCopy, SerializeSubset},
    serialize::{SerializeErrorFlags, Serializer},
    NameIdClosure, Plan, Subset, SubsetError, SubsetTable,
};
use read_fonts::{
    collections::IntSet,
    tables::cpal::{ColorRecord, Cpal},
    types::{BigEndian, FixedSize, NameId, Offset32},
    FontRef, Offset, TopLevelTable,
};
use std::collections::HashMap;
use write_fonts::FontBuilder;

// reference: subset() for CPAL in Harfbuzz:
// <https://github.com/harfbuzz/harfbuzz/blob/3c02fcd0e8ebd9330634058839941a672f777ac3/src/OT/Color/CPAL/CPAL.hh#L277>
impl Subset for Cpal<'_> {
    fn subset(
        &self,
        plan: &Plan,
        _font: &FontRef,
        s: &mut Serializer,
        _builder: &mut FontBuilder,
    ) -> Result<(), SubsetError> {
        subset_v0(self, plan, s).map_err(|_| SubsetError::SubsetTableError(Cpal::TAG))?;
        if self.version() == 1 {
            subset_v1(self, plan, s).map_err(|_| SubsetError::SubsetTableError(Cpal::TAG))?;
        }
        Ok(())
    }
}

fn subset_v0(cpal: &Cpal, plan: &Plan, s: &mut Serializer) -> Result<(), SerializeErrorFlags> {
    let colr_index_map = &plan.colr_palettes;
    if colr_index_map.is_empty() || cpal.num_palettes() == 0 {
        return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
    }

    let retained_entries: IntSet<u16> = colr_index_map
        .keys()
        .filter(|&n| *n != 0xFFFF)
        .copied()
        .collect();
    if retained_entries.is_empty() {
        return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
    }

    s.embed(cpal.version())?;

    let num_colors = retained_entries.len() as u16;
    s.embed(num_colors)?;

    s.embed(cpal.num_palettes())?;
    //numColorRecords, initialized to 0
    let num_color_records_pos = s.embed(0_u16)?;

    //colorRecordsArrayOffset
    let color_records_arr_offset_pos = s.embed(0_u32)?;

    let Some(Ok(color_records)) = cpal.color_records_array() else {
        return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
    };

    let color_record_indices = cpal.color_record_indices();
    let (first_record_idx_map, num_color_records) = Offset32::serialize_subset(
        &color_records,
        s,
        plan,
        (color_record_indices, &retained_entries),
        color_records_arr_offset_pos,
    )?;

    s.copy_assign(num_color_records_pos, num_color_records);

    //colorRecordIndices
    for idx in color_record_indices {
        let new_idx = first_record_idx_map.get(&idx.get()).unwrap();
        s.embed(*new_idx)?;
    }
    Ok(())
}

fn subset_v1(cpal: &Cpal, plan: &Plan, s: &mut Serializer) -> Result<(), SerializeErrorFlags> {
    let palette_types_offset_pos = s.embed(0_u32)?;
    let palette_labels_offset_pos = s.embed(0_u32)?;
    let palette_entry_labels_offset_pos = s.embed(0_u32)?;

    let num_palettes = cpal.num_palettes();
    // v1 must have this field
    let Some(palette_types_offset) = cpal.palette_types_array_offset() else {
        return Err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR);
    };

    let palette_types_offset = palette_types_offset.offset().to_usize();
    if palette_types_offset != 0 {
        //size of PaletteType is 4
        let bytes_len = (num_palettes as usize) * 4;
        let src_bytes = cpal
            .offset_data()
            .as_bytes()
            .get(palette_types_offset..palette_types_offset + bytes_len)
            .ok_or(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR)?;

        Offset32::serialize_copy_from_bytes(src_bytes, s, palette_types_offset_pos)?;
    }

    // v1 must have this field
    let Some(palette_labels_offset) = cpal.palette_labels_array_offset() else {
        return Err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR);
    };
    let palette_labels_offset = palette_labels_offset.offset().to_usize();
    if palette_labels_offset != 0 {
        let bytes_len = (num_palettes as usize) * NameId::RAW_BYTE_LEN;
        let src_bytes = cpal
            .offset_data()
            .as_bytes()
            .get(palette_labels_offset..palette_labels_offset + bytes_len)
            .ok_or(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR)?;

        Offset32::serialize_copy_from_bytes(src_bytes, s, palette_labels_offset_pos)?;
    }

    if let Some(palette_entry_labels) = cpal
        .palette_entry_labels_array()
        .transpose()
        .map_err(|_| SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR)?
    {
        Offset32::serialize_subset(
            &palette_entry_labels,
            s,
            plan,
            (),
            palette_entry_labels_offset_pos,
        )?;
    }

    Ok(())
}

impl<'a> SubsetTable<'a> for &'a [ColorRecord] {
    // color_record_indices, retained_entries
    type ArgsForSubset = (&'a [BigEndian<u16>], &'a IntSet<u16>);
    // (old first_color_record_index -> new first_color_record_index, emitted num_color_records)
    type Output = (FastHashMap<u16, u16>, u16);
    fn subset(
        &self,
        _plan: &Plan,
        s: &mut Serializer,
        args: Self::ArgsForSubset,
    ) -> Result<Self::Output, SerializeErrorFlags> {
        let (color_record_indices, retained_entries) = args;
        let num_palette_entries = retained_entries.len() as usize;

        let mut num_color_records = 0_u16;
        let mut first_record_idx_map = FastHashMap::default();
        // Share color-record blocks between palettes whose retained colors match
        // after subsetting, while bounding distinct starts * retained entries to
        // fit in the 16-bit numColorRecords (palettes may overlap in the source).
        // ref: <https://github.com/harfbuzz/harfbuzz/commit/95ba91721540c51deeece043992051f8fcca8f30>
        // ref: <https://github.com/harfbuzz/harfbuzz/commit/f9b16b40e070602962520971afdad162168e59fc>
        // Palette bytes come from the font and FastHashMap's seed is fixed, so a
        // font could pick palettes that all hash alike (e.g. 8-16 byte palettes)
        // and cause quadratic lookups. This map is never iterated, so it can use
        // the default randomly seeded hasher without changing the output.
        let mut retained_colors_to_new_idx: HashMap<Vec<u8>, u16> = HashMap::new();
        let mut palette_bytes = Vec::new();
        for (i, first_record_idx) in color_record_indices.iter().enumerate() {
            let first_idx = first_record_idx.get();
            if first_record_idx_map.contains_key(&first_idx) {
                continue;
            }

            let fits_u16 = (first_record_idx_map.len() + 1)
                .checked_mul(num_palette_entries)
                .is_some_and(|n| n <= usize::from(u16::MAX));
            if !fits_u16 {
                return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_INT_OVERFLOW));
            }

            palette_bytes.clear();
            palette_bytes.reserve(num_palette_entries * ColorRecord::RAW_BYTE_LEN);
            for entry_idx in retained_entries.iter() {
                let record = first_idx
                    .checked_add(entry_idx)
                    .and_then(|record_idx| self.get(record_idx as usize))
                    .ok_or_else(|| s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER))?;
                palette_bytes.extend_from_slice(&[
                    record.blue(),
                    record.green(),
                    record.red(),
                    record.alpha(),
                ]);
            }

            let new_idx =
                if let Some(&existing_idx) = retained_colors_to_new_idx.get(&palette_bytes) {
                    existing_idx
                } else {
                    s.embed_bytes(&palette_bytes)?;
                    let idx = num_color_records;
                    if i + 1 < color_record_indices.len() {
                        retained_colors_to_new_idx.insert(palette_bytes.clone(), idx);
                    }
                    num_color_records += num_palette_entries as u16;
                    idx
                };
            first_record_idx_map.insert(first_idx, new_idx);
        }
        Ok((first_record_idx_map, num_color_records))
    }
}

impl<'a> SubsetTable<'a> for &'a [BigEndian<NameId>] {
    type ArgsForSubset = ();
    type Output = ();
    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        _args: Self::ArgsForSubset,
    ) -> Result<Self::Output, SerializeErrorFlags> {
        for (entry, name_id) in self.iter().enumerate() {
            if !plan.colr_palettes.contains_key(&(entry as u16)) {
                continue;
            }
            s.embed(name_id.get())?;
        }
        Ok(())
    }
}

impl NameIdClosure for Cpal<'_> {
    fn collect_name_ids(&self, plan: &mut Plan) {
        if self.version() == 0 {
            return;
        }

        if let Some(Ok(palette_labels)) = self.palette_labels_array() {
            plan.name_ids
                .extend_unsorted(palette_labels.iter().map(|x| x.get()));
        }

        if let Some(Ok(palette_entry_labels)) = self.palette_entry_labels_array() {
            plan.name_ids.extend_unsorted(
                palette_entry_labels
                    .iter()
                    .enumerate()
                    .filter(|x| plan.colr_palettes.contains_key(&(x.0 as u16)))
                    .map(|x| x.1.get()),
            );
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use read_fonts::{FontData, FontRead, TableProvider};
    #[test]
    fn test_subset_cpal_retain_all_glyphs() {
        let ttf: &[u8] = include_bytes!("../test-data/fonts/TwemojiMozilla.subset.ttf");
        let font = FontRef::new(ttf).unwrap();
        let cpal = font.cpal().unwrap();

        let mut builder = FontBuilder::new();

        let mut plan = Plan::default();
        plan.colr_palettes.insert(2, 0);
        plan.colr_palettes.insert(11, 1);

        let mut s = Serializer::new(1024).unwrap();
        assert_eq!(s.start_serialize(), Ok(()));
        let ret = cpal.subset(&plan, &font, &mut s, &mut builder);
        assert!(ret.is_ok());
        assert!(!s.in_error());
        s.end_serialize();

        let subsetted_data = s.copy_bytes();
        let expected_data: [u8; 22] = [
            0x00, 0x00, 0x00, 0x02, 0x00, 0x01, 0x00, 0x02, 0x00, 0x00, 0x00, 0x0e, 0x00, 0x00,
            0x44, 0x2e, 0xdd, 0xff, 0xff, 0xff, 0xff, 0xff,
        ];
        assert_eq!(subsetted_data, expected_data);
    }

    fn make_cpal(num_entries: u16, palette_starts: &[u16], colors: &[[u8; 4]]) -> Vec<u8> {
        let num_palettes = palette_starts.len() as u16;
        let records_offset = 12_u32 + u32::from(num_palettes) * 2;
        let mut out = Vec::new();
        out.extend_from_slice(&0_u16.to_be_bytes()); // version
        out.extend_from_slice(&num_entries.to_be_bytes());
        out.extend_from_slice(&num_palettes.to_be_bytes());
        out.extend_from_slice(&(colors.len() as u16).to_be_bytes());
        out.extend_from_slice(&records_offset.to_be_bytes());
        for &start in palette_starts {
            out.extend_from_slice(&start.to_be_bytes());
        }
        for c in colors {
            out.extend_from_slice(c);
        }
        out
    }

    // ref: <https://github.com/harfbuzz/harfbuzz/commit/95ba91721540c51deeece043992051f8fcca8f30>
    #[test]
    fn test_subset_cpal_deduplicates_identical_retained_palettes() {
        let red = [0, 0, 255, 255];
        let green = [0, 255, 0, 255];
        let blue = [255, 0, 0, 255];
        let white = [255, 255, 255, 255];
        // Three palettes of 2 entries:
        // - palette 0 (start 0): [red, green]
        // - palette 1 (start 2): [red, blue]   (identical to palette 0 once entry 1 is dropped)
        // - palette 2 (start 4): [white, green]
        let raw = make_cpal(2, &[0, 2, 4], &[red, green, red, blue, white, green]);
        let mut fb = FontBuilder::new();
        fb.add_raw(Cpal::TAG, raw);
        let font_bytes = fb.build();
        let font = FontRef::new(&font_bytes).unwrap();

        let mut plan = Plan::default();
        plan.colr_palettes.insert(0, 0);
        let mut s = Serializer::new(1024).unwrap();
        s.start_serialize().unwrap();
        font.cpal()
            .unwrap()
            .subset(&plan, &font, &mut s, &mut FontBuilder::new())
            .unwrap();
        s.end_serialize();
        assert!(!s.in_error());

        let out_bytes = s.copy_bytes();
        let out = Cpal::read(FontData::new(&out_bytes)).unwrap();
        assert_eq!(out.num_palettes(), 3);
        assert_eq!(out.num_palette_entries(), 1);
        assert_eq!(out.num_color_records(), 2);
        let starts: Vec<u16> = out.color_record_indices().iter().map(|i| i.get()).collect();
        assert_eq!(starts, [0, 0, 1]);
        let records = out.color_records_array().unwrap().unwrap();
        assert_eq!(
            records
                .iter()
                .map(|r| [r.blue(), r.green(), r.red(), r.alpha()])
                .collect::<Vec<_>>(),
            vec![red, white]
        );
    }

    // ref: <https://github.com/harfbuzz/harfbuzz/commit/f9b16b40e070602962520971afdad162168e59fc>
    #[test]
    fn test_subset_cpal_rejects_overlapping_palettes_overflowing_u16() {
        // 218 * 300 = 65400 fits in u16; 219 * 300 = 65700 overflows u16.
        // All palettes are identical so 218 collapses to 300 records, while 219
        // is still rejected because the bound is checked before copying/dedup.
        for (num_palettes, expect_ok) in [(218_u16, true), (219, false)] {
            let starts: Vec<u16> = (0..num_palettes).collect();
            let colors = vec![[1, 2, 3, 255]; num_palettes as usize + 300];
            let raw = make_cpal(300, &starts, &colors);
            let mut fb = FontBuilder::new();
            fb.add_raw(Cpal::TAG, raw);
            let font_bytes = fb.build();
            let font = FontRef::new(&font_bytes).unwrap();

            let mut plan = Plan::default();
            for i in 0..300_u16 {
                plan.colr_palettes.insert(i, i);
            }
            let mut s = Serializer::new(1 << 20).unwrap();
            s.start_serialize().unwrap();
            let ret = font
                .cpal()
                .unwrap()
                .subset(&plan, &font, &mut s, &mut FontBuilder::new());
            assert_eq!(ret.is_ok(), expect_ok, "num_palettes={num_palettes}");
            if expect_ok {
                assert!(!s.in_error());
                s.end_serialize();
                let out_bytes = s.copy_bytes();
                let out = Cpal::read(FontData::new(&out_bytes)).unwrap();
                assert_eq!(out.num_color_records(), 300);
            } else {
                assert_eq!(s.error(), SerializeErrorFlags::SERIALIZE_ERROR_INT_OVERFLOW);
            }
        }
    }
}
