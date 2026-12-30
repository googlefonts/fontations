//! Borrowed source tables, with one local-subroutine namespace per Font DICT.

use super::{
    dict::{self, Entry},
    Error, Result, OP_ENDCHAR, OP_FD_ARRAY, OP_PRIVATE, OP_SUBRS, OP_VSINDEX_DICT,
};
use read_fonts::{
    ps::cff::{index::Index, CffFontRef},
    types::GlyphId,
    FontData, FontRead,
};

pub(super) trait CffFlavor {
    const CFF2: bool;
    const STACK_LIMIT: usize;
    fn empty_glyph() -> Vec<u8>;
}
pub(super) struct Cff1;
pub(super) struct Cff2;
impl CffFlavor for Cff1 {
    const CFF2: bool = false;
    const STACK_LIMIT: usize = 48;
    fn empty_glyph() -> Vec<u8> {
        vec![OP_ENDCHAR as u8]
    }
}
impl CffFlavor for Cff2 {
    const CFF2: bool = true;
    const STACK_LIMIT: usize = 513;
    fn empty_glyph() -> Vec<u8> {
        vec![]
    }
}

pub(super) struct FontDict<'a> {
    pub entries: Vec<Entry<'a>>,
    /// The bytes of the Private DICT, which [`Source::private`] parses.
    private: &'a [u8],
    pub subrs: Index<'a>,
    pub ivs: usize,
}
pub(super) struct Source<'a> {
    pub font: CffFontRef<'a>,
    pub top: Vec<Entry<'a>>,
    /// Raw bytes of the CFF1 Name INDEX (empty for CFF2).
    pub names: &'a [u8],
    pub strings: Index<'a>,
    pub fds: Vec<FontDict<'a>>,
    pub cid: bool,
}

pub(super) trait CharStringSource {
    fn initial_ivs(&self, fd: usize) -> usize;
    fn program(&self, global: bool, fd: usize, index: usize) -> Result<&[u8]>;
    fn subr_count(&self, global: bool, fd: usize) -> usize;
    fn subr_bias(&self, global: bool, fd: usize) -> i32 {
        super::encoding::bias(self.subr_count(global, fd))
    }
    fn region_count(&self, ivs: usize) -> Result<usize>;
}
impl CharStringSource for Source<'_> {
    fn initial_ivs(&self, fd: usize) -> usize {
        self.fds[fd].ivs
    }
    fn program(&self, global: bool, fd: usize, index: usize) -> Result<&[u8]> {
        let ix = if global {
            self.font.global_subrs()
        } else {
            &self.fds.get(fd).ok_or(Error)?.subrs
        };
        ix.get(index).ok_or(Error)
    }
    fn subr_count(&self, global: bool, fd: usize) -> usize {
        if global {
            self.font.global_subrs().count() as usize
        } else {
            self.fds[fd].subrs.count() as usize
        }
    }
    fn subr_bias(&self, global: bool, fd: usize) -> i32 {
        if global {
            self.font.global_subrs().subr_bias()
        } else {
            self.fds[fd].subrs.subr_bias()
        }
    }
    fn region_count(&self, ivs: usize) -> Result<usize> {
        region_count(&self.font, ivs)
    }
}

fn region_count(font: &CffFontRef<'_>, ivs: usize) -> Result<usize> {
    let store = font.var_store().ok_or(Error)?;
    let data = store
        .item_variation_data()
        .get(ivs)
        .ok_or(Error)?
        .map_err(|_| Error)?;
    Ok(data.region_index_count() as usize)
}

