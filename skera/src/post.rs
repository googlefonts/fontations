//! impl subset() for post
use crate::FastHashMap;
use crate::{
    serialize::{SerializeErrorFlags, Serializer},
    Plan, Subset, SubsetError, SubsetFlags,
};
use read_fonts::{
    tables::post::{Post, DEFAULT_GLYPH_NAMES},
    types::{BigEndian, Version16Dot16},
    FontRef, MinByteRange, TopLevelTable,
};
use std::{
    collections::{hash_map::Entry, HashMap},
    sync::LazyLock,
};
use write_fonts::FontBuilder;

static DEFAULT_NAME_IDX_MAP: LazyLock<FastHashMap<&'static [u8], u16>> = LazyLock::new(|| {
    DEFAULT_GLYPH_NAMES
        .iter()
        .enumerate()
        .map(|(i, s)| (s.as_bytes(), i as u16))
        .collect()
});

// reference: subset() for post in harfbuzz
// https://github.com/harfbuzz/harfbuzz/blob/a070f9ebbe88dc71b248af9731dd49ec93f4e6e6/src/hb-ot-post-table.hh#L96
impl Subset for Post<'_> {
    fn subset(
        &self,
        plan: &Plan,
        _font: &FontRef,
        s: &mut Serializer,
        _builder: &mut FontBuilder,
    ) -> Result<(), SubsetError> {
        // copy header
        s.embed_bytes(self.min_table_bytes())
            .map_err(|_| SubsetError::SubsetTableError(Post::TAG))?;

        // Version 2 counts glyphs in 16 bits, so a larger subset has no names.
        let glyph_names = plan
            .subset_flags
            .contains(SubsetFlags::SUBSET_FLAGS_GLYPH_NAMES)
            && plan.num_output_glyphs <= usize::from(u16::MAX);
        //version 3 does not have any glyph names
        if !glyph_names {
            s.copy_assign(self.version_byte_range().start, Version16Dot16::VERSION_3_0);
        }

        if glyph_names && self.version() == Version16Dot16::VERSION_2_0 {
            subset_post_v2tail(self, plan, s)
                .map_err(|_| SubsetError::SubsetTableError(Post::TAG))?;
        }
        Ok(())
    }
}

fn subset_post_v2tail(
    post: &Post,
    plan: &Plan,
    s: &mut Serializer,
) -> Result<(), SerializeErrorFlags> {
    // handle empty V2tail
    let Some(glyph_name_indices) = post.glyph_name_index() else {
        s.embed(0_u16)?;
        return Ok(());
    };

    //copy numGlyphs
    let num_output_glyphs = plan.num_output_glyphs;
    s.embed(plan.num_output_glyphs as u16)?;

    // init all glyphNameIndex as 0, which refers to name .notdef
    // this handles retain-gid holes, so we don't need to loop all retained glyphs
    let idx_start = s.allocate_size(num_output_glyphs * 2, false)?;

    let string_data_byte_range = post.string_data_byte_range();
    let (string_data, index_to_offset) = if string_data_byte_range.is_empty() {
        (None, Vec::new())
    } else {
        let str_data = post
            .offset_data()
            .as_bytes()
            .get(string_data_byte_range.start..)
            .ok_or_else(|| s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR))?;
        (
            Some(str_data),
            index_to_offset(glyph_name_indices, num_output_glyphs, str_data),
        )
    };

    let mut new_name_idx = 258_u16;
    // at most one entry per retained glyph; reserve up front to avoid rehashing
    let num_glyphs = plan.new_to_old_gid_list.len();
    let mut old_to_new_idx_map =
        FastHashMap::with_capacity_and_hasher(num_glyphs, foldhash::fast::FixedState::default());
    // The names are bytes from the font and FastHashMap's seed is fixed, so a font could pick
    // names that all hash alike and make every lookup compare against all the earlier names.
    // This map is never iterated, so it can have a random seed without changing the output.
    let mut name_bytes_to_new_idx_map: HashMap<&[u8], u16> = HashMap::with_capacity(num_glyphs);

    for (new_gid, old_gid) in plan
        .new_to_old_gid_list
        .iter()
        .map(|(new, old)| (new.to_u32() as usize, old.to_u32() as usize))
    {
        let old_name_idx = glyph_name_indices
            .get(old_gid)
            .ok_or_else(|| s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER))?
            .get();

        let idx_pos = idx_start + new_gid * 2;
        let idx = if old_name_idx < 258 {
            old_name_idx
        } else {
            match old_to_new_idx_map.entry(old_name_idx) {
                Entry::Occupied(entry) => *entry.get(),
                Entry::Vacant(old_entry) => {
                    let Some(string_data) = string_data else {
                        return Err(s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR));
                    };

                    let name_bytes =
                        find_glyph_name(old_name_idx as usize, string_data, &index_to_offset)
                            .ok_or_else(|| {
                                s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR)
                            })?;

                    let idx = match name_bytes_to_new_idx_map.entry(name_bytes) {
                        Entry::Occupied(entry) => *entry.get(),
                        Entry::Vacant(name_entry) => {
                            let name_str = name_bytes.get(1..).ok_or_else(|| {
                                s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_READ_ERROR)
                            })?;
                            // check if duplicate with DEFAULT names first
                            if let Some(&default_idx) = DEFAULT_NAME_IDX_MAP.get(name_str) {
                                *name_entry.insert(default_idx)
                            } else {
                                let idx = *name_entry.insert(new_name_idx);
                                new_name_idx += 1;
                                // copy name bytes
                                s.embed_bytes(name_bytes)?;
                                idx
                            }
                        }
                    };
                    *old_entry.insert(idx)
                }
            }
        };
        s.copy_assign(idx_pos, idx);
    }
    Ok(())
}

