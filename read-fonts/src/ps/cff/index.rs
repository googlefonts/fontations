//! Parsing for PostScript INDEX objects.
//!
//! See <https://learn.microsoft.com/en-us/typography/opentype/spec/cff2#5-index-data>

use crate::codegen_prelude::*;
use crate::model::Error;

#[doc(inline)]
pub use super::{v1::Index as Index1, v2::Index as Index2};

/// Common type for uniform access to CFF and CFF2 index formats.
#[derive(Clone)]
pub enum Index<'a> {
    Empty,
    Format1(Index1<'a>),
    Format2(Index2<'a>),
}

impl<'a> Index<'a> {
    /// Creates a new index from the given data.
    ///
    /// The caller must specify whether the data comes from a `CFF2` table.
    pub fn new(data: &'a [u8], is_cff2: bool) -> Result<Self, Error> {
        let data = FontData::new(data);
        Ok(if is_cff2 {
            if data.read_at::<u32>(0)? == 0 {
                return Ok(Self::Empty);
            }
            Index2::read(data).map(|ix| ix.into())?
        } else {
            if data.read_at::<u16>(0)? == 0 {
                return Ok(Self::Empty);
            }
            Index1::read(data).map(|ix| ix.into())?
        })
    }

    /// Returns the number of objects in the index.
    pub fn count(&self) -> u32 {
        match self {
            Self::Empty => 0,
            Self::Format1(ix) => ix.count() as u32,
            Self::Format2(ix) => ix.count(),
        }
    }

    /// Computes a bias that is added to a subroutine operator in a
    /// charstring.
    ///
    /// See <https://learn.microsoft.com/en-us/typography/opentype/spec/cff2#9-local-and-global-subr-indexes>
    pub fn subr_bias(&self) -> i32 {
        let count = self.count();
        if count < 1240 {
            107
        } else if count < 33900 {
            1131
        } else {
            32768
        }
    }

    /// Returns the total size in bytes of the index table.
    pub fn size_in_bytes(&self) -> Option<usize> {
        match self {
            Self::Empty => Some(0),
            Self::Format1(ix) => ix.size_in_bytes(),
            Self::Format2(ix) => ix.size_in_bytes(),
        }
    }

    /// Returns the offset at the given index.
    pub fn get_offset(&self, index: usize) -> Option<usize> {
        match self {
            Self::Empty => None,
            Self::Format1(ix) => ix.get_offset(index),
            Self::Format2(ix) => ix.get_offset(index),
        }
    }

    /// Returns the data for the object at the given index.
    pub fn get(&self, index: usize) -> Option<&'a [u8]> {
        match self {
            Self::Empty => None,
            Self::Format1(ix) => ix.get(index),
            Self::Format2(ix) => ix.get(index),
        }
    }

    pub fn off_size(&self) -> u8 {
        match self {
            Self::Empty => 0,
            Self::Format1(ix) => ix.off_size(),
            Self::Format2(ix) => ix.off_size(),
        }
    }
}

impl<'a> From<Index1<'a>> for Index<'a> {
    fn from(value: Index1<'a>) -> Self {
        Self::Format1(value)
    }
}

impl<'a> From<Index2<'a>> for Index<'a> {
    fn from(value: Index2<'a>) -> Self {
        Self::Format2(value)
    }
}

impl Default for Index<'_> {
    fn default() -> Self {
        Self::Empty
    }
}

/// Stand-in bytes for an empty `CFF` INDEX.
///
/// The spec gives an empty INDEX a count and nothing else, but the generated
/// reader always wants an offset size and an offset array. Reading those from
/// zeroed bytes produces the same empty index without running off the end of
/// the real data.
const EMPTY_INDEX1: &[u8] = &[0; 3];

/// Stand-in bytes for an empty `CFF2` INDEX.
const EMPTY_INDEX2: &[u8] = &[0; 5];