impl<'a> Source<'a> {
    pub fn new(data: &'a [u8]) -> Result<Self> {
        let font = CffFontRef::new(data, 0, None).map_err(|_| Error)?;
        let cff2 = font.version() == 2;
        let (top, names, strings) = if cff2 {
            let table =
                read_fonts::tables::cff2::Cff2::read(FontData::new(data)).map_err(|_| Error)?;
            (dict::parse(table.top_dict_data())?, &[][..], Index::Empty)
        } else {
            let table =
                read_fonts::tables::cff::Cff::read(FontData::new(data)).map_err(|_| Error)?;
            // `Cff::read` already checked that the Name INDEX fits in `data`.
            let name_index = table.names();
            let name_size = name_index.size_in_bytes().ok_or(Error)?;
            let names = name_index
                .offset_data()
                .as_bytes()
                .get(..name_size)
                .ok_or(Error)?;
            (
                dict::parse(table.top_dicts().get(0).ok_or(Error)?)?,
                names,
                table.strings().into(),
            )
        };
        let cid = font.is_cid();
        // A name-keyed font has exactly one Font DICT, with the Private DICT
        // of the Top DICT. Like HarfBuzz, ignore an FDArray there: read-fonts
        // did not accept it, and maps every glyph to Font DICT 0.
        let fd_entries = if !cff2 && !cid {
            vec![Vec::new()]
        } else if let Some(offset) = dict::offset(&top, OP_FD_ARRAY, 0)? {
            let index = Index::new(data.get(offset..).ok_or(Error)?, cff2).map_err(|_| Error)?;
            (0..index.count() as usize)
                .map(|i| dict::parse(index.get(i).ok_or(Error)?))
                .collect::<Result<Vec<_>>>()?
        } else {
            return Err(Error);
        };
        let mut fds = Vec::new();
        // Any number of Font DICTs may name the same Private DICT, so the
        // bytes they name are not bounded by the size of the table. As when
        // HarfBuzz sanitizes the table, a Private DICT counts once for every
        // Font DICT that names it.
        let mut private_bytes_left = read_fonts::limits::max_ops(data.len());
        for entries in fd_entries {
            let parent = if !cff2 && !cid { &top } else { &entries };
            let size = dict::offset(parent, OP_PRIVATE, 0)?.unwrap_or(0);
            let offset = dict::offset(parent, OP_PRIVATE, 1)?.unwrap_or(0);
            private_bytes_left = private_bytes_left.checked_sub(size).ok_or(Error)?;
            let private_data = data
                .get(offset..offset.checked_add(size).ok_or(Error)?)
                .ok_or(Error)?;
            // Only the bytes are kept: see `Source::private`.
            let private = dict::parse_private(private_data, |ivs| region_count(&font, ivs))?;
            let subrs = if let Some(relative) = dict::offset(&private, OP_SUBRS, 0)? {
                Index::new(
                    data.get(offset.checked_add(relative).ok_or(Error)?..)
                        .ok_or(Error)?,
                    cff2,
                )
                .map_err(|_| Error)?
            } else {
                Index::Empty
            };
            let ivs = dict::offset(&private, OP_VSINDEX_DICT, 0)?.unwrap_or(0);
            fds.push(FontDict {
                entries,
                private: private_data,
                subrs,
                ivs,
            });
        }
        if fds.is_empty() {
            return Err(Error);
        }
        Ok(Self {
            font,
            top,
            names,
            strings,
            fds,
            cid,
        })
    }
    /// The entries of the Private DICT of a Font DICT.
    ///
    /// They are parsed on demand rather than kept for every Font DICT: an
    /// entry takes many times the memory of the bytes it is parsed from, and
    /// the Font DICTs of a table may name many times the bytes of the table.
    pub fn private(&self, fd: usize) -> Result<Vec<Entry<'a>>> {
        let data = self.fds.get(fd).ok_or(Error)?.private;
        dict::parse_private(data, |ivs| self.region_count(ivs))
    }
    pub fn fd(&self, gid: GlyphId) -> Result<usize> {
        let fd = if gid.to_u32() >= self.font.num_glyphs() {
            0
        } else {
            self.font.subfont_index(gid).ok_or(Error)? as usize
        };
        if fd >= self.fds.len() {
            return Err(Error);
        }
        Ok(fd)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_keyed_font_ignores_fdarray() {
        // read-fonts reads the last FDArray operand, which is out of bounds,
        // so the font is name-keyed. The first operand points at an INDEX
        // of two Font DICTs.
        #[rustfmt::skip]
        let data = [
            1, 0, 4, 4, // header
            0, 1, 1, 1, 2, b'F', // Name INDEX
            0, 1, 1, 1, 11, // Top DICT INDEX
            168, 17, // 29 CharStrings
            174, 29, 0x7f, 0xff, 0xff, 0xff, 12, 36, // 35 2147483647 FDArray
            0, 0, // String INDEX
            0, 0, // Global Subr INDEX
            0, 1, 1, 1, 2, 14, // CharStrings INDEX at 29
            0, 2, 1, 1, 1, 1, // FDArray INDEX at 35
        ];
        let source = Source::new(&data).unwrap();
        assert!(!source.cid);
        assert_eq!(source.font.num_subfonts(), 1);
        assert_eq!(source.fds.len(), 1);
        assert_eq!(source.fd(GlyphId::new(0)).unwrap(), 0);
    }

    // A CID-keyed CFF with one glyph, whose Font DICTs all name one Private
    // DICT of `private_len` bytes.
    fn shared_private_font(font_dicts: usize, private_len: usize) -> Vec<u8> {
        use crate::cff::{dict, encoding};

        let names = encoding::index(&[b"Shared".to_vec()], false).unwrap();
        let charstrings = encoding::index(&[vec![14]], false).unwrap();
        let make_font_dicts = |private| {
            let font_dict = dict::replacement(18, &[private_len, private]).unwrap();
            encoding::index(&vec![font_dict; font_dicts], false).unwrap()
        };
        let make_top = |charstrings, fd_select, fd_array| {
            let mut top = dict::replacement(0x11e, &[0, 0, 0]).unwrap();
            top.extend(dict::replacement(17, &[charstrings]).unwrap());
            top.extend(dict::replacement(0x125, &[fd_select]).unwrap());
            top.extend(dict::replacement(0x124, &[fd_array]).unwrap());
            encoding::index(&[top], false).unwrap()
        };
        // Empty String and Global Subr INDEXes follow the Top DICT.
        let charstrings_offset = 4 + names.len() + make_top(0, 0, 0).len() + 4;
        let fd_select_offset = charstrings_offset + charstrings.len();
        let fd_array_offset = fd_select_offset + 2;
        let private_offset = fd_array_offset + make_font_dicts(0).len();
        let mut bytes = vec![1, 0, 4, 4];
        bytes.extend(names);
        bytes.extend(make_top(
            charstrings_offset,
            fd_select_offset,
            fd_array_offset,
        ));
        bytes.extend([0, 0, 0, 0]);
        bytes.extend(charstrings);
        bytes.extend([0, 0]); // format 0 FDSelect: the glyph uses Font DICT 0
        bytes.extend(make_font_dicts(private_offset));
        // One BlueValues operator without operands for every byte.
        bytes.extend(std::iter::repeat_n(6, private_len));
        bytes
    }

    #[test]
    fn shared_private_dicts_are_bounded_by_the_table() {
        let font = shared_private_font(4, 64);
        let source = Source::new(&font).unwrap();
        assert_eq!(source.fds.len(), 4);
        for fd in 0..4 {
            assert_eq!(source.private(fd).unwrap().len(), 64);
        }
        assert!(source.private(4).is_err());

        // Sharing is fine within 64 times the table, and an error beyond it.
        assert!(Source::new(&shared_private_font(1, 4096)).is_ok());
        assert!(Source::new(&shared_private_font(64, 4096)).is_ok());
        assert!(Source::new(&shared_private_font(128, 4096)).is_err());
    }
}
