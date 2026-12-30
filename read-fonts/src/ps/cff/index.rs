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
            Index2::read(data)?.into()
        } else {
            Index1::read(data)?.into()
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

impl<'a> Index1<'a> {
    /// Returns the total size in bytes of the index table.
    // Keep out-of-line so Cff::read_with_args does not inline three copies.
    #[inline(never)]
    pub fn size_in_bytes(&self) -> Option<usize> {
        let bytes = self.offset_data().as_bytes();
        if bytes.len() < Self::MIN_SIZE {
            return Some(u16::RAW_BYTE_LEN);
        }
        let count = u16::from_be_bytes([bytes[0], bytes[1]]) as usize;
        index_size_in_bytes(count, bytes[2], &bytes[Self::MIN_SIZE..], Self::MIN_SIZE)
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
        let bytes = self.offset_data().as_bytes();
        if bytes.len() < Self::MIN_SIZE {
            return None;
        }
        let count = u16::from_be_bytes([bytes[0], bytes[1]]) as usize;
        index_get(index, count, bytes[2], &bytes[Self::MIN_SIZE..])
    }
}

impl<'a> Index2<'a> {
    /// Returns the total size in bytes of the index table.
    pub fn size_in_bytes(&self) -> Option<usize> {
        let bytes = self.offset_data().as_bytes();
        if bytes.len() < Self::MIN_SIZE {
            return Some(u32::RAW_BYTE_LEN);
        }
        let count = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
        index_size_in_bytes(count, bytes[4], &bytes[Self::MIN_SIZE..], Self::MIN_SIZE)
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
        let bytes = self.offset_data().as_bytes();
        if bytes.len() < Self::MIN_SIZE {
            return None;
        }
        let count = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
        index_get(index, count, bytes[4], &bytes[Self::MIN_SIZE..])
    }
}

fn index_size_in_bytes(
    count: usize,
    off_size: u8,
    tail: &[u8],
    header_size: usize,
) -> Option<usize> {
    if count == 0 {
        return Some(header_size - 1);
    }
    let offsets_len = count.checked_add(1)?.checked_mul(off_size as usize)?;
    let offsets = tail.get(..offsets_len)?;
    Some(header_size + offsets_len + read_offset(count, count, off_size, offsets)?)
}

fn index_get(index: usize, count: usize, off_size: u8, tail: &[u8]) -> Option<&[u8]> {
    if index >= count {
        return None;
    }
    let offsets_len = count.checked_add(1)?.checked_mul(off_size as usize)?;
    let offsets = tail.get(..offsets_len)?;
    let data = &tail[offsets_len..];
    data.get(
        read_offset(index, count, off_size, offsets)?
            ..read_offset(index + 1, count, off_size, offsets)?,
    )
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
        let index1 = Index1::read(FontData::new(&[0, 0])).unwrap();
        assert_eq!(index1.count(), 0);
        assert_eq!(index1.off_size(), 0);
        assert!(index1.offsets().is_empty());
        assert!(index1.data().is_empty());
        assert_eq!(index1.size_in_bytes(), Some(2));
        assert_eq!(index1.offset_data().as_bytes(), [0, 0]);
        assert!(index1.get(0).is_none());
        assert!(index1.get_offset(0).is_none());

        let index2 = Index2::read(FontData::new(&[0, 0, 0, 0])).unwrap();
        assert_eq!(index2.count(), 0);
        assert_eq!(index2.off_size(), 0);
        assert!(index2.offsets().is_empty());
        assert!(index2.data().is_empty());
        assert_eq!(index2.size_in_bytes(), Some(4));
        assert_eq!(index2.offset_data().as_bytes(), [0, 0, 0, 0]);
        assert!(index2.get(0).is_none());
        assert!(index2.get_offset(0).is_none());

        let idx1 = Index::new(&[0, 0], false).unwrap();
        assert_eq!(idx1.count(), 0);
        assert_eq!(idx1.off_size(), 0);
        assert_eq!(idx1.size_in_bytes(), Some(2));
        assert!(idx1.get(0).is_none());
        assert!(idx1.get_offset(0).is_none());

        let idx2 = Index::new(&[0, 0, 0, 0], true).unwrap();
        assert_eq!(idx2.count(), 0);
        assert_eq!(idx2.off_size(), 0);
        assert_eq!(idx2.size_in_bytes(), Some(4));
        assert!(idx2.get(0).is_none());
        assert!(idx2.get_offset(0).is_none());
    }

    /// An empty INDEX followed by more data must not take the next structure's
    /// first byte as its offset size or expose trailing bytes as offsets/data.
    #[test]
    fn empty_index_ignores_trailing_data() {
        let index1 = Index1::read(FontData::new(&[0, 0, 9, 9, 9])).unwrap();
        assert_eq!(index1.count(), 0);
        assert_eq!(index1.off_size(), 0);
        assert!(index1.offsets().is_empty());
        assert!(index1.data().is_empty());
        assert_eq!(index1.size_in_bytes(), Some(2));
        assert!(index1.get(0).is_none());
        assert!(index1.get_offset(0).is_none());

        let index2 = Index2::read(FontData::new(&[0, 0, 0, 0, 9, 9, 9])).unwrap();
        assert_eq!(index2.count(), 0);
        assert_eq!(index2.off_size(), 0);
        assert!(index2.offsets().is_empty());
        assert!(index2.data().is_empty());
        assert_eq!(index2.size_in_bytes(), Some(4));
        assert!(index2.get(0).is_none());
        assert!(index2.get_offset(0).is_none());

        let idx1 = Index::new(&[0, 0, 9, 9, 9], false).unwrap();
        assert_eq!(idx1.count(), 0);
        assert_eq!(idx1.off_size(), 0);
        assert_eq!(idx1.size_in_bytes(), Some(2));
        assert!(idx1.get(0).is_none());
        assert!(idx1.get_offset(0).is_none());

        let idx2 = Index::new(&[0, 0, 0, 0, 9, 9, 9], true).unwrap();
        assert_eq!(idx2.count(), 0);
        assert_eq!(idx2.off_size(), 0);
        assert_eq!(idx2.size_in_bytes(), Some(4));
        assert!(idx2.get(0).is_none());
        assert!(idx2.get_offset(0).is_none());
    }

    #[test]
    fn truncated_index_errors() {
        for bytes in [&[][..], &[0], &[0, 1]] {
            assert!(matches!(
                Index1::read(FontData::new(bytes)),
                Err(ReadError::OutOfBounds)
            ));
            assert!(Index::new(bytes, false).is_err());
        }
        for bytes in [&[][..], &[0, 0, 0], &[0, 0, 0, 1]] {
            assert!(matches!(
                Index2::read(FontData::new(bytes)),
                Err(ReadError::OutOfBounds)
            ));
            assert!(Index::new(bytes, true).is_err());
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