fn find_glyph_name<'a>(
    idx: usize,
    string_data: &'a [u8],
    index_to_offset: &[usize],
) -> Option<&'a [u8]> {
    let offset = index_to_offset.get(idx - 258)?;
    let len = string_data.get(*offset)?;
    if *len == 0 {
        return None;
    }
    let start = *offset;
    let end = start + *len as usize + 1;
    string_data.get(start..end)
}

// get() in PString is slow, we need to precompute offset into string_data for each index
// why it's slow, ref: <https://github.com/googlefonts/fontations/blob/7c9d875992c42d0bda6d0c7f807c25222e863490/read-fonts/src/array.rs#L140>
fn index_to_offset(
    glyph_name_indices: &[BigEndian<u16>],
    num_output_glyphs: usize,
    string_data: &[u8],
) -> Vec<usize> {
    let mut index_to_offset = Vec::with_capacity(glyph_name_indices.len().min(num_output_glyphs));
    let total_len = string_data.len();
    let mut pos = 0;

    while pos < total_len && index_to_offset.len() < 65535 {
        let cur_len = string_data[pos] as usize;
        if pos + cur_len >= total_len {
            break;
        }

        index_to_offset.push(pos);
        pos += 1 + cur_len;
    }

    index_to_offset
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::subset_font;
    use font_test_data::bebuffer::BeBuffer;
    use read_fonts::{tables::maxp::Maxp, TableProvider};

    // names are Pascal strings
    fn post_v2(name_indices: &[u16], names: &[Vec<u8>]) -> BeBuffer {
        BeBuffer::new()
            .push(Version16Dot16::VERSION_2_0)
            .extend([0_u32; 7])
            .push(name_indices.len() as u16)
            .extend(name_indices.iter().copied())
            .extend(names.iter().flatten().copied())
    }

    // FixedState hashes a key of 8 to 16 bytes to the same value whenever the key's last 8
    // bytes are this foldhash seed. Looking such names up in a FastHashMap compares each of
    // them with all the earlier ones, which takes billions of steps in a debug build.
    #[test]
    fn glyph_names_with_colliding_hashes_are_deduplicated() {
        const NUM_NAMES: u16 = 30000;
        const SEED: u64 = 0x3f84d5b5b5470917;
        let names: Vec<Vec<u8>> = (0..NUM_NAMES)
            .map(|i| [&[10][..], &i.to_be_bytes(), &SEED.to_le_bytes()].concat())
            .collect();
        // every name is stored twice, and each glyph refers to a copy of its own
        let mut name_indices: Vec<u16> = (258..258 + 2 * NUM_NAMES).collect();
        let post = post_v2(&name_indices, &[&names[..], &names[..]].concat());
        let maxp = BeBuffer::new()
            .push(Version16Dot16::VERSION_0_5)
            .push(2 * NUM_NAMES);
        let mut builder = FontBuilder::new();
        builder.add_raw(Post::TAG, post.data());
        builder.add_raw(Maxp::TAG, maxp.data());
        let font_data = builder.build();
        let font = FontRef::new(&font_data).unwrap();
        let plan = Plan::keep_everything(&font);

        let output = subset_font(&font, &plan).unwrap();
        let output = FontRef::new(&output).unwrap();
        let post = output.post().unwrap();
        // one copy of each name is left, shared by the two glyphs that had it
        name_indices.copy_within(..NUM_NAMES as usize, NUM_NAMES as usize);
        let expected = post_v2(&name_indices, &names);
        assert_eq!(post.offset_data().as_bytes(), expected.data());
    }
}
