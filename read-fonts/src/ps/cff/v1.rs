//! CFF version 1.

include!("../../../generated/generated_cff.rs");

use crate::ps::{
    cff::{charset::Charset, dict},
    string::Sid,
};

#[cold]
#[inline(never)]
fn read_short_index<'a>(bytes: &'a [u8]) -> Result<TableDataRef<'a, IndexFixedHeader>, ReadError> {
    if bytes == [0; u16::RAW_BYTE_LEN] {
        TableDataRef::new(bytes).ok_or(ReadError::OutOfBounds)
    } else {
        Err(ReadError::OutOfBounds)
    }
}

impl<'a> FontRead<'a> for Index<'a> {
    fn read_with_args(data: FontData<'a>, _: ()) -> Result<Self, ReadError> {
        let bytes = data.as_bytes();
        let data = if bytes.len() < Self::MIN_SIZE {
            read_short_index(bytes)?
        } else {
            TableDataRef::new(bytes).ok_or(ReadError::OutOfBounds)?
        };
        Ok(Self { data })
    }
}

impl<'a> Index<'a> {
    /// Object array element size (`0` when `count() == 0`).
    pub fn off_size(&self) -> u8 {
        if self.count() == 0 {
            return 0;
        }
        self.offset_data()
            .read_at(self.off_size_byte_range().start)
            .unwrap_or(0)
    }

    /// Bytes containing `count + 1` offsets each of `off_size` (empty when `count() == 0`).
    pub fn offsets(&self) -> &'a [u8] {
        if self.count() == 0 {
            return &[];
        }
        self.offset_data()
            .read_array(self.offsets_byte_range())
            .unwrap_or_default()
    }

    /// Array containing the object data (empty when `count() == 0`).
    pub fn data(&self) -> &'a [u8] {
        if self.count() == 0 {
            return &[];
        }
        self.offset_data()
            .read_array(self.data_byte_range())
            .unwrap_or_default()
    }
}

/// The [Compact Font Format](https://learn.microsoft.com/en-us/typography/opentype/spec/cff) table.
#[derive(Clone)]
pub struct Cff<'a> {
    header: CffHeader<'a>,
    names: Index<'a>,
    top_dicts: Index<'a>,
    strings: Index<'a>,
    global_subrs: Index<'a>,
}

impl<'a> Cff<'a> {
    pub fn offset_data(&self) -> FontData<'a> {
        self.header.offset_data()
    }

    pub fn header(&self) -> CffHeader<'a> {
        self.header.clone()
    }

    /// Returns the name index.
    ///
    /// This contains the PostScript names of all fonts in the font set.
    ///
    /// See "Name INDEX" at <https://adobe-type-tools.github.io/font-tech-notes/pdfs/5176.CFF.pdf#page=13>
    pub fn names(&self) -> Index<'a> {
        self.names.clone()
    }

    /// Returns the PostScript name for the font in the font set at the
    /// given index.
    pub fn name(&self, index: usize) -> Option<&'a [u8]> {
        self.names.get(index)
    }

    /// Returns the top dict index.
    ///
    /// This contains the top-level DICTs of all fonts in the font set. The
    /// objects here correspond to those in the name index.
    ///
    /// See "Top DICT INDEX" at <https://adobe-type-tools.github.io/font-tech-notes/pdfs/5176.CFF.pdf#page=14>
    pub fn top_dicts(&self) -> Index<'a> {
        self.top_dicts.clone()
    }

    /// Returns the string index.
    ///
    /// This contains all of the strings used by fonts within the font set.
    /// They are referenced by string identifiers represented by the
    /// [`Sid`] type.
    ///
    /// See "String INDEX" at <https://adobe-type-tools.github.io/font-tech-notes/pdfs/5176.CFF.pdf#page=17>
    pub fn strings(&self) -> Index<'a> {
        self.strings.clone()
    }

    /// Returns the associated string for the given identifier.
    ///
    /// If the identifier does not represent a standard string, the result is
    /// looked up in the string index.
    pub fn string(&self, id: Sid) -> Option<&'a [u8]> {
        match id.resolve_standard() {
            Ok(name) => Some(name),
            Err(ix) => self.strings.get(ix),
        }
    }

    /// Returns the global subroutine index.
    ///
    /// This contains sub-programs that are referenced by one or more
    /// charstrings in the font set.
    ///
    /// See "Local/Global Subrs INDEXes" at <https://adobe-type-tools.github.io/font-tech-notes/pdfs/5176.CFF.pdf#page=25>
    pub fn global_subrs(&self) -> Index<'a> {
        self.global_subrs.clone()
    }

    /// Returns the character set associated with the top dict at the given
    /// index.
    ///
    /// See "Charsets" at <https://adobe-type-tools.github.io/font-tech-notes/pdfs/5176.CFF.pdf#page=21>
    pub fn charset(&self, top_dict_index: usize) -> Option<Charset<'a>> {
        let top_dict = self.top_dicts().get(top_dict_index)?;
        let offset_data = self.offset_data();
        let mut charset_offset: Option<usize> = None;
        let mut num_glyphs: Option<u32> = None;
        for entry in dict::entries(top_dict, None) {
            match entry {
                Ok(dict::Entry::Charset(offset)) => {
                    charset_offset = Some(offset);
                }
                Ok(dict::Entry::CharstringsOffset(offset)) => {
                    num_glyphs =
                        Some(Index::read(offset_data.split_off(offset)?).ok()?.count() as u32);
                }
                // The ROS operator signifies a CID-keyed font and the charset
                // maps to CIDs rather than SIDs which we don't parse for
                // glyph names.
                // <https://adobe-type-tools.github.io/font-tech-notes/pdfs/5176.CFF.pdf#page=28>
                Ok(dict::Entry::Ros { .. }) => {
                    return None;
                }
                _ => {}
            }
        }
        let (offset, num_glyphs) = charset_offset.zip(num_glyphs)?;
        Charset::new(offset_data, offset, num_glyphs)
    }
}

