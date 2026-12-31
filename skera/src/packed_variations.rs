//! Borrowed packed variation streams appended directly to the destination buffer.

// Match the packed-stream run choices used by write-fonts and FontTools.
// The slice stays borrowed and the stream goes directly into its final buffer.
pub(super) fn packed_deltas(mut values: &[i32], out: &mut Vec<u8>) {
    fn width(value: i32) -> u8 {
        if value == 0 {
            0
        } else if i8::try_from(value).is_ok() {
            1
        } else if i16::try_from(value).is_ok() {
            2
        } else {
            4
        }
    }
    while let Some(&first) = values.first() {
        let kind = width(first);
        let mut count = 1;
        if kind == 0 {
            count = values.iter().take(64).take_while(|&&v| v == 0).count();
        } else {
            while count < 64 && count < values.len() {
                let current = width(values[count]);
                let next = values.get(count + 1).copied().map(width);
                if match kind {
                    1 => current > 1 || current == 0 && next == Some(0),
                    2 => {
                        current == 0 || current == 4 || current == 1 && matches!(next, Some(0 | 1))
                    }
                    4 => current != 4,
                    _ => false,
                } {
                    break;
                }
                count += 1;
            }
        }
        out.push(
            (count as u8 - 1)
                | match kind {
                    0 => 0x80,
                    1 => 0,
                    2 => 0x40,
                    _ => 0xc0,
                },
        );
        for &value in &values[..count] {
            match kind {
                0 => {}
                1 => out.push(value as u8),
                2 => out.extend((value as i16).to_be_bytes()),
                _ => out.extend(value.to_be_bytes()),
            }
        }
        values = &values[count..];
    }
}

pub(super) fn packed_points(points: &[u16], out: &mut Vec<u8>) {
    if points.len() < 128 {
        out.push(points.len() as u8);
    } else {
        out.extend(((points.len() as u16) | 0x8000).to_be_bytes());
    }
    let mut points = points;
    let mut previous = 0u16;
    while let Some(&first) = points.first() {
        let words = first - previous > 255;
        let mut last = previous;
        let mut count = 0;
        for &point in points.iter().take(128) {
            if (point - last > 255) != words {
                break;
            }
            last = point;
            count += 1;
        }
        out.push((count as u8 - 1) | if words { 0x80 } else { 0 });
        for &point in &points[..count] {
            let delta = point - previous;
            previous = point;
            if words {
                out.extend(delta.to_be_bytes());
            } else {
                out.push(delta as u8);
            }
        }
        points = &points[count..];
    }
}

/// Serialize the flat store model through Skera's normal graph and repacker.
/// Store models contain a region list and byte rows, with no shared layout graph.
#[cfg(test)]
mod tests {
    use super::*;
    use write_fonts::tables::variations::{PackedDeltas, PackedPointNumbers};

    #[test]
    fn delta_streams_match_writer_at_run_and_integer_boundaries() {
        let values = [
            i32::MIN,
            -32769,
            -32768,
            -129,
            -128,
            -1,
            0,
            1,
            127,
            128,
            32767,
            32768,
            i32::MAX,
        ];
        for &a in &values {
            for &b in &values {
                for len in [0, 1, 2, 63, 64, 65, 128, 129] {
                    let values: Vec<_> = (0..len).map(|i| if i % 3 == 0 { a } else { b }).collect();
                    let mut bytes = Vec::new();
                    packed_deltas(&values, &mut bytes);
                    assert_eq!(
                        bytes,
                        write_fonts::dump_table(&PackedDeltas::new(values)).unwrap()
                    );
                }
            }
        }
    }

    #[test]
    fn point_streams_match_writer_at_count_and_distance_boundaries() {
        for points in [
            vec![],
            vec![0],
            vec![255, 256, 511, 767, 768, 65535],
            (0..127).collect(),
            (0..128).collect(),
            (0..129).collect(),
            (0..255).map(|v| v * 256).collect(),
            (0..=32766).collect(),
        ] {
            let mut bytes = Vec::new();
            packed_points(&points, &mut bytes);
            assert_eq!(
                bytes,
                write_fonts::dump_table(&PackedPointNumbers::Some(points)).unwrap()
            );
        }
    }
}
