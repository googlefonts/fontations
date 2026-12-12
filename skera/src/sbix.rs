//! impl subset() for sbix
use crate::serialize::{OffsetWhence, SerializeErrorFlags, Serializer};
use crate::{Plan, Subset, SubsetError, SubsetTable};
use read_fonts::limits::MAX_OPS_FACTOR;
use read_fonts::types::FixedSize;
use read_fonts::{
    tables::sbix::{Sbix, Strike},
    types::Offset32,
    ArrayOfOffsets, FontRef, MinByteRange, ReadError, TopLevelTable,
};
use skrifa::GlyphId;
use write_fonts::FontBuilder;

// reference: subset() for sbix in harfbuzz
// <https://github.com/harfbuzz/harfbuzz/blob/4df11621cecf6cf855e9e13f6f5c9432748f9b3a/src/OT/Color/sbix/sbix.hh#L420>
impl Subset for Sbix<'_> {
    fn subset(
        &self,
        plan: &Plan,
        _font: &FontRef,
        s: &mut Serializer,
        _builder: &mut FontBuilder,
    ) -> Result<(), SubsetError> {
        serialize_header(self, s).map_err(|_| SubsetError::SubsetTableError(Sbix::TAG))?;
        // Strike offsets can share a strike and strikes can share glyph data, so
        // the strike offset arrays walked and glyph data copied are not bounded by
        // the size of the table. Bound both against 64 times the table size.
        let mut bytes_budget = self.offset_data().len().saturating_mul(MAX_OPS_FACTOR);
        self.strikes()
            .subset(plan, s, &mut bytes_budget)
            .map_err(|_| SubsetError::SubsetTableError(Sbix::TAG))
    }
}

fn serialize_header(sbix: &Sbix, s: &mut Serializer) -> Result<(), SerializeErrorFlags> {
    s.embed(sbix.version())?;
    s.embed(sbix.flags()).map(|_| ())
}

impl<'a, 'b> SubsetTable<'a> for ArrayOfOffsets<'b, Strike<'b>, Offset32> {
    // Remaining byte budget for strike offset arrays and copied glyph data
    type ArgsForSubset = &'a mut usize;
    type Output = ();
    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        bytes_budget: &mut usize,
    ) -> Result<(), SerializeErrorFlags> {
        let num_strikes_pos = s.embed(0_u32)?;
        let orig_num = self.len();

        // subset offset array in reverse order
        // ref: <https://github.com/harfbuzz/harfbuzz/blob/6d8035a99c279e32183ad063f0de201ef1b2f05c/src/OT/Color/sbix/sbix.hh#L385>
        let mut obj_idxes = Vec::with_capacity(orig_num);
        let mut offset_positions = Vec::with_capacity(orig_num);

        for idx in (0..orig_num).rev() {
            let t = match self.get(idx) {
                Err(ReadError::NullOffset) => continue,
                other => other,
            }
            .map_err(|_| s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR))?;
            let snap = s.snapshot();
            let offset_pos = s.allocate_size(Offset32::RAW_BYTE_LEN, true)?;

            s.push()?;
            match t.subset(plan, s, bytes_budget) {
                Ok(()) => {
                    let Some(obj_idx) = s.pop_pack(true) else {
                        return Err(s.error());
                    };
                    obj_idxes.push(obj_idx);
                    offset_positions.push(offset_pos);
                }
                Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY) => {
                    s.pop_discard();
                    s.revert_snapshot(snap);
                }
                Err(err) => {
                    s.pop_discard();
                    s.revert_snapshot(snap);
                    return Err(err);
                }
            }
        }

        let num = offset_positions.len();
        for (i, pos) in offset_positions.iter().enumerate() {
            let obj_idx = obj_idxes[num - i - 1];
            s.add_link(
                *pos..*pos + Offset32::RAW_BYTE_LEN,
                obj_idx,
                OffsetWhence::Head,
                0,
                false,
            )?;
        }

        s.check_assign::<u32>(
            num_strikes_pos,
            num,
            SerializeErrorFlags::SERIALIZE_ERROR_INT_OVERFLOW,
        )
    }
}

