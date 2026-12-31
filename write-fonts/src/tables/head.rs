//! The head table

use super::loca::LocaFormat;

include!("../../generated/generated_head.rs");

impl Head {
    /// Set the offset format used by the `loca` table.
    ///
    /// Use the format returned by [`GlyfLocaBuilder::build`](super::glyf::GlyfLocaBuilder::build)
    /// when building the glyph tables.
    pub fn set_loca_format(&mut self, format: LocaFormat) {
        self.index_to_loc_format = format as i16;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use read_fonts::{tables::head::Head as ReadHead, FontRead};

    #[test]
    fn serialises_loca_format() {
        let mut head = Head::default();
        for (format, expected) in [(LocaFormat::Long, 1), (LocaFormat::Short, 0)] {
            head.set_loca_format(format);
            let bytes = crate::dump_table(&head).unwrap();
            let read_head = ReadHead::read(bytes.as_slice().into()).unwrap();
            assert_eq!(read_head.index_to_loc_format(), expected);
        }
    }
}