/// Reads a `CFF` INDEX, accepting the two byte empty form.
///
/// "An empty INDEX is represented by a count field with a 0 value and no
/// additional fields. Thus, the total size of an empty INDEX is 4 bytes" (2
/// bytes here, since a `CFF` count is a `uint16`).
///
/// See <https://learn.microsoft.com/en-us/typography/opentype/spec/cff2#5-index-data>
pub(crate) fn read_index1(data: FontData<'_>) -> Result<Index1<'_>, ReadError> {
    if data.read_at::<u16>(0)? == 0 {
        return Index1::read(FontData::new(EMPTY_INDEX1));
    }
    Index1::read(data)
}

/// Reads a `CFF2` INDEX, accepting the four byte empty form.
///
/// See <https://learn.microsoft.com/en-us/typography/opentype/spec/cff2#5-index-data>
pub(crate) fn read_index2(data: FontData<'_>) -> Result<Index2<'_>, ReadError> {
    if data.read_at::<u32>(0)? == 0 {
        return Index2::read(FontData::new(EMPTY_INDEX2));
    }
    Index2::read(data)
}

impl<'a> Index1<'a> {
    /// Returns the total size in bytes of the index table.
    pub fn size_in_bytes(&self) -> Option<usize> {
        // 2 byte count + 1 byte off_size
        const HEADER_SIZE: usize = 3;
        // An empty CFF index contains only a 2 byte count field
        const EMPTY_SIZE: usize = 2;
        let count = self.count() as usize;
        Some(match count {
            0 => EMPTY_SIZE,
            _ => HEADER_SIZE + self.offsets().len() + self.get_offset(count)?,
        })
    }

    /// Returns the offset of the object at the given index.
    pub fn get_offset(&self, index: usize) -> Option<usize> {
        read_offset(
            index,
            self.count() as usize,
            self.off_size(),
            self.offsets(),
        )
    }

    /// Returns the data for the object at the given index.
    pub fn get(&self, index: usize) -> Option<&'a [u8]> {
        self.data()
            .get(self.get_offset(index)?..self.get_offset(index + 1)?)
    }
}

impl<'a> Index2<'a> {
    /// Returns the total size in bytes of the index table.
    pub fn size_in_bytes(&self) -> Option<usize> {
        // 4 byte count + 1 byte off_size
        const HEADER_SIZE: usize = 5;
        // An empty CFF2 index contains only a 4 byte count field
        const EMPTY_SIZE: usize = 4;
        let count = self.count() as usize;
        Some(match count {
            0 => EMPTY_SIZE,
            _ => HEADER_SIZE + self.offsets().len() + self.get_offset(count)?,
        })
    }

    /// Returns the offset of the object at the given index.
    pub fn get_offset(&self, index: usize) -> Option<usize> {
        read_offset(
            index,
            self.count() as usize,
            self.off_size(),
            self.offsets(),
        )
    }

    /// Returns the data for the object at the given index.
    pub fn get(&self, index: usize) -> Option<&'a [u8]> {
        self.data()
            .get(self.get_offset(index)?..self.get_offset(index + 1)?)
    }
}

/// Reads an offset which is encoded as a variable sized integer.
fn read_offset(index: usize, count: usize, offset_size: u8, offset_data: &[u8]) -> Option<usize> {
    // There are actually count + 1 entries in the offset array.
    //
    // "Offsets in the offset array are relative to the byte that precedes
    // the object data. Therefore the first element of the offset array is
    // always 1. (This ensures that every object has a corresponding offset
    // which is always nonzero and permits the efficient implementation of
    // dynamic object loading.)"
    //
    // See <https://learn.microsoft.com/en-us/typography/opentype/spec/cff2#table-7-index-format>
    if index > count {
        return None;
    }
    let data_offset = index * offset_size as usize;
    let offset_data = FontData::new(offset_data);
    match offset_size {
        1 => offset_data.read_at::<u8>(data_offset).ok()? as usize,
        2 => offset_data.read_at::<u16>(data_offset).ok()? as usize,
        3 => offset_data.read_at::<Uint24>(data_offset).ok()?.to_u32() as usize,
        4 => offset_data.read_at::<u32>(data_offset).ok()? as usize,
        // the spec allows only 1 through 4
        _ => return None,
    }
    // As above, subtract one to get the actual offset. A zero is malformed:
    // the spec says the first entry is always 1.
    .checked_sub(1)
}

#[cfg(test)]
mod tests {
    use font_test_data::bebuffer::BeBuffer;

    use super::*;

    enum IndexParams {
        Format1 { off_size: u8, count: usize },
        Format2 { off_size: u8, count: usize },
    }

    /// An empty INDEX is just a count, so one that ends the data has no
    /// offset size or offset array to read.
    ///
    /// <https://github.com/googlefonts/fontations/issues/1719>
    #[test]
    fn empty_index_at_end_of_data() {
        assert_eq!(read_index1(FontData::new(&[0, 0])).unwrap().count(), 0);
        assert_eq!(
            read_index2(FontData::new(&[0, 0, 0, 0])).unwrap().count(),
            0
        );
        assert_eq!(Index::new(&[0, 0], false).unwrap().count(), 0);
        assert_eq!(Index::new(&[0, 0, 0, 0], true).unwrap().count(), 0);
    }

