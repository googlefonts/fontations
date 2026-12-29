//! CFF version 2.

include!("../../../generated/generated_cff2.rs");

impl FontWrite for Index {
    fn write_into(&self, writer: &mut TableWriter) {
        self.count.write_into(writer);
        if self.count == 0 {
            return;
        }
        self.off_size.write_into(writer);
        self.offsets.write_into(writer);
        self.data.write_into(writer);
    }

    fn table_type(&self) -> TableType {
        TableType::Named("Index")
    }
}

impl Index {
    /// Construct an `Index` from a list of byte items.
    pub fn from_items(items: Vec<Vec<u8>>) -> Self {
        if items.is_empty() {
            return Index::new(0, 0, vec![], vec![]);
        }

        let count = items.len() as u32;

        // Calculate offsets (1-based per CFF2 spec)
        let mut offset_values = Vec::with_capacity(items.len() + 1);
        let mut current_offset = 1u32;
        offset_values.push(current_offset);
        for item in &items {
            current_offset += item.len() as u32;
            offset_values.push(current_offset);
        }

        // Determine off_size (minimum bytes needed for largest offset)
        let max_offset = *offset_values.last().unwrap();
        let off_size = if max_offset <= 0xFF {
            1u8
        } else if max_offset <= 0xFFFF {
            2u8
        } else if max_offset <= 0xFFFFFF {
            3u8
        } else {
            4u8
        };

        // Pack offsets based on off_size
        let mut offsets = Vec::with_capacity(offset_values.len() * off_size as usize);
        for offset in &offset_values {
            match off_size {
                1 => offsets.push(*offset as u8),
                2 => offsets.extend((*offset as u16).to_be_bytes()),
                3 => {
                    let bytes = offset.to_be_bytes();
                    offsets.extend(&bytes[1..4]);
                }
                4 => offsets.extend(offset.to_be_bytes()),
                _ => unreachable!(),
            }
        }

        // Concatenate item data
        let data: Vec<u8> = items.into_iter().flatten().collect();

        Index::new(count, off_size, offsets, data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_index2_from_items() {
        let items = vec![vec![1, 2, 3], vec![4, 5]];
        let index = Index::from_items(items);
        assert_eq!(index.count, 2);
    }

    #[test]
    fn empty_index2_roundtrip() {
        let index = Index::from_items(vec![]);
        let bytes = crate::dump_table(&index).unwrap();
        assert_eq!(bytes, [0, 0, 0, 0]);

        let parsed = read_fonts::ps::cff::v2::Index::read(FontData::new(&bytes)).unwrap();
        assert_eq!(parsed.count(), 0);
        assert_eq!(parsed.off_size(), 0);
        assert_eq!(parsed.size_in_bytes(), Some(4));

        let owned = Index::read(FontData::new(&bytes)).unwrap();
        assert_eq!(owned, index);
        assert_eq!(crate::dump_table(&owned).unwrap(), [0, 0, 0, 0]);
    }
}
