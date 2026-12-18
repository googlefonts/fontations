use super::*;
use crate::{subset_font, IntSet};
use font_test_data::bebuffer::BeBuffer;
use read_fonts::{
    types::{Tag, Uint24},
    FontData, FontRead,
};

const GLYF: Tag = Tag::new(b"GLYF");
const LOCA: Tag = Tag::new(b"LOCA");
const MAXP: Tag = Tag::new(b"MAXP");

fn simple() -> Vec<u8> {
    BeBuffer::new()
        .push(1i16)
        .extend([0i16; 4])
        .push(3u16)
        .push(2u16)
        .extend([0u8; 2])
        .extend([0x31u8, 0xb0, 0xb0, 0x31])
        .to_vec()
}

fn composite() -> Vec<u8> {
    BeBuffer::new()
        .push(-1i16)
        .extend([0i16; 4])
        .push(
            (CompositeGlyphFlags::GID_IS_24_BIT
                | CompositeGlyphFlags::MORE_COMPONENTS
                | CompositeGlyphFlags::ARGS_ARE_XY_VALUES
                | CompositeGlyphFlags::WE_HAVE_INSTRUCTIONS)
                .bits(),
        )
        .push(Uint24::new(65536))
        .extend([0i8; 2])
        .push(CompositeGlyphFlags::ARGS_ARE_XY_VALUES.bits())
        .push(2u16)
        .extend([0i8; 2])
        .push(2u16)
        .extend([0u8; 2])
        .to_vec()
}

fn source(hybrid: bool) -> Vec<u8> {
    let simple = simple();
    let mut glyf = simple.clone();
    glyf.extend(&simple);
    glyf.extend(composite());
    let mut loca = vec![0u32; 70003];
    loca[3..=65536].fill(simple.len() as u32);
    loca[65537..=70001].fill((simple.len() * 2) as u32);
    loca[70002] = glyf.len() as u32;
    let loca = loca
        .into_iter()
        .flat_map(u32::to_be_bytes)
        .collect::<Vec<_>>();
    let mut builder = FontBuilder::new();
    builder.add_raw(GLYF, glyf);
    builder.add_raw(LOCA, loca);
    builder.add_raw(
        MAXP,
        BeBuffer::new()
            .push(0x10000u32)
            .push(Uint24::new(70002))
            .extend([0u16; 13])
            .to_vec(),
    );
    let fixture = FontRef::new(font_test_data::GLYF_COMPONENTS).unwrap();
    let mut head = fixture.head().unwrap().offset_data().as_bytes().to_vec();
    head[50..52].copy_from_slice(&1i16.to_be_bytes());
    builder.add_raw(Head::TAG, head);
    if hybrid {
        // These deliberately disagree with GLYF/LOCA and must not be selected.
        builder.add_raw(Glyf::TAG, &[0u8][..]);
        builder.add_raw(Loca::TAG, &[0u8; 8][..]);
        builder.add_raw(Tag::new(b"maxp"), &[0, 0, 0x50, 0, 0, 1][..]);
    }
    builder.build()
}

#[test]
fn extended_composites_remap_mixed_width_ids_and_keep_instructions() {
    let bytes = composite();
    let glyph = Glyph::read(FontData::new(&bytes)).unwrap();
    for no_hinting in [false, true] {
        let plan = Plan {
            glyph_map: [
                (GlyphId::new(65536), GlyphId::new(70000)),
                (GlyphId::new(2), GlyphId::new(3)),
            ]
            .into_iter()
            .collect(),
            subset_flags: if no_hinting {
                SubsetFlags::SUBSET_FLAGS_NO_HINTING | SubsetFlags::SUBSET_FLAGS_SET_OVERLAPS_FLAG
            } else {
                SubsetFlags::SUBSET_FLAGS_DEFAULT
            },
            ..Default::default()
        };
        let subset = SubsetGlyph::new(&glyph, &plan, true);
        assert!(subset.len() > 0);
        let mut s = Serializer::new(1024).unwrap();
        s.start_serialize().unwrap();
        subset.serialize(&mut s, &plan).unwrap();
        s.end_serialize();
        let bytes = s.copy_bytes();
        let Glyph::Composite(glyph) = Glyph::read(FontData::new(&bytes)).unwrap() else {
            panic!()
        };
        let components = glyph.components().collect::<Vec<_>>();
        assert_eq!(
            components
                .iter()
                .map(|c| c.glyph.to_u32())
                .collect::<Vec<_>>(),
            [70000, 3]
        );
        assert!(components[0]
            .flags
            .contains(CompositeGlyphFlags::GID_IS_24_BIT));
        assert!(!components[1]
            .flags
            .contains(CompositeGlyphFlags::GID_IS_24_BIT));
        assert_eq!(
            components[0]
                .flags
                .contains(CompositeGlyphFlags::OVERLAP_COMPOUND),
            no_hinting
        );
        assert_eq!(
            glyph.instructions(),
            if no_hinting {
                None
            } else {
                Some(&[0u8; 2][..])
            }
        );
    }
}