    /// An empty INDEX followed by more data must not take the next structure's
    /// first byte as its offset size.
    #[test]
    fn empty_index_ignores_trailing_data() {
        let index1 = read_index1(FontData::new(&[0, 0, 9, 9, 9])).unwrap();
        assert_eq!(index1.count(), 0);
        assert_eq!(index1.off_size(), 0);
        assert_eq!(index1.size_in_bytes(), Some(2));
        assert!(index1.get(0).is_none());

        let index2 = read_index2(FontData::new(&[0, 0, 0, 0, 9, 9, 9])).unwrap();
        assert_eq!(index2.count(), 0);
        assert_eq!(index2.off_size(), 0);
        assert_eq!(index2.size_in_bytes(), Some(4));
        assert!(index2.get(0).is_none());

        for index in [
            Index::new(&[0, 0, 9, 9, 9], false).unwrap(),
            Index::new(&[0, 0, 0, 0, 9, 9, 9], true).unwrap(),
        ] {
            assert_eq!(index.count(), 0);
            assert_eq!(index.off_size(), 0);
            assert!(index.get(0).is_none());
        }
    }

    #[test]
    fn index_format1_offsize1_count4() {
        test_index(IndexParams::Format1 {
            off_size: 1,
            count: 4,
        });
    }

    #[test]
    fn index_format1_offsize2_count64() {
        test_index(IndexParams::Format1 {
            off_size: 2,
            count: 64,
        });
    }

    #[test]
    fn index_format1_offsize3_count128() {
        test_index(IndexParams::Format1 {
            off_size: 3,
            count: 128,
        });
    }

    #[test]
    fn index_format1_offsize4_count256() {
        test_index(IndexParams::Format1 {
            off_size: 4,
            count: 256,
        });
    }

    #[test]
    fn index_format2_offsize1_count4() {
        test_index(IndexParams::Format2 {
            off_size: 4,
            count: 256,
        });
    }

    #[test]
    fn index_format2_offsize2_count64() {
        test_index(IndexParams::Format2 {
            off_size: 2,
            count: 64,
        });
    }

    #[test]
    fn index_format2_offsize3_count128() {
        test_index(IndexParams::Format2 {
            off_size: 3,
            count: 128,
        });
    }

    #[test]
    fn index_format2_offsize4_count256() {
        test_index(IndexParams::Format2 {
            off_size: 4,
            count: 256,
        });
    }

    fn test_index(params: IndexParams) {
        let (fmt, off_size, count) = match params {
            IndexParams::Format1 { off_size, count } => (1, off_size, count),
            IndexParams::Format2 { off_size, count } => (2, off_size, count),
        };
        let buf = make_index(fmt, off_size, count);
        let index = Index::new(buf.data(), fmt == 2).unwrap();
        let built_off_size = match &index {
            Index::Empty => 0,
            Index::Format1(v1) => v1.off_size(),
            Index::Format2(v2) => v2.off_size(),
        };
        assert_eq!(built_off_size, off_size);
        assert_eq!(index.count(), count as u32);
        for i in 0..count {
            let object = index.get(i).unwrap();
            let expected_len = (i + 1) * 10;
            let expected_bytes = vec![i as u8; expected_len];
            assert_eq!(object, expected_bytes);
        }
    }

    fn make_index(fmt: u8, off_size: u8, count: usize) -> BeBuffer {
        // We'll add `count` objects to the INDEX, each containing
        // `(i + 1) * 10` bytes of the value `i`.
        let mut buf = BeBuffer::new();
        match fmt {
            1 => buf = buf.push(count as u16),
            2 => buf = buf.push(count as u32),
            _ => panic!("INDEX fmt should be 1 or 2"),
        }
        if count == 0 {
            return buf;
        }
        buf = buf.push(off_size);
        // Offsets start at 1.
        let mut offset = 1usize;
        for i in 0..count + 1 {
            buf = match off_size {
                1 => buf.push(offset as u8),
                2 => buf.push(offset as u16),
                3 => buf.push(Uint24::checked_new(offset as u32).unwrap()),
                4 => buf.push(offset as u32),
                _ => panic!("off_size should be 1-4"),
            };
            offset += (i + 1) * 10;
        }
        // Now the data
        for i in 0..count {
            buf = buf.extend(std::iter::repeat_n(i as u8, (i + 1) * 10));
        }
        buf
    }
}