impl TopLevelTable for Cff<'_> {
    const TAG: Tag = Tag::new(b"CFF ");
}

impl ReadArgs for Cff<'_> {
    type Args = ();
}

impl<'a> FontRead<'a> for Cff<'a> {
    fn read_with_args(data: FontData<'a>, _: ()) -> Result<Self, ReadError> {
        let header = CffHeader::read(data)?;
        let mut data = FontData::new(header.trailing_data());
        let names = Index::read(data)?;
        data = data
            .split_off(names.size_in_bytes().ok_or(ReadError::OutOfBounds)?)
            .ok_or(ReadError::OutOfBounds)?;
        let top_dicts = Index::read(data)?;
        data = data
            .split_off(top_dicts.size_in_bytes().ok_or(ReadError::OutOfBounds)?)
            .ok_or(ReadError::OutOfBounds)?;
        let strings = Index::read(data)?;
        data = data
            .split_off(strings.size_in_bytes().ok_or(ReadError::OutOfBounds)?)
            .ok_or(ReadError::OutOfBounds)?;
        let global_subrs = Index::read(data)?;
        Ok(Self {
            header,
            names,
            top_dicts,
            strings,
            global_subrs,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FontRef, TableProvider};

    #[test]
    fn read_noto_serif_display_cff() {
        let font = FontRef::new(font_test_data::NOTO_SERIF_DISPLAY_TRIMMED).unwrap();
        let cff = font.cff().unwrap();
        assert_eq!(cff.header().major(), 1);
        assert_eq!(cff.header().minor(), 0);
        assert_eq!(cff.top_dicts().count(), 1);
        assert_eq!(cff.names().count(), 1);
        assert_eq!(cff.global_subrs.count(), 17);
        let name = cff.names().get(0).unwrap();
        assert_eq!(name, b"NotoSerifDisplay-Regular");
        assert_eq!(cff.strings().count(), 5);
        // Version
        assert_eq!(cff.string(Sid::new(391)).unwrap(), b"2.9");
        // Notice
        assert_eq!(
            cff.string(Sid::new(392)).unwrap(),
            b"Noto is a trademark of Google LLC."
        );
        // Copyright
        assert_eq!(
            cff.string(Sid::new(393)).unwrap(),
            b"Copyright 2022 The Noto Project Authors https:github.comnotofontslatin-greek-cyrillic"
        );
        // FullName
        assert_eq!(
            cff.string(Sid::new(394)).unwrap(),
            b"Noto Serif Display Regular"
        );
        // FamilyName
        assert_eq!(cff.string(Sid::new(395)).unwrap(), b"Noto Serif Display");
    }

    #[test]
    fn glyph_names() {
        test_glyph_names(
            font_test_data::NOTO_SERIF_DISPLAY_TRIMMED,
            &[".notdef", "i", "j", "k", "l"],
        );
    }

    #[test]
    fn icons_glyph_names() {
        test_glyph_names(font_test_data::MATERIAL_ICONS_SUBSET, &[".notdef", "_10k"]);
    }

    /// A `CFF` table whose global subr INDEX is empty ends two bytes after
    /// that INDEX's count, with no offset size or offset array to read.
    ///
    /// <https://github.com/googlefonts/fontations/issues/1719>
    #[test]
    fn read_trailing_empty_index() {
        // Header, then four empty INDEXes: names, top dicts, strings and
        // global subrs.
        let data = [1u8, 0, 4, 1, 0, 0, 0, 0, 0, 0, 0, 0];
        let cff = Cff::read(FontData::new(&data)).unwrap();
        assert_eq!(cff.names().count(), 0);
        assert_eq!(cff.top_dicts().count(), 0);
        assert_eq!(cff.strings().count(), 0);
        assert_eq!(cff.global_subrs().count(), 0);
    }

    #[test]
    fn charset_with_trailing_empty_charstrings() {
        // Header (0..4), empty names (4..6), 1 top dict (6..15) referencing
        // charset=0 (ISOAdobe) and charstrings at offset 19, empty strings
        // (15..17), empty global subrs (17..19), empty charstrings (19..21).
        let data = [
            1u8, 0, 4, 1, // header
            0, 0, // names INDEX
            0, 1, 1, 1, 5, // top dict INDEX header + offsets
            139, 15, 158, 17, // charset 0, charstrings 19
            0, 0, // strings INDEX
            0, 0, // global subrs INDEX
            0, 0, // empty charstrings INDEX at EOF
        ];
        let cff = Cff::read(FontData::new(&data)).unwrap();
        let charset = cff.charset(0).unwrap();
        assert_eq!(charset.num_glyphs(), 0);
    }

    fn test_glyph_names(font_data: &[u8], expected_names: &[&str]) {
        let font = FontRef::new(font_data).unwrap();
        let cff = font.cff().unwrap();
        let charset = cff.charset(0).unwrap();
        let sid_to_string = |sid| std::str::from_utf8(cff.string(sid).unwrap()).unwrap();
        let names_by_lookup = (0..charset.num_glyphs())
            .map(|gid| sid_to_string(charset.string_id(GlyphId::new(gid)).unwrap()))
            .collect::<Vec<_>>();
        assert_eq!(names_by_lookup, expected_names);
        let names_by_iter = charset
            .iter()
            .map(|(_gid, sid)| sid_to_string(sid))
            .collect::<Vec<_>>();
        assert_eq!(names_by_iter, expected_names);
    }
}
