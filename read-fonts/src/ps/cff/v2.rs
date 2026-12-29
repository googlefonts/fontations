//! CFF version 2.

include!("../../../generated/generated_cff2.rs");

#[cold]
#[inline(never)]
fn read_short_index<'a>(bytes: &'a [u8]) -> Result<TableDataRef<'a, IndexFixedHeader>, ReadError> {
    if bytes == [0; u32::RAW_BYTE_LEN] {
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

/// The [Compact Font Format (CFF) version 2](https://learn.microsoft.com/en-us/typography/opentype/spec/cff2) table
#[derive(Clone)]
pub struct Cff2<'a> {
    header: Cff2Header<'a>,
    global_subrs: Index<'a>,
}

impl<'a> Cff2<'a> {
    pub fn offset_data(&self) -> FontData<'a> {
        self.header.offset_data()
    }

    pub fn header(&self) -> &Cff2Header<'a> {
        &self.header
    }

    /// Returns the raw data containing the top dict.
    ///
    /// See <https://learn.microsoft.com/en-us/typography/opentype/spec/cff2#7-top-dict-data>
    pub fn top_dict_data(&self) -> &'a [u8] {
        self.header.top_dict_data()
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
}

impl TopLevelTable for Cff2<'_> {
    const TAG: Tag = Tag::new(b"CFF2");
}

impl ReadArgs for Cff2<'_> {
    type Args = ();
}

impl<'a> FontRead<'a> for Cff2<'a> {
    fn read_with_args(data: FontData<'a>, _: ()) -> Result<Self, ReadError> {
        let header = Cff2Header::read(data)?;
        let global_subrs = Index::read(FontData::new(header.trailing_data()))?;
        Ok(Self {
            header,
            global_subrs,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FontData, FontRead, FontRef, TableProvider};

    #[test]
    fn read_example_cff2_table() {
        let cff2 = Cff2::read(FontData::new(font_test_data::cff2::EXAMPLE)).unwrap();
        assert_eq!(cff2.header().major_version(), 2);
        assert_eq!(cff2.header().minor_version(), 0);
        assert_eq!(cff2.header().header_size(), 5);
        assert_eq!(cff2.top_dict_data().len(), 7);
        assert_eq!(cff2.global_subrs().count(), 0);
    }

    /// A `CFF2` table whose global subr INDEX is empty ends four bytes after
    /// that INDEX's count, with no offset size or offset array to read.
    ///
    /// <https://github.com/googlefonts/fontations/issues/1719>
    #[test]
    fn read_trailing_empty_index() {
        // Header with an empty top dict, then an empty global subr INDEX.
        let data = [2u8, 0, 5, 0, 0, 0, 0, 0, 0];
        let cff2 = Cff2::read(FontData::new(&data)).unwrap();
        assert_eq!(cff2.top_dict_data().len(), 0);
        assert_eq!(cff2.global_subrs().count(), 0);
    }

    #[test]
    fn read_cantarell() {
        let font = FontRef::new(font_test_data::CANTARELL_VF_TRIMMED).unwrap();
        let cff2 = font.cff2().unwrap();
        assert_eq!(cff2.header().major_version(), 2);
        assert_eq!(cff2.header().minor_version(), 0);
        assert_eq!(cff2.header().header_size(), 5);
        assert_eq!(cff2.top_dict_data().len(), 7);
        assert_eq!(cff2.global_subrs().count(), 0);
    }
}