#[test]
fn extended_outlines_close_components_and_preserve_cubic_flags() {
    for hybrid in [false, true] {
        for retain_ids in [false, true] {
            for no_hinting in [false, true] {
                let bytes = source(hybrid);
                let font = FontRef::new(&bytes).unwrap();
                let mut flags = SubsetFlags::SUBSET_FLAGS_DEFAULT;
                if retain_ids {
                    flags |= SubsetFlags::SUBSET_FLAGS_RETAIN_GIDS;
                }
                if no_hinting {
                    flags |= SubsetFlags::SUBSET_FLAGS_NO_HINTING;
                }
                let plan = Plan::new(
                    &[GlyphId::new(70001)].into_iter().collect(),
                    &IntSet::empty(),
                    &font,
                    flags,
                    &Default::default(),
                    &Default::default(),
                    &Default::default(),
                    &Default::default(),
                    &Default::default(),
                );
                assert_eq!(
                    plan.glyphset
                        .iter()
                        .map(GlyphId::to_u32)
                        .collect::<Vec<_>>(),
                    [0, 2, 65536, 70001]
                );
                let bytes = subset_font(&font, &plan).unwrap();
                let output = FontRef::new(&bytes).unwrap();
                assert!(output.data_for_tag(Glyf::TAG).is_none());
                assert!(output.data_for_tag(Loca::TAG).is_none());
                let (glyf, loca) = output.selected_glyf_loca(None).unwrap();
                let expected = if retain_ids {
                    [2, 65536, 70001]
                } else {
                    [1, 2, 3]
                };
                assert_eq!(loca.len(), if retain_ids { 70002 } else { 4 });
                assert_eq!(
                    output.selected_maxp().unwrap().num_glyphs() as usize,
                    loca.len()
                );
                assert!(loca.all_offsets_are_ascending());
                let Some(Glyph::Composite(glyph)) = loca
                    .get(GlyphId::new(expected[2]), &glyf)
                    .and_then(|g| g.into_glyph())
                else {
                    panic!()
                };
                assert_eq!(
                    glyph
                        .components()
                        .map(|c| c.glyph.to_u32())
                        .collect::<Vec<_>>(),
                    [expected[1], expected[0]]
                );
                assert_eq!(glyph.instructions().is_none(), no_hinting);
                for gid in &expected[..2] {
                    let Some(Glyph::Simple(glyph)) = loca
                        .get(GlyphId::new(*gid), &glyf)
                        .and_then(|g| g.into_glyph())
                    else {
                        panic!()
                    };
                    assert_eq!(
                        glyph.points().map(|p| p.cubic).collect::<Vec<_>>(),
                        [false, true, true, false]
                    );
                    assert_eq!(glyph.instruction_length(), if no_hinting { 0 } else { 2 });
                }
            }
        }
    }
}

#[test]
fn extended_composites_reject_unrepresentable_remapped_ids() {
    let bytes = composite();
    let glyph = Glyph::read(FontData::new(&bytes)).unwrap();
    for (wide, narrow) in [(0x1000000, 3), (70000, 65536)] {
        let plan = Plan {
            glyph_map: [
                (GlyphId::new(65536), GlyphId::new(wide)),
                (GlyphId::new(2), GlyphId::new(narrow)),
            ]
            .into_iter()
            .collect(),
            ..Default::default()
        };
        let subset = SubsetGlyph::new(&glyph, &plan, true);
        let mut s = Serializer::new(1024).unwrap();
        s.start_serialize().unwrap();
        assert!(subset.serialize(&mut s, &plan).is_err());
    }
}