impl<'a> SubsetTable<'a> for Strike<'_> {
    // Remaining byte budget for strike offset arrays and copied glyph data
    type ArgsForSubset = &'a mut usize;
    type Output = ();

    fn subset(
        &self,
        plan: &Plan,
        s: &mut Serializer,
        bytes_budget: &mut usize,
    ) -> Result<(), SerializeErrorFlags> {
        if self.glyph_data_offsets().len() < 2 {
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }

        let offsets_array_len = plan
            .num_output_glyphs
            .saturating_add(1)
            .saturating_mul(u32::RAW_BYTE_LEN);
        *bytes_budget = bytes_budget
            .checked_sub(offsets_array_len)
            .ok_or_else(|| s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER))?;

        let snap = s.snapshot();
        s.embed(self.ppem())?;
        s.embed(self.ppi())?;

        let mut pos = s.allocate_size(offsets_array_len, true)?;

        // header size = 4 (ppem + ppi)
        let mut offset = 4 + offsets_array_len;

        s.check_assign::<u32>(
            pos,
            offset,
            SerializeErrorFlags::SERIALIZE_ERROR_INT_OVERFLOW,
        )?;
        pos += 4;

        let mut has_glyphs = false;
        for new_gid in 0..plan.num_output_glyphs as u32 {
            let old_gid = plan.reverse_glyph_map.get(&GlyphId::new(new_gid));
            if old_gid.is_none() {
                s.copy_assign(pos, offset as u32);
                pos += 4;
                continue;
            }

            let Ok(Some(glyph_data)) = self.glyph_data(*old_gid.unwrap()) else {
                s.copy_assign(pos, offset as u32);
                pos += 4;
                continue;
            };

            let glyph_bytes = glyph_data.min_table_bytes();
            *bytes_budget = bytes_budget
                .checked_sub(glyph_bytes.len())
                .ok_or_else(|| s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER))?;
            s.embed_bytes(glyph_bytes)?;
            offset += glyph_bytes.len();
            s.check_assign::<u32>(
                pos,
                offset,
                SerializeErrorFlags::SERIALIZE_ERROR_INT_OVERFLOW,
            )?;
            pos += 4;

            if !has_glyphs {
                has_glyphs = true;
            }
        }

        if !has_glyphs {
            s.revert_snapshot(snap);
            return Err(SerializeErrorFlags::SERIALIZE_ERROR_EMPTY);
        }

        Ok(())
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use font_test_data::bebuffer::BeBuffer;
    use skrifa::raw::{tables::maxp::Maxp, TableProvider};
    #[test]
    fn test_subset_sbix_noop() {
        let ttf: &[u8] = include_bytes!("../test-data/fonts/sbix.ttf");
        let font = FontRef::new(ttf).unwrap();
        let sbix = font.sbix().unwrap();

        let mut plan = Plan {
            num_output_glyphs: 3,
            ..Default::default()
        };
        plan.reverse_glyph_map
            .insert(GlyphId::NOTDEF, GlyphId::NOTDEF);
        plan.reverse_glyph_map
            .insert(GlyphId::new(1), GlyphId::new(1));
        plan.reverse_glyph_map
            .insert(GlyphId::new(2), GlyphId::new(2));

        let mut builder = FontBuilder::default();
        let mut s = Serializer::new(200000).unwrap();

        assert_eq!(s.start_serialize(), Ok(()));
        let ret = sbix.subset(&plan, &font, &mut s, &mut builder);
        assert!(ret.is_ok());
        s.end_serialize();
        assert!(!s.in_error());
        let subsetted_bytes = s.copy_bytes();
        assert_eq!(subsetted_bytes.len(), sbix.offset_data().len());
    }

    // Subsets an sbix table for a font of `num_glyphs` glyphs, in which
    // `strike_offsets` strike offsets lead to one strike whose glyph 0 has
    // `glyph_data_len` bytes of glyph data (or a truncated 4-byte strike when
    // `truncated` is true). Returns the subsetted table, or None if subsetting
    // fails.
    fn subset_shared_strike(
        num_glyphs: u16,
        strike_offsets: u32,
        glyph_data_len: u32,
        truncated: bool,
        plan: &Plan,
    ) -> Option<Vec<u8>> {
        let strike_offset = 8 + 4 * strike_offsets;
        let mut sbix = BeBuffer::new()
            .extend([1u16, 1])
            .push(strike_offsets)
            .extend(std::iter::repeat_n(strike_offset, strike_offsets as usize))
            // ppem, ppi
            .extend([16u16, 72]);
        if !truncated {
            let data_start = 4 + 4 * (num_glyphs as u32 + 1);
            let data_end = data_start + glyph_data_len;
            sbix = sbix
                .push(data_start)
                .extend(std::iter::repeat_n(data_end, num_glyphs as usize))
                .extend(std::iter::repeat_n(0u8, glyph_data_len as usize));
        }
        let maxp = BeBuffer::new().push(0x00005000u32).push(num_glyphs);
        let mut builder = FontBuilder::new();
        builder.add_raw(Maxp::TAG, maxp.to_vec());
        builder.add_raw(Sbix::TAG, sbix.to_vec());
        let data = builder.build();
        let font = FontRef::new(&data).unwrap();

        let mut s = Serializer::new(1 << 20).unwrap();
        s.start_serialize().unwrap();
        let ret = font
            .sbix()
            .unwrap()
            .subset(plan, &font, &mut s, &mut FontBuilder::default());
        s.end_serialize();
        (ret.is_ok() && !s.in_error()).then(|| s.copy_bytes())
    }

    // Any number of strike offsets can lead to one strike, and the output
    // glyphs are walked once for each of them against 64x the table size.
    #[test]
    fn test_subset_sbix_strike_offsets_budget() {
        let plan = Plan {
            num_output_glyphs: 1000,
            ..Default::default()
        };
        let no_strikes = BeBuffer::new().extend([1u16, 1]).push(0u32).to_vec();
        assert_eq!(
            subset_shared_strike(1000, 64, 0, false, &plan),
            Some(no_strikes)
        );
        assert!(subset_shared_strike(1000, 70, 0, false, &plan).is_none());
    }

    // Every strike offset that leads to a strike copies its glyph data, which
    // the size of the table doesn't bound.
    #[test]
    fn test_subset_sbix_shared_glyph_data_budget() {
        let mut plan = Plan {
            num_output_glyphs: 1,
            ..Default::default()
        };
        plan.reverse_glyph_map
            .insert(GlyphId::NOTDEF, GlyphId::NOTDEF);

        // 60 copies of the 5000 bytes of glyph data plus 8-byte offset arrays
        // are within 64 times the 5260 bytes of the table, and the output
        // shares the strike again.
        let subsetted_bytes = subset_shared_strike(1, 60, 5000, false, &plan).unwrap();
        assert_eq!(subsetted_bytes.len(), 5260);

        // 100 copies exceed 64 times 5420 bytes.
        assert!(subset_shared_strike(1, 100, 5000, false, &plan).is_none());
    }

    // Truncated strikes without glyphDataOffsets short-circuit as empty without
    // allocating or spending the strike offset-array budget.
    #[test]
    fn test_subset_sbix_truncated_strike_empty() {
        let plan = Plan {
            num_output_glyphs: 1000,
            ..Default::default()
        };
        let no_strikes = BeBuffer::new().extend([1u16, 1]).push(0u32).to_vec();
        assert_eq!(
            subset_shared_strike(1000, 1000, 0, true, &plan),
            Some(no_strikes)
        );
    }
}
