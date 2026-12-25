//! The [STAT](https://learn.microsoft.com/en-us/typography/opentype/spec/stat) table

include!("../../generated/generated_stat.rs");

impl Stat<'_> {
    /// Returns the value the first axis value table gives for the axis with
    /// the given tag, skipping those flagged as older sibling font
    /// attributes.
    ///
    /// This is the value HarfBuzz's `hb_style_get_value` falls back to
    /// for a style the font has no variation axis for.
    pub fn axis_value(&self, tag: Tag) -> Option<Fixed> {
        let axis_index = self
            .design_axes()
            .ok()?
            .iter()
            .position(|axis| axis.axis_tag() == tag)?;
        let axis_index = u16::try_from(axis_index).ok()?;
        let values = self.offset_to_axis_values()?.ok()?;
        values
            .axis_values()
            .iter()
            .filter_map(Result::ok)
            .find_map(|value| {
                if value
                    .flags()
                    .contains(AxisValueTableFlags::OLDER_SIBLING_FONT_ATTRIBUTE)
                {
                    return None;
                }
                match value {
                    AxisValue::Format4(table) => table
                        .axis_values()
                        .iter()
                        .find(|record| record.axis_index() == axis_index)
                        .map(|record| record.value()),
                    _ => (value.axis_index()? == axis_index)
                        .then(|| value.value())
                        .flatten(),
                }
            })
    }
}

impl AxisValue<'_> {
    /// Returns axis value for format 1, 2 and 3 axis value tables
    ///
    /// For axis value format 2, returns the nominal value.
    pub fn value(&self) -> Option<Fixed> {
        match self {
            Self::Format1(item) => Some(item.value()),
            Self::Format2(item) => Some(item.nominal_value()),
            Self::Format3(item) => Some(item.value()),
            Self::Format4(_) => None,
        }
    }

    /// Returns linked value for format 3 axis value tables
    pub fn linked_value(&self) -> Option<Fixed> {
        match self {
            Self::Format3(item) => Some(item.linked_value()),
            _ => None,
        }
    }

    /// Returns axis index for format 1, 2 and 3 axis value tables
    pub fn axis_index(&self) -> Option<u16> {
        match self {
            Self::Format1(item) => Some(item.axis_index()),
            Self::Format2(item) => Some(item.axis_index()),
            Self::Format3(item) => Some(item.axis_index()),
            Self::Format4(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use types::{Fixed, NameId};

    use crate::{table_provider::TableProvider, FontRef};

    use super::*;

    #[test]
    fn smoke_test() {
        let font = FontRef::new(font_test_data::VAZIRMATN_VAR).unwrap();
        let table = font.stat().unwrap();
        assert_eq!(table.design_axis_count(), 1);
        let axis_record = &table.design_axes().unwrap()[0];
        assert_eq!(axis_record.axis_tag(), Tag::new(b"wght"));
        assert_eq!(axis_record.axis_name_id(), NameId::new(257));
        assert_eq!(axis_record.axis_ordering(), 0);
        let axis_values = table.offset_to_axis_values().unwrap().unwrap();
        let axis_values = axis_values
            .axis_values()
            .iter()
            .map(|x| x.unwrap())
            .collect::<Vec<_>>();

        assert_eq!(axis_values.len(), 3);
        let last = &axis_values[2];
        if let AxisValue::Format1(table) = last {
            assert_eq!(table.axis_index(), 0);
            assert_eq!(table.value_name_id(), NameId::new(264));
            assert_eq!(table.value(), Fixed::from_f64(700.0));
        }
    }

    #[test]
    fn axis_value() {
        fn fixed(value: f64) -> [u8; 4] {
            Fixed::from_f64(value).to_be_bytes()
        }
        let mut data = alloc::vec![
            0, 1, 0, 1, // version 1.1
            0, 8, 0, 2, // design axis size and count
            0, 0, 0, 20, // design axes offset
            0, 3, // axis value count
            0, 0, 0, 36, // offset to axis value offsets
            0, 2, // elided fallback name id
        ];
        // Design axes: wght, then wdth.
        data.extend_from_slice(b"wght\x01\x00\x00\x00");
        data.extend_from_slice(b"wdth\x01\x01\x00\x01");
        // Axis value offsets.
        data.extend_from_slice(&[0, 6, 0, 18, 0, 38]);
        // Format 1, wght 300, an older sibling font attribute.
        data.extend_from_slice(&[0, 1, 0, 0, 0, 1, 1, 0]);
        data.extend_from_slice(&fixed(300.0));
        // Format 4, wdth 75 and wght 500.
        data.extend_from_slice(&[0, 4, 0, 2, 0, 0, 1, 1]);
        data.extend_from_slice(&[0, 1]);
        data.extend_from_slice(&fixed(75.0));
        data.extend_from_slice(&[0, 0]);
        data.extend_from_slice(&fixed(500.0));
        // Format 1, wght 700.
        data.extend_from_slice(&[0, 1, 0, 0, 0, 0, 1, 2]);
        data.extend_from_slice(&fixed(700.0));

        let table = Stat::read(FontData::new(&data)).unwrap();
        assert_eq!(
            table.axis_value(Tag::new(b"wght")),
            Some(Fixed::from_f64(500.0))
        );
        assert_eq!(
            table.axis_value(Tag::new(b"wdth")),
            Some(Fixed::from_f64(75.0))
        );
        assert_eq!(table.axis_value(Tag::new(b"ital")), None);
    }
}