#[test]
fn extended_outlines_require_their_own_location_table() {
    for hybrid in [false, true] {
        let bytes = source(hybrid);
        let font = FontRef::new(&bytes).unwrap();
        let mut builder = FontBuilder::new();
        for record in font.table_directory().table_records() {
            if record.tag() != LOCA {
                builder.add_raw(
                    record.tag(),
                    font.data_for_tag(record.tag()).unwrap().as_bytes(),
                );
            }
        }
        let bytes = builder.build();
        let font = FontRef::new(&bytes).unwrap();
        let plan = Plan::new(
            &[GlyphId::new(70001)].into_iter().collect(),
            &IntSet::empty(),
            &font,
            SubsetFlags::SUBSET_FLAGS_DEFAULT,
            &Default::default(),
            &Default::default(),
            &Default::default(),
            &Default::default(),
            &Default::default(),
        );
        assert!(matches!(
            subset_font(&font, &plan),
            Err(SubsetError::SubsetTableError(GLYF))
        ));
    }
}

#[test]
fn lowercase_glyf_ignores_gid_is_24_bit_flag() {
    // ref: <https://github.com/harfbuzz/harfbuzz/commit/5864b07dcf021e62e5686666c73c1839f62edc82>
    // In lowercase glyf, bit 13 (GID_IS_24_BIT) is reserved so component IDs
    // stay 16-bit. Treating it as 24-bit would read gid 0x000205 (517) and
    // desynchronize the second component and trailing instructions.
    let comp = BeBuffer::new()
        .push(-1_i16)
        .extend([0_i16; 4])
        .push(
            (CompositeGlyphFlags::GID_IS_24_BIT
                | CompositeGlyphFlags::MORE_COMPONENTS
                | CompositeGlyphFlags::ARGS_ARE_XY_VALUES
                | CompositeGlyphFlags::WE_HAVE_INSTRUCTIONS)
                .bits(),
        )
        .push(2_u16)
        .extend([5_i8, 6])
        .push(CompositeGlyphFlags::ARGS_ARE_XY_VALUES.bits())
        .push(4_u16)
        .extend([7_i8, 8])
        .push(2_u16)
        .extend([0xaa_u8, 0xbb])
        .to_vec();
    let simple = simple();
    let mut glyf = Vec::new();
    let mut offsets = [0_u32; 7];
    // gid 0, 1, 3 empty; gid 2 and 4 simple; gid 5 composite
    offsets[2] = glyf.len() as u32;
    glyf.extend(&simple);
    offsets[3] = glyf.len() as u32;
    offsets[4] = glyf.len() as u32;
    glyf.extend(&simple);
    offsets[5] = glyf.len() as u32;
    glyf.extend(&comp);
    offsets[6] = glyf.len() as u32;

    let fixture = FontRef::new(font_test_data::GLYF_COMPONENTS).unwrap();
    let mut head = fixture.head().unwrap().offset_data().as_bytes().to_vec();
    head[50..52].copy_from_slice(&1_i16.to_be_bytes());

    let mut builder = FontBuilder::new();
    builder.add_raw(Glyf::TAG, &glyf);
    builder.add_raw(
        Loca::TAG,
        offsets
            .iter()
            .flat_map(|o| o.to_be_bytes())
            .collect::<Vec<_>>(),
    );
    builder.add_raw(
        Tag::new(b"maxp"),
        BeBuffer::new().push(0x0000_5000_u32).push(6_u16).to_vec(),
    );
    builder.add_raw(Head::TAG, head);
    let data = builder.build();
    let font = FontRef::new(&data).unwrap();

    for no_hinting in [false, true] {
        let flags = if no_hinting {
            SubsetFlags::SUBSET_FLAGS_NO_HINTING
        } else {
            SubsetFlags::SUBSET_FLAGS_DEFAULT
        };
        let plan = Plan::new(
            &[GlyphId::new(5)].into_iter().collect(),
            &IntSet::empty(),
            &font,
            flags,
            &Default::default(),
            &Default::default(),
            &Default::default(),
            &Default::default(),
            &Default::default(),
        );
        assert_eq!(
            plan.glyphset
                .iter()
                .map(GlyphId::to_u32)
                .collect::<Vec<_>>(),
            [0, 2, 4, 5]
        );

        let out = subset_font(&font, &plan).unwrap();
        let out_font = FontRef::new(&out).unwrap();
        let out_glyf = out_font.glyf().unwrap();
        let out_loca = out_font.loca(None).unwrap();
        let out_comp = out_loca
            .get(GlyphId::new(3), &out_glyf)
            .unwrap()
            .into_glyph()
            .unwrap();
        // Component IDs remap 2 -> 1 and 4 -> 2 as 16-bit values; the reserved
        // 0x2000 flag bit and component arguments remain intact.
        let mut expected = comp.clone();
        if no_hinting {
            let cleared = u16::from_be_bytes([expected[10], expected[11]])
                & !CompositeGlyphFlags::WE_HAVE_INSTRUCTIONS.bits();
            expected[10..12].copy_from_slice(&cleared.to_be_bytes());
            expected.truncate(22);
        }
        expected[12..14].copy_from_slice(&1_u16.to_be_bytes());
        expected[18..20].copy_from_slice(&2_u16.to_be_bytes());
        assert_eq!(out_comp.offset_data().as_bytes(), expected.as_slice());
    }
}

