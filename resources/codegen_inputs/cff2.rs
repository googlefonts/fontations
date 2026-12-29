#![parse_module(read_fonts::ps::cff::v2)]

/// [Compact Font Format (CFF) version 2](https://learn.microsoft.com/en-us/typography/opentype/spec/cff2) table header
table Cff2Header {
    /// Format major version (set to 2).
    #[compile(2)]
    major_version: u8,
    /// Format minor version (set to 0).
    #[compile(0)]
    minor_version: u8,
    /// Header size (bytes).
    header_size: u8,
    /// Length of Top DICT structure in bytes.
    top_dict_length: u16,
    /// Padding bytes before the start of the Top DICT.
    #[count(subtract($header_size, 5))]
    _padding: [u8],
    /// Data containing the Top DICT.
    #[count($top_dict_length)]
    top_dict_data: [u8],
    /// Remaining table data.
    #[count(..)]
    trailing_data: [u8],
}

// TODO(https://github.com/googlefonts/fontations/issues/1719): Also add
// #[skip_font_write] and update write-fonts::ps::cff::v2::Index so empty
// CFF2 INDEXes are emitted as a 4-byte count without offSize/offsets.
/// An array of variable-sized objects in a `CFF2` table.
#[skip_font_read]
#[skip_font_write]
table Index {
    /// Number of objects stored in INDEX.
    count: u32,
    /// Object array element size.
    #[skip_getter]
    #[to_owned(obj.off_size())]
    off_size: u8,
    /// Bytes containing `count + 1` offsets each of `off_size`.
    #[skip_getter]
    #[count(add_multiply($count, 1, $off_size))]
    offsets: [u8],
    /// Array containing the object data.
    #[skip_getter]
    #[count(..)]
    data: [u8],
}