#[test]
fn gid_is_24_bit_closure_differs_between_glyf_and_extended_glyf() {
    // ref: <https://github.com/harfbuzz/harfbuzz/commit/5864b07dcf021e62e5686666c73c1839f62edc82>
    // Identical bytes encode component gid 1 (24-bit) in GLYF, or gid 0
    // (16-bit) with args (1, 0) and 1 trailing pad byte in lowercase glyf.
    let comp = BeBuffer::new()
        .push(-1_i16)
        .extend([0_i16; 4])
        .push((CompositeGlyphFlags::GID_IS_24_BIT | CompositeGlyphFlags::ARGS_ARE_XY_VALUES).bits())
        .push(Uint24::new(1))
        .extend([0_i8, 0])
        .to_vec();
    let simple = simple();
    let mut glyf = Vec::new();
    let mut offsets = [0_u32; 4];
    offsets[1] = glyf.len() as u32;
    glyf.extend(&simple);
    offsets[2] = glyf.len() as u32;
    glyf.extend(&comp);
    offsets[3] = glyf.len() as u32;
    let loca = offsets
        .iter()
        .flat_map(|o| o.to_be_bytes())
        .collect::<Vec<_>>();

    let fixture = FontRef::new(font_test_data::GLYF_COMPONENTS).unwrap();
    let mut head = fixture.head().unwrap().offset_data().as_bytes().to_vec();
    head[50..52].copy_from_slice(&1_i16.to_be_bytes());

    for extended in [false, true] {
        let mut builder = FontBuilder::new();
        builder.add_raw(if extended { GLYF } else { Glyf::TAG }, &glyf);
        builder.add_raw(if extended { LOCA } else { Loca::TAG }, &loca);
        builder.add_raw(
            Tag::new(b"maxp"),
            BeBuffer::new().push(0x0000_5000_u32).push(3_u16).to_vec(),
        );
        builder.add_raw(Head::TAG, &head);
        let data = builder.build();
        let font = FontRef::new(&data).unwrap();
        let plan = Plan::new(
            &[GlyphId::new(2)].into_iter().collect(),
            &IntSet::empty(),
            &font,
            SubsetFlags::SUBSET_FLAGS_DEFAULT,
            &Default::default(),
            &Default::default(),
            &Default::default(),
            &Default::default(),
            &Default::default(),
        );
        let retained = plan
            .glyphset
            .iter()
            .map(GlyphId::to_u32)
            .collect::<Vec<_>>();
        assert_eq!(retained, if extended { vec![0, 1, 2] } else { vec![0, 2] });
        let out = subset_font(&font, &plan).unwrap();
        let out_font = FontRef::new(&out).unwrap();
        let (out_glyf, out_loca) = out_font.selected_glyf_loca(None).unwrap();
        let out_comp_gid = GlyphId::new(if extended { 2 } else { 1 });
        let out_comp = out_loca
            .get(out_comp_gid, &out_glyf)
            .unwrap()
            .into_glyph()
            .unwrap();
        assert_eq!(out_font.data_for_tag(GLYF).is_some(), extended);
        // Short loca pads the 17-byte GLYF composite to 18 bytes with 0x00,
        // while lowercase glyf trims the 17th byte as trailing padding.
        let expected = if extended {
            let mut b = comp.clone();
            b.push(0);
            b
        } else {
            comp[..16].to_vec()
        };
        assert_eq!(out_comp.offset_data().as_bytes(), expected.as_slice());
    }

    // Truncated to 16 bytes: valid as a 16-bit component in lowercase glyf,
    // but 1 byte short of a 24-bit component in GLYF.
    let short = Glyph::read(FontData::new(&comp[..16])).unwrap();
    let Glyph::Composite(short_comp) = &short else {
        panic!()
    };
    let mut ext_iter = composite_component_gids(short_comp, true);
    assert_eq!(ext_iter.next(), None);
    assert_eq!(ext_iter.next(), None);
    assert_eq!(SubsetGlyph::new(&short, &Plan::default(), true).len(), 0);
    assert_eq!(
        composite_component_gids(short_comp, false).collect::<Vec<_>>(),
        [GlyphId::NOTDEF]
    );
    assert_eq!(SubsetGlyph::new(&short, &Plan::default(), false).len(), 16);
}

#[test]
fn dropping_extended_glyf_closes_and_subsets_lowercase_glyf() {
    let simple = simple();

    // Uppercase GLYF composite (gid 5) references 24-bit gid 1.
    let ext_comp = BeBuffer::new()
        .push(-1_i16)
        .extend([0_i16; 4])
        .push((CompositeGlyphFlags::GID_IS_24_BIT | CompositeGlyphFlags::ARGS_ARE_XY_VALUES).bits())
        .push(Uint24::new(1))
        .extend([0_i8, 0])
        .to_vec();
    let mut ext_glyf = Vec::new();
    let mut ext_offsets = [0_u32; 7];
    ext_offsets[1] = ext_glyf.len() as u32;
    ext_glyf.extend(&simple);
    ext_offsets[2..=5].fill(ext_glyf.len() as u32);
    ext_glyf.extend(&ext_comp);
    ext_offsets[6] = ext_glyf.len() as u32;
    let ext_loca = ext_offsets
        .iter()
        .flat_map(|o| o.to_be_bytes())
        .collect::<Vec<_>>();

    // Lowercase glyf composite (gid 5) has bit 13 set as a reserved bit and
    // references 16-bit gid 2 and gid 4.
    let leg_comp = BeBuffer::new()
        .push(-1_i16)
        .extend([0_i16; 4])
        .push(
            (CompositeGlyphFlags::GID_IS_24_BIT
                | CompositeGlyphFlags::MORE_COMPONENTS
                | CompositeGlyphFlags::ARGS_ARE_XY_VALUES)
                .bits(),
        )
        .push(2_u16)
        .extend([5_i8, 6])
        .push(CompositeGlyphFlags::ARGS_ARE_XY_VALUES.bits())
        .push(4_u16)
        .extend([7_i8, 8])
        .to_vec();
    let mut leg_glyf = Vec::new();
    let mut leg_offsets = [0_u32; 7];
    leg_offsets[2] = leg_glyf.len() as u32;
    leg_glyf.extend(&simple);
    leg_offsets[3] = leg_glyf.len() as u32;
    leg_offsets[4] = leg_glyf.len() as u32;
    leg_glyf.extend(&simple);
    leg_offsets[5] = leg_glyf.len() as u32;
    leg_glyf.extend(&leg_comp);
    leg_offsets[6] = leg_glyf.len() as u32;
    let leg_loca = leg_offsets
        .iter()
        .flat_map(|o| o.to_be_bytes())
        .collect::<Vec<_>>();

    let fixture = FontRef::new(font_test_data::GLYF_COMPONENTS).unwrap();
    let mut head = fixture.head().unwrap().offset_data().as_bytes().to_vec();
    head[50..52].copy_from_slice(&1_i16.to_be_bytes());
    let maxp = BeBuffer::new().push(0x0000_5000_u32).push(6_u16).to_vec();
    for (has_loca, has_lowercase, drop_lowercase) in [
        (true, true, false),
        (false, true, false),
        (true, false, false),
        (true, true, true),
    ] {
        let mut drop_tables: IntSet<Tag> = [GLYF].into_iter().collect();
        if drop_lowercase {
            drop_tables.insert(Glyf::TAG);
        }
        let mut builder = FontBuilder::new();
        builder.add_raw(GLYF, &ext_glyf);
        if has_loca {
            builder.add_raw(LOCA, &ext_loca);
        }
        if has_lowercase {
            builder.add_raw(Glyf::TAG, &leg_glyf);
            builder.add_raw(Loca::TAG, &leg_loca);
        }
        builder.add_raw(Tag::new(b"maxp"), &maxp);
        builder.add_raw(Head::TAG, &head);
        let data = builder.build();
        let font = FontRef::new(&data).unwrap();

        let plan = Plan::new(
            &[GlyphId::new(5)].into_iter().collect(),
            &IntSet::empty(),
            &font,
            SubsetFlags::SUBSET_FLAGS_DEFAULT,
            &drop_tables,
            &Default::default(),
            &Default::default(),
            &Default::default(),
            &Default::default(),
        );
        let retained = plan
            .glyphset
            .iter()
            .map(GlyphId::to_u32)
            .collect::<Vec<_>>();
        let out = subset_font(&font, &plan).unwrap();
        let out_font = FontRef::new(&out).unwrap();
        assert!(out_font.data_for_tag(GLYF).is_none());
        assert!(out_font.data_for_tag(LOCA).is_none());
        assert!(out_font.head().is_ok());

        if has_lowercase && !drop_lowercase {
            assert_eq!(retained, [0, 2, 4, 5]);
            let out_comp = out_font
                .loca(None)
                .unwrap()
                .get(GlyphId::new(3), &out_font.glyf().unwrap())
                .unwrap()
                .into_glyph()
                .unwrap();
            let mut expected = leg_comp.clone();
            expected[12..14].copy_from_slice(&1_u16.to_be_bytes());
            expected[18..20].copy_from_slice(&2_u16.to_be_bytes());
            assert_eq!(out_comp.offset_data().as_bytes(), expected.as_slice());
        } else {
            assert_eq!(retained, [0, 5]);
            assert!(out_font.data_for_tag(Glyf::TAG).is_none());
            assert!(out_font.data_for_tag(Loca::TAG).is_none());
        }
    }

    // Hybrid font whose GLYF/MAXP have more glyphs (10) than glyf/maxp (6):
    // dropping both GLYF and MAXP uses the lowercase glyph count so retaining
    // all glyphs succeeds against glyf/loca/maxp.
    let mut wide_offsets = [0_u32; 11];
    wide_offsets[2..=10].fill(simple.len() as u32);
    let wide_loca = wide_offsets
        .iter()
        .flat_map(|o| o.to_be_bytes())
        .collect::<Vec<_>>();
    let wide_maxp = BeBuffer::new()
        .push(0x0000_5000_u32)
        .push(Uint24::new(10))
        .to_vec();
    let mut builder = FontBuilder::new();
    builder.add_raw(GLYF, &simple);
    builder.add_raw(LOCA, &wide_loca);
    builder.add_raw(MAXP, &wide_maxp);
    builder.add_raw(Glyf::TAG, &leg_glyf);
    builder.add_raw(Loca::TAG, &leg_loca);
    builder.add_raw(Tag::new(b"maxp"), &maxp);
    builder.add_raw(Head::TAG, &head);
    let data = builder.build();
    let font = FontRef::new(&data).unwrap();
    let drop_ext: IntSet<Tag> = [GLYF, MAXP].into_iter().collect();
    let plan = Plan::new(
        &IntSet::all(),
        &IntSet::empty(),
        &font,
        SubsetFlags::SUBSET_FLAGS_DEFAULT,
        &drop_ext,
        &Default::default(),
        &Default::default(),
        &Default::default(),
        &Default::default(),
    );
    assert_eq!(plan.num_output_glyphs, 6);
    let out = subset_font(&font, &plan).unwrap();
    let out_font = FontRef::new(&out).unwrap();
    assert!(out_font.data_for_tag(GLYF).is_none());
    assert!(out_font.data_for_tag(MAXP).is_none());
    assert_eq!(out_font.maxp().unwrap().num_glyphs(), 6);
    assert_eq!(out_font.loca(None).unwrap().len(), 6);

    // Dropping lowercase glyf also ignores its loca length when loca (10) is
    // longer than maxp (6) and preserves head.
    let mut builder = FontBuilder::new();
    builder.add_raw(Glyf::TAG, &simple);
    builder.add_raw(Loca::TAG, &wide_loca);
    builder.add_raw(Tag::new(b"maxp"), &maxp);
    builder.add_raw(Head::TAG, &head);
    let data = builder.build();
    let font = FontRef::new(&data).unwrap();
    let drop_legacy: IntSet<Tag> = [Glyf::TAG].into_iter().collect();
    let plan = Plan::new(
        &IntSet::all(),
        &IntSet::empty(),
        &font,
        SubsetFlags::SUBSET_FLAGS_DEFAULT,
        &drop_legacy,
        &Default::default(),
        &Default::default(),
        &Default::default(),
        &Default::default(),
    );
    assert_eq!(plan.font_num_glyphs, 6);
    assert_eq!(plan.num_output_glyphs, 6);
    let out = subset_font(&font, &plan).unwrap();
    let out_font = FontRef::new(&out).unwrap();
    assert!(out_font.data_for_tag(Glyf::TAG).is_none());
    assert!(out_font.data_for_tag(Loca::TAG).is_none());
    assert!(out_font.head().is_ok());
    assert_eq!(out_font.maxp().unwrap().num_glyphs(), 6);
}
